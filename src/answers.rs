//! Source snapshots and final publication, shared by the question jobs and `/api/ask`.
//! Python reference: `app/answers.py`.

use serde_json::{Value, json};

use crate::conflicts::overlay;
use crate::dates::now;
use crate::error::Result;
use crate::graph_view::graph_view;
use crate::indexer::vault_root;
use crate::search::{QueryVector, Row, Search, plan};

/// Evidence rows from a JSON list of objects.
pub fn rows_of(value: &Value) -> Vec<Row> {
    let items = value.as_array().into_iter().flatten();
    items.filter_map(|item| item.as_object().cloned()).collect()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("")
}

/// Retrieve the question's evidence and add context passages from the same notes.
pub fn prepare(
    search: &Search,
    request: &Value,
    vector: Option<Vec<u8>>,
    retrieval: &str,
) -> Result<Value> {
    let date = |key: &str| request[key].as_str();
    let spec = plan(
        text(request, "question"),
        text(request, "domain"),
        date("start"),
        date("end"),
    );
    let found = search.retrieve(
        retrieval,
        &spec,
        text(request, "mode"),
        12,
        QueryVector::Given(vector),
    )?;
    // Bound additional context to eligible paragraphs from the same notes; retain scope filters.
    let evidence = search.supplement(found.evidence, &spec)?;
    Ok(json!({
        "plan": spec,
        "evidence": evidence,
        "paths": found.paths,
        "warnings": found.warnings,
        "candidate_count": found.count,
        "prepared_at": now(),
    }))
}

/// The graph of verified evidence.
fn evidence_graph(search: &Search, evidence: &[Row]) -> Result<Value> {
    let root = vault_root(&search.store)?;
    graph_view(
        &search.ontology,
        &search.store,
        root.as_deref(),
        Some(evidence),
        "",
    )
}

fn push_warning(snapshot: &mut Value, warning: &str) {
    if let Some(warnings) = snapshot["warnings"].as_array_mut() {
        warnings.push(json!(warning));
    }
}

/// Check the snapshot's evidence against the current files. Return the paths that changed.
pub fn verify_snapshot(search: &Search, snapshot: &mut Value) -> Result<Vec<String>> {
    let (evidence, unavailable) = search.verify(rows_of(&snapshot["evidence"]))?;
    if !unavailable.is_empty() {
        push_warning(
            snapshot,
            "Evidence that changed or could not be read was excluded.",
        );
    }
    if !unavailable.is_empty() || snapshot.get("graph").is_none() {
        snapshot["graph"] = evidence_graph(search, &evidence)?;
    }
    snapshot["evidence"] = json!(evidence);
    Ok(unavailable)
}

/// The parts of a finished answer that `publish` saves with it.
pub struct Outcome<'a> {
    pub sentences: Vec<Value>,
    pub generated: bool,
    pub conflicts: &'a Value,
    pub clarifications: &'a Value,
    pub conversation_id: &'a str,
    pub vault_epoch: &'a Value,
}

/// Save the answer with its evidence, graph and warnings as one run, and return it.
pub fn publish(
    search: &Search,
    request: &Value,
    snapshot: &mut Value,
    outcome: Outcome,
) -> Result<Value> {
    let evidence = rows_of(&snapshot["evidence"]);
    let spec = snapshot["plan"].clone();
    let mut sentences = outcome.sentences;
    if sentences.is_empty() {
        sentences = evidence
            .iter()
            .map(|item| json!({"text": item["text"], "citations": [item["citation"]]}))
            .collect();
    }
    let pending = search
        .store
        .rows("SELECT count(*) n FROM notes WHERE state!='ready'", [])?[0]["n"]
        .as_i64()
        .unwrap_or(0);
    push_warning(
        snapshot,
        "Citations reflect records from that time, not verified current facts, \
         holdings, or completed trades.",
    );
    let given = |key: &str| spec[key].as_str().is_some_and(|value| !value.is_empty());
    if given("start") || given("end") {
        push_warning(
            snapshot,
            "Date filters use recorded dates. \
             Undated records are excluded from date-filtered searches.",
        );
    }
    if spec["domain"] != "all" {
        push_warning(
            snapshot,
            "Domains are classified using titles, tags, and explicit properties. \
             Use All records to find unclassified notes.",
        );
    }
    let candidates = snapshot["candidate_count"].as_u64().unwrap_or(0) as usize;
    if candidates > evidence.len() || pending > 0 {
        push_warning(
            snapshot,
            &format!(
                "Showing {} verified passages; {pending} notes are pending or have errors. \
                 This is not a complete summary of every record in the selected period.",
                evidence.len()
            ),
        );
    }
    let clarifications = outcome
        .clarifications
        .as_array()
        .cloned()
        .unwrap_or_default();
    if clarifications.iter().any(|item| item["choice"] == "defer") {
        push_warning(
            snapshot,
            "Deferred questions show both source records without choosing a conclusion.",
        );
    }
    let conflicts = outcome.conflicts.as_array().cloned().unwrap_or_default();
    let graph = overlay(&evidence_graph(search, &evidence)?, &conflicts);
    let validation = search.ontology.lock().validation.clone();
    let result = json!({
        "id": uuid::Uuid::new_v4().simple().to_string(),
        "created_at": now(),
        "question": request["question"],
        "conversation_id": outcome.conversation_id,
        "vault_epoch": outcome.vault_epoch,
        "plan": spec,
        "mode": request["mode"],
        "generated": outcome.generated,
        "sentences": sentences,
        "evidence": evidence,
        "paths": snapshot["paths"],
        "graph": graph,
        "warnings": snapshot["warnings"],
        "validation": validation,
        "message": if evidence.is_empty() {
            "There is not enough evidence to answer this question."
        } else {
            "Evidence found in your notes."
        },
        "candidate_count": candidates,
        "conflicts": conflicts,
        "clarifications": clarifications,
        "verified_at": now(),
    });
    search.store.transaction(|db| {
        db.execute(
            "INSERT INTO runs VALUES(?,?,?,?)",
            (
                text(&result, "id"),
                text(&result, "created_at"),
                text(request, "question"),
                crate::pyjson::dumps_unicode(&result),
            ),
        )?;
        Ok(())
    })?;
    Ok(result)
}

/// The model's sentences, when every citation is one of the verified passages.
pub fn validate_sentences(output: &Value, evidence: &[Value]) -> Result<Vec<Value>> {
    let sentences = crate::contracts::answer_output(output)?;
    let allowed: std::collections::HashSet<&str> =
        evidence.iter().map(|item| text(item, "citation")).collect();
    let unverified = |sentence: &Value| {
        let mut citations = sentence["citations"].as_array().into_iter().flatten();
        citations.any(|citation| !allowed.contains(citation.as_str().unwrap_or("")))
    };
    if sentences.iter().any(unverified) {
        return crate::error::invalid("A generated sentence has an unverifiable citation.");
    }
    Ok(sentences)
}
