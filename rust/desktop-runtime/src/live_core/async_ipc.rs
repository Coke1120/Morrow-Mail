use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
};

use morrow_ipc_dispatcher::{domain, Window};
use serde_json::Value;

use super::handlers::window_boot_read;

pub const MAX_SPOKE_WORKERS: usize = 4;
const MAX_QUEUED_JOBS: usize = 256;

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
                    | "emailBrain:getComposeSettings"
                    | "aiDraftWrite:start"
                    | "aiDraftWrite:cancel"
                    | "compose:open"
                    | "compose:pullSeed"
                    | "compose:setTitle"
                    | "compose:smokeWindow"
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
                "reader:pullSeed"
                    | "reader:arrangePair"
                    | "reader:privateChecklist"
                    | "mail:readCachedBody"
                    | "mail:previewAttachmentData"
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
                    | "mail:previewAttachmentData"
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
            )
        }
    }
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

/// Bounded background worker pool for slow network/AI/spoke IPC handlers.
/// Shuts down cleanly by waking all idle workers and joining threads on drop.
pub struct SpokePool {
    shared: Arc<PoolShared>,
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
        let shared = Arc::new(PoolShared {
            queue: Mutex::new(PoolQueue::default()),
            cv: Condvar::new(),
        });
        let mut workers = Vec::with_capacity(count);
        for index in 0..count {
            let shared_ref = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name(format!("morrow-ipc-worker-{index}"))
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
        Self { shared, workers }
    }

    pub fn spawn(&self, job: impl FnOnce() + Send + 'static) -> Result<(), &'static str> {
        let mut guard = self
            .shared
            .queue
            .lock()
            .map_err(|_| "IPC worker pool poisoned")?;
        if guard.closed {
            return Err("IPC worker pool is closed");
        }
        if guard.jobs.len() >= MAX_QUEUED_JOBS {
            return Err("IPC worker pool is busy");
        }
        guard.jobs.push_back(Box::new(job));
        self.shared.cv.notify_one();
        Ok(())
    }

    pub fn shutdown(&mut self) {
        if self.workers.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.shared.queue.lock() {
            guard.closed = true;
            self.shared.cv.notify_all();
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
