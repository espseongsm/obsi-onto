//! A single background queue: debounced changes, idle reconciliation and recovery.
//! Python reference: `app/service.py`. File notifications are in `service/watch.rs`.

#[cfg(test)]
mod tests;
mod watch;

use std::collections::{BTreeSet, HashMap};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex, ReentrantMutex};
use serde_json::{Map, Value, json};

use crate::config::{Config, resolve};
use crate::dates::unix_seconds;
use crate::embedding::Embedder;
use crate::endpoint::transmission_status;
use crate::error::{Result, invalid};
use crate::generator::Generator;
use crate::indexer::{DAILY_PATTERN, Indexer, invalidate, vault_root};
use crate::jobs::Jobs;
use crate::ontology::Ontology;
use crate::retention::Retention;
use crate::search::{Search, python_name};
use crate::storage::Store;

pub struct Tuning {
    pub debounce: f64,
    pub reconcile_seconds: f64,
}

#[derive(Default)]
struct Queue {
    pending: HashMap<String, Instant>,
    scan_due: Option<Instant>,
    deep: bool,
    prepare_model: bool,
    stopping: bool,
}

/// What the status shows about the background work.
#[derive(Default)]
struct Activity {
    task: Option<String>,
    error: Option<String>,
    metrics: Map<String, Value>,
    scan_errors: Vec<String>,
}

pub struct Service {
    pub config: Config,
    pub tuning: Mutex<Tuning>,
    pub store: Arc<Store>,
    pub embedder: Arc<dyn Embedder>,
    pub generator: Generator,
    indexer: Mutex<Indexer>,
    pub ontology: Arc<Mutex<Ontology>>,
    pub search: Search,
    /// Serializes publication: indexing, reviews, deletion and the locked steps of questions.
    pub operation: ReentrantMutex<()>,
    queue: Mutex<Queue>,
    wake: Condvar,
    activity: Mutex<Activity>,
    pub jobs: Jobs,
    pub suggesting: AtomicBool,
    pub retention: Mutex<Retention>,
    last_reconcile: Mutex<Instant>,
    worker: Mutex<Option<JoinHandle<()>>>,
    watch: Mutex<Option<watch::Watch>>,
}

fn number(store: &Store, key: &str, default: f64) -> Result<f64> {
    Ok(store
        .get(key)?
        .and_then(|value| value.as_f64())
        .unwrap_or(default))
}

/// `~` and `~/...` expanded, as Python `Path.expanduser`.
fn expand_user(path: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    match path {
        "~" => PathBuf::from(home),
        _ => match path.strip_prefix("~/") {
            Some(rest) => Path::new(&home).join(rest),
            None => PathBuf::from(path),
        },
    }
}

