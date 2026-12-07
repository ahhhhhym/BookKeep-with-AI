use crate::db::active_pointer::regular_path;
use crate::db::sqlite::reason;
use crate::envelope::{is_uuid_v4, AppError};
use crate::ledger::store::archive_date;
use base64::{engine::general_purpose::STANDARD, Engine};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(super) const PREPARED: &str = "bk-prepared.v2";
pub(super) const COMPLETION: &str = "bk-completion.v2";
const SUCCESS: &str = "bk-success.v1";
const PREPARED_MAGIC: &[u8] = b"\nBK-PREPARED.v2\n";
const SUCCESS_MAGIC: &[u8] = b"\nBK-SUCCESS.v1\n";
pub(crate) const PORTABLE_MAGIC: &[u8] = b"\nBK-PORTABLE.v2\n";
const SPKI: &[u8] = &[0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00];
const MAX_FRAME: usize = 8192;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Success {
    pub(crate) version: String,
    pub(crate) backup_id: String,
    pub(crate) ledger_id: String,
    kind: String,
    pub(crate) mutation_id: String,
    pub(crate) succeeded_at: String,
    payload_hash: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Preparation {
    version: String,
    backup_id: String,
    ledger_id: String,
    kind: String,
    mutation_id: String,
    prepared_at: String,
    payload_hash: String,
}

#[derive(Deserialize, Serialize)]
struct Seal<T> {
    fact: T,
    signature: String,
}

fn invalid() -> AppError {
    AppError::new("BACKUP_INVALID")
}

fn size(file: &File) -> Result<u64, AppError> {
    let meta = file.metadata().map_err(|_| invalid())?;
    if !meta.is_file() {
        return Err(invalid());
    }
    Ok(meta.len())
}

pub(crate) fn file_hash(path: &Path, prefix: Option<u64>) -> Result<String, AppError> {
    regular_path(path).map_err(|_| invalid())?;
    let mut file = File::open(path).map_err(|_| invalid())?;
    let total = size(&file)?;
    let mut remaining = prefix.unwrap_or(total);
    let mut buffer = vec![0; 1024 * 1024];
    let mut hash = Sha256::new();
    if remaining > total {
        return Err(invalid());
    }
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..take]).map_err(|_| invalid())?;
        hash.update(&buffer[..take]);
        remaining -= take as u64;
    }
    if size(&file)? != total {
        return Err(invalid());
    }
    Ok(format!("{:x}", hash.finalize()))
}

pub(crate) fn read_frame(path: &Path, magic: &[u8]) -> Result<Option<(u64, Vec<u8>)>, AppError> {
    regular_path(path).map_err(|_| invalid())?;
    let mut file = File::open(path).map_err(|_| invalid())?;
    let total = size(&file)?;
    let len = total.min((MAX_FRAME + magic.len() + 4) as u64) as usize;
    let mut tail = vec![0; len];
    file.seek(SeekFrom::Start(total - len as u64)).map_err(|_| invalid())?;
    file.read_exact(&mut tail).map_err(|_| invalid())?;
    if !tail.ends_with(magic) {
        return Ok(None);
    }
    let end = len.checked_sub(magic.len() + 4).ok_or_else(invalid)?;
    let encoded_len = u32::from_be_bytes(tail[end..end + 4].try_into().unwrap()) as usize;
    let start = end.checked_sub(encoded_len).filter(|_| (1..=MAX_FRAME).contains(&encoded_len)).ok_or_else(invalid)?;
    let payload_size = total - len as u64 + start as u64;
    if payload_size < 512 {
        return Err(invalid());
    }
    Ok(Some((payload_size, tail[start..end].to_vec())))
}

pub(crate) fn append_frame(path: &Path, frame: &[u8], magic: &[u8]) -> Result<(), AppError> {
    let storage = |_| AppError::new("STORAGE_UNAVAILABLE");
    regular_path(path)?;
    if frame.is_empty() || frame.len() > MAX_FRAME {
        return Err(invalid());
    }
    let mut file = OpenOptions::new().append(true).open(path).map_err(storage)?;
    file.write_all(frame).map_err(storage)?;
    file.write_all(&(frame.len() as u32).to_be_bytes()).map_err(storage)?;
    file.write_all(magic).map_err(storage)?;
    file.sync_all().map_err(storage)
}

pub(crate) fn completion_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".completion.json");
    name.into()
}

pub(crate) fn read_completion(path: &Path) -> Result<Vec<u8>, AppError> {
    let sidecar = completion_path(path);
    regular_path(&sidecar).map_err(|_| invalid())?;
    let mut certificate = Vec::new();
    File::open(sidecar).map_err(|_| invalid())?.take(MAX_FRAME as u64 + 1).read_to_end(&mut certificate).map_err(|_| invalid())?;
    if certificate.is_empty() || certificate.len() > MAX_FRAME {
        return Err(invalid());
    }
    Ok(certificate)
}

pub(super) fn public_key(key: &SigningKey) -> String {
    let mut bytes = SPKI.to_vec();
    bytes.extend_from_slice(key.verifying_key().as_bytes());
    STANDARD.encode(bytes)
}

fn signed<T: Serialize>(fact: T, key: &SigningKey) -> Result<Vec<u8>, AppError> {
    let bytes = serde_json::to_vec(&fact).map_err(|_| invalid())?;
    let signature = STANDARD.encode(key.sign(&bytes).to_bytes());
    serde_json::to_vec(&Seal { fact, signature }).map_err(|_| invalid())
}

