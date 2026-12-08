use super::witness::{self, Success, PREPARED};
use crate::db::{
    active_pointer::regular_path,
    migrations::{read_app_meta, table_exists, verify_applied_checksums},
    sqlite::{collect_integrity_violations, reason},
};
use crate::envelope::{is_uuid_v4, AppError, CONTRACT_VERSION, MAX_SAFE_INTEGER};
use crate::ledger::store::{js_json, LedgerStore};
use crate::ledger::now_iso;
use crate::paths::StorageLayout;
use ed25519_dalek::SigningKey;
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(super) const MANIFEST_VERSION: &str = "bk-backup.v1";
const CONTENT_VERSION: &str = "bk-content.v2";
const LOGICAL: &str = "logical-sqlite.v1";
const ATTACHMENT_LIMIT: u64 = 10 * 1024 * 1024;
const CONTENT_LIMIT: u64 = 512 * 1024 * 1024;
const CONTENT_COUNT_LIMIT: usize = 10_000;
pub(crate) const MAX_BACKUP_BYTES: u64 = CONTENT_LIMIT + 256 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Manifest {
    pub(super) manifest_version: String,
    pub(crate) backup_id: String,
    pub(super) created_at: String,
    pub(super) app_version: String,
    pub(super) db_schema_version: i64,
    pub(super) contract_version: String,
    pub(super) ledger_id: String,
    pub(super) snapshot_revision: i64,
    pub(super) files: Vec<ManifestFile>,
    #[serde(default)]
    warnings: Vec<String>,
    pub(super) content_version: Option<String>,
    database_digest: Option<String>,
    #[serde(default)]
    excludes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) success_version: Option<String>,
    pub(super) backup_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) verification_key: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ManifestFile {
    path: String,
    role: String,
    size: u64,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash_mode: Option<String>,
}

pub(crate) struct Inspection {
    pub(crate) manifest: Manifest,
    pub(crate) success: Option<Success>,
    pub(super) payload_size: u64,
    pub(super) byte_size: u64,
}

fn invalid() -> AppError {
    AppError::new("BACKUP_INVALID")
}

pub(super) fn hash_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn to_json(data: &impl Serialize) -> Result<String, AppError> {
    serde_json::to_string(data).map_err(|_| invalid())
}

#[derive(Serialize)]
struct SchemaRow {
    r#type: String,
    name: String,
    tbl_name: String,
    sql: Option<String>,
}

