pub(crate) mod validation;

use crate::candidate_schema::calendar_date;
use crate::envelope::{safe_integer, AppError, MAX_SAFE_INTEGER};
use crate::ledger::store::{
    hash_payload, map_posted_transaction, review_text, valid_review_date, LedgerStore,
};
use crate::ledger::{iso_utc, now_millis};
use crate::recognition::{
    audit_diff, find_duplicate_matches, parse_json, transaction, uuid, Scope,
    CORE_FIELDS,
};
use crate::tokens::TokenCodec;
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub(crate) const REVIEW_STATES: &[&str] = &["pending_review", "rejected", "approved", "deleted"];
pub(crate) const EDITABLE_FIELDS: &[&str] = &[
    "amountFen",
    "occurredDate",
    "occurredTime",
    "timePrecision",
    "name",
    "categoryId",
    "merchant",
    "transactionKind",
    "amountBasis",
    "groupKey",
];
pub(crate) const ACTIVITY_EVENTS: &[&str] = &["focus", "interaction", "blur", "cancel"];
const HIGH_RISK: &[&str] = &[
    "NON_EXPENSE",
    "TOTAL_DETAIL_AMBIGUOUS",
    "BLURRY",
    "INSTRUCTION_IN_IMAGE",
    "OTHER",
    "AMOUNT_AMBIGUOUS",
    "EVIDENCE_MISSING",
    "DATE_UNCERTAIN",
    "NAME_UNKNOWN",
];

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}
fn num(value: &Value) -> i64 {
    safe_integer(value, -MAX_SAFE_INTEGER, MAX_SAFE_INTEGER).unwrap_or_default()
}
fn trim(value: &str) -> &str {
    value.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
}

struct CandidateRow {
    id: String,
    job: String,
    image: String,
    hash: String,
    ordinal: i64,
    proposal: Value,
    current: Value,
    warnings: Vec<Value>,
    resolution: Value,
    version: i64,
    state: String,
    deleted: Option<String>,
    posted: Option<String>,
    created: String,
}

fn json_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, field: &str) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(field)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            row.as_ref().column_index(field).unwrap_or_default(),
            rusqlite::types::Type::Text,
            Box::new(e),
        )
    })
}

impl CandidateRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            job: row.get("job_id")?,
            image: row.get("image_asset_id")?,
            hash: row.get("prepared_hash")?,
            ordinal: row.get("ordinal")?,
            proposal: json_column(row, "proposal_json")?,
            current: json_column(row, "current_json")?,
            warnings: json_column(row, "warnings_json")?,
            resolution: json_column(row, "resolution_json")?,
            version: row.get("version")?,
            state: row.get("review_state")?,
            deleted: row.get("deleted_at")?,
            posted: row.get("posted_transaction_id")?,
            created: row.get("created_at")?,
        })
    }

    fn check_version(&self, input: &Value) -> Result<(), AppError> {
        if self.version != num(&input["expectedVersion"]) {
            return Err(AppError::new("VERSION_CONFLICT")
                .with_details(json!({"currentVersion":self.version})));
        }
        if self.version >= 2_147_483_647 {
            return Err(AppError::new("VERSION_EXHAUSTED"));
        }
        Ok(())
    }

    fn state(&self) -> &str {
        if self.deleted.is_some() {
            "deleted"
        } else {
            &self.state
        }
    }
}

fn row(c: &Scope<'_>, id: &str) -> Result<CandidateRow, AppError> {
    c.db.query_row(
        "SELECT * FROM candidate WHERE ledger_id=? AND id=?",
        params![c.ledger, id],
        CandidateRow::read,
    )
    .optional()?
    .ok_or_else(|| AppError::new("NOT_FOUND"))
}

