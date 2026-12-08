use super::{count, hash_payload, rows, same_value, text, unique};
use crate::ledger::store::review_name_key;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) fn possible(p: &Value) -> bool {
    p["transactionKind"].is_null() || p["transactionKind"] == "expense"
}

fn possible_duplicate(p: &Value, q: &Value) -> bool {
    !p["amountFen"].is_null()
        && !p["occurredDate"].is_null()
        && same_value(&p["amountFen"], &q["amountFen"])
        && p["occurredDate"] == q["occurredDate"]
        && ["name", "merchant"].into_iter().any(|k| {
            let (a, b) = (text(&p[k]), text(&q[k]));
            !a.is_empty() && !b.is_empty() && review_name_key(a) == review_name_key(b)
        })
}

pub(super) fn duplicate_hints(
    version: &Value,
    results: &[Value],
) -> Result<Vec<Value>, &'static str> {
    let samples: HashMap<_, _> = rows(&version["samples"])
        .iter()
        .map(|s| (text(&s["id"]), s))
        .collect();
    let objects: Vec<_> = results
        .iter()
        .filter(|r| r["status"] == "completed")
        .flat_map(|r| {
            let s = samples[text(&r["sampleId"])];
            rows(&r["predictions"])
                .iter()
                .enumerate()
                .filter(|(_, p)| possible(p))
                .map(move |(ordinal, p)| (s, ordinal, p))
        })
        .collect();
    if objects.len() > 1000 {
        return Err("DUPLICATE_OUTPUT_TOO_LARGE");
    }
    let mut hints = Vec::new();
    for (i, (a, ai, p)) in objects.iter().enumerate() {
        for (b, bi, q) in &objects[i + 1..] {
            if a["id"] != b["id"]
                && (a["preparedHash"] == b["preparedHash"]
                    || a["originalHash"] == b["originalHash"]
                    || possible_duplicate(p, q))
            {
                hints.push(json!({"leftSample":a["id"],"leftOrdinal":ai,"rightSample":b["id"],"rightOrdinal":bi}));
            }
        }
    }
    Ok(hints)
}

pub(super) fn map_hints(hints: &[Value], alignment: &[Value], pool: &[Value]) -> Vec<String> {
    let labels: HashMap<_, _> = alignment
        .iter()
        .map(|a| {
            (
                (text(&a["sampleId"]), count(&a["predictionOrdinal"])),
                text(&a["labelId"]),
            )
        })
        .collect();
    let mut pairs = HashMap::new();
    for p in pool {
        let l = (text(&p["leftSample"]), text(&p["leftLabel"]));
        let r = (text(&p["rightSample"]), text(&p["rightLabel"]));
        pairs.insert((l.min(r), l.max(r)), text(&p["id"]));
    }
    unique(hints.iter().map(|h| {
        let find = |s: &str, o: &str| {
            let id = text(&h[s]);
            labels.get(&(id, count(&h[o]))).map(|&label| (id, label))
        };
        if let (Some(l), Some(r)) = (
            find("leftSample", "leftOrdinal"),
            find("rightSample", "rightOrdinal"),
        ) {
            if let Some(id) = pairs.get(&(l.min(r), l.max(r))) {
                return (*id).to_owned();
            }
        }
        format!("outside:{}", hash_payload(h))
    }))
}
