use super::{
    duplicates::duplicate_hints,
    metrics::pair_pool,
    provider::{self, EvaluationInput, EvaluationProvider, Prompt},
    store::{elapsed, stop_run, Dataset, Runner, Store},
    *,
};
use crate::{
    envelope::DEEPSEEK_MODEL,
    ledger::now_iso,
    provider_transport::{Cancellation, TransportMetadata},
    secrets::SecretStore,
};
use std::{
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::Instant,
};
use uuid::Uuid;

pub(super) struct Launch {
    id: String,
    version: Value,
    prompt: Prompt,
    provider: Arc<dyn EvaluationProvider>,
    accepted: Instant,
}

fn runner_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let mut hash = Sha256::new();
        for source in [
            &include_bytes!("mod.rs")[..],
            &include_bytes!("artifacts.rs")[..],
            &include_bytes!("duplicates.rs")[..],
            &include_bytes!("metrics.rs")[..],
            &include_bytes!("provider.rs")[..],
            &include_bytes!("split.rs")[..],
            &include_bytes!("store.rs")[..],
            &include_bytes!("validation.rs")[..],
            &include_bytes!("worker.rs")[..],
            &include_bytes!("../candidate_schema.rs")[..],
            &include_bytes!("../provider_transport.rs")[..],
            &include_bytes!("../probe.rs")[..],
        ] {
            hash.update((source.len() as u64).to_le_bytes());
            hash.update(source);
        }
        format!("{:x}", hash.finalize())
    })
}

impl Store {
    pub(super) fn queue(
        &mut self,
        c: &Value,
        secrets: &Arc<Mutex<SecretStore>>,
    ) -> Result<(Value, Launch)> {
        let v = self.version(&c["versionId"])?;
        if v["contaminated"] == true {
            return Err(AppError::new("DATASET_LOCKED"));
        }
        if c["scope"] == "quality" && c["provider"] == "mock" {
            return Err(invalid("MOCK_NOT_QUALITY"));
        }
        if c["split"] == "test" && c["intent"] != "final" {
            return Err(AppError::new("DATASET_LOCKED"));
        }
        let samples: Vec<_> = rows(&v["samples"])
            .iter()
            .filter(|s| v["splits"][text(&s["id"])] == c["split"])
            .collect();
        if samples.is_empty() {
            return Err(invalid("EMPTY_SPLIT"));
        }
        if c["provider"] == "mock" && samples.iter().any(|s| s["kind"] != "synthetic") {
            return Err(invalid("MOCK_SYNTHETIC_ONLY"));
        }
        if c["provider"] == "deepseek" {
            if c["possibleChargeAccepted"] != true {
                return Err(AppError::new("CONSENT_REQUIRED"));
            }
            for s in &samples {
                self.upload_allowed(s, &v["manifestHash"])?;
            }
        }
        for s in &samples {
            self.authorized(s, Some(&json!("evaluation")))?;
            self.image(s)?;
        }
        let prompt = provider::prompt(&c["promptVersion"], &v["categorySnapshot"])?;
        let provider = {
            #[cfg(test)]
            let injected = self.test_provider.clone();
            #[cfg(not(test))]
            let injected: Option<Arc<dyn EvaluationProvider>> = None;
            match injected {
                Some(provider) => provider,
                None => provider::create(c, secrets)?,
            }
        };
        if c["provider"] != provider.id() {
            return Err(invalid("PROVIDER_ID_MISMATCH"));
        }
        let pool = pair_pool(v, &samples)?;
        let id = Uuid::new_v4().to_string();
        let results: Vec<_> = samples
            .iter()
            .map(|s| {
                json!({"sampleId":s["id"],"status":"unprocessed","predictions":[],
            "errorCode":null,"durationMs":0,"actualModel":null,"usage":null,"attempts":0})
            })
            .collect();
        let run = json!({"id":id,"datasetVersionId":v["id"],"manifestHash":v["manifestHash"],"epoch":self.state.epoch,
            "revision":self.state.revision,"status":"queued","scope":c["scope"],"provider":c["provider"],"split":c["split"],
            "intent":c["intent"],"seed":c["seed"],"promptVersion":c["promptVersion"],"promptHash":prompt.hash,
            "runnerVersion":"evaluation-runner.v1","runnerHash":runner_hash(),"appCommit":env!("BOOKKEEP_DATASET_APP_COMMIT"),
            "adapterVersion":provider.adapter_version(),"requestedModel":DEEPSEEK_MODEL,"startedAt":null,"finishedAt":null,
            "results":results,"alignment":null,"alignmentHash":null,"alignmentReviewer":null,"pairPool":pool,
            "duplicatePredictions":[],"report":null,"invalidReason":null,"acceptedAt":now_iso()});
        let launch = Launch {
            id: id.clone(),
            version: v.clone(),
            prompt,
            provider,
            accepted: Instant::now(),
        };
        self.state.runs.push(run);
        Ok((
            json!({"runId":id,"status":"queued","modelTrained":false}),
            launch,
        ))
    }

    fn run_index(&self, id: &str) -> Result<usize> {
        self.state
            .runs
            .iter()
            .position(|r| r["id"] == id)
            .ok_or_else(|| AppError::new("NOT_FOUND"))
    }