fn database_digest(db: &Connection) -> Result<String, AppError> {
    let mut schema = db.prepare("SELECT type,name,tbl_name,sql FROM sqlite_master
        WHERE name NOT LIKE 'sqlite_%' AND name NOT IN ('backup_manifest','backup_content')
        AND tbl_name NOT IN ('backup_manifest','backup_content') ORDER BY type,name")?;
    let schema = schema.query_map([], |row| Ok(SchemaRow { r#type: row.get(0)?, name: row.get(1)?, tbl_name: row.get(2)?, sql: row.get(3)? }))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut hash = Sha256::new();
    hash.update(to_json(&schema)?);
    for table in schema.iter().filter(|entry| entry.r#type == "table") {
        hash.update(to_json(&(&table.name, &table.sql))?);
        let mut statement = db.prepare(&format!("SELECT * FROM \"{}\"", table.name.replace('"', "\"\"")))?;
        let columns = statement.column_names().iter().map(|column| to_json(column)).collect::<Result<Vec<_>, _>>()?;
        let mut rows = statement.query([])?;
        let mut serialized = Vec::new();
        while let Some(row) = rows.next()? {
            let mut text = String::from("{");
            for (index, column) in columns.iter().enumerate() {
                if index > 0 { text.push(','); }
                text.push_str(column);
                text.push(':');
                let value = match row.get_ref(index)? {
                    ValueRef::Null => "null".into(),
                    ValueRef::Integer(n) => js_json(&json!(n)),
                    ValueRef::Real(n) => js_json(&json!(n)),
                    ValueRef::Text(s) => to_json(&std::str::from_utf8(s).map_err(|_| invalid())?)?,
                    ValueRef::Blob(bytes) => format!("{{\"type\":\"Buffer\",\"data\":{}}}", to_json(&bytes)?),
                };
                text.push_str(&value);
            }
            text.push('}');
            serialized.push(text);
        }
        serialized.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        for line in serialized {
            hash.update(line);
            hash.update(b"\n");
        }
    }
    Ok(format!("{:x}", hash.finalize()))
}

struct Attachment {
    hash: String,
    size: Option<u64>,
}

fn attachment_refs(db: &Connection) -> Result<BTreeMap<String, Attachment>, AppError> {
    let mut attachments = BTreeMap::new();
    if !table_exists(db, "image_asset")? {
        return Ok(attachments);
    }
    let mut statement = db.prepare("SELECT original_ref,original_hash,byte_size,source,prepared_ref,prepared_hash FROM image_asset WHERE deleted_at IS NULL")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let prepared = row.get::<_, String>(3)? == "prepared";
        let size = row.get::<_, u64>(2)?;
        for (reference, digest, size) in [
            (0, 1, (!prepared).then_some(size)),
            (4, 5, prepared.then_some(size)),
        ] {
            let Some(name) = row.get::<_, Option<String>>(reference)?.filter(|s| !s.is_empty()) else { continue };
            let hash = row.get::<_, Option<String>>(digest)?.filter(|s| hash_valid(s)).ok_or_else(invalid)?;
            if !name.split_at_checked(36).is_some_and(|(id, suffix)| is_uuid_v4(id) && matches!(suffix, "-original.bin" | "-prepared.png"))
                || attachments.get(&name).is_some_and(|prior: &Attachment| prior.hash != hash)
            {
                return Err(invalid());
            }
            attachments.insert(name, Attachment { hash, size });
        }
        if attachments.len() > CONTENT_COUNT_LIMIT {
            return Err(AppError::new("BACKUP_LIMIT"));
        }
    }
    Ok(attachments)
}

fn verify_bytes(reference: &Attachment, data: &[u8]) -> Result<(), AppError> {
    let size = data.len() as u64;
    if size == 0 || size > ATTACHMENT_LIMIT || reference.size.is_some_and(|n| n != size)
        || format!("{:x}", Sha256::digest(data)) != reference.hash
    {
        return Err(invalid());
    }
    Ok(())
}

fn embed(db: &Connection, directory: &Path) -> Result<Vec<ManifestFile>, AppError> {
    db.execute_batch("CREATE TABLE backup_content (ref TEXT PRIMARY KEY, bytes BLOB NOT NULL) STRICT;")?;
    let mut files = Vec::new();
    let mut total = 0;
    let mut insert = db.prepare("INSERT INTO backup_content VALUES (?,?)")?;
    for (name, reference) in attachment_refs(db)? {
        let path = directory.join(&name);
        regular_path(&path).map_err(|_| invalid())?;
        let mut bytes = Vec::new();
        File::open(path).map_err(|_| invalid())?.take(ATTACHMENT_LIMIT + 1).read_to_end(&mut bytes).map_err(|_| invalid())?;
        verify_bytes(&reference, &bytes)?;
        let size = bytes.len() as u64;
        total += size;
        if total > CONTENT_LIMIT { return Err(AppError::new("BACKUP_LIMIT")); }
        insert.execute(rusqlite::params![name, bytes])?;
        files.push(ManifestFile { path: format!("attachments/{name}"), role: "attachment".into(), size, sha256: reference.hash, hash_mode: None });
    }
    Ok(files)
}

fn verify_attachments(db: &Connection, files: &[ManifestFile]) -> Result<(), AppError> {
    let refs = attachment_refs(db)?;
    let expected: BTreeMap<_, _> = files.iter().filter(|f| f.role == "attachment").map(|f| (f.path.as_str(), f)).collect();
    let count: usize = db.query_row("SELECT count(*) FROM backup_content", [], |row| row.get(0))?;
    if count != refs.len() || expected.len() != count || files.len() != count + 1 {
        return Err(invalid());
    }
    let mut total = 0;
    for (name, reference) in refs {
        let key = format!("attachments/{name}");
        let item = expected.get(key.as_str()).ok_or_else(invalid)?;
        if item.size > ATTACHMENT_LIMIT || item.sha256 != reference.hash { return Err(invalid()); }
        let bytes: Vec<u8> = db.query_row("SELECT bytes FROM backup_content WHERE ref=? AND length(bytes)=?", rusqlite::params![name, item.size], |row| row.get(0))?;
        verify_bytes(&reference, &bytes)?;
        total += item.size;
        if total > CONTENT_LIMIT { return Err(AppError::new("BACKUP_LIMIT")); }
    }
    Ok(())
}

fn open_container(path: &Path, readonly: bool) -> Result<Connection, AppError> {
    regular_path(path).map_err(|_| invalid())?;
    for name in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(name);
        match fs::symlink_metadata(sidecar) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(invalid()),
        }
    }
    let flags = if readonly { OpenFlags::SQLITE_OPEN_READ_ONLY } else { OpenFlags::SQLITE_OPEN_READ_WRITE };
    let db = Connection::open_with_flags(path, flags).map_err(|_| invalid())?;
    db.pragma_update(None, "trusted_schema", "OFF")?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    Ok(db)
}

pub(crate) fn inspect(path: &Path) -> Result<Inspection, AppError> {
    inspect_inner(path).map_err(|error| {
        if matches!(error.code(), "SCHEMA_TOO_NEW" | "SCHEMA_UNSUPPORTED" | "BACKUP_INVALID" | "BACKUP_LIMIT") {
            error
        } else {
            reason("BACKUP_INVALID", "UNREADABLE")
        }
    })
}

fn inspect_inner(path: &Path) -> Result<Inspection, AppError> {
    regular_path(path).map_err(|_| invalid())?;
    let metadata = fs::metadata(path).map_err(|_| reason("BACKUP_INVALID", "ARCHIVE_MISSING"))?;
    let byte_size = metadata.len();
    if !metadata.is_file() || !(512..=MAX_BACKUP_BYTES).contains(&byte_size) {
        return Err(reason("BACKUP_INVALID", "ARCHIVE_SIZE"));
    }
    let db = open_container(path, true)?;
    if !collect_integrity_violations(&db)?.is_empty() {
        return Err(reason("BACKUP_INVALID", "INTEGRITY"));
    }
    let raw: String = db.query_row("SELECT payload_json FROM backup_manifest WHERE id='manifest'", [], |row| row.get(0))?;
    let m: Manifest = serde_json::from_str(&raw).map_err(|_| invalid())?;
    let meta = read_app_meta(&db)?;
    verify_applied_checksums(&db, meta.schema_version)?;
    let (ledger, revision): (String, i64) = db.query_row("SELECT id,data_revision FROM ledger WHERE default_key='default'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if m.manifest_version != MANIFEST_VERSION || !is_uuid_v4(&m.backup_id) || m.ledger_id != ledger
        || !is_uuid_v4(&ledger) || !witness::canonical_instant(&m.created_at) || m.db_schema_version != meta.schema_version
        || m.contract_version != CONTRACT_VERSION || m.snapshot_revision != revision || !(0..=MAX_SAFE_INTEGER).contains(&revision)
        || m.files.is_empty() || m.files.len() > CONTENT_COUNT_LIMIT + 1
        || m.files.iter().filter(|f| f.role == "database").count() != 1
        || m.files.iter().any(|f| f.size == 0 || !hash_valid(&f.sha256)
            || match f.role.as_str() { "database" => f.path != "ledger.db", "attachment" => false, _ => true })
    {
        return Err(invalid());
    }
    if let Some(content) = m.content_version.as_deref() {
        let digest = database_digest(&db)?;
        let item = &m.files[0];
        if content != CONTENT_VERSION || item.role != "database" || item.hash_mode.as_deref() != Some(LOGICAL)
            || item.sha256 != digest || m.database_digest.as_deref() != Some(&digest)
        {
            return Err(reason("BACKUP_INVALID", "DATABASE_DIGEST"));
        }
        verify_attachments(&db, &m.files)?;
    } else if m.files.len() != 1 || table_exists(&db, "backup_content")? || !attachment_refs(&db)?.is_empty() {
        return Err(reason("BACKUP_INVALID", "DB_ONLY_ARCHIVE_HAS_ATTACHMENTS"));
    }
    let (payload_size, success) = witness::inspect(path, &m)?;
    let payload_size = payload_size.unwrap_or(byte_size);
    let page_size: u64 = db.pragma_query_value(None, "page_size", |r| r.get(0))?;
    let pages: u64 = db.pragma_query_value(None, "page_count", |r| r.get(0))?;
    if pages.checked_mul(page_size) != Some(payload_size) { return Err(invalid()); }
    Ok(Inspection { manifest: m, success, payload_size, byte_size })
}

pub(crate) struct TempArchive(pub PathBuf);

impl Drop for TempArchive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(witness::completion_path(&self.0));
    }
}

