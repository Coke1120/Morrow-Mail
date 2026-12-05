use serde_json::Value;
use std::sync::OnceLock;

const FOLDERS: &[&str] = &["inbox", "sent", "drafts", "archive", "trash", "spam"];
const MAX_BODY_BYTES: i64 = 32 * 1024;
const MAX_LIMIT: i64 = 50;

pub struct ToolSpec {
    pub name: &'static str,
    pub operation: &'static str,
    pub required_uuid: bool,
    pub is_batch: bool,
    pub required: &'static [&'static str],
    pub allowed: &'static [&'static str],
}

const SPECS: &[ToolSpec] = &[
    ToolSpec {
        name: "morrow_bridge_describe",
        operation: "bridge.describe",
        required_uuid: false,
        is_batch: false,
        required: &[],
        allowed: &[],
    },
    ToolSpec {
        name: "morrow_accounts_list",
        operation: "accounts.list",
        required_uuid: false,
        is_batch: false,
        required: &[],
        allowed: &[],
    },
    ToolSpec {
        name: "morrow_mail_list_cached",
        operation: "mail.list_cached",
        required_uuid: false,
        is_batch: false,
        required: &["accountId", "folder"],
        allowed: &["accountId", "folder", "limit"],
    },
    ToolSpec {
        name: "morrow_mail_search_cached",
        operation: "mail.search_cached",
        required_uuid: false,
        is_batch: false,
        required: &["accountId", "query"],
        allowed: &["accountId", "query", "limit"],
    },
    ToolSpec {
        name: "morrow_mail_get_cached",
        operation: "mail.get_cached",
        required_uuid: false,
        is_batch: false,
        required: &["accountId", "messageId"],
        allowed: &["accountId", "messageId", "maxBodyBytes"],
    },
    ToolSpec {
        name: "morrow_mail_attachment_get",
        operation: "mail.attachment.get",
        required_uuid: false,
        is_batch: false,
        required: &["accountId", "messageId", "index"],
        allowed: &["accountId", "messageId", "index"],
    },
    ToolSpec {
        name: "morrow_health_get",
        operation: "health.get",
        required_uuid: false,
        is_batch: false,
        required: &["accountId"],
        allowed: &["accountId"],
    },
    ToolSpec {
        name: "morrow_agent_proposals_list",
        operation: "agent.proposals.list",
        required_uuid: false,
        is_batch: false,
        required: &["accountId"],
        allowed: &["accountId", "limit"],
    },
    ToolSpec {
        name: "morrow_draft_proposals_submit",
        operation: "draft.proposals.submit",
        required_uuid: false,
        is_batch: false,
        required: &["accountId", "idempotencyKey", "to", "subject", "bodyText"],
        allowed: &[
            "accountId",
            "idempotencyKey",
            "to",
            "cc",
            "bcc",
            "subject",
            "bodyText",
            "inReplyToMessageId",
        ],
    },
    ToolSpec {
        name: "morrow_draft_proposals_list",
        operation: "draft.proposals.list",
        required_uuid: false,
        is_batch: false,
        required: &["accountId"],
        allowed: &["accountId", "limit"],
    },
    ToolSpec {
        name: "morrow_mail_send",
        operation: "mail.send",
        required_uuid: true,
        is_batch: false,
        required: &["accountId", "to", "subject", "bodyText", "requestId"],
        allowed: &[
            "accountId",
            "fromAddress",
            "to",
            "cc",
            "bcc",
            "subject",
            "bodyText",
            "inReplyToMessageId",
            "requestId",
        ],
    },
    ToolSpec {
        name: "morrow_mail_archive",
        operation: "mail.archive",
        required_uuid: true,
        is_batch: false,
        required: &["accountId", "messageId", "requestId"],
        allowed: &["accountId", "messageId", "requestId"],
    },
    ToolSpec {
        name: "morrow_mail_mark_read",
        operation: "mail.mark_read",
        required_uuid: true,
        is_batch: false,
        required: &["accountId", "messageId", "isRead", "requestId"],
        allowed: &["accountId", "messageId", "isRead", "requestId"],
    },
    ToolSpec {
        name: "morrow_mail_trash",
        operation: "mail.trash",
        required_uuid: true,
        is_batch: false,
        required: &["accountId", "messageId", "requestId"],
        allowed: &["accountId", "messageId", "requestId"],
    },
    ToolSpec {
        name: "morrow_mail_archive_batch",
        operation: "mail.archive",
        required_uuid: false,
        is_batch: true,
        required: &["accountId", "items"],
        allowed: &["accountId", "items"],
    },
    ToolSpec {
        name: "morrow_mail_mark_read_batch",
        operation: "mail.mark_read",
        required_uuid: false,
        is_batch: true,
        required: &["accountId", "items", "isRead"],
        allowed: &["accountId", "items", "isRead"],
    },
];

