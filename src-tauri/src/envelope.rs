use serde::Serialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

pub const CONTRACT_VERSION: &str = "bookkeep.v1";
pub const CANDIDATE_SCHEMA_VERSION: &str = "bk-candidate.v1";
pub const DEEPSEEK_MODEL: &str = "deepseek-flash";
pub const PROMPT_VERSION: &str = "bk-prompt.v2-s09";
pub const MOCK_MODEL: &str = "mock-deterministic-v1";
pub const DEEPSEEK_ENDPOINT: &str = "https://api.deepseek.com/chat/completions";
pub(crate) const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

pub(crate) fn safe_integer(value: &Value, min: i64, max: i64) -> Option<i64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number >= min as f64 && number <= max as f64).then_some(number as i64)
}

pub const MAX_IPC_PAYLOAD_BYTES: usize = 256 * 1024;

const SAFE_DETAIL_KEYS: &[&str] = &[
    "currentVersion",
    "missingFields",
    "warningCodes",
    "affectedIds",
    "maxBytes",
    "maxCount",
    "jobId",
    "providerStatus",
    "capability",
    "step",
    "reason",
    "operation",
    "counter",
];
const RETRYABLE_CODES: &[&str] = &[
    "NETWORK_ERROR",
    "PROVIDER_RATE_LIMIT",
    "PROVIDER_TEMPORARY",
    "REQUEST_TIMEOUT",
    "DB_BUSY",
    "FILE_BUSY",
];
const ENVELOPE_REQUIRED: &[&str] = &["contractVersion", "requestId", "dataEpoch", "payload"];

