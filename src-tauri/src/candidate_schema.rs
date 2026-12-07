use crate::envelope::{safe_integer, FieldIssue, CANDIDATE_SCHEMA_VERSION, MAX_SAFE_INTEGER};
use serde::Serialize;
use serde_json::{json, Map, Value};

const CORE: [&str; 4] = ["amountFen", "occurredDate", "name", "categoryId"];
const EVIDENCE_FIELDS: &[&str] = &[
    "amountFen",
    "occurredDate",
    "occurredTime",
    "name",
    "merchant",
    "categoryId",
    "transactionKind",
    "amountBasis",
    "lineItems",
];
const WARNING_CODES: &[&str] = &[
    "AMOUNT_AMBIGUOUS",
    "DATE_UNCERTAIN",
    "NAME_UNKNOWN",
    "CATEGORY_UNKNOWN",
    "NON_EXPENSE",
    "TOTAL_DETAIL_AMBIGUOUS",
    "BLURRY",
    "INSTRUCTION_IN_IMAGE",
    "OTHER",
];
const PROPOSAL_KEYS: &[&str] = &[
    "amountFen",
    "occurredDate",
    "occurredTime",
    "timePrecision",
    "name",
    "merchant",
    "categoryId",
    "transactionKind",
    "amountBasis",
    "groupKey",
    "lineItems",
    "evidence",
    "missingFields",
    "warnings",
    "confidence",
];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CandidateOutput {
    pub schema_version: &'static str,
    pub candidates: Vec<Value>,
    pub warnings: Vec<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NormalizedCandidate {
    pub ordinal: usize,
    pub proposal: Value,
    pub current: Value,
    pub missing_fields: Vec<&'static str>,
    pub warnings: Vec<Value>,
    pub blocking: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NormalizedOutput {
    pub schema_version: &'static str,
    pub candidates: Vec<NormalizedCandidate>,
    pub warnings: Vec<Value>,
}

#[derive(Default)]
struct Validator(Vec<FieldIssue>);

impl Validator {
    fn issue(&mut self, path: impl Into<String>, code: &str) {
        self.0.push(FieldIssue {
            path: path.into(),
            code: code.into(),
        });
    }

    fn object<'a>(
        &mut self,
        value: &'a Value,
        path: &str,
        keys: &[&str],
    ) -> Option<&'a Map<String, Value>> {
        let Some(object) = value.as_object() else {
            self.issue(path, "EXPECTED_OBJECT");
            return None;
        };
        for key in object.keys().filter(|key| !keys.contains(&key.as_str())) {
            self.issue(format!("{path}.{key}"), "UNKNOWN_KEY");
        }
        for key in keys.iter().filter(|key| !object.contains_key(**key)) {
            self.issue(format!("{path}.{key}"), "MISSING_KEY");
        }
        Some(object)
    }

    fn field(
        &mut self,
        object: &Map<String, Value>,
        path: &str,
        key: &str,
        nullable: bool,
        test: impl FnOnce(&Value) -> bool,
        code: &str,
    ) {
        if !object
            .get(key)
            .is_some_and(|v| (nullable && v.is_null()) || test(v))
        {
            self.issue(format!("{path}.{key}"), code);
        }
    }

    fn text(&mut self, object: &Map<String, Value>, path: &str, key: &str, max: usize) -> bool {
        let code = match object.get(key) {
            Some(Value::Null) => return false,
            Some(v @ Value::String(_)) if bounded_text(v, max) => return true,
            Some(Value::String(_)) => "TEXT_LENGTH",
            _ => "EXPECTED_STRING_OR_NULL",
        };
        self.issue(format!("{path}.{key}"), code);
        false
    }

    fn array(
        &mut self,
        object: &Map<String, Value>,
        path: &str,
        key: &str,
        max: usize,
        code: &str,
        mut item: impl FnMut(&mut Self, &Value, &str),
    ) {
        let field = format!("{path}.{key}");
        if let Some(items) = object
            .get(key)
            .and_then(Value::as_array)
            .filter(|items| items.len() <= max)
        {
            for (index, value) in items.iter().enumerate() {
                item(self, value, &format!("{field}[{index}]"));
            }
        } else {
            self.issue(field, code);
        }
    }

    fn warning(&mut self, value: &Value, path: &str) {
        let Some(v) = self.object(value, path, &["code", "message", "field"]) else {
            return;
        };
        if !v.get("code").is_some_and(|v| in_enum(v, WARNING_CODES)) {
            self.issue(format!("{path}.code"), "UNKNOWN_CODE");
            return;
        }
        self.field(
            v,
            path,
            "message",
            false,
            |v| bounded_text(v, 500),
            "TEXT_LENGTH",
        );
        self.field(
            v,
            path,
            "field",
            true,
            |v| in_enum(v, EVIDENCE_FIELDS),
            "UNKNOWN_FIELD",
        );
    }

    fn evidence(&mut self, value: &Value, path: &str) {
        let Some(v) = self.object(value, path, &["field", "text", "region", "source"]) else {
            return;
        };
        self.field(
            v,
            path,
            "field",
            false,
            |v| in_enum(v, EVIDENCE_FIELDS),
            "UNKNOWN_FIELD",
        );
        let text = self.text(v, path, "text", 500);
        let region = self.region(v.get("region"), &format!("{path}.region"));
        if !text && !region {
            self.issue(path, "EVIDENCE_EMPTY");
        }
        self.field(v, path, "source", false, |v| v == "image", "EXPECTED_IMAGE");
    }

    fn region(&mut self, value: Option<&Value>, path: &str) -> bool {
        if value.is_some_and(Value::is_null) {
            return false;
        }
        let Some(raw) = value.filter(|v| v.is_object()) else {
            self.issue(path, "EXPECTED_OBJECT_OR_NULL");
            return false;
        };
        let keys = ["x", "y", "width", "height"];
        let v = self.object(raw, path, &keys).expect("checked object");
        let [Some(x), Some(y), Some(w), Some(h)] =
            keys.map(|key| v.get(key).and_then(Value::as_f64).filter(|n| n.is_finite()))
        else {
            self.issue(path, "REGION_NUMBER");
            return false;
        };
        let valid = x >= 0.0 && y >= 0.0 && w > 0.0 && h > 0.0 && x + w <= 1.0 && y + h <= 1.0;
        if !valid {
            self.issue(path, "REGION_RANGE");
        }
        valid
    }

    fn amount(&mut self, v: &Map<String, Value>, path: &str) {
        self.field(
            v,
            path,
            "amountFen",
            true,
            |v| safe_integer(v, -MAX_SAFE_INTEGER, MAX_SAFE_INTEGER).is_some(),
            "EXPECTED_SAFE_INTEGER_OR_NULL",
        );
    }

    fn line_item(&mut self, value: &Value, path: &str) {
        let Some(v) = self.object(value, path, &["name", "amountFen", "evidenceIndexes"]) else {
            return;
        };
        self.text(v, path, "name", 100);
        self.amount(v, path);
        self.field(
            v,
            path,
            "evidenceIndexes",
            false,
            |v| {
                v.as_array().is_some_and(|a| {
                    a.iter()
                        .all(|n| safe_integer(n, 0, MAX_SAFE_INTEGER).is_some())
                })
            },
            "EXPECTED_INDEX_ARRAY",
        );
    }

    fn proposal(&mut self, value: &Value, path: &str) {
        let Some(v) = self.object(value, path, PROPOSAL_KEYS) else {
            return;
        };
        self.amount(v, path);
        let date = v
            .get("occurredDate")
            .and_then(Value::as_str)
            .is_some_and(calendar_date);
        let time = v
            .get("occurredTime")
            .and_then(Value::as_str)
            .is_some_and(clock_time);
        if !date && !v.get("occurredDate").is_some_and(Value::is_null) {
            self.issue(format!("{path}.occurredDate"), "INVALID_DATE");
        }
        if !time && !v.get("occurredTime").is_some_and(Value::is_null) {
            self.issue(format!("{path}.occurredTime"), "INVALID_TIME");
        }
        let code = match v.get("timePrecision").and_then(Value::as_str) {
            Some("unknown") if date || time => Some("UNKNOWN_WITH_VALUES"),
            Some("date") if !date || time => Some("DATE_INCONSISTENT"),
            Some("minute") if !date || !time => Some("MINUTE_INCONSISTENT"),
            Some("unknown" | "date" | "minute") => None,
            _ => {
                self.issue(format!("{path}.timePrecision"), "UNKNOWN_PRECISION");
                return;
            }
        };
        if let Some(code) = code {
            self.issue(format!("{path}.timePrecision"), code);
        }
        for (key, max) in [("name", 100), ("merchant", 100), ("categoryId", 64)] {
            self.text(v, path, key, max);
        }
        self.field(
            v,
            path,
            "transactionKind",
            true,
            |v| {
                in_enum(
                    v,
                    &[
                        "expense", "refund", "transfer", "income", "failed", "closed",
                    ],
                )
            },
            "UNKNOWN_KIND",
        );
        self.field(
            v,
            path,
            "amountBasis",
            true,
            |v| in_enum(v, &["paid_total", "line_payment"]),
            "UNKNOWN_BASIS",
        );
        self.field(
            v,
            path,
            "groupKey",
            true,
            |v| {
                v.as_str().is_some_and(|s| {
                    (1..=64).contains(&s.len()) && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
                })
            },
            "INVALID_GROUP_KEY",
        );
        self.array(
            v,
            path,
            "lineItems",
            100,
            "EXPECTED_ARRAY_MAX_100",
            Self::line_item,
        );
        self.array(
            v,
            path,
            "evidence",
            50,
            "EXPECTED_ARRAY_MAX_50",
            Self::evidence,
        );
        self.array(
            v,
            path,
            "missingFields",
            usize::MAX,
            "EXPECTED_ARRAY",
            |this, value, _| {
                if !in_enum(value, &CORE) {
                    this.issue(format!("{path}.missingFields"), "UNKNOWN_FIELD");
                }
            },
        );
        self.array(
            v,
            path,
            "warnings",
            20,
            "EXPECTED_ARRAY_MAX_20",
            Self::warning,
        );
        self.field(
            v,
            path,
            "confidence",
            true,
            |v| v.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)),
            "INVALID_CONFIDENCE",
        );
    }
}

