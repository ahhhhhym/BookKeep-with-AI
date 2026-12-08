use super::{rows, text, FIELDS, NOTICE, SCHEMA};
use crate::{
    candidate_schema::parse_candidate_output,
    envelope::{is_uuid_v4, safe_integer, CANDIDATE_SCHEMA_VERSION, MAX_SAFE_INTEGER},
};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn exact(v: &Value, keys: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|obj| obj.len() == keys.len() && keys.iter().all(|k| obj.contains_key(*k)))
}

pub(super) fn whitespace(c: char) -> bool {
    matches!(c, '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn valid_text(v: &Value, max: usize) -> bool {
    v.as_str().is_some_and(|s| {
        !s.trim_matches(whitespace).is_empty()
            && s.encode_utf16().count() <= max
            && !s
                .chars()
                .any(|c| matches!(c, '\u{0000}'..='\u{0008}' | '\u{000b}'..='\u{001f}'))
    })
}

fn hex(v: &Value, len: usize, hyphen: bool) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || hyphen && b == b'-')
    })
}

pub(crate) fn artifact_id(v: &Value) -> bool {
    hex(v, 36, true)
}
pub(super) fn hash(v: &Value) -> bool {
    hex(v, 64, false)
}
fn id(v: &Value) -> bool {
    v.as_str().is_some_and(is_uuid_v4)
}
fn nullable(v: &Value, check: impl Fn(&Value) -> bool) -> bool {
    v.is_null() || check(v)
}
fn list(v: &Value, max: usize, check: impl Fn(&Value) -> bool) -> bool {
    v.as_array()
        .is_some_and(|a| a.len() <= max && a.iter().all(check))
}
fn nonempty_unique(v: &Value) -> bool {
    let a = rows(v);
    !a.is_empty() && a.iter().collect::<HashSet<_>>().len() == a.len()
}
fn one(v: &Value, choices: &[&str]) -> bool {
    v.as_str().is_some_and(|s| choices.contains(&s))
}

