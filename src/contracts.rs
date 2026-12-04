//! Bounded API and model contracts for durable question workflows.
//! Python reference: `app/query_contracts.py` and the request models of `app/api.py`.
//! A failed check is `Error::Unprocessable`, which the API sends as HTTP 422, as FastAPI does.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::dates::iso_date;
use crate::error::{Error, Result};

mod outputs;
#[cfg(test)]
mod tests;

pub use outputs::{answer_output, conflict_output, draft_sentences};

static CONVERSATION_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{32}$").unwrap());
static REQUEST_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_-]+$").unwrap());

fn failure(loc: &[Value], kind: &str, msg: &str) -> Value {
    json!({"type": kind, "loc": loc, "msg": msg})
}

pub fn unprocessable(loc: &[Value], kind: &str, msg: &str) -> Error {
    Error::Unprocessable(vec![failure(loc, kind, msg)])
}

/// A model validator's error after the field checks passed.
fn value_error(message: &str) -> Error {
    unprocessable(
        &[json!("body")],
        "value_error",
        &format!("Value error, {message}"),
    )
}

/// Field checks for one JSON object. Strict models (Python `strict=True`) take only exact
/// types and refuse unknown fields; other models convert simple values and ignore extras.
pub struct Fields<'a> {
    object: Map<String, Value>,
    loc: Vec<Value>,
    strict: bool,
    errors: &'a mut Vec<Value>,
}

impl<'a> Fields<'a> {
    pub fn new(
        value: &Value,
        loc: Vec<Value>,
        strict: bool,
        known: &[&str],
        errors: &'a mut Vec<Value>,
    ) -> Self {
        let object = match value {
            Value::Object(object) => object.clone(),
            _ => {
                errors.push(failure(&loc, "model_type", "Input should be an object"));
                Map::new()
            }
        };
        if strict {
            for name in object.keys().filter(|name| !known.contains(&name.as_str())) {
                let mut at = loc.clone();
                at.push(json!(name));
                errors.push(failure(
                    &at,
                    "extra_forbidden",
                    "Extra inputs are not permitted",
                ));
            }
        }
        Self {
            object,
            loc,
            strict,
            errors,
        }
    }

    fn fail(&mut self, field: &str, kind: &str, msg: &str) {
        let mut at = self.loc.clone();
        at.push(json!(field));
        self.errors.push(failure(&at, kind, msg));
    }

    /// The field's value; `None` and an error when a required field is missing.
    fn get(&mut self, field: &str, required: bool) -> Option<Value> {
        let value = self.object.get(field).cloned();
        if value.is_none() && required {
            self.fail(field, "missing", "Field required");
        }
        value
    }

    fn checked_text(
        &mut self,
        field: &str,
        value: &Value,
        min: usize,
        max: usize,
        pattern: Option<&Regex>,
    ) -> Option<String> {
        let Some(text) = value.as_str() else {
            self.fail(field, "string_type", "Input should be a valid string");
            return None;
        };
        let length = text.chars().count();
        if length < min {
            self.fail(
                field,
                "string_too_short",
                &format!("String should have at least {min} characters"),
            );
        } else if length > max {
            self.fail(
                field,
                "string_too_long",
                &format!("String should have at most {max} characters"),
            );
        } else if pattern.is_some_and(|pattern| !pattern.is_match(text)) {
            self.fail(
                field,
                "string_pattern_mismatch",
                "String should match pattern",
            );
        } else {
            return Some(text.to_string());
        }
        None
    }

    /// A required text, or `default` when the field is missing.
    pub fn text(
        &mut self,
        field: &str,
        default: Option<&str>,
        min: usize,
        max: usize,
        pattern: Option<&Regex>,
    ) -> String {
        match self.get(field, default.is_none()) {
            Some(value) => self
                .checked_text(field, &value, min, max, pattern)
                .unwrap_or_default(),
            None => default.unwrap_or_default().to_string(),
        }
    }

    /// A text or null; missing means null.
    pub fn optional_text(&mut self, field: &str, max: usize, pattern: Option<&Regex>) -> Value {
        match self.get(field, false) {
            None | Some(Value::Null) => Value::Null,
            Some(value) => json!(self.checked_text(field, &value, 0, max, pattern)),
        }
    }

    pub fn flag(&mut self, field: &str, default: Option<bool>) -> bool {
        let Some(value) = self.get(field, default.is_none()) else {
            return default.unwrap_or_default();
        };
        let lax = |value: &Value| match value {
            Value::Number(n) if n.as_i64() == Some(0) => Some(false),
            Value::Number(n) if n.as_i64() == Some(1) => Some(true),
            Value::String(text) => match text.to_lowercase().as_str() {
                "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
                "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
                _ => None,
            },
            _ => None,
        };
        match value {
            Value::Bool(flag) => flag,
            other if !self.strict && lax(&other).is_some() => lax(&other).unwrap_or_default(),
            _ => {
                self.fail(field, "bool_type", "Input should be a valid boolean");
                false
            }
        }
    }

    pub fn choice(&mut self, field: &str, options: &[&str], default: Option<&str>) -> String {
        let Some(value) = self.get(field, default.is_none()) else {
            return default.unwrap_or_default().to_string();
        };
        match value.as_str().filter(|text| options.contains(text)) {
            Some(text) => text.to_string(),
            None => {
                self.fail(
                    field,
                    "literal_error",
                    &format!("Input should be one of {}", options.join(", ")),
                );
                String::new()
            }
        }
    }

