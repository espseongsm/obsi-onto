//! Bounded, source-backed views of the published ontology, also saved with answers.
//! Python reference: `app/graph_view.py` and `app/graph_overview.py`.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use parking_lot::Mutex;
use serde_json::{Map, Value, json};

use crate::error::Result;
use crate::ontology::{Graph, N, ONTO, Ontology, Term};
use crate::search::{Row, obsidian_uri};
use crate::storage::{Store, text};

pub const MAX_NODES: usize = 80;
pub const MAX_EDGES: usize = 200;
const OVERVIEW_NODES: usize = 240;
const OVERVIEW_EDGES: usize = 480;
const KINDS: [&str; 6] = ["Note", "Section", "Topic", "Tag", "Claim", "Activity"];
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";

fn o(name: &str) -> String {
    format!("{ONTO}{name}")
}

fn iri(value: String) -> Term {
    Term::Iri(value)
}

/// The text of a term, as Python `str()`; `None` for no term.
fn term_text(term: Option<&Term>) -> String {
    match term {
        Some(Term::Iri(value) | Term::Text(value)) => value.clone(),
        Some(Term::Integer(number)) => number.to_string(),
        Some(Term::Boolean(flag)) => flag.to_string(),
        None => "None".to_string(),
    }
}

/// An entity IRI without the entity namespace, such as `section/12`.
fn node_id(term: Option<&Term>) -> String {
    let full = term_text(term);
    full.strip_prefix(N).map_or(full.clone(), str::to_string)
}

fn first_chars(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
}

fn link(root: &Path, path: &str, heading: &str) -> String {
    let mut full = root.join(path).to_string_lossy().into_owned();
    if !heading.is_empty() {
        full = format!("{full}#{heading}");
    }
    obsidian_uri(&full)
}

fn edge(source: String, target: String, kind: &str, label: &str, origin: &str) -> Value {
    json!({"source": source, "target": target, "kind": kind, "label": label, "origin": origin})
}

/// The graph of the vault, or of an answer's verified evidence. Watcher invalidation also takes
/// the store lock, so one view never mixes publication generations.
pub fn graph_view(
    ontology: &Mutex<Ontology>,
    store: &Store,
    root: Option<&Path>,
    evidence: Option<&[Row]>,
    query: &str,
) -> Result<Value> {
    let _db = store.lock();
    let mut ontology = ontology.lock();
    ontology.refresh(store)?;
    project(
        &ontology,
        store,
        root,
        evidence,
        &query.trim().to_lowercase(),
    )
}

