//! Read model JSON with wire and decoded byte limits before parsing it.
//! Python reference: `app/model_http.py`.

#[cfg(test)]
pub(crate) mod tests;

use std::io::Read;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use flate2::{Decompress, FlushDecompress, Status};
use serde_json::Value;

pub const GENERATION_RESPONSE_BYTES: usize = 1_000_000;
pub const EMBEDDING_RESPONSE_BYTES: usize = 8_000_000;
const WIRE_OVERHEAD_BYTES: usize = 65_536;
const TOO_LARGE: &str = "The model response is too large.";
const BAD_COMPRESSION: &str = "Invalid compressed model response.";
const INCOMPLETE: &str = "Incomplete compressed model response.";

/// Why a model call failed. The caller decides which failures stop generation.
#[derive(Debug, PartialEq)]
pub enum Failure {
    /// The server answered with a status other than 2xx; redirects are not followed.
    Status(u16),
    /// The URL could not be used.
    Url,
    /// A timeout or a lost connection.
    Network,
    /// The response broke a size or format rule.
    Invalid(String),
}

fn invalid<T>(message: &str) -> Result<T, Failure> {
    Err(Failure::Invalid(message.to_string()))
}

static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
    let minute = Some(Duration::from_secs(60));
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_connect(minute)
        .timeout_send_request(minute)
        .timeout_send_body(minute)
        .timeout_recv_response(minute)
        .timeout_recv_body(Some(Duration::from_secs(300)))
        .build()
        .into()
});

fn connection_failure(error: ureq::Error) -> Failure {
    match error {
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => Failure::Url,
        ureq::Error::StatusCode(code) => Failure::Status(code),
        _ => Failure::Network,
    }
}

/// POST `payload` as JSON and return the response body reader after the status check.
fn post(
    url: &str,
    payload: &Value,
    authorization: &str,
    encoding: &str,
) -> Result<ureq::http::Response<ureq::Body>, Failure> {
    let body = serde_json::to_vec(payload).map_err(|_| Failure::Invalid("payload".into()))?;
    let response = AGENT
        .post(url)
        .header("Authorization", authorization)
        .header("Accept-Encoding", encoding)
        .header("Content-Type", "application/json")
        .send(&body[..])
        .map_err(connection_failure)?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Failure::Status(status));
    }
    Ok(response)
}

fn header(response: &ureq::http::Response<ureq::Body>, name: &str) -> String {
    let value = response.headers().get(name);
    value
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

/// Read at most `limit` bytes; more than that is an error.
fn read_bounded(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut body = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let count = reader.read(&mut chunk).map_err(|_| Failure::Network)?;
        if count == 0 {
            return Ok(body);
        }
        if body.len() + count > limit {
            return invalid(TOO_LARGE);
        }
        body.extend_from_slice(&chunk[..count]);
    }
}

/// Inflate zlib or raw DEFLATE data that must end exactly at the end of its stream.
fn inflate(input: &[u8], zlib_header: bool, max_bytes: usize) -> Result<Vec<u8>, Failure> {
    let mut decoder = Decompress::new(zlib_header);
    let (mut output, mut buffer) = (Vec::new(), vec![0u8; 32 * 1024]);
    loop {
        let (read, written) = (decoder.total_in(), decoder.total_out());
        let start = read as usize;
        let status = decoder
            .decompress(&input[start..], &mut buffer, FlushDecompress::None)
            .map_err(|_| Failure::Invalid(BAD_COMPRESSION.into()))?;
        let produced = (decoder.total_out() - written) as usize;
        if output.len() + produced > max_bytes {
            return invalid(TOO_LARGE);
        }
        output.extend_from_slice(&buffer[..produced]);
        if status == Status::StreamEnd {
            break;
        }
        if decoder.total_in() == read && produced == 0 {
            return invalid(INCOMPLETE);
        }
    }
    if (decoder.total_in() as usize) < input.len() {
        return invalid(BAD_COMPRESSION);
    }
    Ok(output)
}

/// Decode one gzip member that must end exactly at the end of the data.
fn gunzip(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, Failure> {
    let mut decoder = flate2::bufread::GzDecoder::new(input);
    let mut output = Vec::new();
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        let count = decoder.read(&mut buffer).map_err(|error| {
            let truncated = error.kind() == std::io::ErrorKind::UnexpectedEof;
            Failure::Invalid(
                if truncated {
                    INCOMPLETE
                } else {
                    BAD_COMPRESSION
                }
                .into(),
            )
        })?;
        if count == 0 {
            break;
        }
        if output.len() + count > max_bytes {
            return invalid(TOO_LARGE);
        }
        output.extend_from_slice(&buffer[..count]);
    }
    if input.is_empty() {
        return invalid(INCOMPLETE);
    }
    if !decoder.into_inner().is_empty() {
        return invalid(BAD_COMPRESSION);
    }
    Ok(output)
}

