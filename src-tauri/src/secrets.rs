use crate::db::active_pointer::regular_path;
use crate::envelope::{valid_secret, validate_secret, AppError, MAX_SAFE_INTEGER};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const FILE_LIMIT: usize = 16_384;

pub(crate) trait SecretEncryption: Send {
    fn is_encryption_available(&self) -> bool;
    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, ()>;
    fn decrypt(&self, cipher: &[u8]) -> Result<String, ()>;
}

pub(crate) struct DpapiEncryption;

impl SecretEncryption for DpapiEncryption {
    fn is_encryption_available(&self) -> bool {
        #[cfg(windows)]
        {
            static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *AVAILABLE.get_or_init(|| {
                let sample = "BookKeepAI DPAPI availability";
                self.encrypt(sample)
                    .and_then(|cipher| self.decrypt(&cipher))
                    .is_ok_and(|plain| plain == sample)
            })
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn encrypt(&self, plain: &str) -> Result<Vec<u8>, ()> {
        dpapi(plain.as_bytes(), false)
    }

    fn decrypt(&self, cipher: &[u8]) -> Result<String, ()> {
        String::from_utf8(dpapi(cipher, true)?).map_err(|_| ())
    }
}

#[cfg(not(windows))]
fn dpapi(_: &[u8], _: bool) -> Result<Vec<u8>, ()> {
    Err(())
}

#[cfg(windows)]
fn dpapi(bytes: &[u8], decrypt: bool) -> Result<Vec<u8>, ()> {
    use std::{ptr, slice};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len().try_into().map_err(|_| ())?,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    // DPAPI consumes the input during the call and allocates the output with LocalAlloc.
    unsafe {
        let ok = if decrypt {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptProtectData(
                &input,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if output.pbData.is_null() {
            return Err(());
        }
        let result = if ok != 0 && output.cbData != 0 {
            let buffer = slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
            let result = buffer.to_vec();
            if decrypt {
                for byte in buffer {
                    ptr::write_volatile(byte, 0);
                }
            }
            Ok(result)
        } else {
            Err(())
        };
        LocalFree(output.pbData.cast());
        result
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SecretMode {
    Absent,
    Encrypted,
    Session,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SecretStatusView {
    pub configured: bool,
    pub mode: SecretMode,
    pub encryption_available: bool,
    pub version: i64,
    pub last_error_code: Option<&'static str>,
}

#[derive(Clone, Serialize)]
pub(crate) struct SecretSaveResult {
    configured: bool,
    mode: SecretMode,
    version: i64,
}

pub(crate) struct SecretStore {
    file: Option<PathBuf>,
    encryption: Box<dyn SecretEncryption>,
    mode: SecretMode,
    session: Option<String>,
    version: i64,
    unreadable: bool,
    receipts: HashMap<String, SecretSaveResult>,
}

impl SecretStore {
    pub(crate) fn new(directory: Option<&Path>, encryption: Box<dyn SecretEncryption>) -> Self {
        let mut store = Self {
            file: directory.map(|dir| dir.join("deepseek.secret.json")),
            encryption,
            mode: SecretMode::Absent,
            session: None,
            version: 0,
            unreadable: false,
            receipts: HashMap::new(),
        };
        let load = (|| -> Result<(), ()> {
            if let Some(file) = &store.file {
                regular_path(file).map_err(|_| ())?;
                if !file.try_exists().map_err(|_| ())? {
                    return Ok(());
                }
                let value = read_record(file)?;
                store.version =
                    crate::envelope::safe_integer(&value["version"], 0, MAX_SAFE_INTEGER)
                        .ok_or(())?;
                store.mode = match value["mode"].as_str() {
                    Some("absent") => SecretMode::Absent,
                    Some("encrypted") => SecretMode::Encrypted,
                    _ => {
                        store.version = 0;
                        return Err(());
                    }
                };
                if store.mode == SecretMode::Encrypted {
                    store.decrypt_record(&value, store.version)?;
                }
            }
            Ok(())
        })();
        store.unreadable = load.is_err();
        store
    }

    pub(crate) fn status(&self) -> SecretStatusView {
        SecretStatusView {
            configured: !self.unreadable && self.mode != SecretMode::Absent,
            mode: self.mode,
            encryption_available: self.encryption.is_encryption_available(),
            version: self.version,
            last_error_code: self.unreadable.then_some("SECRET_UNREADABLE"),
        }
    }

    fn decrypt_record(&self, value: &Value, version: i64) -> Result<String, ()> {
        if !self.encryption.is_encryption_available()
            || value["mode"] != "encrypted"
            || crate::envelope::safe_integer(&value["version"], 0, MAX_SAFE_INTEGER)
                != Some(version)
        {
            return Err(());
        }
        let blob = value["blob"]
            .as_str()
            .filter(|blob| !blob.is_empty())
            .ok_or(())?;
        let plain = self
            .encryption
            .decrypt(&STANDARD.decode(blob).map_err(|_| ())?)?;
        if valid_secret(&plain) {
            Ok(plain)
        } else {
            Err(())
        }
    }

    pub(crate) fn read_for_provider(&mut self) -> Result<String, AppError> {
        let unreadable = || AppError::new("SECRET_UNREADABLE");
        if self.unreadable {
            return Err(unreadable());
        }
        match self.mode {
            SecretMode::Absent => Err(AppError::new("SECRET_REQUIRED")),
            SecretMode::Session => self.session.clone().ok_or_else(AppError::unexpected),
            SecretMode::Encrypted => {
                let result = self
                    .file
                    .as_deref()
                    .ok_or(())
                    .and_then(read_record)
                    .and_then(|record| self.decrypt_record(&record, self.version));
                result.map_err(|()| {
                    self.unreadable = true;
                    unreadable()
                })
            }
        }
    }

    pub(crate) fn save(
        &mut self,
        input: &serde_json::Map<String, Value>,
        mutation_id: &str,
    ) -> Result<SecretSaveResult, AppError> {
        if let Some(receipt) = self.receipts.get(mutation_id) {
            return Ok(receipt.clone());
        }
        if self.receipts.len() >= 1000 {
            return Err(AppError::new("SECRET_RATE_LIMIT"));
        }
        if crate::envelope::safe_integer(&input["expectedVersion"], 0, MAX_SAFE_INTEGER)
            != Some(self.version)
        {
            return Err(AppError::new("VERSION_CONFLICT")
                .with_details(json!({"currentVersion": self.version})));
        }
        if self.version == MAX_SAFE_INTEGER {
            return Err(AppError::new("VERSION_EXHAUSTED"));
        }
        let remove = input["action"] == "remove";
        if self.unreadable && !remove {
            return Err(AppError::new("SECRET_UNREADABLE"));
        }
        let plain = if remove {
            None
        } else {
            Some(validate_secret(&input["secret"])?)
        };
        let version = self.version + 1;
        let mut mode = if remove {
            SecretMode::Absent
        } else {
            SecretMode::Session
        };
        let mut blob = None;
        if let Some(plain) = plain.filter(|_| {
            input["persistence"] == "encrypted" && self.encryption.is_encryption_available()
        }) {
            if let Ok(cipher) = self.encryption.encrypt(plain) {
                if !cipher.is_empty() && self.encryption.decrypt(&cipher).as_deref() == Ok(plain) {
                    let encoded = STANDARD.encode(cipher);
                    if encoded.len() + 128 <= FILE_LIMIT {
                        mode = SecretMode::Encrypted;
                        blob = Some(encoded);
                    }
                }
            }
        }
        let file = self.file.as_deref().ok_or_else(storage)?;
        let parent = file.parent().ok_or_else(storage)?;
        regular_path(file).map_err(|_| storage())?;
        fs::create_dir_all(parent).map_err(|_| storage())?;
        let record = json!({"version":version,"mode":if blob.is_some() {"encrypted"} else {"absent"},"blob":blob});
        let bytes = serde_json::to_vec(&record).map_err(|_| storage())?;
        atomic_write(file, &bytes, |tmp| {
            let actual = read_record(tmp).map_err(|_| storage())?;
            if actual != record
                || (blob.is_some()
                    && self.decrypt_record(&actual, version).as_deref().ok() != plain)
            {
                return Err(storage());
            }
            Ok(())
        })?;

        self.mode = mode;
        self.version = version;
        self.unreadable = false;
        self.session = plain
            .filter(|_| mode == SecretMode::Session)
            .map(str::to_owned);
        let receipt = SecretSaveResult {
            configured: mode != SecretMode::Absent,
            mode,
            version,
        };
        self.receipts
            .insert(mutation_id.to_owned(), receipt.clone());
        Ok(receipt)
    }
}

fn storage() -> AppError {
    AppError::new("STORAGE_UNAVAILABLE")
}

fn read_record(path: &Path) -> Result<Value, ()> {
    regular_path(path).map_err(|_| ())?;
    serde_json::from_slice(&read_bounded(path, FILE_LIMIT).map_err(|_| ())?).map_err(|_| ())
}

// A distinct size error lets callers use the appropriate public domain error.
pub(crate) enum BoundedReadError {
    Io(io::Error),
    Limit,
}

pub(crate) fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, BoundedReadError> {
    let file = open_plain_file(path).map_err(BoundedReadError::Io)?;
    let metadata = file.metadata().map_err(BoundedReadError::Io)?;
    if !metadata.is_file() {
        return Err(BoundedReadError::Io(io::Error::from(
            io::ErrorKind::InvalidInput,
        )));
    }
    let size = metadata.len();
    if size > limit as u64 {
        return Err(BoundedReadError::Limit);
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1)
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() as u64 > size {
        return Err(BoundedReadError::Limit);
    }
    Ok(bytes)
}

fn open_plain_file(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const REPARSE_POINT: u32 = 0x400;
        let file = options.custom_flags(OPEN_REPARSE_POINT).open(path)?;
        if file.metadata()?.file_attributes() & REPARSE_POINT != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    options.open(path)
}

pub(crate) fn atomic_write(
    file: &Path,
    bytes: &[u8],
    check: impl FnOnce(&Path) -> Result<(), AppError>,
) -> Result<(), AppError> {
    regular_path(file).map_err(|_| storage())?;
    let name = file
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(storage)?;
    let tmp = file.with_file_name(format!("{name}.{}.tmp", Uuid::new_v4()));
    let mut handle = File::create_new(&tmp).map_err(|_| storage())?;
    let result = (|| {
        handle
            .write_all(bytes)
            .and_then(|()| handle.sync_all())
            .map_err(|_| storage())?;
        drop(handle);
        check(&tmp)?;
        regular_path(file).map_err(|_| storage())?;
        fs::rename(&tmp, file).map_err(|_| storage())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::appearance::tests::TestDir;

    pub(crate) struct MockEncryption(pub bool);

    impl SecretEncryption for MockEncryption {
        fn is_encryption_available(&self) -> bool {
            self.0
        }
        fn encrypt(&self, plain: &str) -> Result<Vec<u8>, ()> {
            Ok([
                b"test:".as_slice(),
                &plain.bytes().map(|n| n ^ 0x80).collect::<Vec<_>>(),
            ]
            .concat())
        }
        fn decrypt(&self, cipher: &[u8]) -> Result<String, ()> {
            String::from_utf8(
                cipher
                    .strip_prefix(b"test:")
                    .ok_or(())?
                    .iter()
                    .map(|n| n ^ 0x80)
                    .collect(),
            )
            .map_err(|_| ())
        }
    }

    fn save(version: i64, value: &str) -> serde_json::Map<String, Value> {
        json!({"action":"save","expectedVersion":version,"persistence":"encrypted","secret":value})
            .as_object()
            .unwrap()
            .clone()
    }

    #[test]
    fn encrypted_reopen_replay_version_and_validation() {
        let dir = TestDir::new();
        let mut store = SecretStore::new(Some(&dir.0), Box::new(MockEncryption(true)));
        assert_eq!(
            store
                .save(&save(0, "wrong key"), "invalid")
                .err()
                .unwrap()
                .code(),
            "SECRET_INVALID"
        );
        let first = store.save(&save(0, "fixture-key"), "first").unwrap();
        assert_eq!(
            json!(first),
            json!(store.save(&save(0, "different"), "first").unwrap())
        );
        let conflict = store
            .save(&save(0, "fixture-key"), "other")
            .err()
            .unwrap()
            .to_payload();
        assert_eq!(conflict.code, "VERSION_CONFLICT");
        assert_eq!(conflict.details["currentVersion"], 1);
        let mut reopened = SecretStore::new(Some(&dir.0), Box::new(MockEncryption(true)));
        assert_eq!(reopened.read_for_provider().unwrap(), "fixture-key");
        assert!(!fs::read_to_string(dir.0.join("deepseek.secret.json"))
            .unwrap()
            .contains("fixture-key"));
    }

    #[test]
    fn unavailable_encryption_keeps_session_and_persists_only_version() {
        let dir = TestDir::new();
        let mut store = SecretStore::new(Some(&dir.0), Box::new(MockEncryption(false)));
        assert_eq!(
            json!(store.save(&save(0, "fixture-key"), "key").unwrap())["mode"],
            "session"
        );
        assert_eq!(store.read_for_provider().unwrap(), "fixture-key");
        let reopened = SecretStore::new(Some(&dir.0), Box::new(MockEncryption(false)));
        assert_eq!(json!(reopened.status())["mode"], "absent");
        assert_eq!(reopened.status().version, 1);
        assert!(!fs::read_to_string(dir.0.join("deepseek.secret.json"))
            .unwrap()
            .contains("fixture-key"));
    }

    #[test]
    fn legacy_unreadable_record_can_be_removed_then_replaced() {
        let dir = TestDir::new();
        fs::write(
            dir.0.join("deepseek.secret.json"),
            r#"{"version":7,"mode":"encrypted","blob":"djEw"}"#,
        )
        .unwrap();
        let mut store = SecretStore::new(Some(&dir.0), Box::new(MockEncryption(true)));
        assert_eq!(store.status().last_error_code, Some("SECRET_UNREADABLE"));
        assert!(!store.status().configured);
        assert_eq!(
            store.read_for_provider().unwrap_err().code(),
            "SECRET_UNREADABLE"
        );
        assert_eq!(
            store.save(&save(7, "key"), "first").err().unwrap().code(),
            "SECRET_UNREADABLE"
        );
        let remove = json!({"action":"remove","expectedVersion":7});
        store.save(remove.as_object().unwrap(), "remove").unwrap();
        store.save(&save(8, "key"), "new").unwrap();
        assert_eq!(store.read_for_provider().unwrap(), "key");
    }

    struct FailingEncryption;

    impl SecretEncryption for FailingEncryption {
        fn is_encryption_available(&self) -> bool {
            true
        }
        fn encrypt(&self, _: &str) -> Result<Vec<u8>, ()> {
            Err(())
        }
        fn decrypt(&self, _: &[u8]) -> Result<String, ()> {
            Err(())
        }
    }

    #[test]
    fn encryption_failure_keeps_session_and_receipt_cap_preserves_replay() {
        let dir = TestDir::new();
        let mut store = SecretStore::new(Some(&dir.0), Box::new(FailingEncryption));
        let key = "fixture-only-key";
        let result = store.save(&save(0, key), "original").unwrap();
        assert_eq!(json!(result)["mode"], "session");
        assert_eq!(store.read_for_provider().unwrap(), key);
        let persisted = read_record(&dir.0.join("deepseek.secret.json")).unwrap();
        assert_eq!(persisted, json!({"version":1,"mode":"absent","blob":null}));
        for n in 1..1000 {
            store.receipts.insert(n.to_string(), result.clone());
        }
        assert_eq!(
            store.save(&save(1, key), "new").err().unwrap().code(),
            "SECRET_RATE_LIMIT"
        );
        assert_eq!(
            json!(store.save(&save(0, key), "original").unwrap()),
            json!(result)
        );
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trip_for_current_windows_user() {
        let engine = DpapiEncryption;
        let plain = "bookkeep-dpapi-test-key";
        let cipher = engine.encrypt(plain).unwrap();
        assert_ne!(cipher, plain.as_bytes());
        assert_eq!(engine.decrypt(&cipher).unwrap(), plain);
        assert!(engine.decrypt(b"invalid-cipher").is_err());
    }
}
