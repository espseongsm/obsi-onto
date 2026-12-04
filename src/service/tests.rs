//! Vault settings, the indexing loop, suggestions, history retention and relationship review.
//! Python reference: `tests/test_api_watcher.py`, `tests/test_suggestions.py`,
//! `tests/test_retention.py`, `tests/test_search.py` and `tests/test_graph.py`.

use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use crate::dates::stamp;
use crate::jobs::store;
use crate::testing::{Answer, Fixture, llm};

fn wait_until(check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if check() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for the service");
}

fn suggestions(fixture: &Fixture) -> Value {
    fixture
        .service
        .store
        .get("suggestions")
        .unwrap()
        .unwrap_or_default()
}

/// Valid suggested questions, one for each sampled note title.
fn questions(user: &Value) -> Answer {
    let items: Vec<Value> = user["evidence"]
        .as_array()
        .unwrap()
        .iter()
        .take(6)
        .map(|row| {
            let title = row["title"].as_str().unwrap();
            json!({"title": title, "question": format!("{title}에 적힌 검토 내용을 알려줘"),
                   "topic": title, "citations": [row["citation"]]})
        })
        .collect();
    Answer::Content(json!({"questions": items}).to_string())
}

fn ago(days: f64) -> String {
    stamp(SystemTime::now() - Duration::from_secs_f64(days * 86_400.0))
}

/// A saved answer `days` old.
fn run(fixture: &Fixture, days: f64, conversation: Option<&str>, text: &str) -> String {
    let rid = store::new_id();
    let payload = json!({
        "id": rid,
        "question": "project question",
        "conversation_id": conversation.unwrap_or(&rid),
        "vault_epoch": fixture.service.store.get("vault_epoch").unwrap(),
        "sentences": [{"text": text}],
        "evidence": [{"text": text}],
    });
    let created = ago(days);
    fixture
        .service
        .store
        .transaction(|db| {
            let values = (&rid, &created, "project question", payload.to_string());
            Ok(db.execute("INSERT INTO runs VALUES(?,?,?,?)", values)?)
        })
        .unwrap();
    rid
}

/// A question job `days` old, completed with `run_id` or waiting for the user.
fn job(
    fixture: &Fixture,
    days: f64,
    run_id: Option<&str>,
    conversation: Option<&str>,
    context: Vec<Value>,
) -> String {
    let db = &fixture.service.store;
    let request = json!({"question": "project question", "conversation_id": conversation});
    let (mut item, _) = store::create(db, &store::new_id(), &request, context).unwrap();
    if let Some(run_id) = run_id {
        item.payload["run_id"] = json!(run_id);
    }
    item.payload["snapshot"] = json!({"evidence": [{"text": "saved private evidence"}]});
    let state = if run_id.is_some() {
        "completed"
    } else {
        "awaiting_user"
    };
    store::save(db, &mut item, state, "Saved", json!({})).unwrap();
    let created = ago(days);
    db.transaction(|db| {
        Ok(db.execute(
            "UPDATE query_jobs SET created_at=? WHERE id=?",
            (&created, &item.id),
        )?)
    })
    .unwrap();
    item.id
}