fn tools_json() -> &'static [Value] {
    static TOOLS: OnceLock<Vec<Value>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        serde_json::from_str(include_str!("tools.json")).expect("built-in MCP tool catalog")
    })
}

pub fn by_name(name: &str) -> Option<&'static ToolSpec> {
    SPECS.iter().find(|spec| spec.name == name)
}

pub fn tools_for(operations: &[Value]) -> Vec<Value> {
    tools_json()
        .iter()
        .filter(|tool| {
            let Some(name) = tool["name"].as_str() else {
                return false;
            };
            let Some(spec) = by_name(name) else {
                return false;
            };
            operations
                .iter()
                .any(|op| op.as_str() == Some(spec.operation))
        })
        .cloned()
        .collect()
}

pub fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn is_identifier(value: &Value, min_len: usize, max_len: usize) -> bool {
    value.as_str().is_some_and(|s| {
        (min_len..=max_len).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    })
}

fn as_integer(value: &Value) -> Option<i64> {
    if let Some(i) = value.as_i64() {
        return Some(i);
    }
    if let Some(u) = value.as_u64() {
        return i64::try_from(u).ok();
    }
    value.as_f64().and_then(|f| {
        if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            Some(f as i64)
        } else {
            None
        }
    })
}

fn valid_addresses(value: &Value, min_items: usize) -> bool {
    value.as_array().is_some_and(|items| {
        (min_items..=50).contains(&items.len())
            && items.iter().all(|item| {
                item.as_str()
                    .is_some_and(|s| (1..=320).contains(&s.chars().count()))
            })
    })
}

fn valid_property(key: &str, value: &Value) -> bool {
    match key {
        "accountId" | "messageId" => is_identifier(value, 1, 120),
        "inReplyToMessageId" => value.as_str().is_some_and(|s| s.chars().count() <= 120),
        "folder" => value.as_str().is_some_and(|s| FOLDERS.contains(&s)),
        "limit" => as_integer(value).is_some_and(|n| (1..=MAX_LIMIT).contains(&n)),
        "query" => value
            .as_str()
            .is_some_and(|s| (1..=256).contains(&s.chars().count())),
        "maxBodyBytes" => as_integer(value).is_some_and(|n| (1..=MAX_BODY_BYTES).contains(&n)),
        "index" => as_integer(value).is_some_and(|n| n >= 0),
        "isRead" => value.is_boolean(),
        "idempotencyKey" => is_identifier(value, 8, 80),
        "fromAddress" => value
            .as_str()
            .is_some_and(|s| (1..=320).contains(&s.chars().count())),
        "to" => valid_addresses(value, 1),
        "cc" | "bcc" => valid_addresses(value, 0),
        "subject" => value.as_str().is_some_and(|s| s.chars().count() <= 512),
        "bodyText" => value
            .as_str()
            .is_some_and(|s| s.chars().count() <= MAX_BODY_BYTES as usize),
        "requestId" => value.as_str().is_some_and(is_uuid),
        _ => false,
    }
}

pub fn validate_single_args(spec: &ToolSpec, args: &Value) -> bool {
    let Some(map) = args.as_object() else {
        return false;
    };
    if !spec.required.iter().all(|key| map.contains_key(*key)) {
        return false;
    }
    map.iter()
        .all(|(key, value)| spec.allowed.contains(&key.as_str()) && valid_property(key, value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_matches_all_sixteen_tools() {
        assert_eq!(tools_json().len(), SPECS.len());
        for tool in tools_json() {
            assert!(by_name(tool["name"].as_str().unwrap()).is_some());
        }
    }

    #[test]
    fn unicode_scalar_length_matches_ajv_rules() {
        let search = by_name("morrow_mail_search_cached").unwrap();
        let exact = "😀".repeat(256);
        let too_long = "😀".repeat(257);
        assert!(validate_single_args(
            search,
            &json!({"accountId": "alpha", "query": exact})
        ));
        assert!(!validate_single_args(
            search,
            &json!({"accountId": "alpha", "query": too_long})
        ));
    }

    #[test]
    fn rejects_unknown_keys_and_float_limits() {
        let list = by_name("morrow_mail_list_cached").unwrap();
        assert!(validate_single_args(
            list,
            &json!({"accountId": "alpha", "folder": "inbox", "limit": 1.0})
        ));
        assert!(!validate_single_args(
            list,
            &json!({"accountId": "alpha", "folder": "inbox", "limit": 1.5})
        ));
        assert!(!validate_single_args(
            list,
            &json!({"accountId": "alpha", "folder": "inbox", "tokenFile": "/override"})
        ));
    }
}
