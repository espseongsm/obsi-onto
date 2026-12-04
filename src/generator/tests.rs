//! Unavailable settings, failure handling and prompts.
//! Python reference: `tests/test_search_only.py` and `tests/test_generation_config.py`.

use serde_json::json;

use super::*;
use crate::model_http::tests::{Canned, serve};

fn config(url: &str, model: &str, external: bool) -> Config {
    Config {
        generation_url: url.to_string(),
        generation_model: model.to_string(),
        external_generation: external,
        ..Config::from_env().unwrap()
    }
}

fn reply(content: &str) -> Canned {
    Canned::json(
        200,
        &json!({"choices": [{"message": {"content": content}}]}),
    )
}

fn ask(generator: &Generator) -> Result<Value> {
    generator.request("질문", &json!([]), "answer", None, None)
}

#[test]
fn unavailable_settings_explain_the_reason() {
    let cases = [
        ("", "", false, "", "URL and model"),
        ("http://localhost:11434/v1", "", false, "", "URL and model"),
        ("https://example.test/v1", "m", false, "key", "transmission"),
        ("https://example.test/v1", "m", true, "", "API key"),
        ("http://example.test/v1", "m", true, "key", "URL"),
        ("https:///v1", "m", true, "key", "URL"),
        ("https://example.test:bad/v1", "m", true, "key", "URL"),
        ("http://[bad/v1", "m", false, "", "URL"),
    ];
    for (url, model, external, key, reason) in cases {
        let generator = Generator::new(&config(url, model, external), key);
        assert!(!generator.enabled(), "{url}");
        assert!(
            generator.unavailable_reason().unwrap().contains(reason),
            "{url}"
        );
        assert!(ask(&generator).is_err());
    }
}

#[test]
fn local_llm_without_api_key_is_supported() {
    let (url, server) = serve(vec![reply(r#"{"sentences": []}"#)]);
    let generator = Generator::new(&config(&url, "test-model", false), "");
    assert!(generator.enabled() && generator.unavailable_reason().is_none());
    assert_eq!(ask(&generator).unwrap(), json!({"sentences": []}));
    let received = server.join().unwrap();
    // "Bearer " with an empty key; the server trims the space at the end of a header value.
    assert_eq!(received[0]["authorization"], "Bearer");
    assert_eq!(received[0]["body"]["model"], "test-model");
}

#[test]
fn settings_failures_stop_generation_until_restart() {
    for code in [401, 403, 404] {
        let (url, server) = serve(vec![Canned::json(code, &json!({}))]);
        let generator = Generator::new(&config(&url, "m", false), "");
        assert!(ask(&generator).is_err());
        assert!(!generator.enabled());
        assert!(generator.unavailable_reason().unwrap().contains("restart"));
        assert_eq!(server.join().unwrap().len(), 1);
    }
}

#[test]
fn temporary_failures_pause_generation_then_retry() {
    let (url, server) = serve(vec![
        Canned::json(503, &json!({})),
        reply(r#"{"sentences": []}"#),
    ]);
    let generator = Generator::new(&config(&url, "m", false), "");
    assert_eq!(ask(&generator).unwrap_err().to_string(), PAUSED_REASON);
    // The pause skips later calls, so each question does not wait on the provider again.
    assert_eq!(ask(&generator).unwrap_err().to_string(), PAUSED_REASON);
    assert!(generator.enabled());
    generator.end_pause();
    assert!(ask(&generator).is_ok());
    assert_eq!(server.join().unwrap().len(), 2);
    let offline = Generator::new(&config("http://127.0.0.1:1/v1", "m", false), "");
    assert_eq!(ask(&offline).unwrap_err().to_string(), PAUSED_REASON);
}

#[test]
fn invalid_replies_fall_back_for_that_answer_only() {
    let (url, server) = serve(vec![
        Canned::json(200, &json!({"choices": []})),
        reply("not json"),
        reply(r#"{"sentences": []}"#),
    ]);
    let generator = Generator::new(&config(&url, "m", false), "");
    assert_eq!(ask(&generator).unwrap_err().to_string(), INVALID_REPLY);
    assert_eq!(ask(&generator).unwrap_err().to_string(), INVALID_REPLY);
    assert!(ask(&generator).is_ok());
    server.join().unwrap();
}

#[test]
fn prompts_default_to_english_and_keep_context_separate() {
    let (url, server) = serve(vec![reply("{}"), reply("{}"), reply("{}")]);
    let generator = Generator::new(&config(&url, "m", false), "");
    let evidence = json!([{"citation": "S1", "text": "근거", "record_date": null, "heading": ""}]);
    generator
        .request("질문?", &evidence, "answer", None, None)
        .unwrap();
    let context = json!({
        "clarifications": [{"choice": "a"}],
        "conversation": [{"question": "이전", "answer": "답"}],
    });
    generator
        .request("그럼?", &evidence, "conflicts", Some(&context), None)
        .unwrap();
    let empty = json!({"clarifications": [], "conversation": []});
    generator
        .request("질문", &evidence, "suggestions", Some(&empty), None)
        .unwrap();
    let received = server.join().unwrap();
    let system = |n: usize| {
        received[n]["body"]["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let user = |n: usize| {
        received[n]["body"]["messages"][1]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(system(0).starts_with(
        "Write generated answers, suggested questions, and explanations in English by default, even"
    ));
    assert!(system(0).ends_with(
        r#"다음 JSON 형식만 출력한다: {"sentences":[{"text":"...","citations":["S123"]}]}"#
    ));
    assert_eq!(
        user(0),
        r#"{"task": "answer", "question": "질문?", "evidence": [{"citation": "S1", "text": "근거", "record_date": null, "heading": ""}]}"#
    );
    assert!(system(1).contains("최대 3개") && system(1).contains("user_clarification은"));
    assert!(system(1).contains("previous_conversation은"));
    let second: Value = serde_json::from_str(&user(1)).unwrap();
    assert_eq!(second["user_clarification"], context["clarifications"]);
    assert_eq!(second["previous_conversation"], context["conversation"]);
    assert!(
        !user(2).contains("user_clarification") && !system(2).contains("previous_conversation은")
    );
    assert_eq!(
        received[0]["body"]["response_format"],
        json!({"type": "json_object"})
    );
}

#[test]
fn streamed_answers_report_text_and_large_evidence_is_not_sent() {
    let generator = Generator::new(&config("http://127.0.0.1:1/v1", "m", false), "");
    let huge = json!([{"text": "가".repeat(100_000)}]);
    let error = generator
        .request("q", &huge, "answer", None, None)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The evidence is too large to send to the model."
    );
    assert!(generator.enabled());

    let body = json!({"choices": [{"message": {"content": "{\"sentences\": []}"}}]});
    let (url, server) = serve(vec![Canned::json(200, &body)]);
    let generator = Generator::new(&config(&url, "m", false), "");
    let mut seen = Vec::new();
    let mut report = |text: &str| seen.push(text.to_string());
    let output = generator.request("q", &json!([]), "answer", None, Some(&mut report));
    assert_eq!(output.unwrap(), json!({"sentences": []}));
    assert_eq!(server.join().unwrap()[0]["body"]["stream"], true);
}
