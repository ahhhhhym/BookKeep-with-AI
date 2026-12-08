use crate::appearance::{load_appearance, save_appearance, ThemeSource};
use crate::dataset::{self, Dataset};
use crate::desktop::{CloseHandshake, CloseRequest, DesktopServices, NativeClose, BILLING_DOCS};
use crate::envelope::{
    build_error_envelope, build_ok_envelope, extract_request_id, is_uuid_v4, safe_integer,
    validate_request, AppError, ChannelRule, EnvelopeBase, FieldIssue, ValidatedRequest,
    CANDIDATE_SCHEMA_VERSION, DEEPSEEK_ENDPOINT, DEEPSEEK_MODEL, MAX_SAFE_INTEGER, MOCK_MODEL,
    PROMPT_VERSION,
};
use crate::images::{valid_rect, ImageService, SelectionSource};
use crate::ledger::{
    achievements::{self, ForegroundClock, ForegroundSample},
    statistics,
    store::LedgerStore,
    validation as ledger_validation,
};
use crate::maintenance::{self, BackupPicker, Maintenance, SavePicker};
use crate::paths::{resolve_storage_layout, StorageLayout};
use crate::privacy::{privacy_text, PRIVACY_VERSION};
use crate::probe::{ProbeService, FIXTURE_ID};
use crate::provider_transport::ReqwestTransport;
use crate::rate_limit::{RateLimiter, SECRET_SUBMIT_RATE_LIMIT};
use crate::recognition::{self, RecognitionService, TokenCodec, IMPORT_PROMPT, JOB_STATES, NOTICE_VERSION};
use crate::review::{
    ReviewActivityService, ReviewService, ACTIVITY_EVENTS, EDITABLE_FIELDS, REVIEW_STATES,
};
use crate::secrets::{DpapiEncryption, SecretStore};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc, Mutex,
};
use uuid::Uuid;

pub struct AppState {
    pub(crate) layout: Option<StorageLayout>,
    data_epoch: Mutex<Option<String>>,
    data_revision: AtomicI64,
    ledger: Arc<Mutex<Option<LedgerStore>>>,
    ledger_startup_error: Option<AppError>,
    pub(crate) appearance: Mutex<ThemeSource>,
    pub(crate) close: Mutex<CloseHandshake>,
    pub(crate) desktop: Mutex<DesktopServices>,
    foreground_clock: Mutex<ForegroundClock>,
    secrets: Arc<Mutex<SecretStore>>,
    recognition: Arc<RecognitionService>,
    recognition_startup_error: Option<AppError>,
    dataset: Mutex<Option<Dataset>>,
    dataset_dir_picker: Mutex<Box<dyn Fn() -> Option<PathBuf> + Send>>,
    review: ReviewService,
    review_activity: Mutex<ReviewActivityService>,
    secret_limiter: Mutex<RateLimiter>,
    probe: ProbeService,
    images: Mutex<ImageService>,
    picker: Mutex<Box<dyn Fn() -> Vec<PathBuf> + Send>>,
    maintenance: Mutex<Maintenance>,
    artifact_picker: Mutex<SavePicker>,
    backup_picker: Mutex<BackupPicker>,
    backup_codec: TokenCodec,
    close_cancelled: Mutex<Option<CloseRequest>>,
}

impl AppState {
    pub fn from_layout(layout: Option<StorageLayout>) -> Self {
        let appearance = layout.as_ref().map(|layout| load_appearance(&layout.shell));
        let (mut ledger, ledger_startup_error) = match layout.as_ref().map(LedgerStore::open) {
            Some(Ok(ledger)) => (Some(ledger), None),
            Some(Err(error)) => (None, Some(error)),
            None => (None, None),
        };
        let epoch = ledger
            .as_ref()
            .map(|ledger| ledger.epoch().to_owned())
            .or_else(|| layout.is_none().then(|| Uuid::new_v4().to_string()));
        let images = ImageService::default();
        if let Some(ledger) = ledger.as_mut() {
            images.startup(ledger);
        }
        let recognition_startup_error = ledger
            .as_mut()
            .and_then(|ledger| RecognitionService::recover(ledger).err());
        let revision = ledger
            .as_ref()
            .and_then(|ledger| ledger.revision().ok())
            .unwrap_or(0);
        let secrets = SecretStore::new(
            layout.as_ref().map(|paths| paths.secrets.as_path()),
            Box::new(DpapiEncryption),
        );
        let logs = layout.as_ref().map(|paths| paths.logs.clone());
        let dataset = layout
            .as_ref()
            .zip(ledger.as_ref())
            .and_then(|(layout, ledger)| {
                ledger.assert_writable().ok()?;
                Dataset::open(&layout.root, ledger.ledger_id(), ledger.epoch()).ok()
            });
        Self {
            secrets: Arc::new(Mutex::new(secrets)),
            recognition: Arc::new(RecognitionService::default()),
            recognition_startup_error,
            dataset: Mutex::new(dataset),
            dataset_dir_picker: Mutex::new(Box::new(|| {
                rfd::FileDialog::new()
                    .set_title("选择数据集保存目录（将在其中建立独立导出文件夹）")
                    .pick_folder()
            })),
            review: ReviewService::default(),
            review_activity: Mutex::new(ReviewActivityService::default()),
            secret_limiter: Mutex::new(RateLimiter::new(SECRET_SUBMIT_RATE_LIMIT)),
            probe: ProbeService::new(logs, Box::new(ReqwestTransport)),
            images: Mutex::new(images),
            picker: Mutex::new(Box::new(pick_images)),
            maintenance: Mutex::new(Maintenance::default()),
            artifact_picker: Mutex::new(Box::new(maintenance::pick_save)),
            backup_picker: Mutex::new(Box::new(maintenance::pick_backup)),
            backup_codec: TokenCodec::default(),
            close_cancelled: Mutex::new(None),
            layout,
            data_epoch: Mutex::new(epoch),
            data_revision: AtomicI64::new(revision),
            ledger: Arc::new(Mutex::new(ledger)),
            ledger_startup_error,
            appearance: Mutex::new(appearance.unwrap_or_default()),
            close: Mutex::new(CloseHandshake::default()),
            desktop: Mutex::new(DesktopServices::default()),
            foreground_clock: Mutex::new(ForegroundClock::default()),
        }
    }

    pub fn from_env() -> Self {
        Self::from_layout(resolve_storage_layout().ok())
    }

    pub(crate) fn request_native_close(&self) -> NativeClose {
        let Ok(epoch) = self.data_epoch.lock() else {
            return NativeClose::Prevent(None);
        };
        match (epoch.as_deref(), self.close.lock()) {
            (Some(epoch), Ok(mut close)) => close.request(epoch),
            _ => NativeClose::Prevent(None),
        }
    }

    pub(crate) fn take_cancelled_close(&self) -> Option<CloseRequest> {
        self.close_cancelled.lock().ok()?.take()
    }

    fn post_restore(&self, ledger: &mut LedgerStore) {
        if let Ok(mut epoch) = self.data_epoch.lock() {
            *epoch = Some(ledger.epoch().to_owned());
            if let Ok(mut close) = self.close.lock() {
                let cancelled = close.reset();
                if let (Some(request), Ok(mut output)) = (cancelled, self.close_cancelled.lock()) {
                    *output = Some(request);
                }
            }
        }
        if let Ok(mut images) = self.images.lock() {
            *images = ImageService::default();
            images.startup(ledger);
        }
        if let Ok(mut maintenance) = self.maintenance.lock() {
            maintenance.sync(ledger);
        }
        self.recognition.cancel_generation();
        let _ = RecognitionService::recover(ledger);
        self.reconcile_dataset(ledger);
    }

    fn reconcile_dataset(&self, ledger: &LedgerStore) {
        let (Some(layout), Ok(mut dataset)) = (&self.layout, self.dataset.lock()) else {
            return;
        };
        if ledger.assert_writable().is_err() {
            if let Some(old) = dataset.take() {
                old.shutdown();
            }
            return;
        }
        if let Some(current) = dataset.as_ref().filter(|d| d.bound_to(ledger.ledger_id())) {
            let _ = current.reset_epoch(ledger.epoch());
            return;
        }
        if let Some(old) = dataset.take() {
            old.shutdown();
        }
        *dataset = Dataset::open(&layout.root, ledger.ledger_id(), ledger.epoch()).ok();
    }

    fn require_dataset(&self) -> Result<Dataset, AppError> {
        self.dataset
            .lock()
            .map_err(|_| AppError::unexpected())?
            .clone()
            .ok_or_else(|| AppError::new("RECOVERY_REQUIRED"))
    }

    pub(crate) fn authorize_image_drop(&self, paths: &[PathBuf]) {
        if let Ok(ledger) = self.ledger.lock() {
            if let Some(ledger) = ledger.as_ref() {
                if let Ok(mut images) = self.images.lock() {
                    images.authorize_drop(paths.to_vec(), ledger.epoch());
                }
            }
        }
    }

    pub(crate) fn read_image_resource(&self, token: &str) -> Result<Vec<u8>, AppError> {
        if !is_uuid_v4(token) {
            return Err(AppError::new("PERMISSION_DENIED"));
        }
        let mut ledger = self.ledger.lock().map_err(|_| AppError::unexpected())?;
        self.images
            .lock()
            .map_err(|_| AppError::unexpected())?
            .read_resource(self.require_ledger(&mut ledger)?, token)
    }

    fn require_ledger<'a>(
        &self,
        ledger: &'a mut Option<LedgerStore>,
    ) -> Result<&'a mut LedgerStore, AppError> {
        ledger.as_mut().ok_or_else(|| {
            self.ledger_startup_error
                .clone()
                .unwrap_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))
        })
    }

    pub(crate) fn sample_foreground(&self, foreground: bool) -> ForegroundSample {
        self.foreground_clock
            .lock()
            .map_or(ForegroundSample::default(), |mut clock| ForegroundSample {
                foreground,
                millis: clock.sample(foreground),
            })
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        if let Ok(Some(dataset)) = self.dataset.get_mut() {
            dataset.shutdown();
        }
        self.recognition.stop();
    }
}

const fn rule(allow_null_epoch: bool, required_keys: &'static [&'static str]) -> ChannelRule {
    ChannelRule {
        allow_null_epoch,
        require_mutation_id: false,
        required_keys,
        optional_keys: &[],
    }
}

// Echo only names already published by the shared TypeScript IPC contract.
const UNMIGRATED_CHANNELS: &[&str] = &[];

fn not_implemented(channel: &str) -> AppError {
    let capability = UNMIGRATED_CHANNELS
        .iter()
        .copied()
        .find(|known| *known == channel)
        .unwrap_or("unknown");
    AppError::new("NOT_IMPLEMENTED")
        .with_details(json!({ "capability": capability, "step": "tauri-migration" }))
}

pub fn dispatch_ipc(
    state: &AppState,
    sender_label: &str,
    channel: &str,
    raw_request: Value,
) -> Value {
    dispatch_ipc_with_foreground(
        state,
        sender_label,
        channel,
        raw_request,
        ForegroundSample::default(),
    )
}

pub(crate) fn dispatch_ipc_with_foreground(
    state: &AppState,
    sender_label: &str,
    channel: &str,
    raw_request: Value,
    foreground: ForegroundSample,
) -> Value {
    let mut base = EnvelopeBase {
        request_id: extract_request_id(&raw_request),
        data_epoch: None,
        data_revision: 0,
    };
    if sender_label != "main" {
        let error =
            AppError::new("PERMISSION_DENIED").with_details(json!({ "reason": "NON_MAIN_WINDOW" }));
        return build_error_envelope(base, error.to_payload());
    }

    let Ok(epoch) = state.data_epoch.lock() else {
        return build_error_envelope(base, AppError::unexpected().to_payload());
    };
    base.data_epoch = epoch.clone();
    drop(epoch);
    // Native picker and HTTPS may block, so neither runs while holding the ledger mutex.
    if matches!(channel, "provider.probe" | "image.select" | "artifact.save" | "backup.select" | "dataset.save") {
        let result = match channel {
            "artifact.save" => dispatch_artifact_save(state, &raw_request, base.data_epoch.as_deref()),
            "backup.select" => dispatch_backup_select(state, &raw_request, base.data_epoch.as_deref()),
            "dataset.save" => dispatch_dataset_save(state, &raw_request, base.data_epoch.as_deref()),
            _ => dispatch_long_running(state, channel, &raw_request, base.data_epoch.as_deref()),
        };
        if let Ok(ledger) = state.ledger.lock() {
            if let Some(revision) = ledger.as_ref().and_then(|ledger| ledger.revision().ok()) {
                state.data_revision.store(revision, Ordering::SeqCst);
            }
        }
        base.data_revision = state.data_revision.load(Ordering::SeqCst);
        if let Ok(epoch) = state.data_epoch.lock() {
            base.data_epoch = epoch.clone();
        }
        return reply(base, result);
    }
    let Ok(mut ledger) = state.ledger.lock() else {
        return build_error_envelope(base, AppError::unexpected().to_payload());
    };
    if let Some(ledger) = ledger.as_ref() {
        base.data_epoch = Some(ledger.epoch().to_owned());
    }
    let statistics_rule = statistics::channel_rule(channel);
    let achievement_rule = achievements::channel_rule(channel);
    let ledger_rule = ledger_validation::channel_rule(channel);
    let result = if let Some(spec) = crate::backup::channel_rule(channel, &raw_request["payload"]) {
        (|| {
            let request = validate_request(&spec, &raw_request, base.data_epoch.as_deref())?;
            let layout = state.layout.as_ref().ok_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))?;
            let ledger = state.require_ledger(&mut ledger)?;
            let result = crate::backup::dispatch(layout, ledger, &state.backup_codec, channel, &request);
            if Some(ledger.epoch()) != base.data_epoch.as_deref() {
                state.post_restore(ledger);
                base.data_epoch = Some(ledger.epoch().to_owned());
            } else if channel == "backup.restore" && result.is_ok() {
                state.reconcile_dataset(ledger);
            }
            result
        })()
    } else if matches!(channel, "dataset.read" | "dataset.command") {
        (|| {
            let reading = channel == "dataset.read";
            let spec = if reading { rule(false, &["kind", "id"]) } else { mutation_rule(&["command"]) };
            let request = validate_request(&spec, &raw_request, base.data_epoch.as_deref())?;
            let payload = &raw_request["payload"];
            let (valid, field) = if reading {
                (dataset::valid_read(payload), "payload")
            } else {
                (dataset::valid_command(&payload["command"]), "payload.command")
            };
            if !valid {
                return Err(AppError::new("FIELD_INVALID").with_field(field, "INVALID_DATASET_INPUT"));
            }
            let dataset = state.require_dataset()?;
            let ledger = state.require_ledger(&mut ledger)?;
            ledger.assert_writable()?;
            if !dataset.current_for(ledger.ledger_id(), ledger.epoch()) {
                return Err(AppError::new("RECOVERY_REQUIRED"));
            }
            if reading {
                dataset.read(payload)
            } else {
                dataset.command(&payload["command"], mutation_id(&request)?, ledger, &state.secrets)
            }
        })()
    } else if matches!(channel, "transaction.exportCsv" | "backup.artifact" | "backup.import") {
        (|| {
            let spec = match channel {
                "transaction.exportCsv" => mutation_rule(&["filter", "snapshotRevision"]),
                "backup.artifact" => rule(false, &["backupId"]),
                _ => mutation_rule(&["selectionToken","containsPrivateDataAcknowledged"]),
            };
            let request = validate_request(&spec, &raw_request, base.data_epoch.as_deref())?;
            let ledger = state.require_ledger(&mut ledger)?;
            let layout = state.layout.as_ref().ok_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))?;
            let mut maintenance = state.maintenance.lock().map_err(|_| AppError::unexpected())?;
            let payload = request.payload;
            let id = |key: &str| payload[key].as_str().filter(|id| is_uuid_v4(id)).ok_or_else(invalid_maintenance_input);
            match channel {
                "transaction.exportCsv" if maintenance::validates_csv(payload) => maintenance.csv(ledger, payload, mutation_id(&request)?),
                "backup.artifact" => maintenance.backup_artifact(layout, ledger, id("backupId")?),
                "backup.import" if payload["containsPrivateDataAcknowledged"] == true => {
                    maintenance.import_backup(layout, ledger, id("selectionToken")?, mutation_id(&request)?)
                }
                _ => Err(invalid_maintenance_input()),
            }
        })()
    } else if let Some(spec) = statistics_rule.or(achievement_rule).or(ledger_rule) {
        (|| {
            let request = validate_request(&spec, &raw_request, base.data_epoch.as_deref())?;
            if statistics_rule.is_some() {
                statistics::validate_payload(channel, request.payload)?;
            } else if ledger_rule.is_some() {
                ledger_validation::validate_payload(channel, request.payload)?;
            }
            let ledger = ledger.as_mut().ok_or_else(|| {
                state
                    .ledger_startup_error
                    .clone()
                    .unwrap_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))
            })?;
            if statistics_rule.is_some() {
                statistics::dispatch(ledger.read_context(), channel, request.payload)
            } else if achievement_rule.is_some() {
                achievements::dispatch(ledger, channel, &request, foreground)
            } else {
                ledger.dispatch(channel, &request)
            }
        })()
    } else if let Some(spec) = review_import_rule(channel, &raw_request["payload"]) {
        (|| {
            let request = validate_request(&spec, &raw_request, base.data_epoch.as_deref())?;
            let input = json!(request.payload);
            validate_review_import_input(channel, &input)?;
            if channel == "skeleton.mockRecognition" {
                return recognition::mock_diagnostic(&input["scenario"]);
            }
            dispatch_review_import(
                state,
                state.require_ledger(&mut ledger)?,
                channel,
                &input,
                request.mutation_id,
            )
        })()
    } else if let Some(spec) = image_rule(channel) {
        (|| {
            let request = validate_request(&spec, &raw_request, base.data_epoch.as_deref())?;
            validate_image_input(channel, request.payload)?;
            dispatch_image(state, state.require_ledger(&mut ledger)?, channel, &request)
        })()
    } else {
        dispatch(
            state,
            channel,
            &raw_request,
            base.data_epoch.as_deref(),
            ledger.as_ref().map(LedgerStore::ledger_id),
        )
    };
    let snapshot_revision = if statistics_rule.is_some() {
        result
            .as_ref()
            .ok()
            .and_then(|data| data["scope"]["revision"].as_i64())
    } else {
        None
    };
    if let Some(revision) =
        snapshot_revision.or_else(|| ledger.as_ref().and_then(|ledger| ledger.revision().ok()))
    {
        state.data_revision.store(revision, Ordering::SeqCst);
    }
    base.data_revision = state.data_revision.load(Ordering::SeqCst);
    reply(base, result)
}

