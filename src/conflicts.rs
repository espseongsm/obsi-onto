//! Conservative conflict candidates, always anchored to two exact source quotes.
//! Python reference: `app/conflicts.py`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::contracts::conflict_output;
use crate::dates::iso_date;
use crate::error::Result;
use crate::markdown::split_lines;

/// Rules only compare explicit fields recorded on the same known date. Free prose uses the model.
static FIELD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([^:\n]{1,80}?)\s+(출시일|마감일|확정일)\s*[:：]\s*(\d{4}-\d{2}-\d{2})\s*$")
        .unwrap()
});

fn text<'a>(item: &'a Value, key: &str) -> &'a str {
    item[key].as_str().unwrap_or("")
}

/// Two dated passages that give different dates for the same subject and field.
pub fn rule_candidates(evidence: &[Value]) -> Vec<Value> {
    let mut seen: HashMap<(String, String, String), (String, &Value, String)> = HashMap::new();
    let mut candidates = Vec::new();
    for item in evidence {
        let record_date = text(item, "record_date");
        if record_date.is_empty() {
            continue;
        }
        for line in split_lines(text(item, "text")) {
            let line = line.trim();
            let Some(found) = FIELD.captures(line) else {
                continue;
            };
            let (subject, field, value) = (&found[1], &found[2], &found[3]);
            if iso_date(value).as_deref() != Some(value) {
                continue;
            }
            let key = (
                subject.to_string(),
                field.to_string(),
                record_date.to_string(),
            );
            if let Some((previous, source, quote)) = seen.get(&key)
                && previous != value
                && source["citation"] != item["citation"]
            {
                candidates.push(json!({
                    "subject": subject,
                    "classification": "needs_context",
                    "question": format!("Which record should be used for {subject}'s {field}?"),
                    "reason": "Records with the same recorded date contain different dates. \
                               Check the event and conditions.",
                    "a": {"citation": source["citation"], "quote": quote},
                    "b": {"citation": item["citation"], "quote": line},
                }));
            }
            seen.insert(key, (value.to_string(), item, line.to_string()));
        }
    }
    candidates.truncate(3);
    candidates
}

/// Keep candidates whose two different sources contain their exact quotes and subject.
pub fn validate_candidates(output: &Value, evidence: &[Value]) -> Result<Vec<Value>> {
    let parsed = conflict_output(output)?;
    let sources: HashMap<&str, &Value> = evidence
        .iter()
        .map(|item| (text(item, "citation"), item))
        .collect();
    let (mut result, mut seen) = (Vec::new(), HashSet::new());
    for item in parsed {
        let (a, b) = (&item["a"], &item["b"]);
        let mut pair = [
            text(a, "citation").to_string(),
            text(b, "citation").to_string(),
        ];
        pair.sort();
        if pair[0] == pair[1] || seen.contains(&pair) || a["quote"] == b["quote"] {
            continue;
        }
        let quoted = [a, b].iter().all(|side| {
            sources
                .get(text(side, "citation"))
                .is_some_and(|source| text(source, "text").contains(text(side, "quote")))
        });
        if !quoted {
            continue;
        }
        let subject = text(&item, "subject");
        if ![a, b]
            .iter()
            .all(|side| text(sources[text(side, "citation")], "text").contains(subject))
        {
            continue;
        }
        seen.insert(pair);
        let mut candidate = item.clone();
        candidate["id"] = json!(uuid::Uuid::new_v4().simple().to_string());
        candidate["version"] = json!(1);
        candidate["status"] = json!("unresolved");
        result.push(candidate);
    }
    Ok(result)
}

