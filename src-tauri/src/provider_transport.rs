use crate::candidate_schema::{calendar_date, parse_candidate_output, CandidateOutput};
use crate::envelope::{
    safe_integer, AppError, FieldIssue, DEEPSEEK_ENDPOINT, DEEPSEEK_MODEL, MAX_SAFE_INTEGER,
};
use crate::ledger::{iso_utc, now_millis};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use serde_json::{json, Value};
use std::future::{poll_fn, Future};
use std::io::{self, Read};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::task::{Poll, Waker};
use std::time::Duration;

#[derive(Default)]
pub(crate) struct Cancellation {
    cancelled: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Cancellation {
    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(mut slot) = self.waker.lock() {
            if let Some(waker) = slot.take() {
                waker.wake();
            }
        }
    }

    pub(crate) fn check(&self) -> Result<(), AppError> {
        if self.cancelled.load(Ordering::Acquire) {
            Err(AppError::new("CANCELLED"))
        } else {
            Ok(())
        }
    }

    async fn interrupt<T>(
        &self,
        future: impl Future<Output = Result<T, AppError>>,
    ) -> Result<T, AppError> {
        let mut future = std::pin::pin!(future);
        poll_fn(|cx| {
            if let Ok(mut slot) = self.waker.lock() {
                *slot = Some(cx.waker().clone());
            }
            if let Err(error) = self.check() {
                return Poll::Ready(Err(error));
            }
            future.as_mut().poll(cx)
        })
        .await
    }
}

pub(crate) const ENDPOINT: &str = DEEPSEEK_ENDPOINT;
pub(crate) const MAX_RESPONSE: usize = 1024 * 1024;
pub(crate) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

pub(crate) struct HttpResponse {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: Box<dyn Read>,
}

pub(crate) trait HttpTransport: Send + Sync {
    fn post(&self, key: &str, body: &Value) -> Result<HttpResponse, AppError>;
    fn post_cancellable(
        &self,
        key: &str,
        body: &Value,
        signal: &Cancellation,
    ) -> Result<HttpResponse, AppError> {
        signal.check()?;
        self.post(key, body)
    }
}

pub(crate) struct ReqwestTransport;

impl HttpTransport for ReqwestTransport {
    fn post_cancellable(
        &self,
        key: &str,
        body: &Value,
        signal: &Cancellation,
    ) -> Result<HttpResponse, AppError> {
        let map_error = |e: reqwest::Error| network_error(e.is_timeout());
        let result = tauri::async_runtime::block_on(signal.interrupt(async {
            let mut response = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .https_only(true)
                .timeout(Duration::from_secs(90))
                .build()
                .map_err(map_error)?
                .post(ENDPOINT)
                .bearer_auth(key)
                .json(body)
                .send()
                .await
                .map_err(map_error)?;
            let status = response.status().as_u16();
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let mut bytes = Vec::new();
            if (200..300).contains(&status) {
                while let Some(chunk) = response.chunk().await.map_err(map_error)? {
                    let copy = chunk.len().min(MAX_RESPONSE + 1 - bytes.len());
                    bytes.extend_from_slice(&chunk[..copy]);
                    if bytes.len() > MAX_RESPONSE {
                        break;
                    }
                }
            }
            Ok((status, retry_after, bytes))
        }));
        if let Ok(mut slot) = signal.waker.lock() {
            *slot = None;
        }
        let (status, retry_after, bytes) = result?;
        Ok(HttpResponse {
            status,
            retry_after,
            body: Box::new(io::Cursor::new(bytes)),
        })
    }

    fn post(&self, key: &str, body: &Value) -> Result<HttpResponse, AppError> {
        let response = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .timeout(Duration::from_secs(90))
            .build()
            .and_then(|client| client.post(ENDPOINT).bearer_auth(key).json(body).send())
            .map_err(|e| network_error(e.is_timeout()))?;
        Ok(HttpResponse {
            status: response.status().as_u16(),
            retry_after: response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            body: Box::new(response),
        })
    }
}

