use crate::appearance::tests::TestDir;
use crate::db::active_pointer::read_active_pointer;
use crate::db::migrations::{migration_checksum, MIGRATIONS};
use crate::db::sqlite::open_sqlite;
use crate::paths::StorageLayout;
use crate::router::{dispatch_ipc, AppState};
use serde_json::{json, Value};
use uuid::Uuid;

fn call(
    state: &AppState,
    channel: &str,
    epoch: &Value,
    payload: Value,
    mutation: Option<&str>,
) -> Value {
    let mut request = json!({
        "contractVersion": "bookkeep.v1", "requestId": Uuid::new_v4().to_string(),
        "dataEpoch": epoch, "payload": payload,
    });
    if let Some(id) = mutation {
        request["mutationId"] = json!(id);
    }
    dispatch_ipc(state, "main", channel, request)
}

fn mutate(state: &AppState, channel: &str, epoch: &Value, payload: Value) -> Value {
    call(
        state,
        channel,
        epoch,
        payload,
        Some(&Uuid::new_v4().to_string()),
    )
}

fn tx(amount: Value) -> Value {
    json!({"amountFen": amount, "occurredDate": "2024-02-29", "occurredTime": null,
        "timePrecision": "date", "name": "午餐", "categoryId": "cat_food", "merchant": null, "note": null})
}

#[test]
fn migration_checksums_match_electron_template_literals() {
    let expected = [
        "2bd16a4a43d96866283572268ed7cee60457826545c60c5cb3ab85a4d4bca06d",
        "180489472b9445952441f11eac9d6a4922f12b216e60e56568a17601448985e6",
        "fa100cc9ba5cc932c5320fc39a1264b497d873d6bad58b48fdfdca42e7102ab8",
        "837f6b9256948e53b1639d45d04ad0fdaab4abc4db5d1854668dd72256164257",
        "57fa5df92afd5ec73aaa33ea1614c276d1f2cfbcf18cda05b086748bd9145d56",
    ];
    for (migration, hash) in MIGRATIONS.iter().zip(expected) {
        assert!(migration.sql.starts_with('\n') && migration.sql.ends_with('\n'));
        assert!(!migration.sql.contains('\r'));
        assert_eq!(migration_checksum(migration.name, migration.sql), hash);
    }
}

#[test]
fn replay_keeps_original_commit_and_live_envelope_revision() {
    let dir = TestDir::new();
    let layout = StorageLayout::at(dir.0.clone());
    let state = AppState::from_layout(Some(layout.clone()));
    let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
    let epoch = &ready["dataEpoch"];
    assert_eq!(ready["data"]["categories"].as_array().unwrap().len(), 34);
    assert_eq!(ready["dataRevision"], 0);
    assert_eq!(
        call(&state, "settings.ai", epoch, json!({}), None)["data"]["ledgerId"],
        ready["data"]["ledger"]["id"]
    );
    let id = Uuid::new_v4().to_string();
    let original = call(
        &state,
        "transaction.create",
        epoch,
        tx(json!(199)),
        Some(&id),
    );
    assert_eq!(original["data"]["committedRevision"], 1);
    assert_eq!(
        mutate(&state, "transaction.create", epoch, tx(json!(201)))["dataRevision"],
        2
    );
    drop(state);
    let state = AppState::from_layout(Some(layout));
    let replay = call(
        &state,
        "transaction.create",
        epoch,
        tx(json!(199.0)),
        Some(&id),
    );
    assert_eq!(
        replay["data"]["transaction"],
        original["data"]["transaction"]
    );
    assert_eq!(replay["data"]["replayed"], true);
    assert_eq!(replay["data"]["committedRevision"], 1);
    assert_eq!(replay["dataRevision"], 2);
    assert_eq!(
        call(
            &state,
            "transaction.create",
            epoch,
            tx(json!(200)),
            Some(&id)
        )["error"]["code"],
        "IDEMPOTENCY_CONFLICT"
    );
}

