//! Bounded question workers; model and user waits never hold the operation lock.
//! Python reference: `app/query_jobs.py`.

mod pool;
pub mod store;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::answers::{Outcome, prepare, publish, rows_of, validate_sentences, verify_snapshot};
use crate::conflicts::{overlay, rule_candidates, validate_candidates};
use crate::contracts::{draft_sentences, question};
use crate::conversations::{context, retrieval_question};
use crate::dates::now;
use crate::error::{Error, Result, invalid};
use crate::search::Search;
use crate::service::Service;
use pool::{Done, Pool};
use store::{Job, terminal};

pub struct Jobs {
    pool: Pool,
    futures: Mutex<HashMap<String, Arc<Done>>>,
    closed: AtomicBool,
    /// Open progress streams; at most eight.
    pub streams: AtomicUsize,
    /// Unverified answer text while the model writes; kept in memory only, never saved.
    drafts: Mutex<HashMap<String, Vec<String>>>,
}

impl Jobs {
    pub fn new(store: &crate::storage::Store) -> Result<Self> {
        store::init(store)?;
        Ok(Self {
            pool: Pool::new(2),
            futures: Mutex::default(),
            closed: AtomicBool::new(false),
            streams: AtomicUsize::new(0),
            drafts: Mutex::default(),
        })
    }