pub(super) fn date_ms(s: &str) -> Option<i64> {
    fn digits(s: &str, start: usize, end: usize) -> Option<i64> {
        let part = s.get(start..end)?;
        (!part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            .then(|| part.parse().ok())
            .flatten()
    }
    let s = s.trim_matches(whitespace);
    let extended = s.starts_with(['+', '-']);
    let y_end = if extended { 7 } else { 4 };
    let mut y = digits(s, usize::from(extended), y_end)?;
    if s.starts_with('-') {
        if y == 0 {
            return None;
        }
        y = -y;
    }
    let mut m = 1;
    let mut d = 1;
    let b = s.as_bytes();
    if s.len() > y_end {
        if b.get(y_end) != Some(&b'-') {
            return None;
        }
        m = digits(s, y_end + 1, y_end + 3)?;
    }
    if s.len() > y_end + 3 {
        if b.get(y_end + 3) != Some(&b'-') {
            return None;
        }
        d = digits(s, y_end + 4, y_end + 6)?;
    }
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yy = y.rem_euclid(400);
    let mm = if m > 2 { m - 3 } else { m + 9 };
    let days = era * 146097 + yy * 365 + yy / 4 - yy / 100 + (153 * mm + 2) / 5 + d - 1 - 719468;
    let date = days * 86_400_000;
    if [y_end, y_end + 3, y_end + 6].contains(&s.len()) {
        return (date.abs() <= 8_640_000_000_000_000).then_some(date);
    }
    let mut p = y_end + 6;
    if !matches!(b.get(p), Some(b'T' | b't' | b' ')) || b.get(p + 3) != Some(&b':') {
        return None;
    }
    if b.get(y_end) != Some(&b'-') || b.get(y_end + 3) != Some(&b'-') {
        return None;
    }
    let h = digits(s, p + 1, p + 3)?;
    let min = digits(s, p + 4, p + 6)?;
    p += 6;
    let mut sec = 0;
    let mut ms = 0;
    let mut fraction_nonzero = false;
    if b.get(p) == Some(&b':') {
        sec = digits(s, p + 1, p + 3)?;
        p += 3;
        if b.get(p) == Some(&b'.') {
            p += 1;
            let start = p;
            while b.get(p).is_some_and(u8::is_ascii_digit) {
                p += 1;
            }
            let fraction = s.get(start..p)?;
            if fraction.is_empty() {
                return None;
            }
            fraction_nonzero = fraction.bytes().any(|b| b != b'0');
            for (i, c) in fraction.bytes().take(3).enumerate() {
                ms += i64::from(c - b'0') * [100, 10, 1][i];
            }
        }
    }
    if h > 24 || min > 59 || sec > 59 || h == 24 && (min + sec + ms != 0 || fraction_nonzero) {
        return None;
    }
    let offset = match b.get(p) {
        None => 0,
        Some(b'Z' | b'z') if p + 1 == b.len() => 0,
        Some(b'+' | b'-') => {
            let sign = if b[p] == b'+' { 1 } else { -1 };
            let oh = digits(s, p + 1, p + 3)?;
            let start = p + 3 + usize::from(b.get(p + 3) == Some(&b':'));
            let om = digits(s, start, start + 2)?;
            if oh > 23 || om > 59 || start + 2 != b.len() {
                return None;
            }
            sign * (oh * 60 + om)
        }
        _ => return None,
    };
    let mut timestamp = date + ((h * 60 + min - offset) * 60 + sec) * 1000 + ms;
    // ISO date-only inputs use UTC. A date-time with no suffix uses the host time zone.
    if p == b.len() {
        let seconds = timestamp.div_euclid(1000);
        let db = rusqlite::Connection::open_in_memory().ok()?;
        let utc = db
            .query_row("SELECT unixepoch(?1,'unixepoch','utc')", [seconds], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .ok()?;
        if let Some(utc) = utc {
            timestamp = utc * 1000 + timestamp.rem_euclid(1000);
        }
    }
    (timestamp.abs() <= 8_640_000_000_000_000).then_some(timestamp)
}

fn rights(v: &Value) -> bool {
    exact(
        v,
        &[
            "sourceType",
            "sourceAlias",
            "collectedOn",
            "registrar",
            "licenseStatus",
            "licenseAlias",
            "licenseVersion",
            "purposes",
            "recipients",
            "allowImages",
            "retainUntil",
            "reviewAt",
            "redactionStatus",
            "redactionMethod",
            "redactionReviewer",
        ],
    ) && one(
        &v["sourceType"],
        &["payment_detail", "order_list", "product_photo", "other"],
    ) && [
        "sourceAlias",
        "collectedOn",
        "registrar",
        "licenseAlias",
        "licenseVersion",
        "redactionMethod",
        "redactionReviewer",
    ]
    .iter()
    .all(|k| valid_text(&v[*k], 100))
        && v["licenseStatus"] == "allowed"
        && v["redactionStatus"] == "approved"
        && v["allowImages"].is_boolean()
        && list(&v["purposes"], 2, |v| {
            one(v, &["evaluation", "future_training"])
        })
        && nonempty_unique(&v["purposes"])
        && list(&v["recipients"], 20, |v| valid_text(v, 100))
        && !rows(&v["recipients"]).is_empty()
        && ["retainUntil", "reviewAt"]
            .iter()
            .all(|k| date_ms(text(&v[*k])).is_some())
}

pub(crate) fn valid_read(v: &Value) -> bool {
    exact(v, &["kind", "id"])
        && match text(&v["kind"]) {
            "summary" => v["id"].is_null(),
            "sample" | "version" | "run" | "blinded" => id(&v["id"]),
            _ => false,
        }
}

pub(crate) fn valid_command(v: &Value) -> bool {
    let op = text(&v["op"]);
    let keys: &[&str] = match op {
        "consent" => &[
            "imageAssetId",
            "preparedHash",
            "purpose",
            "decision",
            "supersedesId",
            "noticeVersion",
            "rights",
            "runManifestHash",
        ],
        "register" => &[
            "imageAssetId",
            "preparedHash",
            "kind",
            "consentId",
            "predictionJobId",
            "primaryScene",
            "secondaryScenes",
            "relations",
        ],
        "label" => &[
            "id",
            "expectedVersion",
            "labels",
            "annotator",
            "reviewer",
            "reviewMode",
            "reason",
            "correctionOfLockedTest",
        ],
        "link" => &["ids", "relation", "reason"],
        "version" => &["tag", "sampleIds", "seed", "synonyms", "synonymVersion"],
        "export" => &[
            "versionId",
            "sampleIds",
            "includeImages",
            "purpose",
            "recipient",
            "confirmed",
        ],
        "validate" | "submit" | "trainingStatus" => &["versionId"],
        "prepare" => &["versionId", "exportId", "adapterVersion"],
        "validatePrepared" => &["versionId", "artifactId", "manifestHash", "schemaVersion"],
        "reauthorize" => &["sampleId", "expectedVersion", "consentId"],
        "evaluate" => &[
            "versionId",
            "scope",
            "provider",
            "split",
            "intent",
            "seed",
            "promptVersion",
            "possibleChargeAccepted",
            "fixture",
        ],
        "align" => &[
            "runId",
            "alignment",
            "reviewer",
            "blindConfirmed",
            "duplicatePredictions",
        ],
        "cancel" => &["runId"],
        "contaminate" => &["versionId", "reason"],
        "withdraw" => &["sampleId", "reason"],
        _ => return false,
    };
    if !v
        .as_object()
        .is_some_and(|obj| obj.len() == keys.len() + 1 && keys.iter().all(|k| obj.contains_key(*k)))
    {
        return false;
    }
    for k in keys {
        let p = &v[*k];
        if !match *k {
            "imageAssetId" | "consentId" | "id" | "versionId" | "runId" | "sampleId"
            | "exportId" => id(p),
            "preparedHash" => hash(p),
            "seed" | "expectedVersion" => {
                safe_integer(p, i64::from(*k != "seed"), i32::MAX.into()).is_some()
            }
            "reason" | "tag" | "annotator" | "recipient" | "relation" | "synonymVersion"
            | "promptVersion" => valid_text(p, 500),
            "ids" | "sampleIds" => {
                (*k == "sampleIds" && op == "export" && p.is_null())
                    || list(p, 1000, id) && nonempty_unique(p)
            }
            _ => true,
        } {
            return false;
        }
    }
    match op {
        "consent" => {
            one(&v["purpose"], &["dataset", "recognition"])
                && one(&v["decision"], &["grant", "withdraw"])
                && nullable(&v["supersedesId"], id)
                && v["noticeVersion"] == NOTICE
                && nullable(&v["rights"], rights)
                && nullable(&v["runManifestHash"], hash)
        }
        "register" => {
            one(&v["kind"], &["real", "synthetic"])
                && nullable(&v["predictionJobId"], id)
                && valid_text(&v["primaryScene"], 100)
                && list(&v["secondaryScenes"], 20, |x| valid_text(x, 100))
                && list(&v["relations"], 100, |x| valid_text(x, 64))
        }
        "label" => {
            list(&v["labels"], 100, |_| true)
                && nullable(&v["reviewer"], |x| valid_text(x, 100))
                && nullable(&v["reviewMode"], |x| {
                    one(x, &["same_person", "different_person"])
                })
                && v["correctionOfLockedTest"].is_boolean()
        }
        "version" => v["synonyms"].as_object().is_some_and(|o| {
            o.len() <= 500
                && o.iter().all(|(k, a)| {
                    !["__proto__", "constructor", "prototype"].contains(&k.as_str())
                        && valid_text(&json!(k), 100)
                        && list(a, 30, |x| valid_text(x, 100))
                })
        }),
        "export" => {
            v["includeImages"].is_boolean()
                && one(&v["purpose"], &["evaluation", "future_training"])
                && v["confirmed"] == true
        }
        "evaluate" => {
            one(&v["scope"], &["framework", "quality"])
                && one(&v["provider"], &["mock", "deepseek"])
                && one(&v["split"], &["train", "dev", "test"])
                && one(&v["intent"], &["development", "final"])
                && v["possibleChargeAccepted"].is_boolean()
                && (v["fixture"].is_null() || v["fixture"] == "s13-hand-calculated.v1")
        }
        "align" => {
            list(&v["alignment"], 100000, |a| {
                exact(a, &["sampleId", "predictionOrdinal", "labelId", "reason"])
                    && id(&a["sampleId"])
                    && safe_integer(&a["predictionOrdinal"], 0, MAX_SAFE_INTEGER).is_some()
                    && valid_text(&a["labelId"], 64)
                    && valid_text(&a["reason"], 500)
            }) && valid_text(&v["reviewer"], 100)
                && v["blindConfirmed"] == true
                && list(&v["duplicatePredictions"], 100000, |x| valid_text(x, 128))
        }
        "prepare" => v["adapterVersion"] == "future-training.v1",
        "validatePrepared" => {
            hash(&v["artifactId"]) && hash(&v["manifestHash"]) && v["schemaVersion"] == SCHEMA
        }
        _ => true,
    }
}

pub(super) fn validate_labels(input: &Value, categories: &[Value]) -> Result<(), &'static str> {
    let labels = input
        .as_array()
        .filter(|a| a.len() <= 100)
        .ok_or("LABEL_SCHEMA")?;
    let mut ids = HashSet::new();
    let mut transactions = HashSet::new();
    for (i, l) in labels.iter().enumerate() {
        if !exact(
            l,
            &["labelId", "ordinal", "transactionId", "value", "facts"],
        ) || !valid_text(&l["labelId"], 64)
            || !valid_text(&l["transactionId"], 64)
            || safe_integer(&l["ordinal"], 0, 99) != Some(i as i64)
            || !ids.insert(&l["labelId"])
            || !transactions.insert(&l["transactionId"])
        {
            return Err("DUPLICATE_OR_BAD_LABEL");
        }
        let mut value = l["value"].clone();
        if !value.is_object()
            || !value["evidence"]
                .as_array()
                .is_some_and(|a| a.iter().all(|e| e.is_object() && e["source"] == "human"))
        {
            return Err("HUMAN_EVIDENCE_REQUIRED");
        }
        for e in value["evidence"].as_array_mut().unwrap() {
            e["source"] = json!("image");
        }
        let parsed = parse_candidate_output(
            json!({"schemaVersion":CANDIDATE_SCHEMA_VERSION,"candidates":[value],"warnings":[]}),
        )
        .map_err(|_| "OUTPUT_SCHEMA_INVALID")?;
        let p = &parsed.candidates[0];
        if !p["amountFen"].is_null() && safe_integer(&p["amountFen"], 1, 999_999_999).is_none() {
            return Err("INVALID_LABEL_AMOUNT");
        }
        if !p["categoryId"].is_null() && !categories.iter().any(|c| c["id"] == p["categoryId"]) {
            return Err("INVALID_LABEL_CATEGORY");
        }
        if !exact(&l["facts"], &FIELDS) {
            return Err("FIELD_FACTS_REQUIRED");
        }
        for field in FIELDS {
            let fact = &l["facts"][field];
            if !exact(fact, &["status", "reason", "basisRef"])
                || !one(&fact["status"], &["known", "unknown", "assisted"])
                || !valid_text(&fact["reason"], 500)
                || !nullable(&fact["basisRef"], |x| valid_text(x, 100))
                || (fact["status"] == "unknown") != p[field].is_null()
                || fact["status"] == "assisted" && fact["basisRef"].is_null()
            {
                return Err("UNKNOWN_FACT_INCONSISTENT");
            }
            if fact["status"] != "unknown"
                && !rows(&p["evidence"]).iter().any(|e| e["field"] == field)
            {
                return Err("LABEL_EVIDENCE_MISSING");
            }
        }
        let missing = rows(&p["missingFields"]);
        if missing.len() != FIELDS.iter().filter(|f| p[**f].is_null()).count()
            || FIELDS
                .iter()
                .any(|&f| p[f].is_null() != missing.iter().any(|m| m == f))
        {
            return Err("LABEL_MISSING_MISMATCH");
        }
        if !p["transactionKind"].is_null()
            && p["transactionKind"] != "expense"
            && !rows(&p["warnings"])
                .iter()
                .any(|w| w["code"] == "NON_EXPENSE")
        {
            return Err("NON_EXPENSE_WARNING_REQUIRED");
        }
    }
    for (i, label) in labels.iter().enumerate() {
        let p = &label["value"];
        if !text(&p["groupKey"]).is_empty()
            && p["transactionKind"] == "expense"
            && p["amountBasis"] == "paid_total"
            && labels.iter().enumerate().any(|(j, o)| {
                i != j
                    && o["value"]["transactionKind"] == "expense"
                    && o["value"]["groupKey"] == p["groupKey"]
            })
        {
            return Err("TOTAL_DETAIL_CONFLICT");
        }
    }
    Ok(())
}