pub(super) fn create(ledger: &mut LedgerStore, layout: &StorageLayout, kind: &str, signer: Option<(&str, &SigningKey)>) -> Result<(TempArchive, Manifest, Option<witness::Preparation>), AppError> {
    ledger.assert_writable()?;
    regular_path(&layout.temp)?;
    let id = Uuid::new_v4().to_string();
    let temp = TempArchive(layout.temp.join(format!("backup-{id}.db")));
    let revision = ledger.revision()?;
    let source = ledger.import_context(true)?;
    let meta = read_app_meta(source.db)?;
    let target = temp.0.to_str().ok_or_else(|| AppError::new("BACKUP_FAILED"))?;
    source.db.execute("VACUUM INTO ?1", [target])?;
    let snapshot_size = fs::metadata(&temp.0).map_err(|_| AppError::new("BACKUP_FAILED"))?.len();
    let previous = open_container(&temp.0, false)?;
    let attachments = embed(&previous, source.directory)?;
    let digest = database_digest(&previous)?;
    let mut files = vec![ManifestFile { path: "ledger.db".into(), role: "database".into(), size: snapshot_size, sha256: digest.clone(), hash_mode: Some(LOGICAL.into()) }];
    files.extend(attachments);
    let manifest = Manifest { manifest_version: MANIFEST_VERSION.into(), backup_id: id, created_at: now_iso(),
        app_version: env!("CARGO_PKG_VERSION").into(), db_schema_version: meta.schema_version, contract_version: CONTRACT_VERSION.into(),
        ledger_id: source.ledger_id.into(), snapshot_revision: revision, files, warnings: Vec::new(), content_version: Some(CONTENT_VERSION.into()),
        database_digest: Some(digest), excludes: ["secrets","logs","datasets/state","datasets/images","datasets/artifacts","datasets/withdrawals.json","datasets/test-contacts.json"].map(str::to_owned).into(),
        success_version: signer.map(|_| PREPARED.to_owned()), backup_kind: Some(kind.into()), verification_key: signer.map(|(_, k)| witness::public_key(k)) };
    previous.execute_batch("CREATE TABLE backup_manifest (id TEXT PRIMARY KEY CHECK (id = 'manifest'), payload_json TEXT NOT NULL) STRICT;")?;
    previous.execute("INSERT INTO backup_manifest VALUES ('manifest',?)", [to_json(&manifest)?])?;
    if !collect_integrity_violations(&previous)?.is_empty() { return Err(AppError::new("BACKUP_FAILED")); }
    drop(previous);
    let preparation = signer.map(|(mutation, key)| witness::prepare(&temp.0, &manifest.backup_id, &manifest.ledger_id, mutation, &now_iso(), key)).transpose()?;
    inspect(&temp.0)?;
    Ok((temp, manifest, preparation))
}

