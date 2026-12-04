//! Relationship candidates from a saved answer, and the user's review of them.
//! Python reference: `Search.extract` in `app/search.py` and `Service.review` in
//! `app/service.py`.

use serde_json::{Value, json};

use crate::answers::rows_of;
use crate::dates::iso_date;
use crate::error::{Result, invalid};
use crate::files::read_stable;
use crate::indexer::invalidate;
use crate::markdown::digest;
use crate::search::{Row, Search};
use crate::service::Service;
use crate::storage::{self, text};

impl Service {
    /// Ask the model for claims and activities in a saved answer's evidence and store the ones
    /// that quote their source exactly, for review.
    pub fn extract(&self, run_id: &str) -> Result<Value> {
        let (epoch, question, evidence) = {
            let _operation = self.operation.lock();
            let _db = self.store.lock();
            let epoch = self.store.get("vault_epoch")?;
            let rows = self
                .store
                .rows("SELECT payload FROM runs WHERE id=?", [run_id])?;
            let Some(row) = rows.first() else {
                return invalid("Question run not found.");
            };
            let run: Value = serde_json::from_str(text(row, "payload")).unwrap_or_default();
            let (evidence, _) = self.search.verify(rows_of(&run["evidence"]))?;
            (
                epoch,
                run["question"].as_str().unwrap_or("").to_string(),
                evidence,
            )
        };
        let model_evidence = json!(Search::model_evidence(&evidence));
        let output = self
            .generator
            .request(&question, &model_evidence, "extract", None, None)?;
        let _operation = self.operation.lock();
        let _db = self.store.lock();
        if self
            .store
            .rows("SELECT id FROM runs WHERE id=?", [run_id])?
            .is_empty()
        {
            return invalid("The saved answer was deleted. Ask again for new suggestions.");
        }
        if epoch != self.store.get("vault_epoch")? {
            return invalid(
                "The vault settings changed, so the relationship suggestions were discarded.",
            );
        }
        let (evidence, _) = self.search.verify(evidence)?;
        self.publish_candidates(&output, &evidence)
    }

    fn publish_candidates(&self, output: &Value, evidence: &[Row]) -> Result<Value> {
        let Some(proposed) = output.get("candidates").and_then(Value::as_array) else {
            return invalid("Invalid relationship candidate format.");
        };
        let mut accepted = Vec::new();
        for item in proposed.iter().take(30) {
            let field = |key: &str| item[key].as_str();
            let (Some(citation), Some(quote), Some(topic), Some(kind)) = (
                field("citation"),
                field("quote"),
                field("topic"),
                field("kind"),
            ) else {
                continue;
            };
            let Some(source) = evidence
                .iter()
                .find(|row| text(row, "citation") == citation)
            else {
                continue;
            };
            let body = text(source, "text");
            if !matches!(kind, "Claim" | "Activity")
                || quote.is_empty()
                || !body.contains(quote)
                || topic.is_empty()
                || !body.contains(topic)
            {
                continue;
            }
            let event_date = field("event_date")
                .and_then(iso_date)
                .filter(|date| quote.contains(date.as_str()));
            let state = field("activity_state").unwrap_or("unknown");
            let state = if matches!(state, "planned" | "completed" | "unknown") {
                state
            } else {
                "unknown"
            };
            let id = self.store.transaction(|db| {
                db.execute(
                    "INSERT INTO candidates(section_id,revision,kind,topic,quote,\
                     event_date,activity_state) VALUES(?,?,?,?,?,?,?)",
                    (
                        source["id"].as_i64(),
                        source["revision"].as_i64(),
                        kind,
                        topic,
                        quote,
                        event_date,
                        state,
                    ),
                )?;
                Ok(db.last_insert_rowid())
            })?;
            accepted.push(id);
        }
        Ok(json!({"created": accepted}))
    }

    /// Accept or reject a candidate whose source passage is still the current text.
    pub fn review(&self, candidate_id: i64, accept: bool) -> Result<()> {
        let _operation = self.operation.lock();
        let rows = self.store.rows(
            "SELECT c.*,s.note_id,n.state,n.revision current_revision,n.path,n.hash note_hash \
             FROM candidates c JOIN sections s ON s.id=c.section_id \
             JOIN notes n ON n.id=s.note_id WHERE c.id=?",
            [candidate_id],
        )?;
        let Some(row) = rows
            .first()
            .filter(|row| row["state"] == "ready" && row["revision"] == row["current_revision"])
        else {
            return invalid("The evidence changed. Generate the candidates again.");
        };
        let path = text(row, "path").to_string();
        let root = self.root()?.unwrap_or_default();
        let (raw, _) = read_stable(&root, &path)?;
        if digest(&raw) != text(row, "note_hash") {
            invalidate(&self.store, Some(std::slice::from_ref(&path)))?;
            return invalid("The source text changed. Check again after the index is updated.");
        }
        self.store.transaction(|db| {
            let status = if accept { "accepted" } else { "rejected" };
            db.execute(
                "UPDATE candidates SET status=? WHERE id=?",
                (status, candidate_id),
            )?;
            let generation = storage::get(db, "generation")?
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            storage::put(db, "generation", json!(generation + 1))
        })?;
        let _db = self.store.lock();
        self.ontology.lock().refresh(&self.store)
    }
}
