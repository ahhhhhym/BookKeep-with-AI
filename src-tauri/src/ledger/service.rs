use super::canonical::{canonical_json, hash_payload};
use super::categories::{is_category_icon, SYSTEM_CATEGORIES};
use super::now_iso;
use super::validation::{
    field_invalid, integer, normalize_name_key, precision_consistent, text, transaction_date,
    valid_time, MAX_SAFE_INTEGER, MAX_VERSION, TRANSACTION_KEYS,
};
use crate::db::sqlite::{reason, run_in_transaction};
use crate::envelope::AppError;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use uuid::Uuid;

const MAX_CATEGORIES: i64 = 500;

pub(super) fn default_ledger(db: &Connection) -> Result<Value, AppError> {
    db.query_row("SELECT * FROM ledger WHERE default_key='default'", [], |r| {
        Ok(json!({
            "id": r.get::<_, String>("id")?, "name": r.get::<_, String>("name")?,
            "currency": r.get::<_, String>("currency")?, "timezone": r.get::<_, String>("timezone")?,
            "dataRevision": r.get::<_, i64>("data_revision")?, "datasetRevision": r.get::<_, i64>("dataset_revision")?,
            "version": r.get::<_, i64>("version")?, "createdAt": r.get::<_, String>("created_at")?,
            "updatedAt": r.get::<_, String>("updated_at")?,
        }))
    }).optional()?.ok_or_else(|| reason("INTEGRITY_ERROR", "APP_META_OR_LEDGER_MISSING"))
}

pub(super) fn initialize_default(db: &Connection, id: &str) -> Result<(), AppError> {
    let now = now_iso();
    db.execute(
        "INSERT INTO ledger (id, name, currency, timezone, default_key, created_at, updated_at)
         VALUES (?, '默认账本', 'CNY', 'Asia/Shanghai', 'default', ?, ?)",
        params![id, now, now],
    )?;
    for (index, &(category, name, icon)) in SYSTEM_CATEGORIES.iter().enumerate() {
        db.execute(
            "INSERT INTO category (id, ledger_id, name, normalized_name, icon_key, sort_order, enabled, system_key, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?, ?)",
            params![category, id, name, normalize_name_key(name), icon, ((index + 1) * 10) as i64,
                category.strip_prefix("cat_"), now, now],
        )?;
    }
    db.execute(
        "INSERT INTO audit_event (id, ledger_id, entity_type, entity_id, action, actor, diff_json, created_at)
         VALUES (?, ?, 'ledger', ?, 'ledger.initialize', 'system', ?, ?)",
        params![Uuid::new_v4().to_string(), id, id, r#"[{"field":"categoryCount","before":null,"after":34}]"#, now],
    )?;
    Ok(())
}

pub(super) fn revision(db: &Connection, ledger: &str) -> Result<i64, AppError> {
    let revision: i64 = db.query_row(
        "SELECT data_revision FROM ledger WHERE id=?",
        [ledger],
        |r| r.get(0),
    )?;
    if !(0..=MAX_SAFE_INTEGER).contains(&revision) {
        return Err(reason("INTEGRITY_ERROR", "REVISION_INVALID"));
    }
    Ok(revision)
}

fn category_view(r: &Row<'_>) -> rusqlite::Result<Value> {
    let system_key: Option<String> = r.get("system_key")?;
    Ok(json!({
        "id": r.get::<_, String>("id")?, "ledgerId": r.get::<_, String>("ledger_id")?,
        "name": r.get::<_, String>("name")?, "iconKey": r.get::<_, String>("icon_key")?,
        "sortOrder": r.get::<_, i64>("sort_order")?, "enabled": r.get::<_, i64>("enabled")? == 1,
        "protected": system_key.as_deref() == Some("other"), "systemKey": system_key,
        "version": r.get::<_, i64>("version")?, "createdAt": r.get::<_, String>("created_at")?,
        "updatedAt": r.get::<_, String>("updated_at")?,
    }))
}

pub(super) fn categories(
    db: &Connection,
    ledger: &str,
    include_disabled: bool,
) -> Result<Vec<Value>, AppError> {
    let mut stmt = db.prepare("SELECT * FROM category WHERE ledger_id=? AND (? OR enabled=1) ORDER BY sort_order ASC, id ASC")?;
    let rows = stmt.query_map(params![ledger, include_disabled], category_view)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn category(db: &Connection, ledger: &str, id: &str, path: &str) -> Result<Value, AppError> {
    db.query_row(
        "SELECT * FROM category WHERE ledger_id=? AND id=?",
        params![ledger, id],
        category_view,
    )
    .optional()?
    .ok_or_else(|| AppError::new("NOT_FOUND").with_field(path, "CATEGORY_NOT_FOUND"))
}

pub(super) fn transaction_view(r: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>("id")?, "ledgerId": r.get::<_, String>("ledger_id")?,
        "amountFen": r.get::<_, i64>("amount_fen")?, "currency": r.get::<_, String>("currency")?,
        "occurredDate": r.get::<_, String>("occurred_date")?, "occurredTime": r.get::<_, Option<String>>("occurred_time")?,
        "timePrecision": r.get::<_, String>("time_precision")?, "name": r.get::<_, String>("name")?,
        "categoryId": r.get::<_, String>("category_id")?, "merchant": r.get::<_, Option<String>>("merchant")?,
        "note": r.get::<_, Option<String>>("note")?, "source": r.get::<_, String>("source")?,
        "sourceCandidateId": r.get::<_, Option<String>>("source_candidate_id")?, "deletedAt": r.get::<_, Option<String>>("deleted_at")?,
        "version": r.get::<_, i64>("version")?, "createdAt": r.get::<_, String>("created_at")?,
        "updatedAt": r.get::<_, String>("updated_at")?,
    }))
}

