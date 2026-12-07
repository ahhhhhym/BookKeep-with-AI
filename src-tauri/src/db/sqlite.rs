use crate::envelope::AppError;
use rusqlite::{ffi, Connection, OpenFlags, TransactionBehavior};
use serde_json::json;
use std::path::Path;
use std::time::Duration;

pub(crate) fn reason(code: &'static str, reason: &str) -> AppError {
    AppError::new(code).with_details(json!({"reason": reason}))
}

pub(crate) fn open_sqlite(path: &Path, readonly: bool) -> Result<Connection, AppError> {
    let flags = if readonly {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    configure(Connection::open_with_flags(path, flags)?, readonly)
}

pub(crate) fn create_sqlite(path: &Path) -> Result<Connection, AppError> {
    configure(Connection::open(path)?, false)
}

fn configure(db: Connection, readonly: bool) -> Result<Connection, AppError> {
    db.busy_timeout(Duration::from_millis(5_000))?;
    db.pragma_update(None, "foreign_keys", "ON")?;
    if !readonly {
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
    }
    db.pragma_update(None, "trusted_schema", "OFF")?;
    Ok(db)
}

pub(crate) fn run_in_transaction<T>(
    db: &mut Connection,
    run: impl FnOnce(&Connection) -> Result<T, AppError>,
) -> Result<T, AppError> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = run(&tx)?;
    tx.commit()?;
    Ok(result)
}

pub(crate) fn translate_sqlite_error(err: rusqlite::Error) -> AppError {
    let code = match err {
        rusqlite::Error::SqliteFailure(error, _) => Some(error.extended_code & 0xff),
        _ => None,
    };
    match code {
        Some(ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED) => reason("DB_BUSY", "SQLITE_BUSY"),
        Some(ffi::SQLITE_FULL) => reason("STORAGE_FULL", "SQLITE_FULL"),
        Some(ffi::SQLITE_CORRUPT | ffi::SQLITE_NOTADB) => {
            reason("INTEGRITY_ERROR", "SQLITE_CORRUPT")
        }
        Some(ffi::SQLITE_READONLY) => reason("STORAGE_UNAVAILABLE", "SQLITE_READONLY"),
        Some(ffi::SQLITE_CONSTRAINT) => reason("INTEGRITY_ERROR", "SQLITE_CONSTRAINT"),
        _ => reason("INTERNAL_ERROR", "SQLITE_ERROR"),
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(err: rusqlite::Error) -> Self {
        translate_sqlite_error(err)
    }
}

pub(crate) fn collect_integrity_violations(db: &Connection) -> Result<Vec<&'static str>, AppError> {
    let mut errors = Vec::new();
    let mut check = db.prepare("PRAGMA quick_check")?;
    let mut rows = check.query([])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(0)? != "ok" {
            errors.push("SQLITE_QUICK_CHECK");
            break;
        }
    }
    if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
        errors.push("SQLITE_FOREIGN_KEY_CHECK");
    }
    Ok(errors)
}
