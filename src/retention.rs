//! Opt-in history retention; note indexes and downloaded models are preserved.
//! Python reference: `app/retention.py`.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::dates::days_ago;
use crate::error::{Error, Result, invalid};
use crate::service::Service;

const RETENTION_DAYS: [i64; 4] = [0, 30, 90, 365];

#[derive(Default)]
pub struct Retention {
    last_cleanup: Option<Instant>,
    model_bytes: u64,
    model_checked_at: Option<Instant>,
    storage_warning: Option<String>,
}

fn file_bytes(path: &Path) -> u64 {
    path.metadata().map_or(0, |meta| meta.len())
}

/// The size of the regular files under `root`, without following symbolic links.
fn folder_bytes(root: &Path) -> u64 {
    let Ok(meta) = root.symlink_metadata() else {
        return 0;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return 0;
    }
    let mut size = 0;
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if kind.is_file() {
                size += entry.metadata().map_or(0, |meta| meta.len());
            }
        }
    }
    size
}

fn count(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}

impl Service {
    fn retention_days(&self) -> Result<i64> {
        Ok(self
            .store
            .get("history_retention_days")?
            .and_then(|value| value.as_i64())
            .unwrap_or(0))
    }

    pub fn history(&self) -> Result<Value> {
        let counts = self.store.rows(
            "SELECT count(*) runs, \
             count(DISTINCT COALESCE(json_extract(payload, '$.conversation_id'), id)) \
             conversations FROM runs",
            [],
        )?;
        let jobs = self
            .store
            .rows("SELECT count(*) jobs FROM query_jobs", [])?;
        Ok(json!({
            "retention_days": self.retention_days()?,
            "runs": counts[0]["runs"],
            "conversations": counts[0]["conversations"],
            "jobs": jobs[0]["jobs"],
            "storage_warning": self.retention.lock().storage_warning,
        }))
    }

    pub fn usage(&self) -> Result<Value> {
        let models_bytes = {
            let mut retention = self.retention.lock();
            let stale = retention
                .model_checked_at
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(300));
            if stale {
                retention.model_bytes = folder_bytes(&self.config.data_dir.join("models"));
                retention.model_checked_at = Some(Instant::now());
            }
            retention.model_bytes
        };
        let database = self.config.data_dir.join("index.sqlite3");
        let pages = {
            let _db = self.store.lock();
            let size = self.store.rows("PRAGMA page_size", [])?[0]["page_size"].clone();
            let free = self.store.rows("PRAGMA freelist_count", [])?[0]["freelist_count"].clone();
            count(&size) * count(&free)
        };
        Ok(json!({
            "database_bytes": file_bytes(&database),
            "wal_bytes": file_bytes(&self.config.data_dir.join("index.sqlite3-wal")),
            "models_bytes": models_bytes,
            "reclaimable_bytes": pages,
        }))
    }

    pub fn configure_retention(&self, days: i64) -> Result<Value> {
        if !RETENTION_DAYS.contains(&days) {
            return invalid("Choose Keep all, 30, 90, or 365 days.");
        }
        let deleted = {
            let _operation = self.operation.lock();
            self.store.put("history_retention_days", json!(days))?;
            self.retention.lock().last_cleanup = None;
            self.cleanup_if_due()
        };
        let deleted =
            deleted.unwrap_or(json!({"deleted_runs": 0, "deleted_jobs": 0, "reclaimed_bytes": 0}));
        Ok(json!({
            "saved": true,
            "retention_days": days,
            "deleted_runs": deleted["deleted_runs"],
            "deleted_jobs": deleted["deleted_jobs"],
            "reclaimed_bytes": deleted["reclaimed_bytes"],
            "storage_warning": self.retention.lock().storage_warning,
        }))
    }

    /// Clean up once a day when retention is on. A database error becomes a status warning.
    pub fn cleanup_if_due(&self) -> Option<Value> {
        let _operation = self.operation.lock();
        let days = self.retention_days().unwrap_or(0);
        {
            let mut retention = self.retention.lock();
            let recent = retention
                .last_cleanup
                .is_some_and(|at| at.elapsed() < Duration::from_secs(86_400));
            if days == 0 || recent {
                return None;
            }
            retention.last_cleanup = Some(Instant::now());
        }
        match self.cleanup(days) {
            Ok(result) => Some(result),
            Err(Error::Db(_)) => {
                self.retention.lock().storage_warning = Some(
                    "Automatic history cleanup could not finish. \
                     Check available storage and try manual cleanup."
                        .into(),
                );
                None
            }
            Err(_) => None,
        }
    }

    pub fn cleanup(&self, days: i64) -> Result<Value> {
        if days == 0 || !RETENTION_DAYS.contains(&days) {
            return invalid("Choose 30, 90, or 365 days for history cleanup.");
        }
        let cutoff = days_ago(days as u64);
        let _operation = self.operation.lock();
        let before = self.usage()?;
        let (deleted_jobs, deleted_runs) = self.store.transaction(|db| {
            // A recent job can retain older turns in its copied conversation context.
            // Removing its row also makes late workers fail their publication guard.
            let jobs = db.execute(
                "DELETE FROM query_jobs WHERE created_at < ?1 OR \
                 json_extract(payload, '$.run_id') IN (SELECT id FROM runs WHERE created_at < ?1) OR \
                 (json_array_length(payload, '$.conversation') > 0 AND \
                 json_extract(payload, '$.request.conversation_id') IN \
                 (SELECT COALESCE(json_extract(payload, '$.conversation_id'), id) \
                 FROM runs WHERE created_at < ?1))",
                [&cutoff],
            )?;
            let runs = db.execute("DELETE FROM runs WHERE created_at < ?", [&cutoff])?;
            Ok((jobs, runs))
        })?;
        let warned = self.retention.lock().storage_warning.is_some();
        if deleted_runs > 0 || deleted_jobs > 0 || count(&before["reclaimable_bytes"]) > 0 || warned
        {
            let warning = match self.store.compact() {
                Ok(()) => None,
                Err(_) => Some(
                    "History was deleted, but storage could not be compacted. \
                     Free disk space and try cleanup again."
                        .to_string(),
                ),
            };
            self.retention.lock().storage_warning = warning;
        }
        let after = self.usage()?;
        let bytes = |usage: &Value| count(&usage["database_bytes"]) + count(&usage["wal_bytes"]);
        Ok(json!({
            "deleted_runs": deleted_runs,
            "deleted_jobs": deleted_jobs,
            "reclaimed_bytes": (bytes(&before) - bytes(&after)).max(0),
            "storage_warning": self.retention.lock().storage_warning,
        }))
    }
}
