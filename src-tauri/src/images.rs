use crate::db::{active_pointer::regular_path, sqlite::run_in_transaction};
use crate::envelope::{is_uuid_v4, safe_integer, AppError, MAX_SAFE_INTEGER};
use crate::ledger::store::{hash_import_payload, ImportContext, LedgerStore};
use crate::ledger::{iso_utc, now_iso, now_millis};
use crate::paths::is_unc_or_device_path;
use crate::provider_transport::MAX_IMAGE_BYTES;
use crate::secrets::{atomic_write, read_bounded, BoundedReadError};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{
    DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat, ImageReader,
    RgbaImage,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Cursor, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

const STAGE_MAX_FILES: usize = 60;
const STAGE_MAX_BYTES: u64 = 200 * 1024 * 1024;
const TOKEN_TTL: i64 = 300_000;
const MAX_BATCH: usize = 20;
const MAX_MASKS: usize = 50;
const MAX_DIMENSION: u32 = 8192;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

fn error(code: &'static str) -> AppError {
    AppError::new(code)
}
fn storage() -> AppError {
    error("STORAGE_UNAVAILABLE")
}
fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

struct InspectedImage {
    pixels: RgbaImage,
    png: Vec<u8>,
}

fn inspect_image(bytes: &[u8]) -> Result<InspectedImage, AppError> {
    if !(1..=MAX_IMAGE_BYTES).contains(&bytes.len()) {
        return Err(error("IMAGE_TOO_LARGE"));
    }

    let format = if bytes.starts_with(PNG_SIGNATURE) {
        if bytes.get(12..16) == Some(b"IHDR") && bytes.len() >= 24 {
            let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
            let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
            dimensions(width, height)?;
        }
        check_frames(bytes, false)?;
        ImageFormat::Png
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        ImageFormat::Jpeg
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        check_frames(bytes, true)?;
        ImageFormat::WebP
    } else {
        return Err(error("IMAGE_FORMAT"));
    };

    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(decode_error)?;
    let (width, height) = decoder.dimensions();
    dimensions(width, height)?;
    // The decoder returns stored pixel orientation. No orientation or profile is applied.
    let pixels = DynamicImage::from_decoder(decoder)
        .map_err(decode_error)?
        .into_rgba8();
    let png = encode_png(&pixels)?;
    Ok(InspectedImage { pixels, png })
}

fn dimensions(width: u32, height: u32) -> Result<(), AppError> {
    if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
        return Err(error("IMAGE_DIMENSION"));
    }
    Ok(())
}

fn decode_error(err: image::ImageError) -> AppError {
    if let image::ImageError::Limits(limit) = &err {
        if matches!(limit.kind(), image::error::LimitErrorKind::DimensionError) {
            return error("IMAGE_DIMENSION");
        }
    }
    error("IMAGE_DECODE")
}

fn check_frames(bytes: &[u8], webp: bool) -> Result<(), AppError> {
    let mut chunks = if webp { &bytes[12..] } else { &bytes[8..] };
    let mut webp_frames = 0;
    while chunks.len() >= 8 {
        let (tag, length) = if webp {
            (
                &chunks[..4],
                u32::from_le_bytes(chunks[4..8].try_into().unwrap()),
            )
        } else {
            (
                &chunks[4..8],
                u32::from_be_bytes(chunks[..4].try_into().unwrap()),
            )
        };
        let length = length as usize;
        let end = 8_usize
            .checked_add(length)
            .ok_or_else(|| error("IMAGE_DECODE"))?;
        if end > chunks.len() {
            break;
        } // The decoder reports malformed chunks.
        if webp && tag == b"ANMF" {
            webp_frames += 1;
            if webp_frames > 1 {
                return Err(error("IMAGE_DIMENSION"));
            }
        }
        if !webp
            && tag == b"acTL"
            && length == 8
            && u32::from_be_bytes(chunks[8..12].try_into().unwrap()) > 1
        {
            return Err(error("IMAGE_DIMENSION"));
        }
        if !webp && tag == b"IEND" {
            break;
        }
        let next = end + if webp { length % 2 } else { 4 };
        let Some(rest) = chunks.get(next..) else {
            break;
        };
        chunks = rest;
    }
    Ok(())
}

#[derive(Default)]
struct PngBuffer {
    bytes: Vec<u8>,
    limit_exceeded: bool,
}

