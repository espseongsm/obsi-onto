//! The loopback-only HTTP server and the bundled browser interface.
//! Python reference: `app/api.py` (security boundary) and `app/job_api.py` (progress stream).
//! Routes are in `server/routes.rs`.

mod routes;
#[cfg(test)]
mod tests;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tiny_http::{Header, Request, Server, StatusCode};

use crate::error::{Error, Result};
use crate::jobs::store::terminal;
use crate::pyjson::dumps_unicode;
use crate::service::Service;

const BODY_LIMIT: usize = 65_536;
const WORKERS: usize = 32;
const TRUSTED_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "testserver"];
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; \
                   connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";

/// What a route answers.
pub enum Reply {
    Json(u16, Value),
    Text(u16, &'static str),
    File(PathBuf),
    /// Server-sent progress events of a question job, from event number `after`.
    Events {
        jid: String,
        after: i64,
    },
}

impl Reply {
    pub fn detail(status: u16, message: &str) -> Self {
        Reply::Json(status, json!({"detail": message}))
    }

    /// The reply for a failed service call, as the FastAPI exception handlers send it.
    pub fn error(error: Error) -> Self {
        match error {
            Error::Invalid(message) => Reply::detail(400, &message),
            Error::Missing => Reply::detail(404, "The task or record was deleted."),
            Error::Unprocessable(details) => Reply::Json(422, json!({"detail": details})),
            Error::Db(_) | Error::Io(_) => Reply::Text(500, "Internal Server Error"),
        }
    }
}

/// One request, as the routes read it.
pub struct Incoming {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub last_event_id: Option<String>,
}

impl Incoming {
    /// The last value of a query parameter, as Starlette reads it.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

pub struct App {
    pub service: Arc<Service>,
    pub token: String,
    pub root: PathBuf,
}

fn decode(text: &str, plus_is_space: bool) -> String {
    let text = if plus_is_space {
        text.replace('+', " ")
    } else {
        text.to_string()
    };
    percent_encoding::percent_decode_str(&text)
        .decode_utf8_lossy()
        .into_owned()
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    let found = request
        .headers()
        .iter()
        .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(name));
    found.map(|header| header.value.as_str())
}

/// Compare without stopping at the first different byte.
fn same_secret(given: &str, token: &str) -> bool {
    let (given, token) = (given.as_bytes(), token.as_bytes());
    let difference = given
        .iter()
        .zip(token)
        .fold(0u8, |sum, (a, b)| sum | (a ^ b));
    given.len() == token.len() && difference == 0
}

/// A random session token for the browser interface.
fn new_token() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The local boundary: same-origin requests from this app only, with its session token, and
/// bodies of at most 64 KiB.
fn boundary(app: &App, request: &mut Request) -> std::result::Result<Incoming, Reply> {
    let host = header(request, "host").unwrap_or("").to_string();
    let url = request.url().to_string();
    let (raw_path, raw_query) = url.split_once('?').unwrap_or((&url, ""));
    let path = decode(raw_path, false);
    let method = request.method().as_str().to_uppercase();
    if header(request, "origin").is_some_and(|origin| origin != format!("http://{host}")) {
        return Err(Reply::detail(
            403,
            "Other websites cannot access this app's local data.",
        ));
    }
    let api = path.starts_with("/api/");
    if api
        && matches!(
            header(request, "sec-fetch-site"),
            Some("cross-site" | "same-site")
        )
    {
        return Err(Reply::detail(403, "Send this request from the app."));
    }
    let safe = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    if (api && path != "/api/session") || !safe {
        let given = header(request, "x-obsi-token").unwrap_or("");
        if !same_secret(given, &app.token) {
            return Err(Reply::detail(403, "Send this request again from the app."));
        }
    }
    let mut body = Vec::new();
    if !safe {
        let mut limited = request.as_reader().take(BODY_LIMIT as u64 + 1);
        if limited.read_to_end(&mut body).is_err() || body.len() > BODY_LIMIT {
            return Err(Reply::detail(
                413,
                "Requests must be no larger than 64 KiB.",
            ));
        }
    }
    let hostname = host.split(':').next().unwrap_or("");
    if !TRUSTED_HOSTS.contains(&hostname) {
        return Err(Reply::Text(400, "Invalid host header"));
    }
    let query = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key, true), decode(value, true))
        })
        .collect();
    Ok(Incoming {
        method,
        path,
        query,
        body,
        last_event_id: header(request, "last-event-id").map(str::to_string),
    })
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "cjs" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "json" => "application/json",
        "md" => "text/markdown; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

fn security_headers() -> Vec<Header> {
    [
        ("Content-Security-Policy", CSP),
        ("X-Content-Type-Options", "nosniff"),
        ("Cache-Control", "no-store"),
    ]
    .iter()
    .filter_map(|(name, value)| Header::from_bytes(*name, *value).ok())
    .collect()
}

