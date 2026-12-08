use crate::envelope::{AppError, ChannelRule};
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

pub(super) const MAX_VERSION: i64 = 2_147_483_647;
pub(super) const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
pub(super) const TRANSACTION_KEYS: &[&str] = &[
    "amountFen",
    "occurredDate",
    "occurredTime",
    "timePrecision",
    "name",
    "categoryId",
    "merchant",
    "note",
];
const VERSIONED: &[&str] = &["id", "expectedVersion"];
const PATCHED: &[&str] = &["id", "expectedVersion", "patch"];
const CATEGORY_PATCH: &[&str] = &["name", "iconKey", "sortOrder", "enabled"];
const FILTER: &[&str] = &[
    "dateStart",
    "dateEnd",
    "categoryIds",
    "nameQuery",
    "deleted",
];
const PAGE: &[&str] = &["limit", "cursor"];

pub(crate) fn channel_rule(channel: &str) -> Option<ChannelRule> {
    let (required_keys, optional_keys, require_mutation_id): (&[&str], &[&str], bool) =
        match channel {
            "ledger.ensureDefault" => (&[], &[], true),
            "category.list" => (&[], &["includeDisabled"], false),
            "category.create" => (&["name", "iconKey"], &["sortOrder"], true),
            "category.update" | "transaction.update" => (PATCHED, &[], true),
            "category.disable" | "transaction.softDelete" | "transaction.restore" => {
                (VERSIONED, &[], true)
            }
            "transaction.create" => (TRANSACTION_KEYS, &[], true),
            "transaction.list" => (&[], &["filter", "page"], false),
            _ => return None,
        };
    Some(ChannelRule {
        allow_null_epoch: channel == "ledger.ensureDefault",
        require_mutation_id,
        required_keys,
        optional_keys,
    })
}

pub(super) fn integer(value: &Value, min: i64, max: i64) -> Option<i64> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && n >= min as f64 && n <= max as f64).then_some(n as i64)
}

