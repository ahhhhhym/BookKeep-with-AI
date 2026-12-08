pub(crate) fn hash_payload(value: &Value) -> String {
    super::canonical::hash_payload(value)
}

pub(crate) fn js_json(value: &Value) -> String {
    super::canonical::canonical_json(value)
}

pub(crate) fn archive_date(date: &str) -> bool {
    super::statistics::day_number(date).is_some()
}
pub(crate) fn review_name_key(value: &str) -> String {
    super::validation::normalize_name_key(value)
}

pub(crate) fn review_text(value: &Value, max: usize) -> Result<String, &'static str> {
    super::validation::text(value, max, false, false).map(Option::unwrap_or_default)
}

pub(crate) fn map_posted_transaction(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    service::transaction_view(row)
}

pub(crate) fn valid_review_date(date: &Value, precision: &Value, time: &Value) -> bool {
    date.as_str().is_some_and(transaction_date)
        && precision
            .as_str()
            .is_some_and(|p| precision_consistent(p, time.as_str()))
}
use super::categories::SYSTEM_CATEGORIES;
use super::query;
use super::service;
use super::validation::{precision_consistent, transaction_date};
use super::{achievements, now_iso, now_millis};
use crate::db::active_pointer::{
    read_active_pointer, regular_path, write_active_pointer, ActivePointer, ACTIVE_POINTER_VERSION,
};
use crate::db::migrations::{
    initialize_database, migrate_database, read_app_meta, table_exists, verify_applied_checksums,
    AppMeta, LATEST_SCHEMA_VERSION,
};
use crate::db::sqlite::{
    collect_integrity_violations, create_sqlite, open_sqlite, reason, run_in_transaction,
};
use crate::envelope::{is_uuid_v4, AppError, ValidatedRequest};
use crate::paths::StorageLayout;
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub(crate) struct LedgerContext<'a> {
    pub(crate) db: &'a mut Connection,
    pub(crate) ledger_id: &'a str,
    pub(crate) epoch: &'a str,
    pub(crate) now_ms: i64,
    pub(crate) shell: &'a Path,
}

pub(crate) fn hash_import_payload(operation: &str, payload: &Value) -> String {
    hash_payload(&json!({"operation":operation,"payload":payload}))
}

pub(crate) struct ImportContext<'a> {
    pub db: &'a mut Connection,
    pub ledger_id: &'a str,
    pub epoch: &'a str,
    pub directory: &'a Path,
}

pub(crate) struct LedgerStore {
    db: Connection,
    ledger_id: String,
    epoch: String,
    recovery: Option<&'static str>,
    cursor_key: [u8; 32],
    shell: PathBuf,
    attachments: PathBuf,
    clock: fn() -> i64,
}

impl LedgerStore {
    pub(crate) fn open(layout: &StorageLayout) -> Result<Self, AppError> {
        Self::open_with_clock(layout, now_millis)
    }

