//! The `/api/*` routes, the home page and the static files.
//! Python reference: the routes of `app/api.py` and `app/job_api.py`.

use std::path::{Component, Path};

use serde_json::{Value, json};

use super::{App, Incoming, Reply};
use crate::contracts::{Fields, checked, clarification, job_input, question, unprocessable};
use crate::conversations::{recent, turns};
use crate::error::{Error, Result};
use crate::folder_picker::choose_vault_folder;
use crate::graph_view::{graph_overview, graph_view};
use crate::indexer::DAILY_PATTERN;

fn ok(result: Result<Value>) -> Reply {
    match result {
        Ok(value) => Reply::Json(200, value),
        Err(error) => Reply::error(error),
    }
}

fn rows(result: Result<Vec<serde_json::Map<String, Value>>>) -> Reply {
    ok(result.map(|rows| json!(rows)))
}

fn not_allowed() -> Reply {
    Reply::detail(405, "Method Not Allowed")
}

/// The JSON body; FastAPI answers 422 for a missing or broken body.
fn body(incoming: &Incoming) -> Result<Value> {
    if incoming.body.is_empty() {
        return Err(unprocessable(&[json!("body")], "missing", "Field required"));
    }
    serde_json::from_slice(&incoming.body)
        .map_err(|_| unprocessable(&[json!("body")], "json_invalid", "JSON decode error"))
}

/// Check a lax request model (Python `BaseModel` without `strict`) and read its fields.
fn model<T>(incoming: &Incoming, read: impl FnOnce(&mut Fields) -> T) -> Result<T> {
    let value = body(incoming)?;
    checked(|errors| {
        read(&mut Fields::new(
            &value,
            vec![json!("body")],
            false,
            &[],
            errors,
        ))
    })
}

fn query_error(name: &str, kind: &str, msg: &str) -> Error {
    unprocessable(&[json!("query"), json!(name)], kind, msg)
}

/// A whole number query parameter of at least zero.
fn count_param(incoming: &Incoming, name: &str) -> Result<Option<i64>> {
    match incoming.param(name) {
        None => Ok(None),
        Some(text) => match text.trim().parse::<i64>() {
            Ok(number) if number >= 0 => Ok(Some(number)),
            Ok(_) => Err(query_error(
                name,
                "greater_than_equal",
                "Input should be greater than or equal to 0",
            )),
            Err(_) => Err(query_error(
                name,
                "int_parsing",
                "Input should be a valid integer",
            )),
        },
    }
}

fn graph(app: &App, incoming: &Incoming) -> Result<Value> {
    let q = incoming.param("q").unwrap_or("");
    if q.chars().count() > 200 {
        return Err(query_error(
            "q",
            "string_too_long",
            "String should have at most 200 characters",
        ));
    }
    let overview = match incoming.param("overview").map(str::to_lowercase).as_deref() {
        None | Some("0" | "off" | "f" | "false" | "n" | "no") => false,
        Some("1" | "on" | "t" | "true" | "y" | "yes") => true,
        Some(_) => {
            return Err(query_error(
                "overview",
                "bool_parsing",
                "Input should be a valid boolean",
            ));
        }
    };
    let service = &app.service;
    let _operation = service.operation.lock();
    let root = service.root()?;
    if overview && q.trim().is_empty() {
        return graph_overview(&service.ontology, &service.store, root.as_deref());
    }
    graph_view(&service.ontology, &service.store, root.as_deref(), None, q)
}

fn vault(app: &App, incoming: &Incoming) -> Result<Value> {
    let (path, excludes, daily) = model(incoming, |fields| {
        (
            fields.text("path", None, 1, 4096, None),
            fields.texts("excludes", 100),
            fields.flag("daily_filename_dates", Some(true)),
        )
    })?;
    app.service
        .register(&path, &excludes, if daily { DAILY_PATTERN } else { "" })?;
    Ok(json!({"queued": true}))
}

fn pick_folder(app: &App, incoming: &Incoming) -> Result<Value> {
    let initial = model(incoming, |fields| {
        fields.text("initial_path", Some(""), 0, 4096, None)
    })?;
    let initial = if initial.is_empty() {
        app.service
            .store
            .get("vault")?
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    } else {
        initial
    };
    Ok(json!({"path": choose_vault_folder(&initial)?}))
}

