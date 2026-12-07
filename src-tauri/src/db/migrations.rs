use super::active_pointer::regular_path;
use super::sqlite::{open_sqlite, reason, run_in_transaction};
use crate::envelope::{AppError, CONTRACT_VERSION};
use crate::ledger::now_iso;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::path::Path;
use uuid::Uuid;

pub(crate) const LATEST_SCHEMA_VERSION: i64 = 5;
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

pub(crate) const MIGRATIONS: [Migration; 5] = [
    Migration {
        version: 1,
        name: "initial-ledger-schema",
        sql: include_str!("sql/v1.sql"),
    },
    Migration {
        version: 2,
        name: "image-job-candidate",
        sql: include_str!("sql/v2.sql"),
    },
    Migration {
        version: 3,
        name: "atomic-candidate-review",
        sql: include_str!("sql/v3.sql"),
    },
    Migration {
        version: 4,
        name: "ledger-achievements-v1",
        sql: include_str!("sql/v4.sql"),
    },
    Migration {
        version: 5,
        name: "candidate-recoverable-deletion",
        sql: include_str!("sql/v5.sql"),
    },
];

pub(crate) fn migration_checksum(name: &str, sql: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(name);
    hash.update(b"\n");
    hash.update(sql);
    format!("{:x}", hash.finalize())
}

pub(crate) struct AppMeta {
    pub schema_version: i64,
    pub epoch: String,
    pub generation: String,
    pub state: String,
}

pub(crate) fn table_exists(db: &Connection, name: &str) -> Result<bool, AppError> {
    Ok(db
        .prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?")?
        .exists([name])?)
}

