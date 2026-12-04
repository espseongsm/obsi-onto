//! Obsi Onto in Rust. Migration step 2: settings, the SQLite store and indexing.
//! The HTTP server arrives in a later step. Until then, `obsi-onto <vault>` connects a vault,
//! indexes it once and prints the counts.

mod config;
mod dates;
mod embedding;
mod error;
mod files;
mod frontmatter;
mod indexer;
mod links;
mod markdown;
mod pyjson;
mod storage;

use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use config::{Config, resolve};
use embedding::NoEmbedder;
use error::Result;
use indexer::Indexer;
use storage::Store;

fn run() -> Result<()> {
    let config = Config::from_env()?;
    config.validate_storage(None)?;
    std::fs::create_dir_all(&config.data_dir)?;
    let store = Arc::new(Store::open(
        &config.data_dir.join("index.sqlite3"),
        config.embedding_dim,
    )?);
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
    println!(
        "{}",
        json!({"counts": counts[0], "metrics": indexer.metrics, "errors": indexer.errors})
    );
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
