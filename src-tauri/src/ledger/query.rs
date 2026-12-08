use super::canonical::short_hash;
use super::now_millis;
use super::service::{revision, transaction_view};
use super::validation::{integer, normalize_text, transaction_date};
use crate::db::sqlite::reason;
use crate::envelope::AppError;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const CURSOR_TTL_MS: i64 = 5 * 60_000;
const ORDER: &str = "occurred_date DESC, occurred_time DESC NULLS LAST, created_at DESC, id ASC";

struct Filter {
    start: Option<String>,
    end: Option<String>,
    category_ids: Vec<String>,
    name: Option<String>,
    deleted: String,
}

impl Filter {
    fn parse(filter: &Value) -> Result<Self, AppError> {
        let start = filter["dateStart"].as_str();
        let end = filter["dateEnd"].as_str();
        for (date, path, end) in [
            (start, "payload.filter.dateStart", false),
            (end, "payload.filter.dateEnd", true),
        ] {
            if date.is_some_and(|date| !(transaction_date(date) || end && date == "9999-01-01")) {
                return Err(AppError::new("DATE_INVALID").with_field(path, "DATE_INVALID"));
            }
        }
        if start.zip(end).is_some_and(|(start, end)| start >= end) {
            return Err(AppError::new("RANGE_INVALID")
                .with_field("payload.filter.dateStart", "RANGE_ORDER"));
        }
        let mut ids: Vec<_> = filter["categoryIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        Ok(Self {
            start: start.map(str::to_owned),
            end: end.map(str::to_owned),
            category_ids: ids,
            name: filter["nameQuery"]
                .as_str()
                .map(normalize_text)
                .filter(|name| !name.is_empty()),
            deleted: filter["deleted"].as_str().unwrap_or("active").to_owned(),
        })
    }

    fn echo(&self) -> Value {
        json!({"dateStart":self.start, "dateEnd":self.end, "categoryIds":self.category_ids,
            "nameQuery":self.name, "deleted":self.deleted})
    }

    fn conditions(&self, ledger: &str) -> (String, Vec<SqlValue>) {
        let mut sql = String::from("ledger_id=?");
        let mut params = vec![SqlValue::from(ledger.to_owned())];
        sql.push_str(match self.deleted.as_str() {
            "active" => " AND deleted_at IS NULL",
            "deleted" => " AND deleted_at IS NOT NULL",
            _ => "",
        });
        for (date, clause) in [
            (&self.start, " AND occurred_date>=?"),
            (&self.end, " AND occurred_date<?"),
        ] {
            if let Some(date) = date {
                sql.push_str(clause);
                params.push(SqlValue::from(date.clone()));
            }
        }
        if !self.category_ids.is_empty() {
            let placeholders = vec!["?"; self.category_ids.len()].join(",");
            sql.push_str(&format!(" AND category_id IN ({placeholders})"));
            params.extend(self.category_ids.iter().cloned().map(SqlValue::from));
        }
        if let Some(name) = &self.name {
            sql.push_str(" AND instr(lower(name),?)>0");
            params.push(SqlValue::from(name.to_ascii_lowercase()));
        }
        (sql, params)
    }
}

#[derive(Serialize, Deserialize)]
struct Cursor {
    v: u8,
    e: String,
    r: i64,
    s: String,
    x: i64,
    // Date, nullable time, creation timestamp and ID form a complete keyset anchor.
    a: (String, Option<String>, String, String),
}

fn signature(key: &[u8; 32], body: &str) -> [u8; 32] {
    // HMAC-SHA256 with a 32-byte key and the SHA-256 64-byte block size.
    let mut inner = [0x36; 64];
    let mut outer = [0x5c; 64];
    for (index, byte) in key.iter().enumerate() {
        inner[index] ^= byte;
        outer[index] ^= byte;
    }
    let mut hash = Sha256::new();
    hash.update(inner);
    hash.update(body);
    let mut result = Sha256::new();
    result.update(outer);
    result.update(hash.finalize());
    result.finalize().into()
}

fn encode(cursor: &Cursor, key: &[u8; 32]) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(cursor).map_err(|_| AppError::unexpected())?;
    let body = URL_SAFE_NO_PAD.encode(bytes);
    let tag = URL_SAFE_NO_PAD.encode(signature(key, &body));
    Ok(format!("{body}.{tag}"))
}

