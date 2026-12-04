//! Safe YAML with bounded construction; aliases are not accepted in indexed metadata.
//! Plain scalars follow the YAML 1.1 rules of the Python implementation (PyYAML).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

use crate::dates::valid_date;
use crate::error::{Error, Result, invalid};
use crate::pyjson;

const SYNTAX: &str = "Check the frontmatter YAML syntax.";

fn pattern(source: &str) -> Regex {
    Regex::new(&format!(r"\A(?:{source})\z")).unwrap()
}

static INTEGER: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+",
    )
});
static FLOAT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"[-+]?[0-9][0-9_]*\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
    )
});
static TIMESTAMP: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})(?:(?:[Tt]|[ \t]+)([0-9]{1,2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]*))?(?:[ \t]*(Z|([-+])([0-9]{1,2})(?::([0-9]{2}))?))?)?",
    )
});

fn integer(text: &str) -> Option<i64> {
    let clean = text.replace('_', "");
    let (negative, digits) = match clean.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, clean.strip_prefix('+').unwrap_or(&clean)),
    };
    let value = if digits == "0" {
        Some(0)
    } else if let Some(binary) = digits.strip_prefix("0b") {
        i64::from_str_radix(binary, 2).ok()
    } else if let Some(hex) = digits.strip_prefix("0x") {
        i64::from_str_radix(hex, 16).ok()
    } else if digits.starts_with('0') {
        i64::from_str_radix(digits, 8).ok()
    } else if digits.contains(':') {
        digits.split(':').try_fold(0i64, |sum, part| {
            sum.checked_mul(60)?.checked_add(part.parse().ok()?)
        })
    } else {
        digits.parse().ok()
    };
    value.map(|number| if negative { -number } else { number })
}

/// The text that Python shows for a YAML date or date and time.
fn timestamp(text: &str) -> Option<Result<Value>> {
    let found = TIMESTAMP.captures(text)?;
    // A date without a time needs two digits for the month and for the day.
    if found.get(4).is_none() && text.len() != 10 {
        return None;
    }
    let number = |index: usize| {
        found
            .get(index)
            .map_or(0, |part| part.as_str().parse().unwrap_or(0))
    };
    let (year, month, day) = (number(1), number(2), number(3));
    if !valid_date(year, month, day) {
        return Some(invalid(SYNTAX));
    }
    let mut result = format!("{year:04}-{month:02}-{day:02}");
    if found.get(4).is_some() {
        let (hour, minute, second) = (number(4), number(5), number(6));
        if hour > 23 || minute > 59 || second > 59 {
            return Some(invalid(SYNTAX));
        }
        result += &format!(" {hour:02}:{minute:02}:{second:02}");
        let fraction: String = found
            .get(7)
            .map_or("", |part| part.as_str())
            .chars()
            .take(6)
            .collect();
        if !fraction.trim_matches('0').is_empty() {
            result += &format!(".{fraction:0<6}");
        }
        if found.get(8).is_some() {
            let sign = found.get(9).map_or("+", |part| part.as_str());
            result += &format!("{sign}{:02}:{:02}", number(10), number(11));
        }
    }
    Some(Ok(json!(result)))
}

fn plain(text: &str) -> Result<Value> {
    Ok(match text {
        "" | "~" | "null" | "Null" | "NULL" => Value::Null,
        "yes" | "Yes" | "YES" | "true" | "True" | "TRUE" | "on" | "On" | "ON" => json!(true),
        "no" | "No" | "NO" | "false" | "False" | "FALSE" | "off" | "Off" | "OFF" => json!(false),
        _ if INTEGER.is_match(text) => integer(text).map_or_else(|| json!(text), |n| json!(n)),
        _ if FLOAT.is_match(text) => {
            let number: Option<f64> = text.replace('_', "").to_lowercase().parse().ok();
            number.map_or_else(|| json!(text), |n| json!(n))
        }
        _ => match timestamp(text) {
            Some(value) => value?,
            None => json!(text),
        },
    })
}

struct Loader<'a> {
    parser: Parser<std::str::Chars<'a>>,
    depth: usize,
    nodes: usize,
}

