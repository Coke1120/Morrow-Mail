use std::{
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use morrow_ipc_dispatcher::dedicated::parse_update_prepared;
use morrow_receipt_pdf::local_link;
use morrow_updater_policy::{
    execution::{recover_interrupted_swap, ExecutionStatus},
    quiescence,
};
use serde_json::{json, Value};

use crate::quit::UpdateQuiescenceHandshake;

use super::{MAIL_DB, READER_STATE_FILE, SETTINGS_FILE, SHELL_STATE_FILE};

const MAX_JOURNAL_BYTES: u64 = 16 * 1024;

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn now_timestamp_label() -> String {
    jiff::Timestamp::now().to_string()
}

#[derive(Default)]
pub struct RecoveryScan {
    pub records: Option<Value>,
    pub diagnostic: Option<String>,
}

fn read_bounded_journal_json(journal_path: &Path) -> Option<(SystemTime, Value)> {
    let meta = fs::symlink_metadata(journal_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_JOURNAL_BYTES {
        return None;
    }
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    let file = fs::File::open(journal_path).ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_JOURNAL_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return None;
    }
    let value = serde_json::from_slice(&bytes).ok()?;
    Some((modified, value))
}

pub fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(raw) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if !raw.starts_with("UNC\\") {
            return PathBuf::from(raw);
        }
    }
    path
}

pub fn scan_startup_recovery(base_dir: &Path, platform: &str) -> RecoveryScan {
    let Ok(canon_base) = fs::canonicalize(base_dir).map(strip_windows_verbatim) else {
        return RecoveryScan::default();
    };
    let Ok(entries) = fs::read_dir(&canon_base) else {
        return RecoveryScan::default();
    };
    let mut records: Vec<(SystemTime, String, PathBuf, Value)> = Vec::new();
    for entry in entries.flatten().take(100) {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".morrow-update-") {
            continue;
        }
        let staging = canon_base.join(name_str);
        let Ok(meta) = fs::symlink_metadata(&staging) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Some((modified, journal)) = read_bounded_journal_json(&staging.join("journal.json"))
        {
            records.push((modified, name_str.to_owned(), staging, journal));
        }
    }
    if records.is_empty() {
        return RecoveryScan::default();
    }
    records.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut json_records = Vec::with_capacity(records.len());
    let mut diagnostic = None;

    for (index, (_, name_str, staging, journal)) in records.into_iter().enumerate() {
        let state = journal["state"].as_str().unwrap_or_default().to_owned();
        let version = journal["version"].as_str().unwrap_or_default().to_owned();
        let mut msg = None;
        if state == "swapping" {
            let target_str = journal["target"].as_str().unwrap_or_default();
            let target_path = strip_windows_verbatim(PathBuf::from(target_str));
            let target_name = target_path.file_name().and_then(|s| s.to_str());
            let valid_target = target_path.is_absolute()
                && !target_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                && target_path.parent().is_some_and(|p| {
                    fs::canonicalize(p)
                        .map(strip_windows_verbatim)
                        .ok()
                        .as_ref()
                        == Some(&canon_base)
                })
                && target_name.is_some_and(|name| {
                    !name.is_empty()
                        && !matches!(
                            name,
                            MAIL_DB
                                | SETTINGS_FILE
                                | SHELL_STATE_FILE
                                | READER_STATE_FILE
                                | local_link::KEY_FILE
                        )
                });
            if valid_target {
                let resolved_target = canon_base.join(target_name.unwrap_or_default());
                match recover_interrupted_swap(&resolved_target, &staging, platform) {
                    Ok(outcome) => {
                        let recovered = outcome.status == ExecutionStatus::RecoveredRollback;
                        if index == 0 {
                            msg = Some(if recovered {
                                format!(
                                    "Recovered interrupted update swap (version {}) from {}.",
                                    outcome.version,
                                    staging.display()
                                )
                            } else {
                                format!(
                                    "Update recovery checked ({:?}) at {}.",
                                    outcome.status,
                                    staging.display()
                                )
                            });
                        }
                        json_records.push(json!({
                            "staging": name_str,
                            "state": "rolled-back",
                            "version": outcome.version,
                            "recovered": recovered,
                            "reason": outcome.reason,
                        }));
                    }
                    Err(err) => {
                        if index == 0 {
                            msg = Some(format!(
                                "An update transaction needs review (swapping). Recovery files are retained at {}. ({err})",
                                staging.display()
                            ));
                        }
                        json_records.push(json!({
                            "staging": name_str,
                            "state": state,
                            "version": version,
                            "recovered": false,
                            "code": err.code,
                            "error": err.to_string(),
                        }));
                    }
                }
            } else {
                if index == 0 {
                    msg = Some(format!(
                        "An update transaction needs review (swapping). Recovery files are retained at {}.",
                        staging.display()
                    ));
                }
                json_records.push(json!({
                    "staging": name_str,
                    "state": state,
                    "version": version,
                    "recovered": false,
                    "error": "Target outside isolated profile directory",
                }));
            }
        } else {
            if index == 0
                && matches!(
                    state.as_str(),
                    "failed" | "recovery-required" | "installing" | "staging" | "rolled-back"
                )
            {
                msg = Some(format!(
                    "An update transaction needs review ({state}). Recovery files are retained at {}.",
                    staging.display()
                ));
            }
            json_records.push(json!({
                "staging": name_str,
                "state": state,
                "version": version,
                "recovered": false,
            }));
        }
        if diagnostic.is_none() {
            diagnostic = msg;
        }
    }

    RecoveryScan {
        records: (!json_records.is_empty()).then_some(json!(json_records)),
        diagnostic,
    }
}