#[derive(Default)]
pub(crate) struct TransportMetadata {
    pub request_sent: bool,
    pub retry_after_ms: Option<u64>,
    pub http_status: Option<u16>,
    pub actual_model: Option<String>,
    pub usage: Option<Usage>,
    pub diagnostics: Option<Diagnostics>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Usage {
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Diagnostics {
    pub stage: &'static str,
    finish_reason: Option<&'static str>,
    issues: Vec<FieldIssue>,
}

pub(crate) fn http_error(status: u16) -> &'static str {
    match status {
        400 | 422 => "PROVIDER_INPUT",
        401 => "PROVIDER_AUTH",
        402 => "PROVIDER_BALANCE",
        403 => "PROVIDER_FORBIDDEN",
        404 => "PROVIDER_UNSUPPORTED",
        429 => "PROVIDER_RATE_LIMIT",
        500.. => "PROVIDER_TEMPORARY",
        _ => "PROVIDER_ERROR",
    }
}

fn network_error(timeout: bool) -> AppError {
    AppError::new(if timeout {
        "REQUEST_TIMEOUT"
    } else {
        "NETWORK_ERROR"
    })
}

fn read_error(error: io::Error) -> AppError {
    let timeout = error.kind() == io::ErrorKind::TimedOut
        || error
            .get_ref()
            .and_then(|e| e.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout);
    network_error(timeout)
}

pub(crate) fn request_image_json(
    http: &dyn HttpTransport,
    key: &str,
    image: &[u8],
    prompt: &str,
    image_text: Option<&str>,
    metadata: &mut TransportMetadata,
) -> Result<CandidateOutput, AppError> {
    request_image_json_inner(http, key, image, prompt, image_text, metadata, None)
}

pub(crate) struct ReceiptTransport<'a> {
    pub signal: &'a Cancellation,
    pub on_request_sent: &'a dyn Fn() -> Result<(), AppError>,
}

pub(crate) fn request_image_json_inner(
    http: &dyn HttpTransport,
    key: &str,
    image: &[u8],
    prompt: &str,
    image_text: Option<&str>,
    metadata: &mut TransportMetadata,
    receipt: Option<ReceiptTransport<'_>>,
) -> Result<CandidateOutput, AppError> {
    if !(1..=MAX_IMAGE_BYTES).contains(&image.len()) {
        return Err(AppError::new("IMAGE_TOO_LARGE"));
    }
    *metadata = TransportMetadata::default();
    let diagnostics = metadata.diagnostics.insert(Diagnostics {
        stage: "request",
        finish_reason: None,
        issues: vec![],
    });
    let body = json!({
        "model":DEEPSEEK_MODEL,"thinking":{"type":"disabled"},"max_tokens":4096,
        "response_format":{"type":"json_object"},
        "messages":[{"role":"system","content":prompt},{"role":"user","content":[
            {"type":"text","text":image_text.unwrap_or("读取这张无隐私合成消费图中的可见字段，按指定json格式输出。")},
            {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{}", STANDARD.encode(image)),"detail":"high"}}
        ]}]
    });
    let response = if let Some(receipt) = &receipt {
        receipt.signal.check()?;
        metadata.request_sent = true;
        if let Err(error) = (receipt.on_request_sent)() {
            metadata.request_sent = false;
            return Err(error);
        }
        http.post_cancellable(key, &body, receipt.signal)?
    } else {
        metadata.request_sent = true;
        http.post(key, &body)?
    };
    if let Some(receipt) = &receipt {
        receipt.signal.check()?;
    }
    if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return Err(network_error(false));
    }
    metadata.http_status = Some(response.status);
    if !(200..300).contains(&response.status) {
        metadata.retry_after_ms = response
            .retry_after
            .as_deref()
            .and_then(|v| retry_after_ms(v, now_millis()));
        let mut error = AppError::new(http_error(response.status))
            .with_details(json!({"providerStatus":response.status}));
        if let Some(delay) = metadata.retry_after_ms {
            error = error.with_retry_after(delay);
        }
        return Err(error);
    }
    let mut bytes = Vec::new();
    response
        .body
        .take((MAX_RESPONSE + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() > MAX_RESPONSE {
        return Err(AppError::new("OUTPUT_TOO_LARGE"));
    }

    let invalid = || AppError::new("OUTPUT_SCHEMA_INVALID");
    diagnostics.stage = "response-json";
    let value: Value =
        serde_json::from_str(&String::from_utf8_lossy(&bytes)).map_err(|_| invalid())?;
    if !value.is_object() {
        return Err(invalid());
    }
    metadata.actual_model = value["model"]
        .as_str()
        .filter(|s| {
            (1..=128).contains(&s.len())
                && !s.contains(key)
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._:/-".contains(&c))
        })
        .map(str::to_owned);
    let usage = &value["usage"];
    if js_truthy(usage) {
        let count = |field: &str| safe_integer(&usage[field], 0, MAX_SAFE_INTEGER);
        metadata.usage = Some(Usage {
            prompt_tokens: count("prompt_tokens"),
            completion_tokens: count("completion_tokens"),
            total_tokens: count("total_tokens"),
        });
    }
    let choice = &value["choices"][0];
    diagnostics.finish_reason = ["stop", "length", "content_filter", "tool_calls"]
        .into_iter()
        .find(|reason| choice["finish_reason"] == *reason);
    diagnostics.stage = "finish-reason";
    if diagnostics.finish_reason != Some("stop") {
        return Err(invalid());
    }
    let content = choice["message"]["content"].as_str().ok_or_else(invalid)?;
    diagnostics.stage = "content-json";
    let content = serde_json::from_str(content).map_err(|_| invalid())?;
    diagnostics.stage = "candidate-schema";
    let parsed = parse_candidate_output(content).map_err(|issues| {
        diagnostics.issues = issues.into_iter().take(20).map(sanitize_issue).collect();
        invalid()
    })?;
    diagnostics.stage = "validated";
    Ok(parsed)
}

fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        _ => true,
    }
}

