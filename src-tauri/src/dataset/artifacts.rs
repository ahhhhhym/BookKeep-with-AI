use super::{
    store::{Dataset, Store},
    validation, *,
};
use crate::{
    ledger::store::js_json,
    paths::{external_destination, local_path},
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
};
use uuid::Uuid;

const SAVE_LIMIT: u64 = 512 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    path: String,
    sha256: String,
    bytes: u64,
}

pub(super) struct SaveOperation {
    id: String,
    mutation: String,
    result: Mutex<Option<Result<Value>>>,
    ready: Condvar,
}

struct RemoveDirectory(Option<PathBuf>);

impl Drop for RemoveDirectory {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            if local_path(path).is_ok() {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

fn export_failed() -> AppError {
    AppError::new("EXPORT_FAILED")
}
fn mismatch() -> AppError {
    AppError::new("HASH_MISMATCH")
}
fn missing() -> AppError {
    AppError::new("ARTIFACT_MISSING")
}
fn denied() -> AppError {
    AppError::new("PERMISSION_DENIED")
}

fn artifact(id: &str) -> PathBuf {
    Path::new("artifacts").join(id)
}

fn relative(path: &str) -> Result<&Path> {
    let p = Path::new(path);
    if path.is_empty()
        || path.contains(':')
        || p.components().any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(denied());
    }
    Ok(p)
}

fn entries(record: &Value) -> Result<Vec<Entry>> {
    serde_json::from_value(record["files"].clone()).map_err(|_| AppError::new("RECOVERY_REQUIRED"))
}

fn public_sample(s: &Value) -> Value {
    let mut p = omit(
        s,
        &[
            "originalHash",
            "rights",
            "annotator",
            "reviewer",
            "predictionMetadata",
        ],
    );
    p["license"] = select(&s["rights"], &["purposes", "recipients", "retainUntil"]);
    p["license"]["status"] = json!("allowed");
    p["redactionStatus"] = s["rights"]["redactionStatus"].clone();
    p
}

fn jsonl(values: impl Iterator<Item = Value>) -> String {
    let mut output = values.map(|v| js_json(&v)).collect::<Vec<_>>().join("\n");
    output.push('\n');
    output
}

impl Store {
    fn new_artifact(
        &self,
        id: &str,
        version: &Value,
        samples: &[&Value],
    ) -> Result<RemoveDirectory> {
        let dir = self.file(&artifact(id))?;
        let parent = dir.parent().ok_or_else(denied)?;
        fs::create_dir_all(parent).map_err(|_| export_failed())?;
        self.file(&artifact(id))?;
        fs::create_dir(&dir).map_err(|_| export_failed())?;
        let cleanup = RemoveDirectory(Some(dir));
        // A withdrawal can find an interrupted export even before its final manifest exists.
        let samples: Vec<_> = samples
            .iter()
            .map(|s| json!({"sampleId":s["id"]}))
            .collect();
        let scope = json!({"datasetVersionId":version,"samples":samples});
        self.write(&artifact(id).join("scope.json"), js_json(&scope).as_bytes())?;
        Ok(cleanup)
    }

    fn remove_scope(&self, id: &str) -> Result<()> {
        fs::remove_file(self.file(&artifact(id).join("scope.json"))?).map_err(|_| export_failed())
    }

    fn write_entry(&self, id: &str, path: &str, bytes: &[u8]) -> Result<Entry> {
        self.write(&artifact(id).join(relative(path)?), bytes)?;
        Ok(Entry {
            path: path.into(),
            sha256: bytes_hash(bytes),
            bytes: bytes.len() as u64,
        })
    }

