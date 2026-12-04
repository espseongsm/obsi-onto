//! Byte limits, encodings and streams, against a local test server.
//! Python reference: `tests/test_model_http.py`.

use std::io::{Cursor, Write};
use std::thread::JoinHandle;

use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use serde_json::json;

use super::*;

/// One canned reply: status, headers and body. `declared` sets a Content-Length; `None` sends
/// the body without a length (chunked).
pub struct Canned {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
    pub declared: Option<usize>,
    /// Send the body in these parts, 300 ms apart.
    pub parts: Vec<Vec<u8>>,
}

impl Canned {
    pub fn json(status: u16, body: &Value) -> Self {
        let body = body.to_string().into_bytes();
        Self {
            status,
            headers: vec![("Content-Type", "application/json".into())],
            declared: Some(body.len()),
            body,
            parts: Vec::new(),
        }
    }
}

/// Serve the replies in order on a free local port. The handle returns each request's JSON
/// body and Authorization header.
pub fn serve(replies: Vec<Canned>) -> (String, JoinHandle<Vec<Value>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let handle = std::thread::spawn(move || {
        let mut received = Vec::new();
        for reply in replies {
            let mut request = server.recv().unwrap();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let authorization = request
                .headers()
                .iter()
                .find(|header| header.field.equiv("authorization"))
                .map(|header| header.value.to_string());
            let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            received.push(json!({"body": body, "authorization": authorization}));
            let headers = reply
                .headers
                .iter()
                .map(|(name, value)| tiny_http::Header::from_bytes(*name, value.as_str()).unwrap())
                .collect();
            let status = tiny_http::StatusCode(reply.status);
            let _ = if reply.parts.is_empty() {
                let body = Cursor::new(reply.body);
                request.respond(tiny_http::Response::new(
                    status,
                    headers,
                    body,
                    reply.declared,
                    None,
                ))
            } else {
                // tiny_http buffers chunked bodies; write each part to the socket and flush it.
                let mut socket = request.into_writer();
                let mut head = format!("HTTP/1.1 {} OK\r\nConnection: close\r\n", reply.status);
                for (name, value) in &reply.headers {
                    head += &format!("{name}: {value}\r\n");
                }
                let mut sent = socket.write_all(format!("{head}\r\n").as_bytes());
                for part in reply.parts {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    sent = sent.and(socket.write_all(&part)).and(socket.flush());
                }
                sent
            };
        }
        received
    });
    (format!("http://127.0.0.1:{port}/v1"), handle)
}

fn call(reply: Canned, max_bytes: usize) -> Result<Value, Failure> {
    let (url, handle) = serve(vec![reply]);
    let result = post_json(&url, &json!({"a": 1}), "Bearer ", max_bytes);
    handle.join().unwrap();
    result
}

fn encoded(encoding: &str, body: &[u8]) -> Vec<u8> {
    let level = Compression::default();
    match encoding {
        "gzip" => {
            let mut encoder = GzEncoder::new(Vec::new(), level);
            encoder.write_all(body).unwrap();
            encoder.finish().unwrap()
        }
        "zlib" => {
            let mut encoder = ZlibEncoder::new(Vec::new(), level);
            encoder.write_all(body).unwrap();
            encoder.finish().unwrap()
        }
        "raw" => {
            let mut encoder = DeflateEncoder::new(Vec::new(), level);
            encoder.write_all(body).unwrap();
            encoder.finish().unwrap()
        }
        _ => body.to_vec(),
    }
}

fn reply(encoding: &str, body: Vec<u8>, declared: bool) -> Canned {
    let name = if matches!(encoding, "zlib" | "raw") {
        "deflate"
    } else {
        encoding
    };
    Canned {
        status: 200,
        headers: vec![("Content-Encoding", name.to_string())],
        declared: declared.then_some(body.len()),
        body,
        parts: Vec::new(),
    }
}

fn too_large() -> Result<Value, Failure> {
    Err(Failure::Invalid(TOO_LARGE.into()))
}

#[test]
fn body_without_trustworthy_length_stops_at_budget() {
    let body = format!("{{\"a\":\"{}\"}}", "x".repeat(2000)).into_bytes();
    assert_eq!(call(reply("identity", body, false), 1000), too_large());
}

#[test]
fn oversized_declared_length_is_rejected_before_reading() {
    let mut canned = reply("identity", b"{}".to_vec(), true);
    canned.declared = Some(5_000);
    canned.body = vec![b' '; 5_000];
    assert_eq!(call(canned, 1000), too_large());
}

#[test]
fn error_and_redirect_statuses_are_failures() {
    assert_eq!(
        call(Canned::json(503, &json!({})), 1000),
        Err(Failure::Status(503))
    );
    let mut redirect = Canned::json(302, &json!({}));
    redirect
        .headers
        .push(("Location", "http://127.0.0.1:1/".into()));
    assert_eq!(call(redirect, 1000), Err(Failure::Status(302)));
    let closed = post_json("http://127.0.0.1:1/v1", &json!({}), "Bearer ", 10);
    assert_eq!(closed, Err(Failure::Network));
}