#[test]
fn category_protection_and_transaction_snapshot_lifecycle() {
    let dir = TestDir::new();
    let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
    let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
    let epoch = &ready["dataEpoch"];
    let protected = mutate(
        &state,
        "category.disable",
        epoch,
        json!({"id":"cat_other","expectedVersion":2}),
    );
    assert_eq!(protected["error"]["code"], "CATEGORY_PROTECTED");
    for amount in [json!(1.5), json!(0), json!(1_000_000_000)] {
        let rejected = mutate(&state, "transaction.create", epoch, tx(amount));
        assert_eq!(rejected["error"]["code"], "AMOUNT_INVALID");
        assert_eq!(rejected["dataRevision"], 0);
    }
    let first = mutate(&state, "transaction.create", epoch, tx(json!(100)));
    mutate(&state, "transaction.create", epoch, tx(json!(200)));
    let page = call(
        &state,
        "transaction.list",
        epoch,
        json!({"page":{"limit":1}}),
        None,
    );
    assert_eq!(page["data"]["filteredTotalFen"], "300");
    assert_eq!(
        page["data"]["dateGroups"],
        json!([{"date":"2024-02-29","count":2,"totalFen":"300"}])
    );
    let cursor = &page["data"]["nextCursor"];
    let second = call(
        &state,
        "transaction.list",
        epoch,
        json!({"page":{"limit":1,"cursor":cursor}}),
        None,
    );
    assert_eq!(second["data"]["dateGroups"], page["data"]["dateGroups"]);
    assert_ne!(
        second["data"]["items"][0]["id"],
        page["data"]["items"][0]["id"]
    );
    assert_eq!(second["data"]["nextCursor"], Value::Null);
    let id = &first["data"]["transaction"]["id"];
    let removed = mutate(
        &state,
        "transaction.softDelete",
        epoch,
        json!({"id":id,"expectedVersion":1}),
    );
    assert!(removed["data"]["transaction"]["deletedAt"].is_string());
    assert_eq!(
        mutate(
            &state,
            "transaction.restore",
            epoch,
            json!({"id":id,"expectedVersion":1})
        )["error"]["details"]["currentVersion"],
        2
    );
    assert_eq!(
        call(
            &state,
            "transaction.list",
            epoch,
            json!({"page":{"cursor":cursor}}),
            None
        )["error"]["code"],
        "SNAPSHOT_STALE"
    );
    assert_eq!(
        call(&state, "transaction.list", epoch, json!({}), None)["data"]["filteredTotalFen"],
        "200"
    );
    assert_eq!(
        mutate(
            &state,
            "transaction.restore",
            epoch,
            json!({"id":id,"expectedVersion":2})
        )["data"]["transaction"]["deletedAt"],
        Value::Null
    );
    assert_eq!(
        call(&state, "transaction.list", epoch, json!({}), None)["data"]["filteredTotalFen"],
        "300"
    );
}

#[test]
fn append_only_triggers_and_recovery_survive_reopen() {
    let dir = TestDir::new();
    let layout = StorageLayout::at(dir.0.clone());
    let store = crate::startup::open_ledger(&layout).unwrap();
    drop(store);
    let pointer = read_active_pointer(&layout).unwrap().unwrap();
    let db = open_sqlite(&pointer.database_path(&layout), false).unwrap();
    assert!(db
        .execute("UPDATE audit_event SET actor='local_user'", [])
        .is_err());
    assert!(db.execute("DELETE FROM audit_event", []).is_err());
    db.execute(
        "UPDATE app_meta SET migration_state='recovery_required'",
        [],
    )
    .unwrap();
    drop(db);
    let state = AppState::from_layout(Some(layout.clone()));
    let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
    assert_eq!(ready["data"]["readiness"], "recovery_required");
    let tx_result = mutate(
        &state,
        "transaction.create",
        &ready["dataEpoch"],
        tx(json!(100)),
    );
    assert_eq!(tx_result["error"]["code"], "RECOVERY_REQUIRED");
    drop(state);
    let db = open_sqlite(&pointer.database_path(&layout), false).unwrap();
    db.execute("UPDATE app_meta SET db_schema_version=6", [])
        .unwrap();
    drop(db);
    let state = AppState::from_layout(Some(layout));
    assert_eq!(
        mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}))["error"]["code"],
        "SCHEMA_TOO_NEW"
    );
}

