use std::{
    collections::HashMap,
    fs,
    path::{Component, Path},
    time::{Duration, Instant},
};

pub const MAIN_RENDERER_ASSET_PATH: &str = "/renderer/index.html";
#[cfg(test)]
pub const RECEIPT_RENDERER_ASSET_PATH: &str = "/renderer/receipt-pdf-preview.html";

/// Per-asset `Content-Security-Policy` header for `morrow://localhost` responses.
/// Aligns `renderer/index.html` with its `<meta>` policy so external `https:` / `http:`
/// mail images load when explicitly allowed by the user, while preserving strict
/// non-remote CSP on `receipt-pdf-preview.html` and `ai-setup.html`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn asset_content_security_policy(uri_path: &str) -> &'static str {
    if uri_path == MAIN_RENDERER_ASSET_PATH {
        "frame-src blob: data:; img-src 'self' data: blob: https: http:; form-action 'none'"
    } else {
        "frame-src 'none'; img-src 'self' data: blob:; form-action 'none'"
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ChildWindowCounts {
    pub has_reader: bool,
    pub has_link_notice: bool,
    pub has_receipt: bool,
    pub compose_count: usize,
    pub translate_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondInstanceAction {
    OpenMessageLink,
    ShowMainWindow,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ShellLifecycle {
    shell_closed: bool,
}

impl ShellLifecycle {
    pub fn is_shell_closed(&self) -> bool {
        self.shell_closed
    }

    pub fn close_main(&mut self, children: ChildWindowCounts) -> bool {
        self.shell_closed = true;
        self.should_exit(children)
    }

    pub fn handle_second_instance(&mut self, has_message_link: bool) -> SecondInstanceAction {
        if has_message_link {
            SecondInstanceAction::OpenMessageLink
        } else {
            self.shell_closed = false;
            SecondInstanceAction::ShowMainWindow
        }
    }

    pub fn should_exit(&self, children: ChildWindowCounts) -> bool {
        self.shell_closed
            && !children.has_reader
            && !children.has_link_notice
            && !children.has_receipt
            && children.compose_count == 0
            && children.translate_count == 0
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub const READER_OPEN_SUPERSEDED_ERROR: &str = "Superseded by a newer reader request.";
#[cfg_attr(not(windows), allow(dead_code))]
pub const READER_OPEN_CLOSED_ERROR: &str = "Window closed";

/// Validate a WebView2 `NewWindowRequested` target URL before delegating to the
/// host external browser launcher. `ReceiptPdf` preview windows and non-`http(s)`
/// schemes (or invalid/userinfo URLs) are strictly rejected.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn classify_new_window_external_url(url: &str, is_receipt_preview: bool) -> Option<&str> {
    if is_receipt_preview {
        return None;
    }
    morrow_ipc_dispatcher::spoke::validate_external_url(url).ok()
}

/// WebView2 `COREWEBVIEW2_PROCESS_FAILED_KIND` values that represent a full
/// view/browser crash requiring in-place recovery (matching WebView2 SDK enum):
/// - `0`: `BROWSER_PROCESS_EXITED`
/// - `1`: `RENDER_PROCESS_EXITED`
/// - `2`: `RENDER_PROCESS_UNRESPONSIVE`
/// - `3`: `FRAME_RENDER_PROCESS_EXITED` (subframe only; ignore top-level reload)
#[cfg_attr(not(windows), allow(dead_code))]
pub const MAX_WEBVIEW_RECOVERY_ATTEMPTS: u8 = 3;
#[cfg_attr(not(windows), allow(dead_code))]
pub const WEBVIEW_RECOVERY_WINDOW: Duration = Duration::from_secs(60);

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    Ignore,
    ReloadAfter { attempt: u8, delay: Duration },
    Exhausted,
}

#[derive(Debug, Clone, Copy)]
struct RecoveryWindowState {
    window_start: Instant,
    attempts: u8,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Default)]
pub struct WebViewRecoveryTracker {
    per_window: HashMap<morrow_ipc_dispatcher::session::WindowKey, RecoveryWindowState>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl WebViewRecoveryTracker {
    pub fn record_failure(
        &mut self,
        key: morrow_ipc_dispatcher::session::WindowKey,
        process_failed_kind: i32,
        now: Instant,
    ) -> RecoveryDecision {
        // Only recover top-level browser/renderer process exits or hangs; subframe/utility exits recover independently.
        if !matches!(process_failed_kind, 0 | 1 | 2) {
            return RecoveryDecision::Ignore;
        }
        let state = self.per_window.entry(key).or_insert(RecoveryWindowState {
            window_start: now,
            attempts: 0,
        });
        if now.saturating_duration_since(state.window_start) >= WEBVIEW_RECOVERY_WINDOW {
            state.window_start = now;
            state.attempts = 0;
        }
        if state.attempts >= MAX_WEBVIEW_RECOVERY_ATTEMPTS {
            return RecoveryDecision::Exhausted;
        }
        state.attempts += 1;
        let delay = match state.attempts {
            1 => Duration::from_millis(250),
            2 => Duration::from_millis(750),
            _ => Duration::from_millis(1500),
        };
        RecoveryDecision::ReloadAfter {
            attempt: state.attempts,
            delay,
        }
    }

    pub fn clear(&mut self, key: morrow_ipc_dispatcher::session::WindowKey) {
        self.per_window.remove(&key);
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn replace_pending_slot<T>(slot: &mut Option<T>, next: T) -> Option<T> {
    slot.replace(next)
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainClosePlan {
    CancelUpdateAndCloseCompose,
    AbortBeforeQuit,
    WaitForActiveDialogs,
    CloseMain,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub fn resolve_main_close(
    pending_main_close: &mut bool,
    pending_update_install: bool,
    has_compose_windows: bool,
    has_active_dialogs: bool,
    allow_before_quit: impl FnOnce() -> bool,
) -> MainClosePlan {
    *pending_main_close = false;
    if pending_update_install && has_compose_windows {
        return MainClosePlan::CancelUpdateAndCloseCompose;
    }
    if !allow_before_quit() {
        return MainClosePlan::AbortBeforeQuit;
    }
    if has_active_dialogs {
        *pending_main_close = true;
        return MainClosePlan::WaitForActiveDialogs;
    }
    MainClosePlan::CloseMain
}

fn is_safe_pdfjs_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn pdfjs_asset_mime(uri_path: &str, ext: &str) -> Option<&'static str> {
    match ext {
        "bcmap" => uri_path
            .strip_prefix("/renderer/vendor/pdfjs/cmaps/")
            .and_then(|name| name.strip_suffix(".bcmap"))
            .filter(|stem| is_safe_pdfjs_stem(stem))
            .map(|_| "application/octet-stream"),
        "pfb" => uri_path
            .strip_prefix("/renderer/vendor/pdfjs/standard_fonts/")
            .and_then(|name| name.strip_suffix(".pfb"))
            .filter(|stem| is_safe_pdfjs_stem(stem))
            .map(|_| "application/octet-stream"),
        "ttf" => uri_path
            .strip_prefix("/renderer/vendor/pdfjs/standard_fonts/")
            .and_then(|name| name.strip_suffix(".ttf"))
            .filter(|stem| is_safe_pdfjs_stem(stem))
            .map(|_| "font/ttf"),
        _ => None,
    }
}

pub fn read_asset_bytes(
    root: &Path,
    method: &str,
    scheme: Option<&str>,
    authority: Option<&str>,
    uri_path: &str,
    query: Option<&str>,
) -> Option<(&'static str, Vec<u8>)> {
    if method != "GET"
        || scheme != Some("morrow")
        || authority != Some("localhost")
        || (query.is_some()
            && (uri_path != "/renderer/index.html"
                || !matches!(
                    query,
                    Some("role=reader" | "role=compose" | "role=translate")
                )))
    {
        return None;
    }
    let path = Path::new(uri_path.strip_prefix('/')?);
    let mut parts = path.components();
    let Component::Normal(directory) = parts.next()? else {
        return None;
    };
    let allowed_dir = matches!(directory.to_str()?, "renderer" | "resources" | "shared");
    if !allowed_dir || !parts.all(|part| matches!(part, Component::Normal(_))) {
        return None;
    }
    let file = root.join(path).canonicalize().ok()?;
    if !file.starts_with(root.join(directory)) {
        return None;
    }
    let mime = match file.extension()?.to_str()? {
        "html" => "text/html; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        ext => pdfjs_asset_mime(uri_path, ext)?,
    };
    Some((mime, fs::read(file).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("repo root")
    }

    #[test]
    fn z2_01_second_instance_reopen_clears_shell_closed_and_keeps_app_alive() {
        let mut lifecycle = ShellLifecycle::default();
        let with_compose = ChildWindowCounts {
            compose_count: 1,
            ..Default::default()
        };
        assert!(!lifecycle.close_main(with_compose));
        assert!(lifecycle.is_shell_closed());

        let action = lifecycle.handle_second_instance(false);
        assert_eq!(action, SecondInstanceAction::ShowMainWindow);
        assert!(
            !lifecycle.is_shell_closed(),
            "reopening main window via SecondInstance must clear shell_closed"
        );
        assert!(
            !lifecycle.should_exit(ChildWindowCounts::default()),
            "closing last Compose window must not exit when main window was reopened"
        );
    }

    #[test]
    fn z2_01_reader_and_link_notice_prevent_premature_exit_and_exit_when_closed() {
        let mut lifecycle = ShellLifecycle::default();
        assert!(!lifecycle.close_main(ChildWindowCounts {
            compose_count: 1,
            ..Default::default()
        }));

        assert_eq!(
            lifecycle.handle_second_instance(true),
            SecondInstanceAction::OpenMessageLink
        );
        assert!(lifecycle.is_shell_closed());

        let reader_only = ChildWindowCounts {
            has_reader: true,
            ..Default::default()
        };
        assert!(
            !lifecycle.should_exit(reader_only),
            "closing last Compose window must not kill an open Reader window"
        );
        assert!(
            !lifecycle.should_exit(ChildWindowCounts {
                has_link_notice: true,
                ..Default::default()
            }),
            "closing last Compose window must not kill an open link-notice window"
        );
        assert!(lifecycle.should_exit(ChildWindowCounts::default()));
    }

    #[test]
    fn z2_06_read_asset_serves_pdfjs_cmaps_pfb_and_standard_ttf_fonts() {
        let root = repo_root();
        for (uri_path, expected_mime) in [
            (
                "/renderer/vendor/pdfjs/cmaps/Adobe-CNS1-UCS2.bcmap",
                "application/octet-stream",
            ),
            (
                "/renderer/vendor/pdfjs/standard_fonts/FoxitSerif.pfb",
                "application/octet-stream",
            ),
            (
                "/renderer/vendor/pdfjs/standard_fonts/LiberationSans-Regular.ttf",
                "font/ttf",
            ),
            (
                "/renderer/vendor/pdfjs/standard_fonts/LiberationSans-Bold.ttf",
                "font/ttf",
            ),
            (
                "/renderer/vendor/pdfjs/standard_fonts/LiberationSans-Italic.ttf",
                "font/ttf",
            ),
            (
                "/renderer/vendor/pdfjs/standard_fonts/LiberationSans-BoldItalic.ttf",
                "font/ttf",
            ),
        ] {
            let (mime, bytes) = read_asset_bytes(
                &root,
                "GET",
                Some("morrow"),
                Some("localhost"),
                uri_path,
                None,
            )
            .unwrap_or_else(|| panic!("expected 200 OK for {uri_path}"));
            assert_eq!(mime, expected_mime, "mime for {uri_path}");
            assert!(!bytes.is_empty(), "non-empty asset for {uri_path}");
        }

        // Security invariants: reject traversal, unexpected dirs, and non-pdfjs .bcmap/.pfb/.ttf
        for blocked in [
            "/renderer/vendor/pdfjs/cmaps/../standard_fonts/FoxitSerif.pfb",
            "/renderer/vendor/pdfjs/cmaps/sub/Adobe-CNS1-UCS2.bcmap",
            "/renderer/vendor/pdfjs/standard_fonts/LICENSE_FOXIT",
            "/renderer/other.ttf",
            "/shared/evil.bcmap",
        ] {
            assert!(
                read_asset_bytes(
                    &root,
                    "GET",
                    Some("morrow"),
                    Some("localhost"),
                    blocked,
                    None
                )
                .is_none(),
                "expected 404 for {blocked}"
            );
        }
    }

    #[test]
    fn asset_csp_allows_remote_mail_images_on_main_shell_while_keeping_receipt_strict() {
        let main_csp = asset_content_security_policy(MAIN_RENDERER_ASSET_PATH);
        assert!(main_csp.contains("img-src 'self' data: blob: https: http:"));
        assert!(main_csp.contains("frame-src blob: data:"));
        assert!(main_csp.contains("form-action 'none'"));

        for strict_path in [RECEIPT_RENDERER_ASSET_PATH, "/renderer/ai-setup.html"] {
            let strict_csp = asset_content_security_policy(strict_path);
            assert_eq!(
                strict_csp,
                "frame-src 'none'; img-src 'self' data: blob:; form-action 'none'"
            );
            assert!(!strict_csp.contains("https:"));
            assert!(!strict_csp.contains("http:"));
        }
    }

    #[test]
    fn replace_pending_slot_returns_superseded_request_for_settlement() {
        let mut slot = None;
        assert_eq!(replace_pending_slot(&mut slot, ("main", 1u64)), None);
        assert_eq!(
            replace_pending_slot(&mut slot, ("main", 2u64)),
            Some(("main", 1u64))
        );
        assert_eq!(slot, Some(("main", 2u64)));
        assert!(!READER_OPEN_SUPERSEDED_ERROR.is_empty());
        assert_eq!(READER_OPEN_CLOSED_ERROR, "Window closed");
    }

    #[test]
    fn resolve_main_close_clears_pending_flag_on_early_returns() {
        let mut pending_main_close = true;
        let mut before_quit_called = false;
        assert_eq!(
            resolve_main_close(&mut pending_main_close, true, true, false, || {
                before_quit_called = true;
                true
            }),
            MainClosePlan::CancelUpdateAndCloseCompose
        );
        assert!(!pending_main_close);
        assert!(!before_quit_called);

        pending_main_close = true;
        assert_eq!(
            resolve_main_close(&mut pending_main_close, false, false, false, || false),
            MainClosePlan::AbortBeforeQuit
        );
        assert!(!pending_main_close);

        assert_eq!(
            resolve_main_close(&mut pending_main_close, false, false, true, || true),
            MainClosePlan::WaitForActiveDialogs
        );
        assert!(pending_main_close);

        assert_eq!(
            resolve_main_close(&mut pending_main_close, false, false, false, || true),
            MainClosePlan::CloseMain
        );
        assert!(!pending_main_close);
    }

    #[test]
    fn new_window_external_url_allows_valid_https_and_denies_receipt_or_unsafe_schemes() {
        assert_eq!(
            classify_new_window_external_url("https://example.com/path?a=1", false),
            Some("https://example.com/path?a=1")
        );
        assert_eq!(
            classify_new_window_external_url("http://127.0.0.1:4321/callback", false),
            Some("http://127.0.0.1:4321/callback")
        );
        assert_eq!(
            classify_new_window_external_url("https://example.com/path", true),
            None,
            "ReceiptPdf preview must always deny NewWindowRequested"
        );
        for blocked in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/cmd.exe",
            "data:text/html,<script>alert(1)</script>",
            "ms-msdt:/id%20PCWDiagnostic",
            "http://example.com/plain",
            "https://user:pass@example.com/",
            "",
        ] {
            assert_eq!(
                classify_new_window_external_url(blocked, false),
                None,
                "blocked URL must be denied: {blocked}"
            );
        }
    }

    #[test]
    fn webview_recovery_tracker_bounds_retries_with_backoff_and_resets_after_window() {
        use morrow_ipc_dispatcher::session::WindowKey;
        let mut tracker = WebViewRecoveryTracker::default();
        let start = Instant::now();
        // Subframe/utility process exits are ignored for top-level reload.
        assert_eq!(
            tracker.record_failure(WindowKey::Main, 3, start),
            RecoveryDecision::Ignore
        );
        assert_eq!(
            tracker.record_failure(WindowKey::Main, 1, start),
            RecoveryDecision::ReloadAfter {
                attempt: 1,
                delay: Duration::from_millis(250),
            }
        );
        assert_eq!(
            tracker.record_failure(WindowKey::Main, 1, start + Duration::from_secs(5)),
            RecoveryDecision::ReloadAfter {
                attempt: 2,
                delay: Duration::from_millis(750),
            }
        );
        assert_eq!(
            tracker.record_failure(WindowKey::Main, 2, start + Duration::from_secs(10)),
            RecoveryDecision::ReloadAfter {
                attempt: 3,
                delay: Duration::from_millis(1500),
            }
        );
        assert_eq!(
            tracker.record_failure(WindowKey::Main, 1, start + Duration::from_secs(15)),
            RecoveryDecision::Exhausted
        );
        // After 60s healthy window, counter resets.
        assert_eq!(
            tracker.record_failure(WindowKey::Main, 1, start + Duration::from_secs(61)),
            RecoveryDecision::ReloadAfter {
                attempt: 1,
                delay: Duration::from_millis(250),
            }
        );
        // Independent per-window tracking (Compose does not share Main budget).
        assert_eq!(
            tracker.record_failure(WindowKey::Compose(1), 1, start + Duration::from_secs(15)),
            RecoveryDecision::ReloadAfter {
                attempt: 1,
                delay: Duration::from_millis(250),
            }
        );
    }
}
