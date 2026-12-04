//! Incremental indexing: expensive reads only for changed candidates.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::dates::{now, unix_seconds};
use crate::embedding::Embedder;
use crate::error::{Error, Result, invalid};
use crate::files::{Meta, excluded, file_meta, read_stable, safe_path, scan};
use crate::links::resolve_links;
use crate::markdown::{Parsed, digest, parse_markdown, search_tokens};
use crate::pyjson::dumps;
use crate::storage::{self, Store, rows, text};

type Row = Map<String, Value>;

pub const DAILY_PATTERN: &str = r"^\d{4}-\d{2}-\d{2}$";

/// CPU seconds of this process and the count of disk input blocks.
fn usage() -> (f64, i64) {
    let mut raw: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `raw` is a writable rusage structure.
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut raw) };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    (
        seconds(raw.ru_utime) + seconds(raw.ru_stime),
        raw.ru_inblock,
    )
}

fn bump_generation(db: &Connection) -> Result<()> {
    let generation = storage::get(db, "generation")?
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    storage::put(db, "generation", json!(generation + 1))
}

/// The connected vault folder, if one is set.
pub fn vault_root(store: &Store) -> Result<Option<PathBuf>> {
    let vault = store.get("vault")?;
    Ok(vault
        .as_ref()
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from))
}

/// Mark notes as pending so that current answers do not use them. No paths means all notes.
/// This needs only the store, so that file events and source checks can call it at any time.
pub fn invalidate(store: &Store, paths: Option<&[String]>) -> Result<()> {
    store.transaction(|db| {
        match paths {
            None => {
                db.execute("UPDATE notes SET state='pending' WHERE state='ready'", [])?;
            }
            Some(paths) => {
                for path in paths {
                    db.execute("UPDATE notes SET state='pending' WHERE path=?", [path])?;
                }
            }
        }
        bump_generation(db)
    })
}

pub struct Indexer {
    store: Arc<Store>,
    embedder: Arc<dyn Embedder>,
    pub metrics: Map<String, Value>,
    pub errors: Vec<String>,
    pub busy: bool,
}

impl Indexer {
    pub fn new(store: Arc<Store>, embedder: Arc<dyn Embedder>) -> Self {
        let metrics = json!({"body_reads": 0, "files_checked": 0, "seconds": 0, "cpu_seconds": 0});
        let metrics = metrics.as_object().cloned().unwrap_or_default();
        Self {
            store,
            embedder,
            metrics,
            errors: Vec::new(),
            busy: false,
        }
    }

    pub fn root(&self) -> Result<Option<PathBuf>> {
        vault_root(&self.store)
    }

    fn setting_strings(&self, key: &str) -> Result<Vec<String>> {
        let value = self.store.get(key)?.unwrap_or_default();
        Ok(serde_json::from_value(value).unwrap_or_default())
    }

    fn daily_pattern(&self) -> Result<String> {
        let value = self.store.get("daily_pattern")?;
        Ok(value
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or(DAILY_PATTERN)
            .to_string())
    }

    /// Mark notes as pending so that current answers do not use them. No paths means all notes.
    pub fn invalidate(&self, paths: Option<&[String]>) -> Result<()> {
        invalidate(&self.store, paths)
    }

    fn count(&mut self, metric: &str, amount: u64) {
        let current = self
            .metrics
            .get(metric)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.metrics
            .insert(metric.to_string(), json!(current + amount));
    }

    /// Compare file metadata with the index and process the changes. No paths means the vault.
    pub fn reconcile(&mut self, paths: Option<&BTreeSet<String>>, deep: bool) -> Result<()> {
        let Some(root) = self.root()? else {
            return Ok(());
        };
        let start = Instant::now();
        let (cpu, blocks) = usage();
        self.metrics = Map::new();
        for metric in ["body_reads", "embedding_calls", "files_checked"] {
            self.metrics.insert(metric.to_string(), json!(0));
        }
        self.busy = true;
        let result = self.reconcile_changes(&root, paths, deep);
        self.busy = false;
        let (cpu_after, blocks_after) = usage();
        let rounded = |seconds: f64| json!((seconds * 1e4).round() / 1e4);
        self.metrics.insert(
            "seconds".to_string(),
            rounded(start.elapsed().as_secs_f64()),
        );
        self.metrics
            .insert("cpu_seconds".to_string(), rounded(cpu_after - cpu));
        self.metrics.insert(
            "disk_input_blocks".to_string(),
            json!(blocks_after - blocks),
        );
        result
    }

