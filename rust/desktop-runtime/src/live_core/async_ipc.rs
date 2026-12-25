use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
};

use morrow_ipc_dispatcher::{cancel::CancelToken, domain, Window};
use serde_json::Value;

use super::handlers::window_boot_read;

pub const MAX_SPOKE_WORKERS: usize = 4;
pub const MAX_AI_SPOKE_WORKERS: usize = 2;
const MAX_QUEUED_JOBS: usize = 256;
const MAX_QUEUED_AI_JOBS: usize = 32;

/// Returns `true` when an IPC request routes to a potentially slow spoke
/// (network sync, AI, OAuth, file transfer, or external bridge) and should
/// be dispatched onto the bounded background worker pool rather than blocking
/// the UI/main IPC loop.
pub fn is_slow_spoke_channel(window: Window, body: &Value) -> bool {
    let op = body.get("operation").and_then(Value::as_str);
    if matches!(op, Some("subscribe" | "unsubscribe" | "navigate" | "send")) {
        return false;
    }
    let Some(channel) = body.get("channel").and_then(Value::as_str) else {
        return false;
    };
    match window {
        Window::Translate | Window::ReceiptPdf => false,
        Window::AiSetup => true,
        Window::Compose => {
            if window_boot_read(channel) {
                return false;
            }
            if channel == "compose:translateSelection" {
                return is_slow_compose_translate_selection(body);
            }
            !matches!(
                channel,
                "mail:listFromCache"
                    | "mail:listThreadMessages"
                    | "reader:open"
                    | "emailBrain:getComposeSettings"
                    | "aiDraftWrite:start"
                    | "aiDraftWrite:cancel"
                    | "compose:open"
                    | "compose:pullSeed"
                    | "compose:setTitle"
                    | "compose:smokeWindow"
                    | "mail:cancelAttachmentRequest"
            )
        }
        Window::Reader => {
            if window_boot_read(channel) {
                return false;
            }
            if channel == "mail:openEmail" {
                return body.pointer("/payload/cacheOnly").and_then(Value::as_bool) != Some(true);
            }
            !matches!(
                channel,
                "reader:open"
                    | "reader:pullSeed"
                    | "reader:arrangePair"
                    | "reader:privateChecklist"
                    | "mail:readCachedBody"
                    | "mail:prepareSummary"
                    | "mail:cancelSummary"
                    | "mail:translateStart"
                    | "mail:translateCancel"
                    | "reader:copyLocalMessageLink"
                    | "reader:clearLocalMessageLink"
                    | "live:smokeWindowAction"
                    | "mail:markRead"
                    | "mail:markReadBatch"
                    | "mail:toggleStar"
                    | "mail:archive"
                    | "mail:delete"
                    | "mail:moveToFolder"
                    | "mail:snoozeThread"
                    | "mail:unsnoozeThread"
                    | "mail:cancelAttachmentRequest"
            )
        }
        Window::Main => {
            if domain::setting_get_key(channel).is_some()
                || domain::setting_set_key(channel).is_some()
            {
                return false;
            }
            if channel == "mail:openEmail" {
                return body.pointer("/payload/cacheOnly").and_then(Value::as_bool) != Some(true);
            }
            if channel == "compose:translateSelection" {
                return is_slow_compose_translate_selection(body);
            }
            if channel == "emailBrain:runSkill" && is_cancel_dry_run(body) {
                return false;
            }
            !matches!(
                channel,
                "mail:listFromCache"
                    | "reader:open"
                    | "reader:arrangePair"
                    | "app:getVersion"
                    | "host:getDebugLog"
                    | "mail:getNotificationSettings"
                    | "mail:listImapSmtpPresets"
                    | "mail:listAccounts"
                    | "mail:listTemplates"
                    | "mail:readCachedBody"
                    | "mail:listThreadMessages"
                    | "mail-list:copyAsTable"
                    | "reader:privateChecklist"
                    | "mail:prepareSummary"
                    | "mail:cancelSummary"
                    | "mail:translateStart"
                    | "mail:translateCancel"
                    | "aiDraftWrite:start"
                    | "aiDraftWrite:cancel"
                    | "reader:copyLocalMessageLink"
                    | "reader:clearLocalMessageLink"
                    | "host:updateGetState"
                    | "host:updateCheck"
                    | "host:updateInstall"
                    | "host:updateManual"
                    | "host:updatePrepared"
                    | "host:updateStartupReady"
                    | "compose:open"
                    | "compose:smokeWindow"
                    | "translate:open"
                    | "translate:smokeWindow"
                    | "reader:smokeStatus"
                    | "receipt-pdf:smokeWindow"
                    | "live:smokeWindowAction"
                    | "mail:markRead"
                    | "mail:markReadBatch"
                    | "mail:toggleStar"
                    | "mail:toggleStarBatch"
                    | "mail:archive"
                    | "mail:archiveBatch"
                    | "mail:threadArchive"
                    | "mail:delete"
                    | "mail:deleteBatch"
                    | "mail:threadTrash"
                    | "mail:moveToFolder"
                    | "mail:undoRemoval"
                    | "mail:snoozeThread"
                    | "mail:unsnoozeThread"
                    | "mail:cancelAttachmentRequest"
                    | "mail:mboxStatus"
                    | "mail:mboxCancel"
            )
        }
    }
}