fn ask(app: &App, incoming: &Incoming) -> Reply {
    let result = body(incoming)
        .and_then(|value| question(&value))
        .and_then(|request| app.service.ask(&request));
    match result {
        Ok(result) => Reply::Json(
            if result.get("state").is_some() {
                202
            } else {
                200
            },
            result,
        ),
        Err(error) => Reply::error(error),
    }
}

fn conversation(app: &App, id: &str) -> Reply {
    let valid = id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !valid {
        return Reply::detail(404, "Conversation not found.");
    }
    match turns(&app.service.store, id, 50) {
        Ok(items) if items.is_empty() => Reply::detail(404, "Conversation not found."),
        Ok(items) => Reply::Json(200, json!(items)),
        Err(error) => Reply::error(error),
    }
}

fn run(app: &App, id: &str) -> Reply {
    match app
        .service
        .store
        .rows("SELECT payload FROM runs WHERE id=?", [id])
    {
        Ok(found) => match found.first().and_then(|row| row["payload"].as_str()) {
            Some(payload) => Reply::Json(200, serde_json::from_str(payload).unwrap_or_default()),
            None => Reply::detail(404, "Question history not found."),
        },
        Err(error) => Reply::error(error),
    }
}

fn review(app: &App, incoming: &Incoming, id: &str) -> Result<Value> {
    let Ok(candidate) = id.parse::<i64>() else {
        return Err(unprocessable(
            &[json!("path"), json!("candidate_id")],
            "int_parsing",
            "Input should be a valid integer",
        ));
    };
    let accept = model(incoming, |fields| fields.flag("accept", None))?;
    app.service.review(candidate, accept)?;
    Ok(json!({"saved": true}))
}

/// Job routes answer 409 when the job cannot change and 404 for an unknown job.
fn job_reply(result: Result<Value>, status: u16) -> Reply {
    match result {
        Ok(value) => Reply::Json(status, value),
        Err(Error::Invalid(message)) => Reply::detail(409, &message),
        Err(Error::Missing) => Reply::detail(404, "Question task not found."),
        Err(error) => Reply::error(error),
    }
}

fn job_events(app: &App, incoming: &Incoming, jid: &str) -> Reply {
    let after = match count_param(incoming, "after") {
        Ok(after) => after.unwrap_or(0),
        Err(error) => return Reply::error(error),
    };
    if let Err(error) = app.service.job(jid, None) {
        return job_reply(Err(error), 200);
    }
    let last = match incoming
        .last_event_id
        .as_deref()
        .map(|text| text.trim().parse::<i64>())
    {
        None => 0,
        Some(Ok(number)) => number,
        Some(Err(_)) => return Reply::detail(400, "Invalid event number."),
    };
    Reply::Events {
        jid: jid.to_string(),
        after: after.max(last),
    }
}

fn static_file(app: &App, parts: &[&str]) -> Reply {
    let relative = parts.join("/");
    let safe = Path::new(&relative)
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    let web = app.root.join("web");
    let found = web.join(&relative).canonicalize().ok();
    match found.filter(|path| {
        safe && path.starts_with(web.canonicalize().unwrap_or_default()) && path.is_file()
    }) {
        Some(path) => Reply::File(path),
        None => Reply::Text(404, "Not Found"),
    }
}