    fn reconcile_changes(
        &mut self,
        root: &Path,
        paths: Option<&BTreeSet<String>>,
        deep: bool,
    ) -> Result<()> {
        let rules = self.setting_strings("excludes")?;
        let (found, errors) = self.metadata(root, paths, &rules);
        self.errors = errors;
        if !self.errors.is_empty() {
            // Incomplete directory enumeration cannot prove that an old file was deleted.
            self.invalidate(None)?;
        }
        self.count("files_checked", found.len() as u64);
        let notes = self.store.rows("SELECT * FROM notes", [])?;
        let by_path: HashMap<&str, &Row> = notes.iter().map(|n| (text(n, "path"), n)).collect();
        let mut identities: HashMap<&str, Vec<&Row>> = HashMap::new();
        for note in &notes {
            identities
                .entry(text(note, "identity"))
                .or_default()
                .push(note);
        }
        let (ready, key) = (self.embedder.ready(), self.embedder.key());
        let mut consumed: HashSet<String> = HashSet::new();
        let mut publication_changed = false;
        for (path, meta) in &found {
            let mut old = by_path.get(path.as_str()).copied();
            if old.is_none() && !meta.identity.is_empty() {
                let matches: Vec<&Row> = identities
                    .get(meta.identity.as_str())
                    .into_iter()
                    .flatten()
                    .filter(|note| {
                        !found.contains_key(text(note, "path"))
                            && !consumed.contains(text(note, "id"))
                            && !root.join(text(note, "path")).exists()
                    })
                    .copied()
                    .collect();
                if matches.len() == 1 {
                    old = Some(matches[0]);
                }
            }
            let note_id = old.map_or_else(
                || uuid::Uuid::new_v4().simple().to_string(),
                |n| text(n, "id").to_string(),
            );
            consumed.insert(note_id.clone());
            let moved = old.is_some_and(|note| text(note, "path") != path);
            let changed = old.is_none_or(|note| {
                text(note, "signature") != meta.signature
                    || text(note, "state") != "ready"
                    || (ready && text(note, "vector_state") != key)
            }) || moved
                || deep
                || paths.is_some();
            if !changed && meta.available {
                continue;
            }
            publication_changed = true;
            self.store.with(|db| {
                db.execute(
                    "INSERT INTO notes(id,path,identity) VALUES(?,?,?) \
                     ON CONFLICT(id) DO UPDATE SET path=excluded.path,\
                     identity=excluded.identity,state='pending'",
                    (&note_id, path, &meta.identity),
                )?;
                Ok(())
            })?;
            let indexed = if meta.available {
                self.index(root, path, &note_id, old, moved)
            } else {
                invalid("Download pending: set the iCloud file to Keep Downloaded.")
            };
            match indexed {
                Ok(()) => {}
                Err(Error::Db(error)) => return Err(Error::Db(error)),
                Err(error) => self.store.with(|db| {
                    db.execute(
                        "UPDATE notes SET state='error',error=? WHERE id=?",
                        (error.to_string(), &note_id),
                    )?;
                    Ok(())
                })?,
            }
        }
        for old in &notes {
            let path = text(old, "path");
            if !self.errors.is_empty()
                || consumed.contains(text(old, "id"))
                || found.contains_key(path)
                || paths.is_some_and(|paths| !paths.contains(path))
            {
                continue;
            }
            // A second existence check after the debounce avoids atomic-save deletion races.
            if root.join(path).exists() && !excluded(path, &rules) {
                continue;
            }
            self.store.transaction(|db| {
                storage::remove_sections(db, text(old, "id"))?;
                db.execute("DELETE FROM notes WHERE id=?", [text(old, "id")])?;
                Ok(())
            })?;
            publication_changed = true;
        }
        self.store.transaction(|db| {
            if publication_changed {
                resolve_links(db)?;
                bump_generation(db)?;
            }
            storage::put(db, "last_scan", json!(now()))
        })
    }

