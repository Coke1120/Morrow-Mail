use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub const STARRED_ID: &str = "__morrow_starred__";
pub const UNREAD_ID: &str = "__morrow_unread__";
pub const ATTENTION_SKIP_KEYS: [&str; 4] = ["trash", "spam", "drafts", "sent"];

#[derive(Deserialize)]
pub struct AccountPaths {
    pub id: String,
    pub paths: HashMap<String, Vec<String>>,
}

fn excluded_paths(account: &AccountPaths) -> impl Iterator<Item = &str> {
    ATTENTION_SKIP_KEYS
        .iter()
        .filter_map(|key| account.paths.get(*key))
        .flatten()
        .map(String::as_str)
        .filter(|path| !path.is_empty())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MailboxPath<'a> {
    account_id: &'a str,
    path: &'a str,
}

/// Expand the virtual folder into cache query flags, keeping other query fields.
pub fn apply(mut query: Map<String, Value>, accounts: &[AccountPaths]) -> Map<String, Value> {
    match query.get("folderId").and_then(Value::as_str) {
        Some(STARRED_ID) => {
            query.insert("folderId".into(), Value::Null);
            query.insert("filterFlagged".into(), true.into());
        }
        Some(UNREAD_ID) => {
            query.insert("folderId".into(), Value::Null);
            query.insert("filterUnread".into(), true.into());
            query.insert("excludeSnoozed".into(), true.into());
            if let Some(id) = query
                .get("accountId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                let paths: Vec<_> = std::iter::once("__search__")
                    .chain(
                        accounts
                            .iter()
                            .find(|account| account.id == id)
                            .into_iter()
                            .flat_map(excluded_paths),
                    )
                    .collect();
                query.insert("excludeFolderPaths".into(), json!(paths));
            } else if query.get("aggregateView").and_then(Value::as_str) == Some("unread") {
                let mailboxes: Vec<_> = accounts
                    .iter()
                    .flat_map(|account| {
                        excluded_paths(account)
                            .filter(|path| *path != "__search__")
                            .map(|path| MailboxPath {
                                account_id: &account.id,
                                path,
                            })
                    })
                    .collect();
                query.insert("excludeFolderPaths".into(), json!(["__search__"]));
                query.insert("excludeMailboxes".into(), json!(mailboxes));
            } else {
                query.insert("category".into(), "none".into());
            }
        }
        _ => {}
    }
    query
}