fn project(
    ontology: &Ontology,
    store: &Store,
    root: Option<&Path>,
    evidence: Option<&[Row]>,
    query: &str,
) -> Result<Value> {
    let graph = &ontology.graph;
    let snapshot = evidence.is_some();
    let mut sources: Vec<i64> = Vec::new();
    let mut by_source: HashMap<i64, &Row> = HashMap::new();
    for item in evidence.unwrap_or_default() {
        if let Some(id) = item["id"].as_i64() {
            if by_source.insert(id, item).is_none() {
                sources.push(id);
            }
        }
    }
    let mut sql = "SELECT s.*,n.path,n.title,n.record_date FROM sections s \
                   JOIN notes n ON n.id=s.note_id WHERE n.state='ready' AND n.revision=s.revision"
        .to_string();
    if snapshot {
        sql += " AND s.id IN (SELECT value FROM json_each(?))";
    }
    let sections = if snapshot {
        store.rows(&sql, [serde_json::to_string(&sources).unwrap_or_default()])?
    } else {
        store.rows(&sql, [])?
    };
    let by_section: HashMap<String, &Row> = sections
        .iter()
        .map(|section| (format!("section/{}", section["id"]), section))
        .collect();
    let note_ids: Vec<&str> = sections
        .iter()
        .map(|s| text(s, "note_id"))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let notes = if snapshot {
        store.rows(
            "SELECT * FROM notes WHERE state='ready' AND id IN (SELECT value FROM json_each(?))",
            [serde_json::to_string(&note_ids).unwrap_or_default()],
        )?
    } else {
        store.rows("SELECT * FROM notes WHERE state='ready'", [])?
    };
    let notes: HashMap<String, &Row> = notes
        .iter()
        .map(|note| (format!("note/{}", text(note, "id")), note))
        .collect();

    let mut nodes: Map<String, Value> = Map::new();
    for kind in KINDS {
        let mut uris: Vec<&Term> = graph.subjects(RDF_TYPE, &iri(o(kind))).collect();
        uris.sort_by_key(|uri| term_text(Some(uri)));
        for uri in uris {
            let key = node_id(Some(uri));
            let source: Option<&Row> = match kind {
                "Note" => notes.get(&key).copied(),
                "Section" => by_section.get(&key).copied(),
                "Claim" | "Activity" => by_section
                    .get(&node_id(graph.value(uri, &o("source"))))
                    .copied(),
                _ => None,
            };
            if source.is_none() && matches!(kind, "Note" | "Section" | "Claim" | "Activity") {
                continue;
            }
            let label = match (kind, source) {
                ("Section", Some(section)) => {
                    let heading = text(section, "heading");
                    if heading.is_empty() {
                        text(section, "title")
                    } else {
                        heading
                    }
                    .to_string()
                }
                ("Claim" | "Activity", _) => graph
                    .value(uri, &o("quote"))
                    .map_or(String::new(), |q| term_text(Some(q))),
                _ => graph
                    .value(uri, RDFS_LABEL)
                    .map_or(String::new(), |label| term_text(Some(label))),
            };
            let mut node = Map::new();
            node.insert("id".into(), json!(key));
            node.insert("kind".into(), json!(kind));
            node.insert("label".into(), json!(label));
            let mut match_text = label.clone();
            let mut routes: Vec<Value> = Vec::new();
            if let Some(source) = source {
                for field in ["path", "revision", "record_date"] {
                    node.insert(field.into(), source[field].clone());
                }
                let cited = source["id"].as_i64().and_then(|id| by_source.get(&id));
                if kind != "Note" {
                    routes = cited
                        .and_then(|item| item.get("routes")?.as_array().cloned())
                        .unwrap_or_default();
                    node.insert("section_id".into(), source["id"].clone());
                    node.insert("start".into(), source["start"].clone());
                    node.insert("end".into(), source["end"].clone());
                    node.insert("hash".into(), source["hash"].clone());
                    node.insert(
                        "excerpt".into(),
                        json!(first_chars(text(source, "text"), 2000)),
                    );
                    let citation = cited.and_then(|item| item.get("citation").cloned());
                    node.insert("citation".into(), citation.unwrap_or(Value::Null));
                    node.insert("routes".into(), json!(routes));
                } else {
                    node.insert("hash".into(), source["hash"].clone());
                }
                if let Some(root) = root {
                    let heading = source
                        .get("heading")
                        .map_or("", |_| text(source, "heading"));
                    node.insert(
                        "uri".into(),
                        json!(link(root, text(source, "path"), heading)),
                    );
                }
                match_text = format!(
                    "{match_text} {} {}",
                    text(source, "path"),
                    text(source, "text")
                );
            }
            if matches!(kind, "Claim" | "Activity") {
                let value = |name: &str, missing: &str| {
                    graph
                        .value(uri, &o(name))
                        .map_or(missing.to_string(), |term| term_text(Some(term)))
                };
                node.insert("event_date".into(), json!(value("eventDate", "")));
                node.insert(
                    "activity_state".into(),
                    json!(value("activityState", "unknown")),
                );
            }
            let matched = if snapshot {
                kind == "Section"
                    && routes
                        .iter()
                        .any(|route| route == "단어" || route == "의미")
            } else {
                !query.is_empty() && match_text.to_lowercase().contains(query)
            };
            node.insert("matched".into(), json!(matched));
            let evidence = kind == "Section"
                && source.is_some_and(|s| {
                    s["id"]
                        .as_i64()
                        .is_some_and(|id| by_source.contains_key(&id))
                });
            node.insert("evidence".into(), json!(evidence));
            nodes.insert(key, Value::Object(node));
        }
    }

    let mut edges: Vec<Value> = Vec::new();
    let mut connect =
        |source: Option<&Term>, target: Option<&Term>, kind: &str, label: &str, origin: &str| {
            let (a, b) = (node_id(source), node_id(target));
            if nodes.contains_key(&a) && nodes.contains_key(&b) {
                edges.push(edge(a, b, kind, label, origin));
            }
        };
    for (predicate, label, origin) in [
        ("contains", "노트의 문단", "structure"),
        ("taggedWith", "태그", "explicit_tag"),
        ("about", "주제", "frontmatter"),
        ("records", "검토된 판단·활동", "user_review"),
    ] {
        let mut pairs: Vec<(&Term, &Term)> = graph.subject_objects(&o(predicate)).collect();
        pairs.sort_by_key(|(s, t)| (term_text(Some(s)), term_text(Some(t))));
        for (source, target) in pairs {
            let claim = term_text(Some(source)).starts_with(&format!("{N}claim/"));
            let edge_origin = if claim { "user_review" } else { origin };
            connect(Some(source), Some(target), predicate, label, edge_origin);
        }
    }
    let mut relations: Vec<&Term> = graph.subjects(RDF_TYPE, &iri(o("Relation"))).collect();
    relations.sort_by_key(|relation| term_text(Some(relation)));
    for relation in relations {
        let target = graph
            .value(relation, &o("targetSection"))
            .or_else(|| graph.value(relation, &o("target")));
        connect(
            graph.value(relation, &o("source")),
            target,
            "linksTo",
            "명시 링크",
            "explicit_link",
        );
    }

    // Remove topics/tags that are only supported by out-of-scope sections.
    let connected: HashSet<String> = edges
        .iter()
        .flat_map(|edge| [text_of(edge, "source"), text_of(edge, "target")])
        .collect();
    nodes.retain(|key, node| connected.contains(key) || node["kind"] == "Note");
    let priority = |kind: &str| match kind {
        "linksTo" => 0,
        "records" => 1,
        "about" => 2,
        "contains" => 3,
        _ => 4,
    };
    edges.sort_by_key(|edge| {
        (
            priority(edge["kind"].as_str().unwrap_or("")),
            text_of(edge, "source"),
            text_of(edge, "target"),
        )
    });
    let seeds: Vec<String> = if snapshot {
        sources
            .iter()
            .map(|sid| format!("section/{sid}"))
            .filter(|key| nodes.contains_key(key))
            .collect()
    } else if !query.is_empty() {
        nodes
            .iter()
            .filter(|(_, node)| node["matched"] == true)
            .map(|(key, _)| key.clone())
            .collect()
    } else {
        let mut keys: Vec<&String> = nodes
            .iter()
            .filter(|(_, node)| node["kind"] == "Note")
            .map(|(key, _)| key)
            .collect();
        keys.sort_by_key(|key| text(nodes[*key].as_object().unwrap(), "path").to_string());
        keys.into_iter().take(12).cloned().collect()
    };
    let mut ordered: Vec<String> = seeds.into_iter().take(MAX_NODES).collect();
    let mut chosen: HashSet<String> = ordered.iter().cloned().collect();
    // Two bounded rounds keep neighboring context, without growing via every common tag.
    for _ in 0..2 {
        let frontier = chosen.clone();
        for edge in &edges {
            let (a, b) = (text_of(edge, "source"), text_of(edge, "target"));
            if frontier.contains(&a) || frontier.contains(&b) {
                for key in [a, b] {
                    if !chosen.contains(&key) && chosen.len() < MAX_NODES {
                        chosen.insert(key.clone());
                        ordered.push(key);
                    }
                }
            }
        }
    }
    let selected: Vec<Value> = edges
        .into_iter()
        .filter(|edge| {
            chosen.contains(&text_of(edge, "source")) && chosen.contains(&text_of(edge, "target"))
        })
        .collect();
    let matched = nodes
        .values()
        .filter(|node| node["matched"] == true)
        .count();
    let total = nodes.len();
    let omitted_edges = selected.len() - selected.len().min(MAX_EDGES);
    Ok(json!({
        "nodes": ordered.iter().map(|key| nodes[key].clone()).collect::<Vec<_>>(),
        "edges": selected.into_iter().take(MAX_EDGES).collect::<Vec<_>>(),
        "generation": ontology.version,
        "scope": if snapshot { "answer" } else { "vault" },
        "query": query,
        "total_nodes": total,
        "matched_nodes": matched,
        "omitted_nodes": total - chosen.len(),
        "omitted_edges": omitted_edges,
        "limit": MAX_NODES,
    }))
}

