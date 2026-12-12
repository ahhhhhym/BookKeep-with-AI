use super::{archive::{self, hash_valid, Inspection, Manifest}, witness::{self, Success, COMPLETION, PREPARED}};
use crate::db::{
    active_pointer::{read_active_pointer, regular_path, write_active_pointer, ActivePointer, ACTIVE_POINTER_VERSION},
    migrations::LATEST_SCHEMA_VERSION,
    sqlite::{reason, run_in_transaction},
};
use crate::envelope::{is_uuid_v4, safe_integer, AppError, ChannelRule, ValidatedRequest};
use crate::ledger::{now_iso, now_millis, store::{hash_import_payload, hash_payload, LedgerContext, LedgerStore, VerifiedBackup}};
use crate::paths::StorageLayout;
use crate::tokens::{random_seed, TokenCodec};
use ed25519_dalek::SigningKey;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

impl<'a> From<&'a Success> for VerifiedBackup<'a> {
    fn from(proof: &'a Success) -> Self {
        Self {
            ledger_id: &proof.ledger_id,
            backup_id: &proof.backup_id,
            succeeded_at: &proof.succeeded_at,
            version: &proof.version,
        }
    }
}

const CONFLICT: &str = "CATALOG_DB_HASH_MISMATCH";
const CATALOG: &str = "bk-backup-catalog.v1";
const TTL: i64 = 300_000;
const COLUMNS: &str = "id,ledger_id,kind,status,manifest_version,db_schema_version,app_version,archive_hash,archive_ref,error_code,finished_at,version,created_at,updated_at";

fn storage() -> AppError { AppError::new("STORAGE_UNAVAILABLE") }
fn invalid() -> AppError { AppError::new("BACKUP_INVALID") }

pub(crate) fn channel_rule(channel: &str, payload: &Value) -> Option<ChannelRule> {
    let (require_mutation_id, required_keys, optional_keys): (bool, &'static [&str], &'static [&str]) = match channel {
        "backup.create" => (true, &["kind","containsPrivateDataAcknowledged"], &[]),
        "backup.list" => (false, &[], &["page"]),
        "backup.restoreStatus" => (false, &["restoreId"], &[]),
        "backup.restore" if payload["mode"] == "preview" => (false, &["mode","backupId"], &[]),
        "backup.restore" if payload["mode"] == "commit" => (true, &["mode","restoreToken","currentDataWillBeReplaced"], &[]),
        "backup.restore" => (false, &["mode"], &[]),
        _ => return None,
    };
    Some(ChannelRule { allow_null_epoch: false, require_mutation_id, required_keys, optional_keys })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    id: String,
    ledger_id: String,
    kind: String,
    status: String,
    manifest_version: String,
    db_schema_version: i64,
    app_version: String,
    archive_hash: Option<String>,
    archive_ref: Option<String>,
    error_code: Option<String>,
    finished_at: Option<String>,
    version: i64,
    created_at: String,
    updated_at: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogEntry {
    #[serde(flatten)]
    record: Record,
    #[serde(default)]
    origin: String,
    #[serde(default)]
    integrity: String,
    conflict_code: Option<String>,
    conflicting_hash: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalog {
    manifest_version: String,
    updated_at: String,
    entries: Vec<CatalogEntry>,
}

fn reference(id: &str) -> String { format!("backups/{id}.bkdb") }

fn archive_path(layout: &StorageLayout, id: &str) -> Result<PathBuf, AppError> {
    if !is_uuid_v4(id) { return Err(invalid()); }
    let path = layout.backups.join(format!("{id}.bkdb"));
    regular_path(&path).map_err(|_| invalid())?;
    Ok(path)
}

impl Record {
    fn from_row(r: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self { id:r.get(0)?, ledger_id:r.get(1)?, kind:r.get(2)?, status:r.get(3)?,
            manifest_version:r.get(4)?, db_schema_version:r.get(5)?, app_version:r.get(6)?,
            archive_hash:r.get(7)?, archive_ref:r.get(8)?, error_code:r.get(9)?, finished_at:r.get(10)?,
            version:r.get(11)?, created_at:r.get(12)?, updated_at:r.get(13)? })
    }
    fn from_manifest(m: &Manifest, hash: String, pending: bool, finished: &str) -> Self {
        let kind = m.backup_kind.as_deref().filter(|s| matches!(*s, "manual" | "pre_restore" | "pre_migration")).unwrap_or("manual");
        Self { id:m.backup_id.clone(), ledger_id:m.ledger_id.clone(), kind:kind.into(),
            status: if pending {"processing"} else {"completed"}.into(), manifest_version:m.manifest_version.clone(),
            db_schema_version:m.db_schema_version, app_version:m.app_version.clone(), archive_hash:Some(hash),
            archive_ref:Some(reference(&m.backup_id)), error_code:None, finished_at:(!pending).then(|| finished.into()),
            version:1, created_at:m.created_at.clone(), updated_at:finished.into() }
    }
    fn valid_catalog(&self) -> bool {
        is_uuid_v4(&self.id) && !self.ledger_id.is_empty()
            && self.manifest_version == archive::MANIFEST_VERSION && self.db_schema_version > 0
            && self.archive_ref.as_deref() == Some(reference(&self.id).as_str())
            && self.archive_hash.as_deref().is_some_and(hash_valid)
            && matches!(self.kind.as_str(), "manual" | "pre_restore" | "pre_migration")
            && matches!(self.status.as_str(), "queued" | "processing" | "completed" | "failed" | "cancelled")
            && (self.status != "completed" || self.finished_at.is_some())
            && (1..=i32::MAX as i64).contains(&self.version)
    }
    fn insert(&self, db: &Connection, ledger: &str) -> Result<(), AppError> {
        db.execute(&format!("INSERT OR IGNORE INTO backup_record ({COLUMNS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)"),
            params![self.id, ledger, self.kind, self.status, self.manifest_version, self.db_schema_version, self.app_version,
                self.archive_hash, self.archive_ref, self.error_code, self.finished_at, self.version, self.created_at, self.updated_at])?;
        Ok(())
    }
    fn artifact(&self, size: u64) -> Value {
        let day = self.created_at.get(..10).unwrap_or(&self.created_at);
        json!({"artifactId":self.id,"displayName":format!("BookKeepAI-backup-{day}.bkdb"),
            "sha256":self.archive_hash,"byteSize":size,"recordCount":null,"createdAt":self.created_at})
    }
    fn view(&self, artifact: Value) -> Value {
        let mut value = serde_json::to_value(self).expect("record is serializable");
        value["artifact"] = artifact;
        value
    }
    fn completed(&mut self, at: &str) {
        self.status = "completed".into();
        self.finished_at = Some(at.into());
        self.updated_at = at.into();
    }
}

fn rows(db: &Connection) -> Result<Vec<Record>, AppError> {
    let mut statement = db.prepare(&format!("SELECT {COLUMNS} FROM backup_record ORDER BY created_at DESC,id ASC"))?;
    let records = statement.query_map([], Record::from_row)?.collect::<Result<Vec<_>, _>>()?;
    Ok(records)
}

fn record(db: &Connection, id: &str) -> Result<Record, AppError> {
    db.query_row(&format!("SELECT {COLUMNS} FROM backup_record WHERE id=?"), [id], Record::from_row)
        .optional()?.ok_or_else(|| reason("NOT_FOUND", "BACKUP_RECORD"))
}

fn read_catalog(layout: &StorageLayout) -> Result<BTreeMap<String, CatalogEntry>, AppError> {
    let path = layout.backups.join("catalog.json");
    regular_path(&path)?;
    let raw = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(_) => return Err(storage()),
    };
    let Ok(raw) = serde_json::from_slice::<Value>(&raw) else { return Ok(BTreeMap::new()); };
    let mut entries = BTreeMap::new();
    if raw["manifestVersion"] == CATALOG {
        for value in raw["entries"].as_array().into_iter().flatten() {
            if let Ok(mut entry) = serde_json::from_value::<CatalogEntry>(value.clone()) {
                if entry.record.valid_catalog() {
                    if entry.origin != "discovered" { entry.origin = "created".into(); }
                    if entry.integrity != "conflict" { entry.integrity = "ok".into(); }
                    entries.entry(entry.record.id.clone()).or_insert(entry);
                }
            }
        }
    }
    Ok(entries)
}

