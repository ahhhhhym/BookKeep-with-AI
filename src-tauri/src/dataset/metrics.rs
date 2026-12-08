use super::{count, hash_payload, invalid, rows, same_value, text, unique, Result, FIELDS};
use super::{duplicates::possible, validation::whitespace};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use unicode_normalization::UnicodeNormalization;

fn name(s: &str) -> String {
    s.nfc()
        .collect::<String>()
        .split(whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn metric(
    key: &str,
    k: f64,
    n: usize,
    kind: &str,
    scene: &str,
    split: &Value,
    ratio: bool,
) -> Result<Value> {
    if !k.is_finite()
        || k < 0.0
        || n as u64 > 9_007_199_254_740_991
        || ratio && (k.fract() != 0.0 || k > n as f64)
    {
        return Err(invalid("METRIC_COUNTS_INVALID"));
    }
    let p = (n != 0).then(|| k / n as f64);
    let interval = p.filter(|_| ratio).map(|p| {
        let n = n as f64;
        let z: f64 = 1.96;
        let zz = z * z;
        let center = p + zz / (2.0 * n);
        let radius = z * (p * (1.0 - p) / n + zz / (4.0 * n * n)).sqrt();
        [
            ((center - radius) / (1.0 + zz / n)).max(0.0),
            ((center + radius) / (1.0 + zz / n)).min(1.0),
        ]
    });
    Ok(
        json!({"key":key,"numerator":k,"denominator":n,"value":p,"kind":kind,"scene":scene,"split":split,"wilson95":interval}),
    )
}

pub(super) fn pair_pool(v: &Value, samples: &[&Value]) -> Result<Vec<Value>> {
    if samples
        .iter()
        .any(|s| v["splits"].get(text(&s["id"])).is_none())
    {
        return Err(invalid("PAIR_POOL_SCOPE"));
    }
    let objects: Vec<_> = samples
        .iter()
        .flat_map(|s| {
            rows(&s["labels"])
                .iter()
                .filter(|l| l["value"]["transactionKind"] == "expense")
                .map(|l| (*s, l))
        })
        .collect();
    if objects.len() > 1000 {
        return Err(invalid("PAIR_POOL_TOO_LARGE"));
    }
    let mut pairs = Vec::new();
    for (i, (a, al)) in objects.iter().enumerate() {
        for (b, bl) in &objects[i + 1..] {
            if a["id"] == b["id"] {
                continue;
            }
            if pairs.len() == 100000 {
                return Err(invalid("PAIR_POOL_TOO_LARGE"));
            }
            let positive = al["transactionId"] == bl["transactionId"];
            let p = &al["value"];
            let q = &bl["value"];
            let hard = !positive
                && !p["amountFen"].is_null()
                && ["amountFen", "occurredDate", "merchant"]
                    .into_iter()
                    .all(|k| same_value(&p[k], &q[k]));
            pairs.push(json!({"id":hash_payload(&json!([a["id"],al["labelId"],b["id"],bl["labelId"]])),
                "leftSample":a["id"],"leftLabel":al["labelId"],"rightSample":b["id"],"rightLabel":bl["labelId"],
                "positive":positive,"hardNegative":hard}));
        }
    }
    Ok(pairs)
}

#[derive(Default)]
struct Counts(Vec<(String, usize, usize)>);

impl Counts {
    fn add(&mut self, key: impl Into<String>, k: usize, n: usize) {
        let key = key.into();
        if let Some((_, a, b)) = self.0.iter_mut().find(|(s, _, _)| *s == key) {
            *a += k;
            *b += n;
        } else {
            self.0.push((key, k, n));
        }
    }
    fn hit(&mut self, key: impl Into<String>, hit: bool) {
        self.add(key, usize::from(hit), 1);
    }
    fn get(&self, key: &str) -> (usize, usize) {
        self.0
            .iter()
            .find(|(s, _, _)| s == key)
            .map_or((0, 0), |(_, k, n)| (*k, *n))
    }
}

pub(super) fn score(v: &Value, run: &Value) -> Result<Value> {
    let split = &run["split"];
    let samples: Vec<_> = rows(&v["samples"])
        .iter()
        .filter(|s| v["splits"][text(&s["id"])] == *split)
        .collect();
    let results = rows(&run["results"]);
    let indexed: HashMap<_, _> = results.iter().map(|r| (text(&r["sampleId"]), r)).collect();
    let alignment = rows(&run["alignment"]);
    let truth_to_pred: HashMap<_, _> = alignment
        .iter()
        .map(|a| {
            (
                (text(&a["sampleId"]), text(&a["labelId"])),
                count(&a["predictionOrdinal"]),
            )
        })
        .collect();
    let pred_to_truth: HashMap<_, _> = alignment
        .iter()
        .map(|a| {
            (
                (text(&a["sampleId"]), count(&a["predictionOrdinal"])),
                text(&a["labelId"]),
            )
        })
        .collect();
    let matched = |sid: &str, lid: &str| {
        let r = indexed.get(sid)?;
        if r["status"] != "completed" {
            return None;
        }
        rows(&r["predictions"]).get(*truth_to_pred.get(&(sid, lid))?)
    };
    let scenes = unique(std::iter::once("all").chain(samples.iter().flat_map(|s| {
        std::iter::once(text(&s["primaryScene"]))
            .chain(rows(&s["secondaryScenes"]).iter().map(text))
    })));
    let pool = rows(&run["pairPool"]);
    let outputs: HashSet<_> = rows(&run["duplicatePredictions"])
        .iter()
        .map(text)
        .collect();
    let categories = rows(&v["categorySnapshot"]);
    let mut metrics = Vec::new();
    let mut strata = Vec::new();
    let mut confusion = std::collections::BTreeMap::<String, usize>::new();

    for kind in ["real", "synthetic"] {
        for scene in &scenes {
            let scene = *scene;
            let ss: Vec<_> = samples
                .iter()
                .copied()
                .filter(|s| {
                    s["kind"] == kind
                        && (scene == "all"
                            || s["primaryScene"] == scene
                            || rows(&s["secondaryScenes"]).iter().any(|v| v == scene))
                })
                .collect();
            if ss.is_empty() {
                continue;
            }
            let ids: HashSet<_> = ss.iter().map(|s| text(&s["id"])).collect();
            let mut c = Counts::default();
            let mut opportunities = json!({});
            for f in FIELDS {
                opportunities[f] = json!({"known":0,"unknown":0,"assisted":0});
            }
            let (mut tp, mut fp, mut missed, mut nonexpense, mut unknown_status) = (0, 0, 0, 0, 0);
            for s in &ss {
                let sid = text(&s["id"]);
                let r = indexed.get(sid).copied().unwrap_or(&Value::Null);
                let labels = rows(&s["labels"]);
                let ps = if r["status"] == "completed" {
                    rows(&r["predictions"])
                } else {
                    &[]
                };
                for (i, p) in ps.iter().enumerate().filter(|(_, p)| possible(p)) {
                    let label = pred_to_truth.get(&(sid, i)).and_then(|id| {
                        labels.iter().find(|l| {
                            l["labelId"] == *id && l["value"]["transactionKind"] == "expense"
                        })
                    });
                    if label.is_some() {
                        tp += 1;
                    } else {
                        fp += 1;
                    }
                    for f in FIELDS {
                        if rows(&p["missingFields"]).iter().any(|m| m == f) {
                            c.hit(
                                format!("missing_precision_{f}"),
                                label.is_some_and(|l| l["facts"][f]["status"] == "unknown")
                                    && p[f].is_null(),
                            );
                        }
                    }
                }
                for label in labels
                    .iter()
                    .filter(|l| l["value"]["transactionKind"] == "expense")
                {
                    let truth = &label["value"];
                    let p = matched(sid, text(&label["labelId"])).filter(|p| possible(p));
                    missed += usize::from(p.is_none());
                    for (f, key) in FIELDS.into_iter().zip([
                        "amount_exact",
                        "date_exact",
                        "item_acceptable",
                        "category_exact",
                    ]) {
                        let status = text(&label["facts"][f]["status"]);
                        opportunities[f][status] = json!(count(&opportunities[f][status]) + 1);
                        if status == "known" {
                            let correct = p.is_some_and(|p| {
                                if f != "name" || p[f].is_null() || truth[f].is_null() {
                                    return same_value(&p[f], &truth[f]);
                                }
                                let expected = text(&truth[f]);
                                let actual = name(text(&p[f]));
                                name(expected) == actual
                                    || rows(&v["synonyms"][expected])
                                        .iter()
                                        .any(|s| name(text(s)) == actual)
                            });
                            c.hit(key, correct);
                            if f == "occurredDate" {
                                c.hit(
                                    "time_precision_exact",
                                    p.is_some_and(|p| {
                                        [f, "occurredTime", "timePrecision"]
                                            .into_iter()
                                            .all(|j| p[j] == truth[j])
                                    }),
                                );
                            }
                        } else if status == "unknown" {
                            c.hit(
                                format!("missing_recall_{f}"),
                                p.is_some_and(|p| {
                                    p[f].is_null()
                                        && rows(&p["missingFields"]).iter().any(|x| x == f)
                                }),
                            );
                            c.hit(
                                format!("unknown_fill_rate_{f}"),
                                p.is_some_and(|p| !p[f].is_null()),
                            );
                        }
                    }
                    if scene == "all" && label["facts"]["categoryId"]["status"] == "known" {
                        let truth = text(&truth["categoryId"]);
                        let pred =
                            p.map_or("missed", |p| p["categoryId"].as_str().unwrap_or("null"));
                        *confusion
                            .entry(format!("{kind}:{truth}->{pred}"))
                            .or_default() += 1;
                    }
                }
                for l in labels
                    .iter()
                    .filter(|l| l["value"]["transactionKind"] != "expense")
                {
                    let p = matched(sid, text(&l["labelId"]));
                    let status = &l["value"]["transactionKind"];
                    if status.is_null() {
                        unknown_status += 1;
                        c.hit(
                            "unknown_status_warning_recall",
                            p.is_some_and(|p| {
                                p["transactionKind"].is_null() && !rows(&p["warnings"]).is_empty()
                            }),
                        );
                    } else {
                        nonexpense += 1;
                        let hit = p.is_some_and(|p| {
                            p["transactionKind"] == *status
                                && rows(&p["warnings"])
                                    .iter()
                                    .any(|w| w["code"] == "NON_EXPENSE")
                        });
                        c.hit("non_expense_recall", hit);
                        c.hit(format!("non_expense_recall_{}", text(status)), hit);
                        c.hit("non_expense_as_expense_rate", p.is_some_and(possible));
                    }
                }
                if labels.is_empty() {
                    c.hit("empty_image_fp_rate", ps.iter().any(possible));
                    c.hit("empty_completion_rate", r["status"] == "completed");
                }
                for (status, key) in [
                    ("completed", "completion_rate"),
                    ("failed", "failed_rate"),
                    ("cancelled", "cancelled_rate"),
                    ("unprocessed", "unprocessed_rate"),
                ] {
                    c.hit(key, r["status"].as_str().unwrap_or("unprocessed") == status);
                }
            }
            c.add("transaction_precision", tp, tp + fp);
            c.add("transaction_recall", tp, tp + missed);
            c.add("transaction_f1", 2 * tp, 2 * tp + fp + missed);
            let prefixes = ["missing_recall", "missing_precision", "unknown_fill_rate"];
            for prefix in prefixes {
                let (k, n) = FIELDS
                    .into_iter()
                    .map(|f| c.get(&format!("{prefix}_{f}")))
                    .fold((0, 0), |(a, b), (k, n)| (a + k, b + n));
                c.add(prefix, k, n);
            }
            for f in FIELDS {
                for prefix in prefixes {
                    c.add(format!("{prefix}_{f}"), 0, 0);
                }
            }
            for key in [
                "amount_exact",
                "date_exact",
                "category_exact",
                "item_acceptable",
                "time_precision_exact",
                "empty_image_fp_rate",
                "empty_completion_rate",
                "non_expense_recall",
                "unknown_status_warning_recall",
                "manual_edits_per_image",
                "images_needing_edits",
            ] {
                c.add(key, 0, 0);
            }
            let (mut total, mut positive, mut hard, mut dtp, mut dfp) = (0, 0, 0, 0, 0);
            for p in pool.iter().filter(|p| {
                ids.contains(text(&p["leftSample"])) && ids.contains(text(&p["rightSample"]))
            }) {
                total += 1;
                let pos = p["positive"] == true;
                positive += usize::from(pos);
                hard += usize::from(p["hardNegative"] == true);
                if outputs.contains(text(&p["id"])) {
                    if pos
                        && [("leftSample", "leftLabel"), ("rightSample", "rightLabel")]
                            .into_iter()
                            .all(|(s, l)| matched(text(&p[s]), text(&p[l])).is_some_and(possible))
                    {
                        dtp += 1;
                    } else {
                        dfp += 1;
                    }
                }
            }
            c.add("duplicate_precision", dtp, dtp + dfp);
            c.add("duplicate_recall", dtp, positive);
            c.add("duplicate_f1", 2 * dtp, dtp + dfp + positive);
            for (key, k, n) in c.0 {
                metrics.push(metric(
                    &key,
                    k as f64,
                    n,
                    kind,
                    scene,
                    split,
                    !key.ends_with("f1") && !key.starts_with("manual_"),
                )?);
            }
            let category_counts: Vec<_> = categories
                .iter()
                .map(|category| {
                    let truth = ss
                        .iter()
                        .flat_map(|s| rows(&s["labels"]))
                        .filter(|l| {
                            l["value"]["transactionKind"] == "expense"
                                && l["facts"]["categoryId"]["status"] == "known"
                                && l["value"]["categoryId"] == category["id"]
                        })
                        .count();
                    let predicted = results
                        .iter()
                        .filter(|r| ids.contains(text(&r["sampleId"])))
                        .flat_map(|r| rows(&r["predictions"]))
                        .filter(|p| possible(p) && p["categoryId"] == category["id"])
                        .count();
                    json!({"id":category["id"],"truth":truth,"predicted":predicted})
                })
                .collect();
            let group_count = ss
                .iter()
                .map(|s| &v["groups"][text(&s["id"])])
                .collect::<HashSet<_>>()
                .len();
            strata.push(json!({"kind":kind,"scene":scene,"split":split,"images":ss.len(),"groups":group_count,
                "expenses":tp+missed,"nonexpense":nonexpense,"unknownStatus":unknown_status,"opportunities":opportunities,"categoryCounts":category_counts,
                "tp":tp,"fp":fp,"fn":missed,"pairs":{"total":total,"positive":positive,"negative":total-positive,"hardNegative":hard}}));
        }
    }
    let latency = |status: &str| {
        let mut values: Vec<_> = results
            .iter()
            .filter(|r| r["status"] == status)
            .map(|r| count(&r["durationMs"]))
            .collect();
        values.sort_unstable();
        let n = values.len();
        let total: usize = values.iter().sum();
        let rank = |p: usize| (n > 0).then(|| values[(p * n).div_ceil(100) - 1]);
        json!({"status":status,"n":n,"totalMs":total,"meanMs":(n > 0).then(|| total as f64/n as f64),
            "nearestRank":true,"p50":rank(50),"p95":rank(95)})
    };
    let usage = |field: &str| {
        let known: Vec<_> = results
            .iter()
            .filter_map(|r| r["usage"][field].as_i64())
            .collect();
        let attempts: usize = results.iter().map(|r| count(&r["attempts"])).sum();
        let sum =
            (!known.is_empty()).then(|| known.iter().map(|&n| i128::from(n)).sum::<i128>() as f64);
        json!({"knownSum":sum,"knownAttemptCount":known.len(),"totalAttemptCount":attempts})
    };
    let valid = run["status"] == "completed" && run["invalidReason"].is_null();
    let mut limitations = vec![
        "未进行权重训练",
        "人工成本/实际费用未采集，N/A",
        "Wilson区间未调整组内相关性",
    ];
    if v["exploratory"] == true {
        limitations.push("小样本探索，不能宣称质量达标");
    }
    if v["contaminated"] == true {
        limitations.push("test已污染并退役");
    }
    limitations.extend([
        "场景可重叠；主场景计数单列",
        "固定全split重复对池；池外提示单列，未复核不报正式重复质量",
    ]);
    let mut provenance = super::select(
        run,
        &[
            "datasetVersionId",
            "manifestHash",
            "promptVersion",
            "promptHash",
            "runnerVersion",
            "runnerHash",
            "appCommit",
            "adapterVersion",
            "requestedModel",
            "seed",
            "scope",
            "provider",
            "alignmentHash",
            "alignmentReviewer",
            "split",
            "startedAt",
            "finishedAt",
        ],
    );
    for (key, value) in [
        ("categorySnapshotHash", v["categorySnapshotHash"].clone()),
        ("synonymVersion", v["synonymVersion"].clone()),
        (
            "actualModels",
            json!(unique(results.iter().map(|r| &r["actualModel"]))),
        ),
        ("outputLevel", json!("pipeline")),
        ("timezone", json!("Asia/Shanghai")),
        ("pairPoolHash", json!(hash_payload(&run["pairPool"]))),
        ("testLocked", v["testLocked"].clone()),
        ("testContaminated", v["contaminated"].clone()),
        (
            "acceptedAt",
            run.get("acceptedAt").unwrap_or(&run["startedAt"]).clone(),
        ),
        ("resultHash", json!(hash_payload(&run["results"]))),
        ("specVersions", v["specVersions"].clone()),
    ] {
        provenance[key] = value;
    }
    let mut primary_scenes = std::collections::BTreeMap::<&str, usize>::new();
    for s in &samples {
        *primary_scenes.entry(text(&s["primaryScene"])).or_default() += 1;
    }
    let status_count = |s: &str| results.iter().filter(|r| r["status"] == s).count();
    let pool_ids: HashSet<_> = pool.iter().map(|p| text(&p["id"])).collect();
    Ok(
        json!({"schema":"bk-evaluation-report.v1","frameworkStatus":if run["scope"] == "framework" && valid {"ran"} else {"not_asserted"},
            "modelTrained":false,"qualityConclusion":if run["scope"] == "framework" {"not_evaluated"} else if valid && v["contaminated"] != true {"measured_experimental"} else {"invalid"},
            "independentQualityPassed":false,"limitations":limitations,"provenance":provenance,"planned":samples.len(),
            "completed":status_count("completed"),"failed":status_count("failed"),"cancelled":status_count("cancelled"),
            "unprocessed":samples.len()-results.iter().filter(|r| r["status"] != "unprocessed").count(),
            "primaryScenes":primary_scenes,"strata":strata,"metrics":metrics,"categoryConfusion":confusion,
            "latency":[latency("completed"),latency("failed"),latency("cancelled")],"latencyDefinition":"per-image end-to-end from run acceptance, including queue; human review excluded",
            "automaticRetries":0,"apiUsage":{"input":usage("promptTokens"),"output":usage("completionTokens"),"total":usage("totalTokens")},
            "cost":{"currency":"CNY","actual":null,"estimated":null},"humanReview":{"collected":false,"completedSessions":0,"activeMs":null},
            "outOfPoolDuplicatePredictions":rows(&run["duplicatePredictions"]).iter().filter(|v| !pool_ids.contains(text(v))).collect::<Vec<_>>()
        }),
    )
}
