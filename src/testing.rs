//! Shared test support: a vault with a service, and a fake local LLM server.
//! Python reference: `tests/conftest.py`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::config::Config;
use crate::search::tests::FakeEmbedder;
use crate::service::Service;

/// A temporary vault, connected to a service with deterministic test vectors.
pub struct Fixture {
    _folder: tempfile::TempDir,
    pub root: PathBuf,
    pub service: Arc<Service>,
}

pub fn config(data_dir: PathBuf, llm: Option<&str>) -> Config {
    Config {
        data_dir,
        debounce: 0.1,
        embedding_provider: "local".into(),
        embedding_url: String::new(),
        external_embedding: false,
        generation_url: llm.unwrap_or("").into(),
        generation_model: if llm.is_some() {
            "test-model".into()
        } else {
            String::new()
        },
        external_generation: false,
        external_suggestions: false,
        ..Config::from_env().unwrap()
    }
}

impl Fixture {
    pub fn new() -> Self {
        Self::with_llm(None)
    }

    /// A service whose generation model is the fake LLM at `llm`.
    pub fn with_llm(llm: Option<&str>) -> Self {
        let folder = tempfile::tempdir().unwrap();
        let base = folder.path().canonicalize().unwrap();
        let root = base.join("vault");
        std::fs::create_dir(&root).unwrap();
        let service = Service::new(config(base.join("data"), llm), Arc::new(FakeEmbedder)).unwrap();
        service
            .store
            .put("vault", json!(root.to_string_lossy()))
            .unwrap();
        service.store.put("excludes", json!(["Private"])).unwrap();
        Self {
            _folder: folder,
            root,
            service,
        }
    }

    pub fn write(&self, path: &str, text: &str) -> PathBuf {
        let file = self.root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, text).unwrap();
        file
    }

    pub fn reconcile(&self) {
        self.service.reconcile(None).unwrap();
    }

    pub fn rows(&self, sql: &str) -> Vec<serde_json::Map<String, Value>> {
        self.service.store.rows(sql, []).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.service.close();
    }
}

/// What the fake LLM answers.
pub enum Answer {
    /// This text as the message content (streamed in one event when the request streams).
    Content(String),
    /// An HTTP error status.
    Status(u16),
    /// Stream these content parts, 300 ms apart.
    Parts(Vec<String>),
}

/// The task names (`answer`, `conflicts`, ...) of the requests the fake LLM received.
pub type Calls = Arc<Mutex<Vec<String>>>;

/// A local OpenAI-compatible server. `answer` gets the task and the user message JSON.
pub fn llm(answer: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static) -> (String, Calls) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let calls: Calls = Arc::default();
    let seen = calls.clone();
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for mut request in server.incoming_requests() {
            let (seen, answer) = (seen.clone(), answer.clone());
            std::thread::spawn(move || {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                let body: Value = serde_json::from_str(&body).unwrap_or_default();
                let user: Value =
                    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap_or(""))
                        .unwrap_or_default();
                let task = user["task"].as_str().unwrap_or("").to_string();
                seen.lock().push(task.clone());
                let streaming = body["stream"] == true;
                let parts = match answer(&task, &user) {
                    Answer::Status(code) => {
                        let _ = request.respond(tiny_http::Response::empty(code));
                        return;
                    }
                    Answer::Content(text) if !streaming => {
                        let reply =
                            json!({"choices": [{"message": {"content": text}}]}).to_string();
                        let _ = request.respond(tiny_http::Response::from_string(reply));
                        return;
                    }
                    Answer::Content(text) => vec![text],
                    Answer::Parts(parts) => parts,
                };
                let mut socket = request.into_writer();
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let mut sent = socket.write_all(head.as_bytes());
                for part in parts {
                    let event = json!({"choices": [{"delta": {"content": part}}]});
                    sent = sent
                        .and(socket.write_all(format!("data: {event}\n\n").as_bytes()))
                        .and(socket.flush());
                    std::thread::sleep(Duration::from_millis(300));
                }
                let _ = sent
                    .and(socket.write_all(b"data: [DONE]\n\n"))
                    .and(socket.flush());
            });
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), calls)
}

/// An answer that cites the first evidence passage.
pub fn cite_first(user: &Value, text: &str) -> Answer {
    let citation = user["evidence"][0]["citation"].clone();
    Answer::Content(json!({"sentences": [{"text": text, "citations": [citation]}]}).to_string())
}

/// Wait up to 8 seconds for `check` to become true.
pub fn wait_until(check: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for the service");
}
