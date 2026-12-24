use std::{
    future::Future,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use morrow_ipc_dispatcher::{
    cancel::{CancelToken, CancelTree},
    runtime_seam::{HttpClientHandle, HttpProfile, QoSLane, RuntimeHandle},
};
use reqwest::{redirect::Policy, Client};
use tokio::{
    runtime::{Builder, Handle, Runtime, RuntimeFlavor},
    sync::{AcquireError, OwnedSemaphorePermit, Semaphore, TryAcquireError},
};

pub const APP_RUNTIME_WORKER_THREADS: usize = 4;
const APP_RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const HTTP_POOL_MAX_IDLE_PER_HOST: usize = 4;

/// Process-wide shared async runtime for `morrow-desktop-runtime`.
///
/// Owns:
/// - A single 4-thread Tokio multi-threaded runtime (`morrow-app-rt`).
/// - Per-[`QoSLane`] admission [`Semaphore`]s (`Foreground=4`, background lanes `=2`).
/// - Two strictly isolated HTTPS-only [`reqwest::Client`] pools:
///   - [`HttpProfile::StandardNoRedirect`] (`https_only(true)` + `redirect::Policy::none()`)
///   - [`HttpProfile::UpdaterBoundedRedirect`] (`https_only(true)`, isolated pool for updater
///     release fetches whose explicit redirect loop enforces host allowlists and `<= 4` hops)
/// - The root 5-level [`CancelTree`] (`AppRoot -> Account -> Window -> Surface -> Request`).
pub struct AppRuntime {
    rt: Mutex<Option<Runtime>>,
    handle: Handle,
    qos_foreground: Arc<Semaphore>,
    qos_background_sync: Arc<Semaphore>,
    qos_search_index: Arc<Semaphore>,
    qos_ai_and_timeline: Arc<Semaphore>,
    standard_http: Arc<Client>,
    updater_http: Arc<Client>,
    cancel_tree: Arc<CancelTree>,
}

impl AppRuntime {
    /// Builds the shared 4-thread Tokio runtime, QoS semaphores, dual isolated HTTPS
    /// pools, and root cancellation tree.
    pub fn new() -> io::Result<Self> {
        let rt = Builder::new_multi_thread()
            .worker_threads(APP_RUNTIME_WORKER_THREADS)
            .thread_name("morrow-app-rt")
            .enable_all()
            .build()?;
        let handle = rt.handle().clone();

        let (standard_http, updater_http) = {
            let _enter = rt.enter();
            let standard = Client::builder()
                .https_only(true)
                .redirect(Policy::none())
                .connect_timeout(HTTP_CONNECT_TIMEOUT)
                .pool_max_idle_per_host(HTTP_POOL_MAX_IDLE_PER_HOST)
                .pool_idle_timeout(HTTP_POOL_IDLE_TIMEOUT)
                .user_agent("MorrowMail/2")
                .build()
                .map_err(|err| {
                    io::Error::other(format!("failed to build StandardNoRedirect HTTP pool: {err}"))
                })?;

            // Updater requests enforce host-allowlisted bounded redirects (<= 4 hops) via
            // `morrow_updater_policy::download::redirect_url` on every hop; keeping
            // `Policy::none()` on the underlying reqwest pool ensures no hop bypasses
            // the allowlist while remaining completely isolated from `standard_http`.
            let updater = Client::builder()
                .https_only(true)
                .redirect(Policy::none())
                .connect_timeout(HTTP_CONNECT_TIMEOUT)
                .pool_max_idle_per_host(2)
                .pool_idle_timeout(HTTP_POOL_IDLE_TIMEOUT)
                .user_agent("MorrowUpdater")
                .build()
                .map_err(|err| {
                    io::Error::other(format!(
                        "failed to build UpdaterBoundedRedirect HTTP pool: {err}"
                    ))
                })?;

            (Arc::new(standard), Arc::new(updater))
        };

        Ok(Self {
            rt: Mutex::new(Some(rt)),
            handle,
            qos_foreground: Arc::new(Semaphore::new(
                QoSLane::Foreground.default_concurrency_limit(),
            )),
            qos_background_sync: Arc::new(Semaphore::new(
                QoSLane::BackgroundSync.default_concurrency_limit(),
            )),
            qos_search_index: Arc::new(Semaphore::new(
                QoSLane::SearchIndex.default_concurrency_limit(),
            )),
            qos_ai_and_timeline: Arc::new(Semaphore::new(
                QoSLane::AiAndTimeline.default_concurrency_limit(),
            )),
            standard_http,
            updater_http,
            cancel_tree: Arc::new(CancelTree::new()),
        })
    }

    /// Returns a handle to the shared 4-thread Tokio runtime.
    pub fn handle(&self) -> &Handle {
        &self.handle
    }

    /// Runs `future` to completion on the shared Tokio runtime, safely bridging even if
    /// invoked from a thread that is already inside a Tokio runtime context.
    pub fn block_on<F>(&self, future: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        match Handle::try_current() {
            Ok(current) if current.runtime_flavor() == RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| self.handle.block_on(future))
            }
            Ok(_) => std::thread::scope(|scope| {
                scope
                    .spawn(|| self.handle.block_on(future))
                    .join()
                    .expect("AppRuntime::block_on bridge thread panicked")
            }),
            Err(_) => self.handle.block_on(future),
        }
    }

    /// Returns the QoS admission [`Semaphore`] for `lane`.
    pub fn semaphore(&self, lane: QoSLane) -> Arc<Semaphore> {
        match lane {
            QoSLane::Foreground => Arc::clone(&self.qos_foreground),
            QoSLane::BackgroundSync => Arc::clone(&self.qos_background_sync),
            QoSLane::SearchIndex => Arc::clone(&self.qos_search_index),
            QoSLane::AiAndTimeline => Arc::clone(&self.qos_ai_and_timeline),
        }
    }

    /// Attempts to acquire an owned QoS permit for `lane` without waiting.
    pub fn try_acquire_lane(&self, lane: QoSLane) -> Result<OwnedSemaphorePermit, TryAcquireError> {
        self.semaphore(lane).try_acquire_owned()
    }

    /// Asynchronously acquires an owned QoS permit for `lane`.
    pub async fn acquire_lane(&self, lane: QoSLane) -> Result<OwnedSemaphorePermit, AcquireError> {
        self.semaphore(lane).acquire_owned().await
    }

    /// Returns the `StandardNoRedirect` HTTPS-only, zero-redirect shared HTTP client.
    pub fn standard_http(&self) -> &Arc<Client> {
        &self.standard_http
    }

    /// Returns the isolated `UpdaterBoundedRedirect` HTTPS-only shared HTTP client.
    pub fn updater_http(&self) -> &Arc<Client> {
        &self.updater_http
    }

    /// Returns a profile-tagged [`HttpClientHandle`] for `SpokeHost` consumers.
    pub fn http_client_handle(&self, profile: HttpProfile) -> HttpClientHandle {
        match profile {
            HttpProfile::StandardNoRedirect => {
                HttpClientHandle::new(profile, Arc::clone(&self.standard_http))
            }
            HttpProfile::UpdaterBoundedRedirect => {
                HttpClientHandle::new(profile, Arc::clone(&self.updater_http))
            }
        }
    }

    /// Wraps the underlying shared Tokio [`Handle`] in a type-erased [`RuntimeHandle`] for
    /// `SpokeHost` consumers (which cannot depend on `morrow-desktop-runtime` and downcast
    /// directly to `tokio::runtime::Handle`).
    pub fn as_runtime_handle(&self) -> RuntimeHandle {
        RuntimeHandle::new(Arc::new(self.handle.clone()))
    }

    /// Extracts a cloned `tokio::runtime::Handle` from a `SpokeHost` [`RuntimeHandle`].
    pub fn from_runtime_handle(handle: &RuntimeHandle) -> Option<Handle> {
        handle.downcast_ref::<Handle>().cloned()
    }

    /// Returns the root 5-level cancellation tree.
    pub fn cancel_tree(&self) -> &Arc<CancelTree> {
        &self.cancel_tree
    }

    /// Returns the Level-1 `AppRoot` [`CancelToken`].
    pub fn root_cancel_token(&self) -> CancelToken {
        self.cancel_tree.root()
    }

    /// Cancels the root cancellation tree and drains the shared Tokio runtime cleanly.
    /// Idempotent and safe to call from both synchronous and async contexts.
    pub fn shutdown(&self) {
        self.cancel_tree.cancel_all();
        let rt = match self.rt.lock() {
            Ok(mut guard) => guard.take(),
            Err(poisoned) => poisoned.into_inner().take(),
        };
        if let Some(rt) = rt {
            if Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(APP_RUNTIME_SHUTDOWN_TIMEOUT);
            }
        }
    }
}

