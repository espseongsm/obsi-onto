//! Output for `scripts/parity.py`, which compares this implementation with the Python one on
//! the same database. These commands do not index. They go away with the Python code.

use std::io::BufRead;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::embedding::Embedder;
use crate::error::Result;
use crate::ontology::{Ontology, Term};
use crate::search::{QueryVector, Search, plan};
use crate::storage::Store;

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// A term as `scripts/parity.py` writes an rdflib term: an IRI text or a literal object.
fn term_json(term: &Term) -> Value {
    let literal =
        |text: String, datatype: Option<String>| json!({"literal": text, "datatype": datatype});
    match term {
        Term::Iri(iri) => json!(iri),
        Term::Text(text) => literal(text.clone(), None),
        Term::Integer(number) => literal(number.to_string(), Some(format!("{XSD}integer"))),
        Term::Boolean(flag) => literal(flag.to_string(), Some(format!("{XSD}boolean"))),
    }
}

/// The whole graph and the neighbors of every active passage.
pub fn graph(store: &Store) -> Result<Value> {
    let mut ontology = Ontology::new();
    ontology.refresh(store)?;
    let triples: Vec<Value> = ontology
        .graph
        .triples()
        .map(|triple| json!(triple.map(term_json)))
        .collect();
    let sections: Vec<i64> = store
        .rows(
            "SELECT s.id FROM sections s JOIN notes n ON n.id=s.note_id \
             WHERE n.state='ready' AND n.revision=s.revision ORDER BY s.id",
            [],
        )?
        .iter()
        .filter_map(|row| row["id"].as_i64())
        .collect();
    let neighbors: Vec<Value> = ontology
        .neighbors(store, &sections)?
        .into_iter()
        .map(|path| {
            json!({"section_id": path.section_id, "from": path.from, "via": path.via, "kind": "graph"})
        })
        .collect();
    Ok(json!({
        "generation": ontology.version,
        "validation": ontology.validation,
        "triples": triples,
        "neighbors": neighbors,
    }))
}

/// For each JSON line of standard input (`question`, `domain`, `start`, `end`, `mode`): plan,
/// retrieve, add same-note context and verify, then print one JSON line.
pub fn retrieve(store: Arc<Store>, embedder: Arc<dyn Embedder>) -> Result<()> {
    let search = Search {
        store,
        embedder,
        ontology: Arc::new(Mutex::new(Ontology::new())),
    };
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?).unwrap_or_default();
        let field = |key: &str| request[key].as_str();
        let question = field("question").unwrap_or_default();
        let spec = plan(
            question,
            field("domain").unwrap_or("all"),
            field("start"),
            field("end"),
        );
        let mode = field("mode").unwrap_or("hybrid");
        let found = search.retrieve(question, &spec, mode, 12, QueryVector::Compute)?;
        let evidence = search.supplement(found.evidence, &spec)?;
        let (verified, unavailable) = search.verify(evidence)?;
        println!(
            "{}",
            json!({
                "plan": spec,
                "evidence": verified,
                "paths": found.paths,
                "warnings": found.warnings,
                "count": found.count,
                "unavailable": unavailable,
            })
        );
    }
    Ok(())
}
