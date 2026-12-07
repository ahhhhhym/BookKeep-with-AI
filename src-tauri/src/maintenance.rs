use crate::envelope::{is_uuid_v4, safe_integer, AppError, MAX_SAFE_INTEGER};
use crate::backup::{self, witness, TempArchive, MAX_BACKUP_BYTES};
use crate::ledger::{iso_utc, now_millis, store::{hash_payload, LedgerStore}};
use crate::paths::{external_destination, local_path, StorageLayout};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const TTL_MS: i64 = 300_000;
const MAX_BYTES: usize = MAX_BACKUP_BYTES as usize;

enum Content {
    Bytes(Vec<u8>),
    File(TempArchive),
}

struct Artifact {
    view: Value,
    content: Content,
    expires_at: i64,
}

#[derive(Default)]
pub(crate) struct Maintenance {
    binding: Option<(String, String)>,
    artifacts: HashMap<String, Artifact>,
    selections: HashMap<String, Artifact>,
    receipts: HashMap<String, (String, Value)>,
}

pub(crate) type SavePicker = Box<dyn Fn(&str) -> Option<PathBuf> + Send>;
pub(crate) type BackupPicker = Box<dyn Fn() -> Option<PathBuf> + Send>;

pub(crate) fn pick_save(name: &str) -> Option<PathBuf> {
    rfd::FileDialog::new().set_file_name(name).save_file()
}

pub(crate) fn pick_backup() -> Option<PathBuf> {
    rfd::FileDialog::new().add_filter("BookKeepAI (.bkdb)", &["bkdb"]).pick_file()
}

