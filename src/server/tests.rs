//! The HTTP boundary over a real loopback socket.
//! Python reference: `tests/test_api_watcher.py`, `tests/test_query_jobs.py`,
//! `tests/test_retention.py` and `tests/test_conversations.py`.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use super::{bind, serve};
use crate::jobs::store::new_id;
use crate::testing::Fixture;

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_default()
    }
}

struct Client {
    port: u16,
    token: String,
}

impl Client {
    fn start(fixture: &Fixture) -> Self {
        let root = PathBuf::from(crate::config::ROOT);
        let (server, app) = bind(fixture.service.clone(), 0, root).unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        std::thread::spawn(move || serve(server, app));
        let mut client = Client {
            port,
            token: String::new(),
        };
        client.token = client.get("/api/session", &[]).json()["token"]
            .as_str()
            .unwrap()
            .to_string();
        client
    }

    /// One request on its own connection. `headers` replace the defaults with the same name.
    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Reply {
        let host = format!("127.0.0.1:{}", self.port);
        let length = body.len().to_string();
        let mut all = vec![("Host", host.as_str()), ("Content-Length", length.as_str())];
        if !self.token.is_empty() {
            all.push(("x-obsi-token", &self.token));
        }
        all.retain(|(name, _)| {
            !headers
                .iter()
                .any(|(other, _)| other.eq_ignore_ascii_case(name))
        });
        all.extend(headers.iter().filter(|(_, value)| !value.is_empty()));
        let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        for (name, value) in all {
            request += &format!("{name}: {value}\r\n");
        }
        let mut socket = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        socket
            .write_all(format!("{request}\r\n").as_bytes())
            .unwrap();
        let _ = socket.write_all(body);
        let mut raw = Vec::new();
        let _ = socket.read_to_end(&mut raw);
        let raw = String::from_utf8_lossy(&raw).to_string();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status = head
            .split(' ')
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0);
        Reply {
            status,
            head: head.to_lowercase(),
            body: body.to_string(),
        }
    }

    fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        self.send("GET", path, headers, b"")
    }

    fn post(&self, path: &str, body: Value) -> Reply {
        let json = [("Content-Type", "application/json")];
        self.send("POST", path, &json, body.to_string().as_bytes())
    }
}

fn encode(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[test]
fn the_boundary_allows_only_this_app_and_deletes_data() {
    let fixture = Fixture::new();
    fixture.write("노트.md", "## 업무\n결제 검토");
    fixture.reconcile();
    let client = Client::start(&fixture);
    let page = client.get("/", &[]);
    assert_eq!(page.status, 200);
    for header in [
        "content-security-policy: default-src 'self'",
        "x-content-type-options: nosniff",
        "cache-control: no-store",
    ] {
        assert!(page.head.contains(header), "{header}");
    }
    let question = json!({"question": "결제"}).to_string();
    let no_token = [("x-obsi-token", "")];
    assert_eq!(
        client
            .send("POST", "/api/ask", &no_token, question.as_bytes())
            .status,
        403
    );
    assert_eq!(client.get("/api/status", &no_token).status, 403);
    assert_eq!(
        client
            .get("/api/session", &[("sec-fetch-site", "cross-site")])
            .status,
        403
    );
    let evil = [("origin", "https://evil.example")];
    assert_eq!(
        client
            .send("POST", "/api/ask", &evil, question.as_bytes())
            .status,
        403
    );
    let host = client.get("/api/status", &[("host", "evil.example")]);
    assert_eq!(
        (host.status, host.body.as_str()),
        (400, "Invalid host header")
    );
    assert_eq!(
        client
            .get(
                "/api/status",
                &[("origin", "https://testserver"), ("host", "testserver")]
            )
            .status,
        403
    );
    let answer = client.post("/api/ask", json!({"question": "결제"}));
    assert_eq!(answer.status, 200);
    assert!(!answer.json()["evidence"].as_array().unwrap().is_empty());
    assert_eq!(answer.json()["graph"]["scope"], "answer");
    let graph = client
        .get(&format!("/api/graph?q={}", encode("결제")), &[])
        .json();
    assert!(
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|node| node["matched"] == true)
    );
    assert_eq!(
        client
            .get(&format!("/api/graph?q={}", "x".repeat(201)), &[])
            .status,
        422
    );
    let invalid = client.post("/api/ask", json!({"question": "결제", "start": "invalid"}));
    assert_eq!(invalid.status, 422);
    assert!(invalid.json()["detail"].is_array());
    assert_eq!(
        client
            .send("POST", "/api/query-jobs", &[], &[b'x'; 65_537])
            .status,
        413
    );
    assert_eq!(client.send("DELETE", "/api/data", &[], b"").status, 200);
    assert!(client.get("/api/status", &[]).json()["vault"].is_null());
}

#[test]
fn static_files_stay_inside_the_web_folder_and_unknown_routes_fail() {
    let fixture = Fixture::new();
    let client = Client::start(&fixture);
    let script = client.get("/static/app.js", &[]);
    assert_eq!(script.status, 200);
    assert!(script.head.contains("content-type: text/javascript"));
    assert_eq!(client.send("HEAD", "/static/app.js", &[], b"").body, "");
    for path in [
        "/static/../Cargo.toml",
        "/static/%2e%2e/Cargo.toml",
        "/static/missing.js",
    ] {
        assert_eq!(client.get(path, &[]).status, 404, "{path}");
    }
    assert_eq!(client.get("/api/missing", &[]).status, 404);
    assert_eq!(client.get("/api/ask", &[]).status, 405);
}

