//! Persist bounded, source-backed question suggestions after vault settings change.
//! Python reference: `app/suggestions.py`.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Value, json};

use crate::dates::now;
use crate::error::{Result, invalid};
use crate::search::Row;
use crate::service::Service;
use crate::storage::text;

const KINDS: [&str; 3] = ["work", "investment", "personal"];

fn domains(row: &Row) -> BTreeSet<String> {
    serde_json::from_str(text(row, "domains")).unwrap_or_default()
}

fn first_chars(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
}

fn card(title: &str, question: &str, sources: &[&Row]) -> Value {
    let mut common = sources.first().map(|row| domains(row)).unwrap_or_default();
    for row in sources.iter().skip(1) {
        common = common.intersection(&domains(row)).cloned().collect();
    }
    let domain = KINDS
        .into_iter()
        .find(|kind| common.contains(*kind))
        .unwrap_or("all");
    let sources: Vec<Value> = sources
        .iter()
        .map(|row| json!({"path": row["path"], "heading": row["heading"], "start": row["start"]}))
        .collect();
    json!({"title": title, "question": question, "domain": domain, "sources": sources})
}

fn fallback(evidence: &[Row]) -> Vec<Value> {
    evidence
        .iter()
        .take(6)
        .map(|row| {
            let title = text(row, "title");
            let question = format!(
                "Summarize the key points and reasoning recorded in {}.",
                first_chars(title, 120)
            );
            card(&first_chars(title, 80), &question, &[row])
        })
        .collect()
}

/// The model's questions, when each names a subject found in its cited excerpts.
fn validate(output: &Value, evidence: &[Row], excerpts: &[Value]) -> Result<Vec<Value>> {
    let proposed = output.get("questions").and_then(Value::as_array);
    let Some(proposed) = proposed.filter(|items| (1..=6).contains(&items.len())) else {
        return invalid("Invalid suggested question format.");
    };
    let by_id: HashMap<&str, &Row> = evidence
        .iter()
        .map(|row| (text(row, "citation"), row))
        .collect();
    let texts: HashMap<&str, String> = excerpts
        .iter()
        .map(|row| {
            let parts = ["title", "heading", "text"].map(|key| crate::pyjson::text(&row[key]));
            (row["citation"].as_str().unwrap_or(""), parts.join("\n"))
        })
        .collect();
    let (mut items, mut seen) = (Vec::new(), HashSet::new());
    for item in proposed {
        if !item.is_object() {
            return invalid("Invalid suggested question format.");
        }
        for (key, limit) in [("title", 80), ("question", 300), ("topic", 120)] {
            let length = item[key].as_str().map(|value| value.trim().chars().count());
            if !length.is_some_and(|length| (1..=limit).contains(&length)) {
                return invalid("Invalid suggested question length.");
            }
        }
        let citations: Vec<&str> = match item["citations"].as_array() {
            Some(list) if !list.is_empty() => {
                list.iter().map(|c| c.as_str().unwrap_or("\0")).collect()
            }
            _ => return invalid("The suggested question's evidence could not be verified."),
        };
        if citations.iter().any(|cid| !by_id.contains_key(cid)) {
            return invalid("The suggested question's evidence could not be verified.");
        }
        let topic = item["topic"].as_str().unwrap_or("").trim();
        let question = item["question"].as_str().unwrap_or("").trim();
        if !question.contains(topic)
            || !citations
                .iter()
                .any(|cid| texts.get(cid).is_some_and(|t| t.contains(topic)))
        {
            return invalid("The question's subject is not present in the source text.");
        }
        if !seen.insert(question.to_string()) {
            continue;
        }
        let mut unique: Vec<&str> = Vec::new();
        for cid in citations {
            if !unique.contains(&cid) {
                unique.push(cid);
            }
        }
        let sources: Vec<&Row> = unique.iter().map(|cid| by_id[cid]).collect();
        items.push(card(
            item["title"].as_str().unwrap_or("").trim(),
            question,
            &sources,
        ));
    }
    Ok(items)
}

impl Service {
    /// Model suggestions need generation and, for an external model, their own opt-in.
    pub fn suggestions_model_enabled(&self) -> bool {
        self.generator.enabled()
            && (!self.config.external_generation || self.config.external_suggestions)
    }

    pub fn reset_suggestions(&self) -> Result<()> {
        self.store.put(
            "suggestions",
            json!({
                "state": "pending",
                "items": [],
                "message": "Suggested questions will be prepared after indexing.",
            }),
        )
    }

