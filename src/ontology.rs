//! A validated RDF projection of the currently published SQLite revision.
//! Python reference: `app/ontology.py`. The classes are in `ontology/schema.ttl`; the checks in
//! `ontology/shapes.ttl` are written directly in `shapes.rs`.

mod graph;
mod shapes;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::Connection;
use serde_json::{Map, Value, json};

pub use graph::{Graph, Term};
use graph::{RDF_TYPE, RDFS_CLASS, RDFS_LABEL};

use crate::error::{Result, invalid};
use crate::pyjson::{self, strings};
use crate::storage::{self, Store, rows, text};

pub const ONTO: &str = "https://obsi-onto.local/schema/";
pub const N: &str = "https://obsi-onto.local/entity/";

/// The classes of `ontology/schema.ttl`. The projection starts from these triples.
const CLASSES: [&str; 9] = [
    "Vault", "Note", "Section", "Topic", "Claim", "Activity", "Source", "Tag", "Relation",
];

/// The text of a conforming pySHACL report, which the API shows.
const CONFORMS: &str = "Validation Report\nConforms: True\n";

/// Python `urllib.parse.quote(text, safe="")`: only letters, digits and `_.-~` stay.
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'_')
    .remove(b'.')
    .remove(b'-')
    .remove(b'~');

fn o(name: &str) -> String {
    format!("{ONTO}{name}")
}

fn entity(kind: &str, id: impl std::fmt::Display) -> String {
    format!("{N}{kind}/{id}")
}

fn quoted(kind: &str, label: &str) -> String {
    entity(kind, utf8_percent_encode(label, QUOTE))
}

fn iri(value: String) -> Term {
    Term::Iri(value)
}

/// The literal that rdflib makes from a Python value; `None` becomes the text "None".
fn literal(value: &Value) -> Term {
    match value {
        Value::Number(number) if number.is_i64() => Term::Integer(number.as_i64().unwrap()),
        Value::Bool(flag) => Term::Boolean(*flag),
        other => Term::Text(pyjson::text(other)),
    }
}

fn json_column(row: &Map<String, Value>, column: &str) -> Value {
    serde_json::from_str(text(row, column)).unwrap_or_default()
}