fn write_catalog(layout: &StorageLayout, entries: &BTreeMap<String, CatalogEntry>) -> Result<(), AppError> {
    let path = layout.backups.join("catalog.json");
    regular_path(&path)?;
    let temp = archive::TempArchive(layout.backups.join(format!("catalog-{}.tmp", Uuid::new_v4())));
    let value = Catalog { manifest_version: CATALOG.into(), updated_at: now_iso(), entries: entries.values().cloned().collect() };
    let mut raw = serde_json::to_vec_pretty(&value).map_err(|_| AppError::unexpected())?;
    raw.push(b'\n');
    write_exclusive(&temp.0, &raw)?;
    fs::rename(&temp.0, path).map_err(|_| storage())
}

fn write_exclusive(file: &Path, bytes: &[u8]) -> Result<(), AppError> {
    regular_path(file)?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(file).map_err(|_| storage())?;
    file.write_all(bytes).and_then(|_| file.sync_all()).map_err(|_| storage())
}

fn insert_entry(entries: &mut BTreeMap<String, CatalogEntry>, record: Record, origin: &str) {
    let key = record.id.clone();
    if let Some(prior) = entries.get_mut(&key) {
        if prior.integrity == "conflict" { return; }
        if prior.record.archive_hash != record.archive_hash && prior.origin == "created" && origin == "created" {
            prior.integrity = "conflict".into();
            prior.conflict_code = Some(CONFLICT.into());
            prior.conflicting_hash = record.archive_hash;
            return;
        }
        if origin == "discovered" || (prior.record.status == "completed" && record.status == "processing"
            && prior.record.archive_hash == record.archive_hash) { return; }
    }
    entries.insert(key, CatalogEntry { record, origin:origin.into(), integrity:"ok".into(), conflict_code:None, conflicting_hash:None });
}

fn merge_catalog(db: &Connection, ledger: &str, entries: &BTreeMap<String, CatalogEntry>) -> Result<(), AppError> {
    for entry in entries.values() {
        let mut row = entry.record.clone();
        if entry.integrity == "conflict" {
            row.status = "failed".into();
            row.error_code = Some(CONFLICT.into());
        }
        row.insert(db, ledger)?;
        if entry.integrity != "conflict" && row.status == "completed" {
            db.execute("UPDATE backup_record SET status='completed',finished_at=?,updated_at=? WHERE id=? AND archive_hash=? AND status='processing'",
                params![row.finished_at,row.updated_at,row.id,row.archive_hash])?;
        }
    }
    Ok(())
}

