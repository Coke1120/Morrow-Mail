use std::{
    collections::HashMap,
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};

use serde::{Deserialize, Serialize};

use crate::session::WindowKey;

const INITIAL_PRUNE_THRESHOLD: usize = 8;
const INITIAL_MAP_PRUNE_THRESHOLD: usize = 16;

type CancelCallback = Box<dyn FnOnce() + Send + 'static>;

/// Logical UI or background surface within a window for epoch-based request cancellation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CancelSurface {
    OpenEmail,
    MailList,
    Search,
    Compose,
    Translate,
    Timeline,
    AiAssistant,
    BackgroundSync,
    Custom(String),
}

impl From<&str> for CancelSurface {
    fn from(value: &str) -> Self {
        match value {
            "openEmail" => Self::OpenEmail,
            "mailList" => Self::MailList,
            "search" => Self::Search,
            "compose" => Self::Compose,
            "translate" => Self::Translate,
            "timeline" => Self::Timeline,
            "aiAssistant" => Self::AiAssistant,
            "backgroundSync" => Self::BackgroundSync,
            other => Self::Custom(other.to_owned()),
        }
    }
}

struct CancelState {
    children: Vec<Weak<CancelNode>>,
    prune_threshold: usize,
    callbacks: Vec<(u64, CancelCallback)>,
    next_cb_id: u64,
}

impl Default for CancelState {
    fn default() -> Self {
        Self {
            children: Vec::new(),
            prune_threshold: INITIAL_PRUNE_THRESHOLD,
            callbacks: Vec::new(),
            next_cb_id: 1,
        }
    }
}

struct CancelNode {
    cancelled: Arc<AtomicBool>,
    /// Strong link to parent keeps ancestor chain alive while any child is live;
    /// parent holds only `Weak` links to children, so dropped leaves reclaim automatically.
    _parent: Option<Arc<CancelNode>>,
    state: Mutex<CancelState>,
}

impl CancelNode {
    fn new(parent: Option<Arc<CancelNode>>, cancelled: bool) -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(cancelled)),
            _parent: parent,
            state: Mutex::new(CancelState::default()),
        }
    }
}

/// Pure-std hierarchical cancellation token with `Weak` child tracking and attachable
/// wake/interrupt callbacks (e.g. `tokio::sync::Notify` or `rusqlite::InterruptHandle`).
#[derive(Clone)]
pub struct CancelToken {
    node: Arc<CancelNode>,
}

impl fmt::Debug for CancelToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CancelToken")
            .field("cancelled", &self.is_cancelled())
            .field("live_children", &self.live_child_count())
            .finish()
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new_root()
    }
}

/// RAII guard for a registered cancellation callback. Dropping the guard unregisters the
/// callback if the token has not yet been cancelled. Call [`Self::detach`] to keep the
/// callback registered without retaining the guard.
pub struct CancelCallbackGuard {
    node: Weak<CancelNode>,
    id: u64,
}

impl CancelCallbackGuard {
    fn noop() -> Self {
        Self {
            node: Weak::new(),
            id: 0,
        }
    }

    /// Leave the callback registered on the token until cancellation or token drop.
    pub fn detach(mut self) {
        self.id = 0;
        self.node = Weak::new();
    }
}

impl Drop for CancelCallbackGuard {
    fn drop(&mut self) {
        if self.id == 0 {
            return;
        }
        if let Some(node) = self.node.upgrade() {
            let mut state = node.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = state.callbacks.iter().position(|(id, _)| *id == self.id) {
                drop(state.callbacks.swap_remove(pos));
            }
        }
    }
}

impl CancelToken {
    /// Creates an independent root cancellation token.
    pub fn new_root() -> Self {
        Self {
            node: Arc::new(CancelNode::new(None, false)),
        }
    }