fn project(db: &Connection) -> Result<Graph> {
    let mut graph = Graph::default();
    for class in CLASSES {
        graph.add(&o(class), RDF_TYPE, iri(RDFS_CLASS.to_string()));
    }
    let vault = format!("{N}vault");
    graph.add(&vault, RDF_TYPE, iri(o("Vault")));
    let notes = rows(db, "SELECT * FROM notes WHERE state='ready'", [])?;
    let note_ids: HashSet<&str> = notes.iter().map(|note| text(note, "id")).collect();
    for note in &notes {
        let node = entity("note", text(note, "id"));
        graph.add(&node, RDF_TYPE, iri(o("Note")));
        graph.add(&node, RDFS_LABEL, literal(&note["title"]));
        graph.add(&node, &o("path"), literal(&note["path"]));
        graph.add(&vault, &o("contains"), iri(node));
    }
    let active = rows(
        db,
        "SELECT s.* FROM sections s JOIN notes n ON n.id=s.note_id \
         WHERE n.state='ready' AND n.revision=s.revision",
        [],
    )?;
    let ids: HashSet<i64> = active.iter().filter_map(|s| s["id"].as_i64()).collect();
    for section in &active {
        let node = entity("section", &section["id"]);
        let home = entity("note", text(section, "note_id"));
        graph.add(&node, RDF_TYPE, iri(o("Section")));
        graph.add(&node, &o("note"), iri(home.clone()));
        graph.add(&home, &o("contains"), iri(node.clone()));
        for (property, column) in [
            ("sourceHash", "hash"),
            ("startLine", "start"),
            ("endLine", "end"),
            ("revision", "revision"),
        ] {
            graph.add(&node, &o(property), literal(&section[column]));
        }
        for tag in strings(Some(&json_column(section, "tags"))) {
            let tag_node = quoted("tag", &tag);
            graph.add(&tag_node, RDF_TYPE, iri(o("Tag")));
            graph.add(&tag_node, RDFS_LABEL, Term::Text(tag));
            graph.add(&node, &o("taggedWith"), iri(tag_node));
        }
    }
    // Frontmatter subjects are document context, not inferred claims or activities.
    let fronts: HashMap<&str, &Value> = active
        .iter()
        .filter(|section| section["start"] == json!(1))
        .map(|section| (text(section, "note_id"), &section["id"]))
        .collect();
    for note in &notes {
        let Some(front) = fronts.get(text(note, "id")) else {
            continue;
        };
        let front = entity("section", front);
        let metadata = json_column(note, "metadata");
        for field in ["topics", "project", "company", "people"] {
            for label in strings(metadata.get(field)) {
                let label = label.strip_prefix("[[").unwrap_or(&label);
                let label = label.strip_suffix("]]").unwrap_or(label);
                let topic = quoted("topic", label);
                graph.add(&topic, RDF_TYPE, iri(o("Topic")));
                graph.add(&topic, RDFS_LABEL, Term::Text(label.to_string()));
                graph.add(&topic, &o("topicKind"), Term::Text(field.to_string()));
                graph.add(&front, &o("about"), iri(topic));
                graph.add(&front, &o("origin"), Term::Text("frontmatter".to_string()));
            }
        }
    }
    let active_section =
        |row: &Map<String, Value>, column: &str| row[column].as_i64().filter(|id| ids.contains(id));
    for link in rows(
        db,
        "SELECT * FROM links WHERE status='external_unverified'",
        [],
    )? {
        if let Some(section) = active_section(&link, "section_id") {
            let external = entity("external", &link["id"]);
            graph.add(&external, RDF_TYPE, iri(o("Source")));
            graph.add(&external, &o("url"), literal(&link["raw"]));
            graph.add(&external, &o("verified"), Term::Boolean(false));
            graph.add(&external, &o("source"), iri(entity("section", section)));
        }
    }
    for link in rows(db, "SELECT * FROM links WHERE status='resolved'", [])? {
        let Some(section) = active_section(&link, "section_id") else {
            continue;
        };
        if !note_ids.contains(text(&link, "target_note")) {
            continue;
        }
        let source = entity("section", section);
        let target = entity("note", text(&link, "target_note"));
        graph.add(&source, &o("linksTo"), iri(target.clone()));
        let relation = entity("relation", &link["id"]);
        graph.add(&relation, RDF_TYPE, iri(o("Relation")));
        graph.add(&relation, &o("source"), iri(source));
        graph.add(&relation, &o("target"), iri(target));
        graph.add(
            &relation,
            &o("origin"),
            Term::Text("explicit_link".to_string()),
        );
        if let Some(anchor) = active_section(&link, "target_section") {
            graph.add(
                &relation,
                &o("targetSection"),
                iri(entity("section", anchor)),
            );
        }
    }
    for candidate in rows(db, "SELECT * FROM candidates WHERE status='accepted'", [])? {
        let Some(section) = active_section(&candidate, "section_id") else {
            continue;
        };
        let section = entity("section", section);
        let node = entity("claim", &candidate["id"]);
        let topic = quoted("topic", text(&candidate, "topic"));
        graph.add(&node, RDF_TYPE, iri(o(text(&candidate, "kind"))));
        graph.add(&node, &o("source"), iri(section.clone()));
        graph.add(&node, &o("about"), iri(topic.clone()));
        graph.add(&section, &o("records"), iri(node.clone()));
        graph.add(&node, &o("origin"), Term::Text("user_review".to_string()));
        graph.add(&node, &o("quote"), literal(&candidate["quote"]));
        graph.add(
            &node,
            &o("activityState"),
            literal(&candidate["activity_state"]),
        );
        if !text(&candidate, "event_date").is_empty() {
            graph.add(&node, &o("eventDate"), literal(&candidate["event_date"]));
        }
        graph.add(&topic, RDF_TYPE, iri(o("Topic")));
        graph.add(&topic, RDFS_LABEL, literal(&candidate["topic"]));
    }
    Ok(graph)
}