pub(super) fn id_like(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

#[derive(Default)]
struct Issues(Vec<(String, &'static str)>);

impl Issues {
    fn add(&mut self, path: impl Into<String>, code: &'static str) {
        self.0.push((path.into(), code));
    }

    fn object<'a>(
        &mut self,
        value: &'a Value,
        path: &str,
        keys: &[&str],
    ) -> Option<&'a Map<String, Value>> {
        let Some(object) = value.as_object() else {
            self.add(path, "EXPECTED_OBJECT");
            return None;
        };
        for key in object.keys() {
            if !keys.contains(&key.as_str()) {
                self.add(path, "UNKNOWN_KEY");
            }
        }
        Some(object)
    }

    fn string(&mut self, value: &Value, path: &str, max: usize, nullable: bool) {
        match value.as_str() {
            Some(s) if s.encode_utf16().count() > max => self.add(path, "STRING_TOO_LONG"),
            Some(_) => {}
            None if nullable && value.is_null() => {}
            None => self.add(path, "EXPECTED_STRING"),
        }
    }

    fn versioned(&mut self, input: &Map<String, Value>) {
        if !input["id"].as_str().is_some_and(id_like) {
            self.add("payload.id", "EXPECTED_ID");
        }
        if integer(&input["expectedVersion"], 1, MAX_VERSION).is_none() {
            self.add("payload.expectedVersion", "EXPECTED_VERSION");
        }
    }

    fn category(&mut self, input: &Map<String, Value>, path: &str) {
        for (key, max) in [("name", 20), ("iconKey", 64)] {
            if let Some(value) = input.get(key) {
                self.string(value, &format!("{path}.{key}"), max, false);
            }
        }
        if input
            .get("sortOrder")
            .is_some_and(|n| integer(n, 0, 999_999).is_none())
        {
            self.add(format!("{path}.sortOrder"), "EXPECTED_SORT_ORDER");
        }
        if input.get("enabled").is_some_and(|value| value != true) {
            self.add(format!("{path}.enabled"), "USE_DISABLE_OPERATION");
        }
    }

    fn transaction(&mut self, input: &Map<String, Value>, path: &str) {
        for key in TRANSACTION_KEYS {
            let Some(value) = input.get(*key) else {
                continue;
            };
            let path = format!("{path}.{key}");
            match *key {
                "amountFen" if !value.is_number() => self.add(path, "EXPECTED_NUMBER"),
                "occurredDate" => self.string(value, &path, 10, false),
                "occurredTime" => self.string(value, &path, 5, true),
                "timePrecision" if !matches!(value.as_str(), Some("date" | "minute")) => {
                    self.add(path, "EXPECTED_DATE_OR_MINUTE");
                }
                "name" => self.string(value, &path, 100, false),
                "categoryId" if !value.as_str().is_some_and(id_like) => {
                    self.add(path, "EXPECTED_ID")
                }
                "merchant" => self.string(value, &path, 100, true),
                "note" => self.string(value, &path, 500, true),
                _ => {}
            }
        }
    }

    fn list(&mut self, input: &Map<String, Value>) {
        if let Some(filter) = input
            .get("filter")
            .and_then(|v| self.object(v, "payload.filter", FILTER))
        {
            for (key, max) in [("dateStart", 10), ("dateEnd", 10), ("nameQuery", 100)] {
                if let Some(value) = filter.get(key) {
                    self.string(value, &format!("payload.filter.{key}"), max, true);
                }
            }
            if filter
                .get("deleted")
                .is_some_and(|v| !matches!(v.as_str(), Some("active" | "deleted" | "all")))
            {
                self.add("payload.filter.deleted", "EXPECTED_ACTIVE_DELETED_ALL");
            }
            if let Some(ids) = filter.get("categoryIds") {
                if let Some(ids) = ids.as_array() {
                    if ids.len() > 500 {
                        self.add("payload.filter.categoryIds", "ARRAY_TOO_LONG");
                    }
                    for (index, id) in ids.iter().enumerate() {
                        if !id.as_str().is_some_and(id_like) {
                            self.add(format!("payload.filter.categoryIds.{index}"), "EXPECTED_ID");
                        }
                    }
                } else {
                    self.add("payload.filter.categoryIds", "EXPECTED_ARRAY");
                }
            }
        }
        if let Some(page) = input
            .get("page")
            .and_then(|v| self.object(v, "payload.page", PAGE))
        {
            if page
                .get("limit")
                .is_some_and(|v| integer(v, 1, 100).is_none())
            {
                self.add("payload.page.limit", "EXPECTED_LIMIT");
            }
            if let Some(cursor) = page.get("cursor") {
                self.string(cursor, "payload.page.cursor", 2048, true);
            }
        }
    }

    fn finish(self) -> Result<(), AppError> {
        if self.0.is_empty() {
            return Ok(());
        }
        let structural = self.0.iter().any(|(path, code)| {
            path == "payload.page.cursor"
                || matches!(*code, "EXPECTED_OBJECT" | "UNKNOWN_KEY" | "EXPECTED_ARRAY")
        });
        let error = AppError::new(if structural {
            "PAYLOAD_INVALID"
        } else {
            "FIELD_INVALID"
        });
        Err(self
            .0
            .into_iter()
            .take(20)
            .fold(error, |error, (path, code)| error.with_field(&path, code)))
    }
}

pub(crate) fn validate_payload(channel: &str, input: &Map<String, Value>) -> Result<(), AppError> {
    let mut issues = Issues::default();
    match channel {
        "category.list" => {
            if input
                .get("includeDisabled")
                .is_some_and(|v| !v.is_boolean())
            {
                issues.add("payload.includeDisabled", "EXPECTED_BOOLEAN");
            }
        }
        "category.create" => issues.category(input, "payload"),
        "category.update" | "transaction.update" => {
            issues.versioned(input);
            let category = channel == "category.update";
            let keys = if category {
                CATEGORY_PATCH
            } else {
                TRANSACTION_KEYS
            };
            if let Some(patch) = issues.object(&input["patch"], "payload.patch", keys) {
                if patch.is_empty() {
                    issues.add("payload.patch", "PATCH_EMPTY");
                }
                if category {
                    issues.category(patch, "payload.patch");
                } else {
                    issues.transaction(patch, "payload.patch");
                }
            }
        }
        "category.disable" | "transaction.softDelete" | "transaction.restore" => {
            issues.versioned(input)
        }
        "transaction.create" => issues.transaction(input, "payload"),
        "transaction.list" => issues.list(input),
        _ => {}
    }
    issues.finish()
}

pub(super) fn normalize_text(raw: &str) -> String {
    // ECMAScript trim uses WhiteSpace and LineTerminator, including BOM and excluding NEL.
    raw.nfc()
        .collect::<String>()
        .trim_matches(|c| {
            matches!(c,
        '\u{0009}'..='\u{000d}' | '\u{0020}' | '\u{00a0}' | '\u{1680}' |
        '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' |
        '\u{205f}' | '\u{3000}' | '\u{feff}')
        })
        .to_owned()
}

pub(super) fn normalize_name_key(raw: &str) -> String {
    normalize_text(raw).to_ascii_lowercase()
}

pub(super) fn text(
    raw: &Value,
    max: usize,
    optional: bool,
    note: bool,
) -> Result<Option<String>, &'static str> {
    if optional && raw.is_null() {
        return Ok(None);
    }
    let value = normalize_text(raw.as_str().ok_or("TEXT_TYPE")?);
    if value.is_empty() {
        return if optional {
            Ok(None)
        } else {
            Err("TEXT_EMPTY")
        };
    }
    if value
        .chars()
        .any(|c| c.is_control() && !(note && matches!(c, '\t' | '\n')))
    {
        return Err("TEXT_CONTROL");
    }
    if value.chars().count() > max {
        return Err("TEXT_TOO_LONG");
    }
    Ok(Some(value))
}

pub(super) fn field_invalid(path: &str, code: &str) -> AppError {
    AppError::new("FIELD_INVALID").with_field(path, code)
}

fn digits(bytes: &[u8]) -> Option<u32> {
    bytes.iter().try_fold(0, |n, b| {
        b.is_ascii_digit().then(|| n * 10 + u32::from(*b - b'0'))
    })
}

pub(super) fn transaction_date(date: &str) -> bool {
    let [a, b, c, d, b'-', e, f, b'-', g, h] = *date.as_bytes() else {
        return false;
    };
    let (Some(year), Some(month), Some(day)) =
        (digits(&[a, b, c, d]), digits(&[e, f]), digits(&[g, h]))
    else {
        return false;
    };
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    };
    (1900..=9998).contains(&year) && (1..=days).contains(&day)
}

pub(super) fn valid_time(time: &str) -> bool {
    let [a, b, b':', c, d] = *time.as_bytes() else {
        return false;
    };
    digits(&[a, b]).is_some_and(|h| h <= 23) && digits(&[c, d]).is_some_and(|m| m <= 59)
}

pub(super) fn precision_consistent(precision: &str, time: Option<&str>) -> bool {
    match precision {
        "date" => time.is_none(),
        "minute" => time.is_some_and(valid_time),
        _ => false,
    }
}
