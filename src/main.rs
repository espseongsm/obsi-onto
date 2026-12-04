//! Obsi Onto in Rust. Migration step 3: settings, the SQLite store, indexing and the ontology.
//! The HTTP server arrives in a later step. Until then, `obsi-onto <vault>` connects a vault,
//! indexes it once, projects and checks the graph and prints the counts.
//! `obsi-onto --graph` does not index; it prints the graph of the current index for
//! `scripts/parity.py`.

mod config;
mod dates;
mod embedding;
mod error;
mod files;
mod frontmatter;
mod indexer;
mod links;
mod markdown;
mod ontology;
mod pyjson;
mod storage;

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use config::{Config, resolve};
use embedding::NoEmbedder;
use error::Result;
use indexer::Indexer;
use ontology::{Ontology, Term};
use storage::Store;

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

/// The whole graph and the neighbors of every active passage, for comparison with Python.
fn graph_dump(store: &Store) -> Result<Value> {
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

fn run() -> Result<()> {
    let config = Config::from_env()?;
    config.validate_storage(None)?;
    std::fs::create_dir_all(&config.data_dir)?;
    let store = Arc::new(Store::open(
        &config.data_dir.join("index.sqlite3"),
        config.embedding_dim,
    )?);
    if std::env::args().nth(1).as_deref() == Some("--graph") {
        println!("{}", graph_dump(&store)?);
        return Ok(());
    }
    let mut indexer = Indexer::new(store.clone(), Arc::new(NoEmbedder));
    if let Some(vault) = std::env::args().nth(1) {
        let vault = resolve(Path::new(&vault));
        config.validate_storage(Some(&vault))?;
        store.put("vault", json!(vault.to_string_lossy()))?;
    }
    indexer.reconcile(None, false)?;
    let counts = store.rows(
        "SELECT (SELECT count(*) FROM notes) notes, \
         (SELECT count(*) FROM notes WHERE state='ready') ready, \
         (SELECT count(*) FROM sections) sections, (SELECT count(*) FROM vectors) vectors, \
         (SELECT count(*) FROM links WHERE status='resolved') links",
        [],
    )?;
    let mut ontology = Ontology::new();
    ontology.refresh(&store)?;
    println!(
        "{}",
        json!({
            "counts": counts[0],
            "metrics": indexer.metrics,
            "errors": indexer.errors,
            "graph": {"triples": ontology.graph.len(), "validation": ontology.validation},
        })
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