#[test]
fn opens_a_v1_generation_and_replays_an_electron_receipt_after_upgrade() {
    use crate::db::active_pointer::{write_active_pointer, ActivePointer, ACTIVE_POINTER_VERSION};
    use crate::db::sqlite::{create_sqlite, run_in_transaction};
    use rusqlite::params;

    let dir = TestDir::new();
    let layout = StorageLayout::at(dir.0.clone());
    let generation = Uuid::new_v4().to_string();
    let epoch = json!(Uuid::new_v4().to_string());
    let ledger_id = Uuid::new_v4().to_string();
    let time = "2024-02-29T01:00:00.000Z";
    let mutation = Uuid::new_v4().to_string();
    let pointer = ActivePointer {
        manifest_version: ACTIVE_POINTER_VERSION.into(),
        generation_id: generation.clone(),
        db_schema_version: 1,
        ledger_id: None,
        data_epoch: None,
        activated_at: time.into(),
        previous_generation_id: None,
        restore_id: None,
    };
    let database = pointer.database_path(&layout);
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let mut db = create_sqlite(&database).unwrap();
    run_in_transaction(&mut db, |db| {
        db.execute_batch(MIGRATIONS[0].sql)?;
        db.pragma_update(None, "user_version", 1)?;
        db.execute("INSERT INTO app_meta VALUES ('app',1,'bookkeep.v1',?,?,'migrating',NULL,?,?)",
            params![epoch.as_str(), generation, time, time])?;
        db.execute(
            "INSERT INTO migration_record VALUES ('old-v1',0,1,'0.2.1',?,'completed',NULL,NULL,?)",
            params!["2bd16a4a43d96866283572268ed7cee60457826545c60c5cb3ab85a4d4bca06d", time],
        )?;
        super::service::initialize_default(db, &ledger_id)?;
        db.execute(
            r#"INSERT INTO "transaction" (id,ledger_id,amount_fen,currency,occurred_date,
               time_precision,name,category_id,source,created_at,updated_at)
               VALUES ('legacy-transaction',?,199,'CNY','2024-02-29','date','午餐','cat_food','manual',?,?)"#,
            params![ledger_id, time, time],
        )?;
        db.execute("UPDATE ledger SET data_revision=1", [])?;
        let snapshot = json!({"transaction":{"id":"legacy-transaction","ledgerId":ledger_id,
            "amountFen":199,"currency":"CNY","occurredDate":"2024-02-29","occurredTime":null,
            "timePrecision":"date","name":"午餐","categoryId":"cat_food","merchant":null,
            "note":null,"source":"manual","sourceCandidateId":null,"deletedAt":null,
            "version":1,"createdAt":time,"updatedAt":time},"replayed":false,"committedRevision":1});
        db.execute(
            "INSERT INTO mutation_receipt VALUES ('legacy-receipt',?,'transaction.create',?,?,
               'transaction',?, ?, 1, ?)",
            params![ledger_id, mutation,
                "d19e7a4a3939e12698c1ebf3908a4e2aa7f69fc6891086a006f8aa01e039e17d",
                r#"["legacy-transaction"]"#, snapshot.to_string(), time],
        )?;
        Ok(())
    }).unwrap();
    drop(db);
    write_active_pointer(&layout, &pointer, true).unwrap();

    let state = AppState::from_layout(Some(layout.clone()));
    let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
    assert_eq!(ready["dataEpoch"], epoch);
    assert_eq!(ready["dataRevision"], 1);
    assert_eq!(ready["data"]["readiness"], "ready");
    let replay = call(
        &state,
        "transaction.create",
        &epoch,
        tx(json!(199)),
        Some(&mutation),
    );
    assert_eq!(replay["data"]["transaction"]["id"], "legacy-transaction");
    assert_eq!(replay["data"]["replayed"], true);
    assert_eq!(replay["dataRevision"], 1);
    assert_eq!(
        call(&state, "transaction.list", &epoch, json!({}), None)["data"]["totalCount"],
        1
    );

    let repaired = read_active_pointer(&layout).unwrap().unwrap();
    assert_eq!(repaired.db_schema_version, 5);
    assert_eq!(repaired.ledger_id.as_deref(), Some(ledger_id.as_str()));
    let backups: Vec<_> = std::fs::read_dir(&layout.backups).unwrap().collect();
    assert_eq!(backups.len(), 1);
    let snapshot = open_sqlite(&backups[0].as_ref().unwrap().path(), true).unwrap();
    assert_eq!(
        snapshot
            .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn invalid_or_missing_active_pointer_never_creates_a_new_generation() {
    let dir = TestDir::new();
    let layout = StorageLayout::at(dir.0.clone());
    let generations = layout.data.join("generations");
    std::fs::create_dir_all(generations.join(Uuid::new_v4().to_string())).unwrap();
    for malformed in [false, true] {
        if malformed {
            std::fs::write(layout.data.join("active.json"), "{broken").unwrap();
        }
        let state = AppState::from_layout(Some(layout.clone()));
        let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
        assert_eq!(ready["error"]["code"], "RECOVERY_REQUIRED");
        assert_eq!(std::fs::read_dir(&generations).unwrap().count(), 1);
    }
}

#[test]
fn category_changes_preserve_existing_transactions_and_skip_noop_revisions() {
    let dir = TestDir::new();
    let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
    let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
    let epoch = &ready["dataEpoch"];
    let new = mutate(
        &state,
        "category.create",
        epoch,
        json!({"name":"\u{feff}CAFE\u{0301} ","iconKey":"lucide:utensils"}),
    );
    let id = &new["data"]["category"]["id"];
    assert_eq!(new["data"]["category"]["name"], "CAFÉ");
    assert_eq!(new["data"]["category"]["sortOrder"], 350);
    let duplicate = mutate(
        &state,
        "category.create",
        epoch,
        json!({"name":"cafÉ","iconKey":"lucide:utensils"}),
    );
    assert_eq!(duplicate["error"]["code"], "CATEGORY_NAME_EXISTS");
    let no_op = mutate(
        &state,
        "category.update",
        epoch,
        json!({"id":id,"expectedVersion":1,"patch":{"name":"CAFÉ"}}),
    );
    assert_eq!(no_op["data"]["committedRevision"], 1);
    assert_eq!(no_op["data"]["category"]["version"], 1);

    let mut original = tx(json!(99));
    original["categoryId"] = id.clone();
    let created = mutate(&state, "transaction.create", epoch, original.clone());
    let tx_id = &created["data"]["transaction"]["id"];
    assert_eq!(
        mutate(
            &state,
            "category.disable",
            epoch,
            json!({"id":id,"expectedVersion":1})
        )["data"]["category"]["enabled"],
        false
    );
    assert_eq!(
        mutate(&state, "transaction.create", epoch, original)["error"]["code"],
        "CATEGORY_DISABLED"
    );
    assert_eq!(
        mutate(
            &state,
            "transaction.update",
            epoch,
            json!({"id":tx_id,"expectedVersion":1,"patch":{"timePrecision":"minute"}})
        )["error"]["code"],
        "DATE_INVALID"
    );
    let edited = mutate(
        &state,
        "transaction.update",
        epoch,
        json!({"id":tx_id,"expectedVersion":1,"patch":{"timePrecision":"minute","occurredTime":"09:30","note":"  一\n\t二  "}}),
    );
    assert_eq!(edited["data"]["transaction"]["note"], "一\n\t二");
    assert_eq!(edited["data"]["transaction"]["categoryId"], *id);
    assert_eq!(edited["data"]["transaction"]["version"], 2);
    assert_eq!(
        call(
            &state,
            "category.list",
            epoch,
            json!({"includeDisabled":false}),
            None
        )["data"]["categories"]
            .as_array()
            .unwrap()
            .len(),
        34
    );
    assert_eq!(
        mutate(
            &state,
            "category.update",
            epoch,
            json!({"id":id,"expectedVersion":2,"patch":{"enabled":true}})
        )["data"]["category"]["enabled"],
        true
    );
}

#[test]
fn cursor_is_bound_to_its_normalized_filter_and_invalid_tokens_are_rejected() {
    let dir = TestDir::new();
    let state = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
    let ready = mutate(&state, "ledger.ensureDefault", &Value::Null, json!({}));
    let epoch = &ready["dataEpoch"];
    for amount in [10, 20] {
        assert_eq!(
            mutate(&state, "transaction.create", epoch, tx(json!(amount)))["ok"],
            true
        );
    }
    let page = call(
        &state,
        "transaction.list",
        epoch,
        json!({"filter":{"categoryIds":["cat_food","cat_food"],"dateEnd":"9999-01-01"},"page":{"limit":1}}),
        None,
    );
    let cursor = &page["data"]["nextCursor"];
    assert!(cursor.is_string());
    let same = call(
        &state,
        "transaction.list",
        epoch,
        json!({"filter":{"categoryIds":["cat_food"],"dateEnd":"9999-01-01"},"page":{"cursor":cursor}}),
        None,
    );
    assert_eq!(same["data"]["items"].as_array().unwrap().len(), 1);
    let wrong_scope = call(
        &state,
        "transaction.list",
        epoch,
        json!({"page":{"cursor":cursor}}),
        None,
    );
    assert_eq!(wrong_scope["error"]["code"], "PAYLOAD_INVALID");
    for cursor in [json!("invalid.cursor"), json!({}), json!("x".repeat(2049))] {
        let malformed = call(
            &state,
            "transaction.list",
            epoch,
            json!({"page":{"cursor":cursor}}),
            None,
        );
        assert_eq!(malformed["error"]["code"], "PAYLOAD_INVALID");
    }
    drop(state);
    let reopened = AppState::from_layout(Some(StorageLayout::at(dir.0.clone())));
    let expired = call(
        &reopened,
        "transaction.list",
        epoch,
        json!({"filter":{"categoryIds":["cat_food"],"dateEnd":"9999-01-01"},"page":{"cursor":cursor}}),
        None,
    );
    assert_eq!(expired["dataEpoch"], *epoch);
    assert_eq!(expired["error"]["code"], "PAYLOAD_INVALID");
    assert_eq!(expired["error"]["fieldErrors"][0]["code"], "CURSOR_INVALID");
}