    /// A whole number, at least `min`; one of `options` when there are some.
    pub fn integer(&mut self, field: &str, min: i64, options: &[i64]) -> i64 {
        let Some(value) = self.get(field, true) else {
            return 0;
        };
        match value.as_i64() {
            Some(number) if !options.is_empty() && !options.contains(&number) => {
                self.fail(
                    field,
                    "literal_error",
                    "Input should be one of the listed values",
                );
                0
            }
            Some(number) if number < min => {
                self.fail(
                    field,
                    "greater_than_equal",
                    &format!("Input should be greater than or equal to {min}"),
                );
                0
            }
            Some(number) => number,
            None => {
                self.fail(field, "int_type", "Input should be a valid integer");
                0
            }
        }
    }

    pub fn number(&mut self, field: &str, min: f64, max: f64) -> f64 {
        let Some(value) = self.get(field, true) else {
            return 0.0;
        };
        let number = match &value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) if !self.strict => text.trim().parse().ok(),
            _ => None,
        };
        match number {
            Some(number) if (min..=max).contains(&number) => number,
            Some(_) => {
                self.fail(
                    field,
                    "range",
                    &format!("Input should be between {min} and {max}"),
                );
                0.0
            }
            None => {
                self.fail(field, "float_type", "Input should be a valid number");
                0.0
            }
        }
    }

    /// A list of texts with at most `max` items; missing means empty.
    pub fn texts(&mut self, field: &str, max: usize) -> Vec<String> {
        let Some(value) = self.get(field, false) else {
            return Vec::new();
        };
        let items = value.as_array().cloned().unwrap_or_default();
        if !value.is_array() || items.len() > max || items.iter().any(|item| !item.is_string()) {
            self.fail(
                field,
                "list_type",
                &format!("Input should be a list of at most {max} strings"),
            );
            return Vec::new();
        }
        items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()
    }

    pub fn value(&mut self, field: &str) -> Option<Value> {
        self.get(field, true)
    }
}

/// Run `check` on a fresh error list and fail with all errors that it found.
pub fn checked<T>(check: impl FnOnce(&mut Vec<Value>) -> T) -> Result<T> {
    let mut errors = Vec::new();
    let result = check(&mut errors);
    if errors.is_empty() {
        Ok(result)
    } else {
        Err(Error::Unprocessable(errors))
    }
}

const QUESTION_FIELDS: [&str; 7] = [
    "question",
    "conversation_id",
    "domain",
    "start",
    "end",
    "mode",
    "generate",
];

fn question_fields(fields: &mut Fields) -> Value {
    json!({
        "question": fields.text("question", None, 1, 3000, None),
        "conversation_id": fields.optional_text("conversation_id", usize::MAX, Some(&CONVERSATION_ID)),
        "domain": fields.choice("domain", &["all", "work", "investment", "personal"], Some("all")),
        "start": fields.optional_text("start", 10, None),
        "end": fields.optional_text("end", 10, None),
        "mode": fields.choice("mode", &["lexical", "semantic", "hybrid"], Some("hybrid")),
        "generate": fields.flag("generate", Some(true)),
    })
}

fn question_rules(question: &Value) -> Result<()> {
    if question["question"]
        .as_str()
        .unwrap_or("")
        .trim()
        .is_empty()
    {
        return Err(value_error("Enter a question."));
    }
    let date = |key: &str| question[key].as_str().filter(|value| !value.is_empty());
    let (start, end) = (date("start"), date("end"));
    if [start, end]
        .into_iter()
        .flatten()
        .any(|value| iso_date(value).as_deref() != Some(value))
    {
        return Err(value_error("Enter dates in YYYY-MM-DD format."));
    }
    if let (Some(start), Some(end)) = (start, end)
        && start > end
    {
        return Err(value_error("The start date is later than the end date."));
    }
    Ok(())
}

/// A question with every field, defaults filled in (Python `Question.model_dump()`).
pub fn question(value: &Value) -> Result<Value> {
    let result = checked(|errors| {
        let mut fields = Fields::new(value, vec![json!("body")], true, &QUESTION_FIELDS, errors);
        question_fields(&mut fields)
    })?;
    question_rules(&result)?;
    Ok(result)
}

/// A question job request: the question and its request ID.
pub fn job_input(value: &Value) -> Result<(Value, String)> {
    let known: Vec<&str> = QUESTION_FIELDS
        .iter()
        .copied()
        .chain(["request_id"])
        .collect();
    let (result, request_id) = checked(|errors| {
        let mut fields = Fields::new(value, vec![json!("body")], true, &known, errors);
        let result = question_fields(&mut fields);
        (
            result,
            fields.text("request_id", None, 16, 80, Some(&REQUEST_ID)),
        )
    })?;
    question_rules(&result)?;
    Ok((result, request_id))
}

/// A reply to a clarification question.
pub fn clarification(value: &Value) -> Result<Value> {
    let known = [
        "request_id",
        "question_id",
        "version",
        "choice",
        "explanation",
    ];
    let result = checked(|errors| {
        let mut fields = Fields::new(value, vec![json!("body")], true, &known, errors);
        json!({
            "request_id": fields.text("request_id", None, 16, 80, Some(&REQUEST_ID)),
            "question_id": fields.text("question_id", None, 1, 80, None),
            "version": fields.integer("version", 1, &[]),
            "choice": fields.choice("choice", &["a", "b", "both", "defer", "explain"], None),
            "explanation": fields.text("explanation", Some(""), 0, 2000, None),
        })
    })?;
    if result["choice"] == "explain"
        && result["explanation"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty()
    {
        return Err(value_error("Enter your confirmation."));
    }
    Ok(result)
}