fn reply(base: EnvelopeBase, result: Result<Value, AppError>) -> Value {
    match result {
        Ok(data) => build_ok_envelope(base, data),
        Err(error) => build_error_envelope(base, error.to_payload()),
    }
}

fn dispatch(
    state: &AppState,
    channel: &str,
    raw: &Value,
    epoch: Option<&str>,
    ledger_id: Option<&str>,
) -> Result<Value, AppError> {
    // M1-A already sends providerId. The M1-B spelling is accepted as an alias,
    // with exactly one of the two required for a valid request.
    let provider_key = if raw["payload"].get("providerId").is_some() {
        "providerId"
    } else {
        "provider"
    };

    let spec = match channel {
        "appearance.read" | "settings.ai" | "settings.status" | "settings.readStatus" => {
            rule(true, &[])
        }
        "provider.capabilities" if provider_key == "providerId" => rule(true, &["providerId"]),
        "provider.capabilities" => rule(true, &["provider"]),
        "settings.saveSecret" => ChannelRule {
            optional_keys: &["secret", "persistence"],
            ..mutation_rule(&["action", "expectedVersion"])
        },
        "appearance.apply" => rule(false, &["source"]),
        "privacy.copy" | "window.openBillingDocs" => rule(false, &[]),
        "window.closeReady" => rule(false, &["ready"]),
        "window.resolveClose" => rule(false, &["requestId", "decision"]),
        _ => return Err(not_implemented(channel)),
    };
    let request = validate_request(&spec, raw, epoch)?;

    match channel {
        "appearance.read" => {
            let theme = state
                .appearance
                .lock()
                .map_err(|_| AppError::unexpected())?;
            Ok(json!(*theme))
        }
        "appearance.apply" => apply_appearance(state, &request.payload["source"]),
        "settings.ai" => {
            let status = state
                .secrets
                .lock()
                .map_err(|_| AppError::unexpected())?
                .status();
            let verified = state.probe.verified_evidence_id(&status)?.is_some();
            Ok(json!({
                "billingTarget": {"endpoint":DEEPSEEK_ENDPOINT,"model":DEEPSEEK_MODEL},
                "provider":"deepseek","model":DEEPSEEK_MODEL,"promptVersion":PROMPT_VERSION,
                "schemaVersion":CANDIDATE_SCHEMA_VERSION,"readiness":if verified {"ready"} else {"needs_probe"},
                "secretMode":status.mode,"configured":status.configured,"settingsVersion":status.version,"ledgerId":ledger_id,
            }))
        }
        "settings.status" | "settings.readStatus" => {
            let status = state
                .secrets
                .lock()
                .map_err(|_| AppError::unexpected())?
                .status();
            Ok(json!(status))
        }
        "settings.saveSecret" => {
            validate_secret_input(request.payload)?;
            let mut limiter = state
                .secret_limiter
                .lock()
                .map_err(|_| AppError::unexpected())?;
            limiter.consume("SECRET_RATE_LIMIT")?;
            let mut secrets = state.secrets.lock().map_err(|_| AppError::unexpected())?;
            Ok(json!(secrets.save(request.payload, mutation_id(&request)?)?))
        }
        "provider.capabilities" => provider_capabilities(state, request.payload, provider_key),
        "privacy.copy" => {
            let desktop = state.desktop.lock().map_err(|_| AppError::unexpected())?;
            (desktop.copy)(&privacy_text())?;
            Ok(json!({ "copied": true, "version": PRIVACY_VERSION }))
        }
        "window.openBillingDocs" => {
            let desktop = state.desktop.lock().map_err(|_| AppError::unexpected())?;
            (desktop.open)(BILLING_DOCS)?;
            Ok(Value::Null)
        }
        "window.closeReady" => {
            let ready = request.payload["ready"]
                .as_bool()
                .ok_or_else(invalid_window_input)?;
            state.close.lock().map_err(|_| AppError::unexpected())?.set_ready(ready);
            Ok(Value::Null)
        }
        "window.resolveClose" => {
            let request_id = request.payload["requestId"].as_str();
            let decision = request.payload["decision"].as_str();
            if !request_id.is_some_and(is_uuid_v4) || !matches!(decision, Some("allow" | "cancel"))
            {
                return Err(invalid_window_input());
            }
            state.close.lock().map_err(|_| AppError::unexpected())?.resolve(
                request_id.unwrap(),
                epoch.ok_or_else(|| AppError::new("STATE_CONFLICT"))?,
                decision == Some("allow"),
            )?;
            Ok(Value::Null)
        }
        _ => Err(AppError::unexpected()),
    }
}

fn invalid_window_input() -> AppError {
    AppError::new("FIELD_INVALID").with_field("payload", "INVALID_WINDOW_INPUT")
}

fn invalid_maintenance_input() -> AppError {
    AppError::new("FIELD_INVALID").with_field("payload", "INVALID_MAINTENANCE_INPUT")
}

fn dispatch_dataset_save(
    state: &AppState,
    raw: &Value,
    epoch: Option<&str>,
) -> Result<Value, AppError> {
    let request = validate_request(&mutation_rule(&["artifactId"]), raw, epoch)?;
    let artifact = &request.payload["artifactId"];
    if !dataset::artifact_id(artifact) {
        return Err(
            AppError::new("FIELD_INVALID").with_field("payload.artifactId", "INVALID_ARTIFACT")
        );
    }
    let epoch = epoch.ok_or_else(|| AppError::new("RECOVERY_REQUIRED"))?;
    let (dataset, ledger_id) = {
        let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
        let dataset = state.require_dataset()?;
        let ledger = state.require_ledger(&mut guard)?;
        if ledger.epoch() != epoch {
            return Err(AppError::new("STALE_EPOCH"));
        }
        ledger.assert_writable()?;
        if !dataset.current_for(ledger.ledger_id(), epoch) {
            return Err(AppError::new("RECOVERY_REQUIRED"));
        }
        (dataset, ledger.ledger_id().to_owned())
    };
    let check_ledger = |ledger: &LedgerStore| {
        if ledger.epoch() != epoch || ledger.ledger_id() != ledger_id {
            return Err(AppError::new("STALE_EPOCH"));
        }
        ledger.assert_writable()
    };
    dataset.save(
        artifact.as_str().unwrap(),
        mutation_id(&request)?,
        epoch,
        || {
            let chosen = {
                let pick = state
                    .dataset_dir_picker
                    .lock()
                    .map_err(|_| AppError::unexpected())?;
                pick()
            };
            let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
            check_ledger(state.require_ledger(&mut guard)?)?;
            Ok(chosen)
        },
        |publish| {
            let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
            check_ledger(state.require_ledger(&mut guard)?)?;
            publish()
        },
    )
}

fn dispatch_artifact_save(state: &AppState, raw: &Value, epoch: Option<&str>) -> Result<Value, AppError> {
    let request = validate_request(&mutation_rule(&["artifactId"]), raw, epoch)?;
    if !maintenance::validates_artifact(request.payload) {
        return Err(invalid_maintenance_input());
    }
    let artifact_id = request.payload["artifactId"].as_str().unwrap();
    let id = mutation_id(&request)?;
    let picker = state.artifact_picker.lock().map_err(|_| AppError::unexpected())?;
    let name = {
        let mut ledger = state.ledger.lock().map_err(|_| AppError::unexpected())?;
        let ledger = state.require_ledger(&mut ledger)?;
        if Some(ledger.epoch()) != epoch {
            return Err(AppError::new("STALE_EPOCH"));
        }
        let (replay, name) = state.maintenance.lock().map_err(|_| AppError::unexpected())?
            .save_info(ledger, artifact_id, id)?;
        if let Some(replay) = replay {
            return Ok(replay);
        }
        name
    };
    let chosen = picker(&name);
    let mut ledger = state.ledger.lock().map_err(|_| AppError::unexpected())?;
    let ledger = state.require_ledger(&mut ledger)?;
    if Some(ledger.epoch()) != epoch {
        return Err(AppError::new("STALE_EPOCH"));
    }
    let root = &state.layout.as_ref().ok_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))?.root;
    state.maintenance.lock().map_err(|_| AppError::unexpected())?
        .save(ledger, root, artifact_id, id, chosen.as_deref())
}

fn dispatch_backup_select(state: &AppState, raw: &Value, epoch: Option<&str>) -> Result<Value, AppError> {
    validate_request(&rule(false, &[]), raw, epoch)?;
    let layout = state.layout.as_ref().ok_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))?;
    let picker = state.backup_picker.lock().map_err(|_| AppError::unexpected())?;
    {
        let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
        let ledger = state.require_ledger(&mut guard)?;
        if Some(ledger.epoch()) != epoch { return Err(AppError::new("STALE_EPOCH")); }
    }
    let path = picker();
    let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
    let ledger = state.require_ledger(&mut guard)?;
    if Some(ledger.epoch()) != epoch { return Err(AppError::new("STALE_EPOCH")); }
    state.maintenance.lock().map_err(|_| AppError::unexpected())?
        .select_backup(layout, ledger, path.as_deref())
}

fn apply_appearance(state: &AppState, source: &Value) -> Result<Value, AppError> {
    let source = serde_json::from_value::<ThemeSource>(source.clone()).map_err(|_| {
        AppError::new("FIELD_INVALID").with_field("payload.source", "EXPECTED_THEME_SOURCE")
    })?;
    let layout = state
        .layout
        .as_ref()
        .ok_or_else(|| AppError::new("STORAGE_UNAVAILABLE"))?;
    let mut appearance = state
        .appearance
        .lock()
        .map_err(|_| AppError::unexpected())?;
    *appearance = save_appearance(&layout.shell, source)?;
    Ok(json!(source))
}

fn provider_capabilities(
    state: &AppState,
    payload: &Map<String, Value>,
    provider_key: &str,
) -> Result<Value, AppError> {
    let (provider, adapter_version, model, structured_output_status) =
        match payload[provider_key].as_str() {
            Some("deepseek") => (
                "deepseek",
                "deepseek-adapter/0.1.0-probe",
                DEEPSEEK_MODEL,
                "unverified",
            ),
            Some("mock") => ("mock", "mock-adapter/1.0.0", MOCK_MODEL, "verified"),
            _ => {
                return Err(AppError::new("FIELD_INVALID")
                    .with_field(&format!("payload.{provider_key}"), "UNKNOWN_PROVIDER"))
            }
        };
    let evidence_id = if provider == "deepseek" {
        let status = state
            .secrets
            .lock()
            .map_err(|_| AppError::unexpected())?
            .status();
        state.probe.verified_evidence_id(&status)?
    } else {
        None
    };
    let structured_output_status = if evidence_id.is_some() {
        "verified"
    } else {
        structured_output_status
    };
    Ok(json!({
        "providerId": provider, "adapterVersion": adapter_version, "supportsImage": true,
        "structuredOutputStatus": structured_output_status, "trainingSubmitSupported": false,
        "model": model, "probeEvidenceId": evidence_id,
    }))
}

fn mutation_rule(required_keys: &'static [&'static str]) -> ChannelRule {
    ChannelRule {
        require_mutation_id: true,
        ..rule(false, required_keys)
    }
}

fn mutation_id<'a>(request: &ValidatedRequest<'a>) -> Result<&'a str, AppError> {
    request.mutation_id.ok_or_else(AppError::unexpected)
}

fn validate_secret_input(payload: &Map<String, Value>) -> Result<(), AppError> {
    let mut issues = Vec::new();
    let mut issue = |key, code: &str| {
        issues.push(FieldIssue {
            path: format!("payload.{key}"),
            code: code.into(),
        })
    };
    if safe_integer(&payload["expectedVersion"], 0, MAX_SAFE_INTEGER).is_none() {
        issue("expectedVersion", "EXPECTED_VERSION");
    }
    match payload["action"].as_str() {
        Some("remove") => {
            for key in ["secret", "persistence"] {
                if payload.contains_key(key) {
                    issue(key, "NOT_ALLOWED_ON_REMOVE");
                }
            }
        }
        Some("save") => {
            if let Some(secret) = payload.get("secret").and_then(Value::as_str) {
                if !(1..=512).contains(&secret.encode_utf16().count()) {
                    issue("secret", "SECRET_LENGTH");
                }
                if !secret.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
                    issue("secret", "CONTROL_CHARACTER");
                }
            } else {
                issue("secret", "EXPECTED_STRING");
            }
            if !matches!(
                payload.get("persistence").and_then(Value::as_str),
                Some("encrypted" | "session")
            ) {
                issue("persistence", "EXPECTED_ENCRYPTED_OR_SESSION");
            }
        }
        _ => issue("action", "EXPECTED_SAVE_OR_REMOVE"),
    }
    if issues.is_empty() {
        return Ok(());
    }
    let mut error = AppError::new("FIELD_INVALID");
    for issue in issues {
        error = error.with_field(&issue.path, &issue.code);
    }
    Err(error)
}

fn review_import_rule(channel: &str, input: &Value) -> Option<ChannelRule> {
    Some(match channel {
        "skeleton.mockRecognition" => rule(true, &["scenario"]),
        "recognition.start" => mutation_rule(&[
            "images",
            "provider",
            "promptVersion",
            "uploadConsent",
            "forceNew",
            "reason",
        ]),
        "recognition.cancel" => mutation_rule(&["jobId", "expectedVersion"]),
        "recognition.retry" | "recognition.resume" => mutation_rule(&[
            "jobId",
            "expectedVersion",
            "possibleChargeAccepted",
            "uploadConsent",
        ]),
        "recognition.status" => rule(false, &["jobId", "statusFilter", "page"]),
        "candidate.list" => ChannelRule {
            optional_keys: &["reviewStates"],
            ..rule(false, &["jobId", "page"])
        },
        "candidate.delete" | "candidate.restore" => mutation_rule(&["id", "expectedVersion"]),
        "candidate.reject" => mutation_rule(&["id", "expectedVersion", "reason"]),
        "candidate.update" => ChannelRule {
            optional_keys: &[
                "patch",
                "duplicateResolution",
                "reviewDigest",
                "warningCode",
                "field",
            ],
            ..mutation_rule(&["id", "expectedVersion", "action", "reason"])
        },
        "candidate.approve" => ChannelRule {
            optional_keys: &[
                "id",
                "expectedVersion",
                "confirmation",
                "items",
                "previewToken",
            ],
            require_mutation_id: matches!(input["mode"].as_str(), Some("single" | "commit")),
            ..rule(false, &["mode"])
        },
        "review.activity" => rule(false, &["jobId", "event"]),
        "review.metrics" => rule(false, &["jobId"]),
        _ => return None,
    })
}

fn exact_keys(value: &Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == keys.len() && keys.iter().all(|k| o.contains_key(*k)))
}

fn uuid_value(value: &Value) -> bool {
    value.as_str().is_some_and(is_uuid_v4)
}

fn hash_value(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')))
}

fn wire_text(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.encode_utf16().count() <= max)
}

fn enum_value(value: &Value, allowed: &[&str]) -> bool {
    value.as_str().is_some_and(|s| allowed.contains(&s))
}

fn enum_array(value: &Value, allowed: &[&str]) -> bool {
    value.as_array().is_some_and(|items| {
        items.len() <= allowed.len() && items.iter().all(|v| enum_value(v, allowed))
    })
}

fn job_version(input: &Value) -> bool {
    uuid_value(&input["jobId"])
        && safe_integer(&input["expectedVersion"], 1, 2_147_483_646).is_some()
}

fn candidate_version(input: &Value) -> bool {
    uuid_value(&input["id"]) && safe_integer(&input["expectedVersion"], 1, 2_147_483_647).is_some()
}

fn upload_consent(value: &Value) -> bool {
    exact_keys(value, &["preparedHash", "confirmed", "noticeVersion"])
        && hash_value(&value["preparedHash"])
        && value["confirmed"] == true
        && value["noticeVersion"] == NOTICE_VERSION
}

fn valid_start(input: &Value) -> bool {
    let (Some(images), Some(consents)) = (
        input["images"].as_array(),
        input["uploadConsent"].as_array(),
    ) else {
        return false;
    };
    (1..=20).contains(&images.len())
        && images.iter().all(|item| {
            exact_keys(item, &["imageAssetId", "preparedHash"])
                && uuid_value(&item["imageAssetId"])
                && hash_value(&item["preparedHash"])
        })
        && consents.len() == images.len()
        && consents.iter().all(upload_consent)
        && enum_value(&input["provider"], &["mock", "deepseek"])
        && input["promptVersion"] == IMPORT_PROMPT
        && input["forceNew"].is_boolean()
        && (input["reason"].is_null()
            || (wire_text(&input["reason"], 500)
                && input["reason"].as_str().is_some_and(|s| {
                    !s.trim_matches(|c: char| {
                        (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}'
                    })
                    .is_empty()
                })))
        && (input["forceNew"] != true || !input["reason"].is_null())
}

fn valid_page(page: &Value) -> bool {
    exact_keys(page, &["limit", "cursor"])
        && safe_integer(&page["limit"], 1, 100).is_some()
        && (page["cursor"].is_null() || wire_text(&page["cursor"], 2048))
}

fn valid_patch(patch: &Value) -> bool {
    patch.as_object().is_some_and(|o| {
        !o.is_empty()
            && o.iter().all(|(k, v)| {
                EDITABLE_FIELDS.contains(&k.as_str())
                    && if v.is_null() {
                        k != "timePrecision"
                    } else {
                        match k.as_str() {
                            "amountFen" => {
                                safe_integer(v, -MAX_SAFE_INTEGER, MAX_SAFE_INTEGER).is_some()
                            }
                            "timePrecision" => enum_value(v, &["unknown", "date", "minute"]),
                            "transactionKind" => enum_value(
                                v,
                                &[
                                    "expense", "refund", "transfer", "income", "failed", "closed",
                                ],
                            ),
                            "amountBasis" => enum_value(v, &["paid_total", "line_payment"]),
                            "groupKey" => v.as_str().is_some_and(|s| {
                                (1..=64).contains(&s.len())
                                    && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
                            }),
                            _ => wire_text(v, 100),
                        }
                    }
            })
    })
}

