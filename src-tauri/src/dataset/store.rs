#[cfg(test)]
use super::provider::EvaluationProvider;
use super::{
    artifacts::SaveOperation,
    duplicates::map_hints,
    metrics, split,
    validation::{self, validate_labels},
    *,
};
use crate::{
    db::active_pointer::regular_path,
    images::ImageService,
    ledger::{
        now_iso, now_millis,
        store::{js_json, LedgerStore},
    },
    paths::local_path,
    provider_transport::Cancellation,
    secrets::SecretStore,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread::JoinHandle,
    time::Instant,
};
use uuid::Uuid;

const STATE: &str = "state.json";
const WITHDRAWALS: &str = "withdrawals.json";
const CONTACTS: &str = "test-contacts.json";
const STORE_SCHEMA: &str = "bk-dataset-store.v1";
const CONTACT_SCHEMA: &str = "bk-test-contacts.v1";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct State {
    schema: String,
    pub revision: u64,
    ledger_id: String,
    pub epoch: String,
    consents: Vec<Value>,
    samples: BTreeMap<String, Vec<Value>>,
    #[serde(skip)]
    sample_order: Vec<String>,
    pub versions: Vec<Value>,
    pub runs: Vec<Value>,
    pub exports: Vec<Value>,
    receipts: BTreeMap<String, Receipt>,
    locked: Value,
    lock_hashes: Value,
    retired_test_hashes: Vec<String>,
    lock_relations: Value,
    pub prepared: Vec<Value>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    hash: String,
    result: Value,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tombstone {
    id: String,
    sample_id: String,
    prepared_hash: String,
    version_hashes: Vec<String>,
    local_deleted: bool,
    backup_status: String,
    external_copies: String,
    created_at: String,
}
#[derive(Serialize, Deserialize)]
struct Contacts {
    schema: String,
    keys: BTreeSet<String>,
}
pub(super) struct Runner {
    pub signal: Arc<Cancellation>,
    pub accepted: Instant,
    pub handle: JoinHandle<()>,
}
pub(super) struct Store {
    pub storage: PathBuf,
    root: PathBuf,
    pub state: State,
    tombstones: Vec<Tombstone>,
    contacts: BTreeSet<String>,
    pub closed: bool,
    pub runners: HashMap<String, Runner>,
    pub active_save: Option<Arc<SaveOperation>>,
    pub save_receipts: HashMap<String, String>,
    #[cfg(test)]
    pub test_provider: Option<Arc<dyn EvaluationProvider>>,
}
#[derive(Clone)]
pub(crate) struct Dataset(pub(super) Arc<Mutex<Store>>);

fn recovery() -> AppError {
    AppError::new("RECOVERY_REQUIRED")
}
fn permission() -> AppError {
    AppError::new("PERMISSION_DENIED")
}
fn storage() -> AppError {
    AppError::new("STORAGE_UNAVAILABLE")
}
fn uuid() -> String {
    Uuid::new_v4().to_string()
}
fn reparse_checked(path: &Path) -> Result<()> {
    regular_path(path).map_err(|e| {
        if e.code() == "RECOVERY_REQUIRED" {
            permission()
        } else {
            e
        }
    })
}
fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|_| recovery()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(recovery()),
    }
}

