use super::canonical::hash_payload;
use super::civil_date;
use super::service::revision;
use super::store::LedgerContext;
use super::validation::{id_like, integer, transaction_date, MAX_SAFE_INTEGER};
use crate::db::sqlite::reason;
use crate::envelope::{AppError, ChannelRule};
use rusqlite::{params_from_iter, Connection, TransactionBehavior};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const MAX_TOTAL_FEN: u128 = i64::MAX as u128;
const DAY_MS: i64 = 86_400_000;
const SHANGHAI_OFFSET_MS: i64 = 8 * 3_600_000;

pub(super) fn shanghai_today_from_ms(now_ms: i64) -> String {
    let days = now_ms.div_euclid(DAY_MS);
    civil_date(days + (now_ms.rem_euclid(DAY_MS) + SHANGHAI_OFFSET_MS) / DAY_MS)
}

pub(super) fn day_number(date: &str) -> Option<i64> {
    let [a, b, c, d, b'-', e, f, b'-', g, h] = *date.as_bytes() else {
        return None;
    };
    let digits = |bytes: &[u8]| {
        bytes.iter().try_fold(0_i64, |value, &byte| {
            byte.is_ascii_digit()
                .then(|| value * 10 + i64::from(byte - b'0'))
        })
    };
    let mut year = digits(&[a, b, c, d])?;
    let month = digits(&[e, f])?;
    let day = digits(&[g, h])?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    year -= i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_in_era = year.rem_euclid(400);
    let march_month = (month + 9) % 12;
    let day_in_year = (153 * march_month + 2) / 5 + day - 1;
    let days = era * 146_097 + year_in_era * 365 + year_in_era / 4 - year_in_era / 100
        + day_in_year
        - 719_468;
    (civil_date(days) == date).then_some(days)
}

fn calendar_shift(date: &str, days: i64) -> String {
    civil_date(day_number(date).expect("date is a calendar date") + days)
}

fn calendar_days(start: &str, end: &str) -> i64 {
    day_number(end).expect("end is a calendar date")
        - day_number(start).expect("start is a calendar date")
}

fn period_range(period: &str, anchor: &str) -> Result<(String, String), AppError> {
    if !transaction_date(anchor) {
        return Err(AppError::new("DATE_INVALID"));
    }
    let (start, end) = match period {
        "week" => {
            let monday_offset = (day_number(anchor).expect("validated anchor") + 3).rem_euclid(7);
            let start = calendar_shift(anchor, -monday_offset);
            let end = calendar_shift(&start, 7);
            (start, end)
        }
        "month" => {
            let start = format!("{}-01", &anchor[..7]);
            let next = calendar_shift(&start, 32);
            let end = format!("{}-01", &next[..7]);
            (start, end)
        }
        "year" => {
            let year = anchor[..4].parse::<u32>().expect("validated year");
            (format!("{year}-01-01"), format!("{}-01-01", year + 1))
        }
        _ => return Err(AppError::new("RANGE_INVALID")),
    };
    if start.as_str() < "1900-01-01" || end.as_str() > "9999-01-01" {
        return Err(AppError::new("RANGE_INVALID"));
    }
    Ok((start, end))
}

fn checked_total<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<u128, AppError> {
    let overflow = || AppError::new("AMOUNT_TOTAL_OVERFLOW");
    values.into_iter().try_fold(0_u128, |total, value| {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(reason("INTEGRITY_ERROR", "AMOUNT_AGGREGATE_INVALID"));
        }
        let amount = value.parse::<u128>().map_err(|_| overflow())?;
        total
            .checked_add(amount)
            .filter(|&n| n <= MAX_TOTAL_FEN)
            .ok_or_else(overflow)
    })
}

fn rounded_ratio(numerator: u128, denominator: u128) -> String {
    let value = if denominator == 0 {
        0
    } else {
        (numerator * 2 + denominator) / (denominator * 2)
    };
    format!("{}.{:02}", value / 100, value % 100)
}

