//! Local conversation views and bounded follow-up context over saved runs.
//! Python reference: `app/conversations.py`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::error::Result;
use crate::storage::Store;

static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        "(?i)^(?:그때|그 후|그후|그건|그것|그게|그 회사|그 프로젝트|이 결정|이어서|앞서|방금|\
         왜|더 자세히|그럼|그래서|and |what about |why |then |that |it )",
    )
    .unwrap()
});

fn first_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// The saved answers of one conversation, oldest first; at most the latest `limit`.
pub fn turns(store: &Store, conversation_id: &str, limit: i64) -> Result<Vec<Value>> {
    let rows = store.rows(
        "SELECT payload FROM runs \
         WHERE COALESCE(json_extract(payload, '$.conversation_id'), id)=? \
         ORDER BY created_at DESC, id DESC LIMIT ?",
        (conversation_id, limit),
    )?;
    let mut result: Vec<Value> = rows
        .iter()
        .filter_map(|row| serde_json::from_str(row["payload"].as_str()?).ok())
        .collect();
    result.reverse();
    Ok(result)
}

/// Up to 50 conversations, newest first, titled by their first question.
pub fn recent(store: &Store) -> Result<Vec<Value>> {
    let rows = store.rows(
        "SELECT id, created_at, question, \
         COALESCE(json_extract(payload, '$.conversation_id'), id) AS conversation_id \
         FROM runs ORDER BY created_at DESC, id DESC",
        [],
    )?;
    let mut groups: Map<String, Value> = Map::new();
    for row in rows {
        let id = row["conversation_id"].as_str().unwrap_or("").to_string();
        let group = groups.entry(id.clone()).or_insert_with(|| {
            json!({"id": id, "question": row["question"], "updated_at": row["created_at"], "turns": 0})
        });
        group["question"] = row["question"].clone(); // The oldest question is the title.
        group["turns"] = json!(group["turns"].as_i64().unwrap_or(0) + 1);
    }
    Ok(groups
        .into_iter()
        .map(|(_, group)| group)
        .take(50)
        .collect())
}

/// The latest 20 turns of the conversation from the current vault settings, shortened.
pub fn context(
    store: &Store,
    conversation_id: Option<&str>,
    vault_epoch: &Value,
) -> Result<Vec<Value>> {
    let Some(conversation_id) = conversation_id else {
        return Ok(Vec::new());
    };
    Ok(turns(store, conversation_id, 20)?
        .iter()
        .filter(|run| run.get("vault_epoch").unwrap_or(&Value::Null) == vault_epoch)
        .map(|run| {
            let answer: Vec<&str> = run["sentences"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|sentence| sentence["text"].as_str().unwrap_or(""))
                .collect();
            json!({
                "question": first_chars(run["question"].as_str().unwrap_or(""), 300),
                "answer": first_chars(&answer.join(" "), 600),
            })
        })
        .collect())
}

/// Add the previous subject only for an explicit referential follow-up.
pub fn retrieval_question(question: &str, previous: &[Value]) -> String {
    match previous.last() {
        Some(last) if REFERENCE.is_match(question.trim()) => {
            let subject = first_chars(last["question"].as_str().unwrap_or(""), 200);
            format!("{question} {subject}")
        }
        _ => question.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_referential_follow_ups_add_the_previous_subject() {
        let previous = [json!({"question": "결제 프로젝트 일정"})];
        assert_eq!(
            retrieval_question("그때 결정은?", &previous),
            "그때 결정은? 결제 프로젝트 일정"
        );
        assert_eq!(
            retrieval_question(" Why was it late?", &previous),
            " Why was it late? 결제 프로젝트 일정"
        );
        assert_eq!(retrieval_question("새 질문", &previous), "새 질문");
        assert_eq!(retrieval_question("그때 결정은?", &[]), "그때 결정은?");
    }

    #[test]
    fn conversations_group_runs_and_context_is_bounded() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&folder.path().join("index.sqlite3"), 4).unwrap();
        let epoch = json!("e1");
        for n in 0..25 {
            let (cid, run_epoch) = if n == 0 {
                ("c2", "e1")
            } else {
                ("c1", if n == 1 { "old" } else { "e1" })
            };
            let payload = json!({
                "conversation_id": cid, "vault_epoch": run_epoch, "question": format!("질문 {n}"),
                "sentences": [{"text": "가".repeat(400)}, {"text": "나".repeat(400)}],
            });
            store
                .with(|db| {
                    Ok(db.execute(
                        "INSERT INTO runs VALUES(?,?,?,?)",
                        (
                            format!("r{n:02}"),
                            format!("2026-09-{:02}", n + 1),
                            format!("질문 {n}"),
                            payload.to_string(),
                        ),
                    )?)
                })
                .unwrap();
        }
        let groups = recent(&store).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[0],
            json!({"id": "c1", "question": "질문 1", "updated_at": "2026-09-25", "turns": 24})
        );
        let found = context(&store, Some("c1"), &epoch).unwrap();
        assert_eq!(found.len(), 20, "the latest 20 turns, all from this epoch");
        assert_eq!(found[0]["question"], "질문 5");
        assert_eq!(found[0]["answer"].as_str().unwrap().chars().count(), 600);
        assert!(context(&store, None, &epoch).unwrap().is_empty());
        assert_eq!(turns(&store, "c1", 50).unwrap().len(), 24);
    }
}