impl Write for PngBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_IMAGE_BYTES - self.bytes.len() {
            self.limit_exceeded = true;
            return Err(io::Error::other("PNG output limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_png(pixels: &RgbaImage) -> Result<Vec<u8>, AppError> {
    let mut output = PngBuffer::default();
    let result =
        PngEncoder::new_with_quality(&mut output, CompressionType::Best, FilterType::Adaptive)
            .write_image(
                pixels.as_raw(),
                pixels.width(),
                pixels.height(),
                ExtendedColorType::Rgba8,
            );
    if output.limit_exceeded {
        return Err(error("IMAGE_TOO_LARGE"));
    }
    result.map_err(|_| error("IMAGE_DECODE"))?;
    Ok(output.bytes)
}

#[derive(Clone, Copy, Serialize)]
struct Rect {
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

impl Rect {
    fn parse(raw: &Value) -> Option<Self> {
        if raw.as_object()?.len() != 4 {
            return None;
        }
        let [Some(x), Some(y), Some(width), Some(height)] = ["x", "y", "width", "height"]
            .map(|key| safe_integer(&raw[key], 0, MAX_SAFE_INTEGER).map(|n| n as u64))
        else {
            return None;
        };
        (width > 0 && height > 0).then_some(Self {
            x,
            y,
            width,
            height,
        })
    }

    fn fits(self, width: u64, height: u64) -> bool {
        self.width > 0
            && self.height > 0
            && self.x + self.width <= width
            && self.y + self.height <= height
    }
}

pub(crate) fn valid_rect(value: &Value) -> bool {
    Rect::parse(value).is_some()
}

fn transform(pixels: RgbaImage, crop: Rect, masks: &[Rect]) -> Result<Vec<u8>, AppError> {
    if !crop.fits(pixels.width().into(), pixels.height().into())
        || masks.len() > MAX_MASKS
        || masks.iter().any(|mask| !mask.fits(crop.width, crop.height))
    {
        return Err(error("IMAGE_REGION_INVALID"));
    }
    let mut output =
        if crop.width == u64::from(pixels.width()) && crop.height == u64::from(pixels.height()) {
            pixels
        } else {
            image::imageops::crop_imm(
                &pixels,
                crop.x as u32,
                crop.y as u32,
                crop.width as u32,
                crop.height as u32,
            )
            .to_image()
        };
    if !masks.is_empty() {
        let mut masks = masks.to_vec();
        masks.sort_unstable_by_key(|mask| mask.x);
        let stride = output.width() as usize * 4;
        // Each pixel is overwritten at most once, including overlapping masks.
        let samples = output.as_flat_samples_mut().samples;
        for (y, row) in samples.chunks_exact_mut(stride).enumerate() {
            let mut painted_until = 0;
            for mask in &masks {
                let y = y as u64;
                if y < mask.y || y >= mask.y + mask.height {
                    continue;
                }
                let left = mask.x.max(painted_until);
                let right = mask.x + mask.width;
                if left < right {
                    for pixel in row[left as usize * 4..right as usize * 4].chunks_exact_mut(4) {
                        pixel.copy_from_slice(&[0, 0, 0, 255]);
                    }
                    painted_until = right;
                }
            }
        }
    }
    encode_png(&output)
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SelectionSource {
    Selection,
    Drop,
}

impl SelectionSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Drop => "drop",
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stage {
    owner: Value,
    epoch: String,
    x: i64,
    source: SelectionSource,
    error_code: Option<String>,
    consumed: bool,
}

struct StagedImage {
    source: SelectionSource,
    bytes: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Variant {
    Original,
    Prepared,
}

impl Variant {
    fn from_value(value: &Value) -> Result<Self, AppError> {
        match value.as_str() {
            Some("original") => Ok(Self::Original),
            Some("prepared") => Ok(Self::Prepared),
            _ => Err(AppError::unexpected()),
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Original => "original.bin",
            Self::Prepared => "prepared.png",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Asset {
    id: String,
    version: i64,
    original_hash: String,
    prepared_hash: Option<String>,
    width: u32,
    height: u32,
    byte_size: u64,
    original_retained: bool,
    parent_asset_id: Option<String>,
    source: String,
    created_at: String,
    #[serde(skip)]
    retention: String,
    #[serde(skip)]
    original_ref: Option<String>,
    #[serde(skip)]
    prepared_ref: Option<String>,
}

impl Asset {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            version: row.get("version")?,
            original_hash: row.get("original_hash")?,
            prepared_hash: row.get("prepared_hash")?,
            width: row.get("width")?,
            height: row.get("height")?,
            byte_size: row.get("byte_size")?,
            original_retained: row.get("original_retained")?,
            parent_asset_id: row.get("parent_asset_id")?,
            source: row.get("source")?,
            created_at: row.get("created_at")?,
            retention: row.get("retention")?,
            original_ref: row.get("original_ref")?,
            prepared_ref: row.get("prepared_ref")?,
        })
    }

    fn reference(&self, variant: Variant) -> Option<&str> {
        match variant {
            Variant::Original => self.original_ref.as_deref(),
            Variant::Prepared => self.prepared_ref.as_deref(),
        }
    }

    fn file(&self, root: &Path, variant: Variant) -> Result<PathBuf, AppError> {
        let reference = self
            .reference(variant)
            .ok_or_else(|| error("ARTIFACT_MISSING"))?;
        if !is_uuid_v4(&self.id) || reference != format!("{}-{}", self.id, variant.suffix()) {
            return Err(error("PERMISSION_DENIED"));
        }
        safe(root, reference)
    }

    fn checked_bytes(&self, root: &Path, variant: Variant) -> Result<Vec<u8>, AppError> {
        let path = self.file(root, variant)?;
        let bytes = read_artifact(&path, MAX_IMAGE_BYTES)?;
        let expected = match variant {
            Variant::Original => Some(self.original_hash.as_str()),
            Variant::Prepared => self.prepared_hash.as_deref(),
        };
        if expected != Some(sha256(&bytes).as_str()) {
            return Err(error("HASH_MISMATCH"));
        }
        Ok(bytes)
    }
}

fn asset(
    db: &Connection,
    ledger: &str,
    id: &str,
    include_deleted: bool,
) -> Result<Asset, AppError> {
    db.query_row(
        "SELECT * FROM image_asset WHERE ledger_id=? AND id=? AND (? OR deleted_at IS NULL)",
        params![ledger, id, include_deleted],
        Asset::from_row,
    )
    .optional()?
    .ok_or_else(|| error("NOT_FOUND"))
}

fn is_job_referenced(db: &Connection, ledger: &str, id: &str) -> Result<bool, AppError> {
    Ok(db
        .query_row(
            "SELECT 1 FROM import_job WHERE ledger_id=? AND image_asset_id=? LIMIT 1",
            params![ledger, id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn ancestors(db: &Connection, ledger: &str, first: &str) -> Result<Vec<Asset>, AppError> {
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    let mut next = Some(first.to_owned());
    while let Some(id) = next {
        if seen.len() >= 1000 || !seen.insert(id.clone()) {
            return Err(error("INTEGRITY_ERROR"));
        }
        let row = asset(db, ledger, &id, false)?;
        next = row.parent_asset_id.clone();
        chain.push(row);
    }
    Ok(chain)
}

fn receipt(
    db: &Connection,
    ledger: &str,
    op: &str,
    id: &str,
    payload: &Value,
) -> Result<Option<Value>, AppError> {
    let row = db.query_row("SELECT payload_hash,result_snapshot_json FROM mutation_receipt WHERE ledger_id=? AND operation=? AND mutation_id=?",
        params![ledger,op,id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).optional()?;
    row.map(|(hash, result)| {
        if hash != hash_import_payload(op, payload) {
            return Err(error("IDEMPOTENCY_CONFLICT"));
        }
        serde_json::from_str(&result).map_err(|_| error("INTEGRITY_ERROR"))
    })
    .transpose()
}

fn change(
    ctx: &mut ImportContext<'_>,
    op: &str,
    mutation: Option<&str>,
    payload: &Value,
    apply: impl FnOnce(&Connection, &str) -> Result<Value, AppError>,
) -> Result<Value, AppError> {
    let ledger = ctx.ledger_id;
    run_in_transaction(ctx.db, |db| {
        if let Some(id) = mutation {
            if let Some(result) = receipt(db, ledger, op, id, payload)? {
                return Ok(result);
            }
        }
        let now = now_iso();
        let revision: i64 = db.query_row(
            "SELECT data_revision FROM ledger WHERE id=?",
            [ledger],
            |r| r.get(0),
        )?;
        if revision >= MAX_SAFE_INTEGER {
            return Err(error("COUNTER_EXHAUSTED"));
        }
        let result = apply(db, ledger)?;
        db.execute(
            "UPDATE ledger SET data_revision=data_revision+1,updated_at=? WHERE id=?",
            params![now, ledger],
        )?;
        if let Some(id) = mutation {
            db.execute("INSERT INTO mutation_receipt(id,ledger_id,operation,mutation_id,payload_hash,result_type,result_ids_json,result_snapshot_json,revision_at_commit,created_at)
                VALUES(?,?,?,?,?,?,'[]',?,?,?)",
                params![Uuid::new_v4().to_string(),ledger,op,id,hash_import_payload(op,payload),op,result.to_string(),revision+1,now])?;
        }
        db.execute("INSERT INTO audit_event(id,ledger_id,entity_type,entity_id,action,actor,diff_json,mutation_id,reason,created_at)
            VALUES(?,?,'image',NULL,?,'system','[]',?,NULL,?)",
            params![Uuid::new_v4().to_string(),ledger,op,mutation,now])?;
        Ok(result)
    })
}

fn ensure_root(root: &Path) -> Result<(), AppError> {
    regular_path(root).map_err(|_| error("PERMISSION_DENIED"))?;
    fs::create_dir_all(root).map_err(|_| storage())?;
    regular_path(root).map_err(|_| error("PERMISSION_DENIED"))
}

fn safe(root: &Path, reference: &str) -> Result<PathBuf, AppError> {
    let (prefix, suffix) = reference
        .split_at_checked(36)
        .ok_or_else(|| error("PERMISSION_DENIED"))?;
    if !is_uuid_v4(prefix)
        || !matches!(
            suffix,
            "-original.bin" | "-prepared.png" | "-stage.bin" | "-stage.json"
        )
    {
        return Err(error("PERMISSION_DENIED"));
    }
    let path = root.join(reference);
    regular_path(&path).map_err(|_| error("PERMISSION_DENIED"))?;
    Ok(path)
}

fn read_artifact(path: &Path, limit: usize) -> Result<Vec<u8>, AppError> {
    match read_bounded(path, limit) {
        Ok(bytes) => Ok(bytes),
        Err(BoundedReadError::Limit) => Err(error("BACKUP_LIMIT")),
        Err(BoundedReadError::Io(e))
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
            ) =>
        {
            Err(error("ARTIFACT_MISSING"))
        }
        Err(BoundedReadError::Io(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
            Err(error("PERMISSION_DENIED"))
        }
        Err(BoundedReadError::Io(_)) => Err(storage()),
    }
}

fn read_selection(path: &Path) -> Result<Vec<u8>, AppError> {
    let text = path.to_str().ok_or_else(|| error("IMAGE_FORMAT"))?;
    if !path.is_absolute()
        || is_unc_or_device_path(text)
        || path.components().any(|part| match part {
            Component::ParentDir => true,
            Component::Normal(name) => name.to_string_lossy().contains(':'),
            _ => false,
        })
    {
        return Err(error("IMAGE_FORMAT"));
    }
    regular_path(path).map_err(|_| error("PERMISSION_DENIED"))?;
    let meta = fs::symlink_metadata(path).map_err(|_| error("ARTIFACT_MISSING"))?;
    if !meta.is_file() {
        return Err(error("ARTIFACT_MISSING"));
    }
    match read_bounded(path, MAX_IMAGE_BYTES) {
        Ok(bytes) => Ok(bytes),
        Err(BoundedReadError::Limit) => Err(error("IMAGE_TOO_LARGE")),
        Err(BoundedReadError::Io(_)) => Err(storage()),
    }
}

fn unlink(file: &Path) -> Result<(), AppError> {
    match fs::remove_file(file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(error("FILE_BUSY")),
    }
}

#[derive(Default)]
struct PendingFiles(Vec<PathBuf>);

impl PendingFiles {
    fn write(&mut self, path: PathBuf, bytes: &[u8]) -> Result<(), AppError> {
        atomic_write(&path, bytes, |_| Ok(()))?;
        self.0.push(path);
        Ok(())
    }

    fn keep(&mut self) {
        self.0.clear();
    }

    fn rollback(&mut self) -> Result<(), AppError> {
        let mut ok = true;
        for path in self.0.drain(..).rev() {
            ok &= regular_path(&path).is_ok() && unlink(&path).is_ok();
        }
        if ok {
            Ok(())
        } else {
            Err(storage())
        }
    }
}

impl Drop for PendingFiles {
    fn drop(&mut self) {
        let _ = self.rollback();
    }
}

struct ResourceToken {
    id: String,
    variant: Variant,
    epoch: String,
    expires: i64,
}

struct NativeDrop {
    paths: Vec<PathBuf>,
    epoch: String,
    expires: i64,
}

pub(crate) struct ImageService {
    owner: String,
    resources: HashMap<String, ResourceToken>,
    native_drop: Option<NativeDrop>,
    stage_max_files: usize,
    stage_max_bytes: u64,
    clock: fn() -> i64,
}

impl Default for ImageService {
    fn default() -> Self {
        Self {
            owner: Uuid::new_v4().to_string(),
            resources: HashMap::new(),
            native_drop: None,
            stage_max_files: STAGE_MAX_FILES,
            stage_max_bytes: STAGE_MAX_BYTES,
            clock: now_millis,
        }
    }
}

impl ImageService {
    pub(crate) fn startup(&self, ledger: &mut LedgerStore) {
        let _ = (|| {
            let mut ctx = ledger.import_context(true)?;
            ensure_root(ctx.directory)?;
            self.clean_stages(ctx.directory, false)?;
            let ids = {
                let mut stmt = ctx.db.prepare("SELECT id FROM image_asset WHERE ledger_id=? AND deleted_at IS NULL
                    AND retention='prepared_only' AND (original_ref IS NOT NULL OR prepared_ref IS NOT NULL)")?;
                let ids = stmt
                    .query_map([ctx.ledger_id], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ids
            };
            for id in ids {
                let _ = self.purge_original(&mut ctx, &id);
            }
            Ok::<(), AppError>(())
        })();
    }

    pub(crate) fn authorize_drop(&mut self, paths: Vec<PathBuf>, epoch: &str) {
        self.native_drop = (1..=MAX_BATCH).contains(&paths.len()).then(|| NativeDrop {
            paths,
            epoch: epoch.to_owned(),
            expires: (self.clock)() + TOKEN_TTL,
        });
    }

    pub(crate) fn select_drop(
        &mut self,
        ledger: &mut LedgerStore,
        paths: &[PathBuf],
        epoch: &str,
    ) -> Result<Value, AppError> {
        ledger.assert_writable()?;
        if !self.native_drop.as_ref().is_some_and(|drop| {
            drop.epoch == epoch && drop.paths == paths && drop.expires >= (self.clock)()
        }) {
            return Err(error("PERMISSION_DENIED"));
        }
        let drop = self.native_drop.take().ok_or_else(AppError::unexpected)?;
        self.select_paths(ledger, &drop.paths, SelectionSource::Drop, epoch)
    }

    pub(crate) fn select_paths(
        &self,
        ledger: &mut LedgerStore,
        paths: &[PathBuf],
        source: SelectionSource,
        expected_epoch: &str,
    ) -> Result<Value, AppError> {
        let ctx = ledger.import_context(true)?;
        if ctx.epoch != expected_epoch {
            return Err(error("STALE_EPOCH"));
        }
        if paths.len() > MAX_BATCH {
            return Err(error("BATCH_LIMIT"));
        }
        ensure_root(ctx.directory)?;
        self.clean_stages(ctx.directory, false)?;
        let stages = stage_names(ctx.directory)?;
        if stages.len() + paths.len() > self.stage_max_files {
            return Err(error("STORAGE_FULL"));
        }
        let mut total = 0_u64;
        for token in stages {
            let bin = safe(ctx.directory, &format!("{token}-stage.bin"))?;
            match fs::symlink_metadata(bin) {
                Ok(meta) => total = total.saturating_add(meta.len()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(_) => return Err(storage()),
            }
        }
        let mut staged = PendingFiles::default();
        let mut tokens = Vec::with_capacity(paths.len());
        let outcome = (|| {
            for path in paths {
                let token = Uuid::new_v4().to_string();
                let error_code = match read_selection(path) {
                    Ok(bytes) => {
                        total = total.saturating_add(bytes.len() as u64);
                        if total > self.stage_max_bytes {
                            return Err(error("STORAGE_FULL"));
                        }
                        staged
                            .write(safe(ctx.directory, &format!("{token}-stage.bin"))?, &bytes)?;
                        None
                    }
                    Err(err) => Some(err.code().to_owned()),
                };
                let metadata = Stage {
                    owner: json!(self.owner),
                    epoch: ctx.epoch.to_owned(),
                    x: (self.clock)() + TOKEN_TTL,
                    source,
                    error_code,
                    consumed: false,
                };
                let bytes = serde_json::to_vec(&metadata).map_err(|_| storage())?;
                staged.write(safe(ctx.directory, &format!("{token}-stage.json"))?, &bytes)?;
                tokens.push(token);
            }
            Ok(json!({"tokens":tokens}))
        })();
        if outcome.is_ok() {
            staged.keep();
        } else {
            staged.rollback()?;
        }
        outcome
    }

    fn clean_stages(&self, root: &Path, strict: bool) -> Result<(), AppError> {
        for token in stage_names(root)? {
            let result = (|| {
                let (path, stage) = read_stage(root, &token)?;
                if stage.consumed || stage.x < (self.clock)() {
                    unlink(&safe(root, &format!("{token}-stage.bin"))?)?;
                    unlink(&path)?;
                }
                Ok::<(), AppError>(())
            })();
            if result.is_err() && strict {
                return Err(error("FILE_BUSY"));
            }
        }
        Ok(())
    }

    pub(crate) fn import(
        &self,
        ledger: &mut LedgerStore,
        input: &Value,
        mutation: &str,
    ) -> Result<Value, AppError> {
        let mut ctx = ledger.import_context(true)?;
        if let Some(prior) = receipt(ctx.db, ctx.ledger_id, "image.import", mutation, input)? {
            return Ok(prior);
        }
        let tokens = input["selectionTokens"]
            .as_array()
            .ok_or_else(AppError::unexpected)?;
        if tokens.len() > MAX_BATCH {
            return Err(error("BATCH_LIMIT"));
        }
        let retention = input["retention"]
            .as_str()
            .ok_or_else(AppError::unexpected)?;
        let mut results = Vec::with_capacity(tokens.len());
        for (ordinal, token) in tokens.iter().enumerate() {
            let token = token.as_str().ok_or_else(AppError::unexpected)?;
            let op = format!("image.import.item.{ordinal}");
            let payload = json!({"token":token,"retention":retention});
            let result = if let Some(prior) =
                receipt(ctx.db, ctx.ledger_id, &op, mutation, &payload)?
            {
                prior
            } else {
                let outcome = self.read_stage_image(&ctx, token).and_then(|staged| {
                    self.commit_import_item(&mut ctx, &op, mutation, &payload, retention, staged)
                });
                match outcome {
                    Ok(result) => result,
                    Err(err) => {
                        let result = json!({"asset":null,"errorCode":err.code(),"reused":false});
                        change(&mut ctx, &op, Some(mutation), &payload, |_, _| Ok(result))?
                    }
                }
            };
            results.push(result);
            self.consume_stage(&ctx, token);
        }
        change(&mut ctx, "image.import", Some(mutation), input, |_, _| {
            Ok(json!({"batchId":mutation,"results":results}))
        })
    }

    fn read_stage_image(
        &self,
        ctx: &ImportContext<'_>,
        token: &str,
    ) -> Result<StagedImage, AppError> {
        let (_, stage) = read_stage(ctx.directory, token).map_err(|err| {
            if err.code() == "PERMISSION_DENIED" {
                err
            } else {
                storage()
            }
        })?;
        if stage.owner.as_str() != Some(self.owner.as_str())
            || stage.epoch != ctx.epoch
            || stage.consumed
        {
            return Err(error("PERMISSION_DENIED"));
        }
        if stage.x < (self.clock)() {
            return Err(error("TOKEN_EXPIRED"));
        }
        if let Some(code) = stage.error_code.as_deref() {
            return Err(error(match code {
                "IMAGE_FORMAT" => "IMAGE_FORMAT",
                "IMAGE_TOO_LARGE" => "IMAGE_TOO_LARGE",
                "PERMISSION_DENIED" => "PERMISSION_DENIED",
                "ARTIFACT_MISSING" => "ARTIFACT_MISSING",
                _ => "STORAGE_UNAVAILABLE",
            }));
        }
        let bytes = read_artifact(
            &safe(ctx.directory, &format!("{token}-stage.bin"))?,
            MAX_IMAGE_BYTES,
        )
        .map_err(|err| match err.code() {
            "BACKUP_LIMIT" => error("IMAGE_TOO_LARGE"),
            "ARTIFACT_MISSING" => storage(),
            _ => err,
        })?;
        let image = inspect_image(&bytes)?;
        Ok(StagedImage {
            source: stage.source,
            bytes,
            width: image.pixels.width(),
            height: image.pixels.height(),
        })
    }

    fn commit_import_item(
        &self,
        ctx: &mut ImportContext<'_>,
        op: &str,
        mutation: &str,
        payload: &Value,
        retention: &str,
        staged: StagedImage,
    ) -> Result<Value, AppError> {
        let StagedImage {
            source,
            bytes,
            width,
            height,
        } = staged;
        let hash = sha256(&bytes);
        let root = ctx.directory;
        let mut files = PendingFiles::default();
        let result = change(ctx, op, Some(mutation), payload, |db, ledger| {
            let existing = db.query_row("SELECT * FROM image_asset WHERE ledger_id=? AND deleted_at IS NULL
                AND (original_ref IS NOT NULL OR prepared_ref IS NOT NULL) AND (original_hash=? OR prepared_hash=?)
                ORDER BY (prepared_hash IS NOT NULL) DESC,created_at DESC,id DESC LIMIT 1",
                params![ledger,hash,hash],Asset::from_row).optional()?;
            if let Some(existing) = existing {
                return Ok(json!({"asset":existing,"errorCode":null,"reused":true}));
            }
            let id = Uuid::new_v4().to_string();
            let reference = format!("{id}-original.bin");
            files.write(safe(root, &reference)?, &bytes)?;
            db.execute("INSERT INTO image_asset(id,ledger_id,source,original_hash,original_ref,width,height,byte_size,original_retained,retention,transform_json,created_at)
                VALUES(?,?,?,?,?,?,?,?,1,?,'{}',?)",
                params![id,ledger,source.as_str(),hash,reference,width,height,bytes.len(),retention,iso_utc((self.clock)())])?;
            Ok(json!({"asset":asset(db,ledger,&id,false)?,"errorCode":null,"reused":false}))
        });
        if result.is_ok() {
            files.keep();
        } else {
            files.rollback()?;
        }
        result
    }

    fn consume_stage(&self, ctx: &ImportContext<'_>, token: &str) {
        let _ = (|| {
            let (file, mut stage) = read_stage(ctx.directory, token)?;
            if stage.owner.as_str() != Some(self.owner.as_str()) || stage.epoch != ctx.epoch {
                return Ok(());
            }
            stage.consumed = true;
            let bytes = serde_json::to_vec(&stage).map_err(|_| storage())?;
            atomic_write(&file, &bytes, |_| Ok(()))?;
            unlink(&safe(ctx.directory, &format!("{token}-stage.bin"))?)
        })();
    }

    pub(crate) fn prepare(
        &self,
        ledger: &mut LedgerStore,
        input: &Value,
        mutation: &str,
    ) -> Result<Value, AppError> {
        let mut ctx = ledger.import_context(true)?;
        let id = input["imageAssetId"]
            .as_str()
            .ok_or_else(AppError::unexpected)?;
        let keep = input["retainOriginal"]
            .as_bool()
            .ok_or_else(AppError::unexpected)?;
        if let Some(prior) = receipt(ctx.db, ctx.ledger_id, "image.prepare", mutation, input)? {
            if !keep {
                self.purge_chain(&mut ctx, id)?;
            }
            return Ok(prior);
        }
        let root = ctx.directory;
        let source = asset(ctx.db, ctx.ledger_id, id, false)?;
        check_version(&source, input)?;
        let variant = if source.prepared_ref.is_some() {
            Variant::Prepared
        } else {
            Variant::Original
        };
        let image = inspect_image(&source.checked_bytes(root, variant)?)?;
        let crop = if input["crop"].is_null() {
            Rect {
                x: 0,
                y: 0,
                width: image.pixels.width().into(),
                height: image.pixels.height().into(),
            }
        } else {
            Rect::parse(&input["crop"]).ok_or_else(|| error("IMAGE_REGION_INVALID"))?
        };
        let masks = input["masks"]
            .as_array()
            .ok_or_else(|| error("IMAGE_REGION_INVALID"))?
            .iter()
            .map(|value| Rect::parse(value).ok_or_else(|| error("IMAGE_REGION_INVALID")))
            .collect::<Result<Vec<_>, _>>()?;
        drop(image.png);
        let prepared = transform(image.pixels, crop, &masks)?;
        let child = Uuid::new_v4().to_string();
        let prepared_ref = format!("{child}-prepared.png");
        let mut files = PendingFiles::default();
        files.write(safe(root, &prepared_ref)?, &prepared)?;
        let original_ref = if keep && source.original_ref.is_some() {
            let reference = format!("{child}-original.bin");
            let bytes = source.checked_bytes(root, Variant::Original)?;
            files.write(safe(root, &reference)?, &bytes)?;
            Some(reference)
        } else {
            None
        };
        let row = change(
            &mut ctx,
            "image.prepare",
            Some(mutation),
            input,
            |db, ledger| {
                check_version(&asset(db, ledger, id, false)?, input)?;
                db.execute("INSERT INTO image_asset(id,ledger_id,parent_asset_id,source,original_hash,prepared_hash,original_ref,prepared_ref,
                width,height,byte_size,original_retained,retention,transform_json,created_at) VALUES(?,?,?,'prepared',?,?,?,?,?,?,?,?,?,?,?)",
                params![child,ledger,id,source.original_hash,sha256(&prepared),original_ref,prepared_ref,crop.width,crop.height,prepared.len(),
                    original_ref.is_some(),if keep { "keep_original" } else { "prepared_only" },json!({"crop":crop,"masks":masks}).to_string(),
                    iso_utc((self.clock)())])?;
                if !keep {
                    for row in ancestors(db, ledger, id)? {
                        if !is_job_referenced(db, ledger, &row.id)? {
                            db.execute("UPDATE image_asset SET retention='prepared_only',version=version+1 WHERE id=? AND ledger_id=?",
                            params![row.id,ledger])?;
                        }
                    }
                }
                Ok(json!(asset(db, ledger, &child, false)?))
            },
        )?;
        files.keep();
        // A failed unlink can be retried against the committed preparation receipt.
        if !keep {
            self.purge_chain(&mut ctx, id)?;
        }
        Ok(row)
    }

    fn purge_chain(&self, ctx: &mut ImportContext<'_>, id: &str) -> Result<(), AppError> {
        for row in ancestors(ctx.db, ctx.ledger_id, id)? {
            self.purge_original(ctx, &row.id)?;
        }
        Ok(())
    }

    fn purge_original(&self, ctx: &mut ImportContext<'_>, id: &str) -> Result<(), AppError> {
        let root = ctx.directory;
        let row = asset(ctx.db, ctx.ledger_id, id, false)?;
        if row.retention != "prepared_only"
            || (row.original_ref.is_none() && row.prepared_ref.is_none())
        {
            return Ok(());
        }
        self.clean_stages(root, true)?;
        let eligible = |db: &Connection, ledger: &str| -> Result<bool, AppError> {
            Ok(!is_job_referenced(db,ledger,id)? && db.query_row(
                "SELECT 1 FROM image_asset WHERE ledger_id=? AND parent_asset_id=? AND source='prepared' LIMIT 1",
                params![ledger,id], |_| Ok(())).optional()?.is_some())
        };
        if !eligible(ctx.db, ctx.ledger_id)? {
            return Ok(());
        }
        change(
            ctx,
            "image.purgeOriginal",
            None,
            &json!({"id":id}),
            |db, ledger| {
                if !eligible(db, ledger)? {
                    return Err(error("IMAGE_IN_USE"));
                }
                let row = asset(db, ledger, id, false)?;
                if row.version >= i64::from(i32::MAX) {
                    return Err(error("VERSION_EXHAUSTED"));
                }
                for variant in [Variant::Original, Variant::Prepared] {
                    if row.reference(variant).is_some() {
                        unlink(&row.file(root, variant).map_err(|_| error("FILE_BUSY"))?)?;
                    }
                }
                db.execute("UPDATE image_asset SET original_ref=NULL,original_retained=0,prepared_ref=NULL,prepared_hash=NULL,version=version+1
                WHERE id=? AND ledger_id=?",params![id,ledger])?;
                Ok(Value::Null)
            },
        )?;
        Ok(())
    }

    pub(crate) fn resource(
        &mut self,
        ledger: &mut LedgerStore,
        input: &Value,
    ) -> Result<Value, AppError> {
        let ctx = ledger.import_context(false)?;
        let id = input["imageAssetId"]
            .as_str()
            .ok_or_else(AppError::unexpected)?;
        let variant = Variant::from_value(&input["variant"])?;
        let row = asset(ctx.db, ctx.ledger_id, id, false)?;
        let path = row.file(ctx.directory, variant)?;
        if !fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) {
            return Err(error("ARTIFACT_MISSING"));
        }
        let now = (self.clock)();
        self.resources
            .retain(|_, v| v.expires >= now && v.epoch == ctx.epoch);
        if self.resources.len() >= 1000 {
            return Err(error("STATE_CONFLICT"));
        }
        let token = Uuid::new_v4().to_string();
        let expires = now + TOKEN_TTL;
        self.resources.insert(
            token.clone(),
            ResourceToken {
                id: id.to_owned(),
                variant,
                epoch: ctx.epoch.to_owned(),
                expires,
            },
        );
        Ok(
            json!({"url":format!("http://bookkeep.localhost/image/{token}"),"expiresAt":expires,"asset":row}),
        )
    }

    pub(crate) fn read_resource(
        &self,
        ledger: &mut LedgerStore,
        token: &str,
    ) -> Result<Vec<u8>, AppError> {
        let ctx = ledger.import_context(false)?;
        let lease = self
            .resources
            .get(token)
            .filter(|v| v.epoch == ctx.epoch)
            .ok_or_else(|| error("PERMISSION_DENIED"))?;
        if lease.expires < (self.clock)() {
            return Err(error("TOKEN_EXPIRED"));
        }
        let row = asset(ctx.db, ctx.ledger_id, &lease.id, false)?;
        let bytes = row.checked_bytes(ctx.directory, lease.variant)?;
        let png = match lease.variant {
            Variant::Original => inspect_image(&bytes)?.png,
            Variant::Prepared if bytes.starts_with(PNG_SIGNATURE) => bytes,
            Variant::Prepared => return Err(error("IMAGE_FORMAT")),
        };
        if lease.expires < (self.clock)() {
            return Err(error("TOKEN_EXPIRED"));
        }
        Ok(png)
    }

    #[cfg(test)]
    #[cfg(test)]
    fn read_prepared(
        &self,
        ledger: &mut LedgerStore,
        id: &str,
        hash: &str,
    ) -> Result<Vec<u8>, AppError> {
        let ctx = ledger.import_context(false)?;
        Self::read_prepared_in(ctx.db, ctx.ledger_id, ctx.directory, id, hash)
    }

    pub(crate) fn read_prepared_in(
        db: &Connection,
        ledger_id: &str,
        directory: &Path,
        id: &str,
        hash: &str,
    ) -> Result<Vec<u8>, AppError> {
        let row = asset(db, ledger_id, id, false)?;
        if row.prepared_ref.is_none() || row.prepared_hash.as_deref() != Some(hash) {
            return Err(error("IMAGE_NOT_PREPARED"));
        }
        row.checked_bytes(directory, Variant::Prepared)
    }

    pub(crate) fn delete(
        &self,
        ledger: &mut LedgerStore,
        input: &Value,
        mutation: &str,
    ) -> Result<Value, AppError> {
        let mut ctx = ledger.import_context(true)?;
        let id = input["imageAssetId"]
            .as_str()
            .ok_or_else(AppError::unexpected)?;
        let result = change(
            &mut ctx,
            "image.delete",
            Some(mutation),
            input,
            |db, ledger| {
                let row = asset(db, ledger, id, false)?;
                check_version(&row, input)?;
                if is_job_referenced(db,ledger,id)? || db.query_row(
                "SELECT 1 FROM image_asset WHERE ledger_id=? AND parent_asset_id=? AND deleted_at IS NULL LIMIT 1",
                params![ledger,id], |_| Ok(())).optional()?.is_some() {
                return Err(error("IMAGE_IN_USE"));
            }
                db.execute("UPDATE image_asset SET deleted_at=?,version=version+1 WHERE id=? AND ledger_id=?",
                params![iso_utc((self.clock)()),id,ledger])?;
                Ok(json!({"deleted":true,"id":id}))
            },
        )?;
        let row = asset(ctx.db, ctx.ledger_id, id, true)?;
        for variant in [Variant::Original, Variant::Prepared] {
            if row.reference(variant).is_some() {
                unlink(
                    &row.file(ctx.directory, variant)
                        .map_err(|_| error("FILE_BUSY"))?,
                )?;
            }
        }
        Ok(result)
    }
}

fn check_version(row: &Asset, input: &Value) -> Result<(), AppError> {
    if safe_integer(&input["expectedVersion"], 1, i64::from(i32::MAX) - 1) != Some(row.version) {
        return Err(error("VERSION_CONFLICT"));
    }
    Ok(())
}

fn stage_names(root: &Path) -> Result<Vec<String>, AppError> {
    regular_path(root).map_err(|_| error("PERMISSION_DENIED"))?;
    let mut names = Vec::new();
    for entry in fs::read_dir(root).map_err(|_| storage())? {
        let entry = entry.map_err(|_| storage())?;
        if let Some(token) = entry
            .file_name()
            .to_str()
            .and_then(|s| s.strip_suffix("-stage.json"))
            .filter(|s| is_uuid_v4(s))
        {
            names.push(token.to_owned());
        }
    }
    Ok(names)
}

fn read_stage(root: &Path, token: &str) -> Result<(PathBuf, Stage), AppError> {
    let file = safe(root, &format!("{token}-stage.json"))?;
    let bytes = read_artifact(&file, 16_384)?;
    let stage = serde_json::from_slice(&bytes).map_err(|_| storage())?;
    Ok((file, stage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::tests::TestDir;
    use crate::paths::StorageLayout;
    use image::codecs::{jpeg::JpegEncoder, webp::WebPEncoder};
    use image::Rgba;

    fn image_bytes() -> Vec<u8> {
        let pixels = RgbaImage::from_fn(4, 3, |x, y| Rgba([50 + x as u8, 100 + y as u8, 200, 80]));
        encode_png(&pixels).unwrap()
    }

    fn open(dir: &TestDir) -> LedgerStore {
        crate::startup::open_ledger(&StorageLayout::at(dir.0.clone())).unwrap()
    }

    fn fixture(dir: &TestDir) -> PathBuf {
        let path = dir.0.join("fixture.png");
        fs::write(&path, image_bytes()).unwrap();
        path
    }

    fn select(images: &ImageService, ledger: &mut LedgerStore, paths: &[PathBuf]) -> Value {
        let epoch = ledger.epoch().to_owned();
        images
            .select_paths(ledger, paths, SelectionSource::Selection, &epoch)
            .unwrap()["tokens"]
            .clone()
    }

    fn import_input(tokens: Value) -> Value {
        json!({"selectionTokens":tokens,"retention":"keep_original"})
    }

    fn code<T>(result: Result<T, AppError>) -> &'static str {
        result.err().expect("error").code()
    }

    fn new_asset(images: &ImageService, ledger: &mut LedgerStore, path: PathBuf) -> Value {
        let tokens = select(images, ledger, &[path]);
        images
            .import(ledger, &import_input(tokens), "import")
            .unwrap()["results"][0]["asset"]
            .clone()
    }

    #[test]
    fn decodes_three_formats_strips_orientation_and_enforces_bounds() {
        let rgb = [50_u8, 100, 200].repeat(6);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode(&rgb, 3, 2, ExtendedColorType::Rgb8)
            .unwrap();
        // TIFF IFD0 with EXIF orientation 6 (a 90 degree rotation).
        let exif = b"\xff\xe1\x00\x22Exif\x00\x00II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00";
        jpeg.splice(2..2, exif.iter().copied());
        let mut webp = Vec::new();
        WebPEncoder::new_lossless(&mut webp)
            .encode(&rgb, 3, 2, ExtendedColorType::Rgb8)
            .unwrap();
        for (bytes, expected) in [(image_bytes(), (4, 3)), (jpeg, (3, 2)), (webp, (3, 2))] {
            let output = inspect_image(&bytes).unwrap();
            assert_eq!(output.pixels.dimensions(), expected);
            assert!(output.png.starts_with(PNG_SIGNATURE));
            assert!(!output
                .png
                .windows(4)
                .any(|bytes| matches!(bytes, b"eXIf" | b"iCCP" | b"iTXt")));
        }
        assert_eq!(code(inspect_image(b"GIF89a")), "IMAGE_FORMAT");
        assert_eq!(code(inspect_image(PNG_SIGNATURE)), "IMAGE_DECODE");
        assert_eq!(code(inspect_image(&[])), "IMAGE_TOO_LARGE");
        assert_eq!(
            code(inspect_image(&vec![0; MAX_IMAGE_BYTES + 1])),
            "IMAGE_TOO_LARGE"
        );
        let mut png = image_bytes();
        png[16..20].copy_from_slice(&8193_u32.to_be_bytes());
        assert_eq!(code(inspect_image(&png)), "IMAGE_DIMENSION");
        png[16..20].copy_from_slice(&4_u32.to_be_bytes());
        png.splice(
            33..33,
            b"\x00\x00\x00\x08acTL\x00\x00\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00"
                .iter()
                .copied(),
        );
        assert_eq!(code(inspect_image(&png)), "IMAGE_DIMENSION");
        assert_eq!(
            code(inspect_image(
                b"RIFF\x14\x00\x00\x00WEBPANMF\x00\x00\x00\x00ANMF\x00\x00\x00\x00"
            )),
            "IMAGE_DIMENSION"
        );
    }

    #[test]
    fn stages_bad_selections_as_item_errors_and_rolls_back_quota_failure() {
        let dir = TestDir::new();
        let mut ledger = open(&dir);
        let path = fixture(&dir);
        let images = ImageService {
            stage_max_files: 2,
            stage_max_bytes: fs::metadata(&path).unwrap().len(),
            ..ImageService::default()
        };
        let epoch = ledger.epoch().to_owned();
        let root = ledger.import_context(false).unwrap().directory.to_owned();
        assert_eq!(
            code(images.select_paths(
                &mut ledger,
                &[path.clone(), path.clone()],
                SelectionSource::Selection,
                &epoch
            )),
            "STORAGE_FULL"
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        let tokens = select(
            &images,
            &mut ledger,
            &[path.clone(), PathBuf::from("relative.png")],
        );
        assert_eq!(
            code(images.select_paths(&mut ledger, &[path], SelectionSource::Selection, &epoch)),
            "STORAGE_FULL"
        );
        let imported = images
            .import(&mut ledger, &import_input(tokens), "batch")
            .unwrap();
        assert!(imported["results"][0]["asset"].is_object());
        assert_eq!(imported["results"][1]["errorCode"], "IMAGE_FORMAT");
    }

    #[test]
    fn import_receipts_preserve_ordinals_hash_reuse_and_audit_revision() {
        let dir = TestDir::new();
        let mut ledger = open(&dir);
        let images = ImageService::default();
        let path = fixture(&dir);
        let tokens = select(&images, &mut ledger, &[path.clone(), path.clone()]);
        let input = import_input(tokens.clone());
        let before = ledger.revision().unwrap();
        let result = images.import(&mut ledger, &input, "batch").unwrap();
        assert_eq!(result["results"][0]["asset"], result["results"][1]["asset"]);
        assert_eq!(result["results"][0]["reused"], false);
        assert_eq!(result["results"][1]["reused"], true);
        assert_eq!(ledger.revision().unwrap(), before + 3);
        assert_eq!(images.import(&mut ledger, &input, "batch").unwrap(), result);
        let mut mismatch = input.clone();
        mismatch["retention"] = json!("prepared_only");
        assert_eq!(
            code(images.import(&mut ledger, &mismatch, "batch")),
            "IDEMPOTENCY_CONFLICT"
        );
        let ctx = ledger.import_context(false).unwrap();
        for (ordinal, token) in tokens.as_array().unwrap().iter().enumerate() {
            let item = json!({"token":token,"retention":"keep_original"});
            assert_eq!(
                receipt(
                    ctx.db,
                    ctx.ledger_id,
                    &format!("image.import.item.{ordinal}"),
                    "batch",
                    &item
                )
                .unwrap()
                .unwrap(),
                result["results"][ordinal]
            );
        }
        let audit: i64 = ctx.db.query_row("SELECT COUNT(*) FROM audit_event WHERE entity_type='image' AND diff_json='[]' AND actor='system'",[],|r| r.get(0)).unwrap();
        assert_eq!(audit, 3);
    }

    #[test]
    fn partial_receipt_recovers_existing_item_and_expires_unconsumed_stage() {
        let dir = TestDir::new();
        let mut ledger = open(&dir);
        let images = ImageService::default();
        let path = fixture(&dir);
        let tokens = select(&images, &mut ledger, &[path.clone(), path]);
        let root = ledger.import_context(false).unwrap().directory.to_owned();
        let token = tokens[0].as_str().unwrap();
        let staged = {
            let ctx = ledger.import_context(false).unwrap();
            images.read_stage_image(&ctx, token).unwrap()
        };
        let first = {
            let mut ctx = ledger.import_context(true).unwrap();
            images
                .commit_import_item(
                    &mut ctx,
                    "image.import.item.0",
                    "partial",
                    &json!({"token":token,"retention":"keep_original"}),
                    "keep_original",
                    staged,
                )
                .unwrap()
        };
        let (file, mut stage) = read_stage(&root, tokens[1].as_str().unwrap()).unwrap();
        stage.x = (images.clock)() - 1;
        fs::write(file, serde_json::to_vec(&stage).unwrap()).unwrap();
        let report = images
            .import(&mut ledger, &import_input(tokens), "partial")
            .unwrap();
        assert_eq!(report["results"][0], first);
        assert_eq!(report["results"][1]["errorCode"], "TOKEN_EXPIRED");
        images.startup(&mut ledger);
        assert!(stage_names(&root).unwrap().is_empty());
    }

    #[test]
    fn prepares_crop_and_masks_then_purges_original_and_denies_parent_deletion() {
        let dir = TestDir::new();
        let mut ledger = open(&dir);
        let images = ImageService::default();
        let original = new_asset(&images, &mut ledger, fixture(&dir));
        let id = original["id"].as_str().unwrap();
        let input = json!({"imageAssetId":id,"expectedVersion":1,
            "crop":{"x":1,"y":0,"width":2,"height":2},"masks":[{"x":1,"y":1,"width":1,"height":1}],
            "retainOriginal":false});
        let mut wrong = input.clone();
        wrong["expectedVersion"] = json!(2);
        assert_eq!(
            code(images.prepare(&mut ledger, &wrong, "wrong")),
            "VERSION_CONFLICT"
        );
        let mut invalid = input.clone();
        invalid["masks"][0]["x"] = json!(2);
        assert_eq!(
            code(images.prepare(&mut ledger, &invalid, "invalid")),
            "IMAGE_REGION_INVALID"
        );
        let prepared = images.prepare(&mut ledger, &input, "prepare").unwrap();
        assert_eq!(
            images.prepare(&mut ledger, &input, "prepare").unwrap(),
            prepared
        );
        assert_eq!(prepared["originalRetained"], false);
        let child = prepared["id"].as_str().unwrap();
        let hash = prepared["preparedHash"].as_str().unwrap();
        let bytes = images.read_prepared(&mut ledger, child, hash).unwrap();
        let pixels = inspect_image(&bytes).unwrap().pixels;
        assert_eq!(pixels.dimensions(), (2, 2));
        assert_eq!(*pixels.get_pixel(1, 1), Rgba([0, 0, 0, 255]));
        assert_eq!(*pixels.get_pixel(0, 1), Rgba([51, 101, 200, 80]));
        assert_eq!(*pixels.get_pixel(1, 0), Rgba([52, 100, 200, 80]));
        let ctx = ledger.import_context(false).unwrap();
        assert!(!ctx.directory.join(format!("{id}-original.bin")).exists());
        let parent = asset(ctx.db, ctx.ledger_id, id, false).unwrap();
        assert!(!parent.original_retained && parent.original_ref.is_none());
        let delete_parent =
            json!({"imageAssetId":id,"expectedVersion":parent.version,"confirmed":true});
        assert_eq!(
            code(images.delete(&mut ledger, &delete_parent, "delete-parent")),
            "IMAGE_IN_USE"
        );
        let delete = json!({"imageAssetId":child,"expectedVersion":1,"confirmed":true});
        let deleted = images.delete(&mut ledger, &delete, "delete").unwrap();
        assert_eq!(
            images.delete(&mut ledger, &delete, "delete").unwrap(),
            deleted
        );
        let ctx = ledger.import_context(false).unwrap();
        assert!(!ctx.directory.join(format!("{child}-prepared.png")).exists());
        assert_eq!(
            code(asset(ctx.db, ctx.ledger_id, child, false)),
            "NOT_FOUND"
        );
    }

    #[test]
    fn resource_rejects_expired_cross_epoch_and_tampered_files() {
        let dir = TestDir::new();
        let mut ledger = open(&dir);
        let mut images = ImageService::default();
        let row = new_asset(&images, &mut ledger, fixture(&dir));
        let id = row["id"].as_str().unwrap();
        let request = json!({"imageAssetId":id,"variant":"original"});
        let resource = images.resource(&mut ledger, &request).unwrap();
        let token = resource["url"]
            .as_str()
            .unwrap()
            .strip_prefix("http://bookkeep.localhost/image/")
            .unwrap();
        assert!(is_uuid_v4(token));
        assert_eq!(
            inspect_image(&images.read_resource(&mut ledger, token).unwrap())
                .unwrap()
                .pixels
                .dimensions(),
            (4, 3)
        );
        let other_dir = TestDir::new();
        let mut other = open(&other_dir);
        assert_eq!(
            code(images.read_resource(&mut other, token)),
            "PERMISSION_DENIED"
        );
        let path = ledger
            .import_context(false)
            .unwrap()
            .directory
            .join(format!("{id}-original.bin"));
        fs::write(path, b"changed").unwrap();
        assert_eq!(
            code(images.read_resource(&mut ledger, token)),
            "HASH_MISMATCH"
        );
        images.resources.get_mut(token).unwrap().expires = (images.clock)() - 1;
        assert_eq!(
            code(images.read_resource(&mut ledger, token)),
            "TOKEN_EXPIRED"
        );
    }

    #[test]
    fn job_reference_blocks_deletion_and_retains_parent_artifacts() {
        let dir = TestDir::new();
        let mut ledger = open(&dir);
        let images = ImageService::default();
        let original = new_asset(&images, &mut ledger, fixture(&dir));
        let prepare = |id: &Value, keep: bool| json!({"imageAssetId":id,"expectedVersion":1,"crop":null,"masks":[],"retainOriginal":keep});
        let prepared = images
            .prepare(&mut ledger, &prepare(&original["id"], true), "retained")
            .unwrap();
        assert_eq!(prepared["originalRetained"], true);
        let id = prepared["id"].as_str().unwrap();
        let hash = prepared["preparedHash"].as_str().unwrap();
        let ctx = ledger.import_context(true).unwrap();
        ctx.db.execute("INSERT INTO import_job(id,ledger_id,image_asset_id,prepared_hash,status,provider,model,prompt_version,schema_version,
            categories_json,consent_json,force_new,created_at,updated_at) VALUES(?,?,?,?,'queued','mock','mock','prompt','schema','[]','{}',0,?,?)",
            params![Uuid::new_v4().to_string(),ctx.ledger_id,id,hash,now_iso(),now_iso()]).unwrap();
        let delete = json!({"imageAssetId":id,"expectedVersion":1,"confirmed":true});
        assert_eq!(
            code(images.delete(&mut ledger, &delete, "delete")),
            "IMAGE_IN_USE"
        );
        images
            .prepare(&mut ledger, &prepare(&prepared["id"], false), "derive")
            .unwrap();
        assert!(!images
            .read_prepared(&mut ledger, id, hash)
            .unwrap()
            .is_empty());
        let ctx = ledger.import_context(false).unwrap();
        let row = asset(ctx.db, ctx.ledger_id, id, false).unwrap();
        assert!(row.original_retained);
        assert_eq!(row.version, 1);
    }
}