    pub(super) fn open_with_clock(
        layout: &StorageLayout,
        clock: fn() -> i64,
    ) -> Result<Self, AppError> {
        let generations = layout.data.join("generations");
        for path in [&generations, &layout.backups, &layout.logs, &layout.temp] {
            regular_path(path)?;
            fs::create_dir_all(path).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
        }
        let (db, meta, recovery, generation) = match read_active_pointer(layout)? {
            None => {
                let (db, meta, recovery) = Self::create(layout)?;
                let generation = meta.generation.clone();
                (db, meta, recovery, generation)
            }
            Some(mut pointer) => {
                let path = pointer.database_path(layout);
                for sidecar in ["ledger.db-wal", "ledger.db-shm", "ledger.db-journal"] {
                    regular_path(&path.with_file_name(sidecar))?;
                }
                let readonly = open_sqlite(&path, true)?;
                let initial = inspect_meta(&readonly)?;
                let mut recovery = recovery_reason(&initial, &pointer.generation_id);
                if recovery.is_none() && !collect_integrity_violations(&readonly)?.is_empty() {
                    recovery = Some("SQLITE_INTEGRITY_CHECK_FAILED");
                }
                let opened_readonly = recovery.is_some();
                let (mut db, meta) = if opened_readonly {
                    (readonly, initial)
                } else {
                    drop(readonly);
                    let mut db = open_sqlite(&path, false)?;
                    let meta = if initial.schema_version < LATEST_SCHEMA_VERSION
                        || initial.state == "migrating"
                    {
                        migrate_database(&mut db, &path, &layout.backups, &pointer.generation_id)?
                    } else {
                        inspect_meta(&db)?
                    };
                    recovery = recovery_reason(&meta, &pointer.generation_id);
                    (db, meta)
                };
                let ledger = service::default_ledger(&db)?;
                let ledger_id = ledger["id"].as_str().ok_or_else(AppError::unexpected)?;
                if recovery.is_none() {
                    recovery = check_business(&db, ledger_id, meta.schema_version)?;
                }
                if recovery.is_some() && !opened_readonly {
                    drop(db);
                    db = open_sqlite(&path, true)?;
                }
                if recovery.is_none()
                    && (pointer.db_schema_version != meta.schema_version
                        || pointer.ledger_id.as_deref() != Some(ledger_id)
                        || pointer.data_epoch.as_deref() != Some(meta.epoch.as_str()))
                {
                    pointer.db_schema_version = meta.schema_version;
                    pointer.ledger_id = Some(ledger_id.to_owned());
                    pointer.data_epoch = Some(meta.epoch.clone());
                    pointer.activated_at = now_iso();
                    let _ = write_active_pointer(layout, &pointer, false);
                }
                (db, meta, recovery, pointer.generation_id)
            }
        };
        let ledger = service::default_ledger(&db)?;
        let ledger_id = ledger["id"]
            .as_str()
            .ok_or_else(AppError::unexpected)?
            .to_owned();
        let mut cursor_key = [0; 32];
        cursor_key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        cursor_key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        let mut store = Self {
            db,
            ledger_id,
            epoch: meta.epoch,
            recovery,
            cursor_key,
            shell: layout.shell.clone(),
            attachments: generations.join(generation).join("attachments"),
            clock,
        };
        if meta.schema_version >= 4 && store.recovery.is_none() {
            if let Err(error) = crate::backup::reconcile_catalog(&mut store, layout) {
                eprintln!("[bookkeep] backup catalog reconciliation deferred {}", error.code());
            }
            achievements::settle_achievements_after_success(store.read_context());
        }
        Ok(store)
    }

    pub(crate) fn record_backup_success(db: &Connection, success: &crate::backup::witness::Success) -> Result<(), AppError> {
        if success.succeeded_at > now_iso() {
            return Err(AppError::new("BACKUP_INVALID"));
        }
        let date = &success.succeeded_at[..10];
        let day_number = super::statistics::day_number(date).ok_or_else(|| AppError::new("BACKUP_INVALID"))?;
        let hour = success.succeeded_at[11..13].parse::<i64>().map_err(|_| AppError::new("BACKUP_INVALID"))?;
        let day = super::statistics::shanghai_today_from_ms((day_number * 24 + hour) * 3_600_000);
        let mut query = db.prepare("SELECT succeeded_at,day FROM achievement_fact WHERE ledger_id=? AND kind='manual_backup' AND source_id=?")?;
        let mut rows = query.query(rusqlite::params![success.ledger_id,success.backup_id])?;
        if let Some(row) = rows.next()? {
            if row.get::<_,String>(0)? != success.succeeded_at || row.get::<_,String>(1)? != day {
                return Err(AppError::new("BACKUP_INVALID"));
            }
            return Ok(());
        }
        db.execute("INSERT INTO achievement_fact VALUES(?,'manual_backup',?,?,?,?,?)",
            rusqlite::params![success.ledger_id,success.backup_id,success.succeeded_at,day,format!("archive/verified-{}",success.version),now_iso()])?;
        Ok(())
    }