fn transaction(db: &Connection, ledger: &str, id: &str) -> Result<Value, AppError> {
    db.query_row(
        r#"SELECT * FROM "transaction" WHERE ledger_id=? AND id=?"#,
        params![ledger, id],
        transaction_view,
    )
    .optional()?
    .ok_or_else(|| AppError::new("NOT_FOUND").with_field("payload.id", "TRANSACTION_NOT_FOUND"))
}

fn version_error(code: &'static str, current: i64) -> AppError {
    AppError::new(code).with_details(json!({"currentVersion":current}))
}

fn check_version(current: &Value, expected: &Value) -> Result<i64, AppError> {
    let version = current["version"]
        .as_i64()
        .ok_or_else(AppError::unexpected)?;
    if integer(expected, 1, MAX_VERSION) != Some(version) {
        return Err(version_error("VERSION_CONFLICT", version));
    }
    if version >= MAX_VERSION {
        return Err(version_error("VERSION_EXHAUSTED", version));
    }
    Ok(version)
}

fn diff(before: &Value, after: &Value, keys: &[&str]) -> Vec<Value> {
    keys.iter()
        .filter_map(|&field| {
            (before[field] != after[field])
                .then(|| json!({"field":field,"before":before[field],"after":after[field]}))
        })
        .collect()
}

struct Outcome {
    kind: &'static str,
    entity: Value,
    diff: Option<Vec<Value>>,
}

impl Outcome {
    fn new(kind: &'static str, entity: Value, diff: Vec<Value>) -> Self {
        let diff = (!diff.is_empty()).then_some(diff);
        Self { kind, entity, diff }
    }
}