/// Copy a job-specific overlay; never add inferred contradictions to the RDF store.
pub fn overlay(graph: &Value, conflicts: &[Value]) -> Value {
    let mut nodes: Vec<Value> = graph["nodes"].as_array().cloned().unwrap_or_default();
    let mut edges: Vec<Value> = graph["edges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|edge| edge.get("origin").and_then(Value::as_str) != Some("clarification"))
        .cloned()
        .collect();
    let ids: HashSet<String> = nodes
        .iter()
        .map(|node| text(node, "id").to_string())
        .collect();
    let mut highlights = HashSet::new();
    for conflict in conflicts {
        let side = |name: &str| {
            let citation = text(&conflict[name], "citation");
            format!("section/{}", citation.get(1..).unwrap_or(""))
        };
        let (a, b) = (side("a"), side("b"));
        highlights.insert(a.clone());
        highlights.insert(b.clone());
        if ids.contains(&a) && ids.contains(&b) {
            let label = match text(conflict, "status") {
                "unresolved" => "Possible conflict · confirmation needed",
                "deferred" => "Decision deferred",
                _ => "User confirmation",
            };
            edges.push(json!({
                "source": a,
                "target": b,
                "kind": "conflict_candidate",
                "label": label,
                "origin": "clarification",
            }));
        }
    }
    for node in &mut nodes {
        let conflict = highlights.contains(text(node, "id"));
        node["conflict"] = json!(conflict);
        if !highlights.is_empty() {
            node["matched"] = json!(conflict);
        }
    }
    let mut result = graph.clone();
    result["nodes"] = json!(nodes);
    result["edges"] = json!(edges);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(citation: &str, date: &str, text: &str) -> Value {
        json!({"citation": citation, "record_date": date, "text": text})
    }

    #[test]
    fn rules_compare_explicit_dates_recorded_on_the_same_day() {
        let evidence = [
            source("S1", "2026-09-01", "제품 A 출시일: 2026-10-01"),
            source("S2", "2026-09-01", "  제품 A 출시일：2026-11-01  "),
            source("S3", "2026-09-02", "제품 A 출시일: 2026-12-01"),
            source("S4", "", "제품 A 출시일: 2026-12-09"),
        ];
        let found = rule_candidates(&evidence);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0]["a"],
            json!({"citation": "S1", "quote": "제품 A 출시일: 2026-10-01"})
        );
        assert_eq!(found[0]["b"]["quote"], "제품 A 출시일：2026-11-01");
        let checked = validate_candidates(&json!({"conflicts": found}), &evidence).unwrap();
        assert_eq!(checked.len(), 1);
        let keys: Vec<&String> = checked[0].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "subject",
                "question",
                "reason",
                "classification",
                "a",
                "b",
                "id",
                "version",
                "status"
            ]
        );
    }

    #[test]
    fn temporal_changes_and_missing_quotes_are_not_conflicts() {
        let evidence = [
            source("S1", "2026-09-01", "계획 A는 9월 출시 예정이다."),
            source("S2", "2026-09-05", "계획 A는 10월로 연기했다."),
        ];
        assert!(rule_candidates(&evidence).is_empty());
        let side = |citation: &str, quote: &str| json!({"citation": citation, "quote": quote});
        let candidate = |a: Value, b: Value, subject: &str| {
            json!({"subject": subject, "question": "q", "reason": "r",
                   "classification": "incompatible", "a": a, "b": b})
        };
        let rejected = json!({"conflicts": [
            candidate(side("S1", "9월 출시"), side("S2", "없는 인용"), "계획 A"),
            candidate(side("S1", "9월 출시"), side("S1", "계획 A는"), "계획 A"),
            candidate(side("S1", "9월 출시"), side("S2", "10월로 연기"), "다른 주제"),
        ]});
        assert!(
            validate_candidates(&rejected, &evidence)
                .unwrap()
                .is_empty()
        );
        let pair = candidate(side("S1", "9월 출시"), side("S2", "10월로 연기"), "계획 A");
        let reversed = candidate(side("S2", "10월로 연기"), side("S1", "9월 출시"), "계획 A");
        let checked =
            validate_candidates(&json!({"conflicts": [pair.clone(), reversed]}), &evidence)
                .unwrap();
        assert_eq!(
            checked.len(),
            1,
            "one pair with both quotes and the subject"
        );
        assert!(validate_candidates(&json!({"conflicts": "x"}), &evidence).is_err());
        assert!(validate_candidates(&json!({"conflicts": vec![pair; 4]}), &evidence).is_err());
    }

    #[test]
    fn overlay_marks_both_passages_and_replaces_old_overlay_edges() {
        let graph = json!({
            "scope": "answer",
            "nodes": [{"id": "section/1", "matched": false}, {"id": "section/2"}, {"id": "note/n"}],
            "edges": [{"source": "section/1", "target": "note/n"},
                      {"source": "section/1", "target": "section/2", "origin": "clarification"}],
        });
        let conflict =
            json!({"a": {"citation": "S1"}, "b": {"citation": "S2"}, "status": "deferred"});
        let result = overlay(&graph, &[conflict]);
        assert_eq!(result["scope"], "answer");
        assert_eq!(result["edges"].as_array().unwrap().len(), 2);
        assert_eq!(result["edges"][1]["label"], "Decision deferred");
        assert_eq!(result["nodes"][0]["conflict"], true);
        assert_eq!(result["nodes"][2]["matched"], false);
        let plain = overlay(&graph, &[]);
        assert_eq!(plain["nodes"][0]["matched"], false);
        assert!(plain["nodes"][1].get("matched").is_none());
    }
}
