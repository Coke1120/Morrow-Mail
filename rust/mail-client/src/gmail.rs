use crate::provider::operation_issued;
use serde::Serialize;
use serde_json::Value;

pub const USER_UNITS_PER_MIN: f64 = 6_000.0;
pub const READ_UNITS_PER_MIN: f64 = 4_500.0;
pub const WINDOW_MS: f64 = 60_000.0;
pub const SYNC_PAGE: usize = 20;

pub fn is_gmail(profile: &str, imap_host: &str, imap_host_alias: &str) -> bool {
    let host = if imap_host.is_empty() {
        imap_host_alias
    } else {
        imap_host
    };
    profile.eq_ignore_ascii_case("gmail")
        || ["imap.gmail.com", "imap.googlemail.com"]
            .iter()
            .any(|name| host.eq_ignore_ascii_case(name))
}

pub fn read_units(operation: &str, format: Option<&str>) -> u32 {
    match operation {
        "messages.get" | "drafts.get" => match format {
            None | Some("full" | "raw" | "html") => 60,
            _ => 20,
        },
        "attachments.get" => 20,
        "history.list" => 2,
        "threads.get" if format == Some("full") => 120,
        "threads.get" => 40,
        "threads.list" => 10,
        "profile.get" | "labels.get" | "labels.list" => 1,
        _ => 5,
    }
}

pub fn gap_ms(units: f64, units_per_min: f64) -> f64 {
    let cost = units.max(0.0);
    if cost == 0.0 {
        return 0.0;
    }
    let rate = if units_per_min > 0.0 {
        units_per_min
    } else {
        READ_UNITS_PER_MIN
    };
    (cost * WINDOW_MS / rate).ceil()
}

#[derive(Debug, Default)]
pub struct ReadPacer {
    next_at: f64,
}

impl ReadPacer {
    pub fn reserve(&mut self, units: f64, units_per_min: f64, now_ms: f64) -> f64 {
        let start = now_ms.max(self.next_at);
        self.next_at = start + gap_ms(units, units_per_min);
        start - now_ms
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Quota,
    Permission,
    ApiDisabled,
    DomainPolicy,
    Auth,
    Unknown,
}

fn reason_category(reason: &str) -> Option<Category> {
    Some(match reason {
        "rateLimitExceeded"
        | "userRateLimitExceeded"
        | "dailyLimitExceeded"
        | "quotaExceeded"
        | "RATE_LIMIT_EXCEEDED"
        | "RESOURCE_QUOTA_EXCEEDED" => Category::Quota,
        "insufficientPermissions" | "ACCESS_TOKEN_SCOPE_INSUFFICIENT" => Category::Permission,
        "accessNotConfigured" | "SERVICE_DISABLED" => Category::ApiDisabled,
        "domainPolicy" => Category::DomainPolicy,
        "authError" | "ACCESS_TOKEN_EXPIRED" | "CREDENTIALS_MISSING" => Category::Auth,
        "forbidden" | "badRequest" | "notFound" | "backendError" => Category::Unknown,
        _ => return None,
    })
}

const OPERATIONS: &[&str] = &[
    "profile.get",
    "messages.list",
    "messages.get",
    "attachments.get",
    "messages.modify",
    "messages.trash",
    "messages.untrash",
    "messages.send",
    "history.list",
    "drafts.list",
    "drafts.get",
    "drafts.create",
    "drafts.update",
    "labels.get",
    "labels.list",
    "labels.create",
    "labels.update",
    "labels.delete",
];
const STATUSES: &[&str] = &[
    "INVALID_ARGUMENT",
    "FAILED_PRECONDITION",
    "OUT_OF_RANGE",
    "UNAUTHENTICATED",
    "PERMISSION_DENIED",
    "NOT_FOUND",
    "ABORTED",
    "ALREADY_EXISTS",
    "RESOURCE_EXHAUSTED",
    "CANCELLED",
    "DATA_LOSS",
    "UNKNOWN",
    "INTERNAL",
    "UNIMPLEMENTED",
    "UNAVAILABLE",
    "DEADLINE_EXCEEDED",
];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
    operation: &'static str,
    pub status: u16,
    provider_status: &'static str,
    reason: String,
    category: Category,
}

impl Diagnostic {
    pub fn operation(&self) -> &'static str {
        self.operation
    }
    pub fn provider_status(&self) -> &'static str {
        self.provider_status
    }
    pub fn reason(&self) -> &str {
        &self.reason
    }
    pub fn category(&self) -> Category {
        self.category
    }

    pub fn safe_message(&self) -> String {
        let copy = match self.category {
            Category::Quota => "quota or rate limit reached",
            Category::Permission => "mail permission is missing; review Gmail API access",
            Category::ApiDisabled => {
                "API is disabled; the app owner must review the Google project"
            }
            Category::DomainPolicy => {
                "access is blocked by domain policy; contact the domain administrator"
            }
            Category::Auth => "sign-in was rejected; review the account connection",
            Category::Unknown => "request was rejected; cause unknown",
        };
        format!(
            "Gmail {copy} (HTTP {}; {}; reason={}; status={}).",
            self.status, self.operation, self.reason, self.provider_status
        )
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rejection {
    pub status: u16,
    pub code: &'static str,
    pub operation_issued: bool,
    pub gmail_diagnostic: Diagnostic,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<f64>,
}

pub fn rejection(
    status: u16,
    operation: &str,
    method: &str,
    body: &Value,
    retry: Option<f64>,
) -> Rejection {
    let status = if (400..=599).contains(&status) {
        status
    } else {
        0
    };
    let detail = &body["error"];
    let allow = |list: &'static [&'static str], value: &str| {
        list.iter()
            .copied()
            .find(|item| *item == value)
            .unwrap_or("unknown")
    };
    let provider_status = allow(STATUSES, detail["status"].as_str().unwrap_or(""));
    let list = |key: &str| detail[key].as_array().into_iter().flatten();
    let reasons = list("errors").chain(list("details").filter(|item| {
        item["@type"] == "type.googleapis.com/google.rpc.ErrorInfo"
            && item["domain"] == "googleapis.com"
    }));
    let mut unique_reason = None;
    let mut unique_category = None;
    let mut reason_conflict = false;
    let mut category_conflict = false;
    for reason in reasons.filter_map(|item| item["reason"].as_str()) {
        let Some(category) = reason_category(reason) else {
            continue;
        };
        reason_conflict |= unique_reason.get_or_insert(reason) != &reason;
        if category != Category::Unknown {
            category_conflict |= unique_category.get_or_insert(category) != &category;
        }
    }
    let category = match status {
        401 => Category::Auth,
        429 => Category::Quota,
        403 if !category_conflict => {
            unique_category.unwrap_or(if provider_status == "RESOURCE_EXHAUSTED" {
                Category::Quota
            } else {
                Category::Unknown
            })
        }
        _ => Category::Unknown,
    };
    let code = match category {
        Category::Quota => "rate_limit",
        Category::Permission => "scope_missing",
        Category::ApiDisabled => "gmail_api_disabled",
        Category::DomainPolicy => "gmail_domain_policy",
        Category::Auth => "auth",
        Category::Unknown => "provider",
    };
    Rejection {
        status,
        code,
        operation_issued: operation_issued(method, status),
        gmail_diagnostic: Diagnostic {
            operation: allow(OPERATIONS, operation),
            status,
            provider_status,
            reason: if reason_conflict {
                "unknown"
            } else {
                unique_reason.unwrap_or("unknown")
            }
            .to_owned(),
            category,
        },
        retry_after_ms: retry,
    }
}