pub struct LiveUpdater {
    platform: &'static str,
    nonce_prefix: &'static str,
    manual_message: &'static str,
    last_checked_at: Option<Value>,
    last_attempt_at: Option<Value>,
    available: bool,
    downloaded: bool,
    version: Option<String>,
    progress: u64,
    error: Option<String>,
    installing: bool,
    gate_closed: bool,
    manual_available: bool,
    manual_required: bool,
    disabled_reason: &'static str,
    recovery: Option<Value>,
    quiescence: UpdateQuiescenceHandshake,
    nonce_seq: u64,
}

impl LiveUpdater {
    pub fn new(
        platform: &'static str,
        nonce_prefix: &'static str,
        manual_message: &'static str,
        scan: RecoveryScan,
        override_diagnostic: Option<String>,
    ) -> Self {
        Self {
            platform,
            nonce_prefix,
            manual_message,
            last_checked_at: None,
            last_attempt_at: None,
            available: false,
            downloaded: false,
            version: None,
            progress: 0,
            error: override_diagnostic.or(scan.diagnostic),
            installing: false,
            gate_closed: false,
            manual_available: true,
            manual_required: false,
            disabled_reason: "Sandbox updater is isolated in development/live profile mode.",
            recovery: scan.records,
            quiescence: UpdateQuiescenceHandshake::default(),
            nonce_seq: 0,
        }
    }

    pub fn gate_closed(&self) -> bool {
        self.gate_closed
    }

    pub fn startup_ready(&self) -> bool {
        self.quiescence.startup_ready()
    }

    pub fn mark_startup_ready(&mut self) {
        self.quiescence.mark_startup_ready();
    }

    pub fn seed_smoke_update_ready(&mut self, version: &str) {
        self.available = true;
        self.downloaded = true;
        self.version = Some(version.to_owned());
        self.progress = 100;
        self.error = None;
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "platform": self.platform,
            "checking": false,
            "lastCheckedAt": self.last_checked_at,
            "lastAttemptAt": self.last_attempt_at,
            "available": self.available,
            "downloading": false,
            "downloaded": self.downloaded,
            "version": self.version,
            "progress": self.progress,
            "error": self.error,
            "installing": self.installing,
            "enabled": false,
            "needsToken": false,
            "channel": "stable",
            "requiresExplicitInstall": true,
            "manualAvailable": self.manual_available,
            "manualRequired": self.manual_required,
            "disabledReason": self.disabled_reason,
            "startupReady": self.quiescence.startup_ready(),
            "gateClosed": self.gate_closed,
            "recovery": self.recovery,
        })
    }

    pub fn check(&mut self) -> Value {
        let now = json!(now_timestamp_label());
        self.last_attempt_at = Some(now.clone());
        self.last_checked_at = Some(now);
        self.manual_available = true;
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    pub fn manual(&mut self) -> Value {
        self.manual_required = true;
        self.manual_available = true;
        self.error = Some(self.manual_message.to_owned());
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    pub fn manual_live(&mut self, open_result: Result<(), String>) -> Value {
        self.manual_required = true;
        self.manual_available = true;
        self.error = open_result.err();
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updateState": snap,
        })
    }

    pub fn install(&mut self) -> Value {
        if let Err(err) = quiescence::begin_prepare(self.gate_closed, 0.0, Some(30_000.0)) {
            return json!({ "error": err.to_string() });
        }
        if let Err(err) = quiescence::renderer_can_prepare(true, self.installing) {
            return json!({ "error": err.to_string() });
        }
        self.nonce_seq = self.nonce_seq.saturating_add(1).max(1);
        let nonce = format!("{}-{}", self.nonce_prefix, self.nonce_seq);
        if let Err(msg) = self.quiescence.begin(nonce.clone()) {
            self.error = Some(msg.to_owned());
            return json!({ "error": msg });
        }
        self.gate_closed = true;
        self.installing = true;
        self.error = None;
        let snap = self.snapshot();
        json!({
            "value": snap,
            "updatePrepareForInstall": { "nonce": nonce },
            "updateState": snap,
        })
    }

    pub fn prepared(&mut self, payload: &Value) -> Value {
        let Ok((nonce, ok)) = parse_update_prepared(payload) else {
            return json!({ "error": "Invalid payload" });
        };
        let Some(outcome) = self.quiescence.on_prepared(&nonce, ok) else {
            return json!({ "value": Value::Null });
        };
        let resumed = self.quiescence.resume();
        self.gate_closed = false;
        self.installing = false;
        self.error = match outcome {
            Ok(()) => match quiescence::drain(0, 0.0, 30_000.0) {
                Ok(quiescence::Drain::Ready) => {
                    self.manual_available = true;
                    Some("No verified update archive is staged in sandbox mode.".to_owned())
                }
                Ok(quiescence::Drain::Wait) | Err(_) => Some(
                    "Mail or settings operations are still running. Update cancelled; retry when they finish."
                        .to_owned(),
                ),
            },
            Err(msg) => Some(msg.to_owned()),
        };
        let snap = self.snapshot();
        let mut reply = json!({
            "value": Value::Null,
            "updateState": snap,
        });
        if let Some(resume_nonce) = resumed {
            reply["updateResume"] = json!({ "nonce": resume_nonce });
        }
        reply
    }
}