fn valid_update(input: &Value) -> bool {
    if !candidate_version(input)
        || crate::ledger::store::review_text(&input["reason"], 500).is_err()
    {
        return false;
    }
    let mut keys = vec!["id", "expectedVersion", "reason", "action"];
    let valid = match input["action"].as_str() {
        Some("edit") => {
            keys.push("patch");
            valid_patch(&input["patch"])
        }
        Some("reopen") => true,
        Some("resolve_duplicate") => {
            keys.extend(["duplicateResolution", "reviewDigest"]);
            enum_value(&input["duplicateResolution"], &["distinct", "duplicate"])
                && hash_value(&input["reviewDigest"])
        }
        Some("resolve_warning") => {
            keys.extend(["warningCode", "field", "reviewDigest"]);
            wire_text(&input["warningCode"], 64)
                && (input["field"].is_null() || wire_text(&input["field"], 64))
                && hash_value(&input["reviewDigest"])
        }
        _ => false,
    };
    valid && exact_keys(input, &keys)
}

fn valid_approval_item(input: &Value, keys: &[&str]) -> bool {
    let confirm = &input["confirmation"];
    exact_keys(input, keys)
        && candidate_version(input)
        && exact_keys(
            confirm,
            &[
                "amount",
                "date",
                "name",
                "category",
                "confirmedVersion",
                "reviewDigest",
            ],
        )
        && ["amount", "date", "name", "category"]
            .into_iter()
            .all(|key| confirm[key].is_boolean())
        && safe_integer(&confirm["confirmedVersion"], 1, 2_147_483_647).is_some()
        && hash_value(&confirm["reviewDigest"])
}

fn valid_approval(input: &Value) -> bool {
    match input["mode"].as_str() {
        Some("single") => {
            valid_approval_item(input, &["mode", "id", "expectedVersion", "confirmation"])
        }
        Some("commit") => {
            exact_keys(input, &["mode", "previewToken"])
                && wire_text(&input["previewToken"], 200_000)
        }
        Some("preview") => {
            exact_keys(input, &["mode", "items"])
                && input["items"].as_array().is_some_and(|items| {
                    let mut seen = HashSet::new();
                    (1..=100).contains(&items.len())
                        && items.iter().all(|item| {
                            valid_approval_item(item, &["id", "expectedVersion", "confirmation"])
                                && seen.insert(item["id"].as_str())
                        })
                })
        }
        _ => false,
    }
}

fn validate_review_import_input(channel: &str, input: &Value) -> Result<(), AppError> {
    let job_or_null = || input["jobId"].is_null() || uuid_value(&input["jobId"]);
    let valid = match channel {
        "skeleton.mockRecognition" => return Ok(()),
        "recognition.start" => valid_start(input),
        "recognition.cancel" => job_version(input),
        "recognition.retry" | "recognition.resume" => {
            job_version(input)
                && input["possibleChargeAccepted"] == true
                && upload_consent(&input["uploadConsent"])
        }
        "recognition.status" => {
            job_or_null()
                && valid_page(&input["page"])
                && enum_array(&input["statusFilter"], JOB_STATES)
        }
        "candidate.list" => {
            job_or_null()
                && valid_page(&input["page"])
                && input
                    .get("reviewStates")
                    .is_none_or(|states| enum_array(states, REVIEW_STATES))
        }
        "candidate.delete" | "candidate.restore" => candidate_version(input),
        "candidate.reject" => {
            candidate_version(input)
                && crate::ledger::store::review_text(&input["reason"], 500).is_ok()
        }
        "candidate.update" => valid_update(input),
        "candidate.approve" => valid_approval(input),
        "review.activity" => {
            uuid_value(&input["jobId"]) && enum_value(&input["event"], ACTIVITY_EVENTS)
        }
        "review.metrics" => job_or_null(),
        _ => false,
    };
    if valid {
        return Ok(());
    }
    let issue = if channel.starts_with("review.") {
        "INVALID_MAINTENANCE_INPUT"
    } else if channel.starts_with("recognition.") || channel == "candidate.list" {
        "INVALID_IMPORT_INPUT"
    } else {
        "INVALID_REVIEW_INPUT"
    };
    Err(AppError::new("PAYLOAD_INVALID").with_field("payload", issue))
}

fn dispatch_review_import(
    state: &AppState,
    ledger: &mut LedgerStore,
    channel: &str,
    input: &Value,
    mutation: Option<&str>,
) -> Result<Value, AppError> {
    let mutation = || {
        mutation.ok_or_else(|| {
            AppError::new("PAYLOAD_INVALID")
                .with_field("request.mutationId", "MUTATION_ID_REQUIRED")
        })
    };
    match channel {
        "recognition.status" => state.recognition.status(ledger, input),
        "recognition.start" | "recognition.cancel" | "recognition.retry" | "recognition.resume" => {
            if let Some(error) = &state.recognition_startup_error {
                return Err(error.clone());
            }
            let result =
                state
                    .recognition
                    .mutate(ledger, &state.secrets, channel, input, mutation()?)?;
            state.recognition.wake(&state.ledger, &state.secrets);
            Ok(result)
        }
        "candidate.list" => state.review.list(ledger, &state.recognition.codec, input),
        "candidate.approve" if input["mode"] == "preview" => state.review.preview(ledger, input),
        "candidate.approve" | "candidate.update" | "candidate.reject" | "candidate.delete"
        | "candidate.restore" => state.review.mutate(ledger, channel, input, mutation()?),
        "review.activity" => state
            .review_activity
            .lock()
            .map_err(|_| AppError::unexpected())?
            .record(ledger, input, crate::ledger::now_millis()),
        "review.metrics" => ReviewActivityService::metrics(ledger, input["jobId"].as_str()),
        _ => Err(AppError::unexpected()),
    }
}

fn image_rule(channel: &str) -> Option<ChannelRule> {
    Some(match channel {
        "image.select" => rule(false, &[]),
        "image.drop" => rule(false, &["paths"]),
        "image.import" => mutation_rule(&["selectionTokens", "retention"]),
        "image.prepare" => mutation_rule(&[
            "imageAssetId",
            "expectedVersion",
            "crop",
            "masks",
            "retainOriginal",
        ]),
        "image.resource" => rule(false, &["imageAssetId", "variant"]),
        "image.delete" => mutation_rule(&["imageAssetId", "expectedVersion", "confirmed"]),
        _ => return None,
    })
}

fn validate_image_input(channel: &str, input: &Map<String, Value>) -> Result<(), AppError> {
    let uuid = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(is_uuid_v4)
    };
    let version = || safe_integer(&input["expectedVersion"], 1, i64::from(i32::MAX) - 1).is_some();
    let valid = match channel {
        "image.select" => true,
        "image.drop" => input["paths"].as_array().is_some_and(|paths| {
            (1..=20).contains(&paths.len())
                && paths.iter().all(|p| {
                    p.as_str()
                        .is_some_and(|p| p.encode_utf16().count() <= 32767 && !p.contains('\0'))
                })
        }),
        "image.import" => input["selectionTokens"].as_array().is_some_and(|tokens| {
            let mut seen = HashSet::new();
            (1..=20).contains(&tokens.len())
                && tokens.iter().all(|token| {
                    token
                        .as_str()
                        .is_some_and(|token| is_uuid_v4(token) && seen.insert(token))
                })
                && matches!(
                    input["retention"].as_str(),
                    Some("keep_original" | "prepared_only")
                )
        }),
        "image.prepare" => {
            uuid("imageAssetId")
                && version()
                && (input["crop"].is_null() || valid_rect(&input["crop"]))
                && input["masks"]
                    .as_array()
                    .is_some_and(|masks| masks.len() <= 50 && masks.iter().all(valid_rect))
                && input["retainOriginal"].is_boolean()
        }
        "image.resource" => {
            uuid("imageAssetId")
                && matches!(input["variant"].as_str(), Some("original" | "prepared"))
        }
        "image.delete" => uuid("imageAssetId") && version() && input["confirmed"] == true,
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(AppError::new("FIELD_INVALID").with_field("payload", "INVALID_IMPORT_INPUT"))
    }
}

fn dispatch_image(
    state: &AppState,
    ledger: &mut LedgerStore,
    channel: &str,
    request: &ValidatedRequest<'_>,
) -> Result<Value, AppError> {
    let epoch = request.data_epoch.ok_or_else(AppError::unexpected)?;
    if ledger.epoch() != epoch {
        return Err(AppError::new("STALE_EPOCH"));
    }
    let mut images = state.images.lock().map_err(|_| AppError::unexpected())?;
    let input = json!(request.payload);
    match channel {
        "image.drop" => {
            let paths: Vec<_> = input["paths"]
                .as_array()
                .ok_or_else(AppError::unexpected)?
                .iter()
                .map(|path| {
                    path.as_str()
                        .map(PathBuf::from)
                        .ok_or_else(AppError::unexpected)
                })
                .collect::<Result<_, _>>()?;
            images.select_drop(ledger, &paths, epoch)
        }
        "image.import" => images.import(ledger, &input, mutation_id(request)?),
        "image.prepare" => images.prepare(ledger, &input, mutation_id(request)?),
        "image.resource" => images.resource(ledger, &input),
        "image.delete" => images.delete(ledger, &input, mutation_id(request)?),
        _ => Err(AppError::unexpected()),
    }
}

fn pick_images() -> Vec<PathBuf> {
    #[cfg(test)]
    {
        Vec::new()
    }
    #[cfg(not(test))]
    {
        rfd::FileDialog::new()
            .add_filter("PNG / JPEG / WebP", &["png", "jpg", "jpeg", "webp"])
            .pick_files()
            .unwrap_or_default()
    }
}