    fn metadata(
        &self,
        root: &Path,
        paths: Option<&BTreeSet<String>>,
        rules: &[String],
    ) -> (BTreeMap<String, Meta>, Vec<String>) {
        let Some(paths) = paths else {
            return scan(root, rules);
        };
        let (mut found, mut errors) = (BTreeMap::new(), Vec::new());
        if !root.is_dir() {
            return (found, vec!["The vault could not be accessed.".to_string()]);
        }
        for path in paths.iter().filter(|path| !excluded(path, rules)) {
            let file = match safe_path(root, path) {
                Ok(file) => file,
                Err(error) => {
                    errors.push(error.to_string());
                    continue;
                }
            };
            match file_meta(&file) {
                Ok(Some(meta)) => {
                    found.insert(path.clone(), meta);
                }
                Ok(None) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let name = file.file_name().unwrap_or_default().to_string_lossy();
                    if file.with_file_name(format!(".{name}.icloud")).exists() {
                        let meta = Meta {
                            signature: "icloud".to_string(),
                            identity: String::new(),
                            available: false,
                        };
                        found.insert(path.clone(), meta);
                    }
                }
                Err(error) => errors.push(error.to_string()),
            }
        }
        (found, errors)
    }

    fn index(
        &mut self,
        root: &Path,
        path: &str,
        note_id: &str,
        old: Option<&Row>,
        moved: bool,
    ) -> Result<()> {
        let (source, signature) = read_stable(root, path)?;
        self.count("body_reads", 1);
        let source_hash = digest(&source);
        let (ready, key) = (self.embedder.ready(), self.embedder.key());
        if let Some(old) = old.filter(|old| text(old, "hash") == source_hash && !moved) {
            if ready && text(old, "vector_state") != key {
                self.retry_vectors(root, path, note_id, old, &source)?;
            }
            return self.store.with(|db| {
                db.execute(
                    "UPDATE notes SET signature=?,state='ready',\
                     error=CASE WHEN vector_state='pending' THEN error ELSE NULL END WHERE id=?",
                    (&signature, note_id),
                )?;
                Ok(())
            });
        }
        let mut parsed = parse_markdown(&source, path, &self.daily_pattern()?)?;
        let revision = old.and_then(|old| old["revision"].as_i64()).unwrap_or(0) + 1;
        let (mut vectors, mut vector_error) = (HashMap::new(), None);
        if ready {
            match self.vectors(&mut parsed) {
                Ok(found) => vectors = found,
                Err(Error::Db(error)) => return Err(Error::Db(error)),
                Err(_) => vector_error = Some("Semantic indexing pending: the model call failed."),
            }
        }
        // Re-read only this changed source, after any slow embedding work, before publishing.
        let (latest, latest_signature) = read_stable(root, path)?;
        self.count("body_reads", 1);
        if digest(&latest) != source_hash {
            return invalid(
                "The note changed during processing. Its latest version will be indexed again.",
            );
        }
        let vector_state = if ready && vector_error.is_none() {
            key.as_str()
        } else {
            "pending"
        };
        self.store.transaction(|db| {
            let preserved = unchanged_reviews(db, note_id, &parsed, old)?;
            storage::remove_sections(db, note_id)?;
            for section in &parsed.sections {
                db.execute(
                    "INSERT INTO sections(note_id,revision,heading,start,end,text,hash,tags,\
                     domains,embedding_key) VALUES(?,?,?,?,?,?,?,?,?,?)",
                    (
                        note_id,
                        revision,
                        &section.heading,
                        section.start as i64,
                        section.end as i64,
                        &section.text,
                        &section.hash,
                        dumps(&json!(section.tags)),
                        dumps(&json!(section.domains)),
                        &section.embedding_key,
                    ),
                )?;
                let section_id = db.last_insert_rowid();
                let reviews = preserved.get(&(section.heading.as_str(), section.hash.as_str()));
                for candidate in reviews.into_iter().flatten() {
                    db.execute(
                        "INSERT INTO candidates(id,section_id,revision,kind,topic,quote,\
                         event_date,activity_state,relation,status) \
                         SELECT id,?,?,kind,topic,quote,event_date,activity_state,relation,status \
                         FROM temp.kept_candidates WHERE id=?",
                        (section_id, revision, candidate),
                    )?;
                }
                let mut searchable = vec![parsed.title.as_str()];
                searchable.extend(parsed.aliases.iter().map(String::as_str));
                searchable.push(&section.heading);
                searchable.extend(section.tags.iter().map(String::as_str));
                searchable.push(&section.text);
                db.execute(
                    "INSERT INTO words(rowid,tokens) VALUES(?,?)",
                    (section_id, search_tokens(&searchable.join(" "))),
                )?;
                let vector = section
                    .embedding_key
                    .as_ref()
                    .and_then(|key| vectors.get(key));
                if let Some(vector) = vector {
                    db.execute(
                        "INSERT INTO vectors(rowid,embedding) VALUES(?,?)",
                        (section_id, vector),
                    )?;
                }
                for link in &section.links {
                    db.execute(
                        "INSERT INTO links(section_id,raw,target,fragment,kind,line) \
                         VALUES(?,?,?,?,?,?)",
                        (
                            section_id,
                            &link.raw,
                            &link.target,
                            &link.fragment,
                            link.kind,
                            link.line as i64,
                        ),
                    )?;
                }
            }
            db.execute_batch("DROP TABLE IF EXISTS temp.kept_candidates")?;
            db.execute(
                "UPDATE notes SET signature=?,hash=?,revision=?,state='ready',error=?,title=?,\
                 aliases=?,metadata=?,record_date=?,date_source=?,indexed_at=?,vector_state=? \
                 WHERE id=?",
                (
                    &latest_signature,
                    &source_hash,
                    revision,
                    vector_error,
                    &parsed.title,
                    dumps(&json!(parsed.aliases)),
                    dumps(&Value::Object(parsed.metadata.clone())),
                    &parsed.record_date,
                    parsed.date_source,
                    now(),
                    vector_state,
                    note_id,
                ),
            )?;
            retry_state(db, note_id, vector_error.is_some())
        })
    }
}