pub fn is_uuid_v4(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[14] == b'4'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

pub(crate) fn valid_secret(secret: &str) -> bool {
    (1..=512).contains(&secret.len()) && secret.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

pub fn validate_secret(value: &Value) -> Result<&str, AppError> {
    value
        .as_str()
        .filter(|secret| valid_secret(secret))
        .ok_or_else(|| AppError::new("SECRET_INVALID"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldIssue {
    pub path: String,
    pub code: String,
}

impl FieldIssue {
    fn new(path: impl Into<String>, code: &str) -> Self {
        Self {
            path: path.into(),
            code: code.into(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppErrorPayload {
    pub code: &'static str,
    pub message: &'static str,
    pub field_errors: Vec<FieldIssue>,
    pub details: Map<String, Value>,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct AppError {
    code: &'static str,
    field_errors: Vec<FieldIssue>,
    details: Map<String, Value>,
    retry_after_ms: Option<u64>,
}

impl AppError {
    pub fn new(code: &'static str) -> Self {
        Self {
            code,
            field_errors: Vec::new(),
            details: Map::new(),
            retry_after_ms: None,
        }
    }

    pub fn with_field(mut self, path: &str, code: &str) -> Self {
        self.field_errors.push(FieldIssue::new(path, code));
        self
    }

    pub fn with_details(mut self, details: Value) -> Self {
        if let Value::Object(details) = details {
            self.details = details
                .into_iter()
                .filter(|(key, value)| {
                    SAFE_DETAIL_KEYS.contains(&key.as_str())
                        && match value {
                            Value::Object(_) => false,
                            Value::Array(items) => items.iter().all(Value::is_string),
                            _ => true,
                        }
                })
                .collect();
        }
        self
    }

    pub(crate) fn code(&self) -> &'static str {
        self.code
    }

    pub(crate) fn with_retry_after(mut self, delay: u64) -> Self {
        self.retry_after_ms = Some(delay);
        self
    }

    pub fn unexpected() -> Self {
        Self::new("INTERNAL_ERROR").with_details(json!({ "reason": "UNEXPECTED_FAILURE" }))
    }

    pub fn to_payload(&self) -> AppErrorPayload {
        let mut field_errors = self.field_errors.clone();
        for issue in &mut field_errors {
            if matches!(issue.code.as_str(), "UNKNOWN_KEY" | "PROTOTYPE_KEY") {
                issue.path = "payload".into();
            }
        }

        AppErrorPayload {
            code: self.code,
            message: self.code,
            field_errors,
            details: self.details.clone(),
            retryable: RETRYABLE_CODES.contains(&self.code),
            retry_after_ms: self.retry_after_ms,
        }
    }
}

#[derive(Clone, Copy)]
pub struct ChannelRule {
    pub allow_null_epoch: bool,
    pub require_mutation_id: bool,
    pub required_keys: &'static [&'static str],
    pub optional_keys: &'static [&'static str],
}

pub(crate) const fn rule(allow_null_epoch: bool, required_keys: &'static [&'static str]) -> ChannelRule {
    ChannelRule {
        allow_null_epoch,
        require_mutation_id: false,
        required_keys,
        optional_keys: &[],
    }
}

pub(crate) fn mutation_rule(required_keys: &'static [&'static str]) -> ChannelRule {
    ChannelRule {
        require_mutation_id: true,
        ..rule(false, required_keys)
    }
}

#[derive(Debug)]
pub struct ValidatedRequest<'a> {
    pub request_id: &'a str,
    pub data_epoch: Option<&'a str>,
    pub mutation_id: Option<&'a str>,
    pub payload: &'a Map<String, Value>,
}

fn is_prototype_key(key: &str) -> bool {
    matches!(key, "__proto__" | "constructor" | "prototype")
}

fn validate_keys<'a>(
    value: &'a Value,
    required: &[&str],
    optional: &[&str],
    path: &str,
) -> Result<&'a Map<String, Value>, AppError> {
    let Some(object) = value.as_object() else {
        let kind = match value {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOLEAN",
            Value::Number(_) => "NUMBER",
            Value::String(_) => "STRING",
            Value::Array(_) => "ARRAY",
            Value::Object(_) => unreachable!(),
        };
        return Err(AppError::new("PAYLOAD_INVALID")
            .with_field(path, &format!("EXPECTED_OBJECT_GOT_{kind}")));
    };

    let mut error = AppError::new("PAYLOAD_INVALID");
    for key in required {
        if !object.contains_key(*key) {
            error
                .field_errors
                .push(FieldIssue::new(format!("{path}.{key}"), "MISSING_KEY"));
        }
    }
    for key in object.keys().map(String::as_str) {
        let code = if is_prototype_key(key) {
            "PROTOTYPE_KEY"
        } else if !required.contains(&key) && !optional.contains(&key) {
            "UNKNOWN_KEY"
        } else {
            continue;
        };
        error.field_errors.push(FieldIssue::new("payload", code));
    }
    if error.field_errors.is_empty() {
        Ok(object)
    } else {
        Err(error)
    }
}

pub fn validate_request<'a>(
    spec: &ChannelRule,
    raw: &'a Value,
    expected_epoch: Option<&str>,
) -> Result<ValidatedRequest<'a>, AppError> {
    if serde_json::to_vec(raw)
        .map_err(|_| AppError::unexpected())?
        .len()
        > MAX_IPC_PAYLOAD_BYTES
    {
        return Err(AppError::new("PAYLOAD_INVALID")
            .with_field("request", "PAYLOAD_TOO_LARGE")
            .with_details(json!({ "maxBytes": MAX_IPC_PAYLOAD_BYTES })));
    }
    let request = validate_keys(raw, ENVELOPE_REQUIRED, &["mutationId"], "request")?;
    if request["contractVersion"] != CONTRACT_VERSION {
        return Err(AppError::new("CONTRACT_VERSION_UNSUPPORTED")
            .with_field("request.contractVersion", "UNSUPPORTED_CONTRACT")
            .with_details(json!({ "reason": format!("expected={CONTRACT_VERSION}") })));
    }

    let invalid = |path, code| AppError::new("PAYLOAD_INVALID").with_field(path, code);
    let request_id = extract_valid_uuid(&request["requestId"])
        .ok_or_else(|| invalid("request.requestId", "EXPECTED_UUID_V4"))?;

    let data_epoch = match &request["dataEpoch"] {
        Value::Null if spec.allow_null_epoch => None,
        Value::Null => return Err(invalid("request.dataEpoch", "EPOCH_REQUIRED")),
        value => {
            let epoch = extract_valid_uuid(value)
                .ok_or_else(|| invalid("request.dataEpoch", "EXPECTED_UUID_V4_OR_NULL"))?;
            if expected_epoch.is_some_and(|expected| expected != epoch) {
                return Err(
                    AppError::new("STALE_EPOCH").with_field("request.dataEpoch", "EPOCH_MISMATCH")
                );
            }
            Some(epoch)
        }
    };

    let mutation_id = match request.get("mutationId") {
        Some(value) => Some(
            extract_valid_uuid(value)
                .ok_or_else(|| invalid("request.mutationId", "EXPECTED_UUID_V4"))?,
        ),
        None if spec.require_mutation_id => {
            return Err(invalid("request.mutationId", "MUTATION_ID_REQUIRED"));
        }
        None => None,
    };

    let payload = validate_keys(
        &request["payload"],
        spec.required_keys,
        spec.optional_keys,
        "payload",
    )?;
    Ok(ValidatedRequest {
        request_id,
        data_epoch,
        mutation_id,
        payload,
    })
}

