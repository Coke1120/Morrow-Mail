use std::{any::Any, fmt, sync::Arc};

use serde::{Deserialize, Serialize};

/// QoS execution lane for shared `AppRuntime` admission and foreground prioritization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QoSLane {
    /// Interactive user operations (`mail:openEmail`, `mail:send`, OAuth, manual refresh).
    Foreground,
    /// Scheduled mailbox sync and background body backfill.
    BackgroundSync,
    /// FTS indexing, full-mailbox search, and local archive scans.
    SearchIndex,
    /// AI summary/translation/drafts, Email Brain, Timeline, and skill runs.
    AiAndTimeline,
}

impl QoSLane {
    /// Default concurrency permit cap for this lane in `AppRuntime`.
    pub const fn default_concurrency_limit(self) -> usize {
        match self {
            Self::Foreground => 4,
            Self::BackgroundSync | Self::SearchIndex | Self::AiAndTimeline => 2,
        }
    }

    /// Returns `true` when this lane should preempt or yield background sync work.
    pub const fn is_foreground(self) -> bool {
        matches!(self, Self::Foreground)
    }
}

/// Segregated HTTP client pool profile preventing redirect-policy cross-contamination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HttpProfile {
    /// `https_only(true)` with `redirect::Policy::none()` (Gmail, Graph, Calendar, AI APIs).
    StandardNoRedirect,
    /// `https_only(true)` with bounded HTTPS redirects (max 4), reserved for `updater-policy`.
    UpdaterBoundedRedirect,
}

impl HttpProfile {
    /// Maximum allowed HTTP redirect hops for this profile.
    pub const fn max_redirects(self) -> usize {
        match self {
            Self::StandardNoRedirect => 0,
            Self::UpdaterBoundedRedirect => 4,
        }
    }

    /// Both shared HTTP profiles strictly require HTTPS transport.
    pub const fn requires_https_only(self) -> bool {
        true
    }
}

/// Incremental domain mutation emitted strictly AFTER `tx.commit()` releases DB write locks.
/// Consumers (`fts_sync`, `RecipientIndex`, `db_cache_epoch`, Phase 2 delta pipelines)
/// subscribe without polling or holding SQLite transactions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum DomainMutation {
    MessagesUpserted {
        #[serde(rename = "accountId")]
        account_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        #[serde(rename = "messageIds")]
        message_ids: Vec<String>,
    },
    FlagsChanged {
        #[serde(rename = "accountId")]
        account_id: String,
        #[serde(rename = "messageIds")]
        message_ids: Vec<String>,
    },
    MessagesDeleted {
        #[serde(rename = "accountId")]
        account_id: String,
        #[serde(rename = "messageIds")]
        message_ids: Vec<String>,
    },
    DraftChanged {
        #[serde(rename = "accountId")]
        account_id: String,
        #[serde(rename = "draftId")]
        draft_id: String,
        deleted: bool,
    },
    FoldersChanged {
        #[serde(rename = "accountId")]
        account_id: String,
    },
}

impl DomainMutation {
    /// Returns the owning account identifier for this mutation.
    pub fn account_id(&self) -> &str {
        match self {
            Self::MessagesUpserted { account_id, .. }
            | Self::FlagsChanged { account_id, .. }
            | Self::MessagesDeleted { account_id, .. }
            | Self::DraftChanged { account_id, .. }
            | Self::FoldersChanged { account_id } => account_id,
        }
    }
}

/// Thread-safe post-commit sink for publishing [`DomainMutation`] events outside DB locks.
pub type DomainMutationSink = Arc<dyn Fn(DomainMutation) + Send + Sync>;

/// Type-erased handle to the shared host async runtime (`AppRuntime`), keeping
/// `morrow-ipc-dispatcher` free of `tokio` dependencies while remaining object-safe.
#[derive(Clone)]
pub struct RuntimeHandle {
    inner: Arc<dyn Any + Send + Sync>,
}

impl RuntimeHandle {
    pub fn new<T: Send + Sync + 'static>(handle: Arc<T>) -> Self {
        Self { inner: handle }
    }

    pub fn downcast_ref<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.downcast_ref::<T>()
    }

    pub fn downcast_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        Arc::clone(&self.inner).downcast::<T>().ok()
    }
}

impl fmt::Debug for RuntimeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RuntimeHandle(..)")
    }
}

/// Type-erased handle to the shared storage engine (`MailDbEngine`), keeping
/// `morrow-ipc-dispatcher` free of `rusqlite` dependencies while remaining object-safe.
#[derive(Clone)]
pub struct StorageHandle {
    inner: Arc<dyn Any + Send + Sync>,
}

