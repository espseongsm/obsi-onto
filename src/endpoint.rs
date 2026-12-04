//! Model URLs: the parts that Python `urllib.parse.urlsplit` reads, and the opt-in rules.
//! Python reference: `validate_endpoint` in `app/models.py` and `app/transmission.py`.

use std::net::Ipv6Addr;

use serde_json::{Value, json};

use crate::config::Config;
use crate::error::{Result, invalid};

const LOCAL: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

/// The parts of a URL that the opt-in rules check.
#[derive(Debug, PartialEq)]
pub struct Url {
    pub scheme: String,
    pub hostname: Option<String>,
    pub port: Option<u16>,
    /// A non-empty user name or password.
    pub credentials: bool,
}

/// Split `url` as Python `urlsplit` does. An error means that Python raises `ValueError`
/// for the URL or for its port.
pub fn split(url: &str) -> Result<Url> {
    let url: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut rest = url.as_str();
    let mut scheme = String::new();
    if let Some(colon) = rest.find(':') {
        let name = &rest[..colon];
        let valid = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if valid {
            scheme = name.to_ascii_lowercase();
            rest = &rest[colon + 1..];
        }
    }
    let mut netloc = "";
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        netloc = &after[..end];
    }
    if netloc.contains('[') != netloc.contains(']') {
        return invalid("Invalid IPv6 URL");
    }
    let (userinfo, hostinfo) = match netloc.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, netloc),
    };
    let credentials = userinfo.is_some_and(|user| match user.split_once(':') {
        Some((name, password)) => !name.is_empty() || !password.is_empty(),
        None => !user.is_empty(),
    });
    let (host, port) = match hostinfo.split_once('[') {
        Some((_, bracketed)) => {
            let (host, after) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !host.starts_with('v') && host.parse::<Ipv6Addr>().is_err() {
                return invalid("Invalid IPv6 URL");
            }
            (host, after.split_once(':').map_or("", |(_, port)| port))
        }
        None => hostinfo.split_once(':').unwrap_or((hostinfo, "")),
    };
    let port = if port.is_empty() {
        None
    } else if port.bytes().all(|b| b.is_ascii_digit()) {
        match port.parse::<u32>().ok().and_then(|n| u16::try_from(n).ok()) {
            Some(number) => Some(number),
            None => return invalid("Port out of range 0-65535"),
        }
    } else {
        return invalid("Port could not be cast to integer value");
    };
    Ok(Url {
        scheme,
        hostname: (!host.is_empty()).then(|| host.to_lowercase()),
        port,
        credentials,
    })
}

pub fn is_local(url: &Url) -> bool {
    url.hostname
        .as_deref()
        .is_some_and(|host| LOCAL.contains(&host))
}

/// Accept only HTTP(S) without credentials; a remote host needs HTTPS and the opt-in.
pub fn validate_endpoint(url: &str, allow_external: bool) -> Result<Url> {
    let parts = split(url)?;
    if !matches!(parts.scheme.as_str(), "http" | "https")
        || parts.hostname.is_none()
        || parts.credentials
        || url.chars().any(char::is_whitespace)
    {
        return invalid("The model URL must use HTTP(S) and must not contain credentials.");
    }
    let local = is_local(&parts);
    if !local && !allow_external {
        return invalid(
            "External model transmission is disabled. \
             Enable it with the corresponding environment variable.",
        );
    }
    if !local && parts.scheme != "https" {
        return invalid("External models must use an HTTPS URL.");
    }
    Ok(parts)
}

/// The recipient of a model URL without its path, query or credentials.
fn destination(url: &str, allowed: bool) -> Option<Value> {
    if url.is_empty() {
        return None;
    }
    let parts = validate_endpoint(url, allowed).ok()?;
    let host = parts.hostname.clone().unwrap_or_default();
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let port = parts
        .port
        .filter(|port| *port != 0)
        .map(|port| format!(":{port}"));
    Some(json!({
        "recipient": format!("{}://{host}{}", parts.scheme, port.unwrap_or_default()),
        "external": !is_local(&parts),
    }))
}

fn merged(mut base: Value, extra: Value) -> Value {
    if let (Some(base), Value::Object(extra)) = (base.as_object_mut(), extra) {
        base.extend(extra);
    }
    base
}

