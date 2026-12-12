use super::iso_utc;
use super::statistics::{day_number, shanghai_today_from_ms};
use super::store::{LedgerContext, LedgerStore};
use crate::db::sqlite::{reason, run_in_transaction};
use crate::envelope::{is_uuid_v4, AppError, ChannelRule, ValidatedRequest};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

const RULE_VERSION: i64 = 1;
const PREFS_FILE: &str = "achievement-notices.json";

#[derive(Clone, Copy)]
enum Metric {
    Entries,
    LongestStreak,
    AiEntries,
    Backups,
    BackupDays,
}

struct Definition {
    id: &'static str,
    name: &'static str,
    metric: Metric,
    target: i64,
    condition: &'static str,
}

const fn definition(
    id: &'static str,
    name: &'static str,
    metric: Metric,
    target: i64,
    condition: &'static str,
) -> Definition {
    Definition {
        id,
        name,
        metric,
        target,
        condition,
    }
}

const ACHIEVEMENTS: [Definition; 10] = [
    definition("entry_first", "第一笔", Metric::Entries, 1, "有效支出1笔"),
    definition("entry_10", "小有积累", Metric::Entries, 10, "有效支出10笔"),
    definition(
        "entry_100",
        "百笔成章",
        Metric::Entries,
        100,
        "有效支出100笔",
    ),
    definition(
        "streak_3",
        "三日小成",
        Metric::LongestStreak,
        3,
        "连续记账3天",
    ),
    definition(
        "streak_7",
        "一周坚持",
        Metric::LongestStreak,
        7,
        "连续记账7天",
    ),
    definition(
        "streak_30",
        "月度习惯",
        Metric::LongestStreak,
        30,
        "连续记账30天",
    ),
    definition(
        "ai_first",
        "慧眼初审",
        Metric::AiEntries,
        1,
        "有效AI审核入账1笔",
    ),
    definition(
        "ai_10",
        "审核有方",
        Metric::AiEntries,
        10,
        "有效AI审核入账10笔",
    ),
    definition(
        "backup_first",
        "有备无患",
        Metric::Backups,
        1,
        "首次主动备份成功",
    ),
    definition(
        "backup_days_3",
        "备份习惯",
        Metric::BackupDays,
        3,
        "3个不同自然日主动备份成功",
    ),
];

const AI_LINK: &str = "EXISTS(SELECT 1 FROM candidate c
 JOIN review_posting p ON p.candidate_id=c.id AND p.transaction_id=t.id
 JOIN review_event e ON e.candidate_id=c.id AND e.transaction_id=t.id AND e.action='approve' AND e.ledger_id=t.ledger_id
 WHERE c.id=t.source_candidate_id AND t.review_candidate_id=c.id AND c.ledger_id=t.ledger_id
 AND c.review_state='approved' AND c.posted_transaction_id=t.id
 AND json_extract(e.after_json,'$.confirmation.amount')=1 AND json_extract(e.after_json,'$.confirmation.date')=1
 AND json_extract(e.after_json,'$.confirmation.name')=1 AND json_extract(e.after_json,'$.confirmation.category')=1)";

fn verified_instant(value: &str, now_ms: i64) -> Option<i64> {
    if value.len() != 24 || !value.is_ascii() {
        return None;
    }
    let day = day_number(&value[..10])?;
    let hour: i64 = value[11..13].parse().ok()?;
    let minute: i64 = value[14..16].parse().ok()?;
    let second: i64 = value[17..19].parse().ok()?;
    let ms: i64 = value[20..23].parse().ok()?;
    let at = ((day * 24 + hour) * 3_600 + minute * 60 + second) * 1_000 + ms;
    (at >= 0 && at <= now_ms && iso_utc(at) == value).then_some(at)
}