fn group(c: &Scope<'_>, r: &CandidateRow) -> Result<Vec<CandidateRow>, AppError> {
    let mut statement = c.db.prepare("SELECT * FROM candidate WHERE ledger_id=? AND job_id=? AND id<>? AND deleted_at IS NULL ORDER BY id")?;
    let rows = statement
        .query_map(params![c.ledger, r.job, r.id], CandidateRow::read)?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

fn context_digest(p: &Value, group: &[CandidateRow]) -> String {
    let peers: Vec<_> = group
        .iter()
        .map(|g| json!({"id":g.id,"state":g.state,"deletedAt":g.deleted,"p":g.current}))
        .collect();
    hash_payload(&json!({"p":p,"group":peers}))
}

fn category(c: &Scope<'_>, p: &Value) -> Result<Value, AppError> {
    Ok(c.db.query_row("SELECT id,name,enabled,version FROM category WHERE id=? AND ledger_id=?",params![p["categoryId"].as_str(),c.ledger],|r| {
        Ok(json!({"id":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,"enabled":r.get::<_,i64>(2)?,"version":r.get::<_,i64>(3)?}))
    }).optional()?.unwrap_or(Value::Null))
}

fn review_field_errors(p: &Value, category: &Value) -> Vec<Value> {
    let mut errors = Vec::new();
    let mut add =
        |field, code, message| errors.push(json!({"field":field,"code":code,"message":message}));
    if safe_integer(&p["amountFen"], 1, 999_999_999).is_none() {
        add(
            "amountFen",
            "AMOUNT_INVALID",
            "请填写有效的正数金额，最多两位小数，上限9,999,999.99元。",
        );
    }
    if !valid_review_date(&p["occurredDate"], &p["timePrecision"], &p["occurredTime"]) {
        add(
            "occurredDate",
            "DATE_INVALID",
            "请填写1900至9998年的有效日期，并核对时间精度。",
        );
    }
    if let Err(code) = review_text(&p["name"], 100) {
        add(
            "name",
            code,
            "请填写1至100字的购买物或服务名称，不含控制字符。",
        );
    }
    if category["enabled"] != 1 {
        add(
            "categoryId",
            "CATEGORY_DISABLED",
            "请选择当前账本可用的分类。",
        );
    }
    errors
}

fn validate_posting(p: &Value, category: &Value) -> Result<Value, AppError> {
    if safe_integer(&p["amountFen"], 1, 999_999_999).is_none() {
        return Err(AppError::new("AMOUNT_INVALID").with_field("payload.amountFen", "AMOUNT_RANGE"));
    }
    if !p["occurredDate"].as_str().is_some_and(calendar_date) {
        return Err(AppError::new("DATE_INVALID")
            .with_field("payload.occurredDate", "TRANSACTION_DATE_INVALID"));
    }
    let precision = if p["timePrecision"] == "minute" {
        "minute"
    } else {
        "date"
    };
    if !valid_review_date(&p["occurredDate"], &json!(precision), &p["occurredTime"]) {
        return Err(if precision == "minute" {
            AppError::new("DATE_INVALID")
                .with_field("payload.occurredTime", "OCCURRED_TIME_INVALID")
        } else {
            AppError::new("FIELD_INVALID")
                .with_field("payload.timePrecision", "PRECISION_TIME_MISMATCH")
        });
    }
    let name = review_text(&p["name"], 100).map_err(|code| {
        AppError::new("FIELD_INVALID").with_field(
            "payload.name",
            match code {
                "TEXT_EMPTY" => "NAME_REQUIRED",
                "TEXT_TOO_LONG" => "NAME_TOO_LONG",
                _ => code,
            },
        )
    })?;
    let merchant =
        if p["merchant"].is_null() || p["merchant"].as_str().is_some_and(|s| trim(s).is_empty()) {
            None
        } else {
            Some(review_text(&p["merchant"], 100).map_err(|code| {
                AppError::new("FIELD_INVALID").with_field("payload.merchant", code)
            })?)
        };
    if category.is_null() {
        return Err(
            AppError::new("NOT_FOUND").with_field("payload.categoryId", "CATEGORY_NOT_FOUND")
        );
    }
    if category["enabled"] != 1 {
        return Err(AppError::new("CATEGORY_DISABLED")
            .with_field("payload.categoryId", "CATEGORY_DISABLED"));
    }
    Ok(
        json!({"amountFen":p["amountFen"],"occurredDate":p["occurredDate"],"occurredTime":p["occurredTime"],
        "timePrecision":precision,"name":name,"categoryId":p["categoryId"],"merchant":merchant}),
    )
}

fn warning_key(w: &Value) -> String {
    format!("{}:{}", text(&w["code"]), text(&w["field"]))
}
fn known_basis(p: &Value) -> bool {
    matches!(
        p["amountBasis"].as_str(),
        Some("paid_total" | "line_payment")
    )
}

fn view(c: &Scope<'_>, r: &CandidateRow) -> Result<Value, AppError> {
    let p = &r.current;
    let group = group(c, r)?;
    let category = category(c, p)?;
    let context_digest = context_digest(p, &group);
    let duplicates = find_duplicate_matches(c, &r.id, &r.job, &r.image, &r.hash, p)?;
    let duplicate_digest = hash_payload(&json!(duplicates.fingerprint));
    let missing: Vec<_> = CORE_FIELDS
        .iter()
        .copied()
        .filter(|f| p[*f].is_null() || p[*f].as_str().is_some_and(|s| trim(s).is_empty()))
        .collect();
    let field_errors = review_field_errors(p, &category);
    let mut reasons = Vec::new();
    if !missing.is_empty() {
        reasons.push("REVIEW_INCOMPLETE".to_owned());
    }
    if let Err(error) = validate_posting(p, &category) {
        reasons.push(error.code().to_owned());
    }
    if p["transactionKind"] != "expense" {
        reasons.push("NON_EXPENSE".to_owned());
    }
    let peers = group.iter().filter(|g| g.state != "rejected");
    if !known_basis(p)
        || (p["amountBasis"] == "paid_total" && peers.clone().count() > 0)
        || (p["amountBasis"] == "line_payment"
            && peers
                .clone()
                .any(|g| g.current["amountBasis"] == "paid_total"))
    {
        reasons.push("TOTAL_DETAIL_AMBIGUOUS".to_owned());
    }
    let mut resolved = Vec::new();
    for w in &r.warnings {
        let key = warning_key(w);
        if r.resolution["warnings"][&key] == context_digest {
            resolved.push(key);
        } else {
            let reason = format!("WARNING:{key}");
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
    }
    let duplicate_resolution = if r.resolution["duplicate"]["digest"] == duplicate_digest {
        r.resolution["duplicate"]["decision"].clone()
    } else {
        Value::Null
    };
    if !duplicates.items.is_empty() && duplicate_resolution != "distinct" {
        reasons.push("DUPLICATE_UNRESOLVED".to_owned());
    }
    let completed =
        c.db.query_row(
            "SELECT status FROM import_job WHERE id=? AND ledger_id=?",
            params![r.job, c.ledger],
            |r| r.get::<_, String>(0),
        )
        .optional()?;
    if completed.as_deref() != Some("completed") {
        reasons.push("STATE_CONFLICT".to_owned());
    }
    let high_risk = duplicates.items.iter().any(|m| m["basis"] == "exact_hash")
        || r.proposal["transactionKind"] != "expense"
        || ["amountFen", "occurredDate", "name"]
            .iter()
            .any(|&f| r.proposal[f].is_null())
        || r.warnings
            .iter()
            .any(|w| HIGH_RISK.contains(&text(&w["code"])));
    let digest = hash_payload(
        &json!({"id":r.id,"version":r.version,"p":p,"category":category,
        "blockingReasons":reasons,"duplicateDigest":duplicate_digest,"resolution":r.resolution,"contextDigest":context_digest}),
    );
    Ok(
        json!({"id":r.id,"version":r.version,"jobId":r.job,"imageAssetId":r.image,"preparedHash":r.hash,"ordinal":r.ordinal,
        "proposal":r.proposal,"current":p,"missingFields":missing,"warnings":r.warnings,
        "duplicateDetails":duplicates.details,"duplicateMatches":duplicates.items,
        "reviewState":r.state(),"deletedAt":r.deleted,"postedTransactionId":r.posted,
        "excludedByDefault":p["transactionKind"]!="expense","createdAt":r.created,"fieldErrors":field_errors,
        "blocking":!reasons.is_empty(),"blockingReasons":reasons,"resolvedWarnings":resolved,
        "duplicateResolution":duplicate_resolution,"highRisk":high_risk,"reviewDigest":digest}),
    )
}

fn reason(value: &Value) -> Result<String, AppError> {
    review_text(value, 500).map_err(|_| AppError::new("FIELD_INVALID"))
}

fn event(
    c: &Scope<'_>,
    r: &CandidateRow,
    action: &str,
    after: &Value,
    reason: &str,
    mutation: &str,
    tx: Option<&str>,
    now: &str,
) -> Result<(), AppError> {
    let before = json!({"current":r.current,"state":r.state,"resolution":r.resolution});
    c.db.execute("INSERT INTO review_event(id,ledger_id,candidate_id,action,before_json,after_json,reason,mutation_id,transaction_id,created_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
        params![uuid(),c.ledger,r.id,action,before.to_string(),after.to_string(),reason,mutation,tx,now])?;
    Ok(())
}

#[derive(Default)]
pub(crate) struct ReviewService {
    preview_codec: TokenCodec,
}

impl ReviewService {
    pub(crate) fn list(
        &self,
        ledger: &mut LedgerStore,
        codec: &TokenCodec,
        input: &Value,
    ) -> Result<Value, AppError> {
        transaction(ledger, false, |c| {
            let mut states: Vec<_> = input["reviewStates"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            states.sort_unstable();
            states.dedup();
            let filter = json!({"jobId":input["jobId"],"reviewStates":states});
            let states = json!(states).to_string();
            let job_id = input["jobId"].as_str();
            let page = &input["page"];
            let revision = c.revision()?;
            let offset = codec.offset(c, page, &filter, revision)?;
            const FILTER: &str = "ledger_id=?1 AND (?2 IS NULL OR job_id=?2) AND (json_array_length(?3)=0 OR (CASE WHEN deleted_at IS NOT NULL THEN 'deleted' ELSE review_state END) IN (SELECT value FROM json_each(?3)))";
            let total: i64 = c.db.query_row(
                &format!("SELECT count(*) FROM candidate WHERE {FILTER}"),
                params![c.ledger, job_id, states],
                |r| r.get(0),
            )?;
            let mut query = c.db.prepare(&format!("SELECT * FROM candidate WHERE {FILTER} ORDER BY created_at DESC,job_id,ordinal,id LIMIT ?4 OFFSET ?5"))?;
            let items = query
                .query_map(
                    params![c.ledger, job_id, states, num(&page["limit"]), offset],
                    CandidateRow::read,
                )?
                .map(|r| view(c, &r?))
                .collect::<Result<_, _>>()?;
            let mut result = codec.page(c, &filter, revision, offset, total, items);
            for &state in REVIEW_STATES {
                let count: i64 = c.db.query_row("SELECT count(*) FROM candidate WHERE ledger_id=?1 AND (?2 IS NULL OR job_id=?2) AND (CASE WHEN deleted_at IS NOT NULL THEN 'deleted' ELSE review_state END)=?3",params![c.ledger,job_id,state],|r|r.get(0))?;
                result["counts"][state] = json!(count);
            }
            Ok(result)
        })
    }

    pub(crate) fn mutate(
        &self,
        ledger: &mut LedgerStore,
        op: &str,
        input: &Value,
        mutation: &str,
    ) -> Result<Value, AppError> {
        let digest = hash_payload(input);
        let result = transaction(ledger, true, |c| {
            if let Some(mut replay) = c.receipt(op, mutation, &digest)? {
                replay["replayed"] = json!(true);
                return Ok(replay);
            }
            let now_ms = now_millis();
            let now = iso_utc(now_ms);
            let revision = c.revision()?;
            let result = match op {
                "candidate.approve" => self.approve(c, input, mutation, revision, now_ms, &now)?,
                "candidate.update" => update(c, input, mutation, &now)?,
                "candidate.reject" => reject(c, input, mutation, &now)?,
                "candidate.delete" | "candidate.restore" => {
                    lifecycle(c, input, mutation, op, revision, &now)?
                }
                _ => return Err(AppError::unexpected()),
            };
            complete_review_sessions(c, &now)?;
            let revision = if result["alreadyApproved"] == true {
                revision
            } else {
                c.bump(revision, &now)?
            };
            c.save_receipt(op, mutation, &digest, &result, revision, &now)?;
            Ok(result)
        })?;
        if op == "candidate.approve" {
            ledger.settle_review_achievements();
        }
        Ok(result)
    }
}

fn validate_edit(c: &Scope<'_>, p: &mut Value) -> Result<(), AppError> {
    if !p["amountFen"].is_null() && safe_integer(&p["amountFen"], 1, 999_999_999).is_none() {
        return Err(AppError::new("AMOUNT_INVALID"));
    }
    if let Some(amount) = safe_integer(&p["amountFen"], 1, 999_999_999) {
        p["amountFen"] = json!(amount);
    }
    let valid_date = if p["timePrecision"] == "unknown" {
        p["occurredDate"].is_null() && p["occurredTime"].is_null()
    } else {
        valid_review_date(&p["occurredDate"], &p["timePrecision"], &p["occurredTime"])
    };
    if !valid_date {
        return Err(AppError::new("DATE_INVALID"));
    }
    for key in ["name", "merchant"] {
        if !p[key].is_null() {
            p[key] = json!(review_text(&p[key], 100).map_err(|_| AppError::new("FIELD_INVALID"))?);
        }
    }
    if !p["categoryId"].is_null() && category(c, p)?["enabled"] != 1 {
        return Err(AppError::new("CATEGORY_DISABLED"));
    }
    Ok(())
}

fn update(c: &Scope<'_>, input: &Value, mutation: &str, now: &str) -> Result<Value, AppError> {
    let r = row(c, text(&input["id"]))?;
    r.check_version(input)?;
    let reason = reason(&input["reason"])?;
    let action = text(&input["action"]);
    let desired = if action == "reopen" {
        "rejected"
    } else {
        "pending_review"
    };
    if r.state() != desired {
        return Err(AppError::new("STATE_CONFLICT"));
    }
    let mut current = r.current.clone();
    let mut resolution = r.resolution.clone();
    match action {
        "edit" => {
            for (field, value) in input["patch"].as_object().into_iter().flatten() {
                current[field] = value.clone();
            }
            validate_edit(c, &mut current)?;
            resolution = json!({"warnings":{}});
        }
        "reopen" => resolution = json!({"warnings":{}}),
        "resolve_duplicate" | "resolve_warning" => {
            let before = view(c, &r)?;
            if input["reviewDigest"] != before["reviewDigest"] {
                return Err(AppError::new("REVIEW_STALE"));
            }
            if action == "resolve_duplicate" {
                let matches =
                    find_duplicate_matches(c, &r.id, &r.job, &r.image, &r.hash, &current)?;
                resolution["duplicate"] = json!({"decision":input["duplicateResolution"],"digest":hash_payload(&json!(matches.fingerprint))});
            } else {
                let warning = r
                    .warnings
                    .iter()
                    .find(|w| w["code"] == input["warningCode"] && w["field"] == input["field"])
                    .ok_or_else(|| AppError::new("FIELD_INVALID"))?;
                validate_posting(&current, &category(c, &current)?)?;
                if current["transactionKind"] != "expense" {
                    return Err(AppError::new("NON_EXPENSE"));
                }
                if !known_basis(&current)
                    || before["blockingReasons"]
                        .as_array()
                        .is_some_and(|a| a.contains(&json!("TOTAL_DETAIL_AMBIGUOUS")))
                {
                    return Err(AppError::new("REVIEW_INCOMPLETE"));
                }
                resolution["warnings"][warning_key(warning)] =
                    json!(context_digest(&current, &group(c, &r)?));
            }
        }
        _ => return Err(AppError::unexpected()),
    }
    c.db.execute("UPDATE candidate SET current_json=?,resolution_json=?,review_state='pending_review',version=version+1,updated_at=? WHERE id=? AND version=?",
        params![current.to_string(),resolution.to_string(),now,r.id,r.version])?;
    let after = view(c, &row(c, &r.id)?)?;
    c.db.execute("UPDATE candidate SET missing_json=?,duplicates_json=?,blocking=?,excluded_by_default=? WHERE id=?",
        params![after["missingFields"].to_string(),after["duplicateMatches"].to_string(),after["blocking"].as_bool(),after["excludedByDefault"].as_bool(),r.id])?;
    event(
        c,
        &r,
        action,
        &json!({"current":current,"resolution":resolution,"state":after["reviewState"]}),
        &reason,
        mutation,
        None,
        now,
    )?;
    Ok(after)
}

fn reject(c: &Scope<'_>, input: &Value, mutation: &str, now: &str) -> Result<Value, AppError> {
    let r = row(c, text(&input["id"]))?;
    r.check_version(input)?;
    if r.state() != "pending_review" {
        return Err(AppError::new("STATE_CONFLICT"));
    }
    let reason = reason(&input["reason"])?;
    c.db.execute("UPDATE candidate SET review_state='rejected',resolution_json='{}',version=version+1,updated_at=? WHERE id=? AND version=?",params![now,r.id,r.version])?;
    event(
        c,
        &r,
        "reject",
        &json!({"state":"rejected"}),
        &reason,
        mutation,
        None,
        now,
    )?;
    view(c, &row(c, &r.id)?)
}

fn lifecycle(
    c: &Scope<'_>,
    input: &Value,
    mutation: &str,
    op: &str,
    revision: i64,
    now: &str,
) -> Result<Value, AppError> {
    let r = row(c, text(&input["id"]))?;
    r.check_version(input)?;
    let restoring = op == "candidate.restore";
    if r.state != "pending_review" || r.posted.is_some() || r.deleted.is_some() != restoring {
        return Err(AppError::new("STATE_CONFLICT"));
    }
    let updated = c.db.execute("UPDATE candidate SET deleted_at=?,resolution_json='{}',version=version+1,updated_at=? WHERE ledger_id=? AND id=? AND version=? AND review_state='pending_review' AND posted_transaction_id IS NULL AND deleted_at IS ?",
        params![(!restoring).then_some(now),now,c.ledger,r.id,r.version,r.deleted])?;
    if updated != 1 {
        return Err(AppError::new("VERSION_CONFLICT"));
    }
    c.db.execute("INSERT INTO candidate_lifecycle_event(id,ledger_id,candidate_id,action,mutation_id,before_version,after_version,created_at) VALUES(?,?,?,?,?,?,?,?)",
        params![uuid(),c.ledger,r.id,if restoring {"restore"} else {"delete"},mutation,r.version,r.version+1,now])?;
    Ok(json!({"candidate":view(c,&row(c,&r.id)?)?,"replayed":false,"committedRevision":revision+1}))
}

fn transaction_view(c: &Scope<'_>, id: &str) -> Result<Value, AppError> {
    c.db.query_row(
        r#"SELECT * FROM "transaction" WHERE id=? AND ledger_id=?"#,
        params![id, c.ledger],
        map_posted_transaction,
    )
    .optional()?
    .ok_or_else(|| AppError::new("INTEGRITY_ERROR"))
}

fn with_fields(mut error: AppError, candidate: &Value) -> AppError {
    for field in candidate["fieldErrors"].as_array().into_iter().flatten() {
        error = error.with_field(
            &format!("payload.{}", text(&field["field"])),
            text(&field["code"]),
        );
    }
    error
}

fn eligible(c: &Scope<'_>, item: &Value, batch: bool) -> Result<(CandidateRow, Value), AppError> {
    let r = row(c, text(&item["id"]))?;
    r.check_version(item)?;
    let v = view(c, &r)?;
    let confirmation = &item["confirmation"];
    if r.state() != "pending_review" {
        return Err(AppError::new("STATE_CONFLICT"));
    }
    if num(&confirmation["confirmedVersion"]) != r.version
        || confirmation["reviewDigest"] != v["reviewDigest"]
    {
        return Err(with_fields(
            AppError::new("REVIEW_STALE").with_details(json!({"affectedIds":[r.id]})),
            &v,
        ));
    }
    if ["amount", "date", "name", "category"]
        .into_iter()
        .any(|key| confirmation[key] != true)
        || (batch && v["highRisk"] == true)
    {
        return Err(AppError::new("REVIEW_INCOMPLETE"));
    }
    if v["fieldErrors"]
        .as_array()
        .is_some_and(|fields| !fields.is_empty())
    {
        return Err(with_fields(AppError::new("REVIEW_INCOMPLETE"), &v));
    }
    if v["blocking"] == true {
        let reasons = v["blockingReasons"]
            .as_array()
            .ok_or_else(AppError::unexpected)?;
        let code = if reasons.contains(&json!("NON_EXPENSE")) {
            "NON_EXPENSE"
        } else if reasons.contains(&json!("DUPLICATE_UNRESOLVED")) {
            "DUPLICATE_UNRESOLVED"
        } else {
            "REVIEW_INCOMPLETE"
        };
        return Err(AppError::new(code));
    }
    c.prepared(&r.image, &r.hash)?;
    Ok((r, v))
}

impl ReviewService {
    pub(crate) fn preview(
        &self,
        ledger: &mut LedgerStore,
        input: &Value,
    ) -> Result<Value, AppError> {
        let items = input["items"].as_array().ok_or_else(AppError::unexpected)?;
        transaction(ledger, false, |c| {
            let mut accepted = Vec::new();
            let mut excluded = Vec::new();
            let mut selected = Vec::new();
            let mut fen = 0;
            for item in items {
                match eligible(c, item, true) {
                    Ok((_, candidate)) => {
                        fen += num(&candidate["current"]["amountFen"]);
                        accepted.push(candidate);
                        selected.push(item);
                    }
                    Err(err) => excluded.push(json!({"id":item["id"],"reasons":[err.code()]})),
                }
            }
            let total = fen.to_string();
            let revision = c.revision()?;
            let token = (!accepted.is_empty()).then(|| {
                self.preview_codec.sign(&json!({
                "v":1,"x":now_millis()+60_000,"epoch":c.epoch,"ledger":c.ledger,"revision":revision,
                "owner":null,"items":selected,"totalFen":total
            }))
            });
            Ok(
                json!({"eligible":accepted,"excluded":excluded,"count":accepted.len(),"totalFen":total,"previewToken":token}),
            )
        })
    }

    fn approve(
        &self,
        c: &Scope<'_>,
        input: &Value,
        mutation: &str,
        revision: i64,
        now_ms: i64,
        now: &str,
    ) -> Result<Value, AppError> {
        let batch = input["mode"] == "commit";
        let token;
        let items = if batch {
            token = self
                .preview_codec
                .verify(text(&input["previewToken"]), 200_000, now_ms)?;
            if token["epoch"] != c.epoch
                || token["ledger"] != c.ledger
                || token["revision"] != revision
                || !token["owner"].is_null()
            {
                return Err(AppError::new("REVIEW_STALE"));
            }
            token["items"]
                .as_array()
                .filter(|items| (1..=100).contains(&items.len()))
                .ok_or_else(|| AppError::new("PAYLOAD_INVALID"))?
                .as_slice()
        } else {
            let r = row(c, text(&input["id"]))?;
            if r.state == "approved" {
                let posted = r
                    .posted
                    .as_deref()
                    .ok_or_else(|| AppError::new("INTEGRITY_ERROR"))?;
                let t = transaction_view(c, posted)?;
                if t["sourceCandidateId"] != r.id {
                    return Err(AppError::new("INTEGRITY_ERROR"));
                }
                return Ok(
                    json!({"transactions":[t],"candidateIds":[r.id],"count":1,"totalFen":t["amountFen"].to_string(),
                    "alreadyApproved":true,"replayed":false}),
                );
            }
            std::slice::from_ref(input)
        };
        let verified = items
            .iter()
            .map(|item| {
                let (r, _) = eligible(c, item, batch)?;
                let fields = validate_posting(&r.current, &category(c, &r.current)?)?;
                Ok::<_, AppError>((r, fields, &item["confirmation"]))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut transactions = Vec::new();
        let mut ids = Vec::new();
        let mut total = 0;
        for (r, fields, confirmation) in verified {
            let id = uuid();
            let amount = num(&fields["amountFen"]);
            c.db.execute(r#"INSERT INTO "transaction"(id,ledger_id,amount_fen,currency,occurred_date,occurred_time,time_precision,name,category_id,merchant,note,source,source_candidate_id,review_candidate_id,deleted_at,version,created_at,updated_at)
                VALUES(?,?,?,'CNY',?,?,?,?,?,?,NULL,'ai',?,?,NULL,1,?,?)"#,
                params![id,c.ledger,amount,text(&fields["occurredDate"]),fields["occurredTime"].as_str(),
                    text(&fields["timePrecision"]),text(&fields["name"]),text(&fields["categoryId"]),fields["merchant"].as_str(),
                    r.id,r.id,now,now])?;
            event(
                c,
                &r,
                "approve",
                &json!({"state":"approved","transactionId":id,"confirmation":confirmation}),
                "用户逐项核对并确认入账",
                mutation,
                Some(&id),
                now,
            )?;
            let changed = c.db.execute("UPDATE candidate SET review_state='approved',posted_transaction_id=?,version=version+1,updated_at=? WHERE id=? AND version=? AND review_state='pending_review' AND deleted_at IS NULL",
                params![id,now,r.id,r.version])?;
            if changed != 1 {
                return Err(AppError::new("VERSION_CONFLICT"));
            }
            c.db.execute(
                "INSERT INTO review_posting(candidate_id,transaction_id) VALUES(?,?)",
                params![r.id, id],
            )?;
            transactions.push(transaction_view(c, &id)?);
            ids.push(r.id);
            total += amount;
        }
        Ok(
            json!({"transactions":transactions,"candidateIds":ids,"count":ids.len(),"totalFen":total.to_string(),
            "alreadyApproved":false,"replayed":false}),
        )
    }
}

struct ActivityAudit {
    seq: i64,
    job: String,
    action: String,
    values: Map<String, Value>,
}

fn activity_audits(c: &Scope<'_>, job_id: Option<&str>) -> Result<Vec<ActivityAudit>, AppError> {
    let mut statement = c.db.prepare("SELECT rowid,entity_id,action,diff_json FROM audit_event WHERE ledger_id=?1 AND (?2 IS NULL OR entity_id=?2) AND action IN('review.activity','review.completed') ORDER BY rowid")?;
    let mut rows = statement.query(params![c.ledger, job_id])?;
    let mut result = Vec::new();
    while let Some(r) = rows.next()? {
        let raw: String = r.get(3)?;
        let diff = parse_json(&raw)?;
        let values: Map<String, Value> = diff
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| {
                d["field"]
                    .as_str()
                    .map(|field| (field.to_owned(), d["after"].clone()))
            })
            .collect();
        if values.get("epoch").is_some_and(|epoch| epoch == c.epoch) {
            result.push(ActivityAudit {
                seq: r.get(0)?,
                job: r.get(1)?,
                action: r.get(2)?,
                values,
            });
        }
    }
    Ok(result)
}

fn review_event_end(c: &Scope<'_>) -> Result<i64, AppError> {
    Ok(c.db
        .query_row("SELECT coalesce(max(rowid),0) FROM review_event", [], |r| {
            r.get(0)
        })?)
}

fn complete_review_sessions(c: &Scope<'_>, now: &str) -> Result<(), AppError> {
    let jobs = c.job_ids("SELECT j.id FROM import_job j WHERE j.ledger_id=? AND EXISTS(SELECT 1 FROM candidate WHERE job_id=j.id) AND NOT EXISTS(SELECT 1 FROM candidate WHERE job_id=j.id AND review_state='pending_review')",[c.ledger])?;
    for id in jobs {
        let audits = activity_audits(c, Some(&id))?;
        if audits.iter().any(|a| a.action == "review.completed") {
            continue;
        }
        if let Some(first) = audits.iter().find(|a| a.action == "review.activity") {
            c.audit(
                Some(&id),
                "review.completed",
                "local_user",
                &audit_diff(&[
                    ("epoch", json!(c.epoch)),
                    ("sessionId", first.values["sessionId"].clone()),
                    ("reviewEventEnd", json!(review_event_end(c)?)),
                ]),
                None,
                now,
            )?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct ReviewActivityService {
    live: HashMap<String, LiveActivity>,
}
struct LiveActivity {
    last: i64,
    focused: bool,
    epoch: String,
}

impl ReviewActivityService {
    pub(crate) fn record(
        &mut self,
        ledger: &mut LedgerStore,
        input: &Value,
        now: i64,
    ) -> Result<Value, AppError> {
        let id = text(&input["jobId"]);
        let event = text(&input["event"]);
        let next = transaction(ledger, true, |c| {
            let audits = activity_audits(c, Some(id))?;
            if audits.iter().any(|a| a.action == "review.completed") {
                return Ok(None);
            }
            if !c
                .db
                .prepare("SELECT id FROM import_job WHERE ledger_id=? AND id=?")?
                .exists(params![c.ledger, id])?
            {
                return Err(AppError::new("NOT_FOUND"));
            }
            let active = self
                .live
                .get(id)
                .filter(|live| live.focused && live.epoch == c.epoch)
                .map_or(0, |live| now.saturating_sub(live.last).clamp(0, 60_000));
            let first = audits.first();
            let session = first.map_or_else(|| json!(uuid()), |a| a.values["sessionId"].clone());
            let start = match first {
                Some(a) => num(&a.values["reviewEventStart"]),
                None => review_event_end(c)?,
            };
            c.audit(
                Some(id),
                "review.activity",
                "local_user",
                &audit_diff(&[
                    ("sessionId", session),
                    ("event", json!(event)),
                    ("activeMs", json!(active)),
                    ("epoch", json!(c.epoch)),
                    ("reviewEventStart", json!(start)),
                ]),
                None,
                &iso_utc(now),
            )?;
            Ok(Some(LiveActivity {
                last: now,
                focused: matches!(event, "focus" | "interaction"),
                epoch: c.epoch.to_owned(),
            }))
        })?;
        if let Some(next) = next {
            self.live.insert(id.to_owned(), next);
        } else {
            self.live.remove(id);
        }
        Ok(json!({"recorded":true}))
    }

    pub(crate) fn metrics(
        ledger: &mut LedgerStore,
        job_id: Option<&str>,
    ) -> Result<Value, AppError> {
        transaction(ledger, false, |c| {
            let events = activity_audits(c, job_id)?;
            let jobs = c.job_ids("SELECT id FROM import_job WHERE ledger_id=?1 AND (?2 IS NULL OR id=?2) ORDER BY created_at,id",params![c.ledger,job_id])?;
            let mut sessions = Vec::new();
            let (mut collected, mut complete, mut active, mut incomplete_ms) = (0, 0, 0, 0);
            for id in jobs {
                let completion = events
                    .iter()
                    .find(|a| a.job == id && a.action == "review.completed");
                let edges: Vec<_> = events
                    .iter()
                    .filter(|a| {
                        a.job == id
                            && a.action == "review.activity"
                            && completion.is_none_or(|end| a.seq < end.seq)
                    })
                    .collect();
                let (unprocessed,deleted): (i64,i64) = c.db.query_row(
                    "SELECT coalesce(sum(review_state='pending_review'),0),coalesce(sum(deleted_at IS NOT NULL),0) FROM candidate WHERE ledger_id=? AND job_id=?",
                    params![c.ledger,id],|r|Ok((r.get(0)?,r.get(1)?)))?;
                let mut session = json!({"jobId":id,"collected":false,"sessionId":null,"completed":completion.is_some(),
                    "activeMs":null,"substantiveEdits":null,"missingFills":null,"byField":null,"rejected":null,"reopened":null,
                    "cancelled":null,"unprocessed":unprocessed,"deletedCount":deleted});
                if let Some(first) = edges.first() {
                    let end = completion.map_or(i64::MAX, |e| num(&e.values["reviewEventEnd"]));
                    let start = num(&first.values["reviewEventStart"]);
                    let metrics = session_edits(c, &id, start, end)?;
                    let ms: i64 = edges.iter().map(|a| num(&a.values["activeMs"])).sum();
                    session["collected"] = json!(true);
                    session["sessionId"] = first.values["sessionId"].clone();
                    session["activeMs"] = json!(ms);
                    session["cancelled"] = json!(edges
                        .iter()
                        .filter(|a| a.values["event"] == "cancel")
                        .count());
                    session
                        .as_object_mut()
                        .ok_or_else(AppError::unexpected)?
                        .extend(metrics);
                    collected += 1;
                    active += ms;
                    if completion.is_some() {
                        complete += 1;
                    } else {
                        incomplete_ms += ms;
                    }
                }
                sessions.push(session);
            }
            Ok(
                json!({"collected":collected>0,"completedSessions":complete,"incompleteSessions":collected-complete,
                "uncollectedJobs":sessions.len()-collected,"activeMs":(collected>0).then_some(active),
                "incompleteActiveMs":(collected>0).then_some(incomplete_ms),"sessions":sessions,
                "timing":"focus and real interaction edges; idle after 60 seconds; no extrapolation after crash",
                "cost":{"currency":"CNY","actual":null,"estimated":null,"source":null},"inferenceTimeIsHumanTime":false}),
            )
        })
    }
}

fn session_edits(
    c: &Scope<'_>,
    job_id: &str,
    start: i64,
    end: i64,
) -> Result<Map<String, Value>, AppError> {
    let mut statement = c.db.prepare("SELECT e.action,e.before_json,e.after_json FROM review_event e JOIN candidate c ON c.id=e.candidate_id WHERE e.ledger_id=? AND c.job_id=? AND e.rowid>? AND e.rowid<=? ORDER BY e.rowid")?;
    let mut rows = statement.query(params![c.ledger, job_id, start, end])?;
    let (mut edits, mut fills, mut rejected, mut reopened) = (0, 0, 0, 0);
    let mut by_field = HashMap::<&str, i64>::new();
    while let Some(r) = rows.next()? {
        match r.get::<_, String>(0)?.as_str() {
            "reject" => rejected += 1,
            "reopen" => reopened += 1,
            "edit" => {
                let before: Value = json_column(r, "before_json")?;
                let after: Value = json_column(r, "after_json")?;
                for &field in EDITABLE_FIELDS {
                    if before["current"].get(field) != after["current"].get(field) {
                        edits += 1;
                        *by_field.entry(field).or_default() += 1;
                        if before["current"].get(field) == Some(&Value::Null)
                            && after["current"].get(field) != Some(&Value::Null)
                        {
                            fills += 1;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(Map::from_iter([
        ("substantiveEdits".into(), json!(edits)),
        ("missingFills".into(), json!(fills)),
        ("byField".into(), json!(by_field)),
        ("rejected".into(), json!(rejected)),
        ("reopened".into(), json!(reopened)),
    ]))
}