/// Reviewed candidates whose passage (heading and text) is unchanged and unique in the note.
/// The candidates are copied to a temporary table, because their passages are deleted next.
fn unchanged_reviews<'a>(
    db: &Connection,
    note_id: &str,
    parsed: &'a Parsed,
    old: Option<&Row>,
) -> Result<HashMap<(&'a str, &'a str), Vec<i64>>> {
    let mut result = HashMap::new();
    db.execute_batch(
        "DROP TABLE IF EXISTS temp.kept_candidates; \
         CREATE TEMP TABLE kept_candidates AS SELECT * FROM candidates WHERE 0",
    )?;
    let Some(old) = old else { return Ok(result) };
    if text(old, "title") != parsed.title
        || old.get("record_date").and_then(Value::as_str) != parsed.record_date.as_deref()
    {
        return Ok(result);
    }
    let existing = rows(
        db,
        "SELECT id,heading,hash FROM sections WHERE note_id=?",
        [note_id],
    )?;
    for section in &parsed.sections {
        let key = (section.heading.as_str(), section.hash.as_str());
        let matches: Vec<&Row> = existing
            .iter()
            .filter(|s| (text(s, "heading"), text(s, "hash")) == key)
            .collect();
        let new_matches = parsed
            .sections
            .iter()
            .filter(|s| (s.heading.as_str(), s.hash.as_str()) == key)
            .count();
        if matches.len() == 1 && new_matches == 1 {
            let id = matches[0]["id"].as_i64();
            db.execute(
                "INSERT INTO kept_candidates SELECT * FROM candidates WHERE section_id=?",
                [id],
            )?;
            let kept = rows(db, "SELECT id FROM candidates WHERE section_id=?", [id])?;
            result.insert(
                key,
                kept.iter().filter_map(|row| row["id"].as_i64()).collect(),
            );
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests;
mod vectors;

use vectors::retry_state;
