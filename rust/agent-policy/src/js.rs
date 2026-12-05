use crate::Error;
use serde_json::{Map, Value};

pub(crate) fn whitespace(ch: char) -> bool {
    matches!(ch, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(whitespace)
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        _ => true,
    }
}

pub(crate) fn or<'a>(value: &'a Value, fallback: &'a Value) -> &'a Value {
    if truthy(value) {
        value
    } else {
        fallback
    }
}

pub(crate) fn number_text(n: f64) -> String {
    match n.abs() {
        0.0 => "0".into(),
        magnitude if magnitude < 1e-6 => format!("{n:e}"),
        magnitude if magnitude >= 1e21 => format!("{n:e}").replace('e', "e+"),
        _ => n.to_string(),
    }
}

pub(crate) fn keys(map: &Map<String, Value>) -> Vec<&String> {
    let mut keys: Vec<_> = map.keys().collect();
    keys.sort_by_key(|key| {
        key.parse::<u32>()
            .ok()
            .filter(|&index| index.to_string() == **key)
            .unwrap_or(u32::MAX)
    });
    keys
}

/// Object keys and numbers follow the JSON.stringify form used in saved consent.
pub(crate) fn write_json(value: &Value, output: &mut String) {
    match value {
        Value::Number(number) => output.push_str(&number_text(number.as_f64().unwrap_or_default())),
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                write_json(item, output);
            }
            output.push(']');
        }
        Value::Object(map) => {
            output.push('{');
            for (index, key) in keys(map).into_iter().enumerate() {
                if index != 0 {
                    output.push(',');
                }
                output.push_str(&Value::String(key.clone()).to_string());
                output.push(':');
                write_json(&map[key], output);
            }
            output.push('}');
        }
        _ => output.push_str(&value.to_string()),
    }
}

pub(crate) fn string(value: Option<&Value>) -> Result<String, Error> {
    Ok(match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(value)) => value.to_string(),
        Some(Value::Number(value)) => number_text(value.as_f64().unwrap_or_default()),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(list)) => list
            .iter()
            .map(|item| {
                if item.is_null() {
                    Ok(String::new())
                } else {
                    string(Some(item))
                }
            })
            .collect::<Result<Vec<_>, _>>()?
            .join(","),
        Some(Value::Object(map)) if map.contains_key("toString") => {
            return Err(Error::new("Cannot convert object to primitive value"));
        }
        Some(Value::Object(_)) => "[object Object]".into(),
    })
}

pub(crate) fn text(value: &Value) -> Result<String, Error> {
    if truthy(value) {
        string(Some(value))
    } else {
        Ok(String::new())
    }
}

pub(crate) fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(crate) fn object(value: &Value) -> bool {
    value.is_object() || value.is_array()
}

/// JavaScript can cut a surrogate pair. Keep the resulting code units intact.
pub(crate) fn units(text: &str, max: usize) -> Vec<u16> {
    text.encode_utf16().take(max).collect()
}

pub(crate) fn clip(value: &Value, max: usize) -> Result<Vec<u16>, Error> {
    Ok(units(trim(&text(value)?), max))
}

pub(crate) fn number(value: Option<&Value>) -> Result<f64, Error> {
    Ok(match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(value)) => u8::from(*value).into(),
        Some(Value::Number(value)) => value.as_f64().unwrap_or(f64::NAN),
        _ => {
            let text = string(value)?;
            let trimmed = trim(&text);
            let radix = match trimmed.as_bytes().get(..2) {
                Some(b"0x" | b"0X") => 16,
                Some(b"0o" | b"0O") => 8,
                Some(b"0b" | b"0B") => 2,
                _ if trimmed.is_empty() => return Ok(0.0),
                _ => return Ok(trimmed.parse().unwrap_or(f64::NAN)),
            };
            if trimmed.len() == 2 {
                return Ok(f64::NAN);
            }
            trimmed[2..]
                .chars()
                .try_fold(0.0, |n, ch| {
                    Some(n * f64::from(radix) + f64::from(ch.to_digit(radix)?))
                })
                .unwrap_or(f64::NAN)
        }
    })
}