impl Dataset {
    pub(crate) fn open(base: &Path, ledger_id: &str, epoch: &str) -> Result<Self> {
        if !validation::artifact_id(&json!(ledger_id)) {
            return Err(AppError::new("DATASET_INVALID"));
        }
        let root = base.join("datasets").join(ledger_id);
        reparse_checked(&root)?;
        fs::create_dir_all(&root).map_err(|_| storage())?;
        let file = |name: &str| -> Result<PathBuf> {
            let p = root.join(name);
            reparse_checked(&p)?;
            Ok(p)
        };
        let tombstones: Vec<Tombstone> = read_json(&file(WITHDRAWALS)?)?.unwrap_or_default();
        let mut state = read_json::<State>(&file(STATE)?)?.unwrap_or_else(|| State {
            schema: STORE_SCHEMA.into(),
            revision: 0,
            ledger_id: ledger_id.into(),
            epoch: epoch.into(),
            consents: vec![],
            samples: BTreeMap::new(),
            sample_order: Vec::new(),
            versions: vec![],
            runs: vec![],
            exports: vec![],
            receipts: BTreeMap::new(),
            locked: json!({}),
            lock_hashes: json!({}),
            retired_test_hashes: vec![],
            lock_relations: json!({}),
            prepared: vec![],
        });
        if !state.valid(ledger_id)
            || tombstones.iter().any(|t| {
                !validation::hash(&json!(t.prepared_hash))
                    || !crate::envelope::is_uuid_v4(&t.sample_id)
                    || t.version_hashes
                        .iter()
                        .any(|h| !validation::hash(&json!(h)))
            })
        {
            return Err(recovery());
        }
        state.sample_order = state.samples.keys().cloned().collect();
        let mut contacts = BTreeSet::new();
        if let Some(saved) = read_json::<Contacts>(&file(CONTACTS)?)? {
            if saved.schema != CONTACT_SCHEMA
                || saved.keys.iter().any(|k| !validation::hash(&json!(k)))
            {
                return Err(recovery());
            }
            contacts = saved.keys;
        } else if !state.retired_test_hashes.is_empty() {
            contacts.extend(
                state
                    .lock_hashes
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(_, s)| *s == "test")
                    .map(|(h, _)| hash_payload(&json!(["test-hash", h]))),
            );
            contacts.extend(
                state
                    .lock_relations
                    .as_object()
                    .unwrap()
                    .iter()
                    .filter(|(_, s)| *s == "test")
                    .map(|(k, _)| k.clone()),
            );
        }
        let mut s = Store {
            storage: base.into(),
            root,
            state,
            tombstones,
            contacts,
            closed: false,
            runners: HashMap::new(),
            active_save: None,
            save_receipts: HashMap::new(),
            #[cfg(test)]
            test_provider: None,
        };
        s.reconcile_contacts()?;
        s.stop_all("INTERRUPTED", "failed");
        for i in 0..s.tombstones.len() {
            s.purge(i)?;
        }
        s.state.epoch = epoch.into();
        s.persist()?;
        s.sweep()?;
        Ok(Self(Arc::new(Mutex::new(s))))
    }

    pub(super) fn lock(&self) -> Result<MutexGuard<'_, Store>> {
        self.0.lock().map_err(|_| AppError::unexpected())
    }
    pub(crate) fn bound_to(&self, ledger_id: &str) -> bool {
        self.lock().is_ok_and(|s| s.state.ledger_id == ledger_id)
    }
    pub(crate) fn current_for(&self, ledger_id: &str, epoch: &str) -> bool {
        self.lock()
            .is_ok_and(|s| !s.closed && s.state.ledger_id == ledger_id && s.state.epoch == epoch)
    }

    pub(crate) fn reset_epoch(&self, epoch: &str) -> Result<()> {
        let mut s = self.lock()?;
        if s.state.epoch == epoch {
            return Ok(());
        }
        s.stop_all("STALE_EPOCH", "cancelled");
        let previous = std::mem::replace(&mut s.state.epoch, epoch.into());
        if let Err(e) = s.persist() {
            s.state.epoch = previous;
            return Err(e);
        }
        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        let runners = {
            let Ok(mut s) = self.lock() else {
                return;
            };
            s.closed = true;
            s.stop_all("INTERRUPTED", "cancelled");
            let _ = s.persist();
            std::mem::take(&mut s.runners)
        };
        for r in runners.into_values() {
            let _ = r.handle.join();
        }
    }

    pub(crate) fn read(&self, input: &Value) -> Result<Value> {
        let mut s = self.lock()?;
        s.current()?;
        s.sweep()?;
        s.read(input)
    }

    pub(crate) fn command(
        &self,
        c: &Value,
        mutation: &str,
        ledger: &mut LedgerStore,
        secrets: &Arc<Mutex<SecretStore>>,
    ) -> Result<Value> {
        let mut s = self.lock()?;
        s.current()?;
        if s.state.epoch != ledger.epoch() || s.state.ledger_id != ledger.ledger_id() {
            return Err(AppError::new("STALE_EPOCH"));
        }
        s.sweep()?;
        let op = text(&c["op"]);
        if matches!(
            op,
            "validate" | "validatePrepared" | "submit" | "trainingStatus"
        ) {
            return s.apply(c, ledger);
        }
        let digest = hash_payload(c);
        if let Some(old) = s.state.receipts.get(mutation) {
            if old.hash != digest {
                return Err(AppError::new("IDEMPOTENCY_CONFLICT"));
            }
            if op == "align" {
                let r = s.run(&c["runId"])?;
                s.version(&r["datasetVersionId"])?;
                if !r["invalidReason"].is_null() {
                    return Err(AppError::new("STATE_CONFLICT"));
                }
            }
            if matches!(op, "export" | "prepare") {
                s.check_artifact(text(&old.result["artifactId"]))?;
            }
            return Ok(old.result.clone());
        }
        let before = s.state.clone();
        let (result, launch) = if op == "evaluate" {
            match s.queue(c, secrets) {
                Ok((result, launch)) => (Ok(result), Some(launch)),
                Err(e) => (Err(e), None),
            }
        } else {
            (s.apply(c, ledger), None)
        };
        let created = result.as_ref().ok().and_then(|result| match op {
            "register" => {
                Some(Path::new("images").join(format!("{}.png", text(&c["preparedHash"]))))
            }
            "export" => Some(Path::new("artifacts").join(text(&result["artifactId"]))),
            "prepare" if by_id(&before.prepared, &result["artifactId"]).is_none() => {
                Some(Path::new("artifacts").join(text(&result["artifactId"])))
            }
            _ => None,
        });
        let result = result.and_then(|result| {
            s.state.revision += 1;
            s.state.receipts.insert(
                mutation.into(),
                Receipt {
                    hash: digest,
                    result: result.clone(),
                },
            );
            s.persist()?;
            if let Some(launch) = launch {
                self.spawn(&mut s, launch)?;
            }
            Ok(result)
        });
        if result.is_err() {
            let mut before = before;
            for (old, new) in before.runs.iter_mut().zip(&s.state.runs) {
                if active(old)
                    && !active(new)
                    && s.runners
                        .get(text(&old["id"]))
                        .is_some_and(|r| r.signal.check().is_err())
                {
                    stop_run(&s.runners, old, "INTERRUPTED", "cancelled");
                }
            }
            s.state = before;
            if let Some(path) = created.and_then(|path| s.file(&path).ok()) {
                if op == "register" {
                    let _ = fs::remove_file(path);
                } else {
                    let _ = fs::remove_dir_all(path);
                }
            }
            for i in 0..s.tombstones.len() {
                s.purge(i)?;
            }
            s.persist()?;
        }
        result
    }
}

impl State {
    fn valid(&self, ledger_id: &str) -> bool {
        fn record(v: &Value) -> bool {
            v.is_object() && v["id"].is_string()
        }
        fn sample(v: &Value) -> bool {
            record(v)
                && validation::hash(&v["preparedHash"])
                && validation::hash(&v["originalHash"])
                && v["relations"].is_array()
                && v["rights"].is_object()
        }
        self.schema == STORE_SCHEMA
            && self.ledger_id == ledger_id
            && [&self.locked, &self.lock_hashes, &self.lock_relations]
                .iter()
                .all(|v| v.is_object())
            && self
                .retired_test_hashes
                .iter()
                .all(|h| validation::hash(&json!(h)))
            && self.consents.iter().all(record)
            && self
                .samples
                .values()
                .all(|h| !h.is_empty() && h.iter().all(sample))
            && self.versions.iter().all(|v| {
                record(v)
                    && v["samples"]
                        .as_array()
                        .is_some_and(|a| a.iter().all(sample))
                    && v["splits"].is_object()
                    && v["groups"].is_object()
            })
            && self.runs.iter().all(|r| {
                record(r)
                    && r["results"]
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_object))
            })
            && self
                .exports
                .iter()
                .chain(&self.prepared)
                .all(|a| record(a) && a["files"].is_array())
    }
}