fn verified<T: DeserializeOwned + Serialize>(bytes: &[u8], key: &VerifyingKey) -> Result<T, AppError> {
    let seal: Seal<T> = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let signature = STANDARD.decode(seal.signature).map_err(|_| invalid())?;
    let signature = Signature::from_slice(&signature).map_err(|_| invalid())?;
    let bytes = serde_json::to_vec(&seal.fact).map_err(|_| invalid())?;
    key.verify(&bytes, &signature).map_err(|_| invalid())?;
    Ok(seal.fact)
}

pub(super) fn canonical_instant(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 24 && b[10] == b'T' && b[13] == b':' && b[16] == b':' && b[19] == b'.' && b[23] == b'Z'
        && value.get(..10).is_some_and(archive_date)
        && [(11, 13, 23), (14, 16, 59), (17, 19, 59), (20, 23, 999)].iter().all(|&(a, z, max)| {
            b[a..z].iter().all(u8::is_ascii_digit)
                && value[a..z].parse::<u32>().is_ok_and(|n| n <= max)
        })
}

pub(super) fn prepare(path: &Path, backup_id: &str, ledger_id: &str, mutation_id: &str, now: &str, key: &SigningKey) -> Result<Preparation, AppError> {
    let fact = Preparation {
        version: PREPARED.into(), backup_id: backup_id.into(), ledger_id: ledger_id.into(),
        kind: "manual".into(), mutation_id: mutation_id.into(), prepared_at: now.into(),
        payload_hash: file_hash(path, None)?,
    };
    append_frame(path, &signed(&fact, key)?, PREPARED_MAGIC)?;
    Ok(fact)
}

pub(super) fn completion(prepared: Preparation, archive_hash: String, now: &str, key: &SigningKey) -> Result<Vec<u8>, AppError> {
    if !canonical_instant(now) || now < prepared.prepared_at.as_str() {
        return Err(reason("BACKUP_FAILED", "COMPLETION_CLOCK_UNVERIFIED"));
    }
    signed(Success { version: COMPLETION.into(), backup_id: prepared.backup_id, ledger_id: prepared.ledger_id,
        kind: "manual".into(), mutation_id: prepared.mutation_id, succeeded_at: now.into(), payload_hash: archive_hash }, key)
}

pub(super) fn inspect(path: &Path, manifest: &super::Manifest) -> Result<(Option<u64>, Option<Success>), AppError> {
    let Some(version) = manifest.success_version.as_deref() else {
        if manifest.verification_key.is_some() || read_frame(path, PREPARED_MAGIC)?.is_some() || read_frame(path, SUCCESS_MAGIC)?.is_some() {
            return Err(invalid());
        }
        return Ok((None, None));
    };
    if manifest.backup_kind.as_deref() != Some("manual") {
        return Err(invalid());
    }
    let key = STANDARD.decode(manifest.verification_key.as_deref().ok_or_else(invalid)?).map_err(|_| invalid())?;
    let key_bytes = key.strip_prefix(SPKI).and_then(|raw| raw.try_into().ok()).ok_or_else(invalid)?;
    let key = VerifyingKey::from_bytes(key_bytes).map_err(|_| invalid())?;
    let bound = |backup_id: &str, ledger_id: &str, kind: &str, id: &str, at: &str| {
        backup_id == manifest.backup_id && is_uuid_v4(backup_id) && ledger_id == manifest.ledger_id && is_uuid_v4(ledger_id)
            && kind == "manual" && is_uuid_v4(id) && canonical_instant(at) && at >= manifest.created_at.as_str()
    };
    if version == SUCCESS {
        let (length, frame) = read_frame(path, SUCCESS_MAGIC)?.ok_or_else(|| reason("BACKUP_INVALID", "SUCCESS_WITNESS_MISSING"))?;
        let f: Success = verified(&frame, &key)?;
        if f.version != SUCCESS || !bound(&f.backup_id, &f.ledger_id, &f.kind, &f.mutation_id, &f.succeeded_at) || f.payload_hash != file_hash(path, Some(length))? {
            return Err(reason("BACKUP_INVALID", "SUCCESS_WITNESS_INVALID"));
        }
        return Ok((Some(length), Some(f)));
    }
    if version != PREPARED {
        return Err(invalid());
    }
    let (length, frame) = read_frame(path, PREPARED_MAGIC)?.ok_or_else(|| reason("BACKUP_INVALID", "PREPARATION_INVALID"))?;
    let p: Preparation = verified(&frame, &key)?;
    if p.version != PREPARED || !bound(&p.backup_id, &p.ledger_id, &p.kind, &p.mutation_id, &p.prepared_at)
        || p.payload_hash != file_hash(path, Some(length))? {
        return Err(reason("BACKUP_INVALID", "PREPARATION_INVALID"));
    }
    let success = (|| {
        let c: Success = verified(&read_completion(path)?, &key)?;
        if c.version != COMPLETION || !bound(&c.backup_id, &c.ledger_id, &c.kind, &c.mutation_id, &c.succeeded_at)
            || c.mutation_id != p.mutation_id || c.succeeded_at < p.prepared_at || c.payload_hash != file_hash(path, None)? {
            return Err(invalid());
        }
        Ok(c)
    })().ok();
    Ok((Some(length), success))
}