pub(crate) fn reconcile_catalog(ledger: &mut LedgerStore, layout: &StorageLayout) -> Result<(), AppError> {
    let context = ledger.write_context()?;
    let mut entries = read_catalog(layout)?;
    for row in rows(context.db)? {
        if row.valid_catalog() { insert_entry(&mut entries, row, "created"); }
    }
    for file in fs::read_dir(&layout.backups).map_err(|_| storage())? {
        let Ok(file) = file else { continue };
        let path = file.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("bkdb") { continue; }
        let Some(id) = path.file_stem().and_then(|stem| stem.to_str()).filter(|id| is_uuid_v4(id)) else { continue };
        let known = entries.get(id);
        if known.is_some_and(|entry| entry.integrity == "conflict" || entry.record.status != "processing") { continue; }
        let Ok(checked) = archive::inspect(&path) else { continue };
        if checked.manifest.backup_id != id { continue; }
        let hash = witness::file_hash(&path, None)?;
        if let Some(known) = known {
            if known.record.archive_hash.as_deref() != Some(&hash) { continue; }
        }
        let pending = checked.manifest.success_version.as_deref() == Some(PREPARED) && checked.success.is_none();
        let finished = checked.success.as_ref().map_or(checked.manifest.created_at.as_str(), |s| s.succeeded_at.as_str());
        let origin = if known.is_some_and(|entry| entry.origin == "created") { "created" } else { "discovered" };
        insert_entry(&mut entries, Record::from_manifest(&checked.manifest, hash, pending, finished), origin);
        if let Some(success) = checked.success {
            let registration: bool = context.db.query_row("SELECT EXISTS(SELECT 1 FROM mutation_receipt WHERE ledger_id=? AND operation='backup.create'
                AND mutation_id=? AND json_extract(result_snapshot_json,'$.record.id')=? AND json_extract(result_snapshot_json,'$.artifact.sha256')=?)",
                params![context.ledger_id,success.mutation_id,id,entries[id].record.archive_hash], |r| r.get(0))?;
            if registration && success.ledger_id == context.ledger_id {
                let _ = LedgerStore::record_backup_success(context.db, (&success).into());
            }
        }
    }
    if !entries.is_empty() {
        write_catalog(layout, &entries)?;
        run_in_transaction(context.db, |db| merge_catalog(db, context.ledger_id, &entries))?;
    }
    Ok(())
}

fn receipt(db: &Connection, ledger: &str, operation: &str, mutation: &str) -> Result<Option<(String, Value)>, AppError> {
    let row: Option<(String, String)> = db.query_row("SELECT payload_hash,result_snapshot_json FROM mutation_receipt WHERE ledger_id=? AND operation=? AND mutation_id=?",
        params![ledger,operation,mutation], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(hash, value)| Ok((hash, serde_json::from_str(&value).map_err(|_| AppError::new("INTEGRITY_ERROR"))?))).transpose()
}

fn save_receipt(db: &Connection, ledger: &str, operation: &str, mutation: &str, payload_hash: &str, id: &str, result: &Value, revision: i64) -> Result<(), AppError> {
    db.execute("INSERT INTO mutation_receipt VALUES(?,?,?,?,?,'backup',?,?,?,?)",
        params![Uuid::new_v4().to_string(),ledger,operation,mutation,payload_hash,json!([id]).to_string(),result.to_string(),revision,now_iso()])?;
    Ok(())
}

fn create(layout: &StorageLayout, ledger: &mut LedgerStore, kind: &str, mutation: Option<&str>) -> Result<Value, AppError> {
    ledger.assert_writable()?;
    let payload = hash_import_payload("backup.create", &json!({"kind":kind}));
    if let Some(mutation) = mutation {
        let c = ledger.read_context();
        if let Some((hash, mut result)) = receipt(c.db, c.ledger_id, "backup.create", mutation)? {
            if hash != payload { return Err(AppError::new("IDEMPOTENCY_CONFLICT")); }
            if result["successVersion"] == PREPARED {
                let id = result["record"]["id"].as_str().ok_or_else(invalid)?.to_owned();
                let (r, _, checked) = checked_record(layout, c.db, &id)?;
                let success = checked.success.ok_or_else(|| reason("BACKUP_FAILED", "COMPLETION_UNVERIFIED"))?;
                if success.mutation_id != mutation || success.ledger_id != c.ledger_id || r.archive_hash.as_deref() != result["artifact"]["sha256"].as_str() {
                    return Err(invalid());
                }
                project(layout, c.db, &id, r.archive_hash.as_deref().ok_or_else(invalid)?, &success)?;
                let _ = LedgerStore::record_backup_success(c.db, (&success).into());
                result["record"] = record(c.db, &id)?.view(result["artifact"].clone());
                result.as_object_mut().unwrap().remove("successVersion");
            }
            result["replayed"] = json!(true);
            ledger.settle_review_achievements();
            return Ok(result);
        }
    }
    let signing = mutation.map(|_| SigningKey::from_bytes(&random_seed()));
    let (temporary, manifest, prepared) = archive::create(ledger, layout, kind, mutation.zip(signing.as_ref()))?;
    let hash = witness::file_hash(&temporary.0, None)?;
    let size = fs::metadata(&temporary.0).map_err(|_| storage())?.len();
    let mut row = Record::from_manifest(&manifest, hash.clone(), prepared.is_some(), &now_iso());
    let id = row.id.clone();
    let artifact = row.artifact(size);
    let path = archive_path(layout, &id)?;
    let mut entries = read_catalog(layout)?;
    insert_entry(&mut entries, row.clone(), "created");
    write_catalog(layout, &entries)?;
    let c = ledger.write_context()?;
    run_in_transaction(c.db, |db| {
        row.insert(db, c.ledger_id)?;
        if let Some(mutation) = mutation {
            let result = json!({"record":row.view(artifact.clone()),"artifact":artifact,"replayed":false,"successVersion":PREPARED});
            save_receipt(db,c.ledger_id,"backup.create",mutation,&payload,&id,&result,manifest.snapshot_revision)?;
        }
        Ok(())
    })?;
    fs::hard_link(&temporary.0, &path).map_err(|_| reason("BACKUP_FAILED", "PUBLISH"))?;
    if witness::file_hash(&path, None)? != hash { return Err(AppError::new("HASH_MISMATCH")); }
    archive::inspect(&path)?;
    if let Some((prepared, key)) = prepared.zip(signing) {
        let certificate = witness::completion(prepared, hash.clone(), &now_iso(), &key)?;
        write_exclusive(&witness::completion_path(&path), &certificate)?;
        let success = archive::inspect(&path)?.success.ok_or_else(invalid)?;
        project(layout, c.db, &id, &hash, &success)?;
        let _ = LedgerStore::record_backup_success(c.db, (&success).into());
        row.completed(&success.succeeded_at);
        ledger.settle_review_achievements();
    }
    Ok(json!({"record":row.view(artifact.clone()),"artifact":artifact,"replayed":false}))
}