fn text_of(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_string()
}

fn has_type(graph: &Graph, node: &Term, class: &str) -> bool {
    graph.has(node, RDF_TYPE, &iri(o(class)))
}

/// The note that holds a note, a passage, or a record whose source is a passage.
fn owner(graph: &Graph, source: Option<&Term>) -> Option<String> {
    let source = source?;
    if has_type(graph, source, "Note") {
        return Some(node_id(Some(source)));
    }
    let section = if has_type(graph, source, "Section") {
        Some(source)
    } else {
        graph.value(source, &o("source"))
    };
    let note = graph.value(section?, &o("note"))?;
    Some(node_id(Some(note)))
}

/// The whole-vault note map; passage-level relations are folded into their source notes.
pub fn graph_overview(
    ontology: &Mutex<Ontology>,
    store: &Store,
    root: Option<&Path>,
) -> Result<Value> {
    let _db = store.lock();
    let mut ontology = ontology.lock();
    ontology.refresh(store)?;
    let graph = &ontology.graph;
    let total_notes = store.rows("SELECT count(*) n FROM notes WHERE state='ready'", [])?[0]["n"]
        .as_u64()
        .unwrap_or(0) as usize;
    let notes = store.rows(
        "SELECT id,path,title,revision,record_date,hash FROM notes \
         WHERE state='ready' ORDER BY path LIMIT ?",
        [OVERVIEW_NODES as i64],
    )?;
    let mut nodes: Map<String, Value> = Map::new();
    for note in &notes {
        let key = format!("note/{}", text(note, "id"));
        let mut node = json!({
            "id": key,
            "kind": "Note",
            "label": note["title"],
            "path": note["path"],
            "revision": note["revision"],
            "record_date": note["record_date"],
            "hash": note["hash"],
            "matched": false,
            "evidence": false,
        });
        if let Some(root) = root {
            node["uri"] = json!(link(root, text(note, "path"), ""));
        }
        nodes.insert(key, node);
    }
    let note_ids: Vec<String> = nodes.keys().cloned().collect();
    let mut total_nodes = total_notes;
    for (predicate, kind) in [("taggedWith", "Tag"), ("about", "Topic")] {
        let mut targets: Vec<&Term> = graph.subjects(RDF_TYPE, &iri(o(kind))).collect();
        targets.sort_by_key(|target| term_text(Some(target)));
        for target in targets {
            total_nodes += 1;
            let owned = graph
                .subjects(&o(predicate), target)
                .any(|source| owner(graph, Some(source)).is_some_and(|n| note_ids.contains(&n)));
            if nodes.len() >= OVERVIEW_NODES || !owned {
                continue;
            }
            let key = node_id(Some(target));
            let label = graph
                .value(target, RDFS_LABEL)
                .map_or(String::new(), |label| term_text(Some(label)));
            nodes.insert(
                key.clone(),
                json!({"id": key, "kind": kind, "label": label, "matched": false, "evidence": false}),
            );
        }
    }
    let (mut edges, mut total_edges) = (Vec::new(), 0);
    // Fold one selected note at a time. Its possible targets are bounded by the node budget;
    // do not materialize every vault section, owner, or edge merely to discard it later.
    let mut sorted_notes = note_ids.clone();
    sorted_notes.sort();
    for source in &sorted_notes {
        let mut outgoing: BTreeMap<(String, String, String, String), Value> = BTreeMap::new();
        let mut connect = |target: Option<String>, kind: &str, label: &str, origin: &str| {
            let Some(target) = target.filter(|t| nodes.contains_key(t) && t != source) else {
                return;
            };
            let key = (
                source.clone(),
                target.clone(),
                kind.to_string(),
                origin.to_string(),
            );
            let edge = outgoing.entry(key).or_insert_with(|| {
                json!({"source": source, "target": target, "kind": kind, "label": label,
                       "origin": origin, "support_count": 0})
            });
            edge["support_count"] = json!(edge["support_count"].as_u64().unwrap_or(0) + 1);
        };
        for section in graph.objects(&iri(format!("{N}{source}")), &o("contains")) {
            for (predicate, label, origin) in [
                ("taggedWith", "태그", "explicit_tag"),
                ("about", "주제", "frontmatter"),
            ] {
                for target in graph.objects(section, &o(predicate)) {
                    connect(Some(node_id(Some(target))), predicate, label, origin);
                }
            }
            for record in graph.subjects(&o("source"), section) {
                if has_type(graph, record, "Relation") {
                    let target = graph
                        .value(record, &o("targetSection"))
                        .or_else(|| graph.value(record, &o("target")));
                    connect(
                        owner(graph, target),
                        "linksTo",
                        "명시 링크",
                        "explicit_link",
                    );
                } else if has_type(graph, record, "Claim") || has_type(graph, record, "Activity") {
                    for target in graph.objects(record, &o("about")) {
                        connect(Some(node_id(Some(target))), "about", "주제", "user_review");
                    }
                }
            }
        }
        total_edges += outgoing.len();
        for (_, edge) in outgoing {
            if edges.len() < OVERVIEW_EDGES {
                edges.push(edge);
            }
        }
    }
    let shown = nodes.len();
    Ok(json!({
        "nodes": nodes.into_iter().map(|(_, node)| node).collect::<Vec<_>>(),
        "edges": edges,
        "generation": ontology.version,
        "scope": "overview",
        "projection": "notes",
        "query": "",
        "total_nodes": total_nodes,
        "total_notes": total_notes,
        "total_edges": total_edges,
        "edge_count_scope": "displayed_nodes",
        "matched_nodes": 0,
        "omitted_nodes": total_nodes - shown,
        "omitted_edges": total_edges - edges.len(),
        "limit": OVERVIEW_NODES,
        "edge_limit": OVERVIEW_EDGES,
    }))
}