impl Drop for AppRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morrow_ipc_dispatcher::{cancel::CancelSurface, session::WindowKey};

    #[test]
    fn app_runtime_enforces_qos_permits_and_runs_futures() {
        let rt = Arc::new(AppRuntime::new().expect("AppRuntime::new"));
        assert_eq!(rt.handle().runtime_flavor(), RuntimeFlavor::MultiThread);

        let sum = rt.block_on(async { 20usize + 22 });
        assert_eq!(sum, 42);

        // Foreground allows 4 concurrent permits, 5th fails immediately.
        let fg_permits: Vec<_> = (0..4)
            .map(|_| rt.try_acquire_lane(QoSLane::Foreground).expect("fg permit"))
            .collect();
        assert!(rt.try_acquire_lane(QoSLane::Foreground).is_err());
        drop(fg_permits);
        assert!(rt.try_acquire_lane(QoSLane::Foreground).is_ok());

        // Background lanes allow 2 concurrent permits each.
        for lane in [
            QoSLane::BackgroundSync,
            QoSLane::SearchIndex,
            QoSLane::AiAndTimeline,
        ] {
            let p1 = rt.try_acquire_lane(lane).expect("bg permit 1");
            let p2 = rt.try_acquire_lane(lane).expect("bg permit 2");
            assert!(rt.try_acquire_lane(lane).is_err());
            drop((p1, p2));
        }

        let handle = rt.as_runtime_handle();
        let recovered = handle
            .downcast_ref::<Handle>()
            .expect("downcast tokio::runtime::Handle");
        assert_eq!(recovered.id(), rt.handle().id());
        assert_eq!(recovered.runtime_flavor(), RuntimeFlavor::MultiThread);
        let recovered_via_helper =
            AppRuntime::from_runtime_handle(&handle).expect("from_runtime_handle");
        assert_eq!(recovered_via_helper.id(), rt.handle().id());
    }

    #[test]
    fn app_runtime_isolates_http_pools_and_enforces_https_only() {
        let rt = AppRuntime::new().expect("AppRuntime::new");
        assert!(
            !Arc::ptr_eq(rt.standard_http(), rt.updater_http()),
            "StandardNoRedirect and UpdaterBoundedRedirect must be distinct pools"
        );

        let std_handle = rt.http_client_handle(HttpProfile::StandardNoRedirect);
        assert!(std_handle
            .downcast_ref::<Client>(HttpProfile::StandardNoRedirect)
            .is_some());
        assert!(std_handle
            .downcast_ref::<Client>(HttpProfile::UpdaterBoundedRedirect)
            .is_none());

        let upd_handle = rt.http_client_handle(HttpProfile::UpdaterBoundedRedirect);
        assert!(upd_handle
            .downcast_ref::<Client>(HttpProfile::UpdaterBoundedRedirect)
            .is_some());
        assert!(upd_handle
            .downcast_ref::<Client>(HttpProfile::StandardNoRedirect)
            .is_none());

        // Both pools strictly enforce https_only(true) and reject plain http:// URLs.
        let std_client = Arc::clone(rt.standard_http());
        let upd_client = Arc::clone(rt.updater_http());
        rt.block_on(async move {
            let err_std = std_client
                .get("http://127.0.0.1:9/plain")
                .send()
                .await
                .expect_err("StandardNoRedirect must reject http://");
            assert!(
                err_std.is_builder() || err_std.to_string().to_ascii_lowercase().contains("https"),
                "unexpected error for plain http on StandardNoRedirect: {err_std}"
            );

            let err_upd = upd_client
                .get("http://127.0.0.1:9/plain")
                .send()
                .await
                .expect_err("UpdaterBoundedRedirect must reject http://");
            assert!(
                err_upd.is_builder() || err_upd.to_string().to_ascii_lowercase().contains("https"),
                "unexpected error for plain http on UpdaterBoundedRedirect: {err_upd}"
            );
        });
    }

    #[test]
    fn app_runtime_shutdown_cascades_cancel_tree_and_drains_cleanly() {
        let rt = AppRuntime::new().expect("AppRuntime::new");
        let req_tok = rt.cancel_tree().request(
            "acct-1",
            WindowKey::Main,
            CancelSurface::OpenEmail,
            1,
            "req-1",
        );
        assert!(!req_tok.is_cancelled());
        rt.shutdown();
        assert!(rt.root_cancel_token().is_cancelled());
        assert!(req_tok.is_cancelled());
        // Idempotent second shutdown.
        rt.shutdown();
    }
}
