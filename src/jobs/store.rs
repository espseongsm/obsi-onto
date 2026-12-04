//! SQLite job state and bounded replay events; writes share the store transaction.
//! Python reference: `app/job_store.py`.

use serde_json::{Map, Value, json};

use crate::dates::now;
use crate::error::{Error, Result, invalid};
use crate::pyjson::dumps_unicode;
use crate::storage::{Store, text};

pub const TERMINAL: [&str; 5] = ["completed", "cancelled", "failed", "interrupted", "stale"];
const OPEN: &str = "('completed','cancelled','failed','interrupted','stale')";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS query_jobs(
 id TEXT PRIMARY KEY, request_id TEXT UNIQUE NOT NULL, epoch TEXT NOT NULL,
 state TEXT NOT NULL, seq INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL,
 updated_at TEXT NOT NULL, payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS query_events(
 job_id TEXT REFERENCES query_jobs(id) ON DELETE CASCADE,
 seq INTEGER NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(job_id,seq)
);
CREATE INDEX IF NOT EXISTS job_state ON query_jobs(state);
";

pub fn terminal(state: &str) -> bool {
    TERMINAL.contains(&state)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[derive(Debug, Clone)]
pub struct Job {
    pub id: String,
    pub epoch: String,
    pub state: String,
    pub seq: i64,
    pub created_at: String,
    pub payload: Value,
}

/// Create the tables, start a vault epoch and mark unfinished jobs as interrupted.
pub fn init(store: &Store) -> Result<()> {
    store.with(|db| Ok(db.execute_batch(SCHEMA)?))?;
    if store
        .get("vault_epoch")?
        .is_none_or(|value| value.as_str().is_none_or(str::is_empty))
    {
        store.put("vault_epoch", json!(new_id()))?;
    }
    let sql = "SELECT id FROM query_jobs WHERE state NOT IN \
               ('awaiting_user','completed','cancelled','failed','interrupted','stale')";
    for row in store.rows(sql, [])? {
        let mut job = get(store, text(&row, "id"))?;
        save(
            store,
            &mut job,
            "interrupted",
            "Interrupted by a server restart. Please ask again.",
            json!({}),
        )?;
    }
    Ok(())
}

pub fn get(store: &Store, jid: &str) -> Result<Job> {
    let rows = store.rows("SELECT * FROM query_jobs WHERE id=?", [jid])?;
    let row = rows.first().ok_or(Error::Missing)?;
    Ok(Job {
        id: text(row, "id").to_string(),
        epoch: text(row, "epoch").to_string(),
        state: text(row, "state").to_string(),
        seq: row["seq"].as_i64().unwrap_or(0),
        created_at: text(row, "created_at").to_string(),
        payload: serde_json::from_str(text(row, "payload")).unwrap_or_default(),
    })
}

pub fn vault_epoch(store: &Store) -> Result<Value> {
    Ok(store.get("vault_epoch")?.unwrap_or(Value::Null))
}

/// The job of `request_id`, created when it is new. `false` means that it already existed.
pub fn create(
    store: &Store,
    request_id: &str,
    request: &Value,
    conversation: Vec<Value>,
) -> Result<(Job, bool)> {
    let _db = store.lock();
    if let Some(row) = store
        .rows("SELECT id FROM query_jobs WHERE request_id=?", [request_id])?
        .first()
    {
        let job = get(store, text(row, "id"))?;
        if &job.payload["request"] != request {
            return invalid("A request ID cannot be reused for a different question.");
        }
        return Ok((job, false));
    }
    let epoch = vault_epoch(store)?;
    if let Some(conversation_id) = request["conversation_id"].as_str() {
        let busy = store.rows(
            &format!(
                "SELECT id FROM query_jobs WHERE epoch=? AND state NOT IN {OPEN} AND \
                 json_extract(payload, '$.request.conversation_id')=? LIMIT 1"
            ),
            (epoch.as_str().unwrap_or(""), conversation_id),
        )?;
        if !busy.is_empty() {
            return invalid("Finish the active question in this conversation first.");
        }
    }
    let active = store.rows(
        &format!("SELECT count(*) n FROM query_jobs WHERE state NOT IN {OPEN}"),
        [],
    )?;
    if active[0]["n"].as_i64().unwrap_or(0) >= 8 {
        return invalid(
            "Up to 8 questions can be active or awaiting confirmation. \
             Finish an existing question first.",
        );
    }
    let (stamp, jid) = (now(), new_id());
    let payload = json!({
        "request": request,
        "conversation": conversation,
        "clarifications": [],
        "conflicts": [],
    });
    store.transaction(|db| {
        db.execute(
            "INSERT INTO query_jobs VALUES(?,?,?,?,?,?,?,?)",
            (
                &jid,
                request_id,
                epoch.as_str().unwrap_or(""),
                "queued",
                0,
                &stamp,
                &stamp,
                dumps_unicode(&payload),
            ),
        )?;
        // Keep waiting jobs; bound terminal job/event history separately from saved answers.
        db.execute(
            &format!(
                "DELETE FROM query_jobs WHERE state IN {OPEN} AND id NOT IN \
                 (SELECT id FROM query_jobs ORDER BY updated_at DESC LIMIT 100)"
            ),
            [],
        )?;
        Ok(())
    })?;
    let mut job = get(store, &jid)?;
    save(store, &mut job, "queued", "Question received.", json!({}))?;
    Ok((job, true))
}

/// Move the job to `state` and record one event. A job that changed since it was read is not
/// written.
pub fn save(
    store: &Store,
    job: &mut Job,
    state: &str,
    message: &str,
    observed: Value,
) -> Result<()> {
    let (seq, stamp) = (job.seq + 1, now());
    let mut event = json!({
        "job_id": job.id,
        "seq": seq,
        "state": state,
        "message": message,
        "created_at": stamp,
    });
    if let (Some(event), Value::Object(observed)) = (event.as_object_mut(), observed) {
        event.extend(observed);
    }
    store.transaction(|db| {
        let changed = db.execute(
            "UPDATE query_jobs SET state=?,seq=?,updated_at=?,payload=? WHERE id=? AND seq=?",
            (
                state,
                seq,
                &stamp,
                dumps_unicode(&job.payload),
                &job.id,
                job.seq,
            ),
        )?;
        if changed == 0 {
            return invalid("The task status has changed. Refresh and try again.");
        }
        db.execute(
            "INSERT INTO query_events VALUES(?,?,?)",
            (&job.id, seq, dumps_unicode(&event)),
        )?;
        db.execute(
            "DELETE FROM query_events WHERE job_id=? AND seq<=?",
            (&job.id, seq - 64),
        )?;
        Ok(())
    })?;
    job.state = state.to_string();
    job.seq = seq;
    Ok(())
}

pub fn events(store: &Store, jid: &str, after: i64) -> Result<Vec<Value>> {
    let rows = store.rows(
        "SELECT payload FROM query_events WHERE job_id=? AND seq>? ORDER BY seq",
        (jid, after),
    )?;
    Ok(rows
        .iter()
        .filter_map(|row| serde_json::from_str(text(row, "payload")).ok())
        .collect())
}

/// The job as the app shows it, with its events and its saved answer.
pub fn public(store: &Store, job: &Job) -> Result<Value> {
    let payload = &job.payload;
    let mut result = Value::Null;
    if let Some(run_id) = payload["run_id"].as_str() {
        let rows = store.rows("SELECT payload FROM runs WHERE id=?", [run_id])?;
        if let Some(row) = rows.first() {
            result = serde_json::from_str(text(row, "payload")).unwrap_or_default();
        }
    }
    let snapshot = payload
        .get("snapshot")
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let or_list = |value: Option<&Value>| value.cloned().unwrap_or(json!([]));
    let conversation_id = match payload["request"]["conversation_id"].as_str() {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => job.id.clone(),
    };
    Ok(json!({
        "id": job.id,
        "state": job.state,
        "seq": job.seq,
        "created_at": job.created_at,
        "question": payload["request"]["question"],
        "conversation_id": conversation_id,
        "events": events(store, &job.id, 0)?,
        "result": result,
        "confirmation": if job.state == "awaiting_user" {
            payload.get("confirmation").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "conflicts": or_list(payload.get("conflicts")),
        "clarifications": or_list(payload.get("clarifications")),
        "evidence": or_list(snapshot.get("evidence")),
        "graph": snapshot.get("graph").cloned().unwrap_or(Value::Null),
        "warnings": or_list(snapshot.get("warnings")),
    }))
}