pub(crate) fn validates_csv(input: &Map<String, Value>) -> bool {
    let filter = &input["filter"];
    (input["snapshotRevision"].is_null()
        || safe_integer(&input["snapshotRevision"], 0, MAX_SAFE_INTEGER).is_some())
        && filter.as_object().is_some_and(|f| f.len() == 5)
        && filter["deleted"] == "active"
        && ["dateStart", "dateEnd", "nameQuery"].iter().all(|key| {
            filter.get(key).is_some_and(|v| v.is_null()
                || v.as_str().is_some_and(|s| s.encode_utf16().count() <= 100))
        })
        && filter["categoryIds"].as_array().is_some_and(|ids| ids.len() <= 500 && ids.iter().all(|id| {
            id.as_str().is_some_and(|s| (1..=64).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        }))
}

pub(crate) fn validates_artifact(input: &Map<String, Value>) -> bool {
    input["artifactId"].as_str().is_some_and(is_uuid_v4)
}

fn csv_cell(value: &str) -> String {
    let escaped = value.replace('"', "\"\"");
    let leading = value.trim_start_matches(|c: char| {
        matches!(c, '\u{0009}'..='\u{000D}' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}')
    });
    let prefix = if leading.starts_with(['=', '+', '-', '@']) || value.starts_with(['\t', '\r', '\n']) {
        "'"
    } else {
        ""
    };
    format!("\"{prefix}{escaped}\"")
}

fn csv_line(buffer: &mut String, cells: &[&str]) {
    for (index, cell) in cells.iter().enumerate() {
        if index != 0 {
            buffer.push(',');
        }
        buffer.push_str(&csv_cell(cell));
    }
    buffer.push_str("\r\n");
}

impl Maintenance {
    pub(crate) fn sync(&mut self, ledger: &LedgerStore) {
        let bound = (ledger.ledger_id().to_owned(), ledger.epoch().to_owned());
        if self.binding.as_ref() != Some(&bound) {
            self.artifacts.clear();
            self.selections.clear();
            self.receipts.clear();
            self.binding = Some(bound);
        }
        let now = now_millis();
        self.artifacts.retain(|_, artifact| artifact.expires_at > now);
        self.selections.retain(|_, artifact| artifact.expires_at > now);
    }

    fn replay(&self, id: &str, hash: &str) -> Result<Option<Value>, AppError> {
        match self.receipts.get(id) {
            Some((prior, result)) if prior == hash => Ok(Some(result.clone())),
            Some(_) => Err(AppError::new("IDEMPOTENCY_CONFLICT")),
            None if self.receipts.len() >= 1000 => Err(AppError::new("BACKUP_LIMIT")),
            None => Ok(None),
        }
    }

    pub(crate) fn csv(&mut self, ledger: &mut LedgerStore, input: &Map<String, Value>, id: &str) -> Result<Value, AppError> {
        self.sync(ledger);
        let hash = hash_payload(&json!(input));
        if let Some(result) = self.replay(id, &hash)? {
            return Ok(result);
        }
        let revision = ledger.revision()?;
        if !input["snapshotRevision"].is_null() && safe_integer(&input["snapshotRevision"], 0, MAX_SAFE_INTEGER) != Some(revision) {
            return Err(AppError::new("SNAPSHOT_STALE"));
        }
        let categories = ledger.csv_categories()?;
        let categories: HashMap<_, _> = categories.iter()
            .filter_map(|c| Some((c["id"].as_str()?, c["name"].as_str()?))).collect();
        let mut buffer = String::from("\u{FEFF}");
        csv_line(&mut buffer, &["日期","时间","时间精度","名称","分类","支出金额（元）","币种","商户","备注","来源","交易ID"]);
        let mut count = 0;
        let mut cursor = Value::Null;
        loop {
            let page = ledger.csv_page(&input["filter"], &cursor)?;
            for row in page["items"].as_array().ok_or_else(AppError::unexpected)? {
                let get = |key: &str| row[key].as_str().unwrap_or_default();
                let fen = row["amountFen"].as_i64().ok_or_else(AppError::unexpected)?;
                let amount = format!("{}.{:02}", fen / 100, fen % 100);
                csv_line(&mut buffer, &[get("occurredDate"), get("occurredTime"), get("timePrecision"), get("name"),
                    categories.get(get("categoryId")).copied().unwrap_or_default(), &amount, get("currency"),
                    get("merchant"), get("note"), get("source"), get("id")]);
                count += 1;
                if count > 100_000 || buffer.len() > MAX_BYTES {
                    return Err(AppError::new("BACKUP_LIMIT"));
                }
            }
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        if ledger.revision()? != revision {
            return Err(AppError::new("SNAPSHOT_STALE"));
        }
        let bytes = buffer.into_bytes();
        self.check_capacity(bytes.len() as u64)?;
        let hash_bytes = format!("{:x}", Sha256::digest(&bytes));
        let size = bytes.len() as u64;
        let view = self.remember(Content::Bytes(bytes), "BookKeepAI-正式交易.csv", size, hash_bytes, Some(count), false);
        self.receipts.insert(id.to_owned(), (hash, view.clone()));
        Ok(view)
    }

    fn check_capacity(&self, size: u64) -> Result<(), AppError> {
        let files = self.artifacts.values().chain(self.selections.values());
        if files.clone().count() >= 20 || files.filter_map(|a| a.view["byteSize"].as_u64()).sum::<u64>() + size > MAX_BACKUP_BYTES {
            return Err(AppError::new("BACKUP_LIMIT"));
        }
        Ok(())
    }

    fn remember(&mut self, content: Content, name: &str, size: u64, hash: String, count: Option<usize>, selection: bool) -> Value {
        let key = Uuid::new_v4().to_string();
        let now = now_millis();
        let view = json!({"artifactId":key,"displayName":name,"byteSize":size,
            "sha256":hash,"recordCount":count,"createdAt":iso_utc(now)});
        let map = if selection { &mut self.selections } else { &mut self.artifacts };
        map.insert(key, Artifact { view: view.clone(), content, expires_at: now + TTL_MS });
        view
    }

    pub(crate) fn backup_artifact(&mut self, layout: &StorageLayout, ledger: &mut LedgerStore, id: &str) -> Result<Value, AppError> {
        self.sync(ledger);
        let (path, hash, size, complete) = backup::export_source(layout, ledger, id)?;
        self.freeze(layout, &path, &format!("BookKeepAI-{id}.bkdb"), size, Some(&hash), complete, false)
    }

    fn freeze(&mut self, layout: &StorageLayout, path: &Path, name: &str, size: u64, expected: Option<&str>, complete: bool, selection: bool) -> Result<Value, AppError> {
        self.check_capacity(size)?;
        let temp = TempArchive(layout.temp.join(format!("{}.bkdb", Uuid::new_v4())));
        backup::copy_prefix(path, &temp.0, size)?;
        if fs::metadata(path).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?.len() != size {
            return Err(AppError::new("HASH_MISMATCH"));
        }
        let hash = witness::file_hash(&temp.0, None)?;
        if expected.is_some_and(|expected| expected != hash) { return Err(AppError::new("HASH_MISMATCH")); }
        let (hash, size) = if complete {
            let certificate = witness::read_completion(path)?;
            let completed_size = size + certificate.len() as u64 + 4 + witness::PORTABLE_MAGIC.len() as u64;
            self.check_capacity(completed_size)?;
            // Bind the exact copied core and certificate before adding the transport frame.
            let sidecar = witness::completion_path(&temp.0);
            let storage = |_| AppError::new("STORAGE_UNAVAILABLE");
            let mut output = OpenOptions::new().write(true).create_new(true).open(&sidecar).map_err(storage)?;
            output.write_all(&certificate).and_then(|_| output.sync_all()).map_err(storage)?;
            drop(output);
            if !backup::inspect(&temp.0)?.success.is_some_and(|proof| proof.version == "bk-completion.v2") {
                return Err(AppError::new("BACKUP_INVALID"));
            }
            fs::remove_file(sidecar).map_err(storage)?;
            witness::append_frame(&temp.0, &certificate, witness::PORTABLE_MAGIC)?;
            (witness::file_hash(&temp.0, None)?, completed_size)
        } else { (hash, size) };
        Ok(self.remember(Content::File(temp), name, size, hash, None, selection))
    }

    pub(crate) fn select_backup(&mut self, layout: &StorageLayout, ledger: &LedgerStore, path: Option<&Path>) -> Result<Value, AppError> {
        self.sync(ledger);
        let Some(path) = path else { return Ok(json!({"selectionToken":null})); };
        local_path(path)?;
        if !path.extension().and_then(|ext| ext.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("bkdb")) {
            return Err(AppError::new("BACKUP_INVALID"));
        }
        let size = fs::metadata(path).map_err(|_| AppError::new("BACKUP_INVALID"))?.len();
        let complete = witness::read_frame(path, witness::PORTABLE_MAGIC)?.is_none()
            && backup::inspect(path).is_ok_and(|checked| checked.success.is_some_and(|p| p.version == "bk-completion.v2"));
        let artifact = self.freeze(layout, path, "selected.bkdb", size, None, complete, true)?;
        Ok(json!({"selectionToken":artifact["artifactId"]}))
    }

    pub(crate) fn import_backup(&mut self, layout: &StorageLayout, ledger: &mut LedgerStore, token: &str, mutation: &str) -> Result<Value, AppError> {
        self.sync(ledger);
        let hash = hash_payload(&json!({"token":token}));
        if let Some(replay) = self.replay(mutation, &hash)? { return Ok(replay); }
        let artifact = self.selections.get(token).ok_or_else(|| AppError::new("TOKEN_EXPIRED"))?;
        let Content::File(source) = &artifact.content else { return Err(AppError::unexpected()); };
        let expected = artifact.view["sha256"].as_str().ok_or_else(AppError::unexpected)?;
        let result = backup::import_snapshot(layout, ledger, &source.0, expected)?;
        self.receipts.insert(mutation.to_owned(), (hash, result.clone()));
        Ok(result)
    }

    pub(crate) fn save_info(&mut self, ledger: &LedgerStore, artifact_id: &str, mutation_id: &str) -> Result<(Option<Value>, String), AppError> {
        self.sync(ledger);
        let hash = hash_payload(&json!({"id":artifact_id}));
        let replay = self.replay(mutation_id, &hash)?;
        let name = if replay.is_some() { String::new() } else {
            self.artifact(artifact_id)?.view["displayName"].as_str().unwrap_or_default().to_owned()
        };
        Ok((replay, name))
    }

    fn artifact(&self, id: &str) -> Result<&Artifact, AppError> {
        self.artifacts.get(id).ok_or_else(|| AppError::new("TOKEN_EXPIRED"))
    }

    pub(crate) fn save(&mut self, ledger: &LedgerStore, root: &Path, artifact_id: &str, mutation_id: &str, target: Option<&Path>) -> Result<Value, AppError> {
        self.sync(ledger);
        let hash = hash_payload(&json!({"id":artifact_id}));
        if let Some(result) = self.replay(mutation_id, &hash)? {
            return Ok(result);
        }
        if let Some(target) = target {
            let artifact = self.artifact(artifact_id)?;
            match &artifact.content {
                Content::Bytes(bytes) => {
                    if format!("{:x}", Sha256::digest(bytes)) != artifact.view["sha256"] {
                        return Err(AppError::new("HASH_MISMATCH"));
                    }
                    save_bytes(root, target, bytes)?;
                }
                Content::File(source) => {
                    external_destination(target, root)?;
                    let temporary = TempArchive(target.with_file_name(format!(".bookkeep-{}.tmp", Uuid::new_v4())));
                    let size = artifact.view["byteSize"].as_u64().ok_or_else(AppError::unexpected)?;
                    backup::copy_prefix(&source.0, &temporary.0, size)?;
                    if witness::file_hash(&temporary.0, None)? != artifact.view["sha256"] {
                        return Err(AppError::new("HASH_MISMATCH"));
                    }
                    external_destination(target, root)?;
                    fs::rename(&temporary.0, target).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
                }
            }
        }
        let result = json!({"saved":target.is_some()});
        self.receipts.insert(mutation_id.to_owned(), (hash, result.clone()));
        Ok(result)
    }
}

fn save_bytes(root: &Path, target: &Path, bytes: &[u8]) -> Result<(), AppError> {
    external_destination(target, root)?;
    let temporary = target.with_file_name(format!(".bookkeep-{}.tmp", Uuid::new_v4()));
    let storage = |_| AppError::new("STORAGE_UNAVAILABLE");
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary).map_err(storage)?;
    let written = (|| {
        file.write_all(bytes).map_err(storage)?;
        file.sync_all().map_err(storage)?;
        drop(file);
        external_destination(target, root)?;
        fs::rename(&temporary, target).map_err(storage)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(temporary);
    }
    written
}
