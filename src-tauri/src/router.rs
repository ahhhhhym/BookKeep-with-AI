use crate::appearance::{load_appearance, save_appearance, ThemeSource};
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
use crate::paths::{resolve_storage_layout, StorageLayout};
use crate::privacy::PRIVACY_VERSION;
use crate::probe::{ProbeService, FIXTURE_ID};
use crate::provider_transport::ReqwestTransport;
use crate::rate_limit::{RateLimiter, SECRET_SUBMIT_RATE_LIMIT};
use crate::secrets::{DpapiEncryption, SecretStore};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicI64, Ordering},
    Mutex,
};
use uuid::Uuid;

pub struct AppState {
    pub(crate) layout: Option<StorageLayout>,
    data_epoch: Mutex<Option<String>>,
    data_revision: AtomicI64,
    ledger: Mutex<Option<LedgerStore>>,
    ledger_startup_error: Option<AppError>,
    pub(crate) appearance: Mutex<ThemeSource>,
    close_ready: AtomicBool,
    foreground_clock: Mutex<ForegroundClock>,
    secrets: Mutex<SecretStore>,
    secret_limiter: Mutex<RateLimiter>,
    probe: ProbeService,
    images: Mutex<ImageService>,
    picker: Mutex<Box<dyn Fn() -> Vec<PathBuf> + Send>>,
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
        let revision = ledger
            .as_ref()
            .and_then(|ledger| ledger.revision().ok())
            .unwrap_or(0);
        let secrets = SecretStore::new(
            layout.as_ref().map(|paths| paths.secrets.as_path()),
            Box::new(DpapiEncryption),
        );
        let logs = layout.as_ref().map(|paths| paths.logs.clone());
        Self {
            secrets: Mutex::new(secrets),
            secret_limiter: Mutex::new(RateLimiter::new(SECRET_SUBMIT_RATE_LIMIT)),
            probe: ProbeService::new(logs, Box::new(ReqwestTransport)),
            images: Mutex::new(images),
            picker: Mutex::new(Box::new(pick_images)),
            layout,
            data_epoch: Mutex::new(epoch),
            data_revision: AtomicI64::new(revision),
            ledger: Mutex::new(ledger),
            ledger_startup_error,
            appearance: Mutex::new(appearance.unwrap_or_default()),
            close_ready: AtomicBool::new(false),
            foreground_clock: Mutex::new(ForegroundClock::default()),
        }
    }

    pub fn from_env() -> Self {
        Self::from_layout(resolve_storage_layout().ok())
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

const fn rule(allow_null_epoch: bool, required_keys: &'static [&'static str]) -> ChannelRule {
    ChannelRule {
        allow_null_epoch,
        require_mutation_id: false,
        required_keys,
        optional_keys: &[],
    }
}

// Echo only names already published by the shared TypeScript IPC contract.
const UNMIGRATED_CHANNELS: &[&str] = &[
    "artifact.save",
    "backup.artifact",
    "backup.create",
    "backup.import",
    "backup.list",
    "backup.restore",
    "backup.restoreStatus",
    "backup.select",
    "candidate.approve",
    "candidate.delete",
    "candidate.list",
    "candidate.reject",
    "candidate.restore",
    "candidate.update",
    "dataset.command",
    "dataset.read",
    "dataset.save",
    "recognition.cancel",
    "recognition.resume",
    "recognition.retry",
    "recognition.start",
    "recognition.status",
    "review.activity",
    "review.metrics",
    "skeleton.mockRecognition",
    "transaction.exportCsv",
    "window.openBillingDocs",
];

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
    if matches!(channel, "provider.probe" | "image.select") {
        let result =
            dispatch_long_running(state, channel, &raw_request, base.data_epoch.as_deref());
        base.data_revision = state.data_revision.load(Ordering::SeqCst);
        if let Ok(epoch) = state.data_epoch.lock() {
            base.data_epoch = epoch.clone();
        }
        return reply(base, result);
    }
    let Ok(mut ledger) = state.ledger.lock() else {
        return build_error_envelope(base, AppError::unexpected().to_payload());
    };
    let statistics_rule = statistics::channel_rule(channel);
    let achievement_rule = achievements::channel_rule(channel);
    let ledger_rule = ledger_validation::channel_rule(channel);
    let result = if let Some(spec) = statistics_rule.or(achievement_rule).or(ledger_rule) {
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
        "privacy.copy" => rule(false, &[]),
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
        "privacy.copy" => Ok(json!({ "copied": true, "version": PRIVACY_VERSION })),
        "window.closeReady" => {
            let ready = request.payload["ready"]
                .as_bool()
                .ok_or_else(invalid_window_input)?;
            state.close_ready.store(ready, Ordering::SeqCst);
            Ok(Value::Null)
        }
        "window.resolveClose" => {
            let request_id = request.payload["requestId"].as_str();
            let decision = request.payload["decision"].as_str();
            if !request_id.is_some_and(is_uuid_v4) || !matches!(decision, Some("allow" | "cancel"))
            {
                return Err(invalid_window_input());
            }
            Err(AppError::new("STATE_CONFLICT"))
        }
        _ => Err(AppError::unexpected()),
    }
}

fn invalid_window_input() -> AppError {
    AppError::new("FIELD_INVALID").with_field("payload", "INVALID_WINDOW_INPUT")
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
        let state = AppState::from_layout(None);
        let epoch = epoch(&state);
        let copy = call(&state, "privacy.copy", epoch.clone(), json!({}));
        assert_eq!(copy["data"], json!({"copied": true, "version": "0.2.0"}));

        let invalid = call(
            &state,
            "window.closeReady",
            epoch.clone(),
            json!({"ready": "true"}),
        );
        assert_eq!(invalid["error"]["code"], "FIELD_INVALID");
        assert!(!state.close_ready.load(Ordering::SeqCst));
        for ready in [true, false] {
            let result = call(
                &state,
                "window.closeReady",
                epoch.clone(),
                json!({"ready": ready}),
            );
            assert_eq!(result["ok"], true);
            assert_eq!(result["data"], Value::Null);
            assert_eq!(state.close_ready.load(Ordering::SeqCst), ready);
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
    fn unmigrated_routes_never_succeed_or_reflect_untrusted_values() {
        let state = AppState::from_layout(None);
        for channel in UNMIGRATED_CHANNELS {
            let result = call(&state, channel, Value::Null, json!({"secret": "PRIVATE"}));
            assert_eq!(result["ok"], false);
            assert_eq!(result["error"]["code"], "NOT_IMPLEMENTED");
            assert_eq!(
                result["error"]["details"],
                json!({"capability": channel, "step": "tauri-migration"})
            );
            assert!(!result.to_string().contains("PRIVATE"));
        }
        let result = call(&state, "PRIVATE", Value::Null, json!({}));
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
        state.secrets = Mutex::new(SecretStore::new(
            Some(&storage.secrets),
            Box::new(MockEncryption(true)),
        ));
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
}