pub(crate) fn copy_prefix(source: &Path, target: &Path, length: u64) -> Result<(), AppError> {
    regular_path(source)?;
    regular_path(target)?;
    if length > MAX_BACKUP_BYTES { return Err(AppError::new("BACKUP_LIMIT")); }
    let mut source = File::open(source).map_err(|_| invalid())?.take(length);
    let storage = |_| AppError::new("STORAGE_UNAVAILABLE");
    let mut target = OpenOptions::new().write(true).create_new(true).open(target).map_err(storage)?;
    if std::io::copy(&mut source, &mut target).map_err(storage)? != length { return Err(invalid()); }
    target.sync_all().map_err(storage)
}

pub(super) fn stage(source: &Path, destination: &Path, checked: &Inspection) -> Result<(), AppError> {
    copy_prefix(source, destination, checked.payload_size)?;
    let db = open_container(destination, false)?;
    if checked.manifest.content_version.is_some() {
        let directory = destination.with_file_name("attachments");
        regular_path(&directory)?;
        fs::create_dir(&directory).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
        for (name, reference) in attachment_refs(&db)? {
            let bytes: Vec<u8> = db.query_row("SELECT bytes FROM backup_content WHERE ref=? AND length(bytes)<=?", rusqlite::params![name, ATTACHMENT_LIMIT], |row| row.get(0))?;
            verify_bytes(&reference, &bytes)?;
            let mut file = OpenOptions::new().write(true).create_new(true).open(directory.join(name)).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
            file.write_all(&bytes).and_then(|_| file.sync_all()).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
        }
    }
    db.execute_batch("DROP TABLE IF EXISTS backup_content; DROP TABLE backup_manifest")?;
    Ok(())
}