/// Write the whole reply and close the connection after it. tiny_http 0.12 can give a new
/// connection no thread while other connections stay open (its task pool loses a wake-up when
/// connections arrive together), and it removes a `Connection` header from a `Response`. With
/// one request per connection, every thread is free again as soon as the client has the reply.
fn respond(request: Request, status: u16, kind: &str, body: Vec<u8>, head_only: bool) {
    let reason = StatusCode(status).default_reason_phrase();
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for header in security_headers() {
        head += &format!("{}: {}\r\n", header.field, header.value);
    }
    let mut socket = request.into_writer();
    let _ = socket
        .write_all(format!("{head}\r\n").as_bytes())
        .and_then(|()| socket.write_all(if head_only { &[] } else { &body }))
        .and_then(|()| socket.flush());
}

fn send(app: &App, request: Request, reply: Reply, head_only: bool) {
    match reply {
        Reply::Json(status, value) => {
            let body = serde_json::to_vec(&value).unwrap_or_default();
            respond(request, status, "application/json", body, head_only);
        }
        Reply::Text(status, text) => {
            respond(
                request,
                status,
                "text/plain; charset=utf-8",
                text.as_bytes().to_vec(),
                head_only,
            );
        }
        Reply::File(path) => match std::fs::read(&path) {
            Ok(body) => respond(request, 200, content_type(&path), body, head_only),
            Err(_) => respond(
                request,
                404,
                "text/plain; charset=utf-8",
                b"Not Found".to_vec(),
                head_only,
            ),
        },
        Reply::Events { jid, after } => events(app, request, &jid, after),
    }
}

/// Progress events for up to 30 seconds, polled every 0.5 s, until the job finishes or waits
/// for the user. tiny_http buffers chunked bodies, so the stream writes to the socket itself.
fn events(app: &App, request: Request, jid: &str, after: i64) {
    let streams = &app.service.jobs.streams;
    let opened = streams.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |open| {
        (open < 8).then_some(open + 1)
    });
    if opened.is_err() {
        let body =
            serde_json::to_vec(&json!({"detail": "Too many progress connections are open."}));
        respond(
            request,
            429,
            "application/json",
            body.unwrap_or_default(),
            false,
        );
        return;
    }
    let mut socket = request.into_writer();
    let mut head =
        String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\n");
    head += "X-Accel-Buffering: no\r\nConnection: close\r\n";
    for header in security_headers() {
        head += &format!("{}: {}\r\n", header.field, header.value);
    }
    let mut stream = || -> std::io::Result<()> {
        socket.write_all(format!("{head}\r\n").as_bytes())?;
        socket.flush()?;
        let (mut cursor, deadline) = (after, Instant::now() + Duration::from_secs(30));
        while !app.service.jobs.closed() && Instant::now() < deadline {
            let Ok(state) = app.service.job(jid, None) else {
                return Ok(());
            };
            for event in state["events"].as_array().into_iter().flatten() {
                let seq = event["seq"].as_i64().unwrap_or(0);
                if seq > cursor {
                    cursor = seq;
                    socket.write_all(
                        format!("id: {cursor}\ndata: {}\n\n", dumps_unicode(event)).as_bytes(),
                    )?;
                }
            }
            let current = state["state"].as_str().unwrap_or("");
            if terminal(current) || current == "awaiting_user" {
                return socket.flush();
            }
            socket.write_all(b": keepalive\n\n")?;
            socket.flush()?;
            std::thread::sleep(Duration::from_millis(500));
        }
        Ok(())
    };
    let _ = stream();
    streams.fetch_sub(1, Ordering::SeqCst);
}

fn handle(app: &App, mut request: Request) {
    let head_only = request.method().as_str().eq_ignore_ascii_case("HEAD");
    let reply = match boundary(app, &mut request) {
        Ok(incoming) => routes::route(app, &incoming),
        Err(reply) => reply,
    };
    send(app, request, reply, head_only);
}

/// Bind to the loopback address and serve with a fixed set of worker threads.
pub fn bind(service: Arc<Service>, port: u16, root: PathBuf) -> Result<(Arc<Server>, Arc<App>)> {
    let server = Server::http(("127.0.0.1", port))
        .map_err(|error| Error::Io(std::io::Error::other(error.to_string())))?;
    let app = App {
        service,
        token: new_token(),
        root,
    };
    Ok((Arc::new(server), Arc::new(app)))
}

/// Serve requests until the server is unblocked; this blocks the calling thread.
pub fn serve(server: Arc<Server>, app: Arc<App>) {
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let (server, app) = (server.clone(), app.clone());
            std::thread::Builder::new()
                .name("obsi-http".into())
                .spawn(move || {
                    while let Ok(request) = server.recv() {
                        handle(&app, request);
                    }
                })
                .expect("start an HTTP worker")
        })
        .collect();
    for worker in workers {
        let _ = worker.join();
    }
}