fn check_epoch(db: &Connection, current: &str, expected: &str) -> Result<(), AppError> {
    let meta = db
        .query_row(
            "SELECT data_epoch,migration_state FROM app_meta WHERE id='app'",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let (_, state) = meta
        .filter(|(epoch, _)| epoch == expected && current == expected)
        .ok_or_else(|| AppError::new("STALE_EPOCH"))?;
    if state == "clean" {
        Ok(())
    } else {
        Err(AppError::new("RECOVERY_REQUIRED"))
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    entries: i64,
    ai_entries: i64,
    activity_days: usize,
    current_streak: i64,
    longest_streak: i64,
    backups: i64,
    backup_days: i64,
}

impl Progress {
    fn metric(&self, metric: Metric) -> (&'static str, i64) {
        match metric {
            Metric::Entries => ("entries", self.entries),
            Metric::LongestStreak => ("longestStreak", self.longest_streak),
            Metric::AiEntries => ("aiEntries", self.ai_entries),
            Metric::Backups => ("backups", self.backups),
            Metric::BackupDays => ("backupDays", self.backup_days),
        }
    }
}

fn progress(db: &Connection, ledger: &str, now_ms: i64) -> Result<Progress, AppError> {
    // Only qualifying, canonically dated transactions receive facts during settlement.
    // Recheck the approval relationship when counting active AI transactions.
    let (entries, ai_entries) = db.query_row(
        &format!(
            r#"SELECT count(*),
        coalesce(sum(CASE WHEN t.source='ai' THEN 1 ELSE 0 END),0)
        FROM "transaction" t JOIN achievement_fact f ON f.ledger_id=t.ledger_id
        AND f.source_id=t.id AND f.succeeded_at=t.created_at
        WHERE t.ledger_id=? AND t.deleted_at IS NULL AND f.succeeded_at<=?
        AND ((t.source='manual' AND f.kind='manual_entry') OR
             (t.source='ai' AND f.kind='ai_entry' AND {AI_LINK}))"#
        ),
        params![ledger, iso_utc(now_ms)],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let mut stmt =
        db.prepare("SELECT day FROM achievement_activity_day WHERE ledger_id=? ORDER BY day")?;
    let days = stmt
        .query_map([ledger], |row| row.get::<_, String>(0))?
        .map(|row| {
            day_number(&row?).ok_or_else(|| reason("INTEGRITY_ERROR", "ACHIEVEMENT_DAY_INVALID"))
        })
        .collect::<Result<Vec<_>, AppError>>()?;
    let mut longest_streak = 0;
    let mut run = 0;
    let mut last = None;
    for &day in &days {
        run = if last == Some(day - 1) { run + 1 } else { 1 };
        longest_streak = longest_streak.max(run);
        last = Some(day);
    }
    let today = day_number(&shanghai_today_from_ms(now_ms)).ok_or_else(AppError::unexpected)?;
    let set: HashSet<_> = days.iter().copied().collect();
    let mut anchor = if set.contains(&today) {
        today
    } else {
        today - 1
    };
    let mut current_streak = 0;
    while set.contains(&anchor) {
        current_streak += 1;
        anchor -= 1;
    }
    let (backups, backup_days) = db.query_row(
        "SELECT count(*),count(DISTINCT day) FROM achievement_fact WHERE ledger_id=? AND kind='manual_backup'",
        [ledger], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(Progress {
        entries,
        ai_entries,
        activity_days: days.len(),
        current_streak,
        longest_streak,
        backups,
        backup_days,
    })
}

fn record_facts(db: &Connection, ledger: &str, now_ms: i64, now: &str) -> Result<(), AppError> {
    let mut fact = db.prepare(
        "INSERT OR IGNORE INTO achievement_fact
        (ledger_id,kind,source_id,succeeded_at,day,evidence,recorded_at) VALUES(?,?,?,?,?,?,?)",
    )?;
    let mut transactions = db.prepare(&format!(r#"SELECT t.id,t.source,t.created_at,
        CASE WHEN t.source='ai' AND {AI_LINK} THEN 1 ELSE 0 END FROM "transaction" t WHERE t.ledger_id=?"#))?;
    let mut rows = transactions.query([ledger])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let source: String = row.get(1)?;
        let created_at: String = row.get(2)?;
        let valid_ai: bool = row.get(3)?;
        let qualified = match source.as_str() {
            "manual" => Some(("manual_entry", "transaction.created_at/manual")),
            "ai" if valid_ai => Some(("ai_entry", "transaction/candidate/approve/posting")),
            _ => None,
        };
        if let (Some((kind, evidence)), Some(at)) =
            (qualified, verified_instant(&created_at, now_ms))
        {
            fact.execute(params![
                ledger,
                kind,
                id,
                created_at,
                shanghai_today_from_ms(at),
                evidence,
                now
            ])?;
        }
    }
    // Legacy local receipts prove the archive was validated and registered.
    // Versioned archive witnesses already stored as facts remain authoritative.
    let mut backups = db.prepare("SELECT b.id,min(r.created_at) FROM backup_record b JOIN mutation_receipt r
        ON r.ledger_id=b.ledger_id AND r.operation='backup.create' AND json_extract(r.result_snapshot_json,'$.record.id')=b.id
        WHERE b.ledger_id=? AND b.kind='manual' AND b.status='completed' AND b.archive_hash IS NOT NULL AND b.archive_ref IS NOT NULL
        AND json_extract(r.result_snapshot_json,'$.successVersion') IS NULL GROUP BY b.id")?;
    let mut rows = backups.query([ledger])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let succeeded_at: String = row.get(1)?;
        if let Some(at) = verified_instant(&succeeded_at, now_ms) {
            fact.execute(params![
                ledger,
                "manual_backup",
                id,
                succeeded_at,
                shanghai_today_from_ms(at),
                "backup.completed/backup.create-receipt",
                now
            ])?;
        }
    }
    db.execute("INSERT OR IGNORE INTO achievement_activity_day(ledger_id,day,first_recorded_at)
        SELECT ledger_id,day,? FROM achievement_fact WHERE ledger_id=? AND kind IN('manual_entry','ai_entry')",
        params![now, ledger])?;
    Ok(())
}

fn add_notice(
    db: &Connection,
    ledger: &str,
    now: &str,
    kind: &str,
    ids: &[&str],
) -> Result<(), AppError> {
    let id = Uuid::new_v4().to_string();
    db.execute(
        "INSERT INTO achievement_notice VALUES(?,?,?,'pending',?,?)",
        params![id, ledger, kind, now, now],
    )?;
    let mut item = db.prepare("INSERT INTO achievement_notice_item VALUES(?,?,?)")?;
    for achievement in ids {
        item.execute(params![ledger, achievement, id])?;
    }
    Ok(())
}

fn settle_achievements(
    context: &mut LedgerContext<'_>,
    expected_epoch: &str,
) -> Result<(), AppError> {
    let now = iso_utc(context.now_ms);
    let ledger = context.ledger_id;
    let enabled = read_achievement_preferences(context.shell).enabled;
    run_in_transaction(context.db, |db| {
        check_epoch(db, context.epoch, expected_epoch)?;
        let history = !db
            .prepare("SELECT 1 FROM achievement_initialization WHERE ledger_id=?")?
            .exists([ledger])?;
        record_facts(db, ledger, context.now_ms, &now)?;
        let progress = progress(db, ledger, context.now_ms)?;
        let mut new_ids = Vec::new();
        let (unlocked_at, origin) = if history {
            (None, "history")
        } else {
            (Some(&now), "live")
        };
        let mut unlock = db.prepare("INSERT OR IGNORE INTO achievement_unlock
            (ledger_id,achievement_id,condition_version,unlocked_at,origin,evaluated_at,evidence) VALUES(?,?,?,?,?,?,?)")?;
        for def in &ACHIEVEMENTS {
            let (metric, value) = progress.metric(def.metric);
            if value >= def.target
                && unlock.execute(params![
                    ledger,
                    def.id,
                    RULE_VERSION,
                    unlocked_at,
                    origin,
                    now,
                    format!("{metric}:{value};persistent-facts/v1")
                ])? != 0
            {
                new_ids.push(def.id);
            }
        }
        if history {
            if !new_ids.is_empty() {
                add_notice(db, ledger, &now, "history_summary", &new_ids)?;
            }
            db.execute(
                "INSERT INTO achievement_initialization VALUES(?,?,?)",
                params![ledger, RULE_VERSION, now],
            )?;
        } else {
            for id in new_ids {
                add_notice(db, ledger, &now, "unlock", &[id])?;
            }
        }
        if !enabled {
            suppress_pending(db, ledger, &now)?;
        }
        Ok(())
    })
}

pub(super) fn settle_achievements_after_success(mut context: LedgerContext<'_>) {
    let epoch = context.epoch;
    if let Err(error) = settle_achievements(&mut context, epoch) {
        let code = error.to_payload().code;
        let _ = writeln!(
            io::stderr().lock(),
            "[bookkeep] achievement settlement deferred {code}"
        );
        if check_epoch(context.db, context.epoch, context.epoch).is_ok() {
            let _ = context.db.execute(
                "INSERT INTO achievement_diagnostic VALUES(?,?,?) ON CONFLICT(ledger_id)
                DO UPDATE SET error_code=excluded.error_code,failed_at=excluded.failed_at",
                params![context.ledger_id, code, iso_utc(context.now_ms)],
            );
        }
    }
}

struct Unlock {
    unlocked_at: Option<String>,
    origin: String,
    evaluated_at: String,
    evidence: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Notice {
    id: String,
    kind: String,
    status: String,
    created_at: String,
    state_at: String,
    achievement_ids: Vec<String>,
}

impl Notice {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            status: row.get(2)?,
            created_at: row.get(3)?,
            state_at: row.get(4)?,
            achievement_ids: Vec::new(),
        })
    }

    fn read_items(
        &mut self,
        stmt: &mut rusqlite::Statement<'_>,
        ledger: &str,
    ) -> Result<(), AppError> {
        self.achievement_ids = stmt
            .query_map(params![ledger, self.id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(())
    }
}

const NOTICE_ITEMS: &str =
    "SELECT achievement_id FROM achievement_notice_item WHERE ledger_id=? AND notice_id=? ORDER BY rowid";

fn read_achievements(context: &mut LedgerContext<'_>) -> Result<Value, AppError> {
    let db = context
        .db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let ledger = context.ledger_id;
    check_epoch(&db, context.epoch, context.epoch)?;
    let progress = progress(&db, ledger, context.now_ms)?;
    let (items, notices) = {
        let mut stmt = db.prepare(
            "SELECT achievement_id,unlocked_at,origin,evaluated_at,evidence
            FROM achievement_unlock WHERE ledger_id=?",
        )?;
        let unlocked = stmt
            .query_map([ledger], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    Unlock {
                        unlocked_at: row.get(1)?,
                        origin: row.get(2)?,
                        evaluated_at: row.get(3)?,
                        evidence: row.get(4)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        let items: Vec<_> = ACHIEVEMENTS.iter().map(|def| {
            let unlock = unlocked.get(def.id);
            let count = if unlock.is_some() { def.target } else { progress.metric(def.metric).1.min(def.target) };
            json!({
                "id":def.id, "name":def.name, "condition":def.condition, "conditionVersion":RULE_VERSION,
                "target":def.target, "progress":count, "unlocked":unlock.is_some(),
                "unlockedAt":unlock.and_then(|u| u.unlocked_at.as_deref()), "origin":unlock.map(|u| &u.origin),
                "evaluatedAt":unlock.map(|u| &u.evaluated_at), "evidence":unlock.map(|u| &u.evidence),
            })
        }).collect();
        let mut stmt = db.prepare("SELECT id,kind,status,created_at,state_at FROM achievement_notice WHERE ledger_id=? ORDER BY created_at,id")?;
        let mut notices = stmt
            .query_map([ledger], Notice::from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut item = db.prepare(NOTICE_ITEMS)?;
        for notice in &mut notices {
            notice.read_items(&mut item, ledger)?;
        }
        (items, notices)
    };
    db.commit()?;
    Ok(
        json!({"ruleVersion":RULE_VERSION, "ledgerId":ledger, "dataEpoch":context.epoch,
        "progress":progress, "items":items, "notices":notices}),
    )
}

fn consume_achievement_notice(
    context: &mut LedgerContext<'_>,
    notice_id: &str,
    status: &str,
    expected_epoch: &str,
) -> Result<Value, AppError> {
    if !is_uuid_v4(notice_id) || !matches!(status, "shown" | "closed" | "suppressed") {
        return Err(AppError::new("PAYLOAD_INVALID"));
    }
    let ledger = context.ledger_id;
    run_in_transaction(context.db, |db| {
        check_epoch(db, context.epoch, expected_epoch)?;
        db.execute(
            "UPDATE achievement_notice SET status=?,state_at=?
            WHERE ledger_id=? AND id=? AND (status='pending' OR (status='shown' AND ?='closed'))",
            params![status, iso_utc(context.now_ms), ledger, notice_id, status],
        )?;
        let mut notice = db.query_row("SELECT id,kind,status,created_at,state_at FROM achievement_notice WHERE ledger_id=? AND id=?",
            params![ledger, notice_id], Notice::from_row).optional()?.ok_or_else(|| AppError::new("NOT_FOUND"))?;
        notice.read_items(&mut db.prepare(NOTICE_ITEMS)?, ledger)?;
        Ok(json!(notice))
    })
}

fn valid_notice_ids(value: &Value) -> Option<Vec<&str>> {
    let ids = value
        .as_array()
        .filter(|ids| (1..=10).contains(&ids.len()))?;
    let ids = ids
        .iter()
        .map(|id| id.as_str().filter(|id| is_uuid_v4(id)))
        .collect::<Option<Vec<_>>>()?;
    (ids.iter().collect::<HashSet<_>>().len() == ids.len()).then_some(ids)
}

fn present_achievement_notices(
    context: &mut LedgerContext<'_>,
    notice_ids: &[&str],
    expected_epoch: &str,
) -> Result<bool, AppError> {
    if !read_achievement_preferences(context.shell).enabled {
        return Ok(false);
    }
    let ledger = context.ledger_id;
    run_in_transaction(context.db, |db| {
        check_epoch(db, context.epoch, expected_epoch)?;
        let mut pending = db.prepare(
            "SELECT 1 FROM achievement_notice WHERE ledger_id=? AND id=? AND status='pending'",
        )?;
        for id in notice_ids {
            if !pending.exists(params![ledger, id])? {
                return Ok(false);
            }
        }
        let now = iso_utc(context.now_ms);
        let mut show = db.prepare("UPDATE achievement_notice SET status='shown',state_at=? WHERE ledger_id=? AND id=? AND status='pending'")?;
        for id in notice_ids {
            show.execute(params![now, ledger, id])?;
        }
        Ok(true)
    })
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Position {
    #[default]
    Center,
    BottomRight,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    enabled: bool,
    position: Position,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            enabled: true,
            position: Position::Center,
        }
    }
}

fn read_achievement_preferences(shell: &Path) -> Preferences {
    fs::read(shell.join(PREFS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_achievement_preferences(shell: &Path, prefs: Preferences) -> Result<Preferences, AppError> {
    let unavailable = |_| AppError::new("STORAGE_UNAVAILABLE");
    fs::create_dir_all(shell).map_err(unavailable)?;
    let target = shell.join(PREFS_FILE);
    let temp = shell.join(format!("{PREFS_FILE}.{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(unavailable)?;
    let result = (|| -> io::Result<()> {
        serde_json::to_writer(&mut file, &prefs)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, target)
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(temp);
        return Err(unavailable(error));
    }
    Ok(prefs)
}

fn suppress_pending(db: &Connection, ledger: &str, now: &str) -> Result<(), AppError> {
    db.execute("UPDATE achievement_notice SET status='suppressed',state_at=? WHERE ledger_id=? AND status='pending'",
        params![now, ledger])?;
    Ok(())
}

fn apply_achievement_preferences(
    context: &mut LedgerContext<'_>,
    prefs: Preferences,
    expected_epoch: &str,
) -> Result<Preferences, AppError> {
    check_epoch(context.db, context.epoch, expected_epoch)?;
    let previous = read_achievement_preferences(context.shell);
    if !previous.enabled && prefs.enabled {
        // Settle and suppress unread notifications under the previous policy.
        settle_achievements(context, expected_epoch)?;
    }
    let saved = save_achievement_preferences(context.shell, prefs)?;
    if !saved.enabled {
        suppress_pending(context.db, context.ledger_id, &iso_utc(context.now_ms))?;
    }
    Ok(saved)
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ForegroundSample {
    pub(crate) foreground: bool,
    pub(crate) millis: f64,
}

pub(crate) struct ForegroundClock {
    total: Duration,
    last: Instant,
    foreground: bool,
}

impl Default for ForegroundClock {
    fn default() -> Self {
        Self {
            total: Duration::ZERO,
            last: Instant::now(),
            foreground: false,
        }
    }
}

impl ForegroundClock {
    pub(crate) fn sample(&mut self, foreground: bool) -> f64 {
        self.sample_at(foreground, Instant::now())
    }

    fn sample_at(&mut self, foreground: bool, now: Instant) -> f64 {
        if self.foreground {
            self.total += now.saturating_duration_since(self.last);
        }
        self.last = now;
        self.foreground = foreground;
        self.total.as_secs_f64() * 1_000.0
    }
}

pub(crate) fn channel_rule(channel: &str) -> Option<ChannelRule> {
    let (required_keys, require_mutation_id): (&[&str], bool) = match channel {
        "achievement.list" | "achievement.preferences.read" | "achievement.presentation" => {
            (&[], false)
        }
        "achievement.preferences.apply" => (&["enabled", "position"], true),
        "achievement.present" => (&["noticeIds"], true),
        "achievement.consume" => (&["noticeId", "state"], true),
        _ => return None,
    };
    Some(ChannelRule {
        allow_null_epoch: false,
        require_mutation_id,
        required_keys,
        optional_keys: &[],
    })
}

pub(crate) fn dispatch(
    ledger: &mut LedgerStore,
    channel: &str,
    request: &ValidatedRequest<'_>,
    foreground: ForegroundSample,
) -> Result<Value, AppError> {
    let epoch = request.data_epoch.ok_or_else(AppError::unexpected)?;
    let payload = request.payload;
    let invalid = |path, code| AppError::new("FIELD_INVALID").with_field(path, code);
    match channel {
        "achievement.preferences.read" => Ok(json!(read_achievement_preferences(ledger.shell()))),
        "achievement.presentation" => Ok(json!({
            "ledgerId":ledger.ledger_id(), "dataEpoch":ledger.epoch(), "revision":ledger.revision()?,
            "foreground":foreground.foreground, "foregroundMs":foreground.millis,
            "preferences":read_achievement_preferences(ledger.shell()),
        })),
        "achievement.list" => {
            let mut context = ledger.write_context()?;
            settle_achievements(&mut context, epoch)?;
            read_achievements(&mut context)
        }
        "achievement.preferences.apply" => {
            let prefs = Preferences::deserialize(&Value::Object(payload.clone()))
                .map_err(|_| invalid("payload", "INVALID_NOTICE_PREFERENCES"))?;
            Ok(json!(apply_achievement_preferences(
                &mut ledger.write_context()?,
                prefs,
                epoch
            )?))
        }
        "achievement.present" => {
            let ids = valid_notice_ids(&payload["noticeIds"])
                .ok_or_else(|| invalid("payload.noticeIds", "INVALID_NOTICE_IDS"))?;
            if !foreground.foreground {
                return Ok(json!(false));
            }
            Ok(json!(present_achievement_notices(
                &mut ledger.write_context()?,
                &ids,
                epoch
            )?))
        }
        "achievement.consume" => {
            let invalid = || invalid("payload", "INVALID_NOTICE_CONSUMPTION");
            let id = payload["noticeId"]
                .as_str()
                .filter(|id| is_uuid_v4(id))
                .ok_or_else(invalid)?;
            let status = payload["state"]
                .as_str()
                .filter(|s| matches!(*s, "shown" | "closed" | "suppressed"))
                .ok_or_else(invalid)?;
            consume_achievement_notice(&mut ledger.write_context()?, id, status, epoch)
        }
        _ => Err(AppError::unexpected()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::tests::TestDir;
    use crate::db::migrations::initialize_database;
    use crate::ledger::{service::initialize_default, statistics};
    use crate::paths::StorageLayout;

    const LEDGER: &str = "ledger-test";
    const EPOCH: &str = "epoch-test";
    const MARCH_2: i64 = 1_709_308_800_000;
    const APRIL_1: i64 = 1_711_900_800_000;
    const DAY_MS: i64 = 86_400_000;
    const CREATED: &str = "2024-02-15T12:00:00.000Z";
    const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn database() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.pragma_update(None, "foreign_keys", "ON").unwrap();
        initialize_database(&db, "generation-test", EPOCH).unwrap();
        initialize_default(&db, LEDGER).unwrap();
        db
    }

    fn context<'a>(db: &'a mut Connection, dir: &'a TestDir, now_ms: i64) -> LedgerContext<'a> {
        LedgerContext {
            db,
            ledger_id: LEDGER,
            epoch: EPOCH,
            now_ms,
            shell: &dir.0,
        }
    }

    fn manual(db: &Connection, id: &str, at: &str, deleted: bool) {
        db.execute(
            r#"INSERT INTO "transaction"(id,ledger_id,amount_fen,currency,occurred_date,
            time_precision,name,category_id,source,created_at,updated_at,deleted_at)
            VALUES(?, ?, 100, 'CNY', '2024-02-15', 'date', '午餐', 'cat_food', 'manual', ?, ?, ?)"#,
            params![id, LEDGER, at, at, deleted.then_some(CREATED)],
        )
        .unwrap();
    }

    fn job(db: &Connection, id: &str, status: &str, count: i64) {
        let image = format!("{id}-image");
        db.execute("INSERT INTO image_asset(id,ledger_id,source,original_hash,prepared_hash,prepared_ref,width,height,
            byte_size,original_retained,retention,transform_json,created_at)
            VALUES(?,?,'prepared',?,?,'image.png',1,1,1,0,'prepared_only','{}',?)",
            params![image, LEDGER, HASH, HASH, CREATED]).unwrap();
        db.execute("INSERT INTO import_job(id,ledger_id,image_asset_id,prepared_hash,status,provider,model,
            prompt_version,schema_version,categories_json,consent_json,force_new,finished_at,error_code,
            candidate_count,created_at,updated_at) VALUES(?,?,?,?,?,'mock','mock','prompt','schema','[]','{}',0,?,?,?,?,?)",
            params![id, LEDGER, image, HASH, status, CREATED, (status == "failed").then_some("NETWORK_ERROR"),
                count, CREATED, CREATED]).unwrap();
    }

    fn candidate(db: &Connection, job_id: &str, ordinal: i64, review_state: &str) -> String {
        let id = format!("{job_id}-{ordinal}");
        db.execute(
            "INSERT INTO candidate(id,ledger_id,job_id,image_asset_id,prepared_hash,ordinal,
            proposal_json,current_json,evidence_json,missing_json,warnings_json,duplicates_json,
            blocking,excluded_by_default,review_state,created_at,updated_at)
            VALUES(?,?,?,?,?,?,'{}','{\"amountFen\":999999}','{}','[]','[]','[]',0,0,?,?,?)",
            params![
                id,
                LEDGER,
                job_id,
                format!("{job_id}-image"),
                HASH,
                ordinal,
                review_state,
                CREATED,
                CREATED
            ],
        )
        .unwrap();
        id
    }

    fn approve(db: &mut Connection, candidate_id: &str, confirmation: Value) {
        let tx_id = format!("{candidate_id}-tx");
        run_in_transaction(db, |db| {
            db.execute(r#"INSERT INTO "transaction"(id,ledger_id,amount_fen,currency,occurred_date,
                time_precision,name,category_id,source,source_candidate_id,review_candidate_id,created_at,updated_at)
                VALUES(?, ?, 200, 'CNY', '2024-02-15', 'date', '午餐', 'cat_food', 'ai', ?, ?, ?, ?)"#,
                params![tx_id, LEDGER, candidate_id, candidate_id, CREATED, CREATED])?;
            db.execute("INSERT INTO review_posting VALUES(?,?)", params![candidate_id, tx_id])?;
            db.execute("INSERT INTO review_event(id,ledger_id,candidate_id,action,before_json,after_json,reason,mutation_id,transaction_id,created_at)
                VALUES(?,?,?,'approve','{}',?,'confirmed',?,?,?)", params![
                format!("{tx_id}-event"), LEDGER, candidate_id, json!({"confirmation":confirmation}).to_string(),
                format!("{tx_id}-mutation"), tx_id, CREATED,
            ])?;
            db.execute("UPDATE candidate SET review_state='approved',posted_transaction_id=? WHERE id=?",
                params![tx_id, candidate_id])?;
            Ok(())
        }).unwrap();
    }

    fn confirmed() -> Value {
        json!({"amount":true,"date":true,"name":true,"category":true})
    }

    fn backup(db: &Connection, id: &str, at: &str, op: Option<&str>, versioned: bool) {
        db.execute("INSERT INTO backup_record
            (id,ledger_id,kind,status,manifest_version,db_schema_version,app_version,archive_hash,archive_ref,finished_at,created_at,updated_at)
            VALUES(?,?,'manual','completed','bk-backup.v1',5,'1.0.0',?,'archive.zip',?,?,?)",
            params![id, LEDGER, HASH, at, at, at]).unwrap();
        if let Some(operation) = op {
            let mut receipt = json!({"record":{"id":id}});
            if versioned {
                receipt["successVersion"] = json!(1);
            }
            db.execute(
                "INSERT INTO mutation_receipt VALUES(?,?,?,?,?,'backup','[]',?,0,?)",
                params![
                    format!("{id}-receipt"),
                    LEDGER,
                    operation,
                    format!("{id}-mutation"),
                    HASH,
                    receipt.to_string(),
                    at
                ],
            )
            .unwrap();
        }
    }

    #[test]
    fn only_canonical_nonfuture_utc_instants_are_accepted() {
        assert_eq!(
            verified_instant("1970-01-01T00:00:00.000Z", MARCH_2),
            Some(0)
        );
        assert_eq!(
            verified_instant("2024-03-01T16:00:00.000Z", MARCH_2),
            Some(MARCH_2)
        );
        for invalid in [
            "1969-12-31T23:59:59.999Z",
            "2024-03-01T16:00:00.001Z",
            "2024-02-30T12:00:00.000Z",
            "2024-02-29T24:00:00.000Z",
            "2024-02-29T12:00:60.000Z",
            "2024-02-29 12:00:00.000Z",
            "2024-02-29T12:00:00Z",
            "2024-02-29T12:00:00.000z",
            "2024-02-29T20:00:00.000+08:00",
        ] {
            assert_eq!(verified_instant(invalid, MARCH_2), None, "{invalid}");
        }
    }

    #[test]
    fn historical_initialization_unlocks_all_rules_in_one_ordered_notice() {
        let dir = TestDir::new();
        let mut db = database();
        for index in 0..90 {
            let time = iso_utc(APRIL_1 - (index % 30) * DAY_MS);
            manual(&db, &format!("manual-{index}"), &time, false);
        }
        job(&db, "job", "completed", 10);
        for index in 0..10 {
            let id = candidate(&db, "job", index, "pending_review");
            approve(&mut db, &id, confirmed());
        }
        for (id, time) in [
            ("b1", "2024-03-01T15:59:59.999Z"),
            ("b2", "2024-03-01T16:00:00.000Z"),
            ("b3", "2024-03-02T16:00:00.000Z"),
            ("b4", "2024-03-02T16:00:01.000Z"),
        ] {
            backup(&db, id, time, Some("backup.create"), false);
        }
        backup(&db, "catalog-only", "2024-03-03T16:00:00.000Z", None, false);
        backup(
            &db,
            "imported",
            "2024-03-04T16:00:00.000Z",
            Some("backup.import"),
            false,
        );
        backup(
            &db,
            "no-witness",
            "2024-03-05T16:00:00.000Z",
            Some("backup.create"),
            true,
        );
        backup(
            &db,
            "invalid-instant",
            "2024-03-05T16:00:00Z",
            Some("backup.create"),
            false,
        );
        let mut c = context(&mut db, &dir, APRIL_1);
        settle_achievements(&mut c, EPOCH).unwrap();
        settle_achievements(&mut c, EPOCH).unwrap();
        let list = read_achievements(&mut c).unwrap();
        assert_eq!(list["dataEpoch"], EPOCH);
        assert_eq!(list["ledgerId"], LEDGER);
        assert_eq!(list["ruleVersion"], 1);
        assert_eq!(
            list["progress"],
            json!({"entries":100,"aiEntries":10,"activityDays":31,
            "currentStreak":30,"longestStreak":30,"backups":4,"backupDays":3})
        );
        let expected = [
            ("entry_first", "第一笔", 1, "有效支出1笔", "entries:100"),
            ("entry_10", "小有积累", 10, "有效支出10笔", "entries:100"),
            ("entry_100", "百笔成章", 100, "有效支出100笔", "entries:100"),
            ("streak_3", "三日小成", 3, "连续记账3天", "longestStreak:30"),
            ("streak_7", "一周坚持", 7, "连续记账7天", "longestStreak:30"),
            (
                "streak_30",
                "月度习惯",
                30,
                "连续记账30天",
                "longestStreak:30",
            ),
            (
                "ai_first",
                "慧眼初审",
                1,
                "有效AI审核入账1笔",
                "aiEntries:10",
            ),
            (
                "ai_10",
                "审核有方",
                10,
                "有效AI审核入账10笔",
                "aiEntries:10",
            ),
            (
                "backup_first",
                "有备无患",
                1,
                "首次主动备份成功",
                "backups:4",
            ),
            (
                "backup_days_3",
                "备份习惯",
                3,
                "3个不同自然日主动备份成功",
                "backupDays:3",
            ),
        ];
        let items = list["items"].as_array().unwrap();
        assert_eq!(items.len(), expected.len());
        let mut ids = Vec::new();
        for (item, (id, name, target, condition, evidence)) in items.iter().zip(expected) {
            ids.push(id);
            assert_eq!(
                *item,
                json!({"id":id,"name":name,"target":target,"condition":condition,
                "conditionVersion":1,"progress":target,"unlocked":true,"unlockedAt":null,"origin":"history",
                "evaluatedAt":iso_utc(APRIL_1),"evidence":format!("{evidence};persistent-facts/v1")})
            );
        }
        let notices = list["notices"].as_array().unwrap();
        assert_eq!(notices.len(), 1);
        assert!(is_uuid_v4(notices[0]["id"].as_str().unwrap()));
        assert_eq!(notices[0]["kind"], "history_summary");
        assert_eq!(notices[0]["achievementIds"], json!(ids));
        assert_eq!(notices[0]["status"], "pending");
    }

    #[test]
    fn opening_an_existing_ledger_initializes_history_after_corrupt_preferences() {
        let dir = TestDir::new();
        let layout = StorageLayout::at(dir.0.clone());
        let mut before = crate::startup::open_ledger_with_clock(&layout, || MARCH_2).unwrap();
        {
            let c = before.write_context().unwrap();
            c.db.execute("DELETE FROM achievement_initialization", [])
                .unwrap();
            c.db.execute(
                r#"INSERT INTO "transaction"(id,ledger_id,amount_fen,currency,occurred_date,
                time_precision,name,category_id,source,created_at,updated_at)
                VALUES('old',?,100,'CNY','2024-02-15','date','午餐','cat_food','manual',?,?)"#,
                params![c.ledger_id, CREATED, CREATED],
            )
            .unwrap();
        }
        drop(before);
        fs::create_dir_all(&layout.shell).unwrap();
        fs::write(layout.shell.join(PREFS_FILE), "{").unwrap();
        let mut reopened = crate::startup::open_ledger_with_clock(&layout, || MARCH_2).unwrap();
        // Read the result directly so the assertion depends on the open hook.
        let list = read_achievements(&mut reopened.read_context()).unwrap();
        assert_eq!(list["items"][0]["origin"], "history");
        assert_eq!(list["items"][0]["unlockedAt"], Value::Null);
        assert_eq!(list["items"][0]["evaluatedAt"], iso_utc(MARCH_2));
        assert_eq!(list["notices"][0]["kind"], "history_summary");
        assert_eq!(list["notices"][0]["status"], "pending");
    }

    #[test]
    fn shanghai_streaks_use_creation_instants_and_keep_historical_activity() {
        let dir = TestDir::new();
        let mut db = database();
        manual(&db, "day-before", "2024-02-29T15:59:59.999Z", false);
        manual(&db, "leap-day", "2024-02-29T15:59:59.999Z", false);
        manual(&db, "march1", "2024-02-29T16:00:00.000Z", true);
        manual(&db, "march2", "2024-03-01T16:00:00.000Z", false);
        manual(&db, "future", "2024-03-11T16:00:00.000Z", false);
        manual(&db, "bad", "2024-03-01T08:00:00Z", false);
        let mut c = context(&mut db, &dir, MARCH_2 - 1);
        settle_achievements(&mut c, EPOCH).unwrap();
        let before_midnight = read_achievements(&mut c).unwrap();
        assert_eq!(before_midnight["progress"]["activityDays"], 2);
        assert_eq!(before_midnight["progress"]["currentStreak"], 2);
        assert_eq!(before_midnight["progress"]["entries"], 2);
        c.now_ms = MARCH_2;
        settle_achievements(&mut c, EPOCH).unwrap();
        let at_midnight = read_achievements(&mut c).unwrap();
        assert_eq!(at_midnight["progress"]["activityDays"], 3);
        assert_eq!(at_midnight["progress"]["currentStreak"], 3);
        assert_eq!(at_midnight["progress"]["entries"], 3);
        assert_eq!(at_midnight["items"][3]["origin"], "live");
        assert_eq!(
            at_midnight["items"][3]["unlockedAt"],
            "2024-03-01T16:00:00.000Z"
        );
        c.now_ms += DAY_MS;
        assert_eq!(
            read_achievements(&mut c).unwrap()["progress"]["currentStreak"],
            3
        );
        c.now_ms += DAY_MS;
        let after_gap = read_achievements(&mut c).unwrap();
        assert_eq!(after_gap["progress"]["currentStreak"], 0);
        assert_eq!(after_gap["progress"]["longestStreak"], 3);
    }

    #[test]
    fn all_four_review_confirmations_are_required_and_candidates_do_not_enter_statistics() {
        let dir = TestDir::new();
        let mut db = database();
        job(&db, "complete", "completed", 6);
        job(&db, "failed", "failed", 0);
        candidate(&db, "complete", 0, "pending_review");
        candidate(&db, "complete", 1, "rejected");
        manual(&db, "manual", CREATED, false);
        let mut c = context(&mut db, &dir, MARCH_2);
        let input = json!({"anchorDate":"2024-02-15", "period":"month", "categoryIds":[], "snapshotRevision":null});
        let summary =
            statistics::dispatch(c, "statistics.summary", input.as_object().unwrap()).unwrap();
        assert_eq!(summary["totalFen"], "100");
        assert_eq!(summary["count"], 1);
        for (ordinal, missing) in (2..6).zip(["amount", "date", "name", "category"]) {
            let id = candidate(&db, "complete", ordinal, "pending_review");
            let mut flags = confirmed();
            flags.as_object_mut().unwrap().remove(missing);
            approve(&mut db, &id, flags);
        }
        c = context(&mut db, &dir, MARCH_2);
        settle_achievements(&mut c, EPOCH).unwrap();
        let list = read_achievements(&mut c).unwrap();
        assert_eq!(list["progress"]["entries"], 1);
        assert_eq!(list["progress"]["aiEntries"], 0);
        assert_eq!(list["items"][6]["unlocked"], false);

        job(&db, "valid", "completed", 1);
        let id = candidate(&db, "valid", 0, "pending_review");
        approve(&mut db, &id, confirmed());
        let mut c = context(&mut db, &dir, MARCH_2 + 1);
        settle_achievements(&mut c, EPOCH).unwrap();
        let list = read_achievements(&mut c).unwrap();
        assert_eq!(list["progress"]["aiEntries"], 1);
        assert_eq!(list["items"][6]["origin"], "live");
        assert_eq!(
            list["items"][6]["evidence"],
            "aiEntries:1;persistent-facts/v1"
        );
    }

    #[test]
    fn preferences_are_strict_replaceable_and_recover_from_corruption() {
        let dir = TestDir::new();
        let shell = dir.0.join("shell");
        assert_eq!(read_achievement_preferences(&shell), Preferences::default());
        let disabled = Preferences {
            enabled: false,
            position: Position::BottomRight,
        };
        assert_eq!(
            save_achievement_preferences(&shell, disabled).unwrap(),
            disabled
        );
        assert_eq!(read_achievement_preferences(&shell), disabled);
        let target = shell.join(PREFS_FILE);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            r#"{"enabled":false,"position":"bottom-right"}"#
        );
        for invalid in [
            "{",
            r#"{"enabled":false}"#,
            r#"{"enabled":1,"position":"center"}"#,
            r#"{"enabled":false,"position":"top"}"#,
            r#"{"enabled":false,"position":"center","extra":1}"#,
        ] {
            fs::write(&target, invalid).unwrap();
            assert_eq!(
                read_achievement_preferences(&shell),
                Preferences::default(),
                "{invalid}"
            );
        }
        save_achievement_preferences(&shell, Preferences::default()).unwrap();
        assert_eq!(fs::read_dir(&shell).unwrap().count(), 1);
        fs::remove_file(&target).unwrap();
        fs::create_dir(&target).unwrap();
        let error = save_achievement_preferences(&shell, disabled).unwrap_err();
        assert_eq!(error.to_payload().code, "STORAGE_UNAVAILABLE");
        assert_eq!(fs::read_dir(&shell).unwrap().count(), 1);
    }

    #[test]
    fn reenabling_notifications_settles_and_suppresses_under_the_previous_policy() {
        let dir = TestDir::new();
        let mut db = database();
        let mut c = context(&mut db, &dir, MARCH_2);
        settle_achievements(&mut c, EPOCH).unwrap();
        let disabled = Preferences {
            enabled: false,
            position: Position::BottomRight,
        };
        apply_achievement_preferences(&mut c, disabled, EPOCH).unwrap();
        manual(c.db, "while-disabled", CREATED, false);
        let enabled = Preferences {
            enabled: true,
            ..disabled
        };
        assert_eq!(
            apply_achievement_preferences(&mut c, enabled, EPOCH).unwrap(),
            enabled
        );
        let list = read_achievements(&mut c).unwrap();
        assert_eq!(list["items"][0]["origin"], "live");
        assert_eq!(list["notices"][0]["status"], "suppressed");
        assert_eq!(read_achievement_preferences(c.shell), enabled);
    }

    #[test]
    fn epoch_and_recovery_are_checked_inside_settlement_and_notice_writes() {
        let dir = TestDir::new();
        let mut db = database();
        manual(&db, "manual", CREATED, false);
        let mut c = context(&mut db, &dir, MARCH_2);
        assert_eq!(
            settle_achievements(&mut c, "different")
                .unwrap_err()
                .to_payload()
                .code,
            "STALE_EPOCH"
        );
        settle_achievements(&mut c, EPOCH).unwrap();
        let list = read_achievements(&mut c).unwrap();
        let id = list["notices"][0]["id"].as_str().unwrap();
        c.db.execute("UPDATE app_meta SET data_epoch='new-epoch'", [])
            .unwrap();
        assert_eq!(
            consume_achievement_notice(&mut c, id, "closed", EPOCH)
                .unwrap_err()
                .to_payload()
                .code,
            "STALE_EPOCH"
        );
        c.db.execute(
            "UPDATE app_meta SET data_epoch=?,migration_state='recovery_required'",
            [EPOCH],
        )
        .unwrap();
        assert_eq!(
            present_achievement_notices(&mut c, &[id], EPOCH)
                .unwrap_err()
                .to_payload()
                .code,
            "RECOVERY_REQUIRED"
        );
        assert_eq!(
            c.db.query_row("SELECT status FROM achievement_notice", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "pending"
        );
    }

    #[test]
    fn foreground_clock_counts_foreground_intervals_and_pauses_in_background() {
        let mut clock = ForegroundClock::default();
        let start = clock.last;
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(clock.sample_at(false, at(5)), 0.0);
        assert_eq!(clock.sample_at(true, at(20)), 0.0);
        assert_eq!(clock.sample_at(true, at(34)), 14.0);
        assert_eq!(clock.sample_at(false, at(45)), 25.0);
        assert_eq!(clock.sample_at(false, at(100)), 25.0);
        assert_eq!(clock.sample_at(true, at(150)), 25.0);
        assert_eq!(clock.sample_at(true, at(175)), 50.0);
    }
}