fn ids(fixture: &Fixture, sql: &str) -> Vec<String> {
    fixture
        .rows(sql)
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn register_checks_the_folder_and_rules_and_resets_only_on_change() {
    let fixture = Fixture::new();
    let service = &fixture.service;
    let root = fixture.root.to_string_lossy().to_string();
    let error = |path: &str, rules: &[&str]| {
        let rules: Vec<String> = rules.iter().map(|rule| rule.to_string()).collect();
        service.register(path, &rules, "").unwrap_err().to_string()
    };
    assert_eq!(
        error("/missing/vault", &[]),
        "Enter the path to an existing vault folder."
    );
    assert!(error(&root, &["/etc"]).starts_with("Excluded paths"));
    assert!(error(&root, &["a/../b"]).starts_with("Excluded paths"));
    let other = fixture.root.parent().unwrap().join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(error(&other.to_string_lossy(), &[]).starts_with("Delete the current local index"));
    service.register(&root, &["Private".into()], "").unwrap();
    service
        .store
        .put("suggestions", json!({"state": "ready", "items": [1]}))
        .unwrap();
    service.register(&root, &["Private".into()], "").unwrap();
    assert_eq!(suggestions(&fixture)["state"], "ready");
    service
        .register(&root, &["Private".into(), "기존.md".into()], "")
        .unwrap();
    assert_eq!(suggestions(&fixture)["state"], "pending");
    assert_eq!(
        service.status().unwrap()["excludes"],
        json!(["Private", "기존.md"])
    );
}

#[test]
fn status_reports_counts_and_clear_deletes_the_index_but_not_notes() {
    let fixture = Fixture::new();
    let note = fixture.write("노트.md", "## 업무\n결제 검토");
    fixture.reconcile();
    let status = fixture.service.status().unwrap();
    assert_eq!(status["counts"]["ready"], 1);
    assert_eq!(status["vault"], json!(fixture.root.to_string_lossy()));
    assert_eq!(status["watching"], false);
    let epoch = fixture.service.store.get("vault_epoch").unwrap();
    fixture.service.clear().unwrap();
    let cleared = fixture.service.status().unwrap();
    assert!(cleared["vault"].is_null() && cleared["notes"].as_array().unwrap().is_empty());
    assert_ne!(fixture.service.store.get("vault_epoch").unwrap(), epoch);
    assert!(note.exists());
}

#[test]
fn startup_indexes_and_reconciles_an_offline_change() {
    let fixture = Fixture::new();
    let file = fixture.write("노트.md", "첫 기록");
    fixture.reconcile();
    std::fs::write(&file, "종료 중 변경한 기록").unwrap();
    fixture.service.start().unwrap();
    wait_until(|| {
        !fixture
            .rows("SELECT id FROM sections WHERE text LIKE '%종료 중%'")
            .is_empty()
    });
    wait_until(|| suggestions(&fixture)["state"] == "fallback");
    assert_eq!(suggestions(&fixture)["items"][0]["title"], "노트");
}

#[test]
fn model_suggestions_are_published_once_and_changes_hide_old_cards() {
    let (url, calls) = llm(|task, user| {
        assert_eq!(task, "suggestions");
        questions(user)
    });
    let fixture = Fixture::with_llm(Some(&url));
    fixture.write("프로젝트.md", "## 업무\n시연 일정과 계약 검토");
    fixture.write("투자.md", "## 투자\n현금흐름을 검토한 기록");
    fixture.write("Private/비밀.md", "비밀 자료");
    fixture.reconcile();
    let service = &fixture.service;
    service.reset_suggestions().unwrap();
    service.refresh_suggestions().unwrap();
    let cached = suggestions(&fixture);
    assert_eq!(cached["state"], "ready");
    assert_eq!(cached["items"].as_array().unwrap().len(), 2);
    assert!(cached["items"][0]["sources"][0].get("text").is_none());
    assert!(!cached.to_string().contains("비밀"));
    service.refresh_suggestions().unwrap();
    assert_eq!(calls.lock().len(), 1);
    let root = fixture.root.to_string_lossy().to_string();
    service
        .register(&root, &["Private".into(), "투자.md".into()], "")
        .unwrap();
    assert_eq!(suggestions(&fixture)["state"], "pending");
    assert!(
        service.status().unwrap()["suggestions"]["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    fixture.reconcile();
    service.refresh_suggestions().unwrap();
    let updated = suggestions(&fixture);
    let titles: Vec<&Value> = updated["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| &i["title"])
        .collect();
    assert_eq!(titles, [&json!("프로젝트")]);
}

#[test]
fn a_failed_model_uses_note_titles_without_repeated_calls() {
    for failure in ["status", "citation", "topic", "format"] {
        let (url, calls) = llm(move |_, user| {
            let Answer::Content(text) = questions(user) else {
                unreachable!()
            };
            let mut output: Value = serde_json::from_str(&text).unwrap();
            match failure {
                "status" => return Answer::Status(500),
                "citation" => output["questions"][0]["citations"] = json!(["S999999"]),
                "topic" => {
                    output["questions"][0]["topic"] = json!("가상기업");
                    output["questions"][0]["question"] = json!("가상기업은 어떤가?");
                }
                _ => output = json!({"questions": "invalid"}),
            }
            Answer::Content(output.to_string())
        });
        let fixture = Fixture::with_llm(Some(&url));
        fixture.write("실제 노트.md", "실제 판단 근거");
        fixture.reconcile();
        fixture.service.reset_suggestions().unwrap();
        fixture.service.refresh_suggestions().unwrap();
        let result = suggestions(&fixture);
        assert_eq!(result["state"], "fallback", "{failure}");
        assert!(
            result["items"][0]["question"]
                .as_str()
                .unwrap()
                .contains("실제 노트")
        );
        fixture.service.refresh_suggestions().unwrap();
        assert_eq!(calls.lock().len(), 1);
    }
}

#[test]
fn a_source_changed_during_generation_is_not_published() {
    let folder = std::sync::Arc::new(parking_lot::Mutex::new(None::<std::path::PathBuf>));
    let file = folder.clone();
    let (url, _) = llm(move |_, user| {
        std::fs::write(file.lock().as_ref().unwrap(), "다른 판단으로 변경").unwrap();
        questions(user)
    });
    let fixture = Fixture::with_llm(Some(&url));
    *folder.lock() = Some(fixture.write("변경.md", "이전 판단 근거"));
    fixture.reconcile();
    fixture.service.reset_suggestions().unwrap();
    fixture.service.refresh_suggestions().unwrap();
    let result = suggestions(&fixture);
    assert_eq!(result["state"], "empty");
    assert!(result["items"].as_array().unwrap().is_empty());
}

#[test]
fn review_publishes_a_quoted_relationship_until_the_source_changes() {
    let (url, _) = llm(|task, user| {
        assert_eq!(task, "extract");
        let source = user["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["text"].as_str().unwrap().contains("검토만"));
        Answer::Content(
            json!({"candidates": [{
                "citation": source.unwrap()["citation"], "kind": "Activity", "topic": "A기업",
                "quote": "A기업 매수는 검토만 했다.", "event_date": "2026-09-24",
                "activity_state": "planned",
            }]})
            .to_string(),
        )
    });
    let fixture = Fixture::with_llm(Some(&url));
    let file = fixture.write("노트.md", "## 투자\nA기업 매수는 검토만 했다.");
    fixture.reconcile();
    let service = &fixture.service;
    let run = service
        .ask(&json!({"question": "A기업 매수", "mode": "lexical", "generate": false}))
        .unwrap();
    let created = service.extract(run["id"].as_str().unwrap()).unwrap();
    let cid = created["created"][0].as_i64().unwrap();
    assert!(fixture.rows("SELECT event_date FROM candidates")[0]["event_date"].is_null());
    let mentions = || {
        let ontology = service.ontology.lock();
        ontology.graph.triples().any(|triple| {
            triple
                .iter()
                .any(|term| format!("{term:?}").contains("A기업"))
        })
    };
    assert!(!mentions());
    service.review(cid, true).unwrap();
    assert!(mentions());
    std::fs::write(&file, "## 투자\nA기업 기록 수정").unwrap();
    fixture.reconcile();
    assert!(fixture.rows("SELECT id FROM candidates").is_empty());
    assert!(service.review(cid, false).is_err());
}

#[test]
fn history_is_kept_by_default_and_storage_is_reported() {
    let fixture = Fixture::new();
    let rid = run(&fixture, 400.0, None, "saved private evidence");
    let model = fixture.service.config.data_dir.join("models/weights.bin");
    std::fs::create_dir_all(model.parent().unwrap()).unwrap();
    std::fs::write(&model, b"model fixture").unwrap();
    assert!(fixture.service.cleanup_if_due().is_none());
    let status = fixture.service.status().unwrap();
    let history = json!({"retention_days": 0, "runs": 1, "conversations": 1, "jobs": 0, "storage_warning": null});
    assert_eq!(status["history"], history);
    assert_eq!(status["storage_usage"]["models_bytes"], 13);
    assert!(status["storage_usage"]["database_bytes"].as_u64().unwrap() > 0);
    assert_eq!(
        crate::conversations::turns(&fixture.service.store, &rid, 50)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn cleanup_removes_expired_history_jobs_and_copied_context() {
    let fixture = Fixture::new();
    let cid = store::new_id();
    let text = "saved private evidence";
    let expired = run(&fixture, 30.0 + 1e-6, Some(&cid), text);
    let kept = run(&fixture, 29.99, Some(&cid), text);
    let recent = run(&fixture, 1.0, Some(&cid), text);
    let expired_job = job(&fixture, 31.0, None, None, Vec::new());
    let associated = job(&fixture, 1.0, Some(&expired), None, Vec::new());
    let context = vec![json!({"question": "project question", "answer": text})];
    let context_job = job(&fixture, 1.0, None, Some(&cid), context);
    let independent = job(&fixture, 1.0, Some(&recent), None, Vec::new());
    let deleted = fixture.service.cleanup(30).unwrap();
    assert_eq!(
        (
            deleted["deleted_runs"].as_i64(),
            deleted["deleted_jobs"].as_i64()
        ),
        (Some(1), Some(3))
    );
    let mut runs = ids(&fixture, "SELECT id FROM runs");
    runs.sort();
    let mut expected = vec![kept, recent];
    expected.sort();
    assert_eq!(runs, expected);
    assert_eq!(ids(&fixture, "SELECT id FROM query_jobs"), [independent]);
    for jid in [expired_job, associated, context_job] {
        let events = fixture
            .service
            .store
            .rows("SELECT * FROM query_events WHERE job_id=?", [&jid])
            .unwrap();
        assert!(events.is_empty());
    }
    assert_eq!(
        crate::conversations::turns(&fixture.service.store, &cid, 50)
            .unwrap()
            .len(),
        2
    );
    assert!(fixture.service.cleanup(0).is_err() && fixture.service.cleanup(45).is_err());
}

#[test]
fn opting_in_reclaims_pages_and_keeps_the_index_and_models() {
    let fixture = Fixture::new();
    let note = fixture.write("keep.md", "project evidence remains");
    fixture.reconcile();
    let service = &fixture.service;
    let epoch = service.store.get("vault_epoch").unwrap();
    run(&fixture, 100.0, None, &"private evidence ".repeat(100_000));
    run(&fixture, 1.0, None, "saved private evidence");
    let model = service.config.data_dir.join("models/weights.bin");
    std::fs::create_dir_all(model.parent().unwrap()).unwrap();
    std::fs::write(&model, b"unchanged model").unwrap();
    let bytes = |usage: Value| {
        usage["database_bytes"].as_i64().unwrap() + usage["wal_bytes"].as_i64().unwrap()
    };
    let before = bytes(service.usage().unwrap());
    let saved = service.configure_retention(90).unwrap();
    assert_eq!(
        (
            saved["deleted_runs"].as_i64(),
            saved["retention_days"].as_i64()
        ),
        (Some(1), Some(90))
    );
    assert_eq!(
        service.store.get("history_retention_days").unwrap(),
        Some(json!(90))
    );
    assert!(
        service.cleanup_if_due().is_none(),
        "cleanup runs at most once a day"
    );
    assert!(
        bytes(service.usage().unwrap()) < before && saved["reclaimed_bytes"].as_i64().unwrap() > 0
    );
    assert_eq!(service.store.get("vault_epoch").unwrap(), epoch);
    for table in ["notes", "sections"] {
        assert!(!fixture.rows(&format!("SELECT id FROM {table}")).is_empty());
    }
    assert!(!fixture.rows("SELECT rowid FROM vectors").is_empty());
    assert_eq!(
        std::fs::read_to_string(note).unwrap(),
        "project evidence remains"
    );
    assert_eq!(std::fs::read(model).unwrap(), b"unchanged model");
    assert_eq!(service.configure_retention(0).unwrap()["deleted_runs"], 0);
    assert!(service.configure_retention(45).is_err());
}

#[test]
fn cleanup_prevents_a_late_model_answer_from_being_saved() {
    for context_history in [false, true] {
        let (entered, entered_signal) = mpsc::channel::<()>();
        let (release_signal, release) = mpsc::channel::<()>();
        let release = parking_lot::Mutex::new(release);
        let (url, _) = llm(move |_, user| {
            let _ = entered.send(());
            let _ = release.lock().recv_timeout(Duration::from_secs(5));
            crate::testing::cite_first(user, "late private answer")
        });
        let fixture = Fixture::with_llm(Some(&url));
        fixture.write("keep.md", "project evidence remains");
        fixture.reconcile();
        let cid = store::new_id();
        if context_history {
            run(&fixture, 31.0, Some(&cid), "saved private evidence");
        }
        let conversation = if context_history {
            json!(cid)
        } else {
            Value::Null
        };
        let request = json!({"question": "project", "mode": "lexical", "generate": true, "conversation_id": conversation});
        let service = &fixture.service;
        let jid = service.submit(&request, None).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string();
        entered_signal.recv_timeout(Duration::from_secs(3)).unwrap();
        if !context_history {
            let old = ago(31.0);
            service
                .store
                .transaction(|db| {
                    Ok(db.execute(
                        "UPDATE query_jobs SET created_at=? WHERE id=?",
                        (&old, &jid),
                    )?)
                })
                .unwrap();
        }
        assert_eq!(service.cleanup(30).unwrap()["deleted_jobs"], 1);
        release_signal.send(()).unwrap();
        service.wait_job(&jid);
        assert!(fixture.rows("SELECT id FROM runs").is_empty());
        assert!(
            service
                .store
                .rows("SELECT id FROM query_jobs WHERE id=?", [&jid])
                .unwrap()
                .is_empty()
        );
        assert!(
            service
                .store
                .rows("SELECT * FROM query_events WHERE job_id=?", [&jid])
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn cleanup_discards_a_late_relationship_extraction() {
    let (entered, entered_signal) = mpsc::channel::<()>();
    let (release_signal, release) = mpsc::channel::<()>();
    let release = parking_lot::Mutex::new(release);
    let (url, _) = llm(move |_, user| {
        let _ = entered.send(());
        let _ = release.lock().recv_timeout(Duration::from_secs(5));
        let source = &user["evidence"][0];
        let candidate = json!({"citation": source["citation"], "kind": "Claim", "topic": "project", "quote": source["text"]});
        Answer::Content(json!({"candidates": [candidate]}).to_string())
    });
    let fixture = Fixture::with_llm(Some(&url));
    fixture.write("keep.md", "project evidence remains");
    fixture.reconcile();
    let service = fixture.service.clone();
    let result = service
        .ask(&json!({"question": "project", "mode": "lexical", "generate": false}))
        .unwrap();
    let rid = result["id"].as_str().unwrap().to_string();
    let old = ago(31.0);
    service
        .store
        .transaction(|db| Ok(db.execute("UPDATE runs SET created_at=? WHERE id=?", (&old, &rid))?))
        .unwrap();
    let worker = {
        let service = service.clone();
        std::thread::spawn(move || service.extract(&rid))
    };
    entered_signal.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(service.cleanup(30).unwrap()["deleted_runs"], 1);
    release_signal.send(()).unwrap();
    let error = worker.join().unwrap().unwrap_err();
    assert!(error.to_string().contains("deleted"));
    assert!(fixture.rows("SELECT id FROM candidates").is_empty());
}