fn is_cancel_dry_run(body: &Value) -> bool {
    body.pointer("/payload/action").and_then(Value::as_str) == Some("cancelDryRun")
        || body.pointer("/payload/0/action").and_then(Value::as_str) == Some("cancelDryRun")
}

fn is_slow_compose_translate_selection(body: &Value) -> bool {
    let Some(payload) = body.get("payload") else {
        return false;
    };
    if let Some(promise) = payload.get("attachmentPromise") {
        return promise.get("action").and_then(Value::as_str) == Some("run");
    }
    payload.get("action").and_then(Value::as_str) == Some("translate")
}

/// Returns `true` when a slow spoke request runs a long synchronous AI generation
/// (`compose:translateSelection` `translate`/`attachmentPromise.run` or `mail:summarizeEmail`)
/// and should be isolated onto the dedicated bounded AI worker lane so mail sync/reads never stall.
pub fn is_ai_lane_spoke_channel(window: Window, body: &Value) -> bool {
    if !is_slow_spoke_channel(window, body) {
        return false;
    }
    match body.get("channel").and_then(Value::as_str) {
        Some("compose:translateSelection") => is_slow_compose_translate_selection(body),
        Some("mail:summarizeEmail" | "emailBrain:runSkill") => true,
        _ => false,
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct PoolQueue {
    jobs: VecDeque<Job>,
    closed: bool,
}

struct PoolShared {
    queue: Mutex<PoolQueue>,
    cv: Condvar,
}

fn spawn_lane_workers(
    shared: &Arc<PoolShared>,
    count: usize,
    name_prefix: &str,
    workers: &mut Vec<JoinHandle<()>>,
) {
    for index in 0..count {
        let shared_ref = Arc::clone(shared);
        let handle = thread::Builder::new()
            .name(format!("{name_prefix}-{index}"))
            .spawn(move || loop {
                let job = {
                    let mut guard = match shared_ref.queue.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    while guard.jobs.is_empty() && !guard.closed {
                        guard = match shared_ref.cv.wait(guard) {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                    }
                    if let Some(job) = guard.jobs.pop_front() {
                        job
                    } else if guard.closed {
                        break;
                    } else {
                        continue;
                    }
                };
                job();
            })
            .expect("spawn morrow IPC worker");
        workers.push(handle);
    }
}

fn enqueue_lane_job(
    shared: &Arc<PoolShared>,
    max_queued: usize,
    job: impl FnOnce() + Send + 'static,
) -> Result<(), &'static str> {
    let mut guard = shared
        .queue
        .lock()
        .map_err(|_| "IPC worker pool poisoned")?;
    if guard.closed {
        return Err("IPC worker pool is closed");
    }
    if guard.jobs.len() >= max_queued {
        return Err("IPC worker pool is busy");
    }
    guard.jobs.push_back(Box::new(job));
    shared.cv.notify_one();
    Ok(())
}

/// Bounded background worker pool for slow network/AI/spoke IPC handlers.
/// Separates long synchronous AI calls onto a dedicated 2-worker `ai_lane`
/// while preserving the 4-worker `mail_lane`. Shuts down cleanly on drop.
pub struct SpokePool {
    mail_shared: Arc<PoolShared>,
    ai_shared: Arc<PoolShared>,
    workers: Vec<JoinHandle<()>>,
}

impl Default for SpokePool {
    fn default() -> Self {
        Self::new(MAX_SPOKE_WORKERS)
    }
}

impl SpokePool {
    pub fn new(worker_count: usize) -> Self {
        let count = worker_count.clamp(1, MAX_SPOKE_WORKERS);
        let mail_shared = Arc::new(PoolShared {
            queue: Mutex::new(PoolQueue::default()),
            cv: Condvar::new(),
        });
        let ai_shared = Arc::new(PoolShared {
            queue: Mutex::new(PoolQueue::default()),
            cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(count + MAX_AI_SPOKE_WORKERS);
        spawn_lane_workers(&mail_shared, count, "morrow-ipc-worker", &mut workers);
        spawn_lane_workers(
            &ai_shared,
            MAX_AI_SPOKE_WORKERS,
            "morrow-ai-ipc-worker",
            &mut workers,
        );
        Self {
            mail_shared,
            ai_shared,
            workers,
        }
    }

    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) -> Result<(), &'static str> {
        enqueue_lane_job(&self.mail_shared, MAX_QUEUED_JOBS, job)
    }

    pub fn spawn_for(
        &self,
        window: Window,
        body: &Value,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), &'static str> {
        self.spawn_on_lane(is_ai_lane_spoke_channel(window, body), job)
    }

    pub fn spawn_on_lane(
        &self,
        ai_lane: bool,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), &'static str> {
        if ai_lane {
            enqueue_lane_job(&self.ai_shared, MAX_QUEUED_AI_JOBS, job)
        } else {
            self.spawn(job)
        }
    }

    pub fn spawn_on_lane_with_cancel(
        &self,
        ai_lane: bool,
        cancel_token: Option<CancelToken>,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), &'static str> {
        if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
            return Ok(());
        }
        self.spawn_on_lane(ai_lane, move || {
            if cancel_token.as_ref().is_some_and(CancelToken::is_cancelled) {
                return;
            }
            job();
        })
    }

    pub fn shutdown(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        for shared in [&self.mail_shared, &self.ai_shared] {
            let mut guard = match shared.queue.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.closed = true;
            shared.cv.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for SpokePool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// RAII guard tracking active background spoke executions so `DbCache` can
/// coordinate transient rollback-journal checks during concurrent SQLite writes.
pub(crate) struct ActiveSpokeGuard {
    counter: Arc<AtomicUsize>,
}

impl ActiveSpokeGuard {
    pub(crate) fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self {
            counter: Arc::clone(counter),
        }
    }
}

impl Drop for ActiveSpokeGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compose_thread_lookup_and_reader_open_use_fast_lane() {
        for channel in ["mail:listThreadMessages", "reader:open"] {
            assert!(!is_slow_spoke_channel(
                Window::Compose,
                &json!({ "channel": channel })
            ));
        }
    }

    #[test]
    fn issue_1381_reader_open_uses_reader_fast_lane() {
        assert!(!is_slow_spoke_channel(
            Window::Reader,
            &json!({ "channel": "reader:open" })
        ));
    }

    #[test]
    fn mbox_status_and_cancel_use_main_fast_lane_while_start_stays_slow() {
        assert!(!is_slow_spoke_channel(
            Window::Main,
            &json!({ "channel": "mail:mboxStatus", "payload": { "jobId": "job-1" } })
        ));
        assert!(!is_slow_spoke_channel(
            Window::Main,
            &json!({ "channel": "mail:mboxCancel", "payload": { "jobId": "job-1" } })
        ));
        assert!(is_slow_spoke_channel(
            Window::Main,
            &json!({ "channel": "mail:mboxStart", "payload": { "jobId": "job-1" } })
        ));
        assert!(is_slow_spoke_channel(
            Window::Reader,
            &json!({ "channel": "mail:mboxStatus", "payload": { "jobId": "job-1" } })
        ));
        assert!(is_slow_spoke_channel(
            Window::Reader,
            &json!({ "channel": "mail:mboxCancel", "payload": { "jobId": "job-1" } })
        ));
    }

    #[test]
    fn cancel_dry_run_uses_main_fast_lane_while_dry_run_uses_ai_lane() {
        let cancel_obj = json!({ "channel": "emailBrain:runSkill", "payload": { "action": "cancelDryRun", "reqId": "dry-1" } });
        let cancel_arr = json!({ "channel": "emailBrain:runSkill", "payload": [{ "action": "cancelDryRun", "reqId": "dry-1" }] });
        let dry_run = json!({ "channel": "emailBrain:runSkill", "payload": { "skillId": "morning-brief", "dryRun": true, "reqId": "dry-1" } });
        assert!(!is_slow_spoke_channel(Window::Main, &cancel_obj));
        assert!(!is_slow_spoke_channel(Window::Main, &cancel_arr));
        assert!(is_slow_spoke_channel(Window::Main, &dry_run));
        assert!(is_ai_lane_spoke_channel(Window::Main, &dry_run));
        assert!(!is_ai_lane_spoke_channel(Window::Main, &cancel_obj));
    }

    #[test]
    fn translate_window_admitted_channels_stay_on_fast_lane() {
        for channel in [
            "translate:pullSeed",
            "config:getTheme",
            "morrow:configGetAccent",
            "morrow:configGetTranslateTargetLanguage",
            "mail:translateStart",
            "mail:translateCancel",
        ] {
            let body = json!({ "channel": channel });
            assert!(
                !is_slow_spoke_channel(Window::Translate, &body),
                "expected Translate {channel} on fast lane"
            );
            assert!(
                !is_ai_lane_spoke_channel(Window::Translate, &body),
                "expected Translate {channel} off AI lane"
            );
        }
    }

    #[test]
    fn preview_attachment_data_routes_to_spoke_pool_while_cancel_stays_fast() {
        let preview = json!({
            "channel": "mail:previewAttachmentData",
            "payload": {
                "accountId": "acct-1",
                "emailId": "m-1",
                "attachmentId": "att-1",
                "requestId": "req-preview-1"
            }
        });
        for window in [Window::Main, Window::Reader, Window::Compose] {
            assert!(
                is_slow_spoke_channel(window, &preview),
                "mail:previewAttachmentData must run on SpokePool in {window:?}"
            );
            assert!(
                !is_ai_lane_spoke_channel(window, &preview),
                "mail:previewAttachmentData must stay on mail spoke lane in {window:?}"
            );
            assert!(
                !is_slow_spoke_channel(
                    window,
                    &json!({
                        "channel": "mail:cancelAttachmentRequest",
                        "payload": { "requestId": "req-preview-1" }
                    })
                ),
                "mail:cancelAttachmentRequest must remain on fast lane in {window:?}"
            );
        }
    }

    #[test]
    fn p2_w4a_spawn_on_lane_with_cancel_skips_cancelled_token() {
        let pool = SpokePool::new(1);
        let tok = CancelToken::new_root();
        tok.cancel();
        let ran = Arc::new(AtomicUsize::new(0));
        let ran_clone = Arc::clone(&ran);
        pool.spawn_on_lane_with_cancel(false, Some(tok), move || {
            ran_clone.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();
        drop(pool);
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }
}