#[test]
fn valid_response_at_the_decoded_limit_for_each_encoding() {
    let body = format!("{{\"a\":\"{}\"}}", "가".repeat(300)).into_bytes();
    for encoding in ["identity", "gzip", "zlib", "raw"] {
        let data = encoded(encoding, &body);
        let parsed = call(reply(encoding, data.clone(), true), body.len()).unwrap();
        assert_eq!(
            parsed["a"].as_str().unwrap().chars().count(),
            300,
            "{encoding}"
        );
        let over = call(reply(encoding, data, false), body.len() - 1);
        assert_eq!(over, too_large(), "{encoding}");
    }
}

#[test]
fn compressed_bomb_and_compressed_wire_bytes_are_bounded() {
    let zeros = vec![b'0'; 10_000_000];
    for encoding in ["gzip", "zlib", "raw"] {
        let bomb = encoded(encoding, &zeros);
        assert_eq!(
            call(reply(encoding, bomb, false), 1000),
            too_large(),
            "{encoding}"
        );
    }
    // Incompressible data: the wire bytes pass the limit before the decoded bytes do.
    let noise: Vec<u8> = (0..7_000u32)
        .flat_map(|n| <sha2::Sha256 as sha2::Digest>::digest(n.to_le_bytes()))
        .collect();
    let wire = encoded("gzip", &noise);
    assert!(wire.len() > 100_000 + WIRE_OVERHEAD_BYTES);
    assert_eq!(call(reply("gzip", wire, false), 100_000), too_large());
}

#[test]
fn unexpected_or_malformed_encodings_are_closed() {
    let body = br#"{"a":1}"#;
    let unsupported = call(reply("br", body.to_vec(), true), 1000);
    assert_eq!(
        unsupported,
        Err(Failure::Invalid(
            "Unsupported model response encoding.".into()
        ))
    );
    let gzip = encoded("gzip", body);
    let truncated = call(reply("gzip", gzip[..gzip.len() - 4].to_vec(), true), 1000);
    assert_eq!(truncated, Err(Failure::Invalid(INCOMPLETE.into())));
    let trailing = call(
        reply("gzip", [gzip.clone(), b"junk".to_vec()].concat(), true),
        1000,
    );
    assert_eq!(trailing, Err(Failure::Invalid(BAD_COMPRESSION.into())));
    let zlib = encoded("zlib", body);
    let cut = call(reply("zlib", zlib[..zlib.len() - 6].to_vec(), true), 1000);
    assert_eq!(cut, Err(Failure::Invalid(INCOMPLETE.into())));
    let garbage = call(reply("gzip", b"not gzip at all".to_vec(), true), 1000);
    assert!(matches!(garbage, Err(Failure::Invalid(_))));
}

/// Server-sent events, each line in its own part.
fn events(lines: &[&str]) -> Canned {
    let parts = lines
        .iter()
        .map(|line| format!("{line}\n\n").into_bytes())
        .collect();
    Canned {
        status: 200,
        headers: vec![("Content-Type", "text/event-stream".into())],
        declared: None,
        body: Vec::new(),
        parts,
    }
}

fn stream(reply: Canned, max_bytes: usize) -> (Result<String, Failure>, Vec<String>) {
    let (url, handle) = serve(vec![reply]);
    let mut seen = Vec::new();
    let result = stream_chat(&url, &json!({}), "Bearer ", max_bytes, &mut |text: &str| {
        seen.push(text.to_string())
    });
    handle.join().unwrap();
    (result, seen)
}

#[test]
fn chat_stream_reports_text_and_returns_the_whole_reply() {
    let delta = |text: &str| json!({"choices": [{"delta": {"content": text}}]}).to_string();
    let reply = events(&[
        &format!("data: {}", delta("{\"sentences\"")),
        ": keepalive",
        &format!("data: {}", delta(": []}")),
        "data: [DONE]",
    ]);
    let (result, seen) = stream(reply, 10_000);
    assert_eq!(result.unwrap(), "{\"sentences\": []}");
    assert_eq!(
        seen,
        ["{\"sentences\"", "{\"sentences\"", "{\"sentences\": []}"]
    );
}

#[test]
fn chat_stream_accepts_a_server_that_sends_one_json_body() {
    let body = json!({"choices": [{"message": {"content": "{\"sentences\": []}"}}]});
    let (result, seen) = stream(Canned::json(200, &body), 10_000);
    assert_eq!(result.unwrap(), "{\"sentences\": []}");
    assert!(seen.is_empty());
}

#[test]
fn chat_stream_stops_at_the_budget_and_on_stream_errors() {
    let big = json!({"choices": [{"delta": {"content": "x".repeat(5_000)}}]}).to_string();
    let (result, _) = stream(events(&[&format!("data: {big}")]), 1_000);
    assert_eq!(result, Err(Failure::Invalid(TOO_LARGE.into())));
    let (result, _) = stream(events(&["data: {\"error\": {\"message\": \"x\"}}"]), 1_000);
    assert_eq!(
        result,
        Err(Failure::Invalid(
            "The model stream reported an error.".into()
        ))
    );
    let mut compressed = events(&["data: [DONE]"]);
    compressed.headers.push(("Content-Encoding", "gzip".into()));
    let (result, _) = stream(compressed, 1_000);
    assert_eq!(
        result,
        Err(Failure::Invalid(
            "Unsupported model response encoding.".into()
        ))
    );
}