fn in_enum(value: &Value, allowed: &[&str]) -> bool {
    value.as_str().is_some_and(|s| allowed.contains(&s))
}

fn bounded_text(value: &Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|s| (1..=max).contains(&s.chars().count()))
}

pub(crate) fn calendar_date(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 10
        || b[4] != b'-'
        || b[7] != b'-'
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 4 | 7) || c.is_ascii_digit())
    {
        return false;
    }
    let year: u32 = value[..4].parse().unwrap();
    let month: u32 = value[5..7].parse().unwrap();
    let day: u32 = value[8..].parse().unwrap();
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    };
    (1900..=9998).contains(&year) && (1..=days).contains(&day)
}

fn clock_time(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && b[0..2].iter().all(u8::is_ascii_digit)
        && (b[0] < b'2' || (b[0] == b'2' && b[1] <= b'3'))
        && matches!(b[3], b'0'..=b'5')
        && b[4].is_ascii_digit()
}

pub(crate) fn parse_candidate_output(raw: Value) -> Result<CandidateOutput, Vec<FieldIssue>> {
    let mut validator = Validator::default();
    let Some(root) = validator.object(&raw, "root", &["schemaVersion", "candidates", "warnings"])
    else {
        return Err(validator.0);
    };
    validator.field(
        root,
        "root",
        "schemaVersion",
        false,
        |v| v == CANDIDATE_SCHEMA_VERSION,
        "UNSUPPORTED_SCHEMA",
    );
    validator.array(
        root,
        "root",
        "candidates",
        100,
        "EXPECTED_ARRAY_MAX_100",
        Validator::proposal,
    );
    validator.array(
        root,
        "root",
        "warnings",
        20,
        "EXPECTED_ARRAY_MAX_20",
        Validator::warning,
    );
    if !validator.0.is_empty() {
        return Err(validator.0);
    }
    let mut candidates = root["candidates"].as_array().unwrap().clone();
    for proposal in &mut candidates {
        // JSON numbers have one numeric type on the Electron side.
        if let Some(amount) =
            safe_integer(&proposal["amountFen"], -MAX_SAFE_INTEGER, MAX_SAFE_INTEGER)
        {
            proposal["amountFen"] = json!(amount);
        }
        let mut seen = Vec::new();
        proposal["missingFields"]
            .as_array_mut()
            .unwrap()
            .retain(|v| {
                if seen.contains(v) {
                    return false;
                }
                seen.push(v.clone());
                true
            });
    }
    Ok(CandidateOutput {
        schema_version: CANDIDATE_SCHEMA_VERSION,
        candidates,
        warnings: root["warnings"].as_array().unwrap().clone(),
    })
}