fn project(layout: &StorageLayout, db: &Connection, id: &str, hash: &str, success: &Success) -> Result<(), AppError> {
    let r = record(db, id)?;
    if success.version != COMPLETION || success.backup_id != id || r.archive_hash.as_deref() != Some(hash)
        || r.finished_at.as_ref().is_some_and(|at| at != &success.succeeded_at) { return Err(invalid()); }
    db.execute("UPDATE backup_record SET status='completed',finished_at=?,updated_at=? WHERE id=? AND archive_hash=? AND finished_at IS NULL",
        params![success.succeeded_at,success.succeeded_at,id,hash])?;
    let mut catalog = read_catalog(layout)?;
    if let Some(entry) = catalog.get_mut(id) {
        if entry.integrity == "conflict" || entry.record.archive_hash.as_deref() != Some(hash) { return Err(reason("BACKUP_INVALID", CONFLICT)); }
        entry.record.completed(&success.succeeded_at);
        write_catalog(layout, &catalog)?;
    }
    Ok(())
}

fn checked_record(layout: &StorageLayout, db: &Connection, id: &str) -> Result<(Record, PathBuf, Inspection), AppError> {
    let catalog = read_catalog(layout)?;
    let row = record(db, id)?;
    if catalog.get(id).is_some_and(|e| e.integrity == "conflict" || e.record.archive_hash != row.archive_hash) {
        return Err(reason("BACKUP_INVALID", CONFLICT));
    }
    if !matches!(row.status.as_str(), "completed" | "processing") { return Err(reason("NOT_FOUND", "BACKUP_RECORD")); }
    if row.archive_ref.as_deref() != Some(reference(id).as_str()) { return Err(reason("BACKUP_INVALID", "ARCHIVE_REF")); }
    let path = archive_path(layout, id)?;
    if !path.is_file() { return Err(reason("BACKUP_INVALID", "ARCHIVE_MISSING")); }
    if row.archive_hash.as_deref() != Some(&witness::file_hash(&path, None)?) { return Err(reason("HASH_MISMATCH", "ARCHIVE_HASH")); }
    let checked = archive::inspect(&path)?;
    if checked.manifest.backup_id != id { return Err(invalid()); }
    Ok((row, path, checked))
}

pub(crate) fn export_source(layout: &StorageLayout, ledger: &mut LedgerStore, id: &str) -> Result<(PathBuf, String, u64, bool), AppError> {
    let (record, path, inspected) = checked_record(layout, ledger.read_context().db, id)?;
    Ok((path, record.archive_hash.ok_or_else(invalid)?, inspected.byte_size,
        inspected.success.is_some_and(|proof| proof.version == COMPLETION)))
}

pub(crate) fn import_snapshot(layout: &StorageLayout, ledger: &mut LedgerStore, source: &Path, expected_hash: &str) -> Result<Value, AppError> {
    ledger.assert_writable()?;
    if witness::file_hash(source, None)? != expected_hash { return Err(AppError::new("HASH_MISMATCH")); }
    let portable = witness::read_frame(source, witness::PORTABLE_MAGIC)?;
    let size = fs::metadata(source).map_err(|_| invalid())?.len();
    let split = archive::TempArchive(layout.temp.join(format!("{}.bkdb", Uuid::new_v4())));
    let (length, certificate) = portable.map_or((size,None), |(size, cert)| (size,Some(cert)));
    archive::copy_prefix(source, &split.0, length)?;
    // Verify the precise copied bytes, including the portable frame if present.
    let hash = witness::file_hash(&split.0, None)?;
    if let Some(certificate) = &certificate {
        witness::append_frame(&split.0, certificate, witness::PORTABLE_MAGIC)?;
        if witness::file_hash(&split.0, None)? != expected_hash { return Err(AppError::new("HASH_MISMATCH")); }
        OpenOptions::new().write(true).open(&split.0).and_then(|f| f.set_len(length)).map_err(|_| storage())?;
        write_exclusive(&witness::completion_path(&split.0), certificate)?;
    } else if hash != expected_hash {
        return Err(AppError::new("HASH_MISMATCH"));
    }
    let checked = archive::inspect(&split.0)?;
    if certificate.is_some() && !checked.success.as_ref().is_some_and(|p| p.version == COMPLETION) { return Err(invalid()); }
    let id = &checked.manifest.backup_id;
    let target = archive_path(layout, id)?;
    let catalog = read_catalog(layout)?;
    if catalog.get(id).is_some_and(|e| e.record.archive_hash.as_deref() != Some(&hash) || e.integrity == "conflict") {
        return Err(AppError::new("HASH_MISMATCH"));
    }
    let current: Option<Option<String>> = ledger.read_context().db.query_row(
        "SELECT archive_hash FROM backup_record WHERE id=?", [id], |r| r.get(0)).optional()?;
    if current.is_some_and(|h| h.as_deref() != Some(&hash)) { return Err(AppError::new("HASH_MISMATCH")); }
    match fs::hard_link(&split.0, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if witness::file_hash(&target, None)? != hash { return Err(AppError::new("HASH_MISMATCH")); }
        }
        Err(_) => return Err(storage()),
    }
    if let Some(certificate) = &certificate {
        let completion = witness::completion_path(&target);
        if completion.exists() {
            if witness::read_completion(&target)? != *certificate { return Err(invalid()); }
        } else {
            write_exclusive(&completion, certificate)?;
        }
    }
    reconcile_catalog(ledger, layout)?;
    checked_record(layout, ledger.read_context().db, id)?;
    Ok(json!({"backupId":id}))
}

