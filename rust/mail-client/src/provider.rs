use crate::js_space;
use chrono::DateTime;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{sync::LazyLock, time::UNIX_EPOCH};

pub const MAX_ERROR_BYTES: usize = 16 * 1024;
pub const ERROR_READ_MS: u64 = 1500;
pub const RATE_LIMIT_PAUSE_MS: f64 = 30_000.0;
pub const RATE_LIMIT_CAP_MS: f64 = 900_000.0;

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BodyMode {
    GmailStream,
    ProviderStream,
    ProviderText,
}

/// Inputs are already read. An iterator can also stop on the first invalid chunk.
pub fn error_json<'a>(
    mode: BodyMode,
    content_length: Option<f64>,
    aborted: bool,
    chunks: impl IntoIterator<Item = Option<&'a [u8]>>,
) -> Option<Value> {
    if aborted || content_length.is_some_and(|n| n > MAX_ERROR_BYTES as f64) {
        return None;
    }
    let mut bytes = Vec::new();
    for (index, chunk) in chunks.into_iter().enumerate() {
        let chunk = chunk?;
        if matches!(mode, BodyMode::ProviderText) && index != 0 {
            return None;
        }
        if chunk.len() > MAX_ERROR_BYTES - bytes.len()
            || matches!(mode, BodyMode::GmailStream) && chunk.is_empty()
        {
            return None;
        }
        bytes.extend_from_slice(chunk);
    }
    serde_json::from_str(&String::from_utf8_lossy(&bytes)).ok()
}

/// An explicit clock and parser keep the host's permissive Date.parse replaceable.
pub fn retry_after_ms(
    explicit_ms: Option<f64>,
    header: Option<&str>,
    fallback: Option<&str>,
    now_ms: i64,
    parse_date: impl FnOnce(&str) -> Option<i64>,
) -> Option<f64> {
    if let Some(ms) = explicit_ms.filter(|n| n.is_finite() && *n >= 0.0) {
        return Some(ms.min(RATE_LIMIT_CAP_MS));
    }
    let text = header
        .filter(|s| !s.is_empty())
        .or(fallback)?
        .trim_matches(js_space);
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if digits(whole) && digits(fraction) {
        return Some((text.parse::<f64>().ok()? * 1000.0).min(RATE_LIMIT_CAP_MS));
    }
    if text.is_empty() {
        return None;
    }
    Some((parse_date(text)?.saturating_sub(now_ms).max(0) as f64).min(RATE_LIMIT_CAP_MS))
}

pub fn parse_retry_date(text: &str) -> Option<i64> {
    if let Ok(time) = httpdate::parse_http_date(text) {
        return time
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis()
            .try_into()
            .ok();
    }
    let time = DateTime::parse_from_rfc3339(text).ok()?;
    (time.timestamp_subsec_nanos() < 1_000_000_000).then(|| time.timestamp_millis())
}

pub fn quota_pause_ms(strikes: f64, hinted: Option<f64>) -> f64 {
    let count = strikes.floor().max(1.0);
    let hint = hinted
        .filter(|n| n.is_finite())
        .map(|n| n.clamp(0.0, RATE_LIMIT_CAP_MS));
    if count < 3.0 {
        return hint.unwrap_or(RATE_LIMIT_PAUSE_MS);
    }
    let step = RATE_LIMIT_PAUSE_MS * 2_f64.powf((count - 1.0).min(8.0));
    step.max(hint.unwrap_or(0.0)).min(RATE_LIMIT_CAP_MS)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ErrorEvidence<'a> {
    pub gmail_diagnostic: Option<Value>,
    pub status: Option<u16>,
    pub code: &'a str,
    pub server_response_code: &'a str,
    pub response_code: &'a str,
    pub response_status: &'a str,
    pub message: &'a str,
    pub response_text: &'a str,
    pub response: &'a str,
    pub authentication_failed: bool,
}

impl ErrorEvidence<'_> {
    pub(crate) fn text(&self) -> String {
        format!("{} {} {}", self.message, self.response_text, self.response)
    }
}