/// POST JSON and parse the JSON reply. Only identity, gzip and deflate are accepted, so the
/// decompressed size can be bounded.
pub fn post_json(
    url: &str,
    payload: &Value,
    authorization: &str,
    max_bytes: usize,
) -> Result<Value, Failure> {
    let response = post(url, payload, authorization, "gzip, deflate")?;
    let encoding = header(&response, "content-encoding").trim().to_lowercase();
    let encoding = if encoding.is_empty() {
        "identity".to_string()
    } else {
        encoding
    };
    if !matches!(encoding.as_str(), "identity" | "gzip" | "deflate") {
        return invalid("Unsupported model response encoding.");
    }
    let wire_limit = max_bytes
        + if encoding == "identity" {
            0
        } else {
            WIRE_OVERHEAD_BYTES
        };
    let length = header(&response, "content-length");
    if !length.is_empty()
        && length.bytes().all(|b| b.is_ascii_digit())
        && length.parse::<u128>().is_ok_and(|n| n > wire_limit as u128)
    {
        return invalid(TOO_LARGE);
    }
    let wire = read_bounded(&mut response.into_body().into_reader(), wire_limit)?;
    let body = match encoding.as_str() {
        "gzip" => gunzip(&wire, max_bytes)?,
        "deflate" if wire.len() < 2 => return invalid(INCOMPLETE),
        "deflate" => {
            // Some HTTP servers send raw DEFLATE instead of its zlib wrapper.
            let wrapped = wire[0] & 15 == 8 && u16::from_be_bytes([wire[0], wire[1]]) % 31 == 0;
            inflate(&wire, wrapped, max_bytes)?
        }
        _ => wire,
    };
    serde_json::from_slice(&body).map_err(|_| Failure::Invalid("Invalid JSON".into()))
}

/// Read an OpenAI-compatible chat stream and report the text so far, at most every 0.25 s.
/// Return the whole reply text.
pub fn stream_chat(
    url: &str,
    payload: &Value,
    authorization: &str,
    max_bytes: usize,
    on_text: &mut dyn FnMut(&str),
) -> Result<String, Failure> {
    // Streams are requested without compression, so wire bytes are the decoded budget.
    let response = post(url, payload, authorization, "identity")?;
    let encoding = header(&response, "content-encoding").trim().to_lowercase();
    if !encoding.is_empty() && encoding != "identity" {
        return invalid("Unsupported model response encoding.");
    }
    let events = header(&response, "content-type").starts_with("text/event-stream");
    let mut reader = response.into_body().into_reader();
    let (mut received, mut pending, mut parts) = (0usize, Vec::new(), String::new());
    let mut any_part = false;
    let mut reported: Option<Instant> = None;
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let count = reader.read(&mut chunk).map_err(|_| Failure::Network)?;
        if count == 0 {
            break;
        }
        received += count;
        if received > max_bytes {
            return invalid(TOO_LARGE);
        }
        pending.extend_from_slice(&chunk[..count]);
        if !events {
            continue;
        }
        let complete = pending
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1);
        let lines: Vec<u8> = pending.drain(..complete).collect();
        for line in lines.split(|b| *b == b'\n') {
            let Some(data) = line.strip_prefix(b"data:") else {
                continue;
            };
            let data = data.trim_ascii();
            if data == b"[DONE]" {
                return Ok(parts);
            }
            let event: Value = serde_json::from_slice(data)
                .map_err(|_| Failure::Invalid("Invalid stream event".into()))?;
            if event.get("error").is_some() {
                return invalid("The model stream reported an error.");
            }
            let choice = event.get("choices").and_then(|c| c.get(0));
            if let Some(choice) = choice {
                let content = choice["delta"]["content"].as_str().unwrap_or("");
                parts.push_str(content);
                any_part = true;
            }
        }
        let due = reported.is_none_or(|at| at.elapsed() >= Duration::from_millis(250));
        if any_part && due {
            reported = Some(Instant::now());
            on_text(&parts);
        }
    }
    if !events {
        // Some servers ignore "stream" and send one JSON body instead.
        let body: Value = serde_json::from_slice(&pending)
            .map_err(|_| Failure::Invalid("Invalid JSON".into()))?;
        return match body["choices"][0]["message"]["content"].as_str() {
            Some(content) => Ok(content.to_string()),
            None => invalid("Invalid model response size or format."),
        };
    }
    Ok(parts)
}
