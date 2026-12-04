//! Native file notifications (FSEvents on macOS, inotify on Linux) feed the debounced queue.
//! Python reference: `Events` and `observer_for` in `app/service.py`.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use super::Service;
use crate::files::excluded;
use crate::indexer::invalidate;

#[cfg(test)]
mod tests;

pub struct Watch {
    _watcher: RecommendedWatcher,
    /// Set when the notification stream reports an error; the queue then rescans and rewatches.
    failed: Arc<AtomicBool>,
}

const STOPPED: &str = "File watching stopped. File metadata will be checked again.";

impl Service {
    /// Watch the connected vault, replacing any earlier watch.
    pub fn watch(self: &Arc<Self>) {
        self.unwatch();
        let Ok(Some(root)) = self.root() else { return };
        if !root.is_dir() {
            return;
        }
        let failed = Arc::new(AtomicBool::new(false));
        let (service, flag, base) = (Arc::downgrade(self), failed.clone(), root.clone());
        let handler = move |event: notify::Result<Event>| {
            if let Some(service) = service.upgrade() {
                service.notice(&base, event, &flag);
            }
        };
        let Ok(mut watcher) = notify::recommended_watcher(handler) else {
            return;
        };
        if watcher.watch(&root, RecursiveMode::Recursive).is_ok() {
            *self.watch.lock() = Some(Watch {
                _watcher: watcher,
                failed,
            });
        }
    }

    /// Stop watching. The watcher is dropped outside the lock, after its callback has returned.
    pub fn unwatch(&self) {
        let old = self.watch.lock().take();
        drop(old);
    }

    pub fn watching(&self) -> bool {
        self.watch
            .lock()
            .as_ref()
            .is_some_and(|watch| !watch.failed.load(Ordering::SeqCst))
    }

    /// After a notification error: report it, check all metadata again and watch again.
    pub(super) fn recover_watch(self: &Arc<Self>) {
        let failed = self
            .watch
            .lock()
            .as_ref()
            .is_some_and(|watch| watch.failed.load(Ordering::SeqCst));
        if failed {
            self.activity.lock().error = Some(STOPPED.into());
            self.request_scan(false, 0.0);
            self.watch();
        }
    }

    fn notice(&self, root: &Path, event: notify::Result<Event>, failed: &AtomicBool) {
        let event = match event {
            Ok(event) => event,
            Err(_) => {
                failed.store(true, Ordering::SeqCst);
                self.wake.notify_all();
                return;
            }
        };
        let debounce = self.tuning.lock().debounce;
        if event.need_rescan() {
            // FSEvents MustScanSubDirs / UserDropped / KernelDropped, or an inotify overflow.
            let _ = invalidate(&self.store, None);
            self.request_scan(true, debounce);
        }
        let changed = match event.kind {
            EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_) | EventKind::Any => {
                true
            }
            EventKind::Access(_) | EventKind::Other => false,
        };
        if !changed {
            return;
        }
        let rules: Vec<String> = self
            .store
            .get("excludes")
            .ok()
            .flatten()
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default();
        let mut paths = Vec::new();
        for path in &event.paths {
            let folder = path.is_dir()
                || matches!(
                    event.kind,
                    EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
                );
            if folder {
                // A changed folder listing is enough for its files; other folder changes rescan.
                let listing = matches!(event.kind, EventKind::Modify(kind) if !matches!(kind, ModifyKind::Name(_)));
                if !listing {
                    self.request_scan(false, debounce);
                }
                continue;
            }
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let relative = relative.to_string_lossy().to_string();
            if relative.to_lowercase().ends_with(".md") && !excluded(&relative, &rules) {
                paths.push(relative);
            }
        }
        if paths.is_empty() {
            return;
        }
        let _ = invalidate(&self.store, Some(&paths));
        let due = Instant::now() + Duration::from_secs_f64(debounce);
        let mut queue = self.queue.lock();
        for path in paths {
            queue.pending.insert(path, due);
        }
        self.wake.notify_all();
    }
}