impl StorageHandle {
    pub fn new<T: Send + Sync + 'static>(handle: Arc<T>) -> Self {
        Self { inner: handle }
    }

    pub fn downcast_ref<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.inner.downcast_ref::<T>()
    }

    pub fn downcast_arc<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        Arc::clone(&self.inner).downcast::<T>().ok()
    }
}

impl fmt::Debug for StorageHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("StorageHandle(..)")
    }
}

/// Profile-tagged handle to a segregated shared HTTP client pool. Downcasting enforces an
/// exact [`HttpProfile`] match so `StandardNoRedirect` and `UpdaterBoundedRedirect` pools
/// can never be mixed.
#[derive(Clone)]
pub struct HttpClientHandle {
    profile: HttpProfile,
    inner: Arc<dyn Any + Send + Sync>,
}

impl HttpClientHandle {
    pub fn new<T: Send + Sync + 'static>(profile: HttpProfile, client: Arc<T>) -> Self {
        Self {
            profile,
            inner: client,
        }
    }

    pub const fn profile(&self) -> HttpProfile {
        self.profile
    }

    pub fn downcast_ref<T: Send + Sync + 'static>(&self, expected: HttpProfile) -> Option<&T> {
        if self.profile != expected {
            return None;
        }
        self.inner.downcast_ref::<T>()
    }

    pub fn downcast_arc<T: Send + Sync + 'static>(
        &self,
        expected: HttpProfile,
    ) -> Option<Arc<T>> {
        if self.profile != expected {
            return None;
        }
        Arc::clone(&self.inner).downcast::<T>().ok()
    }
}

impl fmt::Debug for HttpClientHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpClientHandle")
            .field("profile", &self.profile)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn qos_lane_and_http_profile_invariants_hold() {
        assert_eq!(QoSLane::Foreground.default_concurrency_limit(), 4);
        assert!(QoSLane::Foreground.is_foreground());
        for bg in [
            QoSLane::BackgroundSync,
            QoSLane::SearchIndex,
            QoSLane::AiAndTimeline,
        ] {
            assert_eq!(bg.default_concurrency_limit(), 2);
            assert!(!bg.is_foreground());
        }

        assert_eq!(HttpProfile::StandardNoRedirect.max_redirects(), 0);
        assert_eq!(HttpProfile::UpdaterBoundedRedirect.max_redirects(), 4);
        assert!(HttpProfile::StandardNoRedirect.requires_https_only());
        assert!(HttpProfile::UpdaterBoundedRedirect.requires_https_only());
    }

    #[test]
    fn http_client_handle_enforces_profile_isolation() {
        #[derive(Debug, PartialEq, Eq)]
        struct FakeClient(&'static str);

        let std_handle = HttpClientHandle::new(
            HttpProfile::StandardNoRedirect,
            Arc::new(FakeClient("no-redirect")),
        );
        assert_eq!(
            std_handle.downcast_ref::<FakeClient>(HttpProfile::StandardNoRedirect),
            Some(&FakeClient("no-redirect"))
        );
        assert_eq!(
            std_handle.downcast_ref::<FakeClient>(HttpProfile::UpdaterBoundedRedirect),
            None
        );
        assert!(std_handle
            .downcast_arc::<FakeClient>(HttpProfile::UpdaterBoundedRedirect)
            .is_none());
    }

    #[test]
    fn domain_mutation_round_trips_json_and_exposes_account_id() {
        let mutation = DomainMutation::MessagesUpserted {
            account_id: "acc-42".to_owned(),
            folder: Some("INBOX".to_owned()),
            message_ids: vec!["m-1".to_owned(), "m-2".to_owned()],
        };
        assert_eq!(mutation.account_id(), "acc-42");
        let encoded = serde_json::to_value(&mutation).expect("serialize");
        assert_eq!(
            encoded,
            json!({
                "kind": "messagesUpserted",
                "accountId": "acc-42",
                "folder": "INBOX",
                "messageIds": ["m-1", "m-2"]
            })
        );
        let decoded: DomainMutation = serde_json::from_value(encoded).expect("deserialize");
        assert_eq!(decoded, mutation);
    }

    #[test]
    fn opaque_runtime_and_storage_handles_downcast_strictly_by_type() {
        #[derive(Debug, PartialEq, Eq)]
        struct FakeRuntime(u8);
        #[derive(Debug, PartialEq, Eq)]
        struct FakeStorage(u8);

        let rt = RuntimeHandle::new(Arc::new(FakeRuntime(4)));
        let st = StorageHandle::new(Arc::new(FakeStorage(1)));

        assert_eq!(rt.downcast_ref::<FakeRuntime>(), Some(&FakeRuntime(4)));
        assert_eq!(rt.downcast_ref::<FakeStorage>(), None);
        assert_eq!(st.downcast_ref::<FakeStorage>(), Some(&FakeStorage(1)));
        assert_eq!(st.downcast_ref::<FakeRuntime>(), None);
    }
}