impl Store {
    pub(super) fn file(&self, relative: &Path) -> Result<PathBuf> {
        if relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
            || relative.to_string_lossy().contains(':')
        {
            return Err(permission());
        }
        let path = self.root.join(relative);
        local_path(&path)?;
        Ok(path)
    }
    pub(super) fn write(&self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let path = self.file(relative)?;
        fs::create_dir_all(path.parent().ok_or_else(permission)?).map_err(|_| storage())?;
        self.file(relative)?;
        let name = path.file_name().ok_or_else(permission)?.to_string_lossy();
        let pending = path.with_file_name(format!("{name}.pending"));
        reparse_checked(&pending)?;
        match fs::remove_file(&pending) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(storage()),
        }
        let result = (|| {
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&pending)?;
            output.write_all(bytes)?;
            output.sync_all()?;
            drop(output);
            fs::rename(&pending, &path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&pending);
            return Err(storage());
        }
        Ok(())
    }
    fn json_file(&self, file: &str, value: &Value) -> Result<()> {
        self.write(Path::new(file), js_json(value).as_bytes())
    }
    pub(super) fn current(&self) -> Result<()> {
        if self.closed {
            Err(AppError::new("STATE_CONFLICT"))
        } else {
            Ok(())
        }
    }
    pub(super) fn persist(&mut self) -> Result<()> {
        self.reconcile_contacts()?;
        self.json_file(
            STATE,
            &serde_json::to_value(&self.state).map_err(|_| AppError::unexpected())?,
        )
    }

    fn reconcile_contacts(&mut self) -> Result<()> {
        let mut keys = self.contacts.clone();
        keys.extend(
            self.state
                .retired_test_hashes
                .iter()
                .map(|h| hash_payload(&json!(["test-hash", h]))),
        );
        for v in self
            .state
            .versions
            .iter()
            .filter(|v| v["contaminated"] == true)
        {
            for s in rows(&v["samples"])
                .iter()
                .filter(|s| v["splits"][text(&s["id"])] == "test")
            {
                keys.extend(identity_keys(s));
            }
        }
        if !keys.is_empty() {
            let all: Vec<_> = self
                .state
                .samples
                .values()
                .flatten()
                .chain(self.state.versions.iter().flat_map(|v| rows(&v["samples"])))
                .map(|s| identity_keys(s).collect::<Vec<_>>())
                .collect();
            loop {
                let count = keys.len();
                for ids in &all {
                    if ids.iter().any(|k| keys.contains(k)) {
                        keys.extend(ids.iter().cloned());
                    }
                }
                if keys.len() == count {
                    break;
                }
            }
        }
        if !self.file(Path::new(CONTACTS))?.exists() || keys != self.contacts {
            self.json_file(CONTACTS, &json!({"schema":CONTACT_SCHEMA,"keys":keys}))?;
        }
        self.contacts = keys;
        let mut versions = Vec::new();
        for v in &mut self.state.versions {
            if rows(&v["samples"])
                .iter()
                .any(|s| identity_keys(s).any(|k| self.contacts.contains(&k)))
            {
                v["contaminated"] = json!(true);
                versions.push(v["id"].clone());
            }
        }
        self.invalidate_runs(&versions, "TEST_CONTAMINATED");
        Ok(())
    }

    fn head(&self, image: &Value, purpose: &Value) -> Option<&Value> {
        self.state
            .consents
            .iter()
            .rev()
            .find(|c| c["imageAssetId"] == *image && c["purpose"] == *purpose)
    }
    fn rights_valid(rights: &Value, purpose: Option<&Value>) -> bool {
        let now = now_millis();
        rights["licenseStatus"] == "allowed"
            && rights["redactionStatus"] == "approved"
            && ["retainUntil", "reviewAt"]
                .iter()
                .all(|k| validation::date_ms(text(&rights[*k])).is_some_and(|t| t > now))
            && purpose.is_none_or(|p| rows(&rights["purposes"]).contains(p))
    }
    pub(super) fn authorized(&self, s: &Value, purpose: Option<&Value>) -> Result<()> {
        if self
            .tombstones
            .iter()
            .any(|t| s["id"] == t.sample_id || s["preparedHash"] == t.prepared_hash)
        {
            return Err(AppError::new("DATASET_WITHDRAWN"));
        }
        if !self
            .head(&s["imageAssetId"], &json!("dataset"))
            .is_some_and(|c| {
                c["id"] == s["consentId"]
                    && c["decision"] == "grant"
                    && c["epoch"] == self.state.epoch
                    && c["preparedHash"] == s["preparedHash"]
                    && !c["rights"].is_null()
                    && hash_payload(&c["rights"]) == hash_payload(&s["rights"])
            })
        {
            return Err(AppError::new("CONSENT_REQUIRED"));
        }
        if !Self::rights_valid(&s["rights"], purpose) {
            return Err(AppError::new("LICENCE_REQUIRED"));
        }
        Ok(())
    }
    pub(super) fn upload_allowed(&self, s: &Value, manifest: &Value) -> Result<()> {
        if self
            .head(&s["imageAssetId"], &json!("recognition"))
            .is_some_and(|c| {
                c["decision"] == "grant"
                    && c["epoch"] == self.state.epoch
                    && c["preparedHash"] == s["preparedHash"]
                    && c["runManifestHash"] == *manifest
            })
        {
            Ok(())
        } else {
            Err(AppError::new("CONSENT_REQUIRED"))
        }
    }
    fn latest(&self, id: &Value) -> Result<&Value> {
        self.state
            .samples
            .get(text(id))
            .and_then(|h| h.last())
            .ok_or_else(|| {
                AppError::new(if self.tombstones.iter().any(|t| *id == t.sample_id) {
                    "DATASET_WITHDRAWN"
                } else {
                    "NOT_FOUND"
                })
            })
    }
    pub(super) fn version(&self, id: &Value) -> Result<&Value> {
        let v = by_id(&self.state.versions, id).ok_or_else(|| AppError::new("NOT_FOUND"))?;
        match text(&v["status"]) {
            "active" => {}
            "withdrawn" => return Err(AppError::new("DATASET_WITHDRAWN")),
            _ => return Err(AppError::new("DATASET_INVALID")),
        }
        for s in rows(&v["samples"]) {
            self.authorized(s, None)?;
        }
        if hash_payload(&self.manifest(v, &rows(&v["samples"]).iter().collect::<Vec<_>>()))
            != v["manifestHash"]
        {
            return Err(AppError::new("HASH_MISMATCH"));
        }
        Ok(v)
    }
    pub(super) fn run(&self, id: &Value) -> Result<&Value> {
        by_id(&self.state.runs, id).ok_or_else(|| AppError::new("NOT_FOUND"))
    }
    pub(super) fn image(&self, s: &Value) -> Result<Vec<u8>> {
        let bytes = fs::read(
            self.file(&Path::new("images").join(format!("{}.png", text(&s["preparedHash"]))))?,
        )
        .map_err(|_| storage())?;
        if bytes_hash(&bytes) != s["preparedHash"] {
            return Err(AppError::new("HASH_MISMATCH"));
        }
        Ok(bytes)
    }
    pub(super) fn sweep(&mut self) -> Result<()> {
        let expired: Vec<_> = self
            .current_samples()
            .filter(|s| !Self::rights_valid(&s["rights"], None))
            .map(|s| s["id"].clone())
            .collect();
        for id in &expired {
            self.withdraw(id)?;
        }
        if !expired.is_empty() {
            self.state.revision += 1;
            self.persist()?;
        }
        Ok(())
    }
    fn read(&self, c: &Value) -> Result<Value> {
        let id = &c["id"];
        match text(&c["kind"]) {
            "summary" => Ok(self.summary()),
            "sample" => {
                let s = self.latest(id)?;
                self.authorized(s, None)?;
                if self.state.locked[text(id)] == "test" {
                    return Err(AppError::new("DATASET_LOCKED"));
                }
                let history: Vec<_> = self.state.samples[text(id)]
                    .iter()
                    .filter(|s| self.authorized(s, None).is_ok())
                    .collect();
                Ok(json!({"sample":s,"history":history}))
            }
            "version" => {
                let v = self.version(id)?;
                let mut safe = omit(v, &["synonyms"]);
                safe["samples"] = json!(rows(&v["samples"])
                    .iter()
                    .map(|s| select(
                        s,
                        &[
                            "id",
                            "version",
                            "kind",
                            "imageAssetId",
                            "preparedHash",
                            "primaryScene"
                        ]
                    ))
                    .collect::<Vec<_>>());
                Ok(safe)
            }
            "blinded" => {
                let r = self.run(id)?;
                let v = self.version(&r["datasetVersionId"])?;
                if r["split"] == "test" && r["intent"] != "final" {
                    return Err(AppError::new("DATASET_LOCKED"));
                }
                let pairs = rows(&r["pairPool"])
                    .iter()
                    .map(|p| omit(p, &["positive", "hardNegative"]))
                    .collect::<Vec<_>>();
                let results=rows(&r["results"]).iter().map(|row|{
                    let predictions:Vec<_>=rows(&row["predictions"]).iter().enumerate().map(|(i,p)|{
                        let evidence:Vec<_>=rows(&p["evidence"]).iter().map(|e|select(e,&["region","field"])).collect();
                        json!({"ordinal":i,"evidence":evidence})
                    }).collect();
                    json!({"sampleId":row["sampleId"],"status":row["status"],"predictions":predictions})
                }).collect::<Vec<_>>();
                let labels=rows(&v["samples"]).iter().filter(|s|v["splits"][text(&s["id"])]==r["split"]).map(|s|{
                    let labels:Vec<_>=rows(&s["labels"]).iter().map(|l|{
                        let regions:Vec<_>=rows(&l["value"]["evidence"]).iter().map(|e|&e["region"]).collect();
                        json!({"labelId":l["labelId"],"ordinal":l["ordinal"],"regions":regions})
                    }).collect();
                    json!({"sampleId":s["id"],"labels":labels})
                }).collect::<Vec<_>>();
                Ok(json!({"runId":id,"pairPool":pairs,"results":results,"labels":labels}))
            }
            _ => {
                let mut r = self.readable_run(self.run(id)?);
                if r["split"] == "test" {
                    r["results"] = json!(rows(&r["results"])
                        .iter()
                        .map(|v| omit(v, &["predictions"]))
                        .collect::<Vec<_>>());
                    r["pairPool"] = json!(rows(&r["pairPool"])
                        .iter()
                        .map(|v| omit(v, &["positive", "hardNegative"]))
                        .collect::<Vec<_>>());
                    r["duplicateOutput"] = json!([]);
                    r["duplicatePredictions"] = json!([]);
                    r["alignment"] = Value::Null;
                }
                Ok(r)
            }
        }
    }
    fn readable_run(&self, run: &Value) -> Value {
        let mut r = run.clone();
        if let Err(e) = self.version(&r["datasetVersionId"]) {
            for k in ["report", "alignment", "alignmentHash", "alignmentReviewer"] {
                r[k] = Value::Null;
            }
            for k in ["pairPool", "duplicateOutput", "duplicatePredictions"] {
                r[k] = json!([]);
            }
            for row in r["results"].as_array_mut().unwrap() {
                row["predictions"] = json!([]);
            }
            if r["invalidReason"].is_null() {
                r["invalidReason"] = json!(e.code());
            }
        }
        r
    }
    fn summary(&self) -> Value {
        let samples: Vec<_> = self
            .current_samples()
            .map(|s| {
                select(
                    s,
                    &[
                        "id",
                        "version",
                        "kind",
                        "primaryScene",
                        "reviewStatus",
                        "preparedHash",
                        "consentId",
                    ],
                )
            })
            .collect();
        let versions: Vec<_> = self
            .state
            .versions
            .iter()
            .map(|v| {
                select(
                    v,
                    &[
                        "id",
                        "tag",
                        "manifestHash",
                        "status",
                        "exploratory",
                        "contaminated",
                    ],
                )
            })
            .collect();
        let runs: Vec<_> = self
            .state
            .runs
            .iter()
            .map(|r| {
                select(
                    &self.readable_run(r),
                    &["id", "status", "scope", "provider", "report"],
                )
            })
            .collect();
        let consents: Vec<_> = self
            .state
            .consents
            .iter()
            .map(|c| {
                let mut safe = c.clone();
                if c["epoch"] != self.state.epoch
                    || !self
                        .head(&c["imageAssetId"], &c["purpose"])
                        .is_some_and(|h| h["id"] == c["id"])
                    || !Self::rights_valid(&c["rights"], None)
                {
                    safe["rights"] = Value::Null;
                }
                safe
            })
            .collect();
        let withdrawals: Vec<_> = self
            .tombstones
            .iter()
            .map(|t| omit(&json!(t), &["preparedHash"]))
            .collect();
        let exports: Vec<_> = self
            .state
            .exports
            .iter()
            .map(|e| {
                select(
                    e,
                    &["id", "versionId", "status", "recipient", "manifestHash"],
                )
            })
            .collect();
        json!({"samples":samples,"versions":versions,"runs":runs,"consents":consents,"withdrawals":withdrawals,
            "exports":exports,"revision":self.state.revision,"trainingSubmitSupported":false,"trained":false})
    }
    pub(super) fn manifest(&self, v: &Value, selected: &[&Value]) -> Value {
        let mut manifest = select(
            v,
            &[
                "specVersions",
                "categorySnapshot",
                "categorySnapshotHash",
                "synonyms",
                "synonymVersion",
                "seed",
                "algorithm",
                "testLocked",
            ],
        );
        manifest["format"] = json!("bk-dataset-manifest.v1");
        manifest["datasetVersionId"] = v["id"].clone();
        let mut samples:Vec<_>=selected.iter().map(|s|{
            let id=text(&s["id"]);
            let scope=by_id(&self.state.consents,&s["consentId"]).map(|c|&c["scopeHash"]);
            json!({"sampleId":id,"version":s["version"],"kind":s["kind"],"preparedHash":s["preparedHash"],"byteSize":s["byteSize"],
                "group":v["groups"][id],"split":v["splits"][id],"labelHash":hash_payload(&s["labels"]),"predictionHash":hash_payload(&s["prediction"]),
                "consentId":s["consentId"],"scopeHash":scope,"noticeVersion":NOTICE,"licensePurposes":s["rights"]["purposes"],
                "redactionStatus":s["rights"]["redactionStatus"],"reviewStatus":s["reviewStatus"]})
        }).collect();
        samples.sort_by(|a, b| text(&a["sampleId"]).cmp(text(&b["sampleId"])));
        manifest["samples"] = json!(samples);
        manifest
    }
    fn validate(&self, v: &Value) -> Value {
        let samples: Vec<_> = rows(&v["samples"]).iter().collect();
        let mut errors = Vec::new();
        for s in &samples {
            if let Err(e) = self
                .authorized(s, None)
                .and_then(|_| self.image(s))
                .and_then(|_| {
                    validate_labels(&s["labels"], rows(&v["categorySnapshot"])).map_err(invalid)
                })
            {
                let code = if e.code() == "STORAGE_UNAVAILABLE" {
                    "DATASET_INVALID"
                } else {
                    e.code()
                };
                errors.push(json!({"sampleId":s["id"],"code":code}));
            }
        }
        if hash_payload(&self.manifest(v, &samples)) != v["manifestHash"] {
            errors.push(json!({"sampleId":"version","code":"HASH_MISMATCH"}));
        }
        let total = errors.len();
        errors.truncate(1000);
        json!({"valid":total==0,"scope":"structural_and_authorization","qualityPassed":false,"errors":errors,"totalIssueCount":total,
            "sampleCount":samples.len(),"groupCount":v["groups"].as_object().unwrap().values().collect::<HashSet<_>>().len(),
            "manifestHash":v["manifestHash"],"datasetRevision":self.state.revision})
    }
    fn apply(&mut self, c: &Value, ledger: &mut LedgerStore) -> Result<Value> {
        match text(&c["op"]) {
            "consent" => self.consent(c, ledger),
            "register" => self.register(c, ledger),
            "label" => self.label(c, &categories(ledger)?),
            "link" => self.link(c),
            "version" => self.create_version(c, &categories(ledger)?),
            "validate" => Ok(self.validate(self.version(&c["versionId"])?)),
            "reauthorize" => self.reauthorize(c),
            "validatePrepared" => self.validate_prepared(c),
            "export" => self.export(c),
            "prepare" => self.prepare(c),
            "submit" | "trainingStatus" => {
                self.version(&c["versionId"])?;
                Err(reason("UNSUPPORTED", "unsupported"))
            }
            "align" => self.align(c),
            "cancel" => {
                let r = self
                    .state
                    .runs
                    .iter_mut()
                    .find(|r| r["id"] == c["runId"])
                    .ok_or_else(|| AppError::new("NOT_FOUND"))?;
                if !active(r) {
                    return Err(AppError::new("STATE_CONFLICT"));
                }
                stop_run(&self.runners, r, "CANCELLED", "cancelled");
                Ok(json!({"runId":r["id"],"status":r["status"]}))
            }
            "contaminate" => {
                self.version(&c["versionId"])?;
                let v = self
                    .state
                    .versions
                    .iter_mut()
                    .find(|v| v["id"] == c["versionId"])
                    .unwrap();
                v["contaminated"] = json!(true);
                self.state.retired_test_hashes.extend(
                    rows(&v["samples"])
                        .iter()
                        .filter(|s| v["splits"][text(&s["id"])] == "test")
                        .map(|s| text(&s["preparedHash"]).to_owned()),
                );
                self.invalidate_runs(std::slice::from_ref(&c["versionId"]), "TEST_CONTAMINATED");
                Ok(json!({"versionId":c["versionId"],"contaminated":true}))
            }
            "withdraw" => self.withdraw(&c["sampleId"]),
            _ => Err(AppError::new("PAYLOAD_INVALID")),
        }
    }
    fn consent(&mut self, c: &Value, ledger: &mut LedgerStore) -> Result<Value> {
        let old = self.head(&c["imageAssetId"], &c["purpose"]);
        if old.map_or(&Value::Null, |h| &h["id"]) != &c["supersedesId"] {
            return Err(AppError::new("VERSION_CONFLICT"));
        }
        if c["decision"] == "grant" {
            ledger_image(ledger, c)?;
            if c["purpose"] == "dataset" && !Self::rights_valid(&c["rights"], None) {
                return Err(AppError::new("LICENCE_REQUIRED"));
            }
            if c["purpose"] == "recognition" && c["runManifestHash"].is_null() {
                return Err(AppError::new("CONSENT_REQUIRED"));
            }
        }
        let mut scope = select(
            c,
            &[
                "imageAssetId",
                "preparedHash",
                "purpose",
                "rights",
                "runManifestHash",
                "noticeVersion",
            ],
        );
        scope["epoch"] = json!(self.state.epoch);
        let digest = hash_payload(&scope);
        let id = uuid();
        let mut record = c.clone();
        // The reference spreads the command into the persisted consent record.
        for (k, v) in [
            ("id", json!(id)),
            ("epoch", json!(self.state.epoch)),
            ("createdAt", json!(now_iso())),
            ("scopeHash", json!(digest)),
        ] {
            record[k] = v;
        }
        self.state.consents.push(record);
        if c["decision"] == "withdraw" {
            if c["purpose"] == "dataset" {
                let ids: Vec<_> = self
                    .current_samples()
                    .filter(|s| s["imageAssetId"] == c["imageAssetId"])
                    .map(|s| s["id"].clone())
                    .collect();
                for id in ids {
                    self.withdraw(&id)?;
                }
            } else {
                self.stop_all("CONSENT_REQUIRED", "cancelled");
            }
        }
        Ok(json!({"consentId":id,"scopeHash":digest}))
    }
    fn register(&mut self, c: &Value, ledger: &mut LedgerStore) -> Result<Value> {
        let consent = self
            .head(&c["imageAssetId"], &json!("dataset"))
            .filter(|h| h["id"] == c["consentId"] && !h["rights"].is_null())
            .ok_or_else(|| AppError::new("CONSENT_REQUIRED"))?;
        if self
            .state
            .samples
            .values()
            .filter_map(|h| h.last())
            .any(|s| s["preparedHash"] == c["preparedHash"])
        {
            return Err(invalid("DUPLICATE_IMAGE"));
        }
        let (image, original) = ledger_image(ledger, c)?;
        let (prediction, metadata) = if c["predictionJobId"].is_null() {
            (json!([]), Value::Null)
        } else {
            ledger_prediction(ledger, c)?
        };
        let id = uuid();
        let mut s = select(
            c,
            &[
                "kind",
                "imageAssetId",
                "preparedHash",
                "consentId",
                "relations",
                "primaryScene",
                "secondaryScenes",
                "predictionJobId",
            ],
        );
        for (k, v) in [
            ("id", json!(id)),
            ("version", json!(1)),
            ("originalHash", json!(original)),
            ("byteSize", json!(image.len())),
            ("rights", consent["rights"].clone()),
            ("labels", Value::Null),
            ("annotator", Value::Null),
            ("reviewer", Value::Null),
            ("reviewMode", Value::Null),
            ("reviewedAt", Value::Null),
            ("reviewStatus", json!("unlabelled")),
            ("predictionAvailable", json!(!metadata.is_null())),
            ("prediction", prediction),
            ("predictionMetadata", metadata),
            ("previousVersion", Value::Null),
            ("reason", json!("registered")),
            ("createdAt", json!(now_iso())),
        ] {
            s[k] = v;
        }
        self.authorized(&s, None)?;
        if bytes_hash(&image) != s["preparedHash"] {
            return Err(AppError::new("HASH_MISMATCH"));
        }
        self.write(
            &Path::new("images").join(format!("{}.png", text(&s["preparedHash"]))),
            &image,
        )?;
        self.state.samples.insert(id.clone(), vec![s]);
        self.state.sample_order.push(id.clone());
        Ok(json!({"sampleId":id,"version":1}))
    }
    fn next(&mut self, mut s: Value, why: &Value) -> Value {
        let version = count(&s["version"]) + 1;
        s["previousVersion"] = s["version"].clone();
        s["version"] = json!(version);
        s["reason"] = why.clone();
        s["createdAt"] = json!(now_iso());
        let id = text(&s["id"]).to_owned();
        self.state.samples.get_mut(&id).unwrap().push(s);
        json!({"sampleId":id,"version":version})
    }
    fn label(&mut self, c: &Value, categories: &[Value]) -> Result<Value> {
        let s = self.latest(&c["id"])?.clone();
        self.authorized(&s, None)?;
        if count(&s["version"]) != count(&c["expectedVersion"]) {
            return Err(AppError::new("VERSION_CONFLICT"));
        }
        let test = self.state.locked[text(&c["id"])] == "test";
        if test && (c["correctionOfLockedTest"] != true || c["reviewer"].is_null()) {
            return Err(AppError::new("DATASET_LOCKED"));
        }
        validate_labels(&c["labels"], categories).map_err(invalid)?;
        let same = c["reviewer"] == c["annotator"];
        let reviewed = !c["reviewer"].is_null();
        if reviewed && (same != (c["reviewMode"] == "same_person") || c["reviewMode"].is_null()) {
            return Err(invalid("REVIEW_IDENTITY"));
        }
        if same
            && (s["reviewStatus"] != "labelled"
                || s["annotator"] != c["annotator"]
                || hash_payload(&c["labels"]) != hash_payload(&s["labels"]))
        {
            return Err(invalid("SECOND_REVIEW_REQUIRED"));
        }
        if test {
            let mut invalidated = Vec::new();
            for v in &mut self.state.versions {
                if by_id(rows(&v["samples"]), &c["id"]).is_some() {
                    v["status"] = json!("invalid");
                    invalidated.push(v["id"].clone());
                }
            }
            self.invalidate_runs(&invalidated, "TEST_LABEL_CORRECTED");
        }
        let mut next = s;
        for k in ["labels", "annotator", "reviewer", "reviewMode"] {
            next[k] = c[k].clone();
        }
        next["reviewedAt"] = if reviewed {
            json!(now_iso())
        } else {
            Value::Null
        };
        next["reviewStatus"] = if reviewed {
            json!("reviewed")
        } else {
            json!("labelled")
        };
        Ok(self.next(next, &c["reason"]))
    }
    fn link(&mut self, c: &Value) -> Result<Value> {
        for id in rows(&c["ids"]) {
            let mut s = self.latest(id)?.clone();
            self.authorized(&s, None)?;
            s["relations"] = json!(unique(
                rows(&s["relations"])
                    .iter()
                    .cloned()
                    .chain([c["relation"].clone()])
            ));
            self.next(s, &c["reason"]);
        }
        let all = self.latest_samples();
        let groups = split::group_samples(&all);
        let mut splits = HashMap::<_, Vec<_>>::new();
        for s in &all {
            let id = text(&s["id"]);
            splits
                .entry(&groups[id])
                .or_default()
                .push(&self.state.locked[id]);
        }
        let leakage = splits.into_values().any(split::leakage);
        if leakage {
            let versions: Vec<_> = self
                .state
                .versions
                .iter_mut()
                .map(|v| {
                    v["status"] = json!("invalid");
                    v["id"].clone()
                })
                .collect();
            self.invalidate_runs(&versions, "SPLIT_LEAKAGE");
        }
        Ok(json!({"linked":c["ids"],"leakage":leakage}))
    }
    fn current_samples(&self) -> impl Iterator<Item = &Value> {
        self.state
            .sample_order
            .iter()
            .filter_map(|id| self.state.samples[id].last())
    }

    fn latest_samples(&self) -> Vec<Value> {
        self.current_samples().cloned().collect()
    }
    fn create_version(&mut self, c: &Value, categories: &[Value]) -> Result<Value> {
        if self.state.versions.iter().any(|v| v["tag"] == c["tag"]) {
            return Err(AppError::new("VERSION_CONFLICT"));
        }
        let mut samples = rows(&c["sampleIds"])
            .iter()
            .map(|id| self.latest(id).cloned())
            .collect::<Result<Vec<_>>>()?;
        samples.sort_by(|a, b| text(&a["id"]).cmp(text(&b["id"])));
        for s in &samples {
            self.authorized(s, None)?;
            self.image(s)?;
            if s["labels"].is_null() || s["reviewStatus"] != "reviewed" {
                return Err(invalid("HUMAN_REVIEW_REQUIRED"));
            }
            validate_labels(&s["labels"], categories).map_err(invalid)?;
        }
        let all = self.latest_samples();
        let all_groups = split::group_samples(&all);
        let selected: HashSet<_> = samples.iter().map(|s| text(&s["id"])).collect();
        let selected_groups: HashSet<_> = selected.iter().map(|id| &all_groups[*id]).collect();
        if all.iter().any(|s| {
            !selected.contains(text(&s["id"]))
                && selected_groups.contains(&all_groups[text(&s["id"])])
        }) {
            return Err(invalid("PARTIAL_GROUP"));
        }
        let mut locked = self.state.locked.clone();
        for s in &samples {
            if self.state.lock_hashes[text(&s["preparedHash"])] == "test"
                || self.state.lock_hashes[text(&s["originalHash"])] == "test"
                || relation_keys(s).any(|k| self.state.lock_relations[k] == "test")
            {
                locked[text(&s["id"])] = json!("test");
            }
        }
        let (groups, splits, exploratory) = split::split_samples(&samples, &c["seed"], &locked)
            .map_err(|_| AppError::new("SPLIT_LEAKAGE"))?;
        let id = uuid();
        let contaminated = samples
            .iter()
            .any(|s| identity_keys(s).any(|k| self.contacts.contains(&k)));
        let mut v = json!({"id":id,"tag":c["tag"],"groups":groups,"splits":splits,"exploratory":exploratory,"seed":c["seed"],
            "algorithm":"group-sse.v1","samples":samples,"categorySnapshot":categories,"categorySnapshotHash":hash_payload(&json!(categories)),
            "synonyms":c["synonyms"],"synonymVersion":c["synonymVersion"],"testLocked":true,"contaminated":contaminated,"status":"active",
            "epoch":self.state.epoch,"specVersions":{"dataset":"dataset-spec.v1","evaluation":"evaluation-spec.v1","schema":SCHEMA,"label":"label-policy.v1"},
            "createdAt":now_iso()});
        let digest = hash_payload(&self.manifest(&v, &samples.iter().collect::<Vec<_>>()));
        v["manifestHash"] = json!(digest);
        for s in &samples {
            let id = text(&s["id"]);
            let split = &splits[id];
            self.state.locked[id] = split.clone();
            self.state.lock_hashes[text(&s["preparedHash"])] = split.clone();
            self.state.lock_hashes[text(&s["originalHash"])] = split.clone();
            for key in relation_keys(s) {
                self.state.lock_relations[key] = split.clone();
            }
        }
        self.state.versions.push(v);
        Ok(json!({"versionId":id,"manifestHash":digest,"exploratory":exploratory}))
    }
    fn reauthorize(&mut self, c: &Value) -> Result<Value> {
        let mut s = self.latest(&c["sampleId"])?.clone();
        if count(&s["version"]) != count(&c["expectedVersion"]) {
            return Err(AppError::new("VERSION_CONFLICT"));
        }
        let h = self
            .head(&s["imageAssetId"], &json!("dataset"))
            .filter(|h| h["id"] == c["consentId"] && !h["rights"].is_null())
            .ok_or_else(|| AppError::new("CONSENT_REQUIRED"))?;
        s["consentId"] = h["id"].clone();
        s["rights"] = h["rights"].clone();
        self.authorized(&s, None)?;
        self.image(&s)?;
        Ok(self.next(s, &json!("explicit_reauthorization")))
    }
    fn align(&mut self, c: &Value) -> Result<Value> {
        let mut run = self.run(&c["runId"])?.clone();
        let version = self.version(&run["datasetVersionId"])?;
        if run["status"] != "completed"
            || !run["invalidReason"].is_null()
            || !run["alignment"].is_null()
        {
            return Err(AppError::new("STATE_CONFLICT"));
        }
        if !rows(&c["duplicatePredictions"]).is_empty() {
            return Err(invalid("DUPLICATE_HINTS_ARE_RUNNER_OWNED"));
        }
        let mut predictions = HashSet::new();
        let mut labels = HashSet::new();
        for a in rows(&c["alignment"]) {
            let id = &a["sampleId"];
            let label = by_id(rows(&version["samples"]), id).is_some_and(|s| {
                rows(&s["labels"])
                    .iter()
                    .any(|l| l["labelId"] == a["labelId"])
            });
            let ordinal = count(&a["predictionOrdinal"]);
            let pred = rows(&run["results"])
                .iter()
                .find(|r| r["sampleId"] == *id)
                .is_some_and(|r| rows(&r["predictions"]).get(ordinal).is_some());
            if !label
                || !pred
                || !predictions.insert((id, ordinal))
                || !labels.insert((id, &a["labelId"]))
            {
                return Err(invalid("ALIGNMENT_NOT_ONE_TO_ONE"));
            }
        }
        run["alignment"] = c["alignment"].clone();
        run["alignmentHash"] = json!(hash_payload(&run["alignment"]));
        run["alignmentReviewer"] = c["reviewer"].clone();
        run["duplicatePredictions"] = json!(map_hints(
            rows(&run["duplicateOutput"]),
            rows(&run["alignment"]),
            rows(&run["pairPool"])
        ));
        let report = metrics::score(version, &run)?;
        run["report"] = report.clone();
        *self
            .state
            .runs
            .iter_mut()
            .find(|r| r["id"] == c["runId"])
            .unwrap() = run;
        Ok(json!({"runId":c["runId"],"report":report}))
    }
    fn invalidate_runs(&mut self, versions: &[Value], code: &str) {
        for r in self
            .state
            .runs
            .iter_mut()
            .filter(|r| versions.contains(&r["datasetVersionId"]))
        {
            if active(r) {
                stop_run(&self.runners, r, code, "cancelled");
            }
            r["invalidReason"] = json!(code);
            r["report"] = Value::Null;
        }
    }
    fn stop_all(&mut self, code: &str, status: &str) {
        for r in self.state.runs.iter_mut().filter(|r| active(r)) {
            stop_run(&self.runners, r, code, status);
        }
    }

    fn withdraw(&mut self, id: &Value) -> Result<Value> {
        let existing = self.tombstones.iter().position(|t| *id == t.sample_id);
        let i = if let Some(i) = existing {
            i
        } else {
            let s = self.latest(id)?;
            self.tombstones.push(Tombstone {
                id: uuid(),
                sample_id: text(id).into(),
                prepared_hash: text(&s["preparedHash"]).into(),
                version_hashes: self
                    .state
                    .versions
                    .iter()
                    .filter(|v| by_id(rows(&v["samples"]), id).is_some())
                    .map(|v| text(&v["manifestHash"]).into())
                    .collect(),
                local_deleted: false,
                backup_status: "not_in_ledger_backups".into(),
                external_copies: if self
                    .state
                    .exports
                    .iter()
                    .any(|e| rows(&e["sampleIds"]).contains(id))
                {
                    "unknown"
                } else {
                    "none"
                }
                .into(),
                created_at: now_iso(),
            });
            if let Err(e) = self.json_file(WITHDRAWALS, &json!(self.tombstones)) {
                self.tombstones.pop();
                return Err(e);
            }
            self.tombstones.len() - 1
        };
        self.purge(i)?;
        let t = &self.tombstones[i];
        let mut result = json!({"withdrawalId":t.id,"blocked":true,"localDeleted":t.local_deleted,"externalCopies":t.external_copies});
        if existing.is_none() {
            result["backupStatus"] = json!(t.backup_status);
        }
        Ok(result)
    }
    fn purge(&mut self, i: usize) -> Result<()> {
        let t = self.tombstones[i].clone();
        let id = json!(t.sample_id);
        self.stop_all("DATASET_WITHDRAWN", "cancelled");
        self.state.samples.remove(&t.sample_id);
        self.state
            .sample_order
            .retain(|sample| *sample != t.sample_id);
        self.state.receipts.clear();
        for c in &mut self.state.consents {
            if c["preparedHash"] == t.prepared_hash {
                c["rights"] = Value::Null;
            }
        }
        let mut affected = Vec::new();
        for v in &mut self.state.versions {
            if by_id(rows(&v["samples"]), &id).is_some()
                || t.version_hashes.iter().any(|h| v["manifestHash"] == *h)
            {
                v["status"] = json!("withdrawn");
                v["samples"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|s| s["id"] != id);
                v["synonyms"] = json!({});
                affected.push(v["id"].clone());
            }
        }
        for r in &mut self.state.runs {
            if affected.contains(&r["datasetVersionId"]) {
                for (k, v) in [
                    ("status", json!("cancelled")),
                    ("invalidReason", json!("DATASET_WITHDRAWN")),
                    ("results", json!([])),
                    ("alignment", Value::Null),
                    ("report", Value::Null),
                ] {
                    r[k] = v;
                }
            }
        }
        let mut artifacts = HashSet::new();
        for e in &mut self.state.exports {
            if rows(&e["sampleIds"]).contains(&id) {
                e["status"] = json!("withdrawn");
                artifacts.insert(text(&e["id"]).to_owned());
            }
            if affected.contains(&e["versionId"]) {
                artifacts.insert(text(&e["id"]).to_owned());
            }
        }
        for p in &self.state.prepared {
            if affected.contains(&p["versionId"]) {
                artifacts.insert(text(&p["id"]).to_owned());
            }
        }
        let deleted = self.purge_files(&t, &id, &affected, &artifacts).is_ok();
        if self.tombstones[i].local_deleted != deleted {
            self.tombstones[i].local_deleted = deleted;
            if let Err(e) = self.json_file(WITHDRAWALS, &json!(self.tombstones)) {
                self.tombstones[i].local_deleted = !deleted;
                return Err(e);
            }
        }
        Ok(())
    }
    fn purge_files(
        &self,
        t: &Tombstone,
        id: &Value,
        versions: &[Value],
        affected: &HashSet<String>,
    ) -> Result<()> {
        for name in [
            format!("{}.png", t.prepared_hash),
            format!("{}.png.pending", t.prepared_hash),
        ] {
            match fs::remove_file(self.file(&Path::new("images").join(name))?) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => return Err(storage()),
            }
        }
        let artifacts = Path::new("artifacts");
        let directory = self.file(artifacts)?;
        if !directory.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(directory).map_err(|_| storage())? {
            let name = entry.map_err(|_| storage())?.file_name();
            let value = json!(name.to_string_lossy());
            if !validation::artifact_id(&value) && !validation::hash(&value) {
                return Err(permission());
            }
            let rel = artifacts.join(&name);
            let dir = self.file(&rel)?;
            let mut remove = affected.contains(text(&value));
            for metadata in [
                "scope.json",
                "manifest.json",
                "prepared.json",
                "manifest.json.pending",
                "prepared.json.pending",
            ] {
                if remove {
                    break;
                }
                if let Some(m) = read_json::<Value>(&self.file(&rel.join(metadata))?)? {
                    remove |= versions.contains(&m["datasetVersionId"])
                        || rows(&m["samples"]).iter().any(|s| s["sampleId"] == *id);
                }
            }
            if remove {
                fs::remove_dir_all(dir).map_err(|_| storage())?;
            }
        }
        Ok(())
    }
}
pub(super) fn elapsed(runners: &HashMap<String, Runner>, r: &Value) -> u64 {
    runners.get(text(&r["id"])).map_or_else(
        || {
            let date = r["acceptedAt"]
                .as_str()
                .or_else(|| r["startedAt"].as_str())
                .and_then(validation::date_ms)
                .unwrap_or_else(now_millis);
            now_millis().saturating_sub(date).max(0) as u64
        },
        |r| (r.accepted.elapsed().as_secs_f64() * 1000.0).round() as u64,
    )
}
pub(super) fn stop_run(
    runners: &HashMap<String, Runner>,
    r: &mut Value,
    reason: &str,
    status: &str,
) {
    let duration = elapsed(runners, r);
    r["status"] = json!(status);
    r["invalidReason"] = json!(reason);
    r["finishedAt"] = json!(now_iso());
    r["report"] = Value::Null;
    for row in r["results"].as_array_mut().unwrap() {
        if row["status"] == "processing"
            || row["status"] == "unprocessed" && count(&row["attempts"]) > 0
        {
            row["status"] = json!(status);
            row["errorCode"] = json!(reason);
            row["durationMs"] = json!(duration);
            row["predictions"] = json!([]);
        }
    }
    if let Some(runner) = runners.get(text(&r["id"])) {
        runner.signal.cancel();
    }
}
fn categories(ledger: &LedgerStore) -> Result<Vec<Value>> {
    Ok(ledger
        .csv_categories()?
        .iter()
        .map(|c| select(c, &["id", "name"]))
        .collect())
}
fn ledger_image(ledger: &mut LedgerStore, c: &Value) -> Result<(Vec<u8>, String)> {
    let ctx = ledger.import_context(false)?;
    let id = text(&c["imageAssetId"]);
    let hash = text(&c["preparedHash"]);
    let original:String=ctx.db.query_row(
        "SELECT original_hash FROM image_asset WHERE id=?1 AND ledger_id=?2 AND prepared_hash=?3 AND deleted_at IS NULL",
        params![id,ctx.ledger_id,hash],|r|r.get(0)).optional().map_err(|_|AppError::unexpected())?
        .ok_or_else(||AppError::new("IMAGE_NOT_PREPARED"))?;
    let bytes = ImageService::read_prepared_in(ctx.db, ctx.ledger_id, ctx.directory, id, hash)?;
    Ok((bytes, original))
}
fn ledger_prediction(ledger: &mut LedgerStore, c: &Value) -> Result<(Value, Value)> {
    let ctx = ledger.import_context(false)?;
    let id = text(&c["predictionJobId"]);
    let metadata=ctx.db.query_row(
        "SELECT provider,actual_model,prompt_version,schema_version FROM import_job WHERE id=?1 AND ledger_id=?2 AND image_asset_id=?3 AND prepared_hash=?4 AND status='completed'",
        params![id,ctx.ledger_id,text(&c["imageAssetId"]),text(&c["preparedHash"])],|row|{
            Ok(json!({"provider":row.get::<_,String>(0)?,"actualModel":row.get::<_,Option<String>>(1)?,
                "promptVersion":row.get::<_,String>(2)?,"schemaVersion":row.get::<_,String>(3)?}))
        }).optional().map_err(|_|AppError::unexpected())?.ok_or_else(||AppError::new("DATASET_INVALID"))?;
    let mut stmt = ctx
        .db
        .prepare("SELECT proposal_json FROM candidate WHERE job_id=?1 ORDER BY ordinal")
        .map_err(|_| AppError::unexpected())?;
    let rows = stmt
        .query_map([id], |row| row.get::<_, String>(0))
        .map_err(|_| AppError::unexpected())?;
    let mut predictions = Vec::new();
    for row in rows {
        predictions.push(
            serde_json::from_str::<Value>(&row.map_err(|_| AppError::unexpected())?)
                .map_err(|_| recovery())?,
        );
    }
    Ok((json!(predictions), metadata))
}