    fn check_active(&self, index: usize, signal: &Cancellation, status: &str) -> Result<()> {
        signal.check()?;
        let r = &self.state.runs[index];
        if self.closed || r["status"] != status {
            return Err(AppError::new("CANCELLED"));
        }
        if r["epoch"] != self.state.epoch {
            return Err(AppError::new("STALE_EPOCH"));
        }
        Ok(())
    }

    fn check_sample(&self, sample: &Value, version: &Value, upload: bool) -> Result<()> {
        self.authorized(sample, Some(&json!("evaluation")))?;
        if upload {
            self.upload_allowed(sample, &version["manifestHash"])?;
        }
        Ok(())
    }
}

impl Dataset {
    pub(super) fn spawn(&self, s: &mut Store, launch: Launch) -> Result<()> {
        s.runners.retain(|_, r| !r.handle.is_finished());
        let id = launch.id.clone();
        let accepted = launch.accepted;
        let signal = Arc::new(Cancellation::default());
        let worker_signal = signal.clone();
        let service = self.clone();
        let handle = thread::Builder::new()
            .name("bookkeep-evaluation".into())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    service.execute(&launch, &worker_signal)
                }));
                if !matches!(outcome, Ok(Ok(()))) {
                    if let Ok(mut s) = service.lock() {
                        if !s.closed {
                            if let Ok(i) = s.run_index(&launch.id) {
                                let s = &mut *s;
                                let run = &mut s.state.runs[i];
                                if active(run) {
                                    stop_run(&s.runners, run, "INTERNAL_ERROR", "failed");
                                    let _ = s.persist();
                                }
                            }
                        }
                    }
                }
            })
            .map_err(|_| AppError::unexpected())?;
        s.runners.insert(
            id,
            Runner {
                signal,
                accepted,
                handle,
            },
        );
        Ok(())
    }

    fn execute(&self, launch: &Launch, signal: &Cancellation) -> Result<()> {
        let v = &launch.version;
        let upload = launch.provider.id() == "deepseek";
        let (index, planned) = {
            let mut s = self.lock()?;
            let index = s.run_index(&launch.id)?;
            if s.check_active(index, signal, "queued").is_err() {
                return Ok(());
            }
            s.version(&v["id"])?;
            let r = &mut s.state.runs[index];
            r["status"] = json!("processing");
            r["startedAt"] = json!(now_iso());
            let planned: Vec<_> = rows(&r["results"])
                .iter()
                .map(|row| row["sampleId"].clone())
                .collect();
            s.persist()?;
            (index, planned)
        };
        for (row, id) in planned.iter().enumerate() {
            let sample = by_id(rows(&v["samples"]), id).ok_or_else(AppError::unexpected)?;
            let image = {
                let s = self.lock()?;
                if s.check_active(index, signal, "processing").is_err() {
                    return Ok(());
                }
                s.check_sample(sample, v, upload)
                    .and_then(|_| s.image(sample))
            };
            let sent = || {
                let mut s = self.lock()?;
                s.check_active(index, signal, "processing")?;
                s.check_sample(sample, v, upload)?;
                let duration = elapsed(&s.runners, &s.state.runs[index]);
                let r = &mut s.state.runs[index]["results"][row];
                r["status"] = json!("processing");
                r["attempts"] = json!(1);
                r["requestStartedAt"] = json!(now_iso());
                r["durationMs"] = json!(duration);
                s.persist()
            };
            let mut metadata = TransportMetadata::default();
            let result = image.and_then(|image| {
                if !upload {
                    sent()?;
                }
                launch.provider.recognize(
                    EvaluationInput {
                        image: &image,
                        prompt: &launch.prompt.text,
                        signal,
                        on_request_sent: &sent,
                    },
                    &mut metadata,
                )
            });
            let mut s = self.lock()?;
            if s.closed
                || s.state.runs[index]["epoch"] != s.state.epoch
                || s.state.runs[index]["invalidReason"] == "DATASET_WITHDRAWN"
            {
                return Ok(());
            }
            if upload {
                let r = &mut s.state.runs[index]["results"][row];
                if metadata.request_sent {
                    r["attempts"] = json!(1);
                }
                r["usage"] = json!(metadata.usage);
                r["actualModel"] = json!(metadata.actual_model);
            }
            if s.check_active(index, signal, "processing").is_err() {
                if upload {
                    s.persist()?;
                }
                return Ok(());
            }
            let result = result.and_then(|out| {
                s.check_sample(sample, v, upload)?;
                Ok(provider::normalized_predictions(
                    out,
                    &v["categorySnapshot"],
                ))
            });
            let duration = elapsed(&s.runners, &s.state.runs[index]);
            let r = &mut s.state.runs[index]["results"][row];
            match result {
                Ok(predictions) => {
                    r["predictions"] = json!(predictions);
                    r["status"] = json!("completed");
                }
                Err(e) => {
                    r["predictions"] = json!([]);
                    r["status"] = json!("failed");
                    r["errorCode"] = json!(e.code());
                }
            }
            r["durationMs"] = json!(duration);
            s.persist()?;
        }
        let mut s = self.lock()?;
        if s.check_active(index, signal, "processing").is_err() {
            return Ok(());
        }
        let r = &mut s.state.runs[index];
        let hints = duplicate_hints(v, rows(&r["results"])).map_err(invalid)?;
        r["duplicateOutput"] = json!(hints);
        r["status"] = json!("completed");
        r["finishedAt"] = json!(now_iso());
        s.persist()
    }
}