/// A browser opens several connections at once and keeps them open. tiny_http can leave one of
/// them without a thread while the others stay open, so every reply closes its connection.
#[test]
fn every_reply_closes_its_connection_so_parallel_connections_are_answered() {
    let fixture = Fixture::new();
    let client = Client::start(&fixture);
    let barrier = std::sync::Barrier::new(16);
    let heads: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    let mut socket = TcpStream::connect(("127.0.0.1", client.port)).unwrap();
                    socket
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let host = format!("Host: 127.0.0.1:{}", client.port);
                    let request = format!("GET /static/style.css HTTP/1.1\r\n{host}\r\n\r\n");
                    socket.write_all(request.as_bytes()).unwrap();
                    let (mut head, mut chunk) = (Vec::new(), [0u8; 1024]);
                    while !head.windows(4).any(|end| end == b"\r\n\r\n") {
                        match socket.read(&mut chunk) {
                            Ok(read) if read > 0 => head.extend_from_slice(&chunk[..read]),
                            _ => break,
                        }
                    }
                    String::from_utf8_lossy(&head).to_lowercase()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    });
    for head in heads {
        assert!(head.starts_with("http/1.1 200 ok"), "{head}");
        assert!(head.contains("\r\nconnection: close\r\n"), "{head}");
    }
}

#[test]
fn question_jobs_replay_progress_events_after_the_last_event_id() {
    let fixture = Fixture::new();
    fixture.write("업무.md", "프로젝트 B 출시일 확인");
    fixture.reconcile();
    let client = Client::start(&fixture);
    let created = client.post(
        "/api/query-jobs",
        json!({"question": "프로젝트 B", "generate": false, "request_id": new_id()}),
    );
    assert_eq!(created.status, 202);
    let jid = created.json()["id"].as_str().unwrap().to_string();
    fixture.service.wait_job(&jid);
    let job = client.get(&format!("/api/query-jobs/{jid}"), &[]).json();
    assert_eq!(job["state"], "completed");
    let seq = job["seq"].as_i64().unwrap();
    let polled = client
        .get(&format!("/api/query-jobs/{jid}?after={seq}"), &[])
        .json();
    assert_eq!(
        (polled["unchanged"].clone(), polled["state"].clone()),
        (json!(true), json!("completed"))
    );
    let stream = client.get(
        &format!("/api/query-jobs/{jid}/events"),
        &[("Last-Event-ID", "2")],
    );
    assert_eq!(stream.status, 200);
    assert!(stream.head.contains("content-type: text/event-stream"));
    assert!(!stream.body.contains("id: 1\n") && !stream.body.contains("id: 2\n"));
    assert!(stream.body.contains(&format!("id: {seq}\n")));
    assert!(!stream.body.contains("prompt") && !stream.body.contains("Authorization"));
    let wrong = client.get(
        &format!("/api/query-jobs/{jid}/events"),
        &[("Last-Event-ID", "x")],
    );
    assert_eq!(wrong.status, 400);
    let missing = client.get("/api/query-jobs/missing", &[]);
    assert_eq!(
        (missing.status, missing.json()["detail"].clone()),
        (404, json!("Question task not found."))
    );
}

#[test]
fn history_and_conversation_routes_check_the_token_and_period() {
    let fixture = Fixture::new();
    fixture.write("노트.md", "프로젝트 알파");
    fixture.reconcile();
    let client = Client::start(&fixture);
    let no_token = [("x-obsi-token", "")];
    assert_eq!(
        client
            .send("POST", "/api/history/cleanup", &no_token, b"{\"days\": 30}")
            .status,
        403
    );
    assert_eq!(
        client
            .post("/api/history/cleanup", json!({"days": 0}))
            .status,
        422
    );
    assert_eq!(
        client
            .post("/api/history/retention", json!({"days": 45}))
            .status,
        422
    );
    let old = crate::dates::days_ago(31);
    let payload =
        json!({"id": "old", "question": "q", "sentences": [], "evidence": []}).to_string();
    let store = &fixture.service.store;
    store
        .transaction(|db| {
            Ok(db.execute("INSERT INTO runs VALUES('old',?,'q',?)", (&old, &payload))?)
        })
        .unwrap();
    let cleaned = client.post("/api/history/cleanup", json!({"days": 30}));
    assert_eq!(
        (cleaned.status, cleaned.json()["deleted_runs"].clone()),
        (200, json!(1))
    );
    assert_eq!(
        client
            .post("/api/history/retention", json!({"days": 0}))
            .json()["saved"],
        true
    );
    let cid = new_id();
    let asked = client.post(
        "/api/ask",
        json!({"question": "프로젝트 알파", "conversation_id": cid}),
    );
    assert_eq!(asked.status, 200);
    assert_eq!(client.get("/api/conversations", &no_token).status, 403);
    assert_eq!(
        client.get("/api/conversations", &[]).json()[0]["id"],
        json!(cid)
    );
    assert_eq!(
        client
            .get(&format!("/api/conversations/{cid}"), &[])
            .json()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(client.get("/api/conversations/invalid", &[]).status, 404);
}