fn list(layout: &StorageLayout, ledger: &mut LedgerStore, codec: &TokenCodec, page: Option<&Value>) -> Result<Value, AppError> {
    let (mut limit, mut cursor) = (50, None);
    if let Some(page) = page {
        let fields = page.as_object().filter(|fields| fields.keys().all(|key| matches!(key.as_str(), "limit" | "cursor")))
            .ok_or_else(|| AppError::new("FIELD_INVALID").with_field("payload.page", "EXPECTED_OBJECT"))?;
        if let Some(n) = fields.get("limit") {
            limit = safe_integer(n, 1, 100).ok_or_else(|| AppError::new("FIELD_INVALID").with_field("payload.page.limit", "INVALID_LIMIT"))? as usize;
        }
        if let Some(v) = fields.get("cursor").filter(|v| !v.is_null()) {
            cursor = Some(v.as_str().filter(|s| !s.is_empty() && s.len() <= 2048)
                .ok_or_else(|| AppError::new("FIELD_INVALID").with_field("payload.page.cursor", "CURSOR_INVALID"))?);
        }
    }
    let c = ledger.read_context();
    let rows = rows(c.db)?;
    let scope = hash_payload(&json!(rows));
    let offset = if let Some(cursor) = cursor {
        let token = codec.verify(cursor, 2048, now_millis()).map_err(|_| AppError::new("TOKEN_EXPIRED"))?;
        if token["k"] != "backup-list" || token["scope"] != scope || token["epoch"] != c.epoch {
            return Err(AppError::new("SNAPSHOT_STALE"));
        }
        token["offset"].as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(invalid)?
    } else { 0 };
    let catalog = read_catalog(layout)?;
    let views: Vec<_> = rows.iter().skip(offset).take(limit).map(|r| {
        let available = r.archive_hash.is_some() && r.archive_ref.as_deref() == Some(reference(&r.id).as_str())
            && !catalog.get(&r.id).is_some_and(|entry| entry.integrity == "conflict" || entry.record.archive_hash != r.archive_hash);
        let artifact = available.then(|| archive_path(layout, &r.id).ok()).flatten()
            .and_then(|p| fs::metadata(p).ok().filter(|m| m.is_file())).map_or(Value::Null, |m| r.artifact(m.len()));
        r.view(artifact)
    }).collect();
    let next = offset.saturating_add(limit);
    let next = (next < rows.len()).then(|| codec.sign(&json!({"v":1,"k":"backup-list","scope":scope,"epoch":c.epoch,"offset":next,"x":now_millis()+TTL})));
    Ok(json!({"records":views,"totalCount":rows.len(),"nextCursor":next}))
}

fn log_entries(layout: &StorageLayout) -> Result<Vec<Value>, AppError> {
    let path = layout.data.join("restore-log.jsonl");
    regular_path(&path)?;
    let input = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(storage()),
    };
    parse_log(BufReader::new(input))
}