fn dispatch_long_running(
    state: &AppState,
    channel: &str,
    raw: &Value,
    epoch: Option<&str>,
) -> Result<Value, AppError> {
    if channel == "provider.probe" {
        let request = validate_request(
            &mutation_rule(&["fixtureId", "uploadConsent", "possibleChargeAccepted"]),
            raw,
            epoch,
        )?;
        if request.payload["fixtureId"] != FIXTURE_ID
            || request.payload["uploadConsent"] != true
            || request.payload["possibleChargeAccepted"] != true
        {
            return Err(
                AppError::new("FIELD_INVALID").with_field("payload", "PROBE_CONSENT_REQUIRED")
            );
        }
        return state.probe.run(mutation_id(&request)?, &state.secrets);
    }

    let request = validate_request(&rule(false, &[]), raw, epoch)?;
    let epoch = request.data_epoch.ok_or_else(AppError::unexpected)?;
    {
        let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
        let ledger = state.require_ledger(&mut guard)?;
        ledger.assert_writable()?;
        if ledger.epoch() != epoch {
            return Err(AppError::new("STALE_EPOCH"));
        }
    }
    let picker = state
        .picker
        .try_lock()
        .map_err(|_| AppError::new("STATE_CONFLICT"))?;
    let paths = picker();
    let mut guard = state.ledger.lock().map_err(|_| AppError::unexpected())?;
    let ledger = state.require_ledger(&mut guard)?;
    if ledger.epoch() != epoch {
        return Err(AppError::new("STALE_EPOCH"));
    }
    if paths.is_empty() {
        return Ok(json!({"tokens":[]}));
    }
    state
        .images
        .lock()
        .map_err(|_| AppError::unexpected())?
        .select_paths(ledger, &paths, SelectionSource::Selection, epoch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::tests::TestDir;

    const REQUEST_ID: &str = "2ba34832-a88d-487a-9f74-30a754ef6fd9";

    fn request(epoch: Value, payload: Value) -> Value {
        json!({
            "contractVersion": "bookkeep.v1", "requestId": REQUEST_ID,
            "dataEpoch": epoch, "payload": payload,
        })
    }

    fn call(state: &AppState, channel: &str, epoch: Value, payload: Value) -> Value {
        dispatch_ipc(state, "main", channel, request(epoch, payload))
    }

    fn epoch(state: &AppState) -> Value {
        let epoch = call(state, "settings.ai", Value::Null, json!({}))["dataEpoch"].clone();
        assert!(epoch.as_str().is_some_and(is_uuid_v4));
        epoch
    }

    fn manual() -> Value {
        json!({
            "amountFen": 199, "name": "午餐", "categoryId": "cat_other",
            "occurredDate": "2024-02-29", "occurredTime": null,
            "timePrecision": "date", "merchant": null, "note": null,
        })
    }

    fn write_in_foreground(
        state: &AppState,
        channel: &str,
        epoch: &Value,
        payload: Value,
        foreground: bool,
    ) -> Value {
        let mut input = request(epoch.clone(), payload);
        input["mutationId"] = json!(Uuid::new_v4().to_string());
        let output = dispatch_ipc_with_foreground(
            state,
            "main",
            channel,
            input,
            ForegroundSample {
                foreground,
                millis: 0.0,
            },
        );
        assert_eq!(output["ok"], true, "{channel}: {output}");
        output
    }

    #[test]
    fn statistics_and_achievement_routes_use_the_ledger() {
        let dir = TestDir::new();
        let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
        let epoch = epoch(&state);
        let created = write_in_foreground(&state, "transaction.create", &epoch, manual(), false);
        let common = json!({"period":"month", "anchorDate":"2024-02-29", "categoryIds":[], "snapshotRevision":created["dataRevision"]});
        let mut day = common.clone();
        day["pointDate"] = json!("2024-02-29");
        let mut category = common.clone();
        category["pointMonth"] = Value::Null;
        for (channel, input, total_field) in [
            ("statistics.series", common.clone(), "totalFen"),
            ("statistics.summary", common, "totalFen"),
            ("statistics.topTransactions", day, "pointTotalFen"),
            ("statistics.topCategories", category, "totalFen"),
        ] {
            let response = call(&state, channel, epoch.clone(), input);
            assert_eq!(response["data"][total_field], "199", "{response}");
            assert_eq!(
                response["data"]["scope"]["revision"],
                created["dataRevision"]
            );
            assert_eq!(
                response["data"]["scope"]["revision"],
                response["dataRevision"]
            );
        }
        let list = call(&state, "achievement.list", epoch.clone(), json!({}));
        assert_eq!(list["data"]["items"][0]["origin"], "live", "{list}");
        assert_eq!(list["data"]["notices"][0]["kind"], "unlock");
        assert!(list["data"]["items"][0]["unlockedAt"].is_string());
        assert_eq!(
            call(
                &state,
                "achievement.preferences.read",
                epoch.clone(),
                json!({})
            )["data"],
            json!({"enabled":true, "position":"center"})
        );
        let presentation = dispatch_ipc_with_foreground(
            &state,
            "main",
            "achievement.presentation",
            request(epoch.clone(), json!({})),
            ForegroundSample {
                foreground: true,
                millis: 123.25,
            },
        );
        assert_eq!(
            presentation["data"],
            json!({"ledgerId":list["data"]["ledgerId"], "dataEpoch":epoch,
            "revision":created["dataRevision"], "foreground":true, "foregroundMs":123.25,
            "preferences":{"enabled":true, "position":"center"}})
        );
    }

    #[test]
    fn achievement_notices_are_atomic_foreground_gated_and_monotonic() {
        let dir = TestDir::new();
        let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
        let epoch = epoch(&state);
        for _ in 0..10 {
            write_in_foreground(&state, "transaction.create", &epoch, manual(), false);
        }
        let list = || {
            call(&state, "achievement.list", epoch.clone(), json!({}))["data"]["notices"]
                .as_array()
                .unwrap()
                .clone()
        };
        let notices = list();
        assert_eq!(notices.len(), 2);
        let first = notices
            .iter()
            .find(|n| n["achievementIds"] == json!(["entry_first"]))
            .unwrap()["id"]
            .clone();
        let tenth = notices
            .iter()
            .find(|n| n["achievementIds"] == json!(["entry_10"]))
            .unwrap()["id"]
            .clone();
        let present = |ids, foreground| {
            write_in_foreground(
                &state,
                "achievement.present",
                &epoch,
                json!({"noticeIds":ids}),
                foreground,
            )["data"]
                .clone()
        };
        let consume = |id: &Value, status| {
            write_in_foreground(
                &state,
                "achievement.consume",
                &epoch,
                json!({"noticeId":id, "state":status}),
                false,
            )["data"]
                .clone()
        };
        let apply = |enabled| {
            write_in_foreground(
                &state,
                "achievement.preferences.apply",
                &epoch,
                json!({"enabled":enabled, "position":"bottom-right"}),
                false,
            )["data"]
                .clone()
        };

        assert_eq!(present(json!([first, tenth]), false), false);
        assert_eq!(
            present(json!([first, Uuid::new_v4().to_string()]), true),
            false
        );
        assert_eq!(list(), notices);
        assert_eq!(present(json!([first]), true), true);
        assert_eq!(present(json!([tenth, first]), true), false);
        assert_eq!(consume(&first, "suppressed")["status"], "shown");
        assert_eq!(
            apply(false),
            json!({"enabled":false, "position":"bottom-right"})
        );
        assert_eq!(present(json!([tenth]), true), false);
        assert_eq!(consume(&tenth, "shown")["status"], "suppressed");
        let closed = consume(&first, "closed");
        assert_eq!(closed["status"], "closed");
        assert_eq!(consume(&first, "shown"), closed);
        assert_eq!(consume(&first, "suppressed"), closed);
        assert_eq!(apply(true)["enabled"], true);
        assert_eq!(present(json!([tenth]), true), false);
        assert_eq!(list().len(), 2);
    }

    #[test]
    fn invalid_achievement_and_statistics_requests_are_rejected_at_the_ipc_boundary() {
        let dir = TestDir::new();
        let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
        let epoch = epoch(&state);
        for (channel, payload, code) in [
            (
                "achievement.preferences.apply",
                json!({"enabled":1,"position":"center"}),
                "INVALID_NOTICE_PREFERENCES",
            ),
            (
                "achievement.present",
                json!({"noticeIds":[REQUEST_ID, REQUEST_ID]}),
                "INVALID_NOTICE_IDS",
            ),
            (
                "achievement.consume",
                json!({"noticeId":REQUEST_ID,"state":"pending"}),
                "INVALID_NOTICE_CONSUMPTION",
            ),
        ] {
            let bare = call(&state, channel, epoch.clone(), payload.clone());
            assert_eq!(
                bare["error"]["fieldErrors"][0]["code"],
                "MUTATION_ID_REQUIRED"
            );
            let mut input = request(epoch.clone(), payload);
            input["mutationId"] = json!(Uuid::new_v4().to_string());
            let rejected = dispatch_ipc(&state, "main", channel, input);
            assert_eq!(rejected["error"]["code"], "FIELD_INVALID", "{rejected}");
            assert_eq!(rejected["error"]["fieldErrors"][0]["code"], code);
        }
        let stats = json!({"period":"day","anchorDate":"2024-02-29","categoryIds":["@bad"],"snapshotRevision":-1});
        let missing_epoch = call(&state, "statistics.series", Value::Null, stats.clone());
        assert_eq!(
            missing_epoch["error"]["fieldErrors"][0]["code"],
            "EPOCH_REQUIRED"
        );
        let invalid = call(&state, "statistics.series", epoch.clone(), stats);
        assert_eq!(invalid["error"]["code"], "FIELD_INVALID");
        assert_eq!(
            invalid["error"]["fieldErrors"],
            json!([
                {"path":"payload.period","code":"EXPECTED_PERIOD"},
                {"path":"payload.categoryIds","code":"EXPECTED_IDS"},
                {"path":"payload.snapshotRevision","code":"EXPECTED_REVISION"},
            ])
        );
        let extra = call(
            &state,
            "achievement.presentation",
            epoch,
            json!({"foreground":true}),
        );
        assert_eq!(extra["error"]["code"], "PAYLOAD_INVALID");
    }

    #[test]
    fn a_settlement_failure_is_diagnostic_and_does_not_undo_the_committed_transaction() {
        let dir = TestDir::new();
        let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
        let epoch = epoch(&state);
        {
            let mut guard = state.ledger.lock().unwrap();
            let db = guard.as_mut().unwrap().read_context().db;
            db.execute_batch(
                "CREATE TRIGGER fail_achievement BEFORE INSERT ON achievement_unlock
                BEGIN SELECT RAISE(ABORT, 'simulated settlement failure'); END;",
            )
            .unwrap();
        }
        let created = write_in_foreground(&state, "transaction.create", &epoch, manual(), false);
        assert_eq!(created["dataRevision"], 1);
        let id = created["data"]["transaction"]["id"].clone();
        {
            let mut guard = state.ledger.lock().unwrap();
            let db = guard.as_mut().unwrap().read_context().db;
            let error: String = db
                .query_row("SELECT error_code FROM achievement_diagnostic", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(error, "INTEGRITY_ERROR");
            assert_eq!(
                db.query_row("SELECT count(*) FROM achievement_fact", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
            db.execute_batch("DROP TRIGGER fail_achievement").unwrap();
        }
        let updated = write_in_foreground(
            &state,
            "transaction.update",
            &epoch,
            json!({"id":id,"expectedVersion":1,"patch":{"name":"晚餐"}}),
            false,
        );
        assert_eq!(updated["dataRevision"], 2);
        {
            let mut guard = state.ledger.lock().unwrap();
            let db = guard.as_mut().unwrap().read_context().db;
            assert!(db
                .prepare("SELECT 1 FROM achievement_unlock WHERE achievement_id='entry_first'")
                .unwrap()
                .exists([])
                .unwrap());
            db.execute_batch(
                "CREATE TEMP TABLE settlement_probe (source_id TEXT);
                 CREATE TEMP TRIGGER observe_settlement BEFORE INSERT ON achievement_fact
                 BEGIN INSERT INTO settlement_probe VALUES (NEW.source_id); END;",
            )
            .unwrap();
        }
        let settlement_calls = || {
            let mut guard = state.ledger.lock().unwrap();
            guard
                .as_mut()
                .unwrap()
                .read_context()
                .db
                .query_row("SELECT count(*) FROM settlement_probe", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        let deleted = write_in_foreground(
            &state,
            "transaction.softDelete",
            &epoch,
            json!({"id":id,"expectedVersion":2}),
            false,
        );
        assert_eq!(deleted["dataRevision"], 3);
        assert_eq!(settlement_calls(), 1);
        let list = call(&state, "achievement.list", epoch.clone(), json!({}));
        assert_eq!(list["data"]["progress"]["entries"], 0);
        assert_eq!(list["data"]["progress"]["activityDays"], 1);
        assert_eq!(list["data"]["items"][0]["unlocked"], true);
        let before_restore = settlement_calls();
        let restored = write_in_foreground(
            &state,
            "transaction.restore",
            &epoch,
            json!({"id":id,"expectedVersion":3}),
            false,
        );
        assert_eq!(restored["dataRevision"], 4);
        assert_eq!(settlement_calls(), before_restore + 1);
        assert_eq!(
            call(&state, "achievement.list", epoch, json!({}))["data"]["progress"]["entries"],
            1
        );
    }

    #[test]
    fn sender_is_checked_before_validation_and_state_access() {
        let state = AppState::from_layout(None);
        state.data_revision.store(42, Ordering::SeqCst);
        let result = dispatch_ipc(
            &state,
            "secondary",
            "appearance.read",
            json!({ "requestId": REQUEST_ID }),
        );
        assert_eq!(
            result,
            json!({
                "ok": false, "requestId": REQUEST_ID, "contractVersion": "bookkeep.v1",
                "dataEpoch": null, "dataRevision": 0,
                "error": {"code": "PERMISSION_DENIED", "message": "PERMISSION_DENIED",
                    "fieldErrors": [], "details": {"reason": "NON_MAIN_WINDOW"},
                    "retryable": false, "retryAfterMs": null},
            })
        );
    }

    #[test]
    fn appearance_is_updated_only_after_persistence() {
        let dir = TestDir::new();
        let layout = StorageLayout::at(dir.0.clone());
        let state = AppState::from_layout(Some(layout.clone()));
        let epoch = epoch(&state);
        assert_eq!(
            call(&state, "appearance.read", Value::Null, json!({})),
            json!({
                "ok": true, "requestId": REQUEST_ID, "contractVersion": "bookkeep.v1",
                "dataEpoch": epoch, "dataRevision": 0, "data": "system",
            })
        );
        for source in ["dark", "light"] {
            let result = call(
                &state,
                "appearance.apply",
                epoch.clone(),
                json!({"source": source}),
            );
            assert_eq!(result["ok"], true);
            assert_eq!(result["data"], source);
        }
        let invalid = call(
            &state,
            "appearance.apply",
            epoch.clone(),
            json!({"source": "PRIVATE"}),
        );
        assert_eq!(invalid["error"]["code"], "FIELD_INVALID");
        assert!(!invalid.to_string().contains("PRIVATE"));
        let read = call(&state, "appearance.read", epoch, json!({}));
        assert_eq!(read["data"], "light");
        let reopened = AppState::from_layout(Some(layout));
        assert_eq!(
            call(&reopened, "appearance.read", Value::Null, json!({}))["data"],
            "light"
        );
    }

    #[test]
    fn missing_layout_or_stale_epoch_cannot_change_appearance() {
        let state = AppState::from_layout(None);
        let payload = json!({"source": "light"});
        let result = call(&state, "appearance.apply", Value::Null, payload.clone());
        assert_eq!(result["error"]["fieldErrors"][0]["code"], "EPOCH_REQUIRED");
        let result = call(
            &state,
            "appearance.apply",
            json!(Uuid::new_v4().to_string()),
            payload.clone(),
        );
        assert_eq!(result["error"]["code"], "STALE_EPOCH");
        let result = call(&state, "appearance.apply", epoch(&state), payload);
        assert_eq!(result["error"]["code"], "STORAGE_UNAVAILABLE");
        assert_eq!(
            call(&state, "appearance.read", Value::Null, json!({}))["data"],
            "system"
        );
    }

    #[test]
    fn settings_match_the_wire_contract() {
        let state = AppState::from_layout(None);
        assert_eq!(
            call(&state, "settings.ai", Value::Null, json!({}))["data"],
            json!({
                "billingTarget": {"endpoint": "https://api.deepseek.com/chat/completions", "model": "deepseek-flash"},
                "provider": "deepseek", "model": "deepseek-flash", "promptVersion": "bk-prompt.v2-s09",
                "schemaVersion": "bk-candidate.v1", "readiness": "needs_probe", "secretMode": "absent",
                "configured": false, "settingsVersion": 0, "ledgerId": null,
            })
        );
        for channel in ["settings.status", "settings.readStatus"] {
            assert_eq!(
                call(&state, channel, Value::Null, json!({}))["data"],
                json!({
                    "configured": false, "mode": "absent", "encryptionAvailable": crate::secrets::SecretEncryption::is_encryption_available(&DpapiEncryption),
                    "version": 0, "lastErrorCode": null,
                })
            );
        }
    }

    #[test]
    fn provider_capabilities_match_both_adapters_and_reject_ambiguous_or_invalid_input() {
        let state = AppState::from_layout(None);
        for (payload, expected) in [
            (
                json!({"provider": "deepseek"}),
                json!({
                    "providerId": "deepseek", "adapterVersion": "deepseek-adapter/0.1.0-probe",
                    "supportsImage": true, "structuredOutputStatus": "unverified",
                    "trainingSubmitSupported": false, "model": "deepseek-flash", "probeEvidenceId": null,
                }),
            ),
            (
                json!({"providerId": "mock"}),
                json!({
                    "providerId": "mock", "adapterVersion": "mock-adapter/1.0.0",
                    "supportsImage": true, "structuredOutputStatus": "verified",
                    "trainingSubmitSupported": false, "model": "mock-deterministic-v1", "probeEvidenceId": null,
                }),
            ),
        ] {
            assert_eq!(
                call(&state, "provider.capabilities", Value::Null, payload)["data"],
                expected
            );
        }
        let invalid = call(
            &state,
            "provider.capabilities",
            Value::Null,
            json!({"providerId": "PRIVATE"}),
        );
        assert_eq!(invalid["error"]["code"], "FIELD_INVALID");
        assert_eq!(
            invalid["error"]["fieldErrors"][0]["path"],
            "payload.providerId"
        );
        assert!(!invalid.to_string().contains("PRIVATE"));
        let ambiguous = call(
            &state,
            "provider.capabilities",
            Value::Null,
            json!({"provider": "deepseek", "providerId": "mock"}),
        );
        assert_eq!(ambiguous["error"]["code"], "PAYLOAD_INVALID");
        let missing = call(&state, "provider.capabilities", Value::Null, json!({}));
        assert_eq!(missing["error"]["fieldErrors"][0]["code"], "MISSING_KEY");
    }

    #[test]
    fn privacy_and_close_routes_apply_epoch_and_field_validation() {
        let mut state = AppState::from_layout(None);
        let copied = Arc::new(Mutex::new(String::new()));
        let opened = Arc::new(Mutex::new(String::new()));
        let clipboard = Arc::clone(&copied);
        let external = Arc::clone(&opened);
        *state.desktop.get_mut().unwrap() = crate::desktop::DesktopServices {
            copy: Box::new(move |text| {
                *clipboard.lock().unwrap() = text.to_owned();
                Ok(())
            }),
            open: Box::new(move |url| {
                *external.lock().unwrap() = url.to_owned();
                Ok(())
            }),
        };
        let epoch = epoch(&state);
        let copy = call(&state, "privacy.copy", epoch.clone(), json!({}));
        assert_eq!(copy["data"], json!({"copied": true, "version": "0.2.0"}));
        assert_eq!(*copied.lock().unwrap(), crate::privacy::privacy_text());
        let result = call(&state, "window.openBillingDocs", epoch.clone(), json!({}));
        assert_eq!(result["ok"], true);
        assert_eq!(*opened.lock().unwrap(), "https://api-docs.deepseek.com/zh-cn/quick_start/pricing/");

        let invalid = call(
            &state,
            "window.closeReady",
            epoch.clone(),
            json!({"ready": "true"}),
        );
        assert_eq!(invalid["error"]["code"], "FIELD_INVALID");
        assert!(!state.close.lock().unwrap().ready());
        for ready in [true, false] {
            let result = call(
                &state,
                "window.closeReady",
                epoch.clone(),
                json!({"ready": ready}),
            );
            assert_eq!(result["ok"], true);
            assert_eq!(result["data"], Value::Null);
            assert_eq!(state.close.lock().unwrap().ready(), ready);
        }
        for decision in ["allow", "cancel", "skip"] {
            let result = call(
                &state,
                "window.resolveClose",
                epoch.clone(),
                json!({"requestId": REQUEST_ID, "decision": decision}),
            );
            let expected = if decision == "skip" {
                "FIELD_INVALID"
            } else {
                "STATE_CONFLICT"
            };
            assert_eq!(result["error"]["code"], expected);
        }
        let invalid = call(
            &state,
            "window.resolveClose",
            epoch,
            json!({"requestId": "bad-id", "decision": "allow"}),
        );
        assert_eq!(invalid["error"]["code"], "FIELD_INVALID");
    }

    #[test]
    fn close_requests_are_epoch_bound_and_grant_one_native_close() {
        use crate::desktop::NativeClose;
        let state = AppState::from_layout(None);
        let epoch = epoch(&state);
        assert!(matches!(state.request_native_close(), NativeClose::Prevent(None)));
        assert_eq!(call(&state, "window.closeReady", epoch.clone(), json!({"ready": true}))["ok"], true);
        let NativeClose::Prevent(Some(request)) = state.request_native_close() else {
            panic!("expected close event");
        };
        assert_eq!(request.data_epoch, epoch.as_str().unwrap());
        assert!(matches!(state.request_native_close(), NativeClose::Prevent(None)));
        let payload = json!({"requestId": request.request_id, "decision": "allow"});
        let stale_epoch = json!(Uuid::new_v4().to_string());
        assert_eq!(call(&state, "window.resolveClose", stale_epoch, payload.clone())["error"]["code"], "STALE_EPOCH");
        assert_eq!(call(&state, "window.resolveClose", epoch.clone(), payload.clone())["ok"], true);
        assert!(matches!(state.request_native_close(), NativeClose::Permit));
        assert_eq!(call(&state, "window.resolveClose", epoch, payload)["error"]["code"], "STATE_CONFLICT");
        assert!(matches!(state.request_native_close(), NativeClose::Prevent(Some(_))));
    }

    #[test]
    fn csv_export_uses_snapshot_and_native_save_outside_the_data_root() {
        let dir = TestDir::new();
        let mut state = AppState::from_layout(Some(StorageLayout::at(dir.0.join("app-data"))));
        let target = dir.0.join("transactions.csv");
        let root_target = state.layout.as_ref().unwrap().root.join("blocked.csv");
        let choices = Mutex::new(vec![target.clone(), root_target.clone()]);
        *state.artifact_picker.get_mut().unwrap() = Box::new(move |_| choices.lock().unwrap().pop());
        let mut row = manual();
        row["name"] = json!("  =1+1");
        let epoch = epoch(&state);
        assert_eq!(mutation(&state, "transaction.create", &epoch, row, REQUEST_ID)["ok"], true);
        let mut input = json!({"filter":{"dateStart":null,"dateEnd":null,"nameQuery":null,"categoryIds":[],"deleted":"active"},"snapshotRevision":0});
        let run = |input: Value| mutation(&state, "transaction.exportCsv", &epoch, input, REQUEST_ID);
        assert_eq!(run(input.clone())["error"]["code"], "SNAPSHOT_STALE");
        input["snapshotRevision"] = Value::Null;
        let created = run(input.clone());
        assert_eq!(created["ok"], true, "{created}");
        assert_eq!(created["data"]["recordCount"], 1);
        assert_eq!(run(input)["data"], created["data"]);
        let save = || mutation(&state, "artifact.save", &epoch, json!({"artifactId":created["data"]["artifactId"]}), &Uuid::new_v4().to_string());
        assert_eq!(save()["error"]["code"], "PERMISSION_DENIED");
        assert!(!root_target.exists());
        assert_eq!(save()["data"], json!({"saved":true}));
        let data = std::fs::read(target).unwrap();
        assert!(data.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = String::from_utf8(data).unwrap();
        assert!(text.contains("\"'=1+1\""));
        assert_eq!(text.matches("\r\n").count(), 2);
    }

    #[test]
    fn backup_create_is_signed_and_replays_without_creating_another_archive() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let epoch = epoch(&state);
        let create = || mutation(&state, "backup.create", &epoch,
            json!({"kind":"manual","containsPrivateDataAcknowledged":true}), REQUEST_ID);
        let first = create();
        assert_eq!(first["ok"], true, "{first}");
        let id = first["data"]["record"]["id"].as_str().unwrap();
        let path = dir.0.join("backups").join(format!("{id}.bkdb"));
        let checked = crate::backup::inspect(&path).unwrap();
        assert_eq!(checked.manifest.backup_id, id);
        assert_eq!(checked.success.unwrap().mutation_id, REQUEST_ID);
        assert_eq!(first["data"]["replayed"], false);
        assert_eq!(create()["data"]["replayed"], true);
        assert_eq!(call(&state, "backup.list", epoch, json!({}))["data"]["totalCount"], 1);
    }

    #[test]
    fn restore_switches_once_and_reports_committed_after_reopen() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let old = epoch(&state);
        let backup = mutation(&state, "backup.create", &old,
            json!({"kind":"manual","containsPrivateDataAcknowledged":true}), REQUEST_ID);
        assert_eq!(backup["ok"], true, "{backup}");
        let id = &backup["data"]["record"]["id"];
        let preview = || call(&state, "backup.restore", old.clone(), json!({"mode":"preview","backupId":id}));
        let initial = preview();
        assert_eq!(initial["ok"], true, "{initial}");
        assert_eq!(mutation(&state, "transaction.create", &old, manual(), REQUEST_ID)["ok"], true);
        assert_eq!(call(&state, "window.closeReady", old.clone(), json!({"ready":true}))["ok"], true);
        let NativeClose::Prevent(Some(close)) = state.request_native_close() else { panic!("expected close request"); };
        let mutation_id = Uuid::new_v4().to_string();
        let commit = |p: &Value| mutation(&state, "backup.restore", &old,
            json!({"mode":"commit","restoreToken":p["data"]["restoreToken"],"currentDataWillBeReplaced":true}), &mutation_id);
        assert_eq!(commit(&initial)["error"]["code"], "TOKEN_EXPIRED");
        let committed = commit(&preview());
        assert_eq!(committed["ok"], true, "{committed}");
        let epoch = committed["dataEpoch"].clone();
        assert_ne!(epoch, old);
        assert_eq!(committed["data"]["revision"], 0);
        assert_eq!(state.take_cancelled_close().unwrap().request_id, close.request_id);
        let pre = committed["data"]["preRestoreBackupId"].as_str().unwrap();
        assert!(dir.0.join("backups").join(format!("{pre}.bkdb")).is_file());
        let log = std::fs::read_to_string(dir.0.join("data/restore-log.jsonl")).unwrap();
        assert!(log.contains("\"status\":\"switching\"") && log.contains("\"status\":\"committed\""));
        drop(state);
        let reopened = test_state(&dir);
        assert_eq!(call(&reopened, "backup.restoreStatus", epoch, json!({"restoreId":mutation_id}))["data"],
            json!({"status":"committed","result":committed["data"]}));
    }

    #[test]
    fn portable_backup_survives_export_and_import_into_another_data_root() {
        let dir = TestDir::new();
        let mut source = AppState::from_layout(Some(StorageLayout::at(dir.0.join("source"))));
        let exported = dir.0.join("portable.bkdb");
        let output = exported.clone();
        *source.artifact_picker.get_mut().unwrap() = Box::new(move |_| Some(output.clone()));
        let source_epoch = epoch(&source);
        let created = mutation(&source, "backup.create", &source_epoch,
            json!({"kind":"manual","containsPrivateDataAcknowledged":true}), REQUEST_ID);
        assert_eq!(created["ok"], true, "{created}");
        let id = &created["data"]["record"]["id"];
        let artifact = call(&source, "backup.artifact", source_epoch.clone(), json!({"backupId":id}));
        assert_eq!(artifact["ok"], true, "{artifact}");
        let saved = mutation(&source, "artifact.save", &source_epoch,
            json!({"artifactId":artifact["data"]["artifactId"]}), &Uuid::new_v4().to_string());
        assert_eq!(saved["data"]["saved"], true, "{saved}");
        assert!(std::fs::read(&exported).unwrap().ends_with(crate::backup::witness::PORTABLE_MAGIC));
        let mut destination = AppState::from_layout(Some(StorageLayout::at(dir.0.join("destination"))));
        *destination.backup_picker.get_mut().unwrap() = Box::new(move || Some(exported.clone()));
        let target_epoch = epoch(&destination);
        let selected = call(&destination, "backup.select", target_epoch.clone(), json!({}));
        assert_eq!(selected["ok"], true, "{selected}");
        let imported = mutation(&destination, "backup.import", &target_epoch,
            json!({"selectionToken":selected["data"]["selectionToken"],"containsPrivateDataAcknowledged":true}), REQUEST_ID);
        assert_eq!(imported["data"]["backupId"], *id, "{imported}");
        let inspected = crate::backup::inspect(&dir.0.join("destination/backups").join(format!("{}.bkdb", id.as_str().unwrap()))).unwrap();
        assert_eq!(inspected.success.unwrap().mutation_id, REQUEST_ID);
    }

    #[test]
    fn unmigrated_routes_never_succeed_or_reflect_untrusted_values() {
        assert!(UNMIGRATED_CHANNELS.is_empty());
        let state = AppState::from_layout(None);
        let result = call(&state, "PRIVATE", Value::Null, json!({"secret":"PRIVATE"}));
        assert_eq!(result["error"]["code"], "NOT_IMPLEMENTED");
        assert_eq!(result["error"]["details"]["capability"], "unknown");
        assert!(!result.to_string().contains("PRIVATE"));
    }

    #[test]
    fn poisoned_state_returns_a_sanitized_internal_error() {
        let state = AppState::from_layout(None);
        let _ = std::panic::catch_unwind(|| {
            let _held = state.data_epoch.lock().unwrap();
            panic!("PRIVATE test failure");
        });
        let result = call(&state, "appearance.read", Value::Null, json!({}));
        assert_eq!(result["error"]["message"], "INTERNAL_ERROR");
        assert_eq!(
            result["error"]["details"],
            json!({"reason": "UNEXPECTED_FAILURE"})
        );
        assert!(!result.to_string().contains("PRIVATE"));
    }

    fn dataset_call(state: &AppState, command: Value) -> Value {
        mutation(
            state,
            "dataset.command",
            &epoch(state),
            json!({"command":command}),
            &Uuid::new_v4().to_string(),
        )
    }

    fn dataset_read(state: &AppState, kind: &str, id: &Value) -> Value {
        call(
            state,
            "dataset.read",
            epoch(state),
            json!({"kind":kind,"id":id}),
        )
    }

    fn ok_data(reply: Value) -> Value {
        assert_eq!(reply["ok"], true, "{reply}");
        reply["data"].clone()
    }

    fn dataset_prepare_image(state: &AppState, index: u32) -> Value {
        let source = state
            .layout
            .as_ref()
            .unwrap()
            .root
            .join(format!("fixture-{index}.png"));
        image::RgbImage::from_fn(24, 24, |x, y| image::Rgb([index as u8, x as u8, y as u8]))
            .save(&source)
            .unwrap();
        state.authorize_image_drop(std::slice::from_ref(&source));
        let epoch = epoch(state);
        let tokens = ok_data(call(
            state,
            "image.drop",
            epoch.clone(),
            json!({"paths":[source]}),
        ))["tokens"]
            .clone();
        let imported = ok_data(mutation(
            state,
            "image.import",
            &epoch,
            json!({"selectionTokens":tokens,"retention":"keep_original"}),
            &Uuid::new_v4().to_string(),
        ));
        ok_data(mutation(
            state,
            "image.prepare",
            &epoch,
            json!({"imageAssetId":imported["results"][0]["asset"]["id"],
            "expectedVersion":1,"crop":null,"masks":[],"retainOriginal":true}),
            &Uuid::new_v4().to_string(),
        ))
    }

    fn dataset_grant(state: &AppState, image: &Value, prior: &Value) -> Value {
        ok_data(dataset_call(state,json!({"op":"consent","imageAssetId":image["id"],"preparedHash":image["preparedHash"],
            "purpose":"dataset","decision":"grant","supersedesId":prior,"noticeVersion":"dataset-notice.v1",
            "rights":dataset::tests::rights(),"runManifestHash":null})))["consentId"].clone()
    }

    fn dataset_sample(
        state: &AppState,
        index: u32,
        transaction: &str,
        verify_second: bool,
    ) -> (Value, Value, Value) {
        let image = dataset_prepare_image(state, index);
        let consent = dataset_grant(state, &image, &Value::Null);
        let registered = ok_data(dataset_call(
            state,
            json!({"op":"register","imageAssetId":image["id"],"preparedHash":image["preparedHash"],
            "kind":"synthetic","consentId":consent,"predictionJobId":null,"primaryScene":"payment","secondaryScenes":["dim"],"relations":[]}),
        ));
        let id = registered["sampleId"].clone();
        let labels = dataset::tests::labels(transaction);
        let mut review = json!({"op":"label","id":id,"expectedVersion":1,"labels":labels,"annotator":"tester",
            "reviewer":"other","reviewMode":"different_person","reason":"offline fixture","correctionOfLockedTest":false});
        if verify_second {
            review["reviewer"] = Value::Null;
            review["reviewMode"] = Value::Null;
            assert_eq!(ok_data(dataset_call(state, review.clone()))["version"], 2);
            review["expectedVersion"] = json!(2);
            review["reviewer"] = json!("tester");
            review["reviewMode"] = json!("different_person");
            assert_eq!(
                dataset_call(state, review.clone())["error"]["details"]["reason"],
                "REVIEW_IDENTITY"
            );
            review["reviewMode"] = json!("same_person");
            review["labels"][0]["facts"]["name"]["reason"] = json!("changed truth");
            assert_eq!(
                dataset_call(state, review.clone())["error"]["details"]["reason"],
                "SECOND_REVIEW_REQUIRED"
            );
            review["labels"] = labels;
        }
        ok_data(dataset_call(state, review));
        (id, image, consent)
    }

    fn dataset_version(state: &AppState, ids: &[Value], tag: &str) -> Value {
        ok_data(dataset_call(
            state,
            json!({"op":"version","tag":tag,"sampleIds":ids,"seed":17,"synonyms":{"早餐":["早饭"]},"synonymVersion":"1"}),
        ))
    }

    fn dataset_export(state: &AppState, version: &Value) -> Value {
        ok_data(dataset_call(
            state,
            json!({"op":"export","versionId":version,"sampleIds":null,"includeImages":true,
            "purpose":"future_training","recipient":"offline","confirmed":true}),
        ))
    }

    fn dataset_eval(version: &Value, split: &str, intent: &str) -> Value {
        json!({"op":"evaluate","versionId":version,"scope":"framework","provider":"mock","split":split,"intent":intent,"seed":12,
            "promptVersion":"bk-eval.s13.v1","possibleChargeAccepted":false,"fixture":null})
    }

    fn dataset_wait(state: &AppState, id: &Value) -> Value {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let run = ok_data(dataset_read(state, "run", id));
            if !matches!(run["status"].as_str(), Some("queued" | "processing")) {
                return run;
            }
            assert!(std::time::Instant::now() < until, "{run}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn dataset_dir(state: &AppState) -> PathBuf {
        let ledger = state.ledger.lock().unwrap();
        state
            .layout
            .as_ref()
            .unwrap()
            .root
            .join("datasets")
            .join(ledger.as_ref().unwrap().ledger_id())
    }

    #[test]
    fn dataset_ipc_validates_envelopes_and_requires_healthy_storage() {
        let state = AppState::from_layout(None);
        let e = epoch(&state);
        let command = json!({"op":"version","tag":"safe","sampleIds":[REQUEST_ID],"seed":0,"synonyms":{"constructor":["private"]},"synonymVersion":"1"});
        for (channel, payload, path, code) in [
            (
                "dataset.read",
                json!({"kind":"summary","id":REQUEST_ID}),
                "payload",
                "INVALID_DATASET_INPUT",
            ),
            (
                "dataset.command",
                json!({"command":command}),
                "payload.command",
                "INVALID_DATASET_INPUT",
            ),
            (
                "dataset.save",
                json!({"artifactId":"private"}),
                "payload.artifactId",
                "INVALID_ARTIFACT",
            ),
        ] {
            let invalid = mutation(&state, channel, &e, payload.clone(), REQUEST_ID);
            assert_eq!(invalid["error"]["code"], "FIELD_INVALID", "{invalid}");
            assert_eq!(
                invalid["error"]["fieldErrors"][0],
                json!({"path":path,"code":code})
            );
            assert!(!invalid.to_string().contains("private"));
            let no_epoch = mutation(&state, channel, &Value::Null, payload.clone(), REQUEST_ID);
            assert_eq!(
                no_epoch["error"]["fieldErrors"][0]["code"],
                "EPOCH_REQUIRED"
            );
            if channel != "dataset.read" {
                let no_mutation = call(&state, channel, e.clone(), payload);
                assert_eq!(
                    no_mutation["error"]["fieldErrors"][0]["code"],
                    "MUTATION_ID_REQUIRED"
                );
            }
        }
        assert_eq!(
            dataset_read(&state, "summary", &Value::Null)["error"]["code"],
            "RECOVERY_REQUIRED"
        );
        assert_eq!(
            dataset_call(&state, json!({"op":"submit","versionId":REQUEST_ID}))["error"]["code"],
            "RECOVERY_REQUIRED"
        );
        assert_eq!(
            mutation(
                &state,
                "dataset.save",
                &e,
                json!({"artifactId":REQUEST_ID}),
                REQUEST_ID
            )["error"]["code"],
            "RECOVERY_REQUIRED"
        );
    }

    #[test]
    fn dataset_ipc_review_export_prepare_evaluate_align_withdraw_and_expire() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let (a, image, _) = dataset_sample(&state, 1, "shared", true);
        let (b, second_image, _) = dataset_sample(&state, 2, "shared", false);
        let sample = ok_data(dataset_read(&state, "sample", &a));
        assert_eq!(sample["sample"]["reviewStatus"], "reviewed");
        assert_eq!(sample["history"].as_array().unwrap().len(), 3);
        let version = dataset_version(&state, &[a.clone(), b.clone()], "v1");
        let id = &version["versionId"];
        let public = ok_data(dataset_read(&state, "version", id));
        assert!(public.get("synonyms").is_none());
        assert!(public["samples"][0].get("labels").is_none());
        let validated = ok_data(dataset_call(
            &state,
            json!({"op":"validate","versionId":id}),
        ));
        assert_eq!(validated["valid"], true);
        assert_eq!(validated["groupCount"], 1);
        let export = dataset_export(&state, id);
        let prepared = ok_data(dataset_call(
            &state,
            json!({"op":"prepare","versionId":id,"exportId":export["artifactId"],"adapterVersion":"future-training.v1"}),
        ));
        assert!(prepared["weights"].is_null());
        assert_eq!(prepared["modelTrained"], false);
        let checked = ok_data(dataset_call(
            &state,
            json!({"op":"validatePrepared","versionId":id,"artifactId":prepared["artifactId"],
            "manifestHash":export["manifestHash"],"schemaVersion":"bk-dataset.v1"}),
        ));
        assert_eq!(checked["qualityPassed"], false);
        for op in ["submit", "trainingStatus"] {
            let denied = dataset_call(&state, json!({"op":op,"versionId":id}));
            assert_eq!(denied["error"]["code"], "UNSUPPORTED");
            assert_eq!(denied["error"]["retryable"], false);
            assert_eq!(denied["error"]["details"], json!({"reason":"unsupported"}));
            assert_eq!(
                dataset_call(&state, json!({"op":op,"versionId":REQUEST_ID}))["error"]["code"],
                "NOT_FOUND"
            );
        }
        let mut evaluate = dataset_eval(id, "train", "development");
        evaluate["fixture"] = json!("s13-hand-calculated.v1");
        assert_eq!(
            dataset_call(&state, evaluate.clone())["error"]["details"]["reason"],
            "CLI_FIXTURE_ONLY"
        );
        evaluate["fixture"] = Value::Null;
        let mut online = evaluate.clone();
        online["provider"] = json!("deepseek");
        online["possibleChargeAccepted"] = json!(true);
        assert_eq!(
            dataset_call(&state, online.clone())["error"]["code"],
            "CONSENT_REQUIRED"
        );
        for prepared in [&image, &second_image] {
            ok_data(dataset_call(
                &state,
                json!({"op":"consent","imageAssetId":prepared["id"],"preparedHash":prepared["preparedHash"],
                "purpose":"recognition","decision":"grant","supersedesId":null,"noticeVersion":"dataset-notice.v1",
                "rights":null,"runManifestHash":version["manifestHash"]}),
            ));
        }
        let online = ok_data(dataset_call(&state, online));
        let online = dataset_wait(&state, &online["runId"]);
        for result in online["results"].as_array().unwrap() {
            assert_eq!(result["errorCode"], "SECRET_REQUIRED");
            assert_eq!(result["attempts"], 0);
        }
        let mock = ok_data(dataset_call(&state, evaluate.clone()));
        let run = dataset_wait(&state, &mock["runId"]);
        assert_eq!(run["adapterVersion"], "mock-empty.v1");
        assert_eq!(run["results"][0]["predictions"], json!([]));
        assert_eq!(run["results"][0]["attempts"], 1);
        assert_eq!(run["runnerHash"].as_str().unwrap().len(), 64);

        let dataset = state.require_dataset().unwrap();
        let (requested, release) = dataset.install_delayed_test_provider();
        let run = ok_data(dataset_call(&state, evaluate.clone()));
        let run_id = &run["runId"];
        requested
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let active = ok_data(dataset_read(&state, "run", run_id));
        assert_eq!(active["results"][0]["status"], "processing");
        assert!(active["results"][0]["requestStartedAt"].is_string());
        assert!(
            state.ledger.try_lock().is_ok(),
            "provider must not hold ledger mutex"
        );
        release.send(()).unwrap();
        requested
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        release.send(()).unwrap();
        let completed = dataset_wait(&state, run_id);
        assert_eq!(completed["status"], "completed");
        let blind = ok_data(dataset_read(&state, "blinded", run_id));
        assert!(blind["pairPool"][0].get("positive").is_none());
        assert!(blind["results"][0]["predictions"][0].get("name").is_none());
        let alignment=[a.clone(),b.clone()].map(|id|json!({"sampleId":id,"predictionOrdinal":0,"labelId":"label","reason":"blind evidence"}));
        let aligned = ok_data(dataset_call(
            &state,
            json!({"op":"align","runId":run_id,"alignment":alignment,"reviewer":"blind reviewer",
            "blindConfirmed":true,"duplicatePredictions":[]}),
        ));
        let metrics = aligned["report"]["metrics"].as_array().unwrap();
        for key in [
            "item_acceptable",
            "unknown_fill_rate",
            "duplicate_precision",
            "duplicate_recall",
        ] {
            let m = metrics
                .iter()
                .find(|m| m["key"] == key && m["scene"] == "all")
                .unwrap();
            assert_eq!(m["value"], 1.0, "{m}");
            assert!(m["wilson95"].is_array());
        }

        let run = ok_data(dataset_call(&state, evaluate));
        requested
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            ok_data(dataset_call(
                &state,
                json!({"op":"cancel","runId":run["runId"]})
            ))["status"],
            "cancelled"
        );
        assert_eq!(
            dataset_wait(&state, &run["runId"])["results"][0]["errorCode"],
            "CANCELLED"
        );

        let root = dataset_dir(&state);
        let withdrawn = ok_data(dataset_call(
            &state,
            json!({"op":"withdraw","sampleId":a,"reason":"offline check"}),
        ));
        assert_eq!(withdrawn["localDeleted"], true);
        assert_eq!(withdrawn["externalCopies"], "unknown");
        assert!(!root
            .join(format!(
                "images/{}.png",
                image["preparedHash"].as_str().unwrap()
            ))
            .exists());
        for artifact in [&export["artifactId"], &prepared["artifactId"]] {
            assert!(!root
                .join("artifacts")
                .join(artifact.as_str().unwrap())
                .exists());
        }
        let summary = ok_data(dataset_read(&state, "summary", &Value::Null));
        assert_eq!(summary["exports"][0]["status"], "withdrawn");
        assert_eq!(summary["versions"][0]["status"], "withdrawn");
        assert!(summary["withdrawals"][0].get("preparedHash").is_none());
        assert_eq!(
            dataset_call(
                &state,
                json!({"op":"export","versionId":id,"sampleIds":null,"includeImages":false,
            "purpose":"evaluation","recipient":"offline","confirmed":true})
            )["error"]["code"],
            "DATASET_WITHDRAWN"
        );

        drop(state);
        let state_file = root.join("state.json");
        let mut persisted: Value =
            serde_json::from_slice(&std::fs::read(&state_file).unwrap()).unwrap();
        let saved = persisted["samples"][b.as_str().unwrap()]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap();
        saved["rights"]["retainUntil"] = json!("2000-01-01");
        std::fs::write(&state_file, serde_json::to_vec(&persisted).unwrap()).unwrap();
        let reopened = test_state(&dir);
        let summary = ok_data(dataset_read(&reopened, "summary", &Value::Null));
        assert_eq!(summary["samples"], json!([]));
        assert_eq!(summary["withdrawals"].as_array().unwrap().len(), 2);
        assert!(root.join("withdrawals.json").is_file());
    }

    #[test]
    fn dataset_locked_contacts_survive_reload_and_link_invalidates_versions() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let ids: Vec<_> = (0..50)
            .map(|i| dataset_sample(&state, i, &format!("fixture-{i}"), false).0)
            .collect();
        let version = dataset_version(&state, &ids, "lock");
        let id = &version["versionId"];
        let v = ok_data(dataset_read(&state, "version", id));
        let locked = ids
            .iter()
            .find(|s| v["splits"][s.as_str().unwrap()] == "test")
            .unwrap();
        let dev = ids
            .iter()
            .find(|s| v["splits"][s.as_str().unwrap()] == "dev")
            .unwrap();
        assert_eq!(
            dataset_read(&state, "sample", locked)["error"]["code"],
            "DATASET_LOCKED"
        );
        assert_eq!(
            dataset_call(&state, dataset_eval(id, "test", "development"))["error"]["code"],
            "DATASET_LOCKED"
        );
        assert_eq!(
            dataset_call(
                &state,
                json!({"op":"export","versionId":id,"sampleIds":[locked],"includeImages":false,
            "purpose":"evaluation","recipient":"offline","confirmed":true})
            )["error"]["code"],
            "DATASET_LOCKED"
        );
        let test = ok_data(dataset_call(&state, dataset_eval(id, "test", "final")));
        let test_result = dataset_wait(&state, &test["runId"]);
        assert!(test_result["results"][0].get("predictions").is_none());
        let root = dataset_dir(&state);
        let contact = root.join("test-contacts.json");
        let before = std::fs::read(&contact).unwrap();
        ok_data(dataset_call(
            &state,
            json!({"op":"contaminate","versionId":id,"reason":"test exposure"}),
        ));
        let after = std::fs::read(&contact).unwrap();
        assert_ne!(before, after);
        let contacts: Value = serde_json::from_slice(&after).unwrap();
        let keys = contacts["keys"].as_array().unwrap();
        assert!(keys.len() >= 14 && keys.windows(2).all(|p| p[0].as_str() < p[1].as_str()));
        drop(state);
        let state = test_state(&dir);
        assert_eq!(
            dataset_call(&state, dataset_eval(id, "test", "final"))["error"]["code"],
            "DATASET_LOCKED"
        );
        assert_eq!(std::fs::read(&contact).unwrap(), after);
        let linked = ok_data(dataset_call(
            &state,
            json!({"op":"link","ids":[locked,dev],"relation":"same receipt","reason":"discovered relation"}),
        ));
        assert_eq!(linked["leakage"], true);
        assert_eq!(
            dataset_read(&state, "version", id)["error"]["code"],
            "DATASET_INVALID"
        );
        assert_eq!(
            ok_data(dataset_read(&state, "run", &test["runId"]))["invalidReason"],
            "TEST_CONTAMINATED"
        );
    }

    #[test]
    fn dataset_save_verifies_external_copies_cancellation_and_idempotency() {
        let dir = TestDir::new();
        let state = Arc::new(AppState::from_layout(Some(StorageLayout::at(
            dir.0.join("private"),
        ))));
        let (id, _, _) = dataset_sample(&state, 1, "export", false);
        let v = dataset_version(&state, &[id], "v");
        let artifact = dataset_export(&state, &v["versionId"]);
        let id = &artifact["artifactId"];
        let epoch = epoch(&state);
        let save = |id: &Value, mutation_id: &str| {
            mutation(
                &state,
                "dataset.save",
                &epoch,
                json!({"artifactId":id}),
                mutation_id,
            )
        };
        *state.dataset_dir_picker.lock().unwrap() = Box::new(|| None);
        assert_eq!(ok_data(save(id, REQUEST_ID)), json!({"saved":false}));
        let root = state.layout.as_ref().unwrap().root.clone();
        for forbidden in [root.clone(), root.join("datasets")] {
            *state.dataset_dir_picker.lock().unwrap() = Box::new(move || Some(forbidden.clone()));
            assert_eq!(save(id, REQUEST_ID)["error"]["code"], "PERMISSION_DENIED");
        }
        let outside = dir.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let chosen = outside.clone();
        let (started, seen) = std::sync::mpsc::channel();
        let (release, proceed) = std::sync::mpsc::channel();
        *state.dataset_dir_picker.lock().unwrap() = Box::new(move || {
            started.send(()).unwrap();
            proceed
                .recv_timeout(std::time::Duration::from_secs(8))
                .unwrap();
            Some(chosen.clone())
        });
        let first = {
            let (state, epoch, id) = (state.clone(), epoch.clone(), id.clone());
            std::thread::spawn(move || {
                mutation(
                    &state,
                    "dataset.save",
                    &epoch,
                    json!({"artifactId":id}),
                    REQUEST_ID,
                )
            })
        };
        seen.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(
            state.ledger.try_lock().is_ok(),
            "picker must not hold ledger mutex"
        );
        assert_eq!(dataset_read(&state, "summary", &Value::Null)["ok"], true);
        assert_eq!(
            save(id, &Uuid::new_v4().to_string())["error"]["code"],
            "STATE_CONFLICT"
        );
        assert_eq!(
            save(&json!(Uuid::new_v4()), REQUEST_ID)["error"]["code"],
            "IDEMPOTENCY_CONFLICT"
        );
        release.send(()).unwrap();
        assert_eq!(ok_data(first.join().unwrap()), json!({"saved":true}));
        assert_eq!(ok_data(save(id, REQUEST_ID)), json!({"saved":true}));
        assert_eq!(
            save(&json!(Uuid::new_v4()), REQUEST_ID)["error"]["code"],
            "IDEMPOTENCY_CONFLICT"
        );
        let target = outside.join(format!("BookKeepAI-dataset-{}", id.as_str().unwrap()));
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(target.join("manifest.json")).unwrap()).unwrap();
        for file in manifest["files"].as_array().unwrap() {
            use sha2::{Digest, Sha256};
            let bytes = std::fs::read(target.join(file["path"].as_str().unwrap())).unwrap();
            assert_eq!(file["bytes"], bytes.len());
            assert_eq!(file["sha256"], format!("{:x}", Sha256::digest(&bytes)));
        }

        let source = dataset_dir(&state)
            .join("artifacts")
            .join(id.as_str().unwrap())
            .join("samples.jsonl");
        let mut corrupted = std::fs::read(&source).unwrap();
        corrupted[0] ^= 1;
        std::fs::write(&source, corrupted).unwrap();
        let another = dir.0.join("another");
        std::fs::create_dir(&another).unwrap();
        let chosen = another.clone();
        *state.dataset_dir_picker.lock().unwrap() = Box::new(move || Some(chosen.clone()));
        assert_eq!(
            save(id, &Uuid::new_v4().to_string())["error"]["code"],
            "HASH_MISMATCH"
        );
        assert_eq!(
            std::fs::read_dir(another).unwrap().count(),
            0,
            "failed publication must clean staging"
        );
    }

    fn dataset_restore(state: &AppState, id: &Value) -> Value {
        let old = epoch(state);
        let token = ok_data(call(
            state,
            "backup.restore",
            old.clone(),
            json!({"mode":"preview","backupId":id}),
        ));
        let reply = mutation(
            state,
            "backup.restore",
            &old,
            json!({"mode":"commit","restoreToken":token["restoreToken"],
            "currentDataWillBeReplaced":true}),
            &Uuid::new_v4().to_string(),
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_ne!(reply["dataEpoch"], old);
        reply
    }

    #[test]
    fn dataset_restores_epoch_and_switches_ledger_outside_backup_generations() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let (id, image, old_consent) = dataset_sample(&state, 1, "kept", false);
        let (removed, _, _) = dataset_sample(&state, 2, "withdrawn", false);
        let version = dataset_version(&state, std::slice::from_ref(&id), "before restore");
        let export = dataset_export(&state, &version["versionId"]);
        ok_data(dataset_call(
            &state,
            json!({"op":"withdraw","sampleId":removed,"reason":"before backup"}),
        ));
        let root = dataset_dir(&state);
        let withdrawals = std::fs::read(root.join("withdrawals.json")).unwrap();
        let contacts = std::fs::read(root.join("test-contacts.json")).unwrap();
        let backup = ok_data(mutation(
            &state,
            "backup.create",
            &epoch(&state),
            json!({"kind":"manual","containsPrivateDataAcknowledged":true}),
            REQUEST_ID,
        ));
        let backup_id = &backup["record"]["id"];
        let archive = dir
            .0
            .join("backups")
            .join(format!("{}.bkdb", backup_id.as_str().unwrap()));
        let db = rusqlite::Connection::open_with_flags(
            &archive,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let manifest: String = db
            .query_row("SELECT payload_json FROM backup_manifest", [], |r| r.get(0))
            .unwrap();
        let manifest: Value = serde_json::from_str(&manifest).unwrap();
        assert!(manifest["files"].as_array().unwrap().iter().all(|f| {
            let path = f["path"].as_str().unwrap();
            !path.contains("datasets/")
                && !path.contains("withdrawals.json")
                && !path.contains("test-contacts.json")
                && !path.contains(export["artifactId"].as_str().unwrap())
        }));
        drop(db);

        let eval = dataset_eval(&version["versionId"], "train", "development");
        let dataset = state.require_dataset().unwrap();
        let (requested, _release) = dataset.install_delayed_test_provider();
        let run = ok_data(dataset_call(&state, eval));
        requested
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let outside = TestDir::new();
        let chosen = outside.0.clone();
        let (opened, dialog) = std::sync::mpsc::channel();
        let (resume, picked) = std::sync::mpsc::channel();
        *state.dataset_dir_picker.lock().unwrap() = Box::new(move || {
            opened.send(()).unwrap();
            picked.recv_timeout(std::time::Duration::from_secs(8)).unwrap();
            Some(chosen.clone())
        });
        std::thread::scope(|scope| {
            let save = scope.spawn(|| {
                mutation(&state, "dataset.save", &epoch(&state),
                    json!({"artifactId":export["artifactId"]}), &Uuid::new_v4().to_string())
            });
            dialog.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            dataset_restore(&state, backup_id);
            resume.send(()).unwrap();
            assert_eq!(save.join().unwrap()["error"]["code"], "STALE_EPOCH");
        });
        assert_eq!(std::fs::read_dir(&outside.0).unwrap().count(), 0);
        assert_eq!(dataset_dir(&state), root);
        assert_eq!(
            std::fs::read(root.join("withdrawals.json")).unwrap(),
            withdrawals
        );
        assert_eq!(
            std::fs::read(root.join("test-contacts.json")).unwrap(),
            contacts
        );
        assert_eq!(
            ok_data(dataset_read(&state, "run", &run["runId"]))["invalidReason"],
            "STALE_EPOCH"
        );
        assert_eq!(
            dataset_read(&state, "sample", &id)["error"]["code"],
            "CONSENT_REQUIRED"
        );
        assert_eq!(
            dataset_call(
                &state,
                json!({"op":"reauthorize","sampleId":id,"expectedVersion":2,"consentId":old_consent})
            )["error"]["code"],
            "CONSENT_REQUIRED"
        );
        let consent = dataset_grant(&state, &image, &old_consent);
        assert_eq!(
            ok_data(dataset_call(
                &state,
                json!({"op":"reauthorize","sampleId":id,"expectedVersion":2,"consentId":consent})
            ))["version"],
            3
        );

        let external = TestDir::new();
        let portable = external.0.join("portable.bkdb");
        let chosen = portable.clone();
        *state.artifact_picker.lock().unwrap() = Box::new(move |_| Some(chosen.clone()));
        let artifact = ok_data(call(
            &state,
            "backup.artifact",
            epoch(&state),
            json!({"backupId":backup_id}),
        ));
        assert_eq!(
            ok_data(mutation(
                &state,
                "artifact.save",
                &epoch(&state),
                json!({"artifactId":artifact["artifactId"]}),
                &Uuid::new_v4().to_string()
            ))["saved"],
            true
        );
        let destination =
            AppState::from_layout(Some(StorageLayout::at(external.0.join("destination"))));
        let original = dataset_dir(&destination);
        *destination.backup_picker.lock().unwrap() = Box::new(move || Some(portable.clone()));
        let token = ok_data(call(
            &destination,
            "backup.select",
            epoch(&destination),
            json!({}),
        ));
        let imported = ok_data(mutation(
            &destination,
            "backup.import",
            &epoch(&destination),
            json!({"selectionToken":token["selectionToken"],"containsPrivateDataAcknowledged":true}),
            REQUEST_ID,
        ));
        dataset_restore(&destination, &imported["backupId"]);
        let restored = dataset_dir(&destination);
        assert_ne!(original, restored);
        assert_eq!(restored.file_name(), root.file_name());
        assert!(restored.join("state.json").is_file());
        assert!(original.join("state.json").is_file());
        assert_eq!(
            ok_data(dataset_read(&destination, "summary", &Value::Null))["samples"],
            json!([])
        );
    }

    #[test]
    fn dataset_waits_for_healthy_ledger_before_startup() {
        use crate::db::active_pointer::read_active_pointer;
        let dir = TestDir::new();
        let state = test_state(&dir);
        let layout = state.layout.as_ref().unwrap().clone();
        let backup = ok_data(mutation(
            &state,
            "backup.create",
            &epoch(&state),
            json!({"kind":"manual","containsPrivateDataAcknowledged":true}),
            REQUEST_ID,
        ));
        let store_file = dataset_dir(&state).join("state.json");
        drop(state);
        let prior = std::fs::read(&store_file).unwrap();
        let pointer = read_active_pointer(&layout).unwrap().unwrap();
        let db = rusqlite::Connection::open(pointer.database_path(&layout)).unwrap();
        db.execute(
            "UPDATE app_meta SET migration_state='recovery_required'",
            [],
        )
        .unwrap();
        drop(db);
        let recovered = AppState::from_layout(Some(layout.clone()));
        assert!(recovered.dataset.lock().unwrap().is_none());
        assert_eq!(
            dataset_read(&recovered, "summary", &Value::Null)["error"]["code"],
            "RECOVERY_REQUIRED"
        );
        assert_eq!(std::fs::read(store_file).unwrap(), prior);
        // Restore takes a pre-restore backup, which requires a writable ledger.
        // Clear the synthetic recovery flag while retaining the process with no dataset.
        let db = rusqlite::Connection::open(pointer.database_path(&layout)).unwrap();
        db.execute("UPDATE app_meta SET migration_state='clean'", []).unwrap();
        drop(db);
        let healthy = LedgerStore::open(&layout).unwrap();
        assert!(healthy.assert_writable().is_ok());
        *recovered.ledger.lock().unwrap() = Some(healthy);
        dataset_restore(&recovered, &backup["record"]["id"]);
        assert_eq!(
            ok_data(dataset_read(&recovered, "summary", &Value::Null))["samples"],
            json!([])
        );
    }

    fn mutation(state: &AppState, channel: &str, epoch: &Value, input: Value, id: &str) -> Value {
        let mut request = request(epoch.clone(), input);
        request["mutationId"] = json!(id);
        dispatch_ipc(state, "main", channel, request)
    }

    fn test_state(dir: &TestDir) -> AppState {
        use crate::candidate_schema::tests::fixture_candidate;
        use crate::provider_transport::tests::{response, MockHttp};
        use crate::secrets::tests::MockEncryption;
        let storage = StorageLayout::at(dir.0.clone());
        let mut state = AppState::from_layout(Some(storage.clone()));
        state.secrets = Arc::new(Mutex::new(SecretStore::new(
            Some(&storage.secrets),
            Box::new(MockEncryption(true)),
        )));
        state.probe = ProbeService::new(
            Some(storage.logs),
            Box::new(MockHttp(
                200,
                None,
                response("deepseek-flash", fixture_candidate()),
            )),
        );
        state
    }

    #[test]
    fn migrated_channels_reject_extra_keys_and_require_mutation_and_epoch() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let epoch = epoch(&state);
        let id = Uuid::new_v4().to_string();
        for (channel, payload, mutating) in [
            (
                "settings.saveSecret",
                json!({"action":"remove","expectedVersion":0}),
                true,
            ),
            (
                "provider.probe",
                json!({"fixtureId":FIXTURE_ID,"uploadConsent":true,"possibleChargeAccepted":true}),
                true,
            ),
            ("image.select", json!({}), false),
            ("image.drop", json!({"paths":["relative.png"]}), false),
            (
                "image.import",
                json!({"selectionTokens":[id],"retention":"keep_original"}),
                true,
            ),
            (
                "image.prepare",
                json!({"imageAssetId":id,"expectedVersion":1,"crop":null,"masks":[],"retainOriginal":true}),
                true,
            ),
            (
                "image.resource",
                json!({"imageAssetId":id,"variant":"original"}),
                false,
            ),
            (
                "image.delete",
                json!({"imageAssetId":id,"expectedVersion":1,"confirmed":true}),
                true,
            ),
        ] {
            let mut bad = payload.clone();
            bad["private-key"] = json!("private-value");
            let response = mutation(&state, channel, &epoch, bad, &id);
            assert_eq!(
                response["error"]["fieldErrors"][0]["code"], "UNKNOWN_KEY",
                "{channel}: {response}"
            );
            assert!(!response.to_string().contains("private-value"));
            let null = mutation(&state, channel, &Value::Null, payload.clone(), &id);
            assert_eq!(
                null["error"]["fieldErrors"][0]["code"], "EPOCH_REQUIRED",
                "{channel}: {null}"
            );
            if mutating {
                let missing = call(&state, channel, epoch.clone(), payload);
                assert_eq!(
                    missing["error"]["fieldErrors"][0]["code"], "MUTATION_ID_REQUIRED",
                    "{channel}: {missing}"
                );
            }
        }
        let invalid = mutation(
            &state,
            "image.import",
            &epoch,
            json!({"selectionTokens":[id,id],"retention":"keep_original"}),
            &id,
        );
        assert_eq!(
            invalid["error"]["fieldErrors"][0]["code"],
            "INVALID_IMPORT_INPUT"
        );
        let invalid = mutation(
            &state,
            "provider.probe",
            &epoch,
            json!({"fixtureId":FIXTURE_ID,"uploadConsent":false,"possibleChargeAccepted":true}),
            &id,
        );
        assert_eq!(
            invalid["error"]["fieldErrors"][0]["code"],
            "PROBE_CONSENT_REQUIRED"
        );
    }

    #[test]
    fn secret_and_probe_routes_update_live_state_and_apply_sliding_limits() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let epoch = epoch(&state);
        let id = Uuid::new_v4().to_string();
        let save = json!({"action":"save","expectedVersion":0,"persistence":"encrypted","secret":"test-private-key"});
        for _ in 0..5 {
            let saved = mutation(&state, "settings.saveSecret", &epoch, save.clone(), &id);
            assert_eq!(
                saved["data"],
                json!({"configured":true,"mode":"encrypted","version":1})
            );
            assert!(!saved.to_string().contains("test-private-key"));
        }
        let limited = mutation(&state, "settings.saveSecret", &epoch, save, &id);
        assert_eq!(limited["error"]["code"], "SECRET_RATE_LIMIT");
        assert!(limited["error"]["retryAfterMs"]
            .as_u64()
            .is_some_and(|ms| (1..=60_000).contains(&ms)));
        let status = call(&state, "settings.readStatus", epoch.clone(), json!({}));
        assert_eq!(status["data"]["version"], 1);
        let input =
            json!({"fixtureId":FIXTURE_ID,"uploadConsent":true,"possibleChargeAccepted":true});
        let mut last = Value::Null;
        let mut last_id = String::new();
        for _ in 0..6 {
            last_id = Uuid::new_v4().to_string();
            last = mutation(&state, "provider.probe", &epoch, input.clone(), &last_id);
            assert_eq!(last["data"]["passed"], true, "{last}");
        }
        let replay = mutation(&state, "provider.probe", &epoch, input.clone(), &last_id);
        assert_eq!(replay, last);
        let limited = mutation(
            &state,
            "provider.probe",
            &epoch,
            input,
            &Uuid::new_v4().to_string(),
        );
        assert_eq!(limited["error"]["code"], "PROVIDER_RATE_LIMIT");
        assert!(limited["error"]["retryAfterMs"]
            .as_u64()
            .is_some_and(|ms| (1..=60_000).contains(&ms)));
        let ai = call(&state, "settings.ai", epoch.clone(), json!({}));
        assert_eq!(ai["data"]["readiness"], "ready");
        assert_eq!(ai["data"]["secretMode"], "encrypted");
        assert_eq!(ai["data"]["settingsVersion"], 1);
        let cap = call(
            &state,
            "provider.capabilities",
            epoch,
            json!({"providerId":"deepseek"}),
        );
        assert_eq!(cap["data"]["structuredOutputStatus"], "verified");
        assert_eq!(cap["data"]["probeEvidenceId"], last["data"]["id"]);
    }

    #[test]
    fn image_routes_gate_drop_paths_and_serve_only_issued_png_resources() {
        let dir = TestDir::new();
        let path = dir.0.join("probe.png");
        std::fs::write(&path, crate::probe::FIXTURE).unwrap();
        let state = test_state(&dir);
        let epoch = epoch(&state);
        assert_eq!(
            call(&state, "image.select", epoch.clone(), json!({}))["data"],
            json!({"tokens":[]})
        );
        let picked = path.clone();
        *state.picker.lock().unwrap() = Box::new(move || vec![picked.clone()]);
        let selection = call(&state, "image.select", epoch.clone(), json!({}));
        assert_eq!(selection["data"]["tokens"].as_array().unwrap().len(), 1);
        let drop_input = json!({"paths":[path]});
        let denied = call(&state, "image.drop", epoch.clone(), drop_input.clone());
        assert_eq!(denied["error"]["code"], "PERMISSION_DENIED");
        state.authorize_image_drop(&[path]);
        let dropped = call(&state, "image.drop", epoch.clone(), drop_input.clone());
        assert_eq!(dropped["data"]["tokens"].as_array().unwrap().len(), 1);
        assert_eq!(
            call(&state, "image.drop", epoch.clone(), drop_input)["error"]["code"],
            "PERMISSION_DENIED"
        );
        let new_id = || Uuid::new_v4().to_string();
        let imported = mutation(
            &state,
            "image.import",
            &epoch,
            json!({"selectionTokens":dropped["data"]["tokens"],
            "retention":"keep_original"}),
            &new_id(),
        );
        let original = &imported["data"]["results"][0]["asset"];
        assert_eq!(original["source"], "drop", "{imported}");
        let prepared = mutation(
            &state,
            "image.prepare",
            &epoch,
            json!({"imageAssetId":original["id"],"expectedVersion":1,
            "crop":null,"masks":[],"retainOriginal":true}),
            &new_id(),
        );
        assert_eq!(prepared["data"]["source"], "prepared", "{prepared}");
        let id = &prepared["data"]["id"];
        let resource = call(
            &state,
            "image.resource",
            epoch.clone(),
            json!({"imageAssetId":id,"variant":"prepared"}),
        );
        let uri = resource["data"]["url"].as_str().unwrap();
        let request = tauri::http::Request::builder()
            .uri(uri)
            .body(Vec::new())
            .unwrap();
        let preview = crate::preview_response(&state, "main", &request);
        assert_eq!(preview.status(), 200);
        assert_eq!(preview.headers()["content-type"], "image/png");
        assert_eq!(preview.headers()["cache-control"], "no-store");
        assert_eq!(preview.headers()["x-content-type-options"], "nosniff");
        assert!(preview.body().starts_with(b"\x89PNG"));
        assert_eq!(
            crate::preview_response(&state, "other", &request).status(),
            404
        );
        let deleted = mutation(
            &state,
            "image.delete",
            &epoch,
            json!({"imageAssetId":id,"expectedVersion":1,"confirmed":true}),
            &new_id(),
        );
        assert_eq!(deleted["data"]["deleted"], true);
        assert_eq!(
            crate::preview_response(&state, "main", &request).status(),
            404
        );
    }

    fn m3_write(state: &AppState, channel: &str, input: Value) -> Value {
        mutation(state, channel, &epoch(state), input, &recognition::uuid())
    }

    fn m3_read(state: &AppState, channel: &str, input: Value) -> Value {
        call(state, channel, epoch(state), input)
    }

    fn m3_ok(result: Value) -> Value {
        assert_eq!(result["ok"], true, "{result}");
        result["data"].clone()
    }

    fn m3_prepared(state: &AppState, dir: &TestDir) -> Value {
        let path = dir.0.join("m3-source.png");
        std::fs::write(&path, crate::probe::FIXTURE).unwrap();
        state.authorize_image_drop(&[path.clone()]);
        let selected = m3_ok(m3_read(state, "image.drop", json!({"paths":[path]})));
        let imported = m3_ok(m3_write(
            state,
            "image.import",
            json!({"selectionTokens":selected["tokens"],"retention":"keep_original"}),
        ));
        let asset = &imported["results"][0]["asset"];
        assert!(!asset.is_null(), "{imported}");
        m3_ok(m3_write(
            state,
            "image.prepare",
            json!({"imageAssetId":asset["id"],"expectedVersion":asset["version"],"crop":null,"masks":[],"retainOriginal":true}),
        ))
    }

    fn m3_consent(asset: &Value) -> Value {
        json!({"preparedHash":asset["preparedHash"],"confirmed":true,"noticeVersion":NOTICE_VERSION})
    }

    fn m3_start(asset: &Value, provider: &str, force: bool) -> Value {
        json!({"images":[{"imageAssetId":asset["id"],"preparedHash":asset["preparedHash"]}],
            "provider":provider,"promptVersion":IMPORT_PROMPT,"uploadConsent":[m3_consent(asset)],
            "forceNew":force,"reason":force.then_some("重核截图")})
    }

    fn m3_status(state: &AppState, id: &Value) -> Value {
        m3_ok(m3_read(
            state,
            "recognition.status",
            json!({"jobId":id,"statusFilter":[],"page":{"limit":10,"cursor":null}}),
        ))
    }

    fn m3_wait(state: &AppState, id: &Value, condition: impl Fn(&Value) -> bool) -> Value {
        let start = std::time::Instant::now();
        loop {
            let job = m3_status(state, id);
            if condition(&job) {
                return job;
            }
            assert!(
                start.elapsed() < std::time::Duration::from_secs(5),
                "unexpected job: {job}"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn m3_candidates(state: &AppState, job_id: &Value) -> Vec<Value> {
        m3_ok(m3_read(
            state,
            "candidate.list",
            json!({"jobId":job_id,"page":{"limit":100,"cursor":null}}),
        ))["items"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn m3_fixture() -> Value {
        crate::candidate_schema::tests::fixture_candidate()
    }

    fn m3_save_secret(state: &AppState) {
        m3_ok(m3_write(
            state,
            "settings.saveSecret",
            json!({"action":"save","expectedVersion":0,
            "persistence":"encrypted","secret":"offline-test-key"}),
        ));
    }

    struct M3Http<F>(F);

    impl<F> crate::provider_transport::HttpTransport for M3Http<F>
    where
        F: Fn(&Value) -> (u16, Option<&'static str>, Value) + Send + Sync,
    {
        fn post(
            &self,
            key: &str,
            body: &Value,
        ) -> Result<crate::provider_transport::HttpResponse, AppError> {
            assert_eq!(key, "offline-test-key");
            assert!(body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("本次识别可包含0到100笔独立交易"));
            assert!(body["messages"][1]["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,"));
            let (status, after, output) = (self.0)(body);
            crate::provider_transport::HttpTransport::post(
                &crate::provider_transport::tests::MockHttp(
                    status,
                    after,
                    crate::provider_transport::tests::response("deepseek-flash", output),
                ),
                key,
                body,
            )
        }
    }

    fn m3_transport(
        state: &mut AppState,
        f: impl Fn(&Value) -> (u16, Option<&'static str>, Value) + Send + Sync + 'static,
        backoff: i64,
    ) {
        state.recognition = Arc::new(RecognitionService::new(
            Box::new(M3Http(f)),
            [backoff, backoff],
        ));
        m3_save_secret(state);
    }

    fn m3_item(candidate: &Value) -> Value {
        json!({"id":candidate["id"],"expectedVersion":candidate["version"],"confirmation":{
            "amount":true,"date":true,"name":true,"category":true,
            "confirmedVersion":candidate["version"],"reviewDigest":candidate["reviewDigest"]}})
    }

    fn m3_single(candidate: &Value) -> Value {
        let mut item = m3_item(candidate);
        item["mode"] = json!("single");
        item
    }

    fn m3_sql(state: &AppState, sql: &str) -> i64 {
        state
            .ledger
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .import_context(false)
            .unwrap()
            .db
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn m3_queue_checks_consent_hash_reuses_and_honors_backoff() {
        use std::sync::atomic::AtomicUsize;
        let dir = TestDir::new();
        let mut state = test_state(&dir);
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = attempts.clone();
        m3_transport(
            &mut state,
            move |_| {
                let attempt = counter.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    (429, Some("0"), Value::Null)
                } else {
                    (200, None, m3_fixture())
                }
            },
            180,
        );
        let asset = m3_prepared(&state, &dir);
        let mut input = m3_start(&asset, "deepseek", false);
        input["uploadConsent"][0]["preparedHash"] = json!("0".repeat(64));
        assert_eq!(
            m3_write(&state, "recognition.start", input)["error"]["code"],
            "CONSENT_REQUIRED"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        let input = m3_start(&asset, "deepseek", false);
        let started = m3_ok(m3_write(&state, "recognition.start", input.clone()));
        let job_id = &started["createdIds"][0];
        assert_eq!(started["jobs"][0]["status"], "queued");
        let backoff = m3_wait(&state, job_id, |j| {
            j["status"] == "queued" && j["errorCode"] == "PROVIDER_RATE_LIMIT"
        });
        assert!(backoff["nextAttemptAt"].as_str().is_some());
        assert_eq!(backoff["attempt"], 1);
        let reused = m3_ok(m3_write(&state, "recognition.start", input));
        assert_eq!(reused["reusedIds"], json!([job_id]));
        assert_eq!(
            m3_wait(&state, job_id, |j| j["status"] == "completed")["totalAttempts"],
            3
        );
        let items = m3_candidates(&state, job_id);
        assert_eq!(items[0]["current"]["amountFen"], 3742);
        assert_eq!(items[0]["current"]["occurredDate"], "2026-08-19");
        assert_eq!(items[0]["blocking"], false);
        let forced = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", true),
        ));
        let forced_id = &forced["createdIds"][0];
        assert_ne!(forced_id, job_id);
        m3_wait(&state, forced_id, |j| j["status"] == "completed");
        let other = &m3_candidates(&state, forced_id)[0];
        assert!(other["duplicateMatches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["basis"] == "exact_hash"));
        assert!(other["duplicateMatches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["basis"] == "amount_date_name_or_merchant"));
        assert!(other["blockingReasons"]
            .as_array()
            .unwrap()
            .contains(&json!("DUPLICATE_UNRESOLVED")));
        assert_eq!(m3_sql(&state, r#"SELECT count(*) FROM "transaction""#), 0);
        let first_page = m3_ok(m3_read(
            &state,
            "recognition.status",
            json!({"jobId":null,"statusFilter":["completed"],"page":{"limit":1,"cursor":null}}),
        ));
        assert_eq!(first_page["counts"]["completed"], 2);
        let next = first_page["nextCursor"].clone();
        let second = m3_ok(m3_read(
            &state,
            "recognition.status",
            json!({"jobId":null,"statusFilter":["completed"],"page":{"limit":1,"cursor":next}}),
        ));
        assert_eq!(second["items"].as_array().unwrap().len(), 1);
        assert_eq!(
            m3_read(
                &state,
                "recognition.status",
                json!({"jobId":null,"statusFilter":[],"page":{"limit":1,"cursor":next}})
            )["error"]["code"],
            "SNAPSHOT_STALE"
        );
    }

    #[test]
    fn m3_cancel_replay_cannot_abort_new_generation_or_publish_old_results() {
        let dir = TestDir::new();
        let mut state = test_state(&dir);
        let (entered, arrivals) = std::sync::mpsc::channel();
        let (release, gates) = std::sync::mpsc::channel();
        let gates = Mutex::new(gates);
        let count = std::sync::atomic::AtomicUsize::new(0);
        m3_transport(
            &mut state,
            move |_| {
                let n = count.fetch_add(1, Ordering::SeqCst);
                entered.send(n).unwrap();
                gates
                    .lock()
                    .unwrap()
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                let mut fixture = m3_fixture();
                if n == 0 {
                    fixture["candidates"][0]["name"] = json!("旧请求");
                }
                (200, None, fixture)
            },
            10,
        );
        let asset = m3_prepared(&state, &dir);
        let started = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", false),
        ));
        let id = &started["createdIds"][0];
        let timeout = std::time::Duration::from_secs(5);
        assert_eq!(arrivals.recv_timeout(timeout).unwrap(), 0);
        let original = m3_status(&state, id);
        let cid = recognition::uuid();
        let cancel_input = json!({"jobId":id,"expectedVersion":original["version"]});
        let cancelled = m3_ok(mutation(
            &state,
            "recognition.cancel",
            &epoch(&state),
            cancel_input.clone(),
            &cid,
        ));
        assert_eq!(cancelled["status"], "cancelled");
        let retry = m3_ok(m3_write(
            &state,
            "recognition.retry",
            json!({"jobId":id,"expectedVersion":cancelled["version"],
            "uploadConsent":m3_consent(&asset),"possibleChargeAccepted":true}),
        ));
        assert_eq!(retry["generation"], 3);
        release.send(()).unwrap();
        assert_eq!(arrivals.recv_timeout(timeout).unwrap(), 1);
        let replay = m3_ok(mutation(
            &state,
            "recognition.cancel",
            &epoch(&state),
            cancel_input,
            &cid,
        ));
        assert_eq!(replay, cancelled);
        assert_eq!(m3_status(&state, id)["status"], "processing");
        release.send(()).unwrap();
        assert_eq!(
            m3_wait(&state, id, |j| j["status"] == "completed")["candidateCount"],
            1
        );
        assert_eq!(m3_candidates(&state, id)[0]["current"]["name"], "燕麦饼干");
    }

    #[test]
    fn m3_recovery_requires_resume_and_does_not_dispatch_on_startup() {
        let dir = TestDir::new();
        let state = test_state(&dir);
        let asset = m3_prepared(&state, &dir);
        let layout = state.layout.clone().unwrap();
        let (pending, interrupted) = {
            let mut locked = state.ledger.lock().unwrap();
            let ledger = locked.as_mut().unwrap();
            let started = state
                .recognition
                .mutate(
                    ledger,
                    &state.secrets,
                    "recognition.start",
                    &m3_start(&asset, "mock", true),
                    &recognition::uuid(),
                )
                .unwrap();
            let other = state
                .recognition
                .mutate(
                    ledger,
                    &state.secrets,
                    "recognition.start",
                    &m3_start(&asset, "mock", true),
                    &recognition::uuid(),
                )
                .unwrap();
            let pending = started["createdIds"][0].clone();
            let interrupted = other["createdIds"][0].clone();
            ledger.import_context(true).unwrap().db.execute(
                "UPDATE import_job SET status='processing',request_id=?,started_at=?,attempt=1,total_attempts=1 WHERE id=?",
                rusqlite::params![recognition::uuid(),crate::ledger::now_iso(),interrupted.as_str()]).unwrap();
            (pending, interrupted)
        };
        drop(state);
        let state = AppState::from_layout(Some(layout));
        let processing = m3_status(&state, &interrupted);
        let queued = m3_status(&state, &pending);
        assert_eq!(processing["status"], "failed");
        assert_eq!(processing["errorCode"], "INTERRUPTED");
        assert_eq!(processing["needsConsent"], true);
        assert_eq!(processing["generation"], 2);
        assert_eq!(queued["status"], "queued");
        assert_eq!(queued["needsConsent"], true);
        assert_eq!(queued["attempt"], 0);
        m3_ok(m3_write(
            &state,
            "recognition.resume",
            json!({"jobId":pending,"expectedVersion":queued["version"],
            "uploadConsent":m3_consent(&asset),"possibleChargeAccepted":true}),
        ));
        m3_wait(&state, &pending, |j| j["status"] == "completed");
        let candidates = m3_candidates(&state, &pending);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0]["current"]["amountFen"], 1800);
        assert_eq!(candidates[0]["current"]["occurredDate"], Value::Null);
        assert_eq!(candidates[0]["current"]["occurredTime"], Value::Null);
        assert!(candidates[0]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == "DATE_UNCERTAIN"));
    }

    fn m3_edit(state: &AppState, candidate: &Value, patch: Value) -> Value {
        m3_ok(m3_write(
            state,
            "candidate.update",
            json!({"id":candidate["id"],"expectedVersion":candidate["version"],
            "action":"edit","reason":"核对原图","patch":patch}),
        ))
    }

    fn m3_reject(state: &AppState, candidate: &Value) -> Value {
        m3_ok(m3_write(
            state,
            "candidate.reject",
            json!({"id":candidate["id"],"expectedVersion":candidate["version"],"reason":"核对原图后排除"}),
        ))
    }

    fn m3_resolve(state: &AppState, c: &Value, action: &str, extra: Value) -> Value {
        let mut input = json!({"id":c["id"],"expectedVersion":c["version"],"reviewDigest":c["reviewDigest"],"action":action,"reason":"核对原图"});
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        m3_write(state, "candidate.update", input)
    }

    #[test]
    fn m3_review_lifecycle_warnings_and_default_exclusion() {
        let dir = TestDir::new();
        let mut state = test_state(&dir);
        m3_transport(
            &mut state,
            |_| {
                let mut fixture = m3_fixture();
                let mut refund = fixture["candidates"][0].clone();
                refund["amountBasis"] = json!("line_payment");
                refund["transactionKind"] = json!("refund");
                refund["amountFen"] = json!(99);
                refund["evidence"][0]["text"] = json!("优惠 -¥0.99");
                fixture["candidates"].as_array_mut().unwrap().push(refund);
                (200, None, fixture)
            },
            20,
        );
        let asset = m3_prepared(&state, &dir);
        let started = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", false),
        ));
        let id = &started["createdIds"][0];
        m3_wait(&state, id, |j| j["status"] == "completed");
        let candidates = m3_candidates(&state, id);
        let (total, refund) = (&candidates[0], &candidates[1]);
        assert!(total["blockingReasons"]
            .as_array()
            .unwrap()
            .contains(&json!("TOTAL_DETAIL_AMBIGUOUS")));
        assert_eq!(refund["excludedByDefault"], true);
        assert_eq!(refund["current"]["amountFen"], Value::Null);
        assert!(refund["blockingReasons"]
            .as_array()
            .unwrap()
            .contains(&json!("NON_EXPENSE")));
        let refund = m3_edit(&state, refund, json!({"amountFen":99}));
        assert_eq!(
            m3_write(&state, "candidate.approve", m3_single(&refund))["error"]["code"],
            "NON_EXPENSE"
        );
        let reason = json!({"id":refund["id"],"expectedVersion":refund["version"]});
        let deletion = recognition::uuid();
        let deleted = m3_ok(mutation(
            &state,
            "candidate.delete",
            &epoch(&state),
            reason.clone(),
            &deletion,
        ));
        assert_eq!(deleted["candidate"]["reviewState"], "deleted");
        let replay = m3_ok(mutation(
            &state,
            "candidate.delete",
            &epoch(&state),
            reason,
            &deletion,
        ));
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["committedRevision"], deleted["committedRevision"]);
        let filtered = m3_ok(m3_read(
            &state,
            "candidate.list",
            json!({"jobId":id,"reviewStates":["deleted"],"page":{"cursor":null,"limit":10}}),
        ));
        assert_eq!(filtered["counts"]["deleted"], 1);
        assert_eq!(filtered["items"][0]["id"], refund["id"]);
        let restored = m3_ok(m3_write(
            &state,
            "candidate.restore",
            json!({"id":refund["id"],"expectedVersion":deleted["candidate"]["version"]}),
        ));
        assert_eq!(restored["candidate"]["reviewState"], "pending_review");
        let rejected = m3_reject(&state, &restored["candidate"]);
        let reopened = m3_ok(m3_write(
            &state,
            "candidate.update",
            json!({"id":rejected["id"],"expectedVersion":rejected["version"],"action":"reopen","reason":"重新核对"}),
        ));
        assert_eq!(reopened["reviewState"], "pending_review");
        m3_reject(&state, &reopened);
        assert_eq!(
            m3_resolve(
                &state,
                total,
                "resolve_warning",
                json!({"warningCode":"TOTAL_DETAIL_AMBIGUOUS","field":"amountBasis"})
            )["error"]["code"],
            "REVIEW_STALE"
        );
        let total = &m3_candidates(&state, id)[0];
        let resolved = m3_ok(m3_resolve(
            &state,
            total,
            "resolve_warning",
            json!({"warningCode":"TOTAL_DETAIL_AMBIGUOUS","field":"amountBasis"}),
        ));
        assert_eq!(resolved["blocking"], false);
        assert_eq!(
            resolved["resolvedWarnings"],
            json!(["TOTAL_DETAIL_AMBIGUOUS:amountBasis"])
        );
        let preview = m3_ok(m3_read(
            &state,
            "candidate.approve",
            json!({"mode":"preview","items":[m3_item(&resolved)]}),
        ));
        assert_eq!(preview["count"], 0);
        assert_eq!(
            preview["excluded"][0]["reasons"],
            json!(["REVIEW_INCOMPLETE"])
        );
        assert_eq!(m3_sql(&state, r#"SELECT count(*) FROM "transaction""#), 0);
        assert_eq!(
            m3_sql(&state, "SELECT count(*) FROM candidate_lifecycle_event"),
            2
        );
    }

    #[test]
    fn m3_distinct_resolution_and_concurrent_single_approval_are_audited() {
        let dir = TestDir::new();
        let mut state = test_state(&dir);
        m3_transport(&mut state, |_| (200, None, m3_fixture()), 10);
        let asset = m3_prepared(&state, &dir);
        let started = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", false),
        ));
        let first = &started["createdIds"][0];
        m3_wait(&state, first, |j| j["status"] == "completed");
        let started = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", true),
        ));
        let other = &started["createdIds"][0];
        m3_wait(&state, other, |j| j["status"] == "completed");
        let c = &m3_candidates(&state, first)[0];
        assert_eq!(
            m3_write(&state, "candidate.approve", m3_single(c))["error"]["code"],
            "DUPLICATE_UNRESOLVED"
        );
        let flagged = m3_ok(m3_resolve(
            &state,
            c,
            "resolve_duplicate",
            json!({"duplicateResolution":"duplicate"}),
        ));
        assert_eq!(flagged["blocking"], true);
        let distinct = m3_ok(m3_resolve(
            &state,
            &flagged,
            "resolve_duplicate",
            json!({"duplicateResolution":"distinct"}),
        ));
        assert_eq!(distinct["blocking"], false);
        assert!(distinct["duplicateDetails"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["name"] == "燕麦饼干"));
        let input = m3_single(&distinct);
        let missing = m3_read(&state, "candidate.approve", input.clone());
        assert_eq!(
            missing["error"]["fieldErrors"][0]["code"],
            "MUTATION_ID_REQUIRED"
        );
        let a = recognition::uuid();
        let b = recognition::uuid();
        let current_epoch = epoch(&state);
        let (left, right) = std::thread::scope(|threads| {
            let left = threads.spawn(|| {
                mutation(
                    &state,
                    "candidate.approve",
                    &current_epoch,
                    input.clone(),
                    &a,
                )
            });
            let right = threads.spawn(|| {
                mutation(
                    &state,
                    "candidate.approve",
                    &current_epoch,
                    input.clone(),
                    &b,
                )
            });
            (left.join().unwrap(), right.join().unwrap())
        });
        assert_eq!(left["ok"], true, "{left}");
        assert_eq!(right["ok"], true, "{right}");
        let (posted, repeated, mutation_id) = if left["data"]["alreadyApproved"] == false {
            (&left, &right, &a)
        } else {
            (&right, &left, &b)
        };
        assert_eq!(repeated["data"]["alreadyApproved"], true);
        assert_eq!(posted["dataRevision"], repeated["dataRevision"]);
        assert_eq!(
            posted["data"]["transactions"],
            repeated["data"]["transactions"]
        );
        let replay = mutation(
            &state,
            "candidate.approve",
            &current_epoch,
            input.clone(),
            mutation_id,
        );
        assert_eq!(replay["data"]["replayed"], true);
        assert_eq!(replay["dataRevision"], posted["dataRevision"]);
        let mut altered = input;
        altered["confirmation"]["amount"] = json!(false);
        assert_eq!(
            mutation(
                &state,
                "candidate.approve",
                &current_epoch,
                altered,
                mutation_id
            )["error"]["code"],
            "IDEMPOTENCY_CONFLICT"
        );
        assert_eq!(
            m3_sql(
                &state,
                r#"SELECT count(*) FROM "transaction" WHERE source='ai' AND source_candidate_id=review_candidate_id"#
            ),
            1
        );
        assert_eq!(m3_sql(&state, "SELECT count(*) FROM review_posting"), 1);
        assert_eq!(m3_sql(&state,"SELECT count(*) FROM review_event WHERE action='approve' AND json_extract(after_json,'$.confirmation.amount')=1 AND json_extract(after_json,'$.confirmation.date')=1 AND json_extract(after_json,'$.confirmation.name')=1 AND json_extract(after_json,'$.confirmation.category')=1"),1);
        assert_eq!(
            m3_sql(
                &state,
                "SELECT count(*) FROM achievement_unlock WHERE achievement_id='ai_first'"
            ),
            1
        );
        let other = &m3_candidates(&state, other)[0];
        assert!(other["duplicateMatches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["targetType"] == "transaction"));
        assert_eq!(other["reviewState"], "pending_review");
    }

    #[test]
    fn m3_batch_preview_attachment_fence_rollback_and_activity_freeze() {
        let dir = TestDir::new();
        let mut state = test_state(&dir);
        m3_transport(
            &mut state,
            |_| {
                let mut fixture = m3_fixture();
                fixture["candidates"][0]["amountBasis"] = json!("line_payment");
                let mut second = fixture["candidates"][0].clone();
                second["name"] = json!("茶叶");
                second["evidence"][2]["text"] = json!("茶叶");
                fixture["candidates"].as_array_mut().unwrap().push(second);
                (200, None, fixture)
            },
            10,
        );
        let asset = m3_prepared(&state, &dir);
        let started = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", false),
        ));
        let id = &started["createdIds"][0];
        m3_wait(&state, id, |j| j["status"] == "completed");
        m3_ok(m3_write(
            &state,
            "review.activity",
            json!({"jobId":id,"event":"blur"}),
        ));
        let record = |activity: &mut ReviewActivityService, event: &str, now| {
            let mut ledger = state.ledger.lock().unwrap();
            activity
                .record(
                    ledger.as_mut().unwrap(),
                    &json!({"jobId":id,"event":event}),
                    now,
                )
                .unwrap();
        };
        let mut activity = ReviewActivityService::default();
        record(&mut activity, "focus", 1000);
        record(&mut activity, "interaction", 82_000);
        record(&mut activity, "blur", 84_000);
        record(&mut activity, "focus", 90_000);
        let mut restarted = ReviewActivityService::default();
        record(&mut restarted, "interaction", 200_000);
        record(&mut restarted, "cancel", 201_000);
        let pre = m3_ok(m3_read(&state, "review.metrics", json!({"jobId":id})));
        assert_eq!(pre["activeMs"], 63_000);
        assert_eq!(pre["incompleteSessions"], 1);
        assert_eq!(pre["sessions"][0]["cancelled"], 1);
        let candidates = m3_candidates(&state, id);
        let preview = |items: &[Value]| {
            let items = items.iter().map(m3_item).collect::<Vec<_>>();
            m3_ok(m3_read(
                &state,
                "candidate.approve",
                json!({"mode":"preview","items":items}),
            ))
        };
        let old = preview(&candidates);
        assert_eq!(old["totalFen"], "7484");
        let revised = m3_edit(&state, &candidates[0], json!({"name":"燕麦饼干（已核对）"}));
        let stale = m3_write(
            &state,
            "candidate.approve",
            json!({"mode":"commit","previewToken":old["previewToken"]}),
        );
        assert_eq!(stale["error"]["code"], "REVIEW_STALE");
        let candidates = m3_candidates(&state, id);
        assert_eq!(candidates[0]["id"], revised["id"]);
        let current = preview(&candidates);
        let token = current["previewToken"].as_str().unwrap();
        assert_eq!(
            m3_write(
                &state,
                "candidate.approve",
                json!({"mode":"commit","previewToken":format!("z{token}")})
            )["error"]["code"],
            "PAYLOAD_INVALID"
        );
        let test_sql = |sql: &str| {
            state
                .ledger
                .lock()
                .unwrap()
                .as_mut()
                .unwrap()
                .import_context(true)
                .unwrap()
                .db
                .execute_batch(sql)
                .unwrap()
        };
        let path = {
            let mut ledger = state.ledger.lock().unwrap();
            ledger
                .as_mut()
                .unwrap()
                .import_context(false)
                .unwrap()
                .directory
                .join(format!("{}-prepared.png", asset["id"].as_str().unwrap()))
        };
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"altered").unwrap();
        assert_eq!(
            m3_write(
                &state,
                "candidate.approve",
                json!({"mode":"commit","previewToken":token})
            )["error"]["code"],
            "HASH_MISMATCH"
        );
        std::fs::write(path, bytes).unwrap();
        test_sql(
            r#"CREATE TRIGGER m3_post_error BEFORE INSERT ON "transaction" WHEN NEW.name='茶叶' BEGIN SELECT RAISE(ABORT,'test-only'); END;"#,
        );
        assert_eq!(
            m3_write(
                &state,
                "candidate.approve",
                json!({"mode":"commit","previewToken":token})
            )["error"]["code"],
            "INTEGRITY_ERROR"
        );
        assert_eq!(m3_sql(&state, r#"SELECT count(*) FROM "transaction""#), 0);
        assert_eq!(m3_sql(&state, "SELECT count(*) FROM review_posting"), 0);
        assert_eq!(
            m3_sql(
                &state,
                "SELECT count(*) FROM review_event WHERE action='approve'"
            ),
            0
        );
        assert_eq!(
            m3_sql(
                &state,
                "SELECT count(*) FROM mutation_receipt WHERE operation='candidate.approve'"
            ),
            0
        );
        test_sql("DROP TRIGGER m3_post_error");
        let result = m3_ok(m3_write(
            &state,
            "candidate.approve",
            json!({"mode":"commit","previewToken":token}),
        ));
        assert_eq!(result["count"], 2);
        assert_eq!(result["totalFen"], "7484");
        assert_eq!(m3_sql(&state, "SELECT count(*) FROM review_posting"), 2);
        record(&mut restarted, "focus", 300_000);
        record(&mut restarted, "interaction", 350_000);
        let after = m3_ok(m3_read(&state, "review.metrics", json!({"jobId":id})));
        assert_eq!(after["activeMs"], 63_000);
        assert_eq!(after["completedSessions"], 1);
        assert_eq!(after["sessions"][0]["substantiveEdits"], 1);
        assert_eq!(after["sessions"][0]["byField"]["name"], 1);
    }

    #[test]
    fn m3_timeout_retries_three_times_and_failed_jobs_never_enter_statistics() {
        struct TimeoutHttp;
        impl crate::provider_transport::HttpTransport for TimeoutHttp {
            fn post(
                &self,
                _: &str,
                _: &Value,
            ) -> Result<crate::provider_transport::HttpResponse, AppError> {
                Err(AppError::new("REQUEST_TIMEOUT"))
            }
        }
        let dir = TestDir::new();
        let mut state = test_state(&dir);
        state.recognition = Arc::new(RecognitionService::new(Box::new(TimeoutHttp), [20, 40]));
        m3_save_secret(&state);
        let asset = m3_prepared(&state, &dir);
        let started = m3_ok(m3_write(
            &state,
            "recognition.start",
            m3_start(&asset, "deepseek", false),
        ));
        let id = &started["createdIds"][0];
        let failed = m3_wait(&state, id, |j| j["status"] == "failed");
        assert_eq!(failed["errorCode"], "REQUEST_TIMEOUT");
        assert_eq!(failed["attempt"], 3);
        assert_eq!(failed["totalAttempts"], 3);
        assert_eq!(failed["nextAttemptAt"], Value::Null);
        assert!(m3_candidates(&state, id).is_empty());
        let stats = m3_ok(m3_read(
            &state,
            "statistics.summary",
            json!({"period":"month","anchorDate":"2026-08-19","categoryIds":[],"snapshotRevision":null}),
        ));
        assert_eq!(stats["totalFen"], "0");
    }
}
