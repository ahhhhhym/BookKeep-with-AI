use super::{duplicates, metrics, provider, split, validation, *};
use crate::{
    appearance::tests::TestDir,
    candidate_schema::{parse_candidate_output, tests::fixture_candidate, CandidateOutput},
    provider_transport::TransportMetadata,
};
use std::{
    fs,
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

pub(crate) fn rights() -> Value {
    json!({"sourceType":"other","sourceAlias":"synthetic","collectedOn":"2026-01-01","registrar":"tester",
        "licenseStatus":"allowed","licenseAlias":"fixture","licenseVersion":"1","purposes":["evaluation","future_training"],
        "recipients":["offline"],"allowImages":true,"retainUntil":"2099-04-01T12:30:00+08:00","reviewAt":"2099-04-02",
        "redactionStatus":"approved","redactionMethod":"synthetic","redactionReviewer":"reviewer"})
}

pub(crate) fn labels(transaction: &str) -> Value {
    let mut value = fixture_candidate()["candidates"][0].clone();
    value["name"] = json!("constructor");
    value["categoryId"] = Value::Null;
    value["missingFields"] = json!(["categoryId"]);
    let evidence = value["evidence"].as_array_mut().unwrap();
    evidence.retain(|e| e["field"] != "categoryId");
    for e in evidence {
        e["source"] = json!("human");
    }
    let mut facts = json!({});
    for field in FIELDS {
        facts[field] = json!({"status":if value[field].is_null() {"unknown"} else {"known"},"reason":"fixture review","basisRef":null});
    }
    json!([{"labelId":"label","ordinal":0,"transactionId":transaction,"value":value,"facts":facts}])
}

struct Delayed {
    sent: mpsc::SyncSender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl provider::EvaluationProvider for Delayed {
    fn id(&self) -> &str {
        "mock"
    }
    fn adapter_version(&self) -> &str {
        "offline-test.v1"
    }
    fn recognize(
        &self,
        input: provider::EvaluationInput<'_>,
        _: &mut TransportMetadata,
    ) -> Result<CandidateOutput> {
        if !input.image.starts_with(b"\x89PNG") || !input.prompt.contains("分类字典：") {
            return Err(AppError::unexpected());
        }
        self.sent.send(()).map_err(|_| AppError::unexpected())?;
        loop {
            input.signal.check()?;
            match self
                .release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_millis(25))
            {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(AppError::unexpected()),
            }
        }
        let mut fixture = fixture_candidate();
        fixture["candidates"][0]["name"] = json!("constructor");
        parse_candidate_output(fixture).map_err(|_| AppError::unexpected())
    }
}

impl Dataset {
    pub(crate) fn install_delayed_test_provider(&self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (sent, observed) = mpsc::sync_channel(8);
        let (release, wait) = mpsc::channel();
        self.lock().unwrap().test_provider = Some(Arc::new(Delayed {
            sent,
            release: Mutex::new(wait),
        }));
        (observed, release)
    }
}

#[test]
fn command_validation_checks_bounds_shape_and_prototype_keys() {
    assert_eq!(validation::date_ms("1970-01-01T08:00:00+08:00"), Some(0));
    assert_eq!(validation::date_ms("1970-01-01T00:00:00.123Z"), Some(123));
    assert_eq!(validation::date_ms("1969-12-31T24:00Z"), Some(0));
    for date in [
        "0000-13-01",
        "2030bad",
        "2030-01-01T00:00+99:05",
        "2030-01-01T24:00:00.0001Z",
        "2030-01-01T00:90Z",
    ] {
        assert_eq!(validation::date_ms(date), None, "{date}");
    }
    let id = Uuid::new_v4().to_string();
    let command = json!({"op":"version","tag":"fixture","sampleIds":[id],"seed":2147483647,"synonyms":{"咖啡":["拿铁"]},"synonymVersion":"1"});
    assert!(valid_command(&command));
    for key in ["__proto__", "constructor", "prototype"] {
        let mut bad = command.clone();
        bad["synonyms"][key] = json!(["blocked"]);
        assert!(!valid_command(&bad));
    }
    for (key, value) in [
        ("sampleIds", json!([id, id])),
        ("seed", json!(2147483648_u64)),
        ("tag", json!("a\u{0000}")),
        ("tag", json!("😀".repeat(251))),
        ("synonymVersion", json!("\u{feff} ")),
        ("extra", Value::Null),
    ] {
        let mut bad = command.clone();
        bad[key] = value;
        assert!(!valid_command(&bad));
    }
    assert!(artifact_id(&json!("-".repeat(36))));
    assert!(!artifact_id(&json!("A".repeat(36))));
    assert!(valid_read(&json!({"kind":"sample","id":id})));
    assert!(!valid_read(&json!({"kind":"summary","id":id})));
}

#[test]
fn label_validation_keeps_human_provenance_and_rejects_inconsistent_truth() {
    let l = labels("shared");
    let categories = [json!({"id":"cat_food"})];
    assert_eq!(validation::validate_labels(&l, &categories), Ok(()));
    let check = |edit: fn(&mut Value), code| {
        let mut copy = l.clone();
        edit(&mut copy[0]);
        assert_eq!(validation::validate_labels(&copy, &categories), Err(code));
    };
    check(|l| l["ordinal"] = json!(1), "DUPLICATE_OR_BAD_LABEL");
    check(
        |l| l["value"]["evidence"][0]["source"] = json!("image"),
        "HUMAN_EVIDENCE_REQUIRED",
    );
    check(
        |l| l["value"]["amountFen"] = json!(0),
        "INVALID_LABEL_AMOUNT",
    );
    check(
        |l| l["value"]["categoryId"] = json!("other"),
        "INVALID_LABEL_CATEGORY",
    );
    check(|l| l["facts"] = json!({}), "FIELD_FACTS_REQUIRED");
    check(
        |l| l["facts"]["name"]["status"] = json!("assisted"),
        "UNKNOWN_FACT_INCONSISTENT",
    );
    check(
        |l| l["value"]["evidence"] = json!([]),
        "LABEL_EVIDENCE_MISSING",
    );
    check(
        |l| l["value"]["missingFields"] = json!([]),
        "LABEL_MISSING_MISMATCH",
    );
    check(
        |l| l["value"]["transactionKind"] = json!("refund"),
        "NON_EXPENSE_WARNING_REQUIRED",
    );
    check(
        |l| l["value"]["unexpected"] = json!(1),
        "OUTPUT_SCHEMA_INVALID",
    );
    let mut both = vec![l[0].clone(), labels("detail")[0].clone()];
    both[1]["labelId"] = json!("second");
    both[1]["ordinal"] = json!(1);
    both[0]["value"]["groupKey"] = json!("order-1");
    both[1]["value"]["groupKey"] = json!("order-1");
    assert_eq!(
        validation::validate_labels(&json!(both), &categories),
        Err("TOTAL_DETAIL_CONFLICT")
    );
}

fn sample(id: &str, transaction: &str) -> Value {
    json!({"id":id,"kind":"synthetic","preparedHash":bytes_hash(id.as_bytes()),"originalHash":bytes_hash(format!("original-{id}").as_bytes()),
        "relations":[],"labels":labels(transaction),"primaryScene":"payment","secondaryScenes":["payment","all","dark"]})
}

#[test]
fn group_sse_retains_test_and_rejects_leakage_and_mixed_kind() {
    let mut samples: Vec<_> = (0..50)
        .map(|i| sample(&format!("{i:02}"), &format!("t{i}")))
        .collect();
    let (groups, splits, exploratory) =
        split::split_samples(&samples, &json!(17), &json!({})).unwrap();
    assert_eq!(groups.len(), 50);
    assert!(exploratory);
    let mut counts = [0, 0, 0];
    for s in splits.as_object().unwrap().values() {
        counts[["train", "dev", "test"]
            .iter()
            .position(|&x| s == x)
            .unwrap()] += 1;
    }
    assert_eq!(counts, [35, 8, 7]);
    let locked = json!({"00":"test","01":"dev"});
    let (_, small, _) = split::split_samples(&samples[..2], &json!(17), &locked).unwrap();
    assert_eq!(small, json!({"00":"test","01":"train"}));
    samples[0]["relations"] = json!(["linked"]);
    samples[1]["relations"] = json!(["linked"]);
    assert_eq!(split::group_samples(&samples)["01"], "00");
    assert_eq!(
        split::split_samples(&samples, &json!(17), &locked).unwrap_err(),
        "SPLIT_LEAKAGE"
    );
    samples[1]["kind"] = json!("real");
    assert_eq!(
        split::split_samples(&samples, &json!(17), &json!({})).unwrap_err(),
        "MIXED_KIND_GROUP"
    );
}

#[test]
fn report_matches_hand_calculated_pairs_synonyms_and_wilson() {
    let mut samples = vec![
        sample("a", "shared"),
        sample("b", "shared"),
        sample("c", "independent"),
    ];
    samples[0]["labels"][0]["value"]["name"] = json!("Cafe\u{301}\t  noir");
    samples[1]["labels"][0]["value"]["name"] = json!("咖啡");
    let v = json!({"samples":samples,"splits":{"a":"train","b":"train","c":"train"},"groups":{"a":"a","b":"a","c":"c"},
        "categorySnapshot":[{"id":"cat_food"}],"synonyms":{"咖啡":["拿铁"]},"testLocked":true,"exploratory":true});
    let pool = metrics::pair_pool(&v, &rows(&v["samples"]).iter().collect::<Vec<_>>()).unwrap();
    let mut results = Vec::new();
    let mut alignment = Vec::new();
    for (i, (id, item)) in [("a", "Café noir"), ("b", "拿铁"), ("c", "constructor")]
        .into_iter()
        .enumerate()
    {
        let mut p = fixture_candidate()["candidates"][0].clone();
        p["name"] = json!(item);
        p["merchant"] = json!("同一商户");
        results.push(json!({"sampleId":id,"status":"completed","durationMs":10+10*i,"predictions":[p],"actualModel":null,"attempts":1,"usage":null}));
        alignment.push(json!({"sampleId":id,"predictionOrdinal":0,"labelId":"label"}));
    }
    let hints = duplicates::duplicate_hints(&v, &results).unwrap();
    let mapped = duplicates::map_hints(&hints, &alignment, &pool);
    let outside = duplicates::map_hints(&hints[..1], &[], &pool);
    assert!(outside[0].starts_with("outside:"));
    let r = json!({"status":"completed","invalidReason":null,"split":"train","scope":"framework","results":results,
        "alignment":alignment,"pairPool":pool,"duplicatePredictions":mapped.into_iter().chain(outside).collect::<Vec<_>>()});
    let report = metrics::score(&v, &r).unwrap();
    let metric = |key| {
        rows(&report["metrics"])
            .iter()
            .find(|m| m["key"] == key && m["scene"] == "all")
            .unwrap()
    };
    assert_eq!(metric("item_acceptable")["value"], 1.0);
    assert_eq!(metric("unknown_fill_rate")["value"], 1.0);
    assert_eq!(metric("duplicate_recall")["value"], 1.0);
    assert_eq!(metric("duplicate_precision")["value"], 1.0 / 3.0);
    assert!(metric("duplicate_f1")["wilson95"].is_null());
    let interval = &metric("item_acceptable")["wilson95"];
    assert!((interval[0].as_f64().unwrap() - 0.43849391955).abs() < 1e-8);
    assert_eq!(interval[1], 1.0);
    assert_eq!(report["latency"][0]["p50"], 20);
    assert_eq!(report["latency"][0]["p95"], 30);
    assert_eq!(report["apiUsage"]["total"]["totalAttemptCount"], 3);
    assert_eq!(
        report["outOfPoolDuplicatePredictions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(metrics::metric("bad", 2.0, 1, "synthetic", "all", &json!("train"), true).is_err());
}

#[test]
fn pending_replacement_and_crash_recovery_are_durable() {
    let dir = TestDir::new();
    let id = Uuid::new_v4().to_string();
    let epoch = Uuid::new_v4().to_string();
    let dataset = Dataset::open(&dir.0, &id, &epoch).unwrap();
    {
        let mut s = dataset.lock().unwrap();
        assert_eq!(
            s.file(Path::new("../outside")).unwrap_err().code(),
            "PERMISSION_DENIED"
        );
        s.write(Path::new("replace"), b"first").unwrap();
        s.write(Path::new("replace"), b"replacement").unwrap();
        assert_eq!(
            fs::read(s.file(Path::new("replace")).unwrap()).unwrap(),
            b"replacement"
        );
        for status in ["queued", "processing"] {
            s.state.runs.push(json!({"id":Uuid::new_v4(),"status":status,"acceptedAt":"2026-01-01T00:00:00Z","report":{"old":true},
                "results":[{"status":"processing","attempts":1,"predictions":[{"old":true}]},
                    {"status":"unprocessed","attempts":1,"predictions":[{"old":true}]},{"status":"unprocessed","attempts":0}]}));
        }
        s.persist().unwrap();
    }
    drop(dataset);
    let restored = Dataset::open(&dir.0, &id, &epoch).unwrap();
    for r in &restored.lock().unwrap().state.runs {
        assert_eq!(r["status"], "failed");
        assert_eq!(r["invalidReason"], "INTERRUPTED");
        assert!(r["report"].is_null() && r["finishedAt"].is_string());
        for row in &rows(&r["results"])[..2] {
            assert_eq!(row["predictions"], json!([]));
            assert_eq!(row["errorCode"], "INTERRUPTED");
        }
        assert_eq!(r["results"][2]["status"], "unprocessed");
    }
}

#[test]
fn corrupt_contact_schema_prevents_startup() {
    let dir = TestDir::new();
    let id = Uuid::new_v4().to_string();
    let epoch = Uuid::new_v4().to_string();
    let dataset = Dataset::open(&dir.0, &id, &epoch).unwrap();
    dataset
        .lock()
        .unwrap()
        .write(
            Path::new("test-contacts.json"),
            br#"{"schema":"wrong","keys":[]}"#,
        )
        .unwrap();
    assert_eq!(
        Dataset::open(&dir.0, &id, &epoch).err().unwrap().code(),
        "RECOVERY_REQUIRED"
    );
}
#[test]
fn prompt_digest_and_business_normalization_match_the_reference() {
    let categories = json!([{"id":"cat_food","name":"食品餐饮"}]);
    let prompt = provider::prompt(&json!("bk-eval.s13.v1"), &categories).unwrap();
    assert_eq!(
        prompt.hash,
        "bfcd9b64fe8c46cec3502646dd6bb697d7f4062f12777cf1762d18e6b486f295"
    );
    assert!(prompt
        .text
        .ends_with(r#"分类字典：[{"id":"cat_food","name":"食品餐饮"}]"#));
    let mut fixture = fixture_candidate();
    fixture["candidates"][0]["amountFen"] = json!(1_000_000_000);
    fixture["candidates"][0]["transactionKind"] = json!("refund");
    let mut parsed = parse_candidate_output(fixture).unwrap();
    parsed.candidates[0]["categoryId"] = json!("x".repeat(65));
    let predictions = provider::normalized_predictions(parsed, &categories);
    let p = &predictions[0];
    assert!(p["amountFen"].is_null() && p["categoryId"].is_null());
    assert_eq!(p["missingFields"], json!(["amountFen", "categoryId"]));
    assert_eq!(
        rows(&p["warnings"])
            .iter()
            .map(|w| text(&w["code"]))
            .collect::<Vec<_>>(),
        [
            "AMOUNT_AMBIGUOUS",
            "CATEGORY_UNKNOWN",
            "NON_EXPENSE",
            "MODEL_MISSING_MISMATCH"
        ]
    );
}
