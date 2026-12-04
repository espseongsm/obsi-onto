//! Text forms that match the Python implementation, so both write the same database values.

use serde_json::Value;

fn float(number: f64) -> String {
    let text = serde_json::to_string(&number).unwrap_or_default();
    // Python writes 1e+16 and 1e-05; serde_json writes 1e16 and 1e-5.
    let Some((mantissa, exponent)) = text.split_once('e') else {
        return text;
    };
    let (sign, digits) = match exponent.strip_prefix('-') {
        Some(digits) => ('-', digits),
        None => ('+', exponent.strip_prefix('+').unwrap_or(exponent)),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

fn string(text: &str, ascii: bool, output: &mut String) {
    output.push('"');
    for character in text.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{8}' => output.push_str("\\b"),
            '\u{c}' => output.push_str("\\f"),
            ' '..='~' => output.push(character),
            _ if !ascii && character >= ' ' => output.push(character),
            _ => {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    output.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    output.push('"');
}

fn write(value: &Value, ascii: bool, output: &mut String) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(flag) => output.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) if number.is_f64() => {
            output.push_str(&float(number.as_f64().unwrap_or_default()));
        }
        Value::Number(number) => output.push_str(&number.to_string()),
        Value::String(text) => string(text, ascii, output),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                write(item, ascii, output);
            }
            output.push(']');
        }
        Value::Object(items) => {
            output.push('{');
            for (index, (key, item)) in items.iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                string(key, ascii, output);
                output.push_str(": ");
                write(item, ascii, output);
            }
            output.push('}');
        }
    }
}

/// The same text as Python `json.dumps(value)`: ASCII only, with `, ` and `: ` separators.
pub fn dumps(value: &Value) -> String {
    let mut output = String::new();
    write(value, true, &mut output);
    output
}

/// Python `json.dumps(value, ensure_ascii=False)`.
pub fn dumps_unicode(value: &Value) -> String {
    let mut output = String::new();
    write(value, false, &mut output);
    output
}

/// The same text as Python `str(value)` for scalars. Lists and mappings use the JSON form.
pub fn text(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) if number.is_f64() => float(number.as_f64().unwrap_or_default()),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => dumps(other),
    }
}

/// A missing or null value gives no strings; a list gives one string for each item.
pub fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(text).collect(),
        Some(other) => vec![text(other)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_python_json_and_str() {
        let value =
            json!({"topics": ["프로젝트", "a\"b"], "n": 1, "f": 1.0, "big": 1e16, "x": null});
        assert_eq!(
            dumps(&value),
            r#"{"topics": ["\ud504\ub85c\uc81d\ud2b8", "a\"b"], "n": 1, "f": 1.0, "big": 1e+16, "x": null}"#
        );
        assert_eq!(dumps(&json!("😀")), r#""\ud83d\ude00""#);
        assert_eq!(
            strings(Some(&json!([true, 2, 1.5, "a"]))),
            ["True", "2", "1.5", "a"]
        );
        assert_eq!(strings(Some(&json!("one"))), ["one"]);
        assert!(strings(Some(&Value::Null)).is_empty());
    }
}
