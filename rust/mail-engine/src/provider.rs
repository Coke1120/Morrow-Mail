use serde_json::value::RawValue;
use std::collections::BTreeMap;

pub use morrow_mail_client::provider::{http_rejection, quota_pause_ms, retry_after_ms};

pub const REQUEST_TIMEOUT_MS: u64 = 30_000;

/// The host supplies the current token after checking account ownership and
/// combines its cancellation signal with this deadline.
pub struct Request<'a> {
    pub method: &'a str,
    pub redirect: &'a str,
    pub timeout_ms: u64,
    pub headers: BTreeMap<String, String>,
    pub body: Option<&'a str>,
}

pub fn request<'a>(
    method: &'a str,
    redirect: &'a str,
    headers: &BTreeMap<String, String>,
    credential: &str,
    body: Option<&'a RawValue>,
) -> Request<'a> {
    let mut result = BTreeMap::from([("accept".into(), "application/json".into())]);
    result.extend(headers.clone());
    result.insert("authorization".into(), format!("Bearer {credential}"));
    let body = body.map(RawValue::get).filter(|json| {
        !matches!(*json, "null" | "false" | "\"\"") && json.parse::<f64>() != Ok(0.0)
    });
    if body.is_some() {
        result.insert("content-type".into(), "application/json".into());
    }
    Request {
        method: default(method, "GET"),
        redirect: default(redirect, "follow"),
        timeout_ms: REQUEST_TIMEOUT_MS,
        headers: result,
        body,
    }
}

fn default<'a>(value: &'a str, fallback: &'static str) -> &'a str {
    if value.is_empty() {
        fallback
    } else {
        value
    }
}

#[derive(Debug, Default)]
pub struct Retry {
    refreshed: bool,
}

impl Retry {
    /// One rejected GET can refresh its token. A timeout or any write cannot
    /// be replayed because the provider may already have received it.
    pub fn refresh_after(&mut self, method: &str, has_supplier: bool, status: u16) -> bool {
        if method == "GET" && has_supplier && status == 401 && !self.refreshed {
            self.refreshed = true;
            true
        } else {
            false
        }
    }
}

pub fn issued_on_network_error(method: &str) -> bool {
    method != "GET"
}

pub fn issued_on_ownership_loss(method: &str, response: Option<(u16, bool)>) -> bool {
    method != "GET" && response.is_some_and(|(status, ok)| ok || status >= 500 || status == 408)
}