fn parse_log(input: impl BufRead) -> Result<Vec<Value>, AppError> {
    let malformed = || reason("INTEGRITY_ERROR", "RESTORE_LOG_INVALID");
    let mut entries = Vec::new();
    for line in input.split(b'\n') {
        let bytes = line.map_err(|_| storage())?;
        let entry: Value = serde_json::from_slice(&bytes).map_err(|_| malformed())?;
        if !entry["restoreId"].as_str().is_some_and(is_uuid_v4)
            || !entry["backupId"].as_str().is_some_and(is_uuid_v4)
            || !entry["backupHash"].as_str().is_some_and(hash_valid)
            || !matches!(entry["status"].as_str(), Some("switching" | "committed" | "failed"))
        {
            return Err(malformed());
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn append_log(layout: &StorageLayout, entry: &Value) -> Result<(), AppError> {
    #[cfg(test)]
    if entry["status"] == "committed" && tests::FAIL_COMMIT_LOG.replace(false) {
        return Err(storage());
    }
    let path = layout.data.join("restore-log.jsonl");
    regular_path(&path)?;
    let mut file = OpenOptions::new().read(true).append(true).create(true).open(path).map_err(|_| storage())?;
    // A complete JSON value may have reached disk without its trailing newline.
    let mut last = [b'\n'];
    if file.metadata().map_err(|_| storage())?.len() != 0 {
        file.seek(SeekFrom::End(-1)).and_then(|_| file.read_exact(&mut last)).map_err(|_| storage())?;
    }
    let separator = if last[0] == b'\n' { "" } else { "\n" };
    file.write_all(format!("{separator}{entry}\n").as_bytes()).and_then(|_| file.sync_all()).map_err(|_| storage())
}

// The pointer is the commit point. A receipt alone can also come from an imported snapshot.
fn active_result(c: &LedgerContext<'_>, pointer: &ActivePointer) -> Result<Option<Value>, AppError> {
    let Some(id) = pointer.restore_id.as_deref() else { return Ok(None) };
    if pointer.data_epoch.as_deref() != Some(c.epoch) || pointer.ledger_id.as_deref() != Some(c.ledger_id) {
        return Ok(None);
    }
    Ok(receipt(c.db, c.ledger_id, "backup.restore", id)?
        .map(|(_, result)| result)
        .filter(|r| r["newDataEpoch"] == c.epoch && r["ledgerId"] == c.ledger_id))
}

// Run only on a new, validated commit. A status query or preview must never write a log.
fn preserve_active_commit(
    layout: &StorageLayout,
    c: &LedgerContext<'_>,
    pointer: &ActivePointer,
    entries: &[Value],
) -> Result<(), AppError> {
    let Some(id) = pointer.restore_id.as_deref() else { return Ok(()) };
    if entries.iter().any(|e| e["restoreId"] == id && e["status"] == "committed") {
        return Ok(());
    }
    let uncertain = || reason("RESTORE_FAILED", "RESTORE_HISTORY_UNCONFIRMED");
    let result = active_result(c, pointer)?.ok_or_else(uncertain)?;
    let hash = result["appliedBackupHash"].as_str().filter(|s| hash_valid(s)).ok_or_else(uncertain)?;
    let backup_id: String = c.db.query_row(
        "SELECT json_extract(result_ids_json,'$[0]') FROM mutation_receipt
         WHERE ledger_id=? AND operation='backup.restore' AND mutation_id=?",
        params![c.ledger_id, id], |row| row.get(0),
    )?;
    if !is_uuid_v4(&backup_id) { return Err(uncertain()); }
    append_log(layout, &json!({
        "at":now_iso(), "restoreId":id, "backupId":backup_id, "backupHash":hash,
        "fromGeneration":pointer.previous_generation_id, "toGeneration":pointer.generation_id,
        "status":"committed"
    }))
}

fn preview(layout: &StorageLayout, ledger: &mut LedgerStore, codec: &TokenCodec, id: &str) -> Result<Value, AppError> {
    let revision = ledger.revision()?;
    let c = ledger.read_context();
    let (record, _, checked) = checked_record(layout, c.db, id)?;
    let m = checked.manifest;
    let archive_hash = record.archive_hash.as_deref().ok_or_else(invalid)?;
    let pointer = read_active_pointer(layout)?.ok_or_else(|| AppError::new("RESTORE_FAILED"))?;
    let history = log_entries(layout)?;
    let applied = if active_result(&c, &pointer)?.is_some_and(|r| r["appliedBackupHash"] == archive_hash) {
        json!(pointer.restore_id)
    } else {
        history.iter().rev().find(|e| e["status"] == "committed" && e["backupHash"] == archive_hash)
            .map_or(Value::Null, |e| e["restoreId"].clone())
    };
    let mut warnings = vec!["RESTORE_REPLACES_CURRENT_DATA", "DATASETS_EXCLUDED_OLD_GRANTS_INVALIDATED"];
    if m.content_version.is_none() { warnings.push("LEGACY_DB_ONLY"); }
    let needs_migration = m.db_schema_version != LATEST_SCHEMA_VERSION;
    if needs_migration { warnings.push("STAGING_MIGRATION_REQUIRED"); }
    let token = codec.sign(&json!({"v":1,"k":"restore","b":id,"h":archive_hash,"e":c.epoch,"l":c.ledger_id,"r":revision,"x":now_millis()+TTL}));
    Ok(json!({"backupId":id,"archiveHash":archive_hash,"manifestVersion":m.manifest_version,
        "dbSchemaVersion":m.db_schema_version,"schemaCompatibility":if needs_migration {"needs_migration"} else {"current"},
        "ledgerId":m.ledger_id,"snapshotRevision":m.snapshot_revision,"createdAt":m.created_at,"fileCount":m.files.len(),
        "warnings":warnings,"restoreToken":token,"lastAppliedRestoreId":applied}))
}

fn status(layout: &StorageLayout, ledger: &mut LedgerStore, id: &str) -> Result<Value, AppError> {
    let c = ledger.read_context();
    let pointer = read_active_pointer(layout)?.ok_or_else(|| AppError::new("RESTORE_FAILED"))?;
    if pointer.restore_id.as_deref() == Some(id) {
        if let Some(result) = active_result(&c, &pointer)? {
            return Ok(json!({"status":"committed","result":result}));
        }
        return Ok(json!({"status":"unknown","result":null}));
    }
    let entries = match log_entries(layout) {
        Ok(entries) => entries,
        Err(error) => {
            eprintln!("[bookkeep] restore history unavailable {}", error.code());
            return Ok(json!({"status":"unknown","result":null}));
        }
    };
    let state = match entries.iter().rev().find(|e| e["restoreId"] == id) {
        Some(e) if e["status"] == "committed" => "previously_committed",
        Some(e) if e["status"] == "failed" => "failed",
        Some(e) if e["fromGeneration"] == pointer.generation_id
            && e["toGeneration"].as_str().is_some_and(is_uuid_v4)
            && e["toGeneration"] != pointer.generation_id => "interrupted",
        _ => "unknown",
    };
    Ok(json!({"status":state,"result":null}))
}

fn restore(layout: &StorageLayout, ledger: &mut LedgerStore, codec: &TokenCodec, token: &str, mutation: &str) -> Result<Value, AppError> {
    let verified = codec.verify(token, 2048, now_millis()).map_err(|e|
        reason("TOKEN_EXPIRED", if e.code() == "TOKEN_EXPIRED" { "RESTORE_TOKEN_EXPIRED" } else { "RESTORE_TOKEN_INVALID" }))?;
    let id = verified["b"].as_str().filter(|id| is_uuid_v4(id)).ok_or_else(|| reason("TOKEN_EXPIRED", "RESTORE_TOKEN_KIND"))?;
    let hash = verified["h"].as_str().filter(|s| hash_valid(s)).ok_or_else(|| reason("TOKEN_EXPIRED", "RESTORE_TOKEN_KIND"))?;
    if verified["k"] != "restore" { return Err(reason("TOKEN_EXPIRED", "RESTORE_TOKEN_KIND")); }
    let payload_hash = hash_import_payload("backup.restore", &json!({"backupId":id,"archiveHash":hash}));
    let revision = ledger.revision()?;
    let c = ledger.read_context();
    if let Some((saved, mut result)) = receipt(c.db, c.ledger_id, "backup.restore", mutation)? {
        if saved != payload_hash { return Err(AppError::new("IDEMPOTENCY_CONFLICT")); }
        result["replayed"] = json!(true);
        return Ok(result);
    }
    let old_pointer = read_active_pointer(layout)?.ok_or_else(|| AppError::new("RESTORE_FAILED"))?;
    let history = log_entries(layout)?;
    if old_pointer.restore_id.as_deref() == Some(mutation)
        || history.iter().any(|e| e["restoreId"] == mutation && e["status"] == "committed") {
        return Err(reason("STATE_CONFLICT", "RESTORE_ALREADY_APPLIED"));
    }
    if history.iter().rev().find(|e| e["restoreId"] == mutation).is_some_and(|e| e["status"] == "switching") {
        return Err(reason("STATE_CONFLICT", "RESTORE_HISTORY_UNCONFIRMED"));
    }
    if verified["e"] != c.epoch || verified["l"] != c.ledger_id || verified["r"] != revision {
        return Err(reason("TOKEN_EXPIRED", "RESTORE_CONTEXT_STALE"));
    }
    let (row, path, checked) = checked_record(layout, c.db, id)?;
    if row.archive_hash.as_deref() != Some(hash) { return Err(reason("HASH_MISMATCH", "TOKEN_HASH")); }
    preserve_active_commit(layout, &c, &old_pointer, &history)?;
    let old_epoch = c.epoch.to_owned();
    let pre_restore = create(layout, ledger, "pre_restore", None)?;
    let new_epoch = Uuid::new_v4().to_string();
    let now = now_iso();
    let pointer = ActivePointer { manifest_version: ACTIVE_POINTER_VERSION.into(), generation_id: Uuid::new_v4().to_string(),
        db_schema_version:LATEST_SCHEMA_VERSION, ledger_id:Some(checked.manifest.ledger_id.clone()), data_epoch:Some(new_epoch.clone()),
        activated_at:now.clone(), previous_generation_id:Some(old_pointer.generation_id.clone()), restore_id:Some(mutation.into()) };
    let destination = pointer.database_path(layout);
    let directory = destination.parent().ok_or_else(AppError::unexpected)?;
    regular_path(directory)?;
    fs::create_dir(directory).map_err(|_| storage())?;
    let mut log = json!({"at":now,"restoreId":mutation,"backupId":id,"backupHash":hash,
        "fromGeneration":old_pointer.generation_id,"toGeneration":pointer.generation_id,"status":"switching"});
    let transaction: Result<Value, AppError> = (|| {
        archive::stage(&path, &destination, &checked)?;
        let fact = checked.success.as_ref().map(VerifiedBackup::from);
        let mut new_store = LedgerStore::open_staged(layout, &pointer, fact)?;
        let result = json!({"ledgerId":new_store.ledger_id(),"newDataEpoch":new_epoch,"revision":new_store.revision()?,
            "preRestoreBackupId":pre_restore["record"]["id"],"appliedBackupHash":hash,"replayed":false});
        let revision = new_store.revision()?;
        let entries = read_catalog(layout)?;
        let context = new_store.write_context()?;
        run_in_transaction(context.db, |db| {
            merge_catalog(db, context.ledger_id, &entries)?;
            let diff = json!([{ "field":"archiveHash","before":null,"after":hash },
                { "field":"generationId","before":old_pointer.generation_id,"after":pointer.generation_id },
                { "field":"dataEpoch","before":old_epoch,"after":new_epoch }]);
            db.execute("INSERT INTO audit_event VALUES(?,?,'backup',?,'backup.restore','local_user',?,?,NULL,?)",
                params![Uuid::new_v4().to_string(),context.ledger_id,id,diff.to_string(),mutation,now_iso()])?;
            save_receipt(db,context.ledger_id,"backup.restore",mutation,&payload_hash,id,&result,revision)
        })?;
        append_log(layout, &log)?;
        write_active_pointer(layout, &pointer, false)?;
        *ledger = new_store;
        Ok(result)
    })();
    match &transaction {
        Ok(_) => { log["status"] = json!("committed"); }
        Err(error) => {
            log["status"] = json!("failed");
            log["errorCode"] = json!(error.code());
            let _ = fs::remove_dir_all(directory);
        }
    }
    log["at"] = json!(now_iso());
    // Never turn an already committed switch into a retryable restore failure.
    if let Err(error) = append_log(layout, &log) {
        eprintln!("[bookkeep] restore terminal log not persisted {}", error.code());
    }
    transaction
}

pub(crate) fn dispatch(layout: &StorageLayout, ledger: &mut LedgerStore, codec: &TokenCodec, channel: &str, req: &ValidatedRequest<'_>) -> Result<Value, AppError> {
    let p = req.payload;
    let field = |name: &str, code| AppError::new("FIELD_INVALID").with_field(&format!("payload.{name}"), code);
    let id = |name: &str| p[name].as_str().filter(|id| is_uuid_v4(id)).ok_or_else(|| field(name,"EXPECTED_UUID_V4"));
    match channel {
        "backup.create" => {
            if p["kind"] != "manual" { return Err(field("kind","EXPECTED_MANUAL")); }
            if p["containsPrivateDataAcknowledged"] != true { return Err(field("containsPrivateDataAcknowledged","ACKNOWLEDGEMENT_REQUIRED")); }
            create(layout, ledger, "manual", req.mutation_id)
        }
        "backup.list" => list(layout, ledger, codec, p.get("page")),
        "backup.restoreStatus" => status(layout, ledger, id("restoreId").map_err(|_|
            AppError::new("FIELD_INVALID").with_field("payload","INVALID_MAINTENANCE_INPUT"))?),
        "backup.restore" if p["mode"] == "preview" => preview(layout, ledger, codec, id("backupId")?),
        "backup.restore" if p["mode"] == "commit" => {
            let token = p["restoreToken"].as_str().filter(|s| !s.is_empty() && s.len() <= 2048).ok_or_else(|| field("restoreToken","EXPECTED_STRING"))?;
            if p["currentDataWillBeReplaced"] != true { return Err(field("currentDataWillBeReplaced","ACKNOWLEDGEMENT_REQUIRED")); }
            restore(layout, ledger, codec, token, req.mutation_id.ok_or_else(AppError::unexpected)?)
        }
        _ => Err(field("mode","INVALID_MODE")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::tests::TestDir;

    thread_local! {
        pub(super) static FAIL_COMMIT_LOG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn reopen_rebuilds_catalog_and_restore_keeps_one_verified_backup_fact() {
        let dir = TestDir::new();
        let layout = StorageLayout::at(dir.0.clone());
        let mut ledger = crate::startup::open_ledger(&layout).unwrap();
        let backup = create(&layout, &mut ledger, "manual", Some(&Uuid::new_v4().to_string())).unwrap();
        let id = backup["record"]["id"].as_str().unwrap();
        let at = backup["record"]["finishedAt"].as_str().unwrap();
        let assert_fact = |ledger: &mut LedgerStore| {
            let c = ledger.read_context();
            let facts: i64 = c.db.query_row(
                "SELECT count(*) FROM achievement_fact WHERE ledger_id=? AND kind='manual_backup'
                 AND source_id=? AND succeeded_at=? AND evidence=?",
                params![c.ledger_id, id, at, format!("archive/verified-{COMPLETION}")],
                |row| row.get(0),
            ).unwrap();
            assert_eq!(facts, 1);
        };
        assert_fact(&mut ledger);
        drop(ledger);
        fs::write(layout.backups.join("catalog.json"), b"{}").unwrap();
        let mut reopened = crate::startup::open_ledger(&layout).unwrap();
        let catalog = read_catalog(&layout).unwrap();
        assert_eq!(catalog[id].record.status, "completed");
        assert_fact(&mut reopened);
        let codec = TokenCodec::default();
        let preview = preview(&layout, &mut reopened, &codec, id).unwrap();
        restore(&layout, &mut reopened, &codec, preview["restoreToken"].as_str().unwrap(),
            &Uuid::new_v4().to_string()).unwrap();
        assert_fact(&mut reopened);
    }

    #[test]
    fn missing_terminal_record_is_reconciled_before_the_next_switch() {
        let dir = TestDir::new();
        let layout = StorageLayout::at(dir.0.clone());
        let mut ledger = crate::startup::open_ledger(&layout).unwrap();
        let codec = TokenCodec::default();
        let uuid = || Uuid::new_v4().to_string();
        let backup = create(&layout, &mut ledger, "manual", Some(&uuid())).unwrap();
        let id = backup["record"]["id"].as_str().unwrap();
        let inspect = |store: &mut LedgerStore| preview(&layout, store, &codec, id).unwrap();
        let first = uuid();
        let initial = inspect(&mut ledger);
        FAIL_COMMIT_LOG.set(true);
        let result = restore(&layout, &mut ledger, &codec,
            initial["restoreToken"].as_str().unwrap(), &first).unwrap();
        assert_eq!(result["newDataEpoch"], ledger.epoch());
        drop(ledger);

        let mut ledger = crate::startup::open_ledger(&layout).unwrap();
        assert_eq!(status(&layout, &mut ledger, &first).unwrap(),
            json!({"status":"committed","result":result}));
        let preview = inspect(&mut ledger);
        assert_eq!(preview["lastAppliedRestoreId"], first);
        let token = preview["restoreToken"].as_str().unwrap();
        assert_eq!(restore(&layout, &mut ledger, &codec, token, &first).unwrap()["replayed"], true);
        let pending = log_entries(&layout).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["status"], "switching");

        // A failed repair must not throw away the last authoritative pointer.
        let second = uuid();
        FAIL_COMMIT_LOG.set(true);
        assert_eq!(restore(&layout, &mut ledger, &codec, token, &second).unwrap_err().code(),
            "STORAGE_UNAVAILABLE");
        assert_eq!(result["newDataEpoch"], ledger.epoch());
        let next = restore(&layout, &mut ledger, &codec, token, &second).unwrap();
        assert_ne!(result["newDataEpoch"], next["newDataEpoch"]);
        assert_eq!(status(&layout, &mut ledger, &first).unwrap()["status"], "previously_committed");
        assert_eq!(status(&layout, &mut ledger, &second).unwrap()["status"], "committed");
        let fresh = inspect(&mut ledger);
        assert_eq!(fresh["lastAppliedRestoreId"], second);
        let duplicate = restore(&layout, &mut ledger, &codec,
            fresh["restoreToken"].as_str().unwrap(), &first).unwrap_err();
        assert_eq!(duplicate.code(), "STATE_CONFLICT");
        assert_eq!(next["newDataEpoch"], ledger.epoch());
        assert_eq!(log_entries(&layout).unwrap().len(), 4);
    }

    #[test]
    fn switching_requires_evidence_and_damaged_history_is_not_a_valid_prefix() {
        let dir = TestDir::new();
        let layout = StorageLayout::at(dir.0.clone());
        let mut ledger = crate::startup::open_ledger(&layout).unwrap();
        let active = read_active_pointer(&layout).unwrap().unwrap();
        let uuid = || Uuid::new_v4().to_string();
        let id = uuid();
        let mut entry = json!({"restoreId":id, "backupId":uuid(), "backupHash":"a".repeat(64),
            "status":"switching", "fromGeneration":uuid(), "toGeneration":uuid()});
        fs::write(layout.data.join("restore-log.jsonl"), entry.to_string()).unwrap();
        assert_eq!(status(&layout, &mut ledger, &id).unwrap()["status"], "unknown");
        entry["fromGeneration"] = json!(active.generation_id);
        append_log(&layout, &entry).unwrap();
        assert_eq!(log_entries(&layout).unwrap().len(), 2);
        assert_eq!(status(&layout, &mut ledger, &id).unwrap()["status"], "interrupted");
        entry["status"] = json!("failed");
        append_log(&layout, &entry).unwrap();
        assert_eq!(status(&layout, &mut ledger, &id).unwrap()["status"], "failed");
        append_log(&layout, &json!({"status":"committed"})).unwrap();
        assert_eq!(status(&layout, &mut ledger, &id).unwrap()["status"], "unknown");
        assert_eq!(log_entries(&layout).unwrap_err().code(), "INTEGRITY_ERROR");
        assert_eq!(parse_log(&b"{broken"[..]).unwrap_err().code(), "INTEGRITY_ERROR");

        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("simulated read failure"))
            }
        }
        let prefix = format!("{entry}\n");
        let reader = BufReader::new(prefix.as_bytes().chain(Broken));
        assert_eq!(parse_log(reader).unwrap_err().code(), "STORAGE_UNAVAILABLE");
    }
}