    /// Up to 24 verified passages from different notes, mixed across domains, newest first.
    fn sample(&self) -> Result<Vec<Row>> {
        let spec = json!({"domain": "all", "start": null, "end": null});
        let mut rows = self.search.eligible(&spec, None, false)?;
        rows.sort_by(|a, b| {
            (text(a, "path"), a["start"].as_i64()).cmp(&(text(b, "path"), b["start"].as_i64()))
        });
        rows.sort_by(|a, b| text(b, "record_date").cmp(text(a, "record_date")));
        let mut buckets: Vec<(&str, Vec<Row>)> = ["work", "investment", "personal", "all"]
            .into_iter()
            .map(|key| (key, Vec::new()))
            .collect();
        let mut seen = HashSet::new();
        for row in rows {
            let note = text(&row, "note_id").to_string();
            if seen.contains(&note) || text(&row, "text").trim().is_empty() {
                continue;
            }
            seen.insert(note);
            let found = domains(&row);
            let index = buckets
                .iter()
                .position(|(key, _)| found.contains(*key))
                .unwrap_or(3);
            if buckets[index].1.len() < 24 {
                let mut row = row;
                row.insert("citation".into(), json!(format!("S{}", row["id"])));
                buckets[index].1.push(row);
            }
        }
        let longest = buckets
            .iter()
            .map(|(_, rows)| rows.len())
            .max()
            .unwrap_or(0);
        let mixed: Vec<Row> = (0..longest)
            .flat_map(|n| {
                buckets
                    .iter()
                    .filter_map(move |(_, rows)| rows.get(n).cloned())
            })
            .take(24)
            .collect();
        Ok(self.search.verify(mixed)?.0)
    }

    pub fn refresh_suggestions(&self) -> Result<()> {
        let (epoch, evidence) = {
            let _operation = self.operation.lock();
            let _db = self.store.lock();
            let epoch = self.store.get("vault_epoch")?;
            let cached = self.store.get("suggestions")?.unwrap_or_default();
            if cached["state"] != "pending" {
                return Ok(());
            }
            self.store.put(
                "suggestions",
                json!({
                    "state": "generating",
                    "items": [],
                    "message": "Preparing suggested questions from the current vault.",
                }),
            )?;
            (epoch, self.sample()?)
        };
        let (mut items, mut state, mut message) = self.generate_suggestions(&evidence);
        let _operation = self.operation.lock();
        let _db = self.store.lock();
        if epoch != self.store.get("vault_epoch")? {
            return Ok(());
        }
        let (verified, changed) = self.search.verify(evidence)?;
        if !changed.is_empty() {
            (items, state) = (fallback(&verified), "fallback");
            message =
                "Basic questions were prepared, excluding notes that changed during generation.";
        }
        if verified.is_empty() {
            (items, state) = (Vec::new(), "empty");
            message = "No source text is available for suggested questions. \
                       Check exclusions and index status.";
        }
        self.store.put(
            "suggestions",
            json!({
                "state": state,
                "items": items,
                "message": message,
                "generated_at": now(),
                "sampled_notes": verified.len(),
                "model_enabled": self.suggestions_model_enabled(),
            }),
        )
    }

    fn generate_suggestions(&self, evidence: &[Row]) -> (Vec<Value>, &'static str, &'static str) {
        let basic = (
            fallback(evidence),
            "fallback",
            "Basic questions based on note titles. \
             Generated suggestions require a model and transmission permission.",
        );
        if evidence.is_empty() || !self.suggestions_model_enabled() {
            return basic;
        }
        let excerpts: Vec<Value> = evidence
            .iter()
            .map(|row| {
                json!({
                    "citation": row["citation"],
                    "title": first_chars(text(row, "title"), 120),
                    "heading": first_chars(text(row, "heading"), 120),
                    "record_date": row["record_date"],
                    "text": first_chars(text(row, "text"), 600),
                })
            })
            .collect();
        let question = "Suggest up to 6 useful questions to ask about this vault.";
        let output = self
            .generator
            .request(question, &json!(excerpts), "suggestions", None, None);
        match output.and_then(|output| validate(&output, evidence, &excerpts)) {
            Ok(items) => (
                items,
                "ready",
                "Questions based on a sample of notes in the current vault. \
                 Whether they can be answered is checked after retrieval.",
            ),
            Err(_) => (
                basic.0,
                "fallback",
                "Question generation failed. Basic questions were prepared from note titles instead.",
            ),
        }
    }
}