    pub(crate) fn open_staged(layout: &StorageLayout, pointer: &ActivePointer, success: Option<&crate::backup::witness::Success>) -> Result<Self, AppError> {
        let path = pointer.database_path(layout);
        let mut db = open_sqlite(&path, false)?;
        let meta = inspect_meta(&db)?;
        let epoch = pointer.data_epoch.clone().ok_or_else(AppError::unexpected)?;
        db.execute("UPDATE app_meta SET data_epoch=?,active_generation=?,migration_state='clean',updated_at=? WHERE id='app'",
            rusqlite::params![epoch,pointer.generation_id,now_iso()])?;
        if meta.schema_version < LATEST_SCHEMA_VERSION {
            let backups = path.with_file_name("migration-backups");
            regular_path(&backups)?;
            fs::create_dir(&backups).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
            let migrated = migrate_database(&mut db, &path, &backups, &pointer.generation_id)?;
            if migrated.state != "clean" || migrated.schema_version != LATEST_SCHEMA_VERSION {
                return Err(reason("RESTORE_FAILED", "STAGING_MIGRATION"));
            }
        }
        let ledger = service::default_ledger(&db)?;
        let ledger_id = ledger["id"].as_str().ok_or_else(AppError::unexpected)?.to_owned();
        if Some(&ledger_id) != pointer.ledger_id.as_ref() || check_business(&db,&ledger_id,LATEST_SCHEMA_VERSION)?.is_some()
            || !collect_integrity_violations(&db)?.is_empty()
        {
            return Err(reason("BACKUP_INVALID","STAGED_DATA_INVALID"));
        }
        if let Some(success) = success {
            if success.ledger_id != ledger_id { return Err(AppError::new("BACKUP_INVALID")); }
            Self::record_backup_success(&db, success)?;
        }
        let mut store = Self { db, ledger_id, epoch, recovery:None, cursor_key:crate::recognition::random_seed(),
            shell:layout.shell.clone(), attachments:path.with_file_name("attachments"), clock:now_millis };
        achievements::settle_achievements_after_success(store.read_context());
        store.db.execute("UPDATE achievement_notice SET status='suppressed',state_at=? WHERE ledger_id=? AND status IN ('pending','shown')",
            rusqlite::params![now_iso(),store.ledger_id])?;
        Ok(store)
    }

    fn create(
        layout: &StorageLayout,
    ) -> Result<(Connection, AppMeta, Option<&'static str>), AppError> {
        let generation = Uuid::new_v4().to_string();
        let epoch = Uuid::new_v4().to_string();
        let ledger = Uuid::new_v4().to_string();
        let pointer = ActivePointer {
            manifest_version: ACTIVE_POINTER_VERSION.into(),
            generation_id: generation,
            db_schema_version: LATEST_SCHEMA_VERSION,
            ledger_id: Some(ledger.clone()),
            data_epoch: Some(epoch.clone()),
            activated_at: now_iso(),
            previous_generation_id: None,
            restore_id: None,
        };
        let path = pointer.database_path(layout);
        let directory = path.parent().ok_or_else(AppError::unexpected)?;
        fs::create_dir(directory).map_err(|_| AppError::new("STORAGE_UNAVAILABLE"))?;
        let opened = (|| {
            let mut db = create_sqlite(&path)?;
            run_in_transaction(&mut db, |db| {
                initialize_database(db, &pointer.generation_id, &epoch)?;
                service::initialize_default(db, &ledger)?;
                if let Some(issue) = check_business(db, &ledger, LATEST_SCHEMA_VERSION)? {
                    return Err(reason("INTEGRITY_ERROR", issue));
                }
                Ok(())
            })?;
            let meta = read_app_meta(&db)?;
            write_active_pointer(layout, &pointer, true)?;
            Ok((db, meta, None))
        })();
        if opened.is_err() {
            // This directory was created exclusively above. Remove only the files we own.
            for file in [
                "ledger.db-wal",
                "ledger.db-shm",
                "ledger.db-journal",
                "ledger.db",
            ] {
                let _ = fs::remove_file(directory.join(file));
            }
            let _ = fs::remove_dir(directory);
        }
        opened
    }