impl Loader<'_> {
    fn next(&mut self) -> Result<Event> {
        match self.parser.next_token() {
            Ok((event, _)) => Ok(event),
            Err(_) => invalid(SYNTAX),
        }
    }

    fn node(&mut self, event: Event) -> Result<Value> {
        if matches!(event, Event::Alias(_)) {
            return invalid("YAML aliases in frontmatter are not supported.");
        }
        self.nodes += 1;
        self.depth += 1;
        if self.depth > 20 || self.nodes > 4000 {
            return invalid("The frontmatter structure is too complex.");
        }
        let value = match event {
            Event::Scalar(text, style, _, tag) => {
                let string = tag.is_some_and(|tag| tag.suffix == "str");
                if style == TScalarStyle::Plain && !string {
                    plain(&text)?
                } else {
                    json!(text)
                }
            }
            Event::SequenceStart(..) => {
                let mut items = Vec::new();
                loop {
                    match self.next()? {
                        Event::SequenceEnd => break,
                        event => items.push(self.node(event)?),
                    }
                }
                Value::Array(items)
            }
            Event::MappingStart(..) => {
                let mut items = Map::new();
                loop {
                    let key = match self.next()? {
                        Event::MappingEnd => break,
                        event => self.node(event)?,
                    };
                    if key.is_array() || key.is_object() {
                        return invalid(SYNTAX);
                    }
                    let key = match key {
                        Value::String(text) => text,
                        other => pyjson::dumps(&other),
                    };
                    let event = self.next()?;
                    let value = self.node(event)?;
                    items.insert(key, value);
                }
                Value::Object(items)
            }
            _ => return invalid(SYNTAX),
        };
        self.depth -= 1;
        Ok(value)
    }
}

/// True for the values that Python treats as false: null, false, zero and empty values.
pub fn empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(items) => items.is_empty(),
    }
}

pub fn load_metadata(raw: &str) -> Result<Map<String, Value>> {
    if raw.len() > 64 * 1024 {
        return invalid("Frontmatter must be no larger than 64 KiB.");
    }
    let mut loader = Loader {
        parser: Parser::new_from_str(raw),
        depth: 0,
        nodes: 0,
    };
    let mut value = Value::Null;
    let mut documents = 0;
    loop {
        match loader.next()? {
            Event::StreamStart | Event::DocumentEnd => {}
            Event::StreamEnd => break,
            Event::DocumentStart => {
                documents += 1;
                if documents > 1 {
                    return invalid(SYNTAX);
                }
            }
            event => value = loader.node(event)?,
        }
    }
    match value {
        value if empty(&value) => Ok(Map::new()),
        Value::Object(items) => Ok(items),
        _ => Err(Error::Invalid(
            "Frontmatter must be a mapping of properties.".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(raw: &str) -> Value {
        Value::Object(load_metadata(raw).unwrap())
    }

    #[test]
    fn reads_values_like_the_python_loader() {
        assert_eq!(
            load(
                "domain: work\ndate: 2026-09-01\ntopics: [프로젝트1, B]\ndone: yes\nn: 010\nt: 1:30\nf: 1.50\ns: '12'\ne: 1e3\nx: ~\n"
            ),
            json!({"domain": "work", "date": "2026-09-01", "topics": ["프로젝트1", "B"],
                   "done": true, "n": 8, "t": 90, "f": 1.5, "s": "12", "e": "1e3", "x": null})
        );
        assert_eq!(
            load(
                "a: 2026-9-1\na2: 2026-9-1 1:02:03\nb: 2026-09-01T10:00:00\nc: 2026-09-01 10:00:00.5 +9\nd: 2026-09-01t01:02:03Z"
            ),
            json!({"a": "2026-9-1", "a2": "2026-09-01 01:02:03", "b": "2026-09-01 10:00:00",
                   "c": "2026-09-01 10:00:00.500000+09:00", "d": "2026-09-01 01:02:03+00:00"})
        );
        assert_eq!(load("1: a\ntrue: b\n"), json!({"1": "a", "true": "b"}));
        assert_eq!(load(""), json!({}));
        assert_eq!(load("# comment only\n"), json!({}));
    }

    #[test]
    fn rejects_unsafe_or_wrong_structures() {
        let message = |raw: &str| load_metadata(raw).unwrap_err().to_string();
        assert!(message("a: &x 1\nb: *x").contains("aliases"));
        assert!(message("- a\n- b").contains("mapping"));
        assert!(message("a: [1, 2").contains("syntax"));
        assert!(message("a: 2026-13-45").contains("syntax"));
        assert!(message(&"a: ".to_string().add_nested(25)).contains("too complex"));
        assert!(message(&format!("a: [{}]", "1,".repeat(4001))).contains("too complex"));
        assert!(message(&format!("a: {}", "x".repeat(70_000))).contains("64 KiB"));
    }

    trait Nested {
        fn add_nested(&self, depth: usize) -> String;
    }

    impl Nested for String {
        fn add_nested(&self, depth: usize) -> String {
            format!("{self}{}1{}", "[".repeat(depth), "]".repeat(depth))
        }
    }
}