/// A passage reached from a seed passage through one fixed graph relation.
pub struct Neighbor {
    pub section_id: i64,
    pub from: i64,
    pub via: String,
}

pub struct Ontology {
    pub graph: Graph,
    /// The publication generation of `graph`; -1 before the first projection.
    pub version: i64,
    pub validation: Value,
}

impl Ontology {
    pub fn new() -> Self {
        Self {
            graph: Graph::default(),
            version: -1,
            validation: json!({"conforms": true, "report": "Not indexed yet."}),
        }
    }

    /// Project the published revision again if its generation changed. A graph that fails the
    /// checks is not published; the previous graph stays.
    pub fn refresh(&mut self, store: &Store) -> Result<()> {
        let projected = store.with(|db| {
            let version = storage::get(db, "generation")?
                .and_then(|value| value.as_i64())
                .unwrap_or(0);
            if version == self.version {
                return Ok(None);
            }
            Ok(Some((version, project(db)?)))
        })?;
        let Some((version, graph)) = projected else {
            return Ok(());
        };
        let found = shapes::violations(&graph);
        if !found.is_empty() {
            return invalid(&format!(
                "Relationship provenance validation failed: Validation Report\nConforms: False\n\
                 Results ({}):\n{}",
                found.len(),
                found.join("\n")
            ));
        }
        self.graph = graph;
        self.version = version;
        self.validation = json!({"conforms": true, "report": CONFORMS});
        Ok(())
    }

    /// Expand each seed passage through the same fixed relations as Python, without SPARQL:
    /// links to its note, its own links and reviewed topics, and its frontmatter topics.
    pub fn neighbors(&mut self, store: &Store, section_ids: &[i64]) -> Result<Vec<Neighbor>> {
        self.refresh(store)?;
        let graph = &self.graph;
        let prefix = format!("{N}section/");
        let [
            note,
            links_to,
            source,
            target,
            target_section,
            contains,
            about,
        ] = [
            "note",
            "linksTo",
            "source",
            "target",
            "targetSection",
            "contains",
            "about",
        ]
        .map(o);
        let mut results = Vec::new();
        for &sid in section_ids {
            let seed = iri(format!("{prefix}{sid}"));
            let mut pairs: BTreeSet<(&Term, &Term)> = BTreeSet::new();
            for home in graph.objects(&seed, &note) {
                pairs.extend(graph.subjects(&links_to, home).map(|found| (found, home)));
            }
            for edge in graph.subjects(&source, &seed) {
                for via in graph.objects(edge, &target) {
                    let anchors: Vec<&Term> = graph.objects(edge, &target_section).collect();
                    let found: Vec<&Term> = if anchors.is_empty() {
                        graph.objects(via, &contains).collect()
                    } else {
                        anchors
                    };
                    pairs.extend(found.into_iter().map(|found| (found, via)));
                }
                for via in graph.objects(edge, &about) {
                    for other in graph.subjects(&about, via) {
                        pairs.extend(graph.objects(other, &source).map(|found| (found, via)));
                    }
                }
            }
            for via in graph.objects(&seed, &about) {
                pairs.extend(graph.subjects(&about, via).map(|found| (found, via)));
            }
            // Sorted by text, as Python sorts the IRIs, then the first 60 passages.
            let valid = pairs.into_iter().filter_map(|(found, via)| {
                let id = found.iri()?.strip_prefix(&prefix)?.parse().ok()?;
                Some((id, via.iri()?.to_string()))
            });
            results.extend(valid.take(60).map(|(section_id, via)| Neighbor {
                section_id,
                from: sid,
                via,
            }));
        }
        Ok(results)
    }
}
