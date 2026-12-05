use crate::{dates, js, Provider};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::sync::LazyLock;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Error {
    pub code: &'static str,
    pub message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_issued: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<&'static str>,
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for Error {}

impl Error {
    pub(crate) fn invalid(message: &'static str) -> Self {
        Self {
            code: "invalid",
            message,
            status: None,
            retryable: None,
            operation_issued: None,
            retry_after_ms: None,
            provider_code: None,
        }
    }
}

static DELAY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9]+(?:\.[0-9]+)?$").unwrap());
static UNSUPPORTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)unsupported|InefficientFilter|ErrorInvalidUrl|too complex|not support")
        .unwrap()
});

/// Normalize HTTP failures without returning untrusted provider diagnostics.
pub fn provider_error(
    provider: Provider,
    status: u16,
    method: &str,
    body: &Value,
    retry_after: &str,
    now_ms: i64,
) -> Error {
    let reasons = body["error"]["errors"]
        .as_array()
        .filter(|_| provider == Provider::Google);
    let all_reasons = |matches: fn(&str) -> bool| {
        reasons.is_some_and(|reasons| {
            !reasons.is_empty()
                && reasons
                    .iter()
                    .all(|reason| reason["reason"].as_str().is_some_and(matches))
        })
    };
    let quota = status == 429
        || status == 403
            && all_reasons(|reason| {
                matches!(
                    reason,
                    "rateLimitExceeded"
                        | "userRateLimitExceeded"
                        | "quotaExceeded"
                        | "dailyLimitExceeded"
                )
            });
    let permission = status == 403 && all_reasons(|reason| reason == "insufficientPermissions");
    let (code, message) = match (quota, permission, status) {
        (true, _, _) => (
            "rate_limit",
            "The provider is rate limiting requests. Try again shortly.",
        ),
        (_, true, _) => (
            "scope_missing",
            "Calendar permission is missing. Review Calendar access.",
        ),
        (_, _, 400) => (
            "provider",
            "The provider rejected the request format (HTTP 400). Check for an app update.",
        ),
        (_, _, 401) => (
            "scope_missing",
            "Authorization expired. Grant access again.",
        ),
        (_, _, 403) => (
            "provider",
            "The provider refused this request. Review provider access or organization policy.",
        ),
        _ => ("provider", "The provider rejected the request."),
    };
    let delay = js::trim(retry_after);
    let retry_after_ms = quota.then(|| {
        let ms = if DELAY.is_match(delay) {
            delay.parse::<f64>().ok().map(|seconds| seconds * 1000.0)
        } else {
            dates::parse(delay).map(|when| when.saturating_sub(now_ms) as f64)
        };
        ms.unwrap_or(30_000.0).clamp(0.0, 900_000.0)
    });
    let provider_code = (status == 400
        && provider == Provider::Graph
        && UNSUPPORTED.is_match(&format!(
            "{} {}",
            js::string_or_empty(&body["error"]["code"]),
            js::string_or_empty(&body["error"]["message"])
        )))
    .then_some("Request_UnsupportedQuery");
    Error {
        code,
        message,
        status: Some(status),
        retryable: Some(quota),
        operation_issued: Some(method != "GET" && (status >= 500 || status == 408)),
        retry_after_ms,
        provider_code,
    }
}

/// Apply the calendar editor's conflict message after a failed conditional update.
pub fn update_error(provider: Provider, mut error: Error) -> Error {
    if error.status == Some(412) {
        let message = match provider {
            Provider::Google => "This event changed in Google Calendar. Refresh the calendar and review the description before saving again.",
            Provider::Graph => "This event changed in Outlook. Refresh the calendar and review the description before saving again.",
            Provider::CalDav => return error,
        };
        error.code = "conflict";
        error.message = message;
    }
    error
}
