//! Question jobs: progress, conflicts and clarifications, model waits and restarts.
//! Python reference: `tests/test_query_jobs.py`, `tests/test_search_only.py` and
//! `tests/test_conversations.py`.

use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::search::tests::FakeEmbedder;
use crate::testing::{Answer, Fixture, cite_first, config, llm};

fn finish(service: &Service, jid: &str, expected: &str) -> Value {
    service.wait_job(jid);
    let job = service.job(jid, None).unwrap();
    assert_eq!(job["state"], expected, "{job}");
    job
}

fn submit(service: &Arc<Service>, changes: Value) -> String {
    let mut request =
        json!({"question": "프로젝트 B 출시일", "mode": "lexical", "generate": false});
    request
        .as_object_mut()
        .unwrap()
        .extend(changes.as_object().unwrap().clone());
    service.submit(&request, None).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

fn conflict_notes(fixture: &Fixture) -> std::path::PathBuf {
    let a = fixture.write(
        "회의.md",
        "---\ndate: 2026-09-28\n---\n프로젝트 B 출시일: 2026-10-01",
    );
    fixture.write(
        "계획.md",
        "---\ndate: 2026-09-28\n---\n프로젝트 B 출시일: 2026-10-15",
    );
    fixture.reconcile();
    a
}

fn reply(job: &Value, choice: &str) -> Value {
    json!({
        "request_id": store::new_id(),
        "question_id": job["confirmation"]["id"],
        "version": job["confirmation"]["version"],
        "choice": choice,
        "explanation": "",
    })
}

fn runs(fixture: &Fixture) -> usize {
    fixture.rows("SELECT id FROM runs").len()
}

#[test]
fn progress_and_idempotent_creation() {
    let fixture = Fixture::new();
    fixture.write("업무.md", "프로젝트 B 출시일을 검토했다.");
    fixture.reconcile();
    let service = &fixture.service;
    let request = json!({"question": "프로젝트 B", "mode": "lexical", "generate": false});
    let rid = store::new_id();
    let first = service.submit(&request, Some(rid.clone())).unwrap();
    let second = service.submit(&request, Some(rid.clone())).unwrap();
    assert_eq!(first["id"], second["id"]);
    let job = finish(service, first["id"].as_str().unwrap(), "completed");
    let states: Vec<&str> = job["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["state"].as_str().unwrap())
        .collect();
    assert_eq!(
        (states[0], *states.last().unwrap()),
        ("queued", "completed")
    );
    for stage in [
        "retrieving",
        "verifying",
        "checking_conflicts",
        "generating",
        "finalizing",
    ] {
        assert!(states.contains(&stage), "{stage}");
    }
    let seqs: Vec<i64> = job["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, (1..=job["seq"].as_i64().unwrap()).collect::<Vec<_>>());
    assert!(!job["result"]["evidence"].as_array().unwrap().is_empty());
    assert_eq!(runs(&fixture), 1);
    let other = json!({"question": "다른 질문", "mode": "lexical", "generate": false});
    assert!(service.submit(&other, Some(rid)).is_err());
}

#[test]
fn conflict_wait_reply_and_duplicate_resume() {
    let fixture = Fixture::new();
    conflict_notes(&fixture);
    let service = &fixture.service;
    let jid = submit(service, json!({}));
    let job = finish(service, &jid, "awaiting_user");
    assert_eq!(runs(&fixture), 0);
    let nodes = job["graph"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.iter().filter(|n| n["conflict"] == true).count(), 2);
    assert!(
        job["graph"]["edges"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "conflict_candidate")
    );
    assert_eq!(
        overlay(&job["graph"], &[job["confirmation"].clone()]),
        job["graph"]
    );
    let response = reply(&job, "b");
    service.clarify(&jid, &response).unwrap();
    let result = finish(service, &jid, "completed")["result"].clone();
    let duplicate = service.clarify(&jid, &response).unwrap();
    assert_eq!(duplicate["result"]["id"], result["id"]);
    assert_eq!(runs(&fixture), 1);
    assert_eq!(result["clarifications"][0]["source"], "user_clarification");
    assert_eq!(result["clarifications"][0]["scope"], "this_answer");
    assert!(fixture.rows("SELECT id FROM candidates").is_empty());
    let mut changed = response.clone();
    changed["choice"] = json!("a");
    assert!(service.clarify(&jid, &changed).is_err());
}

#[test]
fn defer_keeps_both_sources_without_model_generation() {
    let (url, calls) = llm(|_, _| Answer::Status(500));
    let fixture = Fixture::with_llm(Some(&url));
    conflict_notes(&fixture);
    let service = &fixture.service;
    let jid = submit(service, json!({"generate": true}));
    let job = finish(service, &jid, "awaiting_user");
    service.clarify(&jid, &reply(&job, "defer")).unwrap();
    let result = finish(service, &jid, "completed")["result"].clone();
    assert_eq!(result["generated"], false);
    assert_eq!(result["evidence"].as_array().unwrap().len(), 2);
    assert_eq!(result["conflicts"][0]["status"], "deferred");
    assert!(
        calls.lock().is_empty(),
        "a deferred choice must not call the model"
    );
}

#[test]
fn a_source_change_while_waiting_invalidates_the_choice() {
    let fixture = Fixture::new();
    let file = conflict_notes(&fixture);
    let service = &fixture.service;
    let jid = submit(service, json!({}));
    let job = finish(service, &jid, "awaiting_user");
    let mut old = reply(&job, "b");
    old["version"] = json!(99);
    assert!(service.clarify(&jid, &old).is_err());
    std::fs::write(file, "프로젝트 B 출시일이 변경됐다.").unwrap();
    service.clarify(&jid, &reply(&job, "b")).unwrap();
    let changed = service.job(&jid, None).unwrap();
    assert_eq!(changed["state"], "stale");
    assert!(
        changed["clarifications"].as_array().unwrap().is_empty()
            && changed["confirmation"].is_null()
    );
    assert_eq!(runs(&fixture), 0);
}

#[test]
fn a_model_wait_allows_indexing_and_discards_invalid_results() {
    for action in ["cancel", "clear", "exclude", "edit", "other_note"] {
        let (entered, entered_signal) = mpsc::channel::<()>();
        let (release_signal, release) = mpsc::channel::<()>();
        let release = parking_lot::Mutex::new(release);
        let (url, _) = llm(move |_, user| {
            let _ = entered.send(());
            let _ = release.lock().recv_timeout(Duration::from_secs(5));
            cite_first(user, "모델 답변")
        });
        let fixture = Fixture::with_llm(Some(&url));
        let file = fixture.write("업무.md", "프로젝트 B 출시일 확인");
        fixture.reconcile();
        let service = &fixture.service;
        let jid = submit(service, json!({"generate": true}));
        entered_signal.recv_timeout(Duration::from_secs(3)).unwrap();
        {
            let held = service.operation.try_lock_for(Duration::from_secs(1));
            assert!(
                held.is_some(),
                "the model wait must not hold the operation lock"
            );
            match action {
                "cancel" => drop(service.cancel(&jid).unwrap()),
                "clear" => service.clear().unwrap(),
                "exclude" => {
                    let root = fixture.root.to_string_lossy().to_string();
                    service
                        .register(
                            &root,
                            &["업무.md".to_string()],
                            crate::indexer::DAILY_PATTERN,
                        )
                        .unwrap();
                }
                "edit" => {
                    std::fs::write(&file, "다른 근거로 변경").unwrap();
                    service
                        .reconcile(Some(&["업무.md".to_string()].into()))
                        .unwrap();
                }
                _ => {
                    fixture.write("새 기록.md", "무관한 기록 생성");
                    service
                        .reconcile(Some(&["새 기록.md".to_string()].into()))
                        .unwrap();
                }
            }
        }
        release_signal.send(()).unwrap();
        service.wait_job(&jid);
        match action {
            "clear" | "cancel" | "exclude" => assert_eq!(runs(&fixture), 0, "{action}"),
            "edit" => {
                let result = finish(service, &jid, "completed")["result"].clone();
                assert_eq!(result["generated"], false);
                assert!(result["evidence"].as_array().unwrap().is_empty());
            }
            _ => assert_eq!(
                finish(service, &jid, "completed")["result"]["generated"],
                true
            ),
        }
    }
}

#[test]
fn awaiting_user_survives_a_restart_without_automatic_approval() {
    let folder = tempfile::tempdir().unwrap();
    let base = folder.path().canonicalize().unwrap();
    let root = base.join("vault");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(
        root.join("회의.md"),
        "---\ndate: 2026-09-28\n---\n프로젝트 B 출시일: 2026-10-01",
    )
    .unwrap();
    std::fs::write(
        root.join("계획.md"),
        "---\ndate: 2026-09-28\n---\n프로젝트 B 출시일: 2026-10-15",
    )
    .unwrap();
    let open = || Service::new(config(base.join("data"), None), Arc::new(FakeEmbedder)).unwrap();
    let service = open();
    service
        .store
        .put("vault", json!(root.to_string_lossy()))
        .unwrap();
    service.reconcile(None).unwrap();
    let jid = submit(&service, json!({}));
    let original = finish(&service, &jid, "awaiting_user");
    service.close();
    drop(service);
    let recovered = open();
    let job = recovered.job(&jid, None).unwrap();
    assert_eq!(job["state"], "awaiting_user");
    assert_eq!(job["confirmation"], original["confirmation"]);
    assert!(
        recovered
            .store
            .rows("SELECT id FROM runs", [])
            .unwrap()
            .is_empty()
    );
    recovered.clarify(&jid, &reply(&job, "both")).unwrap();
    finish(&recovered, &jid, "completed");
    recovered.close();
}

#[test]
fn running_jobs_are_interrupted_on_restart_and_events_are_bounded() {
    let fixture = Fixture::new();
    let store = &fixture.service.store;
    let (mut job, _) = store::create(
        store,
        &store::new_id(),
        &json!({"question": "업무"}),
        Vec::new(),
    )
    .unwrap();
    for _ in 0..70 {
        store::save(store, &mut job, "retrieving", "실행 중", json!({})).unwrap();
    }
    assert_eq!(store::events(store, &job.id, 0).unwrap().len(), 64);
    store::init(store).unwrap();
    assert_eq!(store::get(store, &job.id).unwrap().state, "interrupted");
}

#[test]
fn the_answer_draft_is_shown_while_the_model_writes() {
    let (url, _) = llm(|_, user| {
        let citation = user["evidence"][0]["citation"]
            .as_str()
            .unwrap()
            .to_string();
        Answer::Parts(vec![
            r#"{"sentences":[{"text":"출시일은 아직"#.to_string(),
            format!(r#" 확인 중입니다.","citations":["{citation}"]}}]}}"#),
        ])
    });
    let fixture = Fixture::with_llm(Some(&url));
    fixture.write("업무.md", "프로젝트 B 출시일 확인");
    fixture.reconcile();
    let service = &fixture.service;
    let jid = submit(service, json!({"generate": true}));
    let mut seen = None;
    for _ in 0..100 {
        let seq = service.job(&jid, None).unwrap()["seq"].as_i64().unwrap();
        let polled = service.job(&jid, Some(seq)).unwrap();
        if polled["draft"] == json!(["출시일은 아직"]) {
            seen = Some(polled);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // Polling sees the unverified text even though no progress event was added.
    assert_eq!(
        seen.expect("a draft while the model writes")["unchanged"],
        true
    );
    let job = finish(service, &jid, "completed");
    assert_eq!(job["result"]["generated"], true);
    assert_eq!(
        job["result"]["sentences"][0]["text"],
        "출시일은 아직 확인 중입니다."
    );
    assert_eq!(job["draft"], json!([]));
}

fn ask_twice(fixture: &Fixture, sources: usize) -> Value {
    fixture.write("프로젝트.md", "프로젝트 도입 근거를 검토한다. #업무");
    if sources == 2 {
        fixture.write("검토.md", "프로젝트 검색 기능을 확인한다. #업무");
    }
    fixture.reconcile();
    let mut last = Value::Null;
    for _ in 0..2 {
        let result = fixture
            .service
            .ask(&json!({"question": "프로젝트", "generate": true}))
            .unwrap();
        assert_eq!(result["generated"], false);
        assert_eq!(result["evidence"].as_array().unwrap().len(), sources);
        assert!(!result["graph"]["nodes"].as_array().unwrap().is_empty());
        let texts = |key: &str| {
            let items = result[key].as_array().unwrap().iter();
            items
                .map(|item| item["text"].as_str().unwrap_or("").to_string())
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(texts("sentences"), texts("evidence"));
        last = result;
    }
    last
}

#[test]
fn settings_failures_stop_generation_until_restart() {
    for (code, sources) in [(401, 1), (403, 2), (404, 1)] {
        let (url, calls) = llm(move |_, _| Answer::Status(code));
        let fixture = Fixture::with_llm(Some(&url));
        ask_twice(&fixture, sources);
        let first = if sources == 2 { "conflicts" } else { "answer" };
        assert_eq!(*calls.lock(), [first]);
        let status = fixture.service.status().unwrap();
        assert_eq!(status["generation_enabled"], false);
        assert!(
            status["generation_reason"]
                .as_str()
                .unwrap()
                .contains("restart")
        );
    }
}

#[test]
fn temporary_failures_pause_generation_then_retry() {
    for (code, sources) in [(429, 1), (503, 2)] {
        let (url, calls) = llm(move |_, _| Answer::Status(code));
        let fixture = Fixture::with_llm(Some(&url));
        ask_twice(&fixture, sources);
        let first = if sources == 2 { "conflicts" } else { "answer" };
        // The pause skips later calls, so each question does not wait on the provider again.
        assert_eq!(*calls.lock(), [first]);
        assert_eq!(
            fixture.service.status().unwrap()["generation_enabled"],
            true
        );
        fixture.service.generator.end_pause();
        fixture
            .service
            .ask(&json!({"question": "프로젝트", "generate": true}))
            .unwrap();
        assert_eq!(*calls.lock(), [first, first]);
    }
}

#[test]
fn an_invalid_response_falls_back_for_that_answer_only() {
    for sources in [1, 2] {
        let (url, calls) = llm(|_, _| Answer::Content("{\"choices\": []}".into()));
        let fixture = Fixture::with_llm(Some(&url));
        let result = ask_twice(&fixture, sources);
        let expected: Vec<&str> = if sources == 2 {
            vec!["conflicts", "answer"]
        } else {
            vec!["answer"]
        };
        assert_eq!(*calls.lock(), [expected.clone(), expected].concat());
        assert!(fixture.service.status().unwrap()["generation_enabled"] == true);
        assert!(
            result["warnings"]
                .to_string()
                .contains("Answer generation or citation validation failed")
        );
    }
}

#[test]
fn an_unavailable_model_still_searches_without_model_calls() {
    let fixture = Fixture::new();
    let status = fixture.service.status().unwrap();
    assert_eq!(status["generation_enabled"], false);
    fixture.write("프로젝트.md", "프로젝트 도입 근거는 [[검토]]에 정리했다.");
    fixture.write("검토.md", "프로젝트 검색 기능을 검토했다.");
    fixture.reconcile();
    let result = fixture
        .service
        .ask(&json!({"question": "프로젝트", "generate": true}))
        .unwrap();
    assert_eq!(result["generated"], false);
    assert_eq!(result["evidence"].as_array().unwrap().len(), 2);
    assert!(!result["graph"]["edges"].as_array().unwrap().is_empty());
    assert!(
        result["warnings"]
            .as_array()
            .unwrap()
            .contains(&status["generation_reason"])
    );
    let empty = Fixture::new();
    empty
        .service
        .store
        .with(|db| Ok(db.execute("DELETE FROM settings WHERE key='vault'", [])?))
        .unwrap();
    let error = empty
        .service
        .submit(&json!({"question": "프로젝트"}), None)
        .unwrap_err();
    assert_eq!(error.to_string(), "Connect a vault first.");
}

#[test]
fn a_follow_up_uses_the_previous_subject_but_current_sources() {
    let (url, calls) = llm(|_, user| {
        assert!(user.get("previous_conversation").is_none() || user["question"] == "그때 결정은?");
        cite_first(user, "답변")
    });
    let fixture = Fixture::with_llm(Some(&url));
    fixture.write("결제.md", "결제 프로젝트 일정을 검토했다.");
    fixture.write("기타.md", "다른 기록.");
    fixture.reconcile();
    let service = &fixture.service;
    let first = service
        .ask(&json!({"question": "결제 프로젝트", "mode": "lexical"}))
        .unwrap();
    let conversation = first["conversation_id"].clone();
    let follow = service
        .ask(&json!({"question": "그때 결정은?", "mode": "lexical", "conversation_id": conversation}))
        .unwrap();
    assert_eq!(follow["conversation_id"], conversation);
    assert_eq!(follow["evidence"][0]["path"], "결제.md");
    assert_eq!(calls.lock().len(), 2);
    let turns =
        crate::conversations::turns(&service.store, conversation.as_str().unwrap(), 50).unwrap();
    assert_eq!(turns.len(), 2);
}