fn mutation(
    db: &mut Connection,
    ledger: &str,
    operation: &str,
    id: &str,
    input: &Value,
    compute: impl FnOnce(&Connection, &str) -> Result<Outcome, AppError>,
) -> Result<Value, AppError> {
    let hash = hash_payload(&json!({"operation": operation, "payload": input}));
    run_in_transaction(db, |db| {
        let state: String = db.query_row(
            "SELECT migration_state FROM app_meta WHERE id='app'",
            [],
            |r| r.get(0),
        )?;
        if state != "clean" {
            return Err(reason("RECOVERY_REQUIRED", "MIGRATION_FAILED"));
        }
        let receipt: Option<(String, String, i64)> = db.query_row(
            "SELECT payload_hash, result_snapshot_json, revision_at_commit FROM mutation_receipt
             WHERE ledger_id=? AND operation=? AND mutation_id=?",
            params![ledger, operation, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        if let Some((previous, snapshot, revision)) = receipt {
            if previous != hash {
                return Err(AppError::new("IDEMPOTENCY_CONFLICT")
                    .with_details(json!({"operation":operation})));
            }
            let mut data: Map<String, Value> = serde_json::from_str(&snapshot)
                .map_err(|_| reason("INTEGRITY_ERROR", "RECEIPT_SNAPSHOT_INVALID"))?;
            if !(0..=MAX_SAFE_INTEGER).contains(&revision)
                || data
                    .get("committedRevision")
                    .is_some_and(|n| integer(n, 0, MAX_SAFE_INTEGER) != Some(revision))
            {
                return Err(reason("INTEGRITY_ERROR", "RECEIPT_REVISION_INVALID"));
            }
            data.insert("committedRevision".into(), json!(revision));
            data.insert("replayed".into(), json!(true));
            return Ok(Value::Object(data));
        }
        let now = now_iso();
        let outcome = compute(db, &now)?;
        let entity_id = outcome.entity["id"]
            .as_str()
            .ok_or_else(AppError::unexpected)?;
        let mut revision = revision(db, ledger)?;
        if let Some(diff) = &outcome.diff {
            if revision == MAX_SAFE_INTEGER {
                return Err(AppError::new("COUNTER_EXHAUSTED")
                    .with_details(json!({"counter":"dataRevision"})));
            }
            revision += 1;
            db.execute(
                "UPDATE ledger SET data_revision=?, updated_at=? WHERE id=?",
                params![revision, now, ledger],
            )?;
            db.execute(
                "INSERT INTO audit_event (id, ledger_id, entity_type, entity_id, action, actor, diff_json, mutation_id, created_at)
                 VALUES (?, ?, ?, ?, ?, 'local_user', ?, ?, ?)",
                params![Uuid::new_v4().to_string(), ledger, outcome.kind, entity_id, operation,
                    canonical_json(&json!(diff)), id, now],
            )?;
        }
        let result_ids = canonical_json(&json!([entity_id]));
        let result =
            json!({(outcome.kind): outcome.entity, "committedRevision":revision, "replayed":false});
        db.execute(
            "INSERT INTO mutation_receipt (id, ledger_id, operation, mutation_id, payload_hash, result_type,
                result_ids_json, result_snapshot_json, revision_at_commit, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![Uuid::new_v4().to_string(), ledger, operation, id, hash, outcome.kind,
                result_ids, canonical_json(&result), revision, now],
        )?;
        Ok(result)
    })
}

fn required_name(raw: &Value, category: bool) -> Result<String, AppError> {
    let result = text(raw, if category { 20 } else { 100 }, false, false).map_err(|code| {
        let code = match (category, code) {
            (true, "TEXT_EMPTY") => "CATEGORY_NAME_REQUIRED",
            (true, "TEXT_TOO_LONG") => "CATEGORY_NAME_TOO_LONG",
            (false, "TEXT_EMPTY") => "NAME_REQUIRED",
            (false, "TEXT_TOO_LONG") => "NAME_TOO_LONG",
            _ => code,
        };
        field_invalid("payload.name", code)
    })?;
    result.ok_or_else(AppError::unexpected)
}

fn category_icon(value: &Value) -> Result<&str, AppError> {
    value
        .as_str()
        .filter(|key| is_category_icon(key))
        .ok_or_else(|| AppError::new("ICON_INVALID").with_field("payload.iconKey", "ICON_UNKNOWN"))
}

fn check_name(db: &Connection, ledger: &str, name: &str, exclude: &str) -> Result<(), AppError> {
    if db
        .prepare("SELECT 1 FROM category WHERE ledger_id=? AND normalized_name=? AND id<>?")?
        .exists(params![ledger, name, exclude])?
    {
        return Err(AppError::new("CATEGORY_NAME_EXISTS").with_field("payload.name", "NAME_TAKEN"));
    }
    Ok(())
}

fn category_mutation(
    db: &mut Connection,
    ledger: &str,
    operation: &str,
    mutation_id: &str,
    input: &Value,
) -> Result<Value, AppError> {
    let fields = if operation == "category.update" {
        &input["patch"]
    } else {
        input
    };
    let name = fields
        .get("name")
        .map(|value| required_name(value, true))
        .transpose()?;
    let icon = fields.get("iconKey").map(category_icon).transpose()?;
    let sort_order = fields
        .get("sortOrder")
        .and_then(|value| integer(value, 0, 999_999));
    mutation(db, ledger, operation, mutation_id, input, |db, now| {
        if operation == "category.create" {
            let (count, max): (i64, i64) = db.query_row(
                "SELECT COUNT(*), COALESCE(MAX(sort_order), 0) FROM category WHERE ledger_id=?",
                [ledger],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if count >= MAX_CATEGORIES {
                return Err(AppError::new("CATEGORY_LIMIT")
                    .with_details(json!({"maxCount":MAX_CATEGORIES})));
            }
            let name = name.as_deref().ok_or_else(AppError::unexpected)?;
            let normalized = normalize_name_key(name);
            check_name(db, ledger, &normalized, "")?;
            let order = sort_order.unwrap_or_else(|| (max + 10).max(350));
            if order > 999_999 {
                return Err(field_invalid("payload.sortOrder", "SORT_ORDER_EXHAUSTED"));
            }
            let id = Uuid::new_v4().to_string();
            db.execute(
                "INSERT INTO category (id, ledger_id, name, normalized_name, icon_key, sort_order, enabled, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, 1, ?, ?)",
                params![id, ledger, name, normalized, icon, order, now, now],
            )?;
            let result = category(db, ledger, &id, "payload.id")?;
            let mut changes = diff(&Value::Null, &result, &["name", "iconKey", "sortOrder"]);
            changes.push(json!({"field":"systemKey","before":null,"after":null}));
            return Ok(Outcome::new("category", result, changes));
        }
        let id = input["id"].as_str().ok_or_else(AppError::unexpected)?;
        let current = category(db, ledger, id, "payload.id")?;
        let disable = operation == "category.disable";
        if disable && current["protected"] == true {
            return Err(AppError::new("CATEGORY_PROTECTED")
                .with_field("payload.id", "OTHER_CATEGORY_PROTECTED"));
        }
        let version = check_version(&current, &input["expectedVersion"])?;
        let mut next = current.clone();
        let old_key: String = db.query_row(
            "SELECT normalized_name FROM category WHERE id=?",
            [id],
            |r| r.get(0),
        )?;
        let normalized = name.as_deref().map(normalize_name_key);
        let next_key = normalized.as_deref().unwrap_or(&old_key);
        if let Some(name) = name.as_deref() {
            if current["name"] != name || next_key != old_key {
                check_name(db, ledger, next_key, id)?;
                next["name"] = json!(name);
            }
        }
        if let Some(icon) = icon {
            next["iconKey"] = json!(icon);
        }
        if let Some(sort_order) = sort_order {
            next["sortOrder"] = json!(sort_order);
        }
        if disable || fields["enabled"] == true {
            next["enabled"] = json!(!disable);
        }
        let changes = diff(
            &current,
            &next,
            &["name", "iconKey", "sortOrder", "enabled"],
        );
        if changes.is_empty() && next_key == old_key {
            return Ok(Outcome::new("category", current, changes));
        }
        let rows = db.execute(
            "UPDATE category SET name=?, normalized_name=?, icon_key=?, sort_order=?, enabled=?, version=version+1, updated_at=?
             WHERE ledger_id=? AND id=? AND version=? AND version<2147483647",
            params![next["name"].as_str(), next_key, next["iconKey"].as_str(), next["sortOrder"].as_i64(),
                next["enabled"].as_bool(), now, ledger, id, version],
        )?;
        if rows != 1 {
            return Err(version_error("VERSION_CONFLICT", version));
        }
        Ok(Outcome {
            kind: "category",
            entity: category(db, ledger, id, "payload.id")?,
            diff: Some(changes),
        })
    })
}

fn normalized_transaction(
    db: &Connection,
    ledger: &str,
    input: &Value,
    unchanged_category: bool,
) -> Result<Value, AppError> {
    let amount = integer(&input["amountFen"], 1, 999_999_999).ok_or_else(|| {
        AppError::new("AMOUNT_INVALID").with_field("payload.amountFen", "AMOUNT_RANGE")
    })?;
    let date = input["occurredDate"]
        .as_str()
        .filter(|date| transaction_date(date))
        .ok_or_else(|| {
            AppError::new("DATE_INVALID")
                .with_field("payload.occurredDate", "TRANSACTION_DATE_INVALID")
        })?;
    let time = input["occurredTime"].as_str();
    let precision = input["timePrecision"]
        .as_str()
        .ok_or_else(AppError::unexpected)?;
    if precision == "minute" && !time.is_some_and(valid_time) {
        return Err(AppError::new("DATE_INVALID")
            .with_field("payload.occurredTime", "OCCURRED_TIME_INVALID"));
    }
    if !precision_consistent(precision, time) {
        return Err(field_invalid(
            "payload.timePrecision",
            "PRECISION_TIME_MISMATCH",
        ));
    }
    let name = required_name(&input["name"], false)?;
    let merchant = text(&input["merchant"], 100, true, false)
        .map_err(|c| field_invalid("payload.merchant", c))?;
    let note =
        text(&input["note"], 500, true, true).map_err(|c| field_invalid("payload.note", c))?;
    let category_id = input["categoryId"]
        .as_str()
        .ok_or_else(AppError::unexpected)?;
    if !unchanged_category
        && category(db, ledger, category_id, "payload.categoryId")?["enabled"] != true
    {
        return Err(AppError::new("CATEGORY_DISABLED")
            .with_field("payload.categoryId", "CATEGORY_DISABLED"));
    }
    Ok(
        json!({"amountFen":amount, "occurredDate":date, "occurredTime":time, "timePrecision":precision,
        "name":name, "categoryId":category_id, "merchant":merchant, "note":note}),
    )
}

fn transaction_mutation(
    db: &mut Connection,
    ledger: &str,
    operation: &str,
    mutation_id: &str,
    input: &Value,
) -> Result<Value, AppError> {
    mutation(db, ledger, operation, mutation_id, input, |db, now| {
        if operation == "transaction.create" {
            let fields = normalized_transaction(db, ledger, input, false)?;
            let id = Uuid::new_v4().to_string();
            db.execute(
                r#"INSERT INTO "transaction" (id, ledger_id, amount_fen, currency, occurred_date, occurred_time,
                    time_precision, name, category_id, merchant, note, source, created_at, updated_at)
                   VALUES (?, ?, ?, 'CNY', ?, ?, ?, ?, ?, ?, ?, 'manual', ?, ?)"#,
                params![id, ledger, fields["amountFen"].as_i64(), fields["occurredDate"].as_str(),
                    fields["occurredTime"].as_str(), fields["timePrecision"].as_str(), fields["name"].as_str(),
                    fields["categoryId"].as_str(), fields["merchant"].as_str(), fields["note"].as_str(), now, now],
            )?;
            let result = transaction(db, ledger, &id)?;
            let mut changes = diff(&Value::Null, &result, TRANSACTION_KEYS);
            changes.push(json!({"field":"source","before":null,"after":"manual"}));
            return Ok(Outcome::new("transaction", result, changes));
        }
        let id = input["id"].as_str().ok_or_else(AppError::unexpected)?;
        let current = transaction(db, ledger, id)?;
        let version = check_version(&current, &input["expectedVersion"])?;
        let deleted = !current["deletedAt"].is_null();
        if operation == "transaction.update" {
            if deleted {
                return Err(reason("TRANSACTION_DELETED", "DELETED"));
            }
            let patch = &input["patch"];
            let merged = Value::Object(
                TRANSACTION_KEYS
                    .iter()
                    .map(|&key| {
                        (
                            key.to_owned(),
                            patch.get(key).unwrap_or(&current[key]).clone(),
                        )
                    })
                    .collect(),
            );
            let fields = normalized_transaction(
                db,
                ledger,
                &merged,
                merged["categoryId"] == current["categoryId"],
            )?;
            let changes = diff(&current, &fields, TRANSACTION_KEYS);
            if changes.is_empty() {
                return Ok(Outcome::new("transaction", current, changes));
            }
            let rows = db.execute(
                r#"UPDATE "transaction" SET amount_fen=?, occurred_date=?, occurred_time=?, time_precision=?, name=?,
                   category_id=?, merchant=?, note=?, version=version+1, updated_at=?
                   WHERE ledger_id=? AND id=? AND version=? AND version<2147483647"#,
                params![fields["amountFen"].as_i64(), fields["occurredDate"].as_str(), fields["occurredTime"].as_str(),
                    fields["timePrecision"].as_str(), fields["name"].as_str(), fields["categoryId"].as_str(),
                    fields["merchant"].as_str(), fields["note"].as_str(), now, ledger, id, version],
            )?;
            if rows != 1 {
                return Err(version_error("VERSION_CONFLICT", version));
            }
            return Ok(Outcome::new(
                "transaction",
                transaction(db, ledger, id)?,
                changes,
            ));
        }
        let restoring = operation == "transaction.restore";
        if restoring && !deleted {
            return Err(reason("STATE_CONFLICT", "NOT_DELETED"));
        }
        if !restoring && deleted {
            return Err(reason("TRANSACTION_DELETED", "ALREADY_DELETED"));
        }
        let rows = db.execute(
            r#"UPDATE "transaction" SET deleted_at=?, version=version+1, updated_at=?
               WHERE ledger_id=? AND id=? AND version=? AND version<2147483647"#,
            params![(!restoring).then_some(now), now, ledger, id, version],
        )?;
        if rows != 1 {
            return Err(version_error("VERSION_CONFLICT", version));
        }
        let result = transaction(db, ledger, id)?;
        let changes = diff(&current, &result, &["deletedAt"]);
        Ok(Outcome::new("transaction", result, changes))
    })
}

pub(super) fn write(
    db: &mut Connection,
    ledger: &str,
    channel: &str,
    mutation_id: &str,
    payload: &Value,
) -> Result<Value, AppError> {
    match channel {
        "category.create" | "category.update" | "category.disable" => {
            category_mutation(db, ledger, channel, mutation_id, payload)
        }
        "transaction.create"
        | "transaction.update"
        | "transaction.softDelete"
        | "transaction.restore" => transaction_mutation(db, ledger, channel, mutation_id, payload),
        _ => Err(AppError::unexpected()),
    }
}