    pub(crate) fn epoch(&self) -> &str {
        &self.epoch
    }
    pub(crate) fn ledger_id(&self) -> &str {
        &self.ledger_id
    }
    pub(crate) fn revision(&self) -> Result<i64, AppError> {
        service::revision(&self.db, &self.ledger_id)
    }

    pub(crate) fn shell(&self) -> &Path {
        &self.shell
    }

    pub(crate) fn csv_categories(&self) -> Result<Vec<Value>, AppError> {
        service::categories(&self.db, &self.ledger_id, true)
    }

    pub(crate) fn csv_page(&mut self, filter: &Value, cursor: &Value) -> Result<Value, AppError> {
        query::list(&mut self.db, &self.ledger_id, &self.epoch, &self.cursor_key,
            &json!({"filter":filter,"page":{"limit":100,"cursor":cursor}}))
    }

    pub(crate) fn read_context(&mut self) -> LedgerContext<'_> {
        LedgerContext {
            db: &mut self.db,
            ledger_id: &self.ledger_id,
            epoch: &self.epoch,
            now_ms: (self.clock)(),
            shell: &self.shell,
        }
    }

    pub(crate) fn write_context(&mut self) -> Result<LedgerContext<'_>, AppError> {
        self.assert_writable()?;
        Ok(self.read_context())
    }

    pub(crate) fn import_context(&mut self, write: bool) -> Result<ImportContext<'_>, AppError> {
        if write {
            self.assert_writable()?;
        }
        Ok(ImportContext {
            db: &mut self.db,
            ledger_id: &self.ledger_id,
            epoch: &self.epoch,
            directory: &self.attachments,
        })
    }

    pub(crate) fn settle_review_achievements(&mut self) {
        achievements::settle_achievements_after_success(self.read_context());
    }

    pub(crate) fn assert_writable(&self) -> Result<(), AppError> {
        match self.recovery {
            Some(recovery) => Err(reason("RECOVERY_REQUIRED", recovery)),
            None => Ok(()),
        }
    }

    pub(crate) fn dispatch(
        &mut self,
        channel: &str,
        request: &ValidatedRequest<'_>,
    ) -> Result<Value, AppError> {
        match channel {
            "ledger.ensureDefault" | "category.list" => {
                let tx = self
                    .db
                    .transaction_with_behavior(TransactionBehavior::Deferred)?;
                let data = if channel == "ledger.ensureDefault" {
                    json!({"ledger":service::default_ledger(&tx)?,
                        "categories":service::categories(&tx, &self.ledger_id, true)?,
                        "readiness":if self.recovery.is_some() { "recovery_required" } else { "ready" },
                        "dataEpoch":self.epoch})
                } else {
                    let include_disabled = request
                        .payload
                        .get("includeDisabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    json!({"categories":service::categories(&tx, &self.ledger_id, include_disabled)?,
                        "revision":service::revision(&tx, &self.ledger_id)?})
                };
                tx.commit()?;
                Ok(data)
            }
            "transaction.list" => query::list(
                &mut self.db,
                &self.ledger_id,
                &self.epoch,
                &self.cursor_key,
                &json!(request.payload),
            ),
            _ => {
                self.assert_writable()?;
                let id = request.mutation_id.ok_or_else(AppError::unexpected)?;
                let result = service::write(
                    &mut self.db,
                    &self.ledger_id,
                    channel,
                    id,
                    &json!(request.payload),
                )?;
                if matches!(
                    channel,
                    "transaction.create"
                        | "transaction.update"
                        | "transaction.softDelete"
                        | "transaction.restore"
                ) {
                    achievements::settle_achievements_after_success(self.read_context());
                }
                Ok(result)
            }
        }
    }
}