    /// Run `task` on a question worker.
    pub fn spawn(&self, task: impl FnOnce() + Send + 'static) {
        self.pool.submit(Box::new(task));
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

const ACTIVE: &str = "SELECT id,state,created_at FROM query_jobs WHERE state NOT IN \
                      ('completed','cancelled','failed','interrupted','stale') \
                      ORDER BY created_at DESC LIMIT 8";

fn list(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

impl Service {
    pub fn submit(self: &Arc<Self>, request: &Value, request_id: Option<String>) -> Result<Value> {
        let request = question(request)?;
        let _operation = self.operation.lock();
        if self.jobs.closed() || self.root()?.is_none() {
            return invalid("Connect a vault first.");
        }
        let epoch = store::vault_epoch(&self.store)?;
        let prior = context(&self.store, request["conversation_id"].as_str(), &epoch)?;
        let request_id = request_id.unwrap_or_else(store::new_id);
        let (job, created) = store::create(&self.store, &request_id, &request, prior)?;
        if created {
            self.schedule(&job.id)?;
        }
        store::public(&self.store, &job)
    }

    fn schedule(self: &Arc<Self>, jid: &str) -> Result<()> {
        let mut futures = self.jobs.futures.lock();
        // Also bound cancelled requests whose HTTP call has not returned yet.
        futures.retain(|_, done| !done.is_done());
        if futures.len() >= 8 {
            let mut job = store::get(&self.store, jid)?;
            let message = "Too many requests are running. Please try again shortly.";
            return store::save(&self.store, &mut job, "failed", message, json!({}));
        }
        let (service, id) = (self.clone(), jid.to_string());
        let done = self
            .jobs
            .pool
            .submit(Box::new(move || service.run_job(&id)));
        futures.insert(jid.to_string(), done);
        Ok(())
    }

    pub fn job(&self, jid: &str, after: Option<i64>) -> Result<Value> {
        let _operation = self.operation.lock();
        let draft = json!(
            self.jobs
                .drafts
                .lock()
                .get(jid)
                .cloned()
                .unwrap_or_default()
        );
        if let Some(after) = after {
            let rows = self
                .store
                .rows("SELECT id,state,seq FROM query_jobs WHERE id=?", [jid])?;
            let row = rows.first().ok_or(Error::Missing)?;
            if row["seq"].as_i64() == Some(after) {
                let mut unchanged = Value::Object(row.clone());
                unchanged["unchanged"] = json!(true);
                unchanged["draft"] = draft;
                return Ok(unchanged);
            }
        }
        let mut result = store::public(&self.store, &store::get(&self.store, jid)?)?;
        result["draft"] = draft;
        Ok(result)
    }

    pub fn recent_jobs(&self) -> Result<Vec<serde_json::Map<String, Value>>> {
        self.store.rows(ACTIVE, [])
    }

    /// The job if it may continue; a job from older vault settings is cancelled.
    fn active(&self, jid: &str) -> Result<Option<Job>> {
        let mut job = store::get(&self.store, jid)?;
        if self.jobs.closed() || terminal(&job.state) {
            return Ok(None);
        }
        if json!(job.epoch) != store::vault_epoch(&self.store)? {
            let message = "The task was cancelled because the vault settings changed.";
            store::save(&self.store, &mut job, "cancelled", message, json!({}))?;
            return Ok(None);
        }
        Ok(Some(job))
    }

    pub fn cancel(&self, jid: &str) -> Result<Value> {
        let _operation = self.operation.lock();
        let mut job = store::get(&self.store, jid)?;
        if !terminal(&job.state) {
            let message = "Question cancelled. Any late response will be discarded.";
            store::save(&self.store, &mut job, "cancelled", message, json!({}))?;
        }
        store::public(&self.store, &job)
    }

    /// Start a new vault epoch and cancel open jobs. The caller holds the operation lock.
    pub fn invalidate_jobs(&self) -> Result<()> {
        self.store.put("vault_epoch", json!(store::new_id()))?;
        for row in self.recent_jobs()? {
            self.cancel(row["id"].as_str().unwrap_or(""))?;
        }
        Ok(())
    }

    pub fn clarify(self: &Arc<Self>, jid: &str, reply: &Value) -> Result<Value> {
        let _operation = self.operation.lock();
        let _db = self.store.lock();
        let mut job = store::get(&self.store, jid)?;
        let payload = &job.payload;
        let previous = list(&payload["clarifications"])
            .into_iter()
            .find(|item| item["request_id"] == reply["request_id"]);
        if let Some(previous) = previous {
            let same = reply
                .as_object()
                .into_iter()
                .flatten()
                .all(|(key, value)| &previous[key] == value);
            if !same {
                return invalid("A request ID cannot be reused for a different confirmation.");
            }
            return store::public(&self.store, &job);
        }
        if self.active(jid)?.is_none() || job.state != "awaiting_user" {
            return invalid("This task is not awaiting a response.");
        }
        let asked = payload["confirmation"].clone();
        if reply["question_id"] != asked["id"] || reply["version"] != asked["version"] {
            return invalid("The clarification question has changed. Review the latest question.");
        }
        if !verify_snapshot(&self.search, &mut job.payload["snapshot"])?.is_empty() {
            job.payload["confirmation"] = Value::Null;
            job.payload["clarifications"] = json!([]);
            job.payload["conflicts"] = json!([]);
            let message =
                "The evidence changed, so your earlier choice was not applied. Please ask again.";
            store::save(&self.store, &mut job, "stale", message, json!({}))?;
            return store::public(&self.store, &job);
        }
        let mut response = reply.clone();
        response["created_at"] = json!(now());
        response["source"] = json!("user_clarification");
        response["scope"] = json!("this_answer");
        response["conflict"] = asked.clone();
        let defer = reply["choice"] == "defer";
        let payload = &mut job.payload;
        if let Some(items) = payload["clarifications"].as_array_mut() {
            items.push(response);
        }
        for conflict in payload["conflicts"].as_array_mut().into_iter().flatten() {
            if conflict["id"] == asked["id"] {
                conflict["status"] = json!(if defer { "deferred" } else { "clarified" });
            }
            // Partial-answer action defers remaining issues as well; never choose a winner.
            if defer && conflict["status"] == "unresolved" {
                conflict["status"] = json!("deferred");
            }
        }
        payload["confirmation"] = Value::Null;
        let message = "Your confirmation was saved. Rechecking the evidence before continuing.";
        store::save(&self.store, &mut job, "queued", message, json!({}))?;
        self.schedule(jid)?;
        store::public(&self.store, &job)
    }

    fn run_job(&self, jid: &str) {
        match self.execute(jid) {
            Ok(()) | Err(Error::Missing) => {} // An explicit clear erased the job during a model call.
            Err(_) => {
                let _operation = self.operation.lock();
                if let Ok(Some(mut job)) = self.active(jid) {
                    let message = "The task could not be completed. Please ask again.";
                    let _ = store::save(&self.store, &mut job, "failed", message, json!({}));
                }
            }
        }
        self.jobs.drafts.lock().remove(jid);
    }

    fn execute(&self, jid: &str) -> Result<()> {
        let search = &self.search;
        let (request, retrieval, fresh) = {
            let _operation = self.operation.lock();
            let Some(mut job) = self.active(jid)? else {
                return Ok(());
            };
            let request = job.payload["request"].clone();
            let conversation = list(&job.payload["conversation"]);
            let retrieval =
                retrieval_question(request["question"].as_str().unwrap_or(""), &conversation);
            let fresh = job.payload.get("snapshot").is_none();
            let (state, message) = if fresh {
                (
                    "retrieving",
                    "Searching for evidence within the question's scope.",
                )
            } else {
                ("verifying", "Revalidating the confirmed evidence.")
            };
            store::save(&self.store, &mut job, state, message, json!({}))?;
            (request, retrieval, fresh)
        };
        if fresh {
            let mode = request["mode"].as_str().unwrap_or("hybrid");
            let (vector, vector_warning) = search.query_vector(&retrieval, mode);
            let evidence = {
                let _operation = self.operation.lock();
                let _db = self.store.lock();
                let Some(mut job) = self.active(jid)? else {
                    return Ok(());
                };
                let mut snapshot = prepare(search, &request, vector, &retrieval)?;
                if let (Some(warning), Some(warnings)) =
                    (vector_warning, snapshot["warnings"].as_array_mut())
                {
                    warnings.push(json!(warning));
                }
                let count = json!({"candidate_count": snapshot["candidate_count"]});
                job.payload["snapshot"] = snapshot;
                let message = "Checking the original text and version of the retrieved passages.";
                store::save(&self.store, &mut job, "verifying", message, count)?;
                verify_snapshot(search, &mut job.payload["snapshot"])?;
                let evidence = list(&job.payload["snapshot"]["evidence"]);
                let message = "Comparing records for differences in dates, conditions, and claims.";
                let verified = json!({"verified_count": evidence.len()});
                store::save(
                    &self.store,
                    &mut job,
                    "checking_conflicts",
                    message,
                    verified,
                )?;
                evidence
            };
            let (conflicts, warning) = self.check_conflicts(&request, &evidence);
            let _operation = self.operation.lock();
            let _db = self.store.lock();
            let Some(mut job) = self.active(jid)? else {
                return Ok(());
            };
            let count = json!({"conflict_count": conflicts.len()});
            job.payload["conflicts"] = json!(conflicts);
            if let (Some(warning), Some(warnings)) =
                (warning, job.payload["snapshot"]["warnings"].as_array_mut())
            {
                warnings.push(json!(warning));
            }
            let message = "Reviewing the evidence comparison.";
            store::save(&self.store, &mut job, "checking_conflicts", message, count)?;
        }
        let payload = {
            let _operation = self.operation.lock();
            let _db = self.store.lock();
            let Some(mut job) = self.active(jid)? else {
                return Ok(());
            };
            if !verify_snapshot(search, &mut job.payload["snapshot"])?.is_empty() {
                job.payload["conflicts"] = json!([]);
                job.payload["clarifications"] = json!([]);
                let message =
                    "The evidence changed during processing. Ask again using the latest index.";
                return store::save(&self.store, &mut job, "stale", message, json!({}));
            }
            let conflicts = list(&job.payload["conflicts"]);
            job.payload["snapshot"]["graph"] =
                overlay(&job.payload["snapshot"]["graph"], &conflicts);
            if let Some(remaining) = conflicts.iter().find(|c| c["status"] == "unresolved") {
                job.payload["confirmation"] = remaining.clone();
                let message = "Please confirm how to interpret these two source passages.";
                return store::save(&self.store, &mut job, "awaiting_user", message, json!({}));
            }
            let message = if request["generate"] == true && self.generator.enabled() {
                "Writing an answer using verified evidence and your confirmations."
            } else {
                "Preparing the retrieved source evidence and knowledge graph."
            };
            store::save(&self.store, &mut job, "generating", message, json!({}))?;
            job.payload
        };
        let evidence = list(&payload["snapshot"]["evidence"]);
        let mut draft = |content: &str| {
            self.jobs
                .drafts
                .lock()
                .insert(jid.to_string(), draft_sentences(content));
        };
        let (mut sentences, mut generated, warning) =
            self.generate(&request, &evidence, &payload, &mut draft);
        if !generated {
            self.jobs.drafts.lock().remove(jid); // The evidence fallback replaces any partial text.
        }
        let _operation = self.operation.lock();
        let _db = self.store.lock();
        let Some(mut job) = self.active(jid)? else {
            return Ok(());
        };
        let message = "Rechecking sentence citations and the current source versions.";
        store::save(&self.store, &mut job, "finalizing", message, json!({}))?;
        let changed = verify_snapshot(search, &mut job.payload["snapshot"])?;
        if !changed.is_empty() {
            let answered = |key: &str| !list(&job.payload[key]).is_empty();
            if answered("clarifications") || answered("conflicts") {
                job.payload["clarifications"] = json!([]);
                job.payload["conflicts"] = json!([]);
                let message = "The verified evidence changed, so the answer was not published.";
                return store::save(&self.store, &mut job, "stale", message, json!({}));
            }
            (sentences, generated) = (Vec::new(), false);
        }
        if let (Some(warning), Some(warnings)) =
            (warning, job.payload["snapshot"]["warnings"].as_array_mut())
        {
            warnings.push(json!(warning));
        }
        // Publish the answer and the job state atomically under the shared cancellation boundary.
        self.store.transaction(|_| {
            let conversation_id = match request["conversation_id"].as_str() {
                Some(id) if !id.is_empty() => id.to_string(),
                None | Some(_) => jid.to_string(),
            };
            let (conflicts, clarifications) = (
                job.payload["conflicts"].clone(),
                job.payload["clarifications"].clone(),
            );
            let epoch = json!(job.epoch);
            let outcome = Outcome {
                sentences,
                generated,
                conflicts: &conflicts,
                clarifications: &clarifications,
                conversation_id: &conversation_id,
                vault_epoch: &epoch,
            };
            let result = publish(search, &request, &mut job.payload["snapshot"], outcome)?;
            job.payload["run_id"] = result["id"].clone();
            let message = if result["generated"] == true {
                "Answer and evidence saved."
            } else {
                "Source evidence and knowledge graph saved."
            };
            let verified = json!({"verified_count": list(&result["evidence"]).len()});
            store::save(&self.store, &mut job, "completed", message, verified)
        })
    }

    fn check_conflicts(&self, request: &Value, evidence: &[Value]) -> (Vec<Value>, Option<String>) {
        let rules = validate_candidates(&json!({"conflicts": rule_candidates(evidence)}), evidence)
            .unwrap_or_default();
        if !rules.is_empty() || evidence.len() < 2 {
            return (rules, None);
        }
        if request["generate"] != true || !self.generator.enabled() {
            return (
                Vec::new(),
                Some(
                    "Only explicit dates were compared using rules. \
                     Semantic conflict checks require a generation model."
                        .into(),
                ),
            );
        }
        let question = request["question"].as_str().unwrap_or("");
        let model_evidence = json!(Search::model_evidence(&rows_of(&json!(evidence))));
        let output = self
            .generator
            .request(question, &model_evidence, "conflicts", None, None);
        match output.and_then(|output| validate_candidates(&output, evidence)) {
            Ok(found) => (found, None),
            Err(_) => (
                Vec::new(),
                Some("The semantic conflict check failed. This does not mean there are no conflicts.".into()),
            ),
        }
    }

    fn generate(
        &self,
        request: &Value,
        evidence: &[Value],
        payload: &Value,
        on_text: &mut dyn FnMut(&str),
    ) -> (Vec<Value>, bool, Option<String>) {
        let wanted = request["generate"] == true;
        if wanted && !self.generator.enabled() {
            return (Vec::new(), false, self.generator.unavailable_reason());
        }
        let conflicts = list(&payload["conflicts"]);
        if !wanted || evidence.is_empty() || conflicts.iter().any(|c| c["status"] == "deferred") {
            return (Vec::new(), false, None);
        }
        let clarifications = list(&payload["clarifications"]);
        let conversation = list(&payload["conversation"]);
        let context = (!clarifications.is_empty() || !conversation.is_empty())
            .then(|| json!({"clarifications": clarifications, "conversation": conversation}));
        let question = request["question"].as_str().unwrap_or("");
        let model_evidence = json!(Search::model_evidence(&rows_of(&json!(evidence))));
        let output = self
            .generator
            .request(
                question,
                &model_evidence,
                "answer",
                context.as_ref(),
                Some(on_text),
            )
            .and_then(|output| validate_sentences(&output, evidence));
        match output {
            Ok(sentences) => (sentences, true, None),
            Err(_) => {
                let reason = self.generator.unavailable_reason().unwrap_or_else(|| {
                    "Answer generation or citation validation failed. \
                     Showing source evidence instead."
                        .into()
                });
                (Vec::new(), false, Some(reason))
            }
        }
    }

    /// Ask and wait. A job that awaits a clarification is returned as the job.
    pub fn ask(self: &Arc<Self>, request: &Value) -> Result<Value> {
        let job = self.submit(request, None)?;
        let jid = job["id"].as_str().unwrap_or("").to_string();
        let done = self.jobs.futures.lock().get(&jid).cloned();
        if let Some(done) = done {
            done.wait();
        }
        let result = self.job(&jid, None)?;
        Ok(if result["result"].is_null() {
            result
        } else {
            result["result"].clone()
        })
    }

    /// Wait until the job's current task has finished.
    #[cfg(test)]
    pub fn wait_job(&self, jid: &str) {
        let done = self.jobs.futures.lock().get(jid).cloned();
        if let Some(done) = done {
            done.wait();
        }
    }

    pub fn close_jobs(&self) {
        {
            let _operation = self.operation.lock();
            self.jobs.closed.store(true, Ordering::SeqCst);
        }
        self.jobs.pool.shutdown();
    }
}
