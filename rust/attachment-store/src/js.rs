use serde_json::Value;

pub fn trim(text: &str) -> &str {
    text.trim_matches(|c| {
        matches!(c, '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
    })
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        _ => true,
    }
}

pub fn string(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => number(value.as_f64().expect("finite JSON number")),
        Value::Array(values) => values
            .iter()
            .map(|value| {
                if value.is_null() {
                    String::new()
                } else {
                    string(value)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
        _ => value.to_string(),
    }
}

pub fn string_or_empty(value: &Value) -> String {
    if truthy(value) {
        string(value)
    } else {
        String::new()
    }
}

// Use serde_json's shortest round-trip digits with ECMAScript's decimal/exponent cutoffs.
pub fn number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let shortest = serde_json::Number::from_f64(value.abs())
        .expect("finite number")
        .to_string();
    let (mantissa, exponent) = shortest
        .split_once('e')
        .map_or((shortest.as_str(), 0), |(m, e)| {
            (m, e.parse::<i32>().expect("decimal exponent"))
        });
    let integer_digits = mantissa.find('.').unwrap_or(mantissa.len());
    let digits = mantissa.replace('.', "");
    let significant = digits.trim_start_matches('0');
    let point = integer_digits as i32 + exponent - (digits.len() - significant.len()) as i32;
    let digits = significant.trim_end_matches('0');
    if !(-5..=21).contains(&point) {
        let (first, rest) = digits.split_at(1);
        let decimal = if rest.is_empty() { "" } else { "." };
        return format!("{sign}{first}{decimal}{rest}e{:+}", point - 1);
    }
    if point <= 0 {
        return format!("{sign}0.{}{digits}", "0".repeat((-point) as usize));
    }
    let point = point as usize;
    if point >= digits.len() {
        return format!("{sign}{digits}{}", "0".repeat(point - digits.len()));
    }
    let (whole, fraction) = digits.split_at(point);
    format!("{sign}{whole}.{fraction}")
}

pub fn safe_integer(value: &Value) -> Option<i64> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).then_some(n as i64)
}