fn inspect_meta(db: &Connection) -> Result<AppMeta, AppError> {
    let tx = db.unchecked_transaction()?;
    if !table_exists(&tx, "app_meta")? {
        return Err(reason("INTEGRITY_ERROR", "MISSING_APP_META"));
    }
    let meta = read_app_meta(&tx)?;
    verify_applied_checksums(&tx, meta.schema_version)?;
    if !is_uuid_v4(&meta.epoch) {
        return Err(reason("INTEGRITY_ERROR", "APP_META_INVALID"));
    }
    tx.commit()?;
    Ok(meta)
}

fn recovery_reason(meta: &AppMeta, generation: &str) -> Option<&'static str> {
    if meta.state == "recovery_required" {
        Some("MIGRATION_FAILED")
    } else if meta.generation != generation {
        Some("ACTIVE_GENERATION_MISMATCH")
    } else {
        None
    }
}

fn check_business(
    db: &Connection,
    ledger: &str,
    version: i64,
) -> Result<Option<&'static str>, AppError> {
    const TABLES: &[&[&str]] = &[
        &[
            "app_meta",
            "ledger",
            "category",
            "transaction",
            "audit_event",
            "mutation_receipt",
            "backup_record",
            "migration_record",
        ],
        &["image_asset", "import_job", "candidate"],
        &["review_posting", "review_event"],
        &[
            "achievement_initialization",
            "achievement_fact",
            "achievement_activity_day",
            "achievement_unlock",
            "achievement_notice",
            "achievement_notice_item",
            "achievement_diagnostic",
        ],
        &["candidate_lifecycle_event"],
    ];
    for tables in TABLES.iter().take(version as usize) {
        for table in *tables {
            if !table_exists(db, table)? {
                return Ok(Some("SCHEMA_TABLES_MISSING"));
            }
        }
    }
    for trigger in [
        "trg_audit_no_update",
        "trg_audit_no_delete",
        "trg_receipt_no_update",
        "trg_receipt_no_delete",
        "trg_migration_no_update",
        "trg_migration_no_delete",
    ] {
        if !db
            .prepare("SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name=?")?
            .exists([trigger])?
        {
            return Ok(Some("SCHEMA_TRIGGERS_MISSING"));
        }
    }
    let count: i64 = db.query_row("SELECT COUNT(*) FROM ledger", [], |r| r.get(0))?;
    if count != 1 {
        return Ok(Some("LEDGER_COUNT"));
    }
    if service::revision(db, ledger).is_err() {
        return Ok(Some("REVISION_INVALID"));
    }
    let categories = service::categories(db, ledger, true)?;
    let mut actual: Vec<_> = categories
        .iter()
        .filter_map(|category| category["systemKey"].as_str())
        .collect();
    actual.sort_unstable();
    let mut expected: Vec<_> = SYSTEM_CATEGORIES
        .iter()
        .filter_map(|seed| seed.0.strip_prefix("cat_"))
        .collect();
    expected.sort_unstable();
    if actual != expected || categories.len() > 500 {
        return Ok(Some("SYSTEM_CATEGORY_SET"));
    }
    if !categories
        .iter()
        .any(|category| category["systemKey"] == "other" && category["enabled"] == true)
    {
        return Ok(Some("CATEGORY_OTHER_DISABLED"));
    }
    let mut stmt = db.prepare(r#"SELECT occurred_date, occurred_time, time_precision FROM "transaction" WHERE ledger_id=?"#)?;
    let mut rows = stmt.query([ledger])?;
    while let Some(row) = rows.next()? {
        let date: String = row.get(0)?;
        let time: Option<String> = row.get(1)?;
        let precision: String = row.get(2)?;
        if !transaction_date(&date) || !precision_consistent(&precision, time.as_deref()) {
            return Ok(Some("TRANSACTION_DATE_OR_PRECISION"));
        }
    }
    if !collect_integrity_violations(db)?.is_empty() {
        return Ok(Some("SQLITE_INTEGRITY_CHECK_FAILED"));
    }
    if version >= 3 && db.prepare(
        r#"SELECT 1 FROM "transaction" t WHERE t.source='ai' AND NOT EXISTS(
           SELECT 1 FROM candidate c JOIN review_posting p ON p.candidate_id=c.id
           JOIN review_event e ON e.candidate_id=c.id AND e.action='approve'
           WHERE c.id=t.source_candidate_id AND c.ledger_id=t.ledger_id AND c.review_state='approved'
           AND c.posted_transaction_id=t.id AND p.transaction_id=t.id AND e.transaction_id=t.id)
           UNION ALL
           SELECT 1 FROM candidate c WHERE c.review_state='approved' AND NOT EXISTS(
           SELECT 1 FROM "transaction" t WHERE t.id=c.posted_transaction_id AND t.source_candidate_id=c.id AND t.ledger_id=c.ledger_id)
           LIMIT 1"#
    )?.exists([])? {
        return Ok(Some("AI_REVIEW_LINK"));
    }
    if version < 3
        && db
            .prepare(r#"SELECT 1 FROM "transaction" WHERE source='ai' LIMIT 1"#)?
            .exists([])?
    {
        return Ok(Some("AI_REVIEW_TABLES_MISSING"));
    }
    if version >= 2 && db.prepare(
        "SELECT 1 FROM candidate c JOIN import_job j ON j.id=c.job_id JOIN image_asset a ON a.id=c.image_asset_id
         WHERE c.ledger_id<>j.ledger_id OR c.ledger_id<>a.ledger_id OR c.image_asset_id<>j.image_asset_id
         OR c.prepared_hash<>j.prepared_hash OR c.prepared_hash<>a.prepared_hash OR j.status<>'completed'
         UNION ALL
         SELECT 1 FROM import_job j WHERE
         (j.status='completed' AND j.candidate_count<>(SELECT count(*) FROM candidate c WHERE c.job_id=j.id))
         OR (j.status<>'completed' AND EXISTS(SELECT 1 FROM candidate c WHERE c.job_id=j.id)) LIMIT 1",
    )?.exists([])? {
        return Ok(Some("CANDIDATE_SOURCE_OR_JOB_COUNT"));
    }
    if version >= 5 && db.prepare(
        r#"SELECT 1 FROM candidate c WHERE
           (c.deleted_at IS NOT NULL AND (c.review_state<>'pending_review' OR c.posted_transaction_id IS NOT NULL
            OR EXISTS(SELECT 1 FROM "transaction" t WHERE t.source_candidate_id=c.id)))
           OR (c.deleted_at IS NOT NULL AND NOT EXISTS(SELECT 1 FROM candidate_lifecycle_event e
               WHERE e.candidate_id=c.id AND e.action='delete'
               AND e.after_version=(SELECT max(after_version) FROM candidate_lifecycle_event WHERE candidate_id=c.id)))
           OR (c.deleted_at IS NULL AND EXISTS(SELECT 1 FROM candidate_lifecycle_event e WHERE e.candidate_id=c.id
               AND e.action='delete' AND e.after_version=(SELECT max(after_version) FROM candidate_lifecycle_event WHERE candidate_id=c.id)))
           OR EXISTS(SELECT 1 FROM candidate_lifecycle_event e
                     WHERE e.candidate_id=c.id AND (e.after_version>c.version OR e.ledger_id<>c.ledger_id))
           LIMIT 1"#,
    )?.exists([])? {
        return Ok(Some("CANDIDATE_LIFECYCLE_STATE"));
    }
    Ok(None)
}