    /// Returns `true` if this token (or any ancestor) has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.node.cancelled.load(Ordering::Acquire)
    }

    /// Returns the underlying `Arc<AtomicBool>` flag for compatibility with legacy
    /// polling hooks such as `SpokeHost::active_request_cancellation`.
    pub fn cancelled_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.node.cancelled)
    }

    /// Derives a child token linked to this parent. If this parent is already cancelled,
    /// returns an immediately cancelled token without retaining a reference.
    pub fn child(&self) -> Self {
        let mut state = self.node.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.node.cancelled.load(Ordering::Acquire) {
            drop(state);
            return Self {
                node: Arc::new(CancelNode::new(None, true)),
            };
        }
        if state.children.len() >= state.prune_threshold {
            state.children.retain(|weak| weak.strong_count() > 0);
            state.prune_threshold = state
                .children
                .len()
                .saturating_mul(2)
                .max(INITIAL_PRUNE_THRESHOLD);
        }
        let child = Arc::new(CancelNode::new(Some(Arc::clone(&self.node)), false));
        state.children.push(Arc::downgrade(&child));
        Self { node: child }
    }

    /// Registers a one-shot callback invoked when this token is cancelled (for example
    /// waking an async `Notify` or firing `rusqlite::InterruptHandle::interrupt`).
    /// If already cancelled, the callback runs immediately outside any internal lock.
    pub fn on_cancel<F>(&self, callback: F) -> CancelCallbackGuard
    where
        F: FnOnce() + Send + 'static,
    {
        let mut state = self.node.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.node.cancelled.load(Ordering::Acquire) {
            drop(state);
            callback();
            return CancelCallbackGuard::noop();
        }
        let id = state.next_cb_id;
        state.next_cb_id = state.next_cb_id.wrapping_add(1).max(1);
        state.callbacks.push((id, Box::new(callback)));
        CancelCallbackGuard {
            node: Arc::downgrade(&self.node),
            id,
        }
    }

    /// Cancels this token and iteratively cascades cancellation to all live descendants.
    /// All registered callbacks execute outside internal locks to prevent deadlocks.
    pub fn cancel(&self) {
        let mut stack = vec![Arc::clone(&self.node)];
        while let Some(current) = stack.pop() {
            let (children, callbacks) = {
                let mut state = current.state.lock().unwrap_or_else(|e| e.into_inner());
                if current.cancelled.swap(true, Ordering::AcqRel) {
                    continue;
                }
                let children = std::mem::take(&mut state.children);
                let callbacks = std::mem::take(&mut state.callbacks);
                state.prune_threshold = INITIAL_PRUNE_THRESHOLD;
                (children, callbacks)
            };
            for (_, cb) in callbacks {
                cb();
            }
            for weak in children {
                if let Some(child) = weak.upgrade() {
                    stack.push(child);
                }
            }
        }
    }

    /// Removes expired `Weak` child entries and returns the number of remaining live children.
    pub fn prune_dead_children(&self) -> usize {
        let mut state = self.node.state.lock().unwrap_or_else(|e| e.into_inner());
        state.children.retain(|weak| weak.strong_count() > 0);
        state.prune_threshold = state
            .children
            .len()
            .saturating_mul(2)
            .max(INITIAL_PRUNE_THRESHOLD);
        state.children.len()
    }

    /// Returns the number of currently live direct child tokens.
    pub fn live_child_count(&self) -> usize {
        let state = self.node.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .children
            .iter()
            .filter(|weak| weak.strong_count() > 0)
            .count()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WindowNodeKey {
    account_id: String,
    window_key: WindowKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SurfaceNodeKey {
    account_id: String,
    window_key: WindowKey,
    surface: CancelSurface,
    epoch: u64,
}

struct TreeMaps {
    accounts: HashMap<String, Weak<CancelNode>>,
    accounts_prune_threshold: usize,
    windows: HashMap<WindowNodeKey, Weak<CancelNode>>,
    windows_prune_threshold: usize,
    surfaces: HashMap<SurfaceNodeKey, Weak<CancelNode>>,
    surfaces_prune_threshold: usize,
    requests: HashMap<String, Weak<CancelNode>>,
    requests_prune_threshold: usize,
}

impl Default for TreeMaps {
    fn default() -> Self {
        Self {
            accounts: HashMap::new(),
            accounts_prune_threshold: INITIAL_MAP_PRUNE_THRESHOLD,
            windows: HashMap::new(),
            windows_prune_threshold: INITIAL_MAP_PRUNE_THRESHOLD,
            surfaces: HashMap::new(),
            surfaces_prune_threshold: INITIAL_MAP_PRUNE_THRESHOLD,
            requests: HashMap::new(),
            requests_prune_threshold: INITIAL_MAP_PRUNE_THRESHOLD,
        }
    }
}

/// Snapshot of live entries tracked by [`CancelTree`] across levels 2..5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CancelTreeStats {
    pub live_accounts: usize,
    pub live_windows: usize,
    pub live_surfaces: usize,
    pub live_requests: usize,
}

/// Five-level hierarchical cancellation registry:
/// `AppRoot -> Account(account_id) -> Window(WindowKey) -> Surface(surface, epoch) -> Request(req_id)`.
///
/// All intermediate and leaf maps store `Weak` references so completed scopes are reclaimed
/// automatically once callers drop their [`CancelToken`] handles.
pub struct CancelTree {
    root: CancelToken,
    maps: Mutex<TreeMaps>,
}

impl Default for CancelTree {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelTree {
    /// Creates a new cancellation tree rooted at a fresh `AppRoot` token.
    pub fn new() -> Self {
        Self {
            root: CancelToken::new_root(),
            maps: Mutex::new(TreeMaps::default()),
        }
    }

    /// Level 1 (`AppRoot`): returns the root cancellation token.
    pub fn root(&self) -> CancelToken {
        self.root.clone()
    }

    /// Cancels `AppRoot`, cascading cancellation to every account, window, surface, and request.
    pub fn cancel_all(&self) {
        {
            let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            maps.accounts.clear();
            maps.windows.clear();
            maps.surfaces.clear();
            maps.requests.clear();
        }
        self.root.cancel();
    }

    /// Level 2 (`Account`): gets or creates the token for `account_id` under `AppRoot`.
    pub fn account(&self, account_id: &str) -> CancelToken {
        let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        self.account_locked(&mut maps, account_id)
    }

    /// Cancels the active token for `account_id` and all descendant windows, surfaces, and requests.
    /// Subsequent calls to [`Self::account`] for `account_id` receive a fresh token unless `AppRoot` is cancelled.
    pub fn cancel_account(&self, account_id: &str) -> bool {
        let target = {
            let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            maps.windows.retain(|k, _| k.account_id != account_id);
            maps.surfaces.retain(|k, _| k.account_id != account_id);
            maps.accounts
                .remove(account_id)
                .and_then(|weak| weak.upgrade())
        };
        if let Some(node) = target {
            CancelToken { node }.cancel();
            true
        } else {
            false
        }
    }

    /// Level 3 (`Window`): gets or creates the token for `(account_id, window_key)`.
    pub fn window(&self, account_id: &str, window_key: WindowKey) -> CancelToken {
        let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        self.window_locked(&mut maps, account_id, window_key)
    }

    /// Cancels all tokens bound to `window_key` across all accounts (for example when a
    /// Reader or Compose window closes). Returns the number of live window scopes cancelled.
    pub fn cancel_window(&self, window_key: WindowKey) -> usize {
        let targets = {
            let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            maps.surfaces.retain(|k, _| k.window_key != window_key);
            let matching: Vec<WindowNodeKey> = maps
                .windows
                .keys()
                .filter(|k| k.window_key == window_key)
                .cloned()
                .collect();
            let mut nodes = Vec::with_capacity(matching.len());
            for key in matching {
                if let Some(node) = maps.windows.remove(&key).and_then(|weak| weak.upgrade()) {
                    nodes.push(node);
                }
            }
            nodes
        };
        let count = targets.len();
        for node in targets {
            CancelToken { node }.cancel();
        }
        count
    }

    /// Cancels the token for a specific `(account_id, window_key)` pair.
    pub fn cancel_account_window(&self, account_id: &str, window_key: WindowKey) -> bool {
        let target = {
            let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            maps.surfaces
                .retain(|k, _| !(k.account_id == account_id && k.window_key == window_key));
            let key = WindowNodeKey {
                account_id: account_id.to_owned(),
                window_key,
            };
            maps.windows.remove(&key).and_then(|weak| weak.upgrade())
        };
        if let Some(node) = target {
            CancelToken { node }.cancel();
            true
        } else {
            false
        }
    }

    /// Level 4 (`Surface`): gets or creates the token for `(account_id, window_key, surface, epoch)`.
    pub fn surface(
        &self,
        account_id: &str,
        window_key: WindowKey,
        surface: CancelSurface,
        epoch: u64,
    ) -> CancelToken {
        let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        self.surface_locked(&mut maps, account_id, window_key, surface, epoch)
    }

    /// Cancels and evicts all surface scopes matching `(window_key, surface)` (optionally
    /// narrowed to `account_id`) whose `epoch < min_epoch`. Returns the count cancelled.
    pub fn cancel_surface_before_epoch(
        &self,
        account_id: Option<&str>,
        window_key: WindowKey,
        surface: &CancelSurface,
        min_epoch: u64,
    ) -> usize {
        let targets = {
            let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            let stale_keys: Vec<SurfaceNodeKey> = maps
                .surfaces
                .keys()
                .filter(|k| {
                    k.window_key == window_key
                        && k.surface == *surface
                        && k.epoch < min_epoch
                        && account_id.is_none_or(|acc| k.account_id == acc)
                })
                .cloned()
                .collect();
            let mut nodes = Vec::with_capacity(stale_keys.len());
            for key in stale_keys {
                if let Some(node) = maps.surfaces.remove(&key).and_then(|weak| weak.upgrade()) {
                    nodes.push(node);
                }
            }
            nodes
        };
        let count = targets.len();
        for node in targets {
            CancelToken { node }.cancel();
        }
        count
    }

    /// Level 5 (`Request`): creates and registers a leaf request token under
    /// `(account_id, window_key, surface, epoch)`. If a previous live request with the same
    /// `request_id` exists, it is replaced and cancelled outside the tree lock.
    pub fn request(
        &self,
        account_id: &str,
        window_key: WindowKey,
        surface: CancelSurface,
        epoch: u64,
        request_id: impl Into<String>,
    ) -> CancelToken {
        let request_id = request_id.into();
        let (token, replaced) = {
            let mut maps_guard = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            let maps = &mut *maps_guard;
            let surface_token =
                self.surface_locked(maps, account_id, window_key, surface, epoch);
            let req_token = surface_token.child();
            prune_map_if_needed(&mut maps.requests, &mut maps.requests_prune_threshold);
            let prev = maps
                .requests
                .insert(request_id, Arc::downgrade(&req_token.node))
                .and_then(|weak| weak.upgrade());
            (req_token, prev)
        };
        if let Some(prev_node) = replaced {
            CancelToken { node: prev_node }.cancel();
        }
        token
    }

    /// Cancels a specific live request by `request_id`.
    pub fn cancel_request(&self, request_id: &str) -> bool {
        let target = {
            let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
            maps.requests
                .remove(request_id)
                .and_then(|weak| weak.upgrade())
        };
        if let Some(node) = target {
            CancelToken { node }.cancel();
            true
        } else {
            false
        }
    }

    /// Prunes expired `Weak` entries across all tree maps and the root node.
    pub fn prune_dead(&self) -> CancelTreeStats {
        let mut maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        maps.accounts.retain(|_, w| w.strong_count() > 0);
        maps.windows.retain(|_, w| w.strong_count() > 0);
        maps.surfaces.retain(|_, w| w.strong_count() > 0);
        maps.requests.retain(|_, w| w.strong_count() > 0);
        maps.accounts_prune_threshold = maps
            .accounts
            .len()
            .saturating_mul(2)
            .max(INITIAL_MAP_PRUNE_THRESHOLD);
        maps.windows_prune_threshold = maps
            .windows
            .len()
            .saturating_mul(2)
            .max(INITIAL_MAP_PRUNE_THRESHOLD);
        maps.surfaces_prune_threshold = maps
            .surfaces
            .len()
            .saturating_mul(2)
            .max(INITIAL_MAP_PRUNE_THRESHOLD);
        maps.requests_prune_threshold = maps
            .requests
            .len()
            .saturating_mul(2)
            .max(INITIAL_MAP_PRUNE_THRESHOLD);
        let stats = CancelTreeStats {
            live_accounts: maps.accounts.len(),
            live_windows: maps.windows.len(),
            live_surfaces: maps.surfaces.len(),
            live_requests: maps.requests.len(),
        };
        drop(maps);
        self.root.prune_dead_children();
        stats
    }

    /// Returns current live token counts across all non-root levels without mutating maps.
    pub fn live_stats(&self) -> CancelTreeStats {
        let maps = self.maps.lock().unwrap_or_else(|e| e.into_inner());
        CancelTreeStats {
            live_accounts: maps
                .accounts
                .values()
                .filter(|w| w.strong_count() > 0)
                .count(),
            live_windows: maps
                .windows
                .values()
                .filter(|w| w.strong_count() > 0)
                .count(),
            live_surfaces: maps
                .surfaces
                .values()
                .filter(|w| w.strong_count() > 0)
                .count(),
            live_requests: maps
                .requests
                .values()
                .filter(|w| w.strong_count() > 0)
                .count(),
        }
    }

    fn account_locked(&self, maps: &mut TreeMaps, account_id: &str) -> CancelToken {
        if let Some(node) = maps.accounts.get(account_id).and_then(Weak::upgrade) {
            if !node.cancelled.load(Ordering::Acquire) {
                return CancelToken { node };
            }
        }
        prune_map_if_needed(&mut maps.accounts, &mut maps.accounts_prune_threshold);
        let token = self.root.child();
        maps.accounts
            .insert(account_id.to_owned(), Arc::downgrade(&token.node));
        token
    }

    fn window_locked(
        &self,
        maps: &mut TreeMaps,
        account_id: &str,
        window_key: WindowKey,
    ) -> CancelToken {
        let key = WindowNodeKey {
            account_id: account_id.to_owned(),
            window_key,
        };
        if let Some(node) = maps.windows.get(&key).and_then(Weak::upgrade) {
            if !node.cancelled.load(Ordering::Acquire) {
                return CancelToken { node };
            }
        }
        let account_token = self.account_locked(maps, account_id);
        prune_map_if_needed(&mut maps.windows, &mut maps.windows_prune_threshold);
        let token = account_token.child();
        maps.windows.insert(key, Arc::downgrade(&token.node));
        token
    }

    fn surface_locked(
        &self,
        maps: &mut TreeMaps,
        account_id: &str,
        window_key: WindowKey,
        surface: CancelSurface,
        epoch: u64,
    ) -> CancelToken {
        let key = SurfaceNodeKey {
            account_id: account_id.to_owned(),
            window_key,
            surface,
            epoch,
        };
        if let Some(node) = maps.surfaces.get(&key).and_then(Weak::upgrade) {
            if !node.cancelled.load(Ordering::Acquire) {
                return CancelToken { node };
            }
        }
        let window_token = self.window_locked(maps, account_id, window_key);
        prune_map_if_needed(&mut maps.surfaces, &mut maps.surfaces_prune_threshold);
        let token = window_token.child();
        maps.surfaces.insert(key, Arc::downgrade(&token.node));
        token
    }
}

fn prune_map_if_needed<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, Weak<CancelNode>>,
    threshold: &mut usize,
) {
    if map.len() >= *threshold {
        map.retain(|_, weak| weak.strong_count() > 0);
        *threshold = map.len().saturating_mul(2).max(INITIAL_MAP_PRUNE_THRESHOLD);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn five_level_hierarchy_cascades_parent_to_child_and_isolates_siblings() {
        let tree = CancelTree::new();

        let req_a1 = tree.request("acc-1", WindowKey::Main, CancelSurface::OpenEmail, 1, "r-a1");
        let req_a2 = tree.request(
            "acc-1",
            WindowKey::Reader(1),
            CancelSurface::OpenEmail,
            1,
            "r-a2",
        );
        let req_b1 = tree.request("acc-2", WindowKey::Main, CancelSurface::Search, 1, "r-b1");

        // Cancelling a single request does not affect siblings or ancestors.
        assert!(tree.cancel_request("r-a1"));
        assert!(req_a1.is_cancelled());
        assert!(!req_a2.is_cancelled());
        assert!(!req_b1.is_cancelled());
        assert!(!tree.root().is_cancelled());

        // Cancelling a window cascades to its surface/request only.
        assert_eq!(tree.cancel_window(WindowKey::Reader(1)), 1);
        assert!(req_a2.is_cancelled());
        assert!(!req_b1.is_cancelled());

        // Cancelling an account cascades to all remaining requests under that account only.
        let req_a3 = tree.request("acc-1", WindowKey::Compose(2), CancelSurface::Compose, 1, "r-a3");
        assert!(tree.cancel_account("acc-1"));
        assert!(req_a3.is_cancelled());
        assert!(!req_b1.is_cancelled());

        // Cancelling AppRoot cascades to everything remaining.
        tree.cancel_all();
        assert!(tree.root().is_cancelled());
        assert!(req_b1.is_cancelled());

        // New tokens created after AppRoot cancellation are immediately cancelled.
        let late = tree.request("acc-3", WindowKey::Main, CancelSurface::MailList, 1, "r-late");
        assert!(late.is_cancelled());
    }

    #[test]
    fn cancel_surface_before_epoch_evicts_only_stale_epochs() {
        let tree = CancelTree::new();

        let e1 = tree.request("acc-1", WindowKey::Main, CancelSurface::OpenEmail, 1, "r-e1");
        let e2 = tree.request("acc-1", WindowKey::Main, CancelSurface::OpenEmail, 2, "r-e2");
        let e3 = tree.request("acc-1", WindowKey::Main, CancelSurface::OpenEmail, 3, "r-e3");
        let other_surface =
            tree.request("acc-1", WindowKey::Main, CancelSurface::Search, 1, "r-search");
        let other_window = tree.request(
            "acc-1",
            WindowKey::Reader(9),
            CancelSurface::OpenEmail,
            1,
            "r-reader",
        );

        let cancelled = tree.cancel_surface_before_epoch(
            Some("acc-1"),
            WindowKey::Main,
            &CancelSurface::OpenEmail,
            3,
        );
        assert_eq!(cancelled, 2);
        assert!(e1.is_cancelled());
        assert!(e2.is_cancelled());
        assert!(!e3.is_cancelled());
        assert!(!other_surface.is_cancelled());
        assert!(!other_window.is_cancelled());
    }

    #[test]
    fn orphan_weak_children_and_scopes_reclaim_automatically() {
        let tree = CancelTree::new();

        for i in 0..64 {
            let req = tree.request(
                "acc-1",
                WindowKey::Main,
                CancelSurface::MailList,
                i,
                format!("req-{i}"),
            );
            assert!(!req.is_cancelled());
            // Dropped at end of loop iteration; ancestor chain should also drop.
        }

        let stats = tree.prune_dead();
        assert_eq!(stats, CancelTreeStats::default());
        assert_eq!(tree.root().live_child_count(), 0);
    }

    #[test]
    fn callbacks_fire_once_outside_lock_and_respect_guard_drop() {
        let root = CancelToken::new_root();
        let child = root.child();
        let hits = Arc::new(AtomicUsize::new(0));

        // Guard dropped before cancel -> callback must NOT fire.
        let hits_dropped = Arc::clone(&hits);
        {
            let _guard = child.on_cancel(move || {
                hits_dropped.fetch_add(1, Ordering::SeqCst);
            });
        }

        // Detached callback + retained guard -> both fire once, even if callback inspects token.
        let hits_live = Arc::clone(&hits);
        let child_probe = child.clone();
        child
            .on_cancel(move || {
                assert!(child_probe.is_cancelled());
                hits_live.fetch_add(1, Ordering::SeqCst);
            })
            .detach();

        let hits_flag = Arc::clone(&hits);
        let flag = child.cancelled_flag();
        let _guard = child.on_cancel(move || {
            assert!(flag.load(Ordering::Acquire));
            hits_flag.fetch_add(10, Ordering::SeqCst);
        });

        root.cancel();
        root.cancel(); // idempotent
        assert_eq!(hits.load(Ordering::SeqCst), 11);

        // Registering on an already-cancelled token invokes immediately.
        let hits_late = Arc::clone(&hits);
        let _late_guard = child.on_cancel(move || {
            hits_late.fetch_add(100, Ordering::SeqCst);
        });
        assert_eq!(hits.load(Ordering::SeqCst), 111);
    }
}
