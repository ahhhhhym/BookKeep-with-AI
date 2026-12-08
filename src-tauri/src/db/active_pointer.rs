use super::sqlite::reason;
use crate::envelope::{is_uuid_v4, AppError};
use crate::paths::StorageLayout;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) const ACTIVE_POINTER_VERSION: &str = "bk-active.v1";

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActivePointer {
    pub manifest_version: String,
    pub generation_id: String,
    pub db_schema_version: i64,
    pub ledger_id: Option<String>,
    pub data_epoch: Option<String>,
    pub activated_at: String,
    pub previous_generation_id: Option<String>,
    pub restore_id: Option<String>,
}

impl ActivePointer {
    pub(crate) fn database_path(&self, layout: &StorageLayout) -> PathBuf {
        layout
            .data
            .join("generations")
            .join(&self.generation_id)
            .join("ledger.db")
    }
}

pub(crate) fn regular_path(path: &Path) -> Result<(), AppError> {
    for part in path.ancestors() {
        match fs::symlink_metadata(part) {
            Ok(metadata) => {
                #[cfg(windows)]
                let linked = {
                    use std::os::windows::fs::MetadataExt;
                    metadata.file_attributes() & 0x400 != 0
                };
                #[cfg(not(windows))]
                let linked = metadata.file_type().is_symlink();
                if linked {
                    return Err(reason("RECOVERY_REQUIRED", "STORAGE_PATH_INVALID"));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(AppError::new("STORAGE_UNAVAILABLE")),
        }
    }
    Ok(())
}

pub(crate) fn read_active_pointer(
    layout: &StorageLayout,
) -> Result<Option<ActivePointer>, AppError> {
    let path = layout.data.join("active.json");
    regular_path(&path)?;
    let invalid = || reason("RECOVERY_REQUIRED", "ACTIVE_POINTER_INVALID");
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return match fs::read_dir(layout.data.join("generations")) {
                Ok(mut entries) => match entries.next() {
                    Some(Ok(_)) => Err(reason("RECOVERY_REQUIRED", "ACTIVE_POINTER_MISSING")),
                    Some(Err(_)) => Err(AppError::new("STORAGE_UNAVAILABLE")),
                    None => Ok(None),
                },
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
                Err(_) => Err(AppError::new("STORAGE_UNAVAILABLE")),
            };
        }
        Err(_) => return Err(invalid()),
    };
    let mut value: Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    let fields = value.as_object_mut().ok_or_else(invalid)?;
    for field in ["ledgerId", "dataEpoch", "previousGenerationId", "restoreId"] {
        if !fields.contains_key(field) {
            return Err(invalid());
        }
    }
    let schema = fields
        .get("dbSchemaVersion")
        .and_then(Value::as_f64)
        .filter(|n| n.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(n))
        .ok_or_else(invalid)?;
    fields.insert("dbSchemaVersion".into(), json!(schema as i64));
    let pointer: ActivePointer = serde_json::from_value(value).map_err(|_| invalid())?;
    if pointer.manifest_version != ACTIVE_POINTER_VERSION || !is_uuid_v4(&pointer.generation_id) {
        return Err(invalid());
    }
    let database = pointer.database_path(layout);
    regular_path(&database)?;
    if !database.is_file() {
        return Err(invalid());
    }
    Ok(Some(pointer))
}

pub(crate) fn write_active_pointer(
    layout: &StorageLayout,
    pointer: &ActivePointer,
    initial: bool,
) -> Result<(), AppError> {
    let target = layout.data.join("active.json");
    regular_path(&target)?;
    let temporary = layout.data.join(format!("active.{}.tmp", Uuid::new_v4()));
    let mut bytes = serde_json::to_vec_pretty(pointer).map_err(|_| AppError::unexpected())?;
    bytes.push(b'\n');
    let write = || -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        if initial {
            // Publish without replacing a pointer created by a concurrent first launch.
            fs::hard_link(&temporary, &target)
        } else {
            fs::rename(&temporary, &target)
        }
    };
    let result = write();
    let _ = fs::remove_file(&temporary);
    result.map_err(|e| {
        if e.kind() == ErrorKind::AlreadyExists {
            reason("RECOVERY_REQUIRED", "ACTIVE_POINTER_ALREADY_EXISTS")
        } else {
            AppError::new("STORAGE_UNAVAILABLE")
        }
    })
}
