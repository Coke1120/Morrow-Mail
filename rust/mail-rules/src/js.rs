use serde_json::Value;

pub fn whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(v) => v.as_f64().is_some_and(|n| n != 0.0),
        Value::String(v) => !v.is_empty(),
        _ => true,
    }
}

pub fn string(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(v) => v.to_string(),
        Value::Number(v) => {
            let n = v.as_f64().unwrap_or_default();
            let size = n.abs();
            if size == 0.0 {
                "0".into()
            } else if size < 1e-6 {
                format!("{n:e}")
            } else if size >= 1e21 {
                format!("{n:e}").replace('e', "e+")
            } else {
                n.to_string()
            }
        }
        Value::String(v) => v.clone(),
        Value::Array(v) => v
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    string(item)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

pub fn string_or_empty(value: &Value) -> String {
    if truthy(value) {
        string(value)
    } else {
        String::new()
    }
}

pub fn number_or_zero(value: &Value) -> f64 {
    match value {
        Value::Bool(v) => u8::from(*v).into(),
        Value::Number(n) => n.as_f64().unwrap_or_default(),
        Value::String(_) | Value::Array(_) => parse_number(&string(value)),
        _ => 0.0,
    }
}

fn parse_number(value: &str) -> f64 {
    let raw = value.trim_matches(whitespace);
    match raw {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let radix = match raw.as_bytes().get(..2) {
        Some(b"0x" | b"0X") => 16,
        Some(b"0o" | b"0O") => 8,
        Some(b"0b" | b"0B") => 2,
        _ => {
            if raw
                .bytes()
                .all(|c| matches!(c, b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E'))
            {
                return raw.parse().unwrap_or_default();
            }
            return 0.0;
        }
    };
    raw[2..]
        .chars()
        .try_fold(0.0, |n, c| {
            Some(n * f64::from(radix) + f64::from(c.to_digit(radix)?))
        })
        .unwrap_or_default()
}
