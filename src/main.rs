//! Obsi Onto in Rust. Migration step 1: settings and the SQLite store.
//! The HTTP server arrives in a later step; until then this prints the index counts.

mod config;
mod error;
mod storage;

use config::Config;
use error::Result;
use storage::Store;

fn run() -> Result<()> {
    let config = Config::from_env()?;
    config.validate_storage(None)?;
    std::fs::create_dir_all(&config.data_dir)?;
    let store = Store::open(&config.data_dir.join("index.sqlite3"), config.embedding_dim)?;
    let counts = store.rows(
        "SELECT (SELECT count(*) FROM notes) notes, (SELECT count(*) FROM sections) sections, \
         (SELECT count(*) FROM words) words, (SELECT count(*) FROM vectors) vectors, \
         (SELECT count(*) FROM sections WHERE searchable_body(text)) searchable",
        [],
    )?;
    println!("{}", serde_json::Value::Object(counts[0].clone()));
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
