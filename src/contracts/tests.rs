//! Request and model output contracts.

use super::*;

fn kinds(error: Error) -> Vec<String> {
    match error {
        Error::Unprocessable(items) => items
            .iter()
            .map(|item| item["type"].as_str().unwrap().to_string())
            .collect(),
        other => panic!("{other}"),
    }
}

#[test]
fn questions_get_defaults_and_strict_checks() {
    let value = question(&json!({"question": "결제"})).unwrap();
    assert_eq!(
        value,
        json!({"question": "결제", "conversation_id": null, "domain": "all", "start": null,
               "end": null, "mode": "hybrid", "generate": true})
    );
    assert_eq!(
        kinds(question(&json!({"question": "x", "start": "invalid"})).unwrap_err()),
        ["value_error"]
    );
    assert_eq!(
        kinds(question(&json!({"question": "  "})).unwrap_err()),
        ["value_error"]
    );
    let later = question(&json!({"question": "x", "start": "2026-02-02", "end": "2026-01-01"}));
    assert!(later.unwrap_err().to_string().contains("later than"));
    assert!(question(&json!({"question": "x", "start": "", "end": "2026-01-01"})).is_ok());
    let wrong = question(&json!({"question": 1, "mode": "x", "generate": "true", "other": 1}));
    assert_eq!(
        kinds(wrong.unwrap_err()),
        [
            "extra_forbidden",
            "string_type",
            "literal_error",
            "bool_type"
        ]
    );
    assert!(question(&json!({"question": "x", "conversation_id": "A".repeat(32)})).is_err());
    assert!(question(&json!({"question": "x".repeat(3001)})).is_err());
    assert!(question(&json!(["x"])).is_err());
}

#[test]
fn job_and_clarification_inputs() {
    let (value, request_id) =
        job_input(&json!({"question": "q", "request_id": "r".repeat(16)})).unwrap();
    assert_eq!(
        (value["mode"].as_str(), request_id.len()),
        (Some("hybrid"), 16)
    );
    assert!(job_input(&json!({"question": "q", "request_id": "short"})).is_err());
    assert!(job_input(&json!({"question": "q", "request_id": "bad id!".repeat(3)})).is_err());
    let reply =
        json!({"request_id": "c".repeat(16), "question_id": "q1", "version": 1, "choice": "a"});
    assert_eq!(clarification(&reply).unwrap()["explanation"], "");
    let explain = json!({"request_id": "c".repeat(16), "question_id": "q1", "version": 1, "choice": "explain", "explanation": " "});
    assert!(
        clarification(&explain)
            .unwrap_err()
            .to_string()
            .contains("Enter your confirmation.")
    );
    let zero =
        json!({"request_id": "c".repeat(16), "question_id": "q1", "version": 0, "choice": "a"});
    assert!(clarification(&zero).is_err());
    let flag =
        json!({"request_id": "c".repeat(16), "question_id": "q1", "version": true, "choice": "a"});
    assert!(clarification(&flag).is_err());
}

#[test]
fn model_outputs_are_bounded() {
    let good = json!({"sentences": [{"text": "a", "citations": ["S1", "S22"]}]});
    assert_eq!(
        answer_output(&good).unwrap(),
        good["sentences"].as_array().unwrap().clone()
    );
    for bad in [
        json!({"sentences": []}),
        json!({"sentences": [{"text": "a", "citations": []}]}),
        json!({"sentences": [{"text": "a", "citations": ["X1"]}]}),
        json!({"sentences": [{"text": "", "citations": ["S1"]}]}),
        json!({"sentences": [{"text": "a", "citations": ["S1"], "extra": 1}]}),
        json!({"answer": "x"}),
    ] {
        assert!(answer_output(&bad).is_err(), "{bad}");
    }
    let side = json!({"citation": "S1", "quote": "q"});
    let conflict = json!({"subject": "s", "question": "q", "reason": "r", "classification": "needs_context", "a": side, "b": side});
    assert_eq!(
        conflict_output(&json!({"conflicts": [conflict.clone()]})).unwrap(),
        std::slice::from_ref(&conflict)
    );
    assert!(
        conflict_output(&json!({"conflicts": []}))
            .unwrap()
            .is_empty()
    );
    assert!(conflict_output(&json!({"conflicts": vec![conflict.clone(); 4]})).is_err());
    let mut wrong = conflict.clone();
    wrong["a"]["citation"] = json!("1");
    assert!(conflict_output(&json!({"conflicts": [wrong]})).is_err());
    assert!(conflict_output(&json!({})).is_err());
}

#[test]
fn draft_sentences_read_a_partial_answer() {
    let partial =
        r#"{"sentences":[{"text":"첫 문장\n","citations":["S1"]},{"text":"둘째 \"인용\" 한"#;
    assert_eq!(draft_sentences(partial), ["첫 문장\n", "둘째 \"인용\" 한"]);
    assert_eq!(
        draft_sentences(r#"{"sentences":[{"text":"끊긴 \u12"#),
        ["끊긴 "]
    );
    assert!(draft_sentences("{").is_empty());
}
