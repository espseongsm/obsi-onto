//! Obsi Onto: local, evidence-first questions for an Obsidian vault.
//!
//! `obsi-onto [--port N]` starts the local server on 127.0.0.1 (port 8765 by default) and opens
//! the app in the browser.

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

use config::{Config, ROOT};
use error::{Result, invalid};
use service::Service;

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
    #[cfg(target_os = "macos")]
    if config.embedding_provider == "local" {
        release_freed_large_blocks();
    }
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
        _ => invalid("Usage: obsi-onto [--port PORT]"),
    }
}

/// On macOS, run this program again once with `MallocLargeCache=0`.
///
/// ONNX Runtime frees large blocks after it loads the local model. Without this setting the
/// macOS allocator keeps about 350 MB of them. Without the model the setting only costs time,
/// so `serve` calls this for local embeddings only. libmalloc reads the setting only when a
/// process starts, so the program replaces itself (same PID). A value that is already set is
/// kept.
#[cfg(target_os = "macos")]
fn release_freed_large_blocks() {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("MallocLargeCache").is_some() {
        return;
    }
    let Ok(program) = std::env::current_exe() else {
        return;
    };
    let error = std::process::Command::new(program)
        .args(std::env::args_os().skip(1))
        .env("MallocLargeCache", "0")
        .exec();
    eprintln!("Could not restart with MallocLargeCache=0: {error}");
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