fn sanitize_issue(mut issue: FieldIssue) -> FieldIssue {
    const WORDS: &str = "root schemaVersion candidates warnings amountFen occurredDate occurredTime timePrecision name merchant categoryId transactionKind amountBasis groupKey lineItems evidence missingFields confidence field text region source x y width height evidenceIndexes code message";
    const ARRAYS: &[&str] = &[
        "candidates",
        "lineItems",
        "evidence",
        "missingFields",
        "warnings",
        "evidenceIndexes",
    ];
    let safe = issue.path.len() <= 180
        && issue.path.split('.').all(|segment| {
            if let Some((name, index)) = segment.split_once('[') {
                ARRAYS.contains(&name)
                    && index.strip_suffix(']').is_some_and(|n| {
                        (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit())
                    })
            } else {
                WORDS.split_ascii_whitespace().any(|word| word == segment)
            }
        });
    // Unknown model keys are always hidden, even when they look like a known field path.
    if !safe || issue.code == "UNKNOWN_KEY" {
        issue.path = "root".into();
    }
    if !(1..=50).contains(&issue.code.len())
        || !issue
            .code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        issue.code = "SCHEMA_INVALID".into();
    }
    issue
}

fn retry_after_ms(raw: &str, now: i64) -> Option<u64> {
    let raw = raw.trim();
    let delay = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        raw.parse::<i64>().ok()?.checked_mul(1000)?
    } else {
        http_date_millis(raw, now)?.checked_sub(now)?
    };
    (0..=60_000).contains(&delay).then_some(delay as u64)
}

