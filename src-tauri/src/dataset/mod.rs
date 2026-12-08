mod artifacts;
mod duplicates;
mod metrics;
mod provider;
mod split;
mod store;
mod validation;
mod worker;

#[cfg(test)]
pub(crate) mod tests;

pub(crate) use store::Dataset;
pub(crate) use validation::{artifact_id, valid_command, valid_read};

use crate::{envelope::AppError, ledger::store::hash_payload};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const SCHEMA: &str = "bk-dataset.v1";
const NOTICE: &str = "dataset-notice.v1";
const FIELDS: [&str; 4] = ["amountFen", "occurredDate", "name", "categoryId"];

type Result<T> = std::result::Result<T, AppError>;

fn reason(code: &'static str, why: &'static str) -> AppError {
    AppError::new(code).with_details(json!({"reason":why}))
}

fn invalid(why: &'static str) -> AppError {
    reason("DATASET_INVALID", why)
}

fn bytes_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn count(value: &Value) -> usize {
    value.as_f64().unwrap_or_default() as usize
}

fn same_value(left: &Value, right: &Value) -> bool {
    match (left.as_f64(), right.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => left == right,
    }
}

fn select(value: &Value, keys: &[&str]) -> Value {
    Value::Object(
        keys.iter()
            .map(|key| ((*key).into(), value[*key].clone()))
            .collect(),
    )
}

fn omit(value: &Value, keys: &[&str]) -> Value {
    let mut safe = value.clone();
    for key in keys {
        safe.as_object_mut().expect("dataset record").remove(*key);
    }
    safe
}

fn unique<T: Eq + std::hash::Hash + Clone>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|v| seen.insert(v.clone()))
        .collect()
}

fn by_id<'a>(values: &'a [Value], id: &Value) -> Option<&'a Value> {
    values.iter().find(|value| value["id"] == *id)
}

fn relation_keys(sample: &Value) -> impl Iterator<Item = String> + '_ {
    rows(&sample["relations"])
        .iter()
        .map(|v| hash_payload(&json!(["relation", v])))
        .chain(
            rows(&sample["labels"])
                .iter()
                .map(|l| hash_payload(&json!(["transaction", l["transactionId"]]))),
        )
}

fn identity_keys(sample: &Value) -> impl Iterator<Item = String> + '_ {
    ["preparedHash", "originalHash"]
        .into_iter()
        .map(|k| hash_payload(&json!(["test-hash", sample[k]])))
        .chain(relation_keys(sample))
}

fn active(run: &Value) -> bool {
    matches!(text(&run["status"]), "queued" | "processing")
}