pub fn is_rate_limit(error: &ErrorEvidence<'_>) -> bool {
    if let Some(diagnostic) = error
        .gmail_diagnostic
        .as_ref()
        .filter(|value| value.is_object())
    {
        return diagnostic["category"] == "quota";
    }
    let code = if error.server_response_code.is_empty() {
        error.response_code
    } else {
        error.server_response_code
    };
    static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"rate[^\r\n\u{2028}\u{2029}\u{10000}-\u{10ffff}]?limit|too many requests|throttl|bandwidth|try again later|(?-u:\b429\b)|overquota"
    ).unwrap()
    });
    error.status == Some(429)
        || error.code == "rate_limit"
        || ["LIMIT", "OVERQUOTA", "TOOMANY"]
            .iter()
            .any(|item| code.eq_ignore_ascii_case(item))
        || PATTERN.is_match(&error.text().to_ascii_lowercase())
}

pub(crate) fn operation_issued(method: &str, status: u16) -> bool {
    method != "GET" && (status >= 500 || status == 408)
}

pub fn provider_failure(status: u16) -> &'static str {
    match status {
        400 => "The provider rejected the request format (HTTP 400). Check for an app update.",
        401 => "Authorization expired. Grant access again.",
        403 => "The provider refused this request. Review provider access or organization policy.",
        429 => "The provider is rate limiting requests. Try again shortly.",
        _ => "The provider rejected the request.",
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HttpRejection {
    pub message: &'static str,
    pub code: &'static str,
    pub status: u16,
    pub retryable: bool,
    pub operation_issued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<&'static str>,
}

pub fn http_rejection(
    status: u16,
    url: &str,
    method: &str,
    body: &Value,
    retry: Option<f64>,
) -> HttpRejection {
    let calendar = url.starts_with("https://www.googleapis.com/calendar/v3/");
    let detail = &body["error"];
    let reasons = detail["errors"].as_array().filter(|_| calendar);
    let quota = status == 429
        || status == 403
            && reasons.is_some_and(|items| {
                !items.is_empty()
                    && items.iter().all(|item| {
                        matches!(
                            item["reason"].as_str(),
                            Some(
                                "rateLimitExceeded"
                                    | "userRateLimitExceeded"
                                    | "quotaExceeded"
                                    | "dailyLimitExceeded"
                            )
                        )
                    })
            });
    let permission = status == 403
        && reasons.is_some_and(|items| {
            !items.is_empty()
                && items
                    .iter()
                    .all(|item| item["reason"] == "insufficientPermissions")
        });
    let unsupported = status == 400
        && url.starts_with("https://graph.microsoft.com/")
        && graph_query_hint(detail);
    HttpRejection {
        message: if permission {
            "Calendar permission is missing. Review Calendar access."
        } else {
            provider_failure(if quota { 429 } else { status })
        },
        code: if quota {
            "rate_limit"
        } else if status == 401 || permission {
            "scope_missing"
        } else {
            "provider"
        },
        status,
        retryable: quota,
        operation_issued: operation_issued(method, status),
        retry_after_ms: quota.then(|| retry.unwrap_or(RATE_LIMIT_PAUSE_MS)),
        provider_code: unsupported.then_some("Request_UnsupportedQuery"),
    }
}

fn graph_query_hint(value: &Value) -> bool {
    let text = format!(
        "{} {}",
        js_hint_text(&value["code"]),
        js_hint_text(&value["message"])
    )
    .to_ascii_lowercase();
    [
        "unsupported",
        "inefficientfilter",
        "errorinvalidurl",
        "too complex",
        "not support",
    ]
    .iter()
    .any(|hint| text.contains(hint))
}

fn js_hint_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(js_hint_text).collect::<Vec<_>>().join(","),
        // Other JSON scalars and plain objects cannot contribute a hint.
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_chunk_stops_before_reading_more() {
        let bytes = vec![b' '; MAX_ERROR_BYTES + 1];
        let chunks = std::iter::once(Some(bytes.as_slice())).chain(std::iter::from_fn(|| {
            panic!("read after exceeding the response budget")
        }));
        assert!(error_json(BodyMode::ProviderStream, None, false, chunks).is_none());
    }

    #[test]
    fn date_resolution_is_explicit_and_clamped() {
        let parse = |text: &str| {
            assert_eq!(text, "adapter-specific date");
            Some(901_001)
        };
        assert_eq!(
            retry_after_ms(None, Some(" adapter-specific date "), None, 1_000, parse),
            Some(RATE_LIMIT_CAP_MS)
        );
    }
}