pub fn route(app: &App, incoming: &Incoming) -> Reply {
    let service = &app.service;
    let method = incoming.method.as_str();
    let get = matches!(method, "GET" | "HEAD");
    let parts: Vec<&str> = incoming.path.trim_start_matches('/').split('/').collect();
    match parts.as_slice() {
        [""] if get => Reply::File(app.root.join("web/index.html")),
        ["static", rest @ ..] if get => static_file(app, rest),
        ["api", "session"] if get => Reply::Json(200, json!({"token": app.token})),
        ["api", "status"] if get => ok(service.status()),
        ["api", "graph"] if get => ok(graph(app, incoming)),
        ["api", "vault"] if method == "POST" => ok(vault(app, incoming)),
        ["api", "vault", "pick-folder"] if method == "POST" => ok(pick_folder(app, incoming)),
        ["api", "scan"] if method == "POST" => ok(model(incoming, |f| f.flag("deep", Some(false)))
            .map(|deep| {
                service.request_scan(deep, 0.0);
                json!({"queued": true})
            })),
        ["api", "demo"] if method == "POST" => {
            let demo = app.root.join("examples/vault");
            ok(service
                .register(&demo.to_string_lossy(), &[], DAILY_PATTERN)
                .map(|()| json!({"queued": true})))
        }
        ["api", "models", "prepare"] if method == "POST" => {
            service.request_model();
            Reply::Json(200, json!({"queued": true}))
        }
        ["api", "settings"] if method == "POST" => {
            let tuning = model(incoming, |f| {
                (
                    f.number("debounce", 0.5, 30.0),
                    f.number("reconcile_seconds", 300.0, 86_400.0),
                )
            });
            ok(tuning
                .and_then(|(debounce, seconds)| service.tune(debounce, seconds))
                .map(|()| json!({"saved": true})))
        }
        ["api", "ask"] if method == "POST" => ask(app, incoming),
        ["api", "runs"] if get => rows(service.store.rows(
            "SELECT id,created_at,question FROM runs ORDER BY created_at DESC LIMIT 50",
            [],
        )),
        ["api", "history", "retention"] if method == "POST" => {
            let days = model(incoming, |f| f.integer("days", 0, &[0, 30, 90, 365]));
            ok(days.and_then(|days| service.configure_retention(days)))
        }
        ["api", "history", "cleanup"] if method == "POST" => {
            let days = model(incoming, |f| f.integer("days", 0, &[30, 90, 365]));
            ok(days.and_then(|days| service.cleanup(days)))
        }
        ["api", "conversations"] if get => ok(recent(&service.store).map(|items| json!(items))),
        ["api", "conversations", id] if get => conversation(app, id),
        ["api", "runs", id] if get => run(app, id),
        ["api", "runs", id, "extract"] if method == "POST" => ok(service.extract(id)),
        ["api", "candidates"] if get => rows(service.store.rows(
            "SELECT c.*,n.path,s.start,s.end FROM candidates c \
             JOIN sections s ON s.id=c.section_id JOIN notes n ON n.id=s.note_id \
             ORDER BY c.id DESC LIMIT 100",
            [],
        )),
        ["api", "candidates", id, "review"] if method == "POST" => ok(review(app, incoming, id)),
        ["api", "data"] if method == "DELETE" => {
            ok(service.clear().map(|()| json!({"deleted": true})))
        }
        ["api", "query-jobs"] if method == "POST" => match body(incoming)
            .and_then(|value| job_input(&value))
        {
            Ok((request, request_id)) => job_reply(service.submit(&request, Some(request_id)), 202),
            Err(error) => Reply::error(error),
        },
        ["api", "query-jobs"] if get => rows(service.recent_jobs()),
        ["api", "query-jobs", jid] if get => match count_param(incoming, "after") {
            Ok(after) => job_reply(service.job(jid, after), 200),
            Err(error) => Reply::error(error),
        },
        ["api", "query-jobs", jid, "clarifications"] if method == "POST" => {
            match body(incoming).and_then(|value| clarification(&value)) {
                Ok(reply) => job_reply(
                    service
                        .job(jid, None)
                        .and_then(|_| service.clarify(jid, &reply)),
                    200,
                ),
                Err(error) => Reply::error(error),
            }
        }
        ["api", "query-jobs", jid, "cancel"] if method == "POST" => job_reply(
            service.job(jid, None).and_then(|_| service.cancel(jid)),
            200,
        ),
        ["api", "query-jobs", jid, "events"] if get => job_events(app, incoming, jid),
        [""]
        | ["static", ..]
        | [
            "api",
            "session" | "status" | "graph" | "runs" | "conversations" | "candidates" | "query-jobs",
        ]
        | [
            "api",
            "vault" | "scan" | "demo" | "settings" | "ask" | "data",
        ]
        | ["api", "vault", "pick-folder"]
        | ["api", "models", "prepare"]
        | ["api", "history", "retention" | "cleanup"]
        | ["api", "conversations" | "runs" | "query-jobs", _]
        | ["api", "runs", _, "extract"]
        | ["api", "candidates", _, "review"]
        | [
            "api",
            "query-jobs",
            _,
            "clarifications" | "cancel" | "events",
        ] => not_allowed(),
        _ => Reply::detail(404, "Not Found"),
    }
}