/// Who receives what: shown in the app before anything leaves this computer.
pub fn transmission_status(config: &Config, generation_enabled: bool) -> Value {
    let local_embedding = config.embedding_provider == "local";
    let embedding = if local_embedding {
        None
    } else {
        destination(&config.embedding_url, config.external_embedding)
    };
    let generation = destination(&config.generation_url, config.external_generation);
    let not_configured = json!({"recipient": "Not configured", "external": false});
    let embedding_target = embedding.clone().unwrap_or_else(|| {
        json!({
            "recipient": if local_embedding { "This computer" } else { "Not configured" },
            "external": false,
        })
    });
    let generation_target = generation.clone().unwrap_or(not_configured);
    json!({
        "embedding": merged(
            json!({"enabled": local_embedding || embedding.is_some()}),
            merged(embedding_target, json!({
                "scope": "Note titles, headings and passages requiring new embeddings; \
                          search questions.",
            })),
        ),
        "generation": merged(
            json!({"enabled": generation_enabled && generation.is_some()}),
            merged(generation_target.clone(), json!({
                "scope": "Your question, selected source passages, dates and headings, \
                          clarifications, and up to 20 recent conversation turns. Relationship \
                          requests include the selected source passages.",
            })),
        ),
        "suggestions": merged(
            json!({
                "enabled": generation_enabled
                    && generation.is_some()
                    && (!config.external_generation || config.external_suggestions),
            }),
            merged(generation_target, json!({
                "scope": "Titles, dates and excerpts of up to 600 characters from up to 24 \
                          non-excluded notes when vault settings change.",
            })),
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_urls_as_python_does() {
        let url = split("https://User:pw@Example.TEST:8443/v1?q#x").unwrap();
        assert_eq!(url.scheme, "https");
        assert_eq!(url.hostname.as_deref(), Some("example.test"));
        assert_eq!(url.port, Some(8443));
        assert!(url.credentials);
        let ipv6 = split("http://[::1]:11434/v1").unwrap();
        assert_eq!(
            (ipv6.hostname.as_deref(), ipv6.port),
            (Some("::1"), Some(11434))
        );
        assert!(!split("https://@host/v1").unwrap().credentials);
        for bad in [
            "http://[bad/v1",
            "https://example.test:bad/v1",
            "https://h:70000/",
        ] {
            assert!(split(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn endpoint_rules_follow_the_opt_ins() {
        assert!(validate_endpoint("http://localhost:11434/v1", false).is_ok());
        assert!(validate_endpoint("http://[::1]/v1", false).is_ok());
        let error = |url, allowed| validate_endpoint(url, allowed).unwrap_err().to_string();
        assert!(error("https://example.test/v1", false).contains("disabled"));
        assert!(error("http://example.test/v1", true).contains("HTTPS"));
        for bad in [
            "https:///v1",
            "ftp://localhost/",
            "https://a b/",
            "https://u@h.test/",
        ] {
            assert!(error(bad, true).contains("credentials"), "{bad}");
        }
    }

    fn config(dir: &std::path::Path) -> Config {
        Config {
            data_dir: dir.to_path_buf(),
            ..Config::from_env().unwrap()
        }
    }

    #[test]
    fn recipient_hides_path_query_and_credentials() {
        let folder = tempfile::tempdir().unwrap();
        let mut settings = config(folder.path());
        settings.embedding_provider = "external".into();
        settings.embedding_url = "https://embed.example:8443/private/path?key=secret".into();
        settings.external_embedding = true;
        settings.generation_url = "https://llm.example/v1/secret".into();
        settings.external_generation = true;
        settings.external_suggestions = false;
        let status = transmission_status(&settings, true);
        assert_eq!(
            status["embedding"]["recipient"],
            "https://embed.example:8443"
        );
        assert_eq!(status["embedding"]["external"], true);
        assert_eq!(status["generation"]["recipient"], "https://llm.example");
        assert_eq!(status["generation"]["enabled"], true);
        assert_eq!(status["suggestions"]["enabled"], false);
        assert!(!status.to_string().contains("secret"));
    }

    #[test]
    fn local_and_invalid_endpoints_are_not_external() {
        let folder = tempfile::tempdir().unwrap();
        let mut settings = config(folder.path());
        settings.embedding_provider = "local".into();
        settings.generation_url = "http://[::1]:11434/v1".into();
        let status = transmission_status(&settings, true);
        assert_eq!(status["embedding"]["recipient"], "This computer");
        assert_eq!(status["generation"]["recipient"], "http://[::1]:11434");
        assert_eq!(status["generation"]["external"], false);
        settings.generation_url = "https://llm.example/v1".into();
        settings.external_generation = false;
        let status = transmission_status(&settings, false);
        assert_eq!(status["generation"]["recipient"], "Not configured");
        assert_eq!(status["generation"]["enabled"], false);
    }
}