pub(crate) fn evidence_covers(
    proposal: &Value,
    field: &str,
    matches: impl Fn(&str) -> bool,
) -> bool {
    proposal["evidence"].as_array().unwrap().iter().any(|v| {
        v["field"] == field
            && v["text"].as_str().is_some_and(|text| {
                !text
                    .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
                    .is_empty()
                    && matches(text)
            })
    })
}

pub(crate) fn has_time_evidence(proposal: &Value) -> bool {
    let Some(time) = proposal["occurredTime"].as_str() else {
        return false;
    };
    let (hour, minute) = time.split_once(':').unwrap();
    let short_hour = hour.strip_prefix('0').unwrap_or(hour);
    let matches = |text: &str| {
        for (at, _) in text.char_indices() {
            if text[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_digit() || matches!(c, ':' | '：'))
            {
                continue;
            }
            let Some(suffix) = text[at..]
                .strip_prefix(hour)
                .or_else(|| text[at..].strip_prefix(short_hour))
            else {
                continue;
            };
            for (separator, unit) in [(':', false), ('：', false), ('时', true), ('点', true)] {
                if let Some(rest) = suffix
                    .strip_prefix(separator)
                    .and_then(|s| s.strip_prefix(minute))
                {
                    let rest = if unit {
                        rest.strip_prefix('分')
                    } else {
                        Some(rest)
                    };
                    if rest.is_some_and(|s| !s.as_bytes().first().is_some_and(u8::is_ascii_digit)) {
                        return true;
                    }
                }
            }
        }
        false
    };
    evidence_covers(proposal, "occurredTime", matches)
        || evidence_covers(proposal, "occurredDate", matches)
}