fn decode(
    raw: &str,
    key: &[u8; 32],
    epoch: &str,
    revision: i64,
    scope: &str,
) -> Result<Cursor, AppError> {
    let invalid =
        || AppError::new("PAYLOAD_INVALID").with_field("payload.page.cursor", "CURSOR_INVALID");
    let (body, tag) = raw.split_once('.').ok_or_else(invalid)?;
    let tag = URL_SAFE_NO_PAD.decode(tag).map_err(|_| invalid())?;
    let expected = signature(key, body);
    if tag.len() != expected.len()
        || tag
            .iter()
            .zip(expected)
            .fold(0, |difference, (a, b)| difference | (*a ^ b))
            != 0
    {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(body).map_err(|_| invalid())?;
    let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if cursor.v != 1 || cursor.s != scope {
        return Err(invalid());
    }
    if now_millis() > cursor.x {
        return Err(reason("SNAPSHOT_STALE", "CURSOR_EXPIRED"));
    }
    if cursor.r != revision || cursor.e != epoch {
        return Err(reason("SNAPSHOT_STALE", "CURSOR_SCOPE_MISMATCH"));
    }
    Ok(cursor)
}

fn fetch_items(
    db: &Connection,
    conditions: &str,
    mut values: Vec<SqlValue>,
    cursor: Option<Cursor>,
    limit: i64,
) -> Result<Vec<Value>, AppError> {
    let anchor = if let Some(cursor) = cursor {
        let (date, time, created, id) = cursor.a;
        let descending = [date, time.unwrap_or_default(), created];
        values.extend(descending.iter().cloned().map(SqlValue::from));
        values.extend(descending.into_iter().chain([id]).map(SqlValue::from));
        let tuple = "(occurred_date, COALESCE(occurred_time,''), created_at)";
        format!(" AND ({tuple} < (?, ?, ?) OR ({tuple} = (?, ?, ?) AND id > ?))")
    } else {
        String::new()
    };
    values.push(SqlValue::from(limit + 1));
    let mut stmt = db.prepare(&format!(
        r#"SELECT * FROM "transaction" WHERE {conditions}{anchor} ORDER BY {ORDER} LIMIT ?"#
    ))?;
    let rows = stmt.query_map(params_from_iter(values), transaction_view)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn totals(
    db: &Connection,
    conditions: &str,
    values: &[SqlValue],
    items: &[Value],
) -> Result<(i64, String, Vec<Value>), AppError> {
    let mut groups: BTreeMap<&str, (i64, i128)> = items
        .iter()
        .filter_map(|item| item["occurredDate"].as_str())
        .map(|date| (date, (0, 0)))
        .collect();
    let mut stmt = db.prepare(&format!(
        r#"SELECT occurred_date, amount_fen FROM "transaction" WHERE {conditions}"#
    ))?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut total: i128 = 0;
    let mut count = 0_i64;
    while let Some(row) = rows.next()? {
        let date = row
            .get_ref(0)?
            .as_str()
            .map_err(|_| reason("INTEGRITY_ERROR", "TRANSACTION_DATE"))?;
        let amount = i128::from(row.get::<_, i64>(1)?);
        if !(1..=999_999_999).contains(&amount) {
            return Err(reason("INTEGRITY_ERROR", "AMOUNT_AGGREGATE_INVALID"));
        }
        total += amount;
        if total > i128::from(i64::MAX) {
            return Err(AppError::new("AMOUNT_TOTAL_OVERFLOW"));
        }
        count += 1;
        if let Some((group_count, group_sum)) = groups.get_mut(date) {
            *group_count += 1;
            *group_sum += amount;
        }
    }
    let groups = groups.into_iter().rev().map(|(date, (count, amount))| {
        json!({"date":date, "count":count, "totalFen":amount.to_string()})
    }).collect();
    Ok((count, total.to_string(), groups))
}

pub(super) fn list(
    db: &mut Connection,
    ledger: &str,
    epoch: &str,
    key: &[u8; 32],
    input: &Value,
) -> Result<Value, AppError> {
    let filter = Filter::parse(&input["filter"])?;
    let page = &input["page"];
    let limit = integer(&page["limit"], 1, 100).unwrap_or(50);
    let tx = db.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let revision = revision(&tx, ledger)?;
    let echo = filter.echo();
    let scope = short_hash(&echo, 24);
    let cursor = page["cursor"]
        .as_str()
        .map(|raw| decode(raw, key, epoch, revision, &scope))
        .transpose()?;
    let (conditions, values) = filter.conditions(ledger);
    let mut items = fetch_items(&tx, &conditions, values.clone(), cursor, limit)?;
    let next_cursor = if items.len() > limit as usize {
        items.pop();
        let last = items.last().ok_or_else(AppError::unexpected)?;
        let field = |name| {
            last[name]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(AppError::unexpected)
        };
        Some(encode(
            &Cursor {
                v: 1,
                e: epoch.into(),
                r: revision,
                s: scope,
                x: now_millis() + CURSOR_TTL_MS,
                a: (
                    field("occurredDate")?,
                    last["occurredTime"].as_str().map(str::to_owned),
                    field("createdAt")?,
                    field("id")?,
                ),
            },
            key,
        )?)
    } else {
        None
    };
    let (count, total, groups) = totals(&tx, &conditions, &values, &items)?;
    tx.commit()?;
    Ok(
        json!({"items":items, "nextCursor":next_cursor, "totalCount":count, "snapshotRevision":revision,
        "filteredTotalFen":total, "dateGroups":groups, "filterEcho":echo}),
    )
}