pub(crate) fn channel_rule(channel: &str) -> Option<ChannelRule> {
    let required_keys: &[&str] = match channel {
        "statistics.series" | "statistics.summary" => {
            &["period", "anchorDate", "categoryIds", "snapshotRevision"]
        }
        "statistics.topTransactions" => &[
            "period",
            "anchorDate",
            "categoryIds",
            "snapshotRevision",
            "pointDate",
        ],
        "statistics.topCategories" => &[
            "period",
            "anchorDate",
            "categoryIds",
            "snapshotRevision",
            "pointMonth",
        ],
        _ => return None,
    };
    Some(ChannelRule {
        allow_null_epoch: false,
        require_mutation_id: false,
        required_keys,
        optional_keys: &[],
    })
}

fn category_ids(value: &Value) -> Option<Vec<&str>> {
    let ids = value.as_array().filter(|ids| ids.len() <= 500)?;
    ids.iter()
        .map(|id| id.as_str().filter(|v| id_like(v)))
        .collect()
}

fn snapshot_revision(value: &Value) -> Option<Option<i64>> {
    if value.is_null() {
        Some(None)
    } else {
        integer(value, 0, MAX_SAFE_INTEGER).map(Some)
    }
}

pub(crate) fn validate_payload(
    channel: &str,
    payload: &Map<String, Value>,
) -> Result<(), AppError> {
    let mut issues = Vec::new();
    if !matches!(payload["period"].as_str(), Some("week" | "month" | "year")) {
        issues.push(("payload.period", "EXPECTED_PERIOD"));
    }
    let string_issue = |value: &Value, max| match value.as_str() {
        None => Some("EXPECTED_STRING"),
        Some(s) if s.encode_utf16().count() > max => Some("STRING_TOO_LONG"),
        _ => None,
    };
    if let Some(code) = string_issue(&payload["anchorDate"], 10) {
        issues.push(("payload.anchorDate", code));
    }
    if category_ids(&payload["categoryIds"]).is_none() {
        issues.push(("payload.categoryIds", "EXPECTED_IDS"));
    }
    if snapshot_revision(&payload["snapshotRevision"]).is_none() {
        issues.push(("payload.snapshotRevision", "EXPECTED_REVISION"));
    }
    match channel {
        "statistics.topTransactions" => {
            if let Some(code) = string_issue(&payload["pointDate"], 10) {
                issues.push(("payload.pointDate", code));
            }
        }
        "statistics.topCategories" if !payload["pointMonth"].is_null() => {
            if let Some(code) = string_issue(&payload["pointMonth"], 7) {
                issues.push(("payload.pointMonth", code));
            }
        }
        _ => {}
    }
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues
            .into_iter()
            .fold(AppError::new("FIELD_INVALID"), |err, (path, code)| {
                err.with_field(path, code)
            }))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Scope<'a> {
    period: &'a str,
    anchor_date: String,
    category_ids: Vec<&'a str>,
    ledger_id: &'a str,
    data_epoch: &'a str,
    revision: i64,
    today: String,
    timezone: &'static str,
    start: String,
    end: String,
    effective_end: String,
}

struct DayRow {
    date: String,
    amount: String,
    count: i64,
}

struct Snapshot<'a> {
    scope: &'a Scope<'a>,
    days: Vec<DayRow>,
    total: u128,
    conditions: String,
    params: Vec<&'a str>,
}

fn aggregate_error(error: rusqlite::Error) -> AppError {
    if matches!(&error, rusqlite::Error::SqliteFailure(_, Some(message)) if message.contains("integer overflow"))
    {
        AppError::new("AMOUNT_TOTAL_OVERFLOW")
    } else {
        error.into()
    }
}

