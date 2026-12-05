use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    pub id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub gmail_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub needs_connection: bool,
    #[serde(default)]
    pub paused_until: i64,
    #[serde(default)]
    pub busy: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Queued {
    pub account_id: String,
    #[serde(default)]
    pub generation: u64,
    #[serde(default)]
    pub source: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotInput {
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub queued: Vec<Queued>,
    pub online: Option<bool>,
    #[serde(default)]
    pub sleeping: bool,
    #[serde(default)]
    pub night: bool,
    #[serde(default)]
    pub horizon_days: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub account_id: String,
    pub state: &'static str,
    pub reason: &'static str,
    pub source: String,
    pub can_open_incomplete: bool,
    pub last_result: &'static str,
    pub last_activity_at: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub session: String,
    pub started_at: i64,
    pub sequence: u64,
    pub at: i64,
    pub night: bool,
    pub horizon_days: u64,
    pub accounts: Vec<Row>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IncompleteTarget {
    pub account_id: String,
    pub message_id: String,
}

struct Task {
    account_id: String,
    generation: u64,
    source: &'static str,
    running: bool,
}

struct Completion {
    token: u64,
    generation: u64,
    source: &'static str,
    at: i64,
    result: &'static str,
    reason: &'static str,
}

struct Incomplete {
    generation: u64,
    token: u64,
    identity: Identity,
}

pub struct BodyProgress {
    session: String,
    started_at: i64,
    sequence: u64,
    next: u64,
    tasks: BTreeMap<u64, Task>,
    last: HashMap<String, Completion>,
    incomplete: HashMap<String, Incomplete>,
}

impl BodyProgress {
    pub fn new(session: String, started_at: i64) -> Self {
        Self {
            session,
            started_at,
            sequence: 0,
            next: 0,
            tasks: BTreeMap::new(),
            last: HashMap::new(),
            incomplete: HashMap::new(),
        }
    }

    pub fn changed(&mut self) {
        self.sequence += 1;
    }

    pub fn queue(&mut self, account_id: String, source: &str, generation: u64) -> u64 {
        let source = match source {
            "visible" => "visible",
            "overnight" => "overnight",
            _ => "open",
        };
        self.next += 1;
        self.tasks.insert(
            self.next,
            Task {
                account_id,
                generation,
                source,
                running: false,
            },
        );
        self.changed();
        self.next
    }

    pub fn start(&mut self, token: u64) {
        if let Some(task) = self.tasks.get_mut(&token) {
            task.running = true;
            self.changed();
        }
    }

    pub fn finish(
        &mut self,
        token: u64,
        result: &str,
        identity: Option<Identity>,
        now: i64,
        validate: impl FnOnce(&str, u64, &Identity) -> bool,
    ) {
        let Some(task) = self.tasks.remove(&token) else {
            return;
        };
        let id = &task.account_id;
        if !result.is_empty() && self.last.get(id).is_none_or(|last| token >= last.token) {
            let (result, reason) = match result {
                "done" => ("done", ""),
                "source-limit" => ("limited", "source-limit"),
                "incomplete" => ("error", "incomplete"),
                "download-failed" => ("error", "download-failed"),
                "message-changed" => ("error", "message-changed"),
                "rate-limit" => ("error", "rate-limit"),
                _ => ("error", ""),
            };
            self.last.insert(
                id.clone(),
                Completion {
                    token,
                    generation: task.generation,
                    source: task.source,
                    at: now,
                    result,
                    reason,
                },
            );
        }
        if result == "incomplete" {
            if let Some(identity) = identity.filter(|identity| {
                self.incomplete.get(id).is_none_or(|candidate| {
                    (task.generation, token) >= (candidate.generation, candidate.token)
                }) && validate(id, task.generation, identity)
            }) {
                self.incomplete.insert(
                    task.account_id,
                    Incomplete {
                        token,
                        generation: task.generation,
                        identity,
                    },
                );
            }
        }
        self.changed();
    }

    pub fn incomplete_target(
        &mut self,
        id: &str,
        generation: u64,
        validate: impl FnOnce(&str, u64, &Identity) -> bool,
    ) -> Option<IncompleteTarget> {
        let candidate = self.incomplete.get(id)?;
        if candidate.generation == generation && validate(id, generation, &candidate.identity) {
            return Some(IncompleteTarget {
                account_id: id.into(),
                message_id: candidate.identity.id.clone(),
            });
        }
        if self
            .last
            .get(id)
            .is_some_and(|last| last.token == candidate.token)
        {
            self.last.remove(id);
        }
        self.incomplete.remove(id);
        None
    }

    pub fn snapshot(
        &mut self,
        input: &SnapshotInput,
        mut now: impl FnMut() -> i64,
        mut validate: impl FnMut(&str, u64, &Identity) -> bool,
    ) -> Snapshot {
        let ids: HashSet<_> = input
            .accounts
            .iter()
            .map(|account| account.id.as_str())
            .collect();
        self.last.retain(|id, _| ids.contains(id.as_str()));
        self.incomplete.retain(|id, _| ids.contains(id.as_str()));
        let online = input.online.unwrap_or(true);
        let accounts = input
            .accounts
            .iter()
            .map(|account| {
                let id = &account.id;
                let generation = account.generation;
                let can_open_incomplete = self
                    .incomplete_target(id, generation, &mut validate)
                    .is_some();
                let mut tasks = self
                    .tasks
                    .values()
                    .filter(|task| task.account_id == *id && task.generation == generation);
                let first = tasks.next();
                let running = first
                    .filter(|task| task.running)
                    .or_else(|| tasks.find(|task| task.running));
                let waiting = first.map(|t| t.source).or_else(|| {
                    input
                        .queued
                        .iter()
                        .find(|t| t.account_id == *id && t.generation == generation)
                        .map(|t| t.source.as_str())
                });
                let previous = self
                    .last
                    .get(id)
                    .filter(|last| last.generation == generation);
                let source = running
                    .map(|t| t.source)
                    .or(waiting.filter(|s| !s.is_empty()))
                    .or(previous.map(|last| last.source))
                    .unwrap_or_default();
                let paused = if input.sleeping {
                    "sleeping"
                } else if !online {
                    "offline"
                } else {
                    ""
                };
                let (state, reason) = if running.is_some() {
                    ("running", paused)
                } else if !paused.is_empty() {
                    ("paused", paused)
                } else if account.needs_connection {
                    ("paused", "connection")
                } else if account.paused_until > now() {
                    ("paused", "rate-limit")
                } else if waiting.is_some() {
                    ("queued", if account.busy { "mail-work" } else { "turn" })
                } else if let Some(last) =
                    previous.filter(|last| matches!(last.result, "error" | "limited"))
                {
                    (last.result, last.reason)
                } else {
                    ("idle", "")
                };
                Row {
                    account_id: id.clone(),
                    state,
                    reason,
                    source: source.into(),
                    can_open_incomplete,
                    last_result: previous.map(|last| last.result).unwrap_or_default(),
                    last_activity_at: previous.map(|last| last.at).filter(|&at| at != 0),
                }
            })
            .collect();
        Snapshot {
            session: self.session.clone(),
            started_at: self.started_at,
            sequence: self.sequence,
            at: now(),
            night: input.night,
            horizon_days: input.horizon_days,
            accounts,
        }
    }
}