fn extract_valid_uuid(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| is_uuid_v4(value))
}

pub fn extract_request_id(raw: &Value) -> String {
    raw.get("requestId")
        .and_then(extract_valid_uuid)
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnvelopeBase {
    pub request_id: String,
    pub data_epoch: Option<String>,
    pub data_revision: i64,
}

pub fn build_ok_envelope(base: EnvelopeBase, data: Value) -> Value {
    json!({
        "ok": true, "contractVersion": CONTRACT_VERSION,
        "requestId": base.request_id, "dataEpoch": base.data_epoch, "dataRevision": base.data_revision,
        "data": data,
    })
}

pub fn build_error_envelope(base: EnvelopeBase, error: AppErrorPayload) -> Value {
    json!({
        "ok": false, "contractVersion": CONTRACT_VERSION,
        "requestId": base.request_id, "dataEpoch": base.data_epoch, "dataRevision": base.data_revision,
        "error": error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUEST_ID: &str = "deadbeef-0000-4000-8000-000000000001";
    const EPOCH: &str = "deadbeef-0000-4000-a000-000000000002";
    const MUTATION: &str = "deadbeef-0000-4000-b000-000000000003";
    const RULE: ChannelRule = ChannelRule {
        allow_null_epoch: false,
        require_mutation_id: true,
        required_keys: &["required"],
        optional_keys: &["optional"],
    };

    fn request() -> Value {
        json!({
            "contractVersion": CONTRACT_VERSION, "requestId": REQUEST_ID, "dataEpoch": EPOCH,
            "mutationId": MUTATION, "payload": {"required": null, "optional": true},
        })
    }

    fn failure(raw: &Value) -> AppErrorPayload {
        validate_request(&RULE, raw, Some(EPOCH))
            .unwrap_err()
            .to_payload()
    }

    #[test]
    fn accepts_the_contract_and_echoes_only_valid_request_ids() {
        let raw = request();
        let result = validate_request(&RULE, &raw, Some(EPOCH)).unwrap();
        assert_eq!(result.request_id, REQUEST_ID);
        assert_eq!(result.data_epoch, Some(EPOCH));
        assert_eq!(result.mutation_id, Some(MUTATION));
        assert_eq!(result.payload["required"], Value::Null);
        assert_eq!(extract_request_id(&raw), REQUEST_ID);
        assert!(is_uuid_v4(&extract_request_id(
            &json!({"requestId": "private-value"})
        )));
    }

    #[test]
    fn enforces_the_serialized_utf8_byte_limit() {
        let mut raw = request();
        let available = MAX_IPC_PAYLOAD_BYTES - serde_json::to_vec(&raw).unwrap().len() + 2;
        let prefix = "中".repeat(available / 3);
        let boundary = format!("{prefix}{}", "a".repeat(available % 3));
        raw["payload"]["required"] = json!(boundary);
        assert_eq!(
            serde_json::to_vec(&raw).unwrap().len(),
            MAX_IPC_PAYLOAD_BYTES
        );
        assert!(validate_request(&RULE, &raw, None).is_ok());
        raw["payload"]["required"] = json!(format!("{boundary}a"));
        let error = failure(&raw);
        assert_eq!(error.code, "PAYLOAD_INVALID");
        assert_eq!(error.details["maxBytes"], MAX_IPC_PAYLOAD_BYTES);
        assert_eq!(
            error.field_errors,
            [FieldIssue::new("request", "PAYLOAD_TOO_LARGE")]
        );
    }

    #[test]
    fn rejects_an_unsupported_contract_without_echoing_it() {
        let mut raw = request();
        raw["contractVersion"] = json!("private-value");
        let error = failure(&raw);
        assert_eq!(error.code, "CONTRACT_VERSION_UNSUPPORTED");
        assert_eq!(error.details["reason"], "expected=bookkeep.v1");
        assert_eq!(error.field_errors[0].code, "UNSUPPORTED_CONTRACT");
    }

    #[test]
    fn rejects_unknown_and_polluting_keys_at_both_levels() {
        for (key, code) in [
            ("private-value", "UNKNOWN_KEY"),
            ("__proto__", "PROTOTYPE_KEY"),
            ("constructor", "PROTOTYPE_KEY"),
            ("prototype", "PROTOTYPE_KEY"),
        ] {
            let mut raw = request();
            raw[key] = json!(true);
            let error = failure(&raw);
            assert_eq!(error.code, "PAYLOAD_INVALID");
            assert_eq!(error.field_errors, [FieldIssue::new("payload", code)]);

            let mut raw = request();
            raw["payload"][key] = json!(true);
            assert_eq!(
                failure(&raw).field_errors,
                [FieldIssue::new("payload", code)]
            );
        }
    }

    #[test]
    fn requires_object_envelopes_payloads_and_declared_keys() {
        assert_eq!(
            failure(&json!([])).field_errors[0].code,
            "EXPECTED_OBJECT_GOT_ARRAY"
        );
        assert_eq!(
            failure(&json!({})).field_errors.len(),
            ENVELOPE_REQUIRED.len()
        );
        let mut raw = request();
        raw["payload"] = Value::Null;
        assert_eq!(
            failure(&raw).field_errors[0].code,
            "EXPECTED_OBJECT_GOT_NULL"
        );
        raw["payload"] = json!({});
        assert_eq!(
            failure(&raw).field_errors,
            [FieldIssue::new("payload.required", "MISSING_KEY")]
        );
    }

    #[test]
    fn validates_uuid_version_variant_and_lowercase() {
        for invalid in [
            "DEADBEEF-0000-4000-8000-000000000001",
            "deadbeef-0000-3000-8000-000000000001",
            "deadbeef-0000-4000-c000-000000000001",
            "deadbeef000040008000000000000001",
        ] {
            let mut raw = request();
            raw["requestId"] = json!(invalid);
            assert_eq!(failure(&raw).field_errors[0].code, "EXPECTED_UUID_V4");
        }
    }

    #[test]
    fn rejects_missing_invalid_and_stale_epochs_as_specified() {
        let mut raw = request();
        raw["dataEpoch"] = Value::Null;
        assert_eq!(failure(&raw).field_errors[0].code, "EPOCH_REQUIRED");
        let read_rule = ChannelRule {
            allow_null_epoch: true,
            ..RULE
        };
        assert!(validate_request(&read_rule, &raw, Some(EPOCH)).is_ok());
        raw["dataEpoch"] = json!(7);
        assert_eq!(
            failure(&raw).field_errors[0].code,
            "EXPECTED_UUID_V4_OR_NULL"
        );
        raw["dataEpoch"] = json!(REQUEST_ID);
        let stale = failure(&raw);
        assert_eq!(stale.code, "STALE_EPOCH");
        assert_eq!(stale.field_errors[0].code, "EPOCH_MISMATCH");
        assert!(!stale.retryable);
    }

    #[test]
    fn enforces_mutation_id_presence_and_format() {
        let mut raw = request();
        raw.as_object_mut().unwrap().remove("mutationId");
        assert_eq!(failure(&raw).field_errors[0].code, "MUTATION_ID_REQUIRED");
        assert!(validate_request(
            &ChannelRule {
                require_mutation_id: false,
                ..RULE
            },
            &raw,
            None
        )
        .is_ok());
        raw["mutationId"] = Value::Null;
        assert_eq!(failure(&raw).field_errors[0].code, "EXPECTED_UUID_V4");
    }

    #[test]
    fn accepts_only_printable_ascii_secrets_without_echoing_invalid_input() {
        assert_eq!(validate_secret(&json!("test-token")).unwrap(), "test-token");
        assert!(validate_secret(&json!("x".repeat(512))).is_ok());
        for invalid in [
            json!(null),
            json!(""),
            json!(" test"),
            json!("a\nb"),
            json!("密钥"),
            json!("a\u{7f}"),
            json!("x".repeat(513)),
        ] {
            let payload = validate_secret(&invalid).unwrap_err().to_payload();
            assert_eq!(payload.message, "SECRET_INVALID");
            assert!(payload.details.is_empty());
        }
    }

    #[test]
    fn sanitizes_details_and_sets_safe_error_defaults() {
        let payload = AppError::new("FILE_BUSY")
            .with_details(json!({
                "reason": "RETRY", "warningCodes": ["WAIT"], "jobId": null,
                "maxBytes": 1024, "counter": true, "path": "private-value",
                "step": {"nested": true}, "affectedIds": ["id", 42],
                "__proto__": true, "constructor": true, "prototype": true,
            }))
            .to_payload();
        assert_eq!(payload.message, "FILE_BUSY");
        assert_eq!(
            json!(payload.details),
            json!({
                "reason": "RETRY", "warningCodes": ["WAIT"], "jobId": null, "maxBytes": 1024, "counter": true,
            })
        );
        assert!(payload.retryable);
        assert_eq!(payload.retry_after_ms, None);
        assert_eq!(
            AppError::unexpected().to_payload().details["reason"],
            "UNEXPECTED_FAILURE"
        );
    }
}
