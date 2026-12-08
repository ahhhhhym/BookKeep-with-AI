use super::{hash_payload, rows, text};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) type Groups = BTreeMap<String, String>;

fn root<'a>(parents: &HashMap<&'a str, &'a str>, mut id: &'a str) -> &'a str {
    while let Some(&parent) = parents.get(id) {
        id = parent;
    }
    id
}

pub(super) fn group_samples(samples: &[Value]) -> Groups {
    let mut parents = HashMap::new();
    let mut seen = HashMap::new();
    for s in samples {
        let id = text(&s["id"]);
        let keys = [
            ("prepared", text(&s["preparedHash"])),
            ("original", text(&s["originalHash"])),
        ]
        .into_iter()
        .chain(rows(&s["relations"]).iter().map(|r| ("relation", text(r))))
        .chain(
            rows(&s["labels"])
                .iter()
                .map(|l| ("transaction", text(&l["transactionId"]))),
        );
        for key in keys {
            let other = *seen.entry(key).or_insert(id);
            let a = root(&parents, id);
            let b = root(&parents, other);
            if a != b {
                parents.insert(a.max(b), a.min(b));
            }
        }
    }
    samples
        .iter()
        .map(|s| {
            let id = text(&s["id"]);
            (id.to_owned(), root(&parents, id).to_owned())
        })
        .collect()
}

pub(super) fn leakage<'a>(splits: impl IntoIterator<Item = &'a Value>) -> bool {
    let splits: HashSet<_> = splits.into_iter().map(text).collect();
    splits.contains("test") && (splits.contains("train") || splits.contains("dev"))
}

pub(super) fn split_samples(
    samples: &[Value],
    seed: &Value,
    locked: &Value,
) -> Result<(Groups, Value, bool), &'static str> {
    let groups = group_samples(samples);
    let mut components = BTreeMap::<_, Vec<_>>::new();
    for s in samples {
        components
            .entry(groups[text(&s["id"])].as_str())
            .or_default()
            .push(s);
    }
    if components
        .values()
        .any(|ss| leakage(ss.iter().map(|s| &locked[text(&s["id"])])))
    {
        return Err("SPLIT_LEAKAGE");
    }
    let mut splits = json!({});
    let mut exploratory = false;
    let names = ["train", "dev", "test"];
    for kind in ["real", "synthetic"] {
        let n = samples.iter().filter(|s| s["kind"] == kind).count();
        if n == 0 {
            continue;
        }
        let mut groups: Vec<_> = components
            .iter()
            .filter(|(_, ss)| ss.iter().any(|s| s["kind"] == kind))
            .collect();
        if groups
            .iter()
            .any(|(_, ss)| ss.iter().any(|s| s["kind"] != kind))
        {
            return Err("MIXED_KIND_GROUP");
        }
        let small = n < 50 || groups.len() < 10;
        exploratory |= small;
        let n = n as f64;
        let targets = if small {
            [n * 0.7, n * 0.3, 0.0]
        } else {
            [n * 0.7, n * 0.15, n * 0.15]
        };
        groups.sort_by_cached_key(|(id, ss)| {
            (
                std::cmp::Reverse(ss.len()),
                hash_payload(&json!({"seed":seed,"groupId":id})),
            )
        });
        let mut counts = [0usize; 3];
        let mut test_groups = 0;
        let mut assign = |ss: &[&Value], index: usize, counts: &mut [usize; 3]| {
            for s in ss {
                splits[text(&s["id"])] = json!(names[index]);
            }
            counts[index] += ss.len();
            test_groups += usize::from(index == 2);
        };
        let (fixed, rest): (Vec<_>, Vec<_>) = groups
            .into_iter()
            .partition(|(_, ss)| ss.iter().any(|s| locked[text(&s["id"])] == "test"));
        for (_, ss) in fixed {
            assign(ss, 2, &mut counts);
        }
        for (_, ss) in rest {
            let mut best = (f64::INFINITY, 0);
            for index in 0..if small { 2 } else { 3 } {
                let score = (0..3)
                    .map(|i| {
                        ((counts[i] + if i == index { ss.len() } else { 0 }) as f64 - targets[i])
                            .powi(2)
                    })
                    .sum();
                if score < best.0 {
                    best = (score, index);
                }
            }
            assign(ss, best.1, &mut counts);
        }
        exploratory |= counts.contains(&0) || test_groups < 10;
    }
    Ok((groups, splits, exploratory))
}