fn user_version(db: &Connection) -> Result<i64, AppError> {
    Ok(db.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

pub(crate) fn read_app_meta(db: &Connection) -> Result<AppMeta, AppError> {
    let (meta, contract) = db.query_row(
        "SELECT db_schema_version, data_epoch, active_generation, migration_state, contract_version
         FROM app_meta WHERE id='app'",
        [],
        |r| Ok((AppMeta { schema_version: r.get(0)?, epoch: r.get(1)?, generation: r.get(2)?, state: r.get(3)? }, r.get::<_, String>(4)?)),
    ).optional()?.ok_or_else(|| reason("INTEGRITY_ERROR", "APP_META_INVALID"))?;
    if contract != CONTRACT_VERSION {
        return Err(reason("SCHEMA_UNSUPPORTED", "DB_CONTRACT_MISMATCH"));
    }
    if meta.schema_version > LATEST_SCHEMA_VERSION {
        return Err(AppError::new("SCHEMA_TOO_NEW")
            .with_details(serde_json::json!({"reason":format!("DB_SCHEMA_{}", meta.schema_version), "step":"startup"})));
    }
    let user = user_version(db)?;
    if user > LATEST_SCHEMA_VERSION {
        return Err(reason("SCHEMA_TOO_NEW", "USER_VERSION_TOO_NEW"));
    }
    if user != meta.schema_version {
        return Err(reason("INTEGRITY_ERROR", "USER_VERSION_MISMATCH"));
    }
    if meta.schema_version < 1
        || !matches!(
            meta.state.as_str(),
            "clean" | "migrating" | "recovery_required"
        )
    {
        return Err(reason("INTEGRITY_ERROR", "APP_META_INVALID"));
    }
    Ok(meta)
}

pub(crate) fn verify_applied_checksums(db: &Connection, version: i64) -> Result<(), AppError> {
    if !table_exists(db, "migration_record")? {
        return Err(reason("INTEGRITY_ERROR", "SCHEMA_TABLES_MISSING"));
    }
    let mut stmt = db.prepare("SELECT to_version, checksum FROM migration_record WHERE status='completed' ORDER BY to_version")?;
    let mut rows = stmt.query([])?;
    let expected = MIGRATIONS
        .iter()
        .take_while(|migration| migration.version <= version);
    for migration in expected {
        let row = rows
            .next()?
            .ok_or_else(|| reason("INTEGRITY_ERROR", "MIGRATION_RECORD_MISSING"))?;
        let recorded_version: i64 = row.get(0)?;
        if recorded_version > version {
            return Err(reason("INTEGRITY_ERROR", "MIGRATION_RECORD_AHEAD"));
        }
        if recorded_version != migration.version {
            return Err(reason("INTEGRITY_ERROR", "MIGRATION_RECORD_MISSING"));
        }
        if row.get::<_, String>(1)? != migration_checksum(migration.name, migration.sql) {
            return Err(reason("INTEGRITY_ERROR", "MIGRATION_CHECKSUM_MISMATCH"));
        }
    }
    if rows.next()?.is_some() {
        return Err(reason("INTEGRITY_ERROR", "MIGRATION_RECORD_AHEAD"));
    }
    Ok(())
}

fn record(
    db: &Connection,
    migration: &Migration,
    backup_id: Option<&str>,
    error_code: Option<&str>,
) -> Result<(), AppError> {
    db.execute(
        "INSERT INTO migration_record
         (id, from_version, to_version, app_version, checksum, status, backup_id, error_code, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![Uuid::new_v4().to_string(), migration.version - 1, migration.version,
            APP_VERSION, migration_checksum(migration.name, migration.sql),
            if error_code.is_some() { "failed" } else { "completed" }, backup_id, error_code, now_iso()],
    )?;
    Ok(())
}

fn apply(db: &Connection, migration: &Migration, backup_id: Option<&str>) -> Result<(), AppError> {
    db.execute_batch(migration.sql)?;
    db.pragma_update(None, "user_version", migration.version)?;
    record(db, migration, backup_id, None)
}

pub(crate) fn initialize_database(
    db: &Connection,
    generation: &str,
    epoch: &str,
) -> Result<(), AppError> {
    if user_version(db)? != 0
        || db
            .prepare("SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'")?
            .exists([])?
    {
        return Err(reason("INTEGRITY_ERROR", "MISSING_APP_META"));
    }
    for migration in &MIGRATIONS {
        apply(db, migration, None)?;
    }
    let now = now_iso();
    db.execute(
        "INSERT INTO app_meta (id, db_schema_version, contract_version, data_epoch, active_generation,
            migration_state, last_migration_id, created_at, updated_at) VALUES ('app', ?, ?, ?, ?, 'clean', NULL, ?, ?)",
        params![LATEST_SCHEMA_VERSION, CONTRACT_VERSION, epoch, generation, now, now],
    )?;
    Ok(())
}

fn set_state(db: &Connection, state: &str) -> Result<(), AppError> {
    db.execute(
        "UPDATE app_meta SET migration_state=?, updated_at=? WHERE id='app'",
        params![state, now_iso()],
    )?;
    Ok(())
}

fn save_pre_migration_snapshot(database: &Path, backups: &Path) -> Result<String, AppError> {
    // The caller holds BEGIN IMMEDIATE. A second connection reads the unchanged schema and data.
    regular_path(backups)?;
    let id = Uuid::new_v4().to_string();
    let temporary = backups.join(format!("pre-migration-{id}.tmp"));
    let target = backups.join(format!("pre-migration-{id}.sqlite3"));
    let result = (|| {
        let db = open_sqlite(database, true)?;
        let path = temporary
            .to_str()
            .ok_or_else(|| AppError::new("BACKUP_FAILED"))?;
        db.execute("VACUUM INTO ?", [path])?;
        OpenOptions::new()
            .write(true)
            .open(&temporary)
            .and_then(|file| file.sync_all())
            .map_err(|_| AppError::new("BACKUP_FAILED"))?;
        fs::rename(&temporary, target).map_err(|_| AppError::new("BACKUP_FAILED"))?;
        Ok(id)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

pub(crate) fn migrate_database(
    db: &mut Connection,
    database: &Path,
    backups: &Path,
    generation: &str,
) -> Result<AppMeta, AppError> {
    let mut backup = None;
    loop {
        let finished = run_in_transaction(db, |db| {
            if !table_exists(db, "app_meta")? {
                return Err(reason("INTEGRITY_ERROR", "MISSING_APP_META"));
            }
            let mut meta = read_app_meta(db)?;
            verify_applied_checksums(db, meta.schema_version)?;
            if meta.state == "recovery_required" || meta.generation != generation {
                return Ok(Some(meta));
            }
            if meta.state == "migrating" {
                // SQLite rolls back an interrupted DDL transaction with its user_version update.
                set_state(db, "clean")?;
                meta.state = "clean".into();
            }
            if meta.schema_version == LATEST_SCHEMA_VERSION {
                return Ok(Some(meta));
            }
            let migration = &MIGRATIONS[meta.schema_version as usize];
            if backup.is_none() {
                match save_pre_migration_snapshot(database, backups) {
                    Ok(id) => backup = Some(id),
                    Err(_) => {
                        set_state(db, "recovery_required")?;
                        record(db, migration, None, Some("BACKUP_FAILED"))?;
                        meta.state = "recovery_required".into();
                        return Ok(Some(meta));
                    }
                }
            }
            db.execute_batch("SAVEPOINT apply_migration")?;
            let applied = (|| -> Result<(), AppError> {
                set_state(db, "migrating")?;
                apply(db, migration, backup.as_deref())?;
                db.execute(
                    "UPDATE app_meta SET db_schema_version=?, migration_state='clean', last_migration_id=?, updated_at=? WHERE id='app'",
                    params![migration.version, migration.name, now_iso()],
                )?;
                Ok(())
            })();
            if applied.is_err() {
                db.execute_batch("ROLLBACK TO apply_migration; RELEASE apply_migration")?;
                set_state(db, "recovery_required")?;
                record(db, migration, backup.as_deref(), Some("MIGRATION_FAILED"))?;
                meta.state = "recovery_required".into();
                return Ok(Some(meta));
            }
            db.execute_batch("RELEASE apply_migration")?;
            Ok(None)
        })?;
        if let Some(meta) = finished {
            return Ok(meta);
        }
    }
}