pub(crate) fn dispatch(
    context: LedgerContext<'_>,
    channel: &str,
    payload: &Map<String, Value>,
) -> Result<Value, AppError> {
    let anchor = payload["anchorDate"]
        .as_str()
        .filter(|s| transaction_date(s))
        .ok_or_else(|| AppError::new("DATE_INVALID"))?;
    let period = payload["period"]
        .as_str()
        .filter(|p| matches!(*p, "week" | "month" | "year"))
        .ok_or_else(|| AppError::new("RANGE_INVALID"))?;
    let mut ids =
        category_ids(&payload["categoryIds"]).ok_or_else(|| AppError::new("FIELD_INVALID"))?;
    let expected_revision = snapshot_revision(&payload["snapshotRevision"])
        .ok_or_else(|| AppError::new("FIELD_INVALID"))?;
    let today = shanghai_today_from_ms(context.now_ms);
    if anchor > today.as_str() {
        return Err(AppError::new("FUTURE_PERIOD"));
    }
    let (start, end) = period_range(period, anchor)?;
    let effective_end = end.clone().min(calendar_shift(&today, 1));

    let db = context
        .db
        .transaction_with_behavior(TransactionBehavior::Deferred)?;
    let revision = revision(&db, context.ledger_id)?;
    if expected_revision.is_some_and(|expected| expected != revision) {
        return Err(AppError::new("SNAPSHOT_STALE"));
    }
    ids.sort_unstable();
    ids.dedup();
    let scope = Scope {
        period,
        anchor_date: start.clone(),
        category_ids: ids,
        ledger_id: context.ledger_id,
        data_epoch: context.epoch,
        revision,
        today,
        timezone: "Asia/Shanghai",
        start,
        end,
        effective_end,
    };
    let mut scope_value = json!(scope);
    let scope_id = hash_payload(&scope_value);
    scope_value["scopeId"] = json!(scope_id);
    let data = {
        let mut conditions = String::from(
            "t.ledger_id=? AND t.deleted_at IS NULL AND t.occurred_date>=? AND t.occurred_date<?",
        );
        let mut params = vec![context.ledger_id, &scope.start, &scope.effective_end];
        if !scope.category_ids.is_empty() {
            let placeholders = vec!["?"; scope.category_ids.len()].join(",");
            conditions.push_str(&format!(" AND t.category_id IN ({placeholders})"));
            params.extend(scope.category_ids.iter().copied());
        }
        let mut stmt = db.prepare(&format!(r#"SELECT t.occurred_date, CAST(SUM(t.amount_fen) AS TEXT), COUNT(*)
            FROM "transaction" t WHERE {conditions} GROUP BY t.occurred_date ORDER BY t.occurred_date"#))?;
        let days = stmt
            .query_map(params_from_iter(&params), |row| {
                Ok(DayRow {
                    date: row.get(0)?,
                    amount: row.get(1)?,
                    count: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(aggregate_error)?;
        let total = checked_total(days.iter().map(|day| day.amount.as_str()))?;
        let snapshot = Snapshot {
            scope: &scope,
            days,
            total,
            conditions,
            params,
        };
        match channel {
            "statistics.series" => statistics_series(&snapshot)?,
            "statistics.summary" => statistics_summary(&db, &snapshot)?,
            "statistics.topTransactions" => statistics_top_transactions(
                &db,
                &snapshot,
                payload["pointDate"].as_str().unwrap_or_default(),
            )?,
            "statistics.topCategories" => {
                statistics_top_categories(&db, &snapshot, payload["pointMonth"].as_str())?
            }
            _ => return Err(AppError::unexpected()),
        }
    };
    db.commit()?;
    let mut data = data;
    data["scope"] = scope_value;
    Ok(data)
}

fn statistics_series(snapshot: &Snapshot<'_>) -> Result<Value, AppError> {
    let scope = snapshot.scope;
    let monthly = scope.period == "year";
    fn point_key(date: &str, monthly: bool) -> &str {
        if monthly {
            &date[..7]
        } else {
            date
        }
    }
    let mut amounts = BTreeMap::<&str, u128>::new();
    for day in &snapshot.days {
        *amounts.entry(point_key(&day.date, monthly)).or_default() +=
            checked_total([day.amount.as_str()])?;
    }
    let mut points = Vec::new();
    let mut start = scope.start.clone();
    while start < scope.end {
        let end = if monthly {
            period_range("month", &start)?.1
        } else {
            calendar_shift(&start, 1)
        };
        let month = start[5..7].trim_start_matches('0');
        let day = start[8..10].trim_start_matches('0');
        let label = if monthly {
            format!("{month}月")
        } else {
            format!("{month}/{day}")
        };
        let point_key = point_key(&start, monthly);
        points.push(json!({
            "pointKey":point_key, "label":label, "start":start, "end":end,
            "amountFen":amounts.get(point_key).copied().unwrap_or(0).to_string(),
            "isFuture":start > scope.today,
        }));
        start = end;
    }
    Ok(json!({"totalFen":snapshot.total.to_string(), "points":points}))
}

fn categories(
    db: &Connection,
    snapshot: &Snapshot<'_>,
    month: Option<&str>,
) -> Result<(u128, Vec<Value>), AppError> {
    let mut params = snapshot.params.clone();
    let month_filter = if let Some(month) = month {
        params.push(month);
        " AND substr(t.occurred_date,1,7)=?"
    } else {
        ""
    };
    let mut stmt = db.prepare(&format!(r#"SELECT t.category_id, c.name, c.icon_key, CAST(SUM(t.amount_fen) AS TEXT)
        FROM "transaction" t JOIN category c ON c.id=t.category_id AND c.ledger_id=t.ledger_id
        WHERE {}{month_filter} GROUP BY t.category_id ORDER BY SUM(t.amount_fen) DESC, t.category_id COLLATE BINARY ASC"#,
        snapshot.conditions))?;
    let rows = stmt
        .query_map(params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(aggregate_error)?;
    let total = checked_total(rows.iter().map(|row| row.3.as_str()))?;
    let expected = match month {
        None => snapshot.total,
        Some(month) => checked_total(
            snapshot
                .days
                .iter()
                .filter(|row| row.date.get(..7) == Some(month))
                .map(|row| row.amount.as_str()),
        )?,
    };
    if total != expected {
        return Err(reason("INTEGRITY_ERROR", "CATEGORY_TOTAL_MISMATCH"));
    }
    let limit = if month.is_some() { 3 } else { rows.len() };
    let items = rows.into_iter().take(limit).map(|(id, name, icon_key, amount)| {
        let ratio = rounded_ratio(checked_total([amount.as_str()])? * 10_000, total);
        Ok(json!({"categoryId":id, "name":name, "iconKey":icon_key, "totalFen":amount, "ratioPercent":ratio}))
    }).collect::<Result<_, AppError>>()?;
    Ok((total, items))
}

fn statistics_summary(db: &Connection, snapshot: &Snapshot<'_>) -> Result<Value, AppError> {
    let scope = snapshot.scope;
    let days = calendar_days(&scope.start, &scope.effective_end);
    let total = snapshot.total.to_string();
    let count = snapshot.days.iter().try_fold(0_i64, |count, day| {
        count
            .checked_add(day.count)
            .filter(|&n| n <= MAX_SAFE_INTEGER)
            .ok_or_else(|| AppError::new("COUNTER_EXHAUSTED"))
    })?;
    let (_, category_totals) = categories(db, snapshot, None)?;
    Ok(json!({
        "totalFen":total, "count":count, "categoryTotals":category_totals,
        "dailyAverage":{"numeratorFen":total, "denominatorDays":days, "displayYuan":rounded_ratio(snapshot.total, days as u128)},
    }))
}

fn statistics_top_transactions(
    db: &Connection,
    snapshot: &Snapshot<'_>,
    point_date: &str,
) -> Result<Value, AppError> {
    let scope = snapshot.scope;
    if scope.period == "year"
        || !transaction_date(point_date)
        || point_date < scope.start.as_str()
        || point_date >= scope.end.as_str()
    {
        return Err(AppError::new("POINT_OUTSIDE_SCOPE"));
    }
    if point_date > scope.today.as_str() {
        return Err(AppError::new("FUTURE_POINT"));
    }
    let mut stmt = db.prepare(&format!(
        r#"SELECT t.id, t.name, CAST(t.amount_fen AS TEXT), t.occurred_time, t.time_precision
        FROM "transaction" t WHERE {} AND t.occurred_date=?
        ORDER BY t.amount_fen DESC, CASE WHEN t.occurred_time IS NULL THEN 1 ELSE 0 END,
        t.occurred_time DESC, t.id COLLATE BINARY ASC LIMIT 3"#,
        snapshot.conditions
    ))?;
    let items = stmt.query_map(params_from_iter(snapshot.params.iter().copied().chain([point_date])), |row| Ok(json!({
        "transactionId":row.get::<_, String>(0)?, "name":row.get::<_, String>(1)?,
        "amountFen":row.get::<_, String>(2)?, "occurredTime":row.get::<_, Option<String>>(3)?,
        "timePrecision":row.get::<_, String>(4)?,
    })))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let amount = snapshot
        .days
        .iter()
        .find(|day| day.date == point_date)
        .map_or("0", |day| day.amount.as_str());
    Ok(json!({"pointTotalFen":amount, "items":items}))
}

fn statistics_top_categories(
    db: &Connection,
    snapshot: &Snapshot<'_>,
    month: Option<&str>,
) -> Result<Value, AppError> {
    if let Some(month) = month {
        let start = format!("{month}-01");
        let scope = snapshot.scope;
        if scope.period != "year"
            || !transaction_date(&start)
            || start < scope.start
            || start >= scope.end
        {
            return Err(AppError::new("POINT_OUTSIDE_SCOPE"));
        }
        if month > &scope.today[..7] {
            return Err(AppError::new("FUTURE_POINT"));
        }
    }
    let (total, items) = categories(db, snapshot, month)?;
    Ok(json!({"totalFen":total.to_string(), "items":items}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations::initialize_database;
    use crate::ledger::service::initialize_default;
    use rusqlite::params;
    use std::path::Path;

    const LEDGER: &str = "ledger-test";
    const EPOCH: &str = "epoch-test";
    const NEW_YEAR: i64 = 1_704_038_400_000;
    const MID_FEBRUARY: i64 = 1_707_926_400_000;
    const LEAP_DAY: i64 = 1_709_136_000_000;

    fn database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.pragma_update(None, "foreign_keys", "ON").unwrap();
        initialize_database(&db, "generation-test", EPOCH).unwrap();
        initialize_default(&db, LEDGER).unwrap();
        db
    }

    fn input(period: &str, anchor: &str) -> Value {
        json!({"period":period, "anchorDate":anchor, "categoryIds":[], "snapshotRevision":null})
    }

    fn read(
        db: &mut Connection,
        now_ms: i64,
        channel: &str,
        input: &Value,
    ) -> Result<Value, AppError> {
        dispatch(
            LedgerContext {
                db,
                ledger_id: LEDGER,
                epoch: EPOCH,
                now_ms,
                shell: Path::new(""),
            },
            channel,
            input.as_object().unwrap(),
        )
    }

    fn insert(
        db: &Connection,
        id: &str,
        date: &str,
        amount: i64,
        category: &str,
        time: Option<&str>,
    ) {
        db.execute(r#"INSERT INTO "transaction"(id,ledger_id,amount_fen,currency,occurred_date,occurred_time,
            time_precision,name,category_id,source,created_at,updated_at)
            VALUES(?,?,?,'CNY',?,?,?,?,?,'manual','2024-02-01T00:00:00.000Z','2024-02-01T00:00:00.000Z')"#,
            params![id, LEDGER, amount, date, time, if time.is_some() { "minute" } else { "date" }, id, category],
        ).unwrap();
    }

    #[test]
    fn shanghai_midnight_gregorian_leap_days_and_range_end() {
        assert_eq!(shanghai_today_from_ms(NEW_YEAR - 1), "2023-12-31");
        assert_eq!(shanghai_today_from_ms(NEW_YEAR), "2024-01-01");
        assert_eq!(shanghai_today_from_ms(LEAP_DAY - 1), "2024-02-28");
        assert_eq!(shanghai_today_from_ms(LEAP_DAY), "2024-02-29");
        assert_eq!(shanghai_today_from_ms(-28_800_001), "1969-12-31");
        assert_eq!(shanghai_today_from_ms(-28_800_000), "1970-01-01");
        assert_eq!(calendar_shift("1900-02-28", 1), "1900-03-01");
        assert_eq!(calendar_shift("2000-02-28", 1), "2000-02-29");
        assert_eq!(calendar_days("2023-12-29", "2024-01-02"), 4);
        assert_eq!(period_range("year", "9998-12-31").unwrap().1, "9999-01-01");
        assert_eq!(
            period_range("week", "9998-12-31")
                .unwrap_err()
                .to_payload()
                .code,
            "RANGE_INVALID"
        );
        assert_eq!(
            period_range("month", "1900-02-29")
                .unwrap_err()
                .to_payload()
                .code,
            "DATE_INVALID"
        );
        assert_eq!(
            period_range("month", "1899-12-31")
                .unwrap_err()
                .to_payload()
                .code,
            "DATE_INVALID"
        );
    }

    #[test]
    fn seven_daily_points_cross_the_year_and_monday_resets_the_week() {
        let mut db = database();
        let previous = read(
            &mut db,
            NEW_YEAR - 1,
            "statistics.series",
            &input("week", "2023-12-31"),
        )
        .unwrap();
        assert_eq!(previous["scope"]["start"], "2023-12-25");
        assert_eq!(previous["scope"]["end"], "2024-01-01");
        assert_eq!(previous["points"][6]["pointKey"], "2023-12-31");
        let current = read(
            &mut db,
            NEW_YEAR,
            "statistics.series",
            &input("week", "2024-01-01"),
        )
        .unwrap();
        assert_eq!(current["scope"]["start"], "2024-01-01");
        assert_eq!(current["scope"]["end"], "2024-01-08");
        assert_eq!(current["scope"]["effectiveEnd"], "2024-01-02");
        for (index, point) in current["points"].as_array().unwrap().iter().enumerate() {
            assert_eq!(point["label"], format!("1/{}", index + 1));
            assert_eq!(point["isFuture"], index != 0);
            assert_eq!(point["amountFen"], "0");
        }
        let week = read(
            &mut db,
            LEAP_DAY,
            "statistics.series",
            &input("week", "2024-02-29"),
        )
        .unwrap();
        assert_eq!(week["scope"]["start"], "2024-02-26");
        assert_eq!(week["scope"]["end"], "2024-03-04");
        assert_eq!(week["points"][4]["isFuture"], true);
        assert_eq!(week["points"][4]["pointKey"], "2024-03-01");
    }

    #[test]
    fn leap_month_and_year_are_zero_filled_with_canonical_scope() {
        let mut db = database();
        let mut leap = input("month", "2024-02-29");
        leap["categoryIds"] = json!(["cat_b", "cat_A", "cat_b"]);
        let month = read(&mut db, LEAP_DAY, "statistics.series", &leap).unwrap();
        assert_eq!(month["scope"]["categoryIds"], json!(["cat_A", "cat_b"]));
        assert_eq!(month["scope"]["anchorDate"], "2024-02-01");
        // Generated by the Electron hashPayload fixture for this normalized scope.
        assert_eq!(
            month["scope"]["scopeId"],
            "9ef38e3783ad3ea959c84e6cf6f9519cf54a5e7e542554793d3e59623439646c"
        );
        assert_eq!(month["points"].as_array().unwrap().len(), 29);
        assert_eq!(
            month["points"][28],
            json!({"pointKey":"2024-02-29", "label":"2/29",
            "start":"2024-02-29", "end":"2024-03-01", "amountFen":"0", "isFuture":false})
        );
        let partial = read(
            &mut db,
            MID_FEBRUARY,
            "statistics.series",
            &input("month", "2024-02-15"),
        )
        .unwrap();
        assert_eq!(partial["points"][14]["isFuture"], false);
        assert_eq!(partial["points"][15]["isFuture"], true);
        let year = read(
            &mut db,
            LEAP_DAY,
            "statistics.series",
            &input("year", "2024-02-29"),
        )
        .unwrap();
        assert_eq!(year["points"].as_array().unwrap().len(), 12);
        for (index, point) in year["points"].as_array().unwrap().iter().enumerate() {
            assert_eq!(point["pointKey"], format!("2024-{:02}", index + 1));
            assert_eq!(point["label"], format!("{}月", index + 1));
            assert_eq!(point["amountFen"], "0");
            assert_eq!(point["isFuture"], index >= 2);
        }
    }

    #[test]
    fn summary_counts_only_active_rows_through_today_and_uses_calendar_days() {
        let mut db = database();
        insert(&db, "first", "2024-02-01", 100, "cat_food", None);
        insert(&db, "today", "2024-02-15", 1, "cat_food", None);
        insert(&db, "future", "2024-02-16", 900, "cat_other", None);
        insert(&db, "deleted", "2024-02-15", 900, "cat_other", None);
        db.execute(
            r#"UPDATE "transaction" SET deleted_at='2024-02-15T00:00:00.000Z' WHERE id='deleted'"#,
            [],
        )
        .unwrap();
        let month = input("month", "2024-02-01");
        let summary = read(&mut db, MID_FEBRUARY, "statistics.summary", &month).unwrap();
        assert_eq!(summary["count"], 2);
        assert_eq!(summary["totalFen"], "101");
        assert_eq!(
            summary["dailyAverage"],
            json!({"numeratorFen":"101", "denominatorDays":15, "displayYuan":"0.07"})
        );
        assert_eq!(summary["categoryTotals"].as_array().unwrap().len(), 1);
        assert_eq!(summary["categoryTotals"][0]["ratioPercent"], "100.00");
        let week = read(
            &mut db,
            MID_FEBRUARY,
            "statistics.summary",
            &input("week", "2024-02-15"),
        )
        .unwrap();
        assert_eq!(week["dailyAverage"]["denominatorDays"], 4);
        let historical_week = read(
            &mut db,
            LEAP_DAY,
            "statistics.summary",
            &input("week", "2024-02-15"),
        )
        .unwrap();
        assert_eq!(historical_week["dailyAverage"]["denominatorDays"], 7);
        let historical = read(
            &mut db,
            NEW_YEAR + 90 * DAY_MS,
            "statistics.summary",
            &month,
        )
        .unwrap();
        assert_eq!(
            historical["dailyAverage"],
            json!({"numeratorFen":"1001", "denominatorDays":29, "displayYuan":"0.35"})
        );
        let mut filtered = month;
        filtered["categoryIds"] = json!(["cat_other"]);
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.summary", &filtered).unwrap()["totalFen"],
            "0"
        );
        assert_eq!(rounded_ratio(0, 0), "0.00");
        assert_eq!(rounded_ratio(1, 2), "0.01");
        assert_eq!(rounded_ratio(1, 3), "0.00");
        assert_eq!(rounded_ratio(20_000, 3), "66.67");
    }

    #[test]
    fn top_transactions_break_ties_by_time_and_binary_id() {
        let mut db = database();
        for (id, time) in [
            ("a-unknown", None),
            ("a-early", Some("08:00")),
            ("z-late", Some("22:00")),
            ("B-late", Some("22:00")),
        ] {
            insert(&db, id, "2024-02-14", 100, "cat_food", time);
        }
        insert(&db, "largest", "2024-02-14", 200, "cat_other", None);
        let mut query = input("week", "2024-02-14");
        query["pointDate"] = json!("2024-02-14");
        let top = read(&mut db, MID_FEBRUARY, "statistics.topTransactions", &query).unwrap();
        assert_eq!(top["pointTotalFen"], "600");
        assert_eq!(
            top["items"][0],
            json!({"transactionId":"largest", "name":"largest", "amountFen":"200",
            "occurredTime":null, "timePrecision":"date"})
        );
        assert_eq!(top["items"][1]["transactionId"], "B-late");
        assert_eq!(top["items"][2]["transactionId"], "z-late");
        for (date, error) in [
            ("2024-02-16", "FUTURE_POINT"),
            ("2024-02-19", "POINT_OUTSIDE_SCOPE"),
            ("2024-02-00", "POINT_OUTSIDE_SCOPE"),
        ] {
            query["pointDate"] = json!(date);
            assert_eq!(
                read(&mut db, MID_FEBRUARY, "statistics.topTransactions", &query)
                    .unwrap_err()
                    .to_payload()
                    .code,
                error
            );
        }
        query["period"] = json!("year");
        query["pointDate"] = json!("2024-02-14");
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.topTransactions", &query)
                .unwrap_err()
                .to_payload()
                .code,
            "POINT_OUTSIDE_SCOPE"
        );
    }

    #[test]
    fn top_categories_use_month_total_and_stable_order() {
        let mut db = database();
        for (id, amount, category) in [
            ("a", 200, "cat_other"),
            ("b", 100, "cat_food"),
            ("c", 100, "cat_transport"),
            ("d", 1, "cat_shopping"),
        ] {
            insert(&db, id, "2024-02-14", amount, category, None);
        }
        insert(&db, "jan", "2024-01-01", 100, "cat_shopping", None);
        let mut query = input("year", "2024-02-15");
        query["pointMonth"] = json!("2024-02");
        let top = read(&mut db, MID_FEBRUARY, "statistics.topCategories", &query).unwrap();
        assert_eq!(top["totalFen"], "401");
        let ids: Vec<_> = top["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| &item["categoryId"])
            .collect();
        assert_eq!(ids, ["cat_other", "cat_food", "cat_transport"]);
        assert_eq!(top["items"][0]["ratioPercent"], "49.88");
        for (month, error) in [
            ("2024-03", "FUTURE_POINT"),
            ("2023-12", "POINT_OUTSIDE_SCOPE"),
            ("2024-2", "POINT_OUTSIDE_SCOPE"),
            ("2024-13", "POINT_OUTSIDE_SCOPE"),
        ] {
            query["pointMonth"] = json!(month);
            assert_eq!(
                read(&mut db, MID_FEBRUARY, "statistics.topCategories", &query)
                    .unwrap_err()
                    .to_payload()
                    .code,
                error
            );
        }
        query["pointMonth"] = Value::Null;
        let all = read(&mut db, MID_FEBRUARY, "statistics.topCategories", &query).unwrap();
        assert_eq!(all["totalFen"], "501");
        assert_eq!(all["items"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn snapshot_revision_and_temporal_validation_have_stable_error_codes() {
        let mut db = database();
        let mut query = input("month", "2024-02-16");
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &query)
                .unwrap_err()
                .to_payload()
                .code,
            "FUTURE_PERIOD"
        );
        query["anchorDate"] = json!("2024-02-30");
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &query)
                .unwrap_err()
                .to_payload()
                .code,
            "DATE_INVALID"
        );
        query["anchorDate"] = json!("2024-02-15");
        db.execute("UPDATE ledger SET data_revision=1", []).unwrap();
        query["snapshotRevision"] = json!(0);
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &query)
                .unwrap_err()
                .to_payload()
                .code,
            "SNAPSHOT_STALE"
        );
        assert!(db.is_autocommit());
        query["snapshotRevision"] = json!(1.0);
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &query).unwrap()["scope"]["revision"],
            1
        );
        query["snapshotRevision"] = json!(9_007_199_254_740_992_u64);
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &query)
                .unwrap_err()
                .to_payload()
                .code,
            "FIELD_INVALID"
        );
    }

    #[test]
    fn aggregate_overflow_and_category_integrity_are_explicit() {
        assert_eq!(
            checked_total(["9223372036854775807"]).unwrap(),
            MAX_TOTAL_FEN
        );
        assert_eq!(
            checked_total(["1", "9223372036854775807"])
                .unwrap_err()
                .to_payload()
                .code,
            "AMOUNT_TOTAL_OVERFLOW"
        );
        assert_eq!(
            checked_total(["-1"]).unwrap_err().to_payload().details["reason"],
            "AMOUNT_AGGREGATE_INVALID"
        );
        let mut db = database();
        db.pragma_update(None, "ignore_check_constraints", "ON")
            .unwrap();
        insert(&db, "max", "2024-02-01", i64::MAX, "cat_other", None);
        let month = input("month", "2024-02-15");
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.summary", &month).unwrap()["totalFen"],
            "9223372036854775807"
        );
        insert(&db, "same_day", "2024-02-01", 1, "cat_other", None);
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &month)
                .unwrap_err()
                .to_payload()
                .code,
            "AMOUNT_TOTAL_OVERFLOW"
        );
        db.execute(
            r#"UPDATE "transaction" SET occurred_date='2024-02-02' WHERE id='same_day'"#,
            [],
        )
        .unwrap();
        assert_eq!(
            read(&mut db, MID_FEBRUARY, "statistics.series", &month)
                .unwrap_err()
                .to_payload()
                .code,
            "AMOUNT_TOTAL_OVERFLOW"
        );
        db.execute(r#"DELETE FROM "transaction" WHERE id='max'"#, [])
            .unwrap();
        db.pragma_update(None, "foreign_keys", "OFF").unwrap();
        db.execute(r#"UPDATE "transaction" SET category_id='missing'"#, [])
            .unwrap();
        let error = read(&mut db, MID_FEBRUARY, "statistics.summary", &month)
            .unwrap_err()
            .to_payload();
        assert_eq!(error.code, "INTEGRITY_ERROR");
        assert_eq!(error.details["reason"], "CATEGORY_TOTAL_MISMATCH");
    }
}