fn http_date_millis(raw: &str, now: i64) -> Option<i64> {
    let words: Vec<_> = raw.split_ascii_whitespace().collect();
    let (year, month, day, time) = match words.as_slice() {
        [_, day, month, year, time, zone] if zone.eq_ignore_ascii_case("GMT") => (
            year.parse::<i64>().ok()?,
            *month,
            day.parse::<i64>().ok()?,
            *time,
        ),
        [weekday, date, time, zone]
            if weekday.ends_with(',') && zone.eq_ignore_ascii_case("GMT") =>
        {
            let mut parts = date.split('-');
            let day = parts.next()?.parse::<i64>().ok()?;
            let month = parts.next()?;
            let year = parts.next()?.parse::<i64>().ok()?;
            if parts.next().is_some() || !(0..100).contains(&year) {
                return None;
            }
            let current = iso_utc(now).get(..4)?.parse::<i64>().ok()?;
            let full = current.div_euclid(100) * 100 + year;
            (
                if full > current + 50 {
                    full - 100
                } else {
                    full
                },
                month,
                day,
                *time,
            )
        }
        [_, month, day, time, year] => (
            year.parse::<i64>().ok()?,
            *month,
            day.parse::<i64>().ok()?,
            *time,
        ),
        _ => return None,
    };
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| m.eq_ignore_ascii_case(month))? as i64
        + 1;
    if !calendar_date(&format!("{year:04}-{month:02}-{day:02}")) {
        return None;
    }
    let mut parts = time.split(':');
    let hour = parts.next()?.parse::<u8>().ok()?;
    let minute = parts.next()?.parse::<u8>().ok()?;
    let second = parts.next()?.parse::<u8>().ok()?;
    if hour > 23 || minute > 59 || second > 59 || parts.next().is_some() {
        return None;
    }
    // Inverse of the ledger UTC formatter's Gregorian conversion.
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_in_era = year.rem_euclid(400);
    let march_month = if month > 2 { month - 3 } else { month + 9 };
    let day_in_era =
        year_in_era * 365 + year_in_era / 4 - year_in_era / 100 + (153 * march_month + 2) / 5 + day
            - 1;
    let days = era * 146_097 + day_in_era - 719_468;
    Some(
        (days * 86400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)) * 1000,
    )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::candidate_schema::tests::fixture_candidate;
    use std::io::Cursor;

    pub(crate) struct MockHttp(pub u16, pub Option<&'static str>, pub Vec<u8>);
    impl HttpTransport for MockHttp {
        fn post(&self, _key: &str, body: &Value) -> Result<HttpResponse, AppError> {
            assert_eq!(body["model"], DEEPSEEK_MODEL);
            assert_eq!(body["response_format"]["type"], "json_object");
            assert!(body["messages"][1]["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,"));
            Ok(HttpResponse {
                status: self.0,
                retry_after: self.1.map(str::to_owned),
                body: Box::new(Cursor::new(self.2.clone())),
            })
        }
    }

    pub(crate) fn response(model: &str, candidate: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({"model":model,"usage":{"prompt_tokens":2,"completion_tokens":-1,"total_tokens":9007199254740992_i64},
            "choices":[{"finish_reason":"stop","message":{"content":candidate.to_string()}}]})).unwrap()
    }

    fn run(mock: MockHttp) -> (Result<CandidateOutput, AppError>, TransportMetadata) {
        let mut meta = TransportMetadata::default();
        let result = request_image_json(
            &mock,
            "fixture-secret",
            b"test image",
            "test prompt",
            None,
            &mut meta,
        );
        (result, meta)
    }

    #[test]
    fn maps_http_errors_and_retry_after_without_using_error_body() {
        for (status, code) in [
            (401, "PROVIDER_AUTH"),
            (402, "PROVIDER_BALANCE"),
            (403, "PROVIDER_FORBIDDEN"),
            (404, "PROVIDER_UNSUPPORTED"),
            (422, "PROVIDER_INPUT"),
            (429, "PROVIDER_RATE_LIMIT"),
            (500, "PROVIDER_TEMPORARY"),
        ] {
            let (result, meta) = run(MockHttp(status, Some("3"), b"fixture-secret".to_vec()));
            let payload = result.unwrap_err().to_payload();
            assert_eq!(payload.code, code);
            assert_eq!(payload.details["providerStatus"], status);
            assert_eq!(meta.retry_after_ms, Some(3000));
            assert!(!json!(payload).to_string().contains("fixture-secret"));
        }
        assert_eq!(
            retry_after_ms("Thu, 01 Jan 1970 00:00:03 GMT", 1000),
            Some(2000)
        );
        assert_eq!(
            retry_after_ms("Thursday, 01-Jan-70 00:00:03 GMT", 1000),
            Some(2000)
        );
        assert_eq!(retry_after_ms("Thu Jan 1 00:00:03 1970", 1000), Some(2000));
        assert_eq!(retry_after_ms("61", 0), None);
        assert_eq!(
            run(MockHttp(302, None, vec![])).0.unwrap_err().code(),
            "NETWORK_ERROR"
        );
    }

    #[test]
    fn bounds_stream_checks_finish_and_redacts_diagnostics() {
        for (body, code) in [
            (vec![b'x'; MAX_RESPONSE + 1], "OUTPUT_TOO_LARGE"),
            (b"not json".to_vec(), "OUTPUT_SCHEMA_INVALID"),
        ] {
            assert_eq!(run(MockHttp(200, None, body)).0.unwrap_err().code(), code);
        }
        let mut candidate = fixture_candidate();
        for n in 0..25 {
            candidate["candidates"][0][format!("fixture-secret-{n}")] = json!(true);
        }
        let (result, meta) = run(MockHttp(
            200,
            None,
            response("model/fixture-secret", candidate),
        ));
        assert_eq!(result.unwrap_err().code(), "OUTPUT_SCHEMA_INVALID");
        assert!(meta.actual_model.is_none());
        let diagnostics = json!(meta.diagnostics);
        assert_eq!(diagnostics["issues"].as_array().unwrap().len(), 20);
        assert!(!diagnostics.to_string().contains("fixture-secret"));
        assert_eq!(
            json!(meta.usage),
            json!({"promptTokens":2,"completionTokens":null,"totalTokens":null})
        );
        let body =
            br#"{"choices":[{"finish_reason":"length","message":{"content":"{}"}}]}"#.to_vec();
        assert_eq!(
            run(MockHttp(200, None, body)).0.unwrap_err().code(),
            "OUTPUT_SCHEMA_INVALID"
        );
    }

    #[test]
    fn cancellation_wakes_a_pending_transport_future_without_network() {
        let cancellation = std::sync::Arc::new(Cancellation::default());
        let worker = cancellation.clone();
        let (seen, polled) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            tauri::async_runtime::block_on(worker.interrupt(async move {
                seen.send(()).unwrap();
                std::future::pending::<Result<(), AppError>>().await
            }))
        });
        polled.recv_timeout(Duration::from_secs(5)).unwrap();
        cancellation.cancel();
        assert_eq!(handle.join().unwrap().unwrap_err().code(), "CANCELLED");
    }
}