    pub(super) fn export(&mut self, c: &Value) -> Result<Value> {
        let v = self.version(&c["versionId"])?;
        if v["contaminated"] == true {
            return Err(AppError::new("DATASET_LOCKED"));
        }
        let wanted = &c["sampleIds"];
        let selected: Vec<_> = rows(&v["samples"])
            .iter()
            .filter(|s| wanted.is_null() || rows(wanted).contains(&s["id"]))
            .collect();
        if selected.is_empty() || !wanted.is_null() && selected.len() != rows(wanted).len() {
            return Err(AppError::new("DATASET_INVALID"));
        }
        let include = c["includeImages"] == true;
        for s in &selected {
            self.authorized(s, Some(&c["purpose"]))?;
            if !rows(&s["rights"]["recipients"]).contains(&c["recipient"])
                || include && s["rights"]["allowImages"] != true
            {
                return Err(AppError::new("LICENCE_REQUIRED"));
            }
            let group = &v["groups"][text(&s["id"])];
            if rows(&v["samples"])
                .iter()
                .any(|o| v["groups"][text(&o["id"])] == *group && !selected.contains(&o))
            {
                return Err(invalid("PARTIAL_GROUP"));
            }
            if v["splits"][text(&s["id"])] == "test" {
                return Err(AppError::new("DATASET_LOCKED"));
            }
        }
        let id = Uuid::new_v4().to_string();
        let mut cleanup = self.new_artifact(&id, &v["id"], &selected)?;
        let mut manifest = self.manifest(v, &selected);
        let subset = selected.len() != rows(&v["samples"]).len();
        let parent_version = if subset { v["id"].clone() } else { Value::Null };
        let parent_manifest = if subset {
            v["manifestHash"].clone()
        } else {
            Value::Null
        };
        manifest["parentDatasetVersionId"] = parent_version.clone();
        manifest["parentManifestHash"] = parent_manifest;
        let digest = if subset {
            json!(hash_payload(&manifest))
        } else {
            v["manifestHash"].clone()
        };
        let lines = jsonl(selected.iter().map(|s| {
            let sid = text(&s["id"]);
            json!({"schema":SCHEMA,"sampleId":sid,"sampleVersion":s["version"],"group":v["groups"][sid],
                "split":v["splits"][sid],"sample":public_sample(s)})
        }));
        let mut files = vec![self.write_entry(&id, "samples.jsonl", lines.as_bytes())?];
        if include {
            for s in &selected {
                files.push(self.write_entry(
                    &id,
                    &format!("images/{}.png", text(&s["preparedHash"])),
                    &self.image(s)?,
                )?);
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        for (k, value) in [
            ("manifestHash", digest.clone()),
            (
                "subsetManifestHash",
                if subset { digest.clone() } else { Value::Null },
            ),
            ("includeImages", c["includeImages"].clone()),
            ("purpose", c["purpose"].clone()),
            ("recipient", c["recipient"].clone()),
            ("withdrawalCheckRevision", json!(self.state.revision)),
            ("files", json!(files)),
            (
                "limitations",
                json!(["不授权接收方自动上传或训练；外部副本撤回须人类处理"]),
            ),
        ] {
            manifest[k] = value;
        }
        files.push(self.write_entry(&id, "manifest.json", js_json(&manifest).as_bytes())?);
        self.remove_scope(&id)?;
        let sample_ids: Vec<_> = selected.iter().map(|s| &s["id"]).collect();
        let selected_count = selected.len();
        let record = json!({"id":id,"versionId":v["id"],"manifestHash":digest,"includeImages":include,
            "purpose":c["purpose"],"recipient":c["recipient"],"status":"completed","sampleIds":sample_ids,"files":files});
        self.state.exports.push(record);
        cleanup.0 = None;
        Ok(
            json!({"artifactId":id,"manifestHash":digest,"exportedCount":selected_count,
            "subset":subset,"parentDatasetVersionId":parent_version,"frameworkOnly":true,"modelTrained":false}),
        )
    }

    pub(super) fn prepare(&mut self, c: &Value) -> Result<Value> {
        let v = self.version(&c["versionId"])?;
        let export_id = text(&c["exportId"]);
        let e = by_id(&self.state.exports, &c["exportId"])
            .filter(|e| {
                e["versionId"] == v["id"]
                    && e["status"] == "completed"
                    && e["purpose"] == "future_training"
            })
            .ok_or_else(|| AppError::new("CONSENT_REQUIRED"))?;
        if e["includeImages"] != true {
            return Err(invalid("PREPARED_IMAGES_REQUIRED"));
        }
        let selected: Vec<_> = rows(&v["samples"])
            .iter()
            .filter(|s| rows(&e["sampleIds"]).contains(&s["id"]))
            .collect();
        for s in &selected {
            self.authorized(s, Some(&json!("future_training")))?;
        }
        self.check_artifact(export_id)?;
        let id =
            hash_payload(&json!({"manifestHash":e["manifestHash"],"adapter":c["adapterVersion"]}));
        let groups = selected
            .iter()
            .map(|s| &v["groups"][text(&s["id"])])
            .collect::<HashSet<_>>();
        let real = selected.iter().filter(|s| s["kind"] == "real").count();
        let metadata = json!({"format":"bk-training-prepared.v1","adapter":c["adapterVersion"],"exportManifestHash":e["manifestHash"],
            "datasetVersionId":v["id"],"samples":selected.len(),"groups":groups.len(),"kindCounts":{"real":real,"synthetic":selected.len()-real},
            "weights":null,"modelTrained":false});
        let mut result = metadata.clone();
        result["artifactId"] = json!(id);
        result["validation"] = json!({"valid":true,"scope":"prepared_structure_and_authorization","qualityPassed":false});
        if by_id(&self.state.prepared, &json!(id)).is_some() && self.check_artifact(&id).is_ok() {
            let record = self
                .state
                .prepared
                .iter_mut()
                .find(|p| p["id"] == id)
                .unwrap();
            record["exportId"] = c["exportId"].clone();
            return Ok(result);
        }
        let dir = self.file(&artifact(&id))?;
        if dir.exists() {
            fs::remove_dir_all(dir).map_err(|_| export_failed())?;
        }
        let mut cleanup = self.new_artifact(&id, &v["id"], &selected)?;
        let mut files = Vec::new();
        for f in entries(e)?
            .into_iter()
            .filter(|f| f.path.starts_with("images/"))
        {
            let bytes = self.read_artifact_file(export_id, &f)?;
            files.push(self.write_entry(&id, &f.path, &bytes)?);
        }
        let lines = jsonl(selected.iter().map(|s| {
            let sid = text(&s["id"]);
            json!({"format":"bk-training-example.v1","sampleId":sid,"sampleVersion":s["version"],"kind":s["kind"],
                "split":v["splits"][sid],"group":v["groups"][sid],"image":format!("images/{}.png",text(&s["preparedHash"])),
                "preparedHash":s["preparedHash"],"labels":s["labels"],"predictionsAreNotLabels":true})
        }));
        files.push(self.write_entry(&id, "training.jsonl", lines.as_bytes())?);
        let mut document = metadata;
        document["files"] = json!(files);
        files.push(self.write_entry(&id, "prepared.json", js_json(&document).as_bytes())?);
        let record = json!({"id":id,"versionId":v["id"],"exportId":e["id"],"manifestHash":e["manifestHash"],"files":files});
        for f in &files {
            self.read_artifact_file(&id, f)?;
        }
        self.remove_scope(&id)?;
        self.state.prepared.retain(|p| p["id"] != id);
        self.state.prepared.push(record);
        cleanup.0 = None;
        Ok(result)
    }

    pub(super) fn validate_prepared(&self, c: &Value) -> Result<Value> {
        let p = by_id(&self.state.prepared, &c["artifactId"])
            .filter(|p| p["versionId"] == c["versionId"] && p["manifestHash"] == c["manifestHash"])
            .ok_or_else(|| AppError::new("DATASET_INVALID"))?;
        self.version(&c["versionId"])?;
        self.check_artifact(text(&p["id"]))?;
        Ok(
            json!({"valid":true,"scope":"prepared_structure_and_authorization","qualityPassed":false,"totalIssueCount":0,"manifestHash":p["manifestHash"]}),
        )
    }

    fn artifact_record(&self, id: &str, exports_only: bool) -> Result<&Value> {
        let key = json!(id);
        if !validation::artifact_id(&key) && !validation::hash(&key) {
            return Err(missing());
        }
        let record = by_id(&self.state.exports, &key)
            .or_else(|| {
                if exports_only {
                    None
                } else {
                    by_id(&self.state.prepared, &key)
                }
            })
            .ok_or_else(missing)?;
        if record.get("status").is_some() && record["status"] != "completed" {
            return Err(AppError::new("DATASET_WITHDRAWN"));
        }
        self.version(&record["versionId"])?;
        Ok(record)
    }

    fn source(&self, id: &str, f: &Entry) -> Result<PathBuf> {
        let path = self.file(&artifact(id).join(relative(&f.path)?))?;
        let info = fs::symlink_metadata(&path).map_err(|e| {
            if e.kind() == ErrorKind::NotFound {
                missing()
            } else {
                export_failed()
            }
        })?;
        if !info.is_file() {
            return Err(missing());
        }
        if info.len() != f.bytes {
            return Err(mismatch());
        }
        Ok(path)
    }

    fn read_artifact_file(&self, id: &str, f: &Entry) -> Result<Vec<u8>> {
        let bytes = fs::read(self.source(id, f)?).map_err(|_| missing())?;
        if bytes_hash(&bytes) != f.sha256 {
            return Err(mismatch());
        }
        Ok(bytes)
    }

    pub(super) fn check_artifact(&self, id: &str) -> Result<()> {
        for f in entries(self.artifact_record(id, false)?)? {
            self.read_artifact_file(id, &f)?;
        }
        Ok(())
    }
}

struct SavePlan {
    epoch: String,
    manifest: Value,
    files_hash: String,
    files: Vec<Entry>,
    root: PathBuf,
}

impl Dataset {
    pub(crate) fn save(
        &self,
        id: &str,
        mutation: &str,
        epoch: &str,
        choose: impl FnOnce() -> Result<Option<PathBuf>>,
        finalize: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    ) -> Result<Value> {
        let operation;
        let plan;
        {
            let mut s = self.lock()?;
            s.current()?;
            if s.state.epoch != epoch {
                return Err(AppError::new("STALE_EPOCH"));
            }
            s.sweep()?;
            if let Some(previous) = s.save_receipts.get(mutation) {
                return if previous == id {
                    Ok(json!({"saved":true}))
                } else {
                    Err(AppError::new("IDEMPOTENCY_CONFLICT"))
                };
            }
            if let Some(active) = s.active_save.clone() {
                if active.mutation != mutation {
                    return Err(AppError::new("STATE_CONFLICT"));
                }
                if active.id != id {
                    return Err(AppError::new("IDEMPOTENCY_CONFLICT"));
                }
                drop(s);
                let result = active.result.lock().map_err(|_| AppError::unexpected())?;
                return active
                    .ready
                    .wait_while(result, |r| r.is_none())
                    .map_err(|_| AppError::unexpected())?
                    .as_ref()
                    .unwrap()
                    .clone();
            }
            let record = s.artifact_record(id, true)?;
            let files = entries(record)?;
            let mut size = 0u64;
            for f in &files {
                s.source(id, f)?;
                size = size
                    .checked_add(f.bytes)
                    .filter(|n| *n <= SAVE_LIMIT)
                    .ok_or_else(export_failed)?;
            }
            plan = SavePlan {
                epoch: epoch.into(),
                manifest: record["manifestHash"].clone(),
                files_hash: hash_payload(&record["files"]),
                files,
                root: s.storage.clone(),
            };
            operation = Arc::new(SaveOperation {
                id: id.into(),
                mutation: mutation.into(),
                result: Mutex::new(None),
                ready: Condvar::new(),
            });
            s.active_save = Some(operation.clone());
        }
        let result = self.publish(id, &plan, choose, finalize);
        let mut s = self.lock()?;
        if result.as_ref().is_ok_and(|v| v["saved"] == true) {
            s.save_receipts.insert(mutation.into(), id.into());
        }
        let mut complete = operation
            .result
            .lock()
            .map_err(|_| AppError::unexpected())?;
        *complete = Some(result.clone());
        s.active_save = None;
        operation.ready.notify_all();
        result
    }

    fn publish(
        &self,
        id: &str,
        plan: &SavePlan,
        choose: impl FnOnce() -> Result<Option<PathBuf>>,
        finalize: impl FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<()>,
    ) -> Result<Value> {
        let selected = choose()?;
        {
            let mut s = self.lock()?;
            s.check_plan_epoch(plan)?;
            if selected.is_some() {
                s.recheck_plan(id, plan)?;
            }
        }
        let Some(directory) = selected else {
            return Ok(json!({"saved":false}));
        };
        let name = format!("BookKeepAI-dataset-{id}");
        let target = directory.join(&name);
        let check_destination = || {
            external_destination(&directory, &plan.root)?;
            if !directory.is_dir() {
                return Err(export_failed());
            }
            external_destination(&target, &plan.root)?;
            match fs::symlink_metadata(&target) {
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                _ => Err(export_failed()),
            }
        };
        check_destination()?;
        let stage = directory.join(format!(".{name}.{}.tmp", Uuid::new_v4()));
        external_destination(&stage, &plan.root)?;
        fs::create_dir(&stage).map_err(|_| export_failed())?;
        let mut cleanup = RemoveDirectory(Some(stage.clone()));
        let mut total = 0;
        for f in &plan.files {
            let mut input = {
                let mut s = self.lock()?;
                s.recheck_plan(id, plan)?;
                File::open(s.source(id, f)?).map_err(|_| export_failed())?
            };
            let output = stage.join(relative(&f.path)?);
            local_path(&output)?;
            fs::create_dir_all(output.parent().ok_or_else(denied)?).map_err(|_| export_failed())?;
            local_path(&output)?;
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(output)
                .map_err(|_| export_failed())?;
            copy_verified(&mut input, &mut output, f, &mut total)?;
            output.sync_all().map_err(|_| export_failed())?;
        }
        finalize(&mut || {
            let mut s = self.lock()?;
            s.recheck_plan(id, plan)?;
            check_destination()?;
            external_destination(&stage, &plan.root)?;
            fs::rename(&stage, &target).map_err(|_| export_failed())?;
            cleanup.0 = None;
            Ok(())
        })?;
        Ok(json!({"saved":true}))
    }
}

impl Store {
    fn check_plan_epoch(&self, plan: &SavePlan) -> Result<()> {
        if self.closed || self.state.epoch != plan.epoch {
            return Err(AppError::new("STALE_EPOCH"));
        }
        Ok(())
    }

    fn recheck_plan(&mut self, id: &str, plan: &SavePlan) -> Result<()> {
        self.check_plan_epoch(plan)?;
        self.sweep()?;
        let current = self.artifact_record(id, true)?;
        if current["manifestHash"] != plan.manifest
            || hash_payload(&current["files"]) != plan.files_hash
        {
            return Err(mismatch());
        }
        Ok(())
    }
}

fn copy_verified(input: &mut File, output: &mut File, f: &Entry, total: &mut u64) -> Result<()> {
    let mut hash = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = input.read(&mut buffer).map_err(|_| export_failed())?;
        if n == 0 {
            break;
        }
        size += n as u64;
        *total += n as u64;
        if size > f.bytes || *total > SAVE_LIMIT {
            return Err(mismatch());
        }
        hash.update(&buffer[..n]);
        output
            .write_all(&buffer[..n])
            .map_err(|_| export_failed())?;
    }
    if size != f.bytes || format!("{:x}", hash.finalize()) != f.sha256 {
        return Err(mismatch());
    }
    Ok(())
}