pub(crate) fn normalize_candidate_output(output: CandidateOutput) -> NormalizedOutput {
    let candidates = output.candidates.into_iter().enumerate().map(|(ordinal, proposal)| {
        let missing_fields: Vec<_> = CORE.into_iter().filter(|field| proposal[*field].is_null()).collect();
        let mut warnings = proposal["warnings"].as_array().unwrap().clone();
        let model_missing = proposal["missingFields"].as_array().unwrap();
        if model_missing.len() != missing_fields.len()
            || !missing_fields.iter().all(|field| model_missing.iter().any(|v| v == *field)) {
            warnings.push(json!({"code":"MODEL_MISSING_MISMATCH","message":"模型自报缺失字段与实际值不一致，已按实际值重新计算。","field":null}));
        }
        for field in CORE {
            if !proposal[field].is_null() && !evidence_covers(&proposal, field, |_| true) {
                warnings.push(json!({"code":"EVIDENCE_MISSING","message":format!("字段 {field} 缺少来源证据。"),"field":field}));
            }
        }
        if (proposal["timePrecision"] == "minute" || !proposal["occurredTime"].is_null()) && !has_time_evidence(&proposal) {
            warnings.push(json!({"code":"EVIDENCE_MISSING","message":"消费时间缺少对应的时分证据。","field":"occurredTime"}));
        }
        let blocking = !missing_fields.is_empty() || proposal["transactionKind"] != "expense"
            || warnings.iter().any(|v| matches!(v["code"].as_str(), Some("NON_EXPENSE" | "TOTAL_DETAIL_AMBIGUOUS" | "EVIDENCE_MISSING")));
        NormalizedCandidate { ordinal, current: proposal.clone(), proposal, missing_fields, warnings, blocking }
    }).collect();
    NormalizedOutput {
        schema_version: output.schema_version,
        candidates,
        warnings: output.warnings,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn fixture_candidate() -> Value {
        let evidence = [
            ("amountFen", "37.42"),
            ("occurredDate", "2026-08-19"),
            ("name", "燕麦饼干"),
            ("categoryId", "燕麦饼干"),
        ]
        .map(|(field, text)| json!({"field":field,"text":text,"region":null,"source":"image"}));
        json!({
            "schemaVersion":"bk-candidate.v1","warnings":[],
            "candidates":[{
                "amountFen":3742,"occurredDate":"2026-08-19","occurredTime":null,"timePrecision":"date",
                "name":"燕麦饼干","merchant":null,"categoryId":"cat_food","transactionKind":"expense",
                "amountBasis":"paid_total","groupKey":null,"lineItems":[],"missingFields":[],"warnings":[],"confidence":null,
                "evidence":evidence
            }]
        })
    }

    #[test]
    fn validates_enums_calendar_and_numeric_bounds() {
        for (field, value, code) in [
            ("amountFen", json!(1.5), "EXPECTED_SAFE_INTEGER_OR_NULL"),
            ("occurredDate", json!("2026-02-29"), "INVALID_DATE"),
            ("timePrecision", json!("day"), "UNKNOWN_PRECISION"),
            ("transactionKind", json!("payment"), "UNKNOWN_KIND"),
            ("amountBasis", json!("paid"), "UNKNOWN_BASIS"),
            ("groupKey", json!("two words"), "INVALID_GROUP_KEY"),
            ("missingFields", json!(["merchant"]), "UNKNOWN_FIELD"),
            ("confidence", json!(1.01), "INVALID_CONFIDENCE"),
        ] {
            let mut input = fixture_candidate();
            input["candidates"][0][field] = value;
            assert!(
                parse_candidate_output(input)
                    .unwrap_err()
                    .iter()
                    .any(|issue| issue.code == code),
                "{field}"
            );
        }
        let mut input = fixture_candidate();
        input["candidates"][0]["evidence"][0]["region"] =
            json!({"x":0.75,"y":0,"width":0.5,"height":1});
        assert!(parse_candidate_output(input)
            .unwrap_err()
            .iter()
            .any(|issue| issue.code == "REGION_RANGE"));
    }

    #[test]
    fn normalizes_model_missing_fields_and_requires_minute_evidence() {
        let mut input = fixture_candidate();
        input["candidates"][0]["occurredTime"] = json!("00:34");
        input["candidates"][0]["timePrecision"] = json!("minute");
        input["candidates"][0]["missingFields"] = json!(["name", "name"]);
        let out = normalize_candidate_output(parse_candidate_output(input.clone()).unwrap());
        assert!(out.candidates[0].blocking);
        assert!(out.candidates[0].missing_fields.is_empty());
        assert_eq!(
            out.candidates[0].warnings[0]["code"],
            "MODEL_MISSING_MISMATCH"
        );
        assert_eq!(out.candidates[0].warnings[1]["field"], "occurredTime");
        input["candidates"][0]["evidence"][1]["text"] = json!("2026-08-19 0时34分");
        assert!(
            !normalize_candidate_output(parse_candidate_output(input).unwrap()).candidates[0]
                .blocking
        );
    }
}
