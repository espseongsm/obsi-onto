//! Obsi Onto: local, evidence-first questions for an Obsidian vault.
//!
//! `obsi-onto [--port N]` starts the local server on 127.0.0.1 (port 8765 by default) and opens
//! the app in the browser. Until the Python code is removed in step 8, `scripts/parity.py` also
//! uses `obsi-onto <vault>` (index once and print the counts), `obsi-onto --graph` and
//! `obsi-onto --retrieve`.

mod answers;
mod candidates;
mod config;
mod conflicts;
mod contracts;
mod conversations;
mod dates;
mod embedding;
mod endpoint;
mod error;
mod files;
mod folder_picker;
mod frontmatter;
mod generator;
mod graph_view;
mod indexer;
mod jobs;
mod links;
mod markdown;
mod model_http;
mod ontology;
mod parity;
mod pyjson;
mod retention;
mod search;
mod server;
mod service;
mod storage;
mod suggestions;
#[cfg(test)]
mod testing;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;

use config::{Config, ROOT, resolve};
use embedding::NoEmbedder;
use error::{Result, invalid};
use indexer::Indexer;
use ontology::Ontology;
use service::Service;
use storage::Store;

fn open_store(config: &Config) -> Result<Arc<Store>> {
    config.validate_storage(None)?;
    std::fs::create_dir_all(&config.data_dir)?;
    Ok(Arc::new(Store::open(
        &config.data_dir.join("index.sqlite3"),
        config.embedding_dim,
    )?))
}

/// Index `vault` once and print the counts, for `scripts/parity.py`.
fn index_once(config: &Config, vault: &str) -> Result<()> {
    let store = open_store(config)?;
    let mut indexer = Indexer::new(store.clone(), Arc::new(NoEmbedder));
    let vault = resolve(Path::new(vault));
    config.validate_storage(Some(&vault))?;
    store.put("vault", json!(vault.to_string_lossy()))?;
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
    let graph = json!({"triples": ontology.graph.len(), "validation": ontology.validation});
    println!(
        "{}",
        json!({"counts": counts[0], "metrics": indexer.metrics, "errors": indexer.errors, "graph": graph})
    );
    Ok(())
}

/// Open the app as Python `webbrowser.open` does: the `BROWSER` command when it is set.
fn open_browser(url: &str) {
    let command: Vec<String> = match std::env::var("BROWSER") {
        Ok(browser) => {
            let first = browser.split(':').next().unwrap_or("").to_string();
            first.split_whitespace().map(str::to_string).collect()
        }
        Err(_) if cfg!(target_os = "macos") => vec!["open".into()],
        Err(_) => vec!["xdg-open".into()],
    };
    let Some((program, arguments)) = command.split_first() else {
        return;
    };
    let mut process = std::process::Command::new(program);
    if arguments.iter().any(|argument| argument.contains("%s")) {
        process.args(arguments.iter().map(|argument| argument.replace("%s", url)));
    } else {
        process.args(arguments).arg(url);
    }
    if let Ok(mut child) = process.spawn() {
        std::thread::spawn(move || child.wait());
    }
}

fn serve(port: u16) -> Result<()> {
    let config = Config::from_env()?;
    let embedder = embedding::create(&config)?;
    let service = Service::new(config, embedder)?;
    let (server, app) = server::bind(service.clone(), port, PathBuf::from(ROOT))?;
    service.start()?;
    let url = format!("http://127.0.0.1:{port}/");
    eprintln!("Obsi Onto is running at {url}");
    open_browser(&url);
    server::serve(server, app);
    service.close();
    Ok(())
}

fn run() -> Result<()> {
    let _ = dotenvy::from_path(Path::new(ROOT).join(".env"));
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => serve(8765),
        ["--port", port] => match port.parse() {
            Ok(port) => serve(port),
            Err(_) => invalid("--port needs a port number."),
        },
        ["--graph"] => {
            let store = open_store(&Config::from_env()?)?;
            println!("{}", parity::graph(&store)?);
            Ok(())
        }
        ["--retrieve"] => parity::retrieve(open_store(&Config::from_env()?)?, Arc::new(NoEmbedder)),
        [vault] if !vault.starts_with('-') => index_once(&Config::from_env()?, vault),
        _ => invalid("Usage: obsi-onto [--port PORT]"),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
