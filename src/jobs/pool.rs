//! A fixed set of question worker threads with completion signals.

use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex};

pub type Task = Box<dyn FnOnce() + Send>;

/// Set when a task has finished or was dropped at shutdown.
#[derive(Default)]
pub struct Done {
    finished: Mutex<bool>,
    signal: Condvar,
}

impl Done {
    pub fn finish(&self) {
        *self.finished.lock() = true;
        self.signal.notify_all();
    }

    pub fn is_done(&self) -> bool {
        *self.finished.lock()
    }

    pub fn wait(&self) {
        let mut finished = self.finished.lock();
        while !*finished {
            self.signal.wait(&mut finished);
        }
    }
}

#[derive(Default)]
struct PoolState {
    tasks: VecDeque<(Task, Arc<Done>)>,
    stopping: bool,
}

/// Two worker threads, as Python's `ThreadPoolExecutor(max_workers=2)`.
pub struct Pool {
    state: Arc<(Mutex<PoolState>, Condvar)>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Pool {
    pub fn new(size: usize) -> Self {
        let state: Arc<(Mutex<PoolState>, Condvar)> = Arc::default();
        let workers = (0..size)
            .map(|_| {
                let state = state.clone();
                std::thread::Builder::new()
                    .name("obsi-question".into())
                    .spawn(move || {
                        loop {
                            let (task, done) = {
                                let mut queue = state.0.lock();
                                loop {
                                    if let Some(next) = queue.tasks.pop_front() {
                                        break next;
                                    }
                                    if queue.stopping {
                                        return;
                                    }
                                    state.1.wait(&mut queue);
                                }
                            };
                            task();
                            done.finish();
                        }
                    })
                    .expect("start a question worker")
            })
            .collect();
        Self {
            state,
            workers: Mutex::new(workers),
        }
    }

    pub fn submit(&self, task: Task) -> Arc<Done> {
        let done = Arc::new(Done::default());
        let mut queue = self.state.0.lock();
        if queue.stopping {
            done.finish();
        } else {
            queue.tasks.push_back((task, done.clone()));
            self.state.1.notify_one();
        }
        done
    }

    /// Drop queued tasks and wait for running ones.
    pub fn shutdown(&self) {
        {
            let mut queue = self.state.0.lock();
            queue.stopping = true;
            for (_, done) in queue.tasks.drain(..) {
                done.finish();
            }
            self.state.1.notify_all();
        }
        for worker in self.workers.lock().drain(..) {
            let _ = worker.join();
        }
    }
}
