//! The bounded shapes of model outputs, and the readable part of an answer while it streams.
//! Python reference: `AnswerOutput`, `ConflictOutput` and `draft_sentences` in
//! `app/query_contracts.py`.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{Fields, checked, failure};
use crate::error::Result;

static CITATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^S\d+$").unwrap());
static DRAFT_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""text"\s*:\s*"((?:[^"\\]|\\.)*)"#).unwrap());
static CUT_ESCAPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\u[0-9a-fA-F]{0,3}$").unwrap());

/// The items of a list with `min..=max` items; no items and an error for anything else.
fn list<'v>(
    value: Option<&'v Value>,
    at: &[Value],
    (min, max): (usize, usize),
    errors: &mut Vec<Value>,
) -> &'v [Value] {
    match value.and_then(Value::as_array) {
        Some(items) if (min..=max).contains(&items.len()) => items,
        _ => {
            if value.is_some() {
                errors.push(failure(
                    at,
                    "list_length",
                    &format!("List should have {min} to {max} items"),
                ));
            }
            &[]
        }
    }
}

fn at(base: &[Value], more: impl Into<Value>) -> Vec<Value> {
    let mut path = base.to_vec();
    path.push(more.into());
    path
}

/// The sentences of a model answer (Python `AnswerOutput`).
pub fn answer_output(output: &Value) -> Result<Vec<Value>> {
    checked(|errors| {
        let value =
            Fields::new(output, Vec::new(), true, &["sentences"], errors).value("sentences");
        let base = [json!("sentences")];
        let mut sentences = Vec::new();
        for (index, entry) in list(value.as_ref(), &base, (1, 40), errors)
            .iter()
            .enumerate()
        {
            let place = at(&base, index);
            let mut fields =
                Fields::new(entry, place.clone(), true, &["text", "citations"], errors);
            let text = fields.text("text", None, 1, 5000, None);
            let citations = fields.value("citations");
            let place = at(&place, "citations");
            for (number, citation) in list(citations.as_ref(), &place, (1, 24), errors)
                .iter()
                .enumerate()
            {
                if !citation
                    .as_str()
                    .is_some_and(|text| CITATION.is_match(text))
                {
                    errors.push(failure(
                        &at(&place, number),
                        "string_pattern_mismatch",
                        "String should match pattern",
                    ));
                }
            }
            sentences.push(json!({"text": text, "citations": citations}));
        }
        sentences
    })
}

/// The conflict candidates of a model reply (Python `ConflictOutput`), in field order.
pub fn conflict_output(output: &Value) -> Result<Vec<Value>> {
    checked(|errors| {
        let value =
            Fields::new(output, Vec::new(), true, &["conflicts"], errors).value("conflicts");
        let base = [json!("conflicts")];
        let known = ["subject", "question", "reason", "classification", "a", "b"];
        let mut conflicts = Vec::new();
        for (index, entry) in list(value.as_ref(), &base, (0, 3), errors)
            .iter()
            .enumerate()
        {
            let place = at(&base, index);
            let mut item = Fields::new(entry, place.clone(), true, &known, errors);
            let mut result = json!({
                "subject": item.text("subject", None, 1, 120, None),
                "question": item.text("question", None, 1, 400, None),
                "reason": item.text("reason", None, 1, 600, None),
                "classification": item.choice("classification", &["incompatible", "needs_context"], None),
            });
            let sides = [("a", item.value("a")), ("b", item.value("b"))];
            for (name, side) in sides {
                let Some(side) = side else { continue };
                let mut fields = Fields::new(
                    &side,
                    at(&place, name),
                    true,
                    &["citation", "quote"],
                    errors,
                );
                result[name] = json!({
                    "citation": fields.text("citation", None, 0, usize::MAX, Some(&CITATION)),
                    "quote": fields.text("quote", None, 1, 1000, None),
                });
            }
            conflicts.push(result);
        }
        conflicts
    })
}

/// Sentence texts from a partial `AnswerOutput` JSON reply; the last one may be cut off.
pub fn draft_sentences(content: &str) -> Vec<String> {
    let mut texts = Vec::new();
    for found in DRAFT_TEXT.captures_iter(content) {
        let raw = CUT_ESCAPE.replace(&found[1], "");
        // Python `json.loads(..., strict=False)` also accepts raw control characters.
        let escaped: String = raw
            .chars()
            .map(|c| {
                if c < ' ' {
                    format!("\\u{:04x}", c as u32)
                } else {
                    c.to_string()
                }
            })
            .collect();
        let Ok(text) = serde_json::from_str::<String>(&format!("\"{escaped}\"")) else {
            break;
        };
        if !text.is_empty() {
            texts.push(text);
        }
    }
    texts
}