impl Service {
    pub fn new(config: Config, embedder: Arc<dyn Embedder>) -> Result<Arc<Self>> {
        config.validate_storage(None)?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.data_dir)?;
        let store = Arc::new(Store::open(
            &config.data_dir.join("index.sqlite3"),
            config.embedding_dim,
        )?);
        if store.get("index_format")? != Some(json!(1)) {
            store.transaction(|db| {
                Ok(db.execute_batch("UPDATE notes SET hash=NULL,state='pending'")?)
            })?;
            store.put("index_format", json!(1))?;
        }
        let api_key = std::env::var("OBSI_LLM_API_KEY").unwrap_or_default();
        let ontology = Arc::new(Mutex::new(Ontology::new()));
        let tuning = Tuning {
            debounce: number(&store, "debounce", config.debounce)?,
            reconcile_seconds: number(&store, "reconcile_seconds", config.reconcile_seconds)?,
        };
        Ok(Arc::new(Self {
            generator: Generator::new(&config, &api_key),
            indexer: Mutex::new(Indexer::new(store.clone(), embedder.clone())),
            search: Search {
                store: store.clone(),
                embedder: embedder.clone(),
                ontology: ontology.clone(),
            },
            jobs: Jobs::new(&store)?,
            config,
            tuning: Mutex::new(tuning),
            store,
            embedder,
            ontology,
            operation: ReentrantMutex::new(()),
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            activity: Mutex::new(Activity::default()),
            suggesting: AtomicBool::new(false),
            retention: Mutex::new(Retention::default()),
            last_reconcile: Mutex::new(Instant::now()),
            worker: Mutex::new(None),
            watch: Mutex::new(None),
        }))
    }

    pub fn root(&self) -> Result<Option<PathBuf>> {
        vault_root(&self.store)
    }

    pub fn start(self: &Arc<Self>) -> Result<()> {
        self.cleanup_if_due();
        if self.root()?.is_some() {
            let cached = self.store.get("suggestions")?.unwrap_or(json!({}));
            let state = cached.get("state").and_then(Value::as_str);
            if matches!(state, None | Some("generating"))
                || (cached.get("model_enabled") == Some(&json!(false))
                    && self.suggestions_model_enabled())
            {
                self.reset_suggestions()?;
            }
            self.watch();
            self.request_scan(false, 0.0);
        }
        let service = self.clone();
        let handle = std::thread::Builder::new()
            .name("obsi-indexer".into())
            .spawn(move || service.run())?;
        *self.worker.lock() = Some(handle);
        Ok(())
    }

    /// Connect a vault folder, or change its exclusions and daily-note rule.
    pub fn register(
        self: &Arc<Self>,
        path: &str,
        excludes: &[String],
        daily_pattern: &str,
    ) -> Result<()> {
        let root = resolve(&expand_user(path));
        if !root.is_dir() {
            return invalid("Enter the path to an existing vault folder.");
        }
        self.config.validate_storage(Some(&root))?;
        if self.root()?.is_some_and(|current| current != root) {
            return invalid("Delete the current local index before connecting a different vault.");
        }
        if excludes
            .iter()
            .any(|rule| rule.starts_with('/') || rule.split('/').any(|part| part == ".."))
        {
            return invalid("Excluded paths must be relative paths or patterns inside the vault.");
        }
        let _operation = self.operation.lock();
        let previous_pattern = self
            .store
            .get("daily_pattern")?
            .unwrap_or(json!(DAILY_PATTERN));
        let previous_rules: BTreeSet<String> = self
            .store
            .get("excludes")?
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let root_text = root.to_string_lossy().to_string();
        let changed = self.store.get("vault")? != Some(json!(root_text))
            || previous_rules != excludes.iter().cloned().collect()
            || previous_pattern != json!(daily_pattern);
        if previous_pattern != json!(daily_pattern) {
            self.store.transaction(|db| {
                Ok(db.execute_batch("UPDATE notes SET hash=NULL,state='pending'")?)
            })?;
        }
        self.store.put("vault", json!(root_text))?;
        self.store.put("excludes", json!(excludes))?;
        self.store.put("daily_pattern", json!(daily_pattern))?;
        if changed
            || self
                .store
                .get("suggestions")?
                .is_none_or(|value| value.as_object().is_none_or(Map::is_empty))
        {
            self.reset_suggestions()?;
        }
        if changed {
            self.invalidate_jobs()?;
        }
        invalidate(&self.store, None)?;
        self.watch();
        self.request_scan(false, 0.0);
        Ok(())
    }

    pub fn request_scan(&self, deep: bool, delay: f64) {
        let mut queue = self.queue.lock();
        queue.scan_due = Some(Instant::now() + Duration::from_secs_f64(delay));
        queue.deep = queue.deep || deep;
        self.wake.notify_all();
    }

    pub fn request_model(&self) {
        self.queue.lock().prepare_model = true;
        self.wake.notify_all();
    }

    pub fn tune(&self, debounce: f64, reconcile_seconds: f64) -> Result<()> {
        *self.tuning.lock() = Tuning {
            debounce,
            reconcile_seconds,
        };
        self.store.put("debounce", json!(debounce))?;
        self.store
            .put("reconcile_seconds", json!(reconcile_seconds))?;
        self.wake.notify_all();
        Ok(())
    }

    fn run(self: Arc<Self>) {
        let mut last_wall = unix_seconds();
        loop {
            self.cleanup_if_due();
            self.recover_watch();
            let reconcile_seconds = self.tuning.lock().reconcile_seconds;
            let (due, full, prepare) = {
                let mut queue = self.queue.lock();
                if queue.stopping {
                    return;
                }
                let current = Instant::now();
                let wall = unix_seconds();
                if wall - last_wall > 60.0 {
                    // Sleep or a long suspension: check metadata after resuming.
                    queue.scan_due = Some(current);
                }
                last_wall = wall;
                let since = current - *self.last_reconcile.lock();
                let periodic = since.as_secs_f64() >= reconcile_seconds;
                let due: BTreeSet<String> = queue
                    .pending
                    .iter()
                    .filter(|(_, when)| **when <= current)
                    .map(|(path, _)| path.clone())
                    .collect();
                let full = periodic || queue.scan_due.is_some_and(|at| at <= current);
                if due.is_empty() && !full && !queue.prepare_model {
                    let mut wait = Duration::from_secs(30).min(Duration::from_secs_f64(
                        (reconcile_seconds - since.as_secs_f64()).max(0.01),
                    ));
                    let soonest = queue
                        .pending
                        .values()
                        .min()
                        .copied()
                        .into_iter()
                        .chain(queue.scan_due);
                    for at in soonest {
                        wait = wait.min(
                            at.saturating_duration_since(current)
                                .max(Duration::from_millis(10)),
                        );
                    }
                    self.wake.wait_for(&mut queue, wait);
                    continue;
                }
                (due, full, queue.prepare_model)
            };
            self.work(due, full, prepare);
        }
    }

    /// One publication step. Question and suggestion model waits use separate workers.
    fn work(self: &Arc<Self>, due: BTreeSet<String>, mut full: bool, prepare: bool) {
        let _operation = self.operation.lock();
        let deep = {
            let mut queue = self.queue.lock();
            if queue.stopping {
                return;
            }
            let deep = full && queue.deep;
            if full {
                queue.scan_due = None;
                queue.deep = false;
            }
            for path in &due {
                queue.pending.remove(path);
            }
            queue.prepare_model = false;
            deep
        };
        self.activity.lock().error = None;
        let mut step = || -> Result<()> {
            if prepare {
                self.activity.lock().task = Some("Preparing local model".into());
                self.embedder.prepare()?;
                full = true;
            }
            let task = if deep {
                "Deep scan in progress"
            } else {
                "Updating index"
            };
            self.activity.lock().task = Some(task.into());
            let mut indexer = self.indexer.lock();
            let outcome = indexer.reconcile(if full { None } else { Some(&due) }, deep);
            {
                let mut activity = self.activity.lock();
                activity.metrics = indexer.metrics.clone();
                activity.scan_errors = indexer.errors.clone();
            }
            drop(indexer);
            outcome?;
            {
                let _db = self.store.lock();
                self.ontology.lock().refresh(&self.store)?;
            }
            let suggestions = self.store.get("suggestions")?.unwrap_or_default();
            if full
                && suggestions["state"] == "pending"
                && !self.suggesting.swap(true, Ordering::SeqCst)
            {
                let service = self.clone();
                self.jobs.spawn(move || {
                    let _ = service.refresh_suggestions();
                    service.suggesting.store(false, Ordering::SeqCst);
                });
            }
            if full {
                *self.last_reconcile.lock() = Instant::now();
            }
            let retry = self.store.rows(
                "SELECT path,vector_retry_at FROM notes WHERE state!='ready' OR (? AND vector_state!=?)",
                (self.embedder.ready(), self.embedder.key()),
            )?;
            let mut queue = self.queue.lock();
            for row in retry {
                let retry_at = row["vector_retry_at"].as_f64().unwrap_or(0.0);
                let wait = (retry_at - unix_seconds()).max(30.0);
                let path = row["path"].as_str().unwrap_or("").to_string();
                queue
                    .pending
                    .entry(path)
                    .or_insert(Instant::now() + Duration::from_secs_f64(wait));
            }
            Ok(())
        };
        let result = step();
        let mut activity = self.activity.lock();
        if let Err(error) = result {
            activity.error = Some(format!("{}: {error}", python_name(&error)));
        }
        activity.task = None;
    }

    /// Index now on this thread, as the Python tests call `indexer.reconcile()`.
    #[cfg(test)]
    pub fn reconcile(&self, paths: Option<&BTreeSet<String>>) -> Result<()> {
        let _operation = self.operation.lock();
        self.indexer.lock().reconcile(paths, false)?;
        let _db = self.store.lock();
        self.ontology.lock().refresh(&self.store)
    }

    pub fn status(&self) -> Result<Value> {
        let notes = self.store.rows(
            "SELECT path,state,error,revision,indexed_at,vector_state FROM notes ORDER BY path",
            [],
        )?;
        let quality = self.store.rows(
            "SELECT l.raw,l.status,l.line,n.path FROM links l JOIN sections s ON s.id=l.section_id \
             JOIN notes n ON n.id=s.note_id \
             WHERE l.status NOT IN ('resolved','external_unverified') LIMIT 100",
            [],
        )?;
        let count = |sql: &str| -> Result<Value> { Ok(self.store.rows(sql, [])?[0]["n"].clone()) };
        let daily = self
            .store
            .get("daily_pattern")?
            .unwrap_or(json!(DAILY_PATTERN));
        let tuning = self.tuning.lock();
        let (debounce, reconcile_seconds) = (tuning.debounce, tuning.reconcile_seconds);
        drop(tuning);
        let validation = self.ontology.lock().validation.clone();
        let activity = self.activity.lock();
        let (task, error) = (activity.task.clone(), activity.error.clone());
        let (scan_errors, metrics) = (activity.scan_errors.clone(), activity.metrics.clone());
        drop(activity);
        let generation_enabled = self.generator.enabled();
        let ready = notes.iter().filter(|note| note["state"] == "ready").count();
        let counts = json!({
            "notes": notes.len(),
            "ready": ready,
            "sections": count("SELECT count(*) n FROM sections")?,
            "links": count("SELECT count(*) n FROM links WHERE status='resolved'")?,
        });
        Ok(json!({
            "vault": self.root()?.map(|root| root.to_string_lossy().to_string()),
            "excludes": self.store.get("excludes")?.unwrap_or(json!([])),
            "daily_filename_dates": daily.as_str().is_some_and(|pattern| !pattern.is_empty()),
            "suggestions": self.store.get("suggestions")?.unwrap_or(json!({"state": "pending", "items": []})),
            "notes": notes,
            "quality": quality,
            "counts": counts,
            "task": task,
            "error": error,
            "scan_errors": scan_errors,
            "last_scan": self.store.get("last_scan")?,
            "metrics": metrics,
            "debounce": debounce,
            "reconcile_seconds": reconcile_seconds,
            "embedding_ready": self.embedder.ready(),
            "embedding_model": self.config.embedding_model,
            "embedding_external": self.config.embedding_provider == "external",
            "generation_enabled": generation_enabled,
            "generation_reason": self.generator.unavailable_reason(),
            "generation_model": self.config.generation_model,
            "generation_external": self.config.external_generation,
            "suggestions_external": self.config.external_suggestions,
            "watching": self.watching(),
            "data_dir": self.config.data_dir.to_string_lossy(),
            "history": self.history()?,
            "storage_usage": self.usage()?,
            "transmission": transmission_status(&self.config, generation_enabled),
            "validation": validation,
        }))
    }

    /// Delete the local index and history; the vault files stay.
    pub fn clear(&self) -> Result<()> {
        let _operation = self.operation.lock();
        self.invalidate_jobs()?;
        self.unwatch();
        {
            let mut queue = self.queue.lock();
            queue.pending.clear();
            queue.scan_due = None;
            queue.deep = false;
        }
        self.store.erase()?;
        self.store
            .put("vault_epoch", json!(crate::jobs::store::new_id()))?;
        {
            let _db = self.store.lock();
            let mut ontology = self.ontology.lock();
            ontology.version = -1;
            ontology.refresh(&self.store)?;
        }
        self.activity.lock().scan_errors.clear();
        Ok(())
    }

    pub fn close(&self) {
        self.unwatch();
        self.queue.lock().stopping = true;
        self.wake.notify_all();
        if let Some(handle) = self.worker.lock().take() {
            let _ = handle.join();
        }
        self.close_jobs();
    }
}
