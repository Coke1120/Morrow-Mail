#![forbid(unsafe_code)]

use crate::{
    compose::{ComposeWindows, Origin, MAX_COMPOSE_BYTES},
    dev_profile::{LaunchMode, ISOLATED_MAIL_FLAG, WRITER_SNAPSHOT_FLAG},
    fixture_ipc::{admit, max_payload_bytes},
    live::{
        clear_pending_install_commit, dispatch_windows_install_commit,
        reconcile_windows_install_recovery, windows_wait_pid_arg, ClipboardSink,
        DispatchedExternalUrlSink, LiveProfile, NotificationSink, ProtocolRegistrar,
        VerifiedWindowsInstaller, Win32InstallRegistry, WindowKind, LOCAL_LINK_UNAVAILABLE,
    },
    native_shell::{
        apply_dialog_outcome, dialog_error_envelope, native_dialog_spec, normalize_clean_path,
        parse_smoke_native_panel, plan_external_open_action, resolve_reveal_saved_reply,
        sanitize_unhandled_timeline_export_request, shell_action_error_message, ActiveDialogEntry,
        ActiveDialogTracker, DialogSlot, NativeDialogKind, NativeDialogOutcome, SavedLocationLru,
        ShellActionKind,
    },
    receipt::{sample_pdf_len, ReceiptWindows, SAVE_UNAVAILABLE},
    run_directory::{open_regular, PinnedDirectory, RunDirectory},
    single_instance::{
        acquire_or_handoff, extract_message_link_args, AcquireOutcome, SingleInstanceGuard,
    },
    startup_upgrade::acknowledge_batches,
    templates::Desktop,
    translate::{reply_translate_boot, TranslateOrigin, TranslateWindows, OPEN_FAILED},
    webview_policy::{
        asset_content_security_policy, classify_new_window_external_url, extract_reader_target_ids,
        read_asset_bytes, replace_pending_slot, resolve_main_close, write_pdf_bytes_safely,
        ChildWindowCounts, MainClosePlan, RecoveryDecision, SecondInstanceAction, ShellLifecycle,
        WebViewRecoveryTracker, READER_OPEN_CLOSED_ERROR, READER_OPEN_SUPERSEDED_ERROR,
    },
    webview_profile,
    windows_protocol::{register_message_link_protocol, Win32ProtocolRegistry},
};
use morrow_desktop_runtime::{
    live_core::{
        async_ipc::{SpokePool, MAX_SPOKE_WORKERS},
        MailNotificationRequest, NotificationDelivery,
    },
    paths::Platform,
    quit::{
        prompt as build_quit_prompt, QuitChoice as RuntimeQuitChoice, QuitPromptHandshake,
        QuitResolution,
    },
    windows::{place, shell_minimum_size, Size},
};
use morrow_ipc_bridge::InvokeChannel;
use morrow_ipc_dispatcher::{
    dedicated::{
        parse_quit_scheduled_choice, parse_quit_scheduled_shown, QuitChoice as DedicatedQuitChoice,
    },
    session::WindowKey,
    Owner, Window as IpcWindow,
};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    cell::Cell,
    collections::{HashMap, VecDeque},
    env,
    io::{self, BufReader},
    ops::Range,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tao::{
    dpi::{LogicalPosition, LogicalSize},
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget},
    platform::{
        run_return::EventLoopExtRunReturn,
        windows::{WindowBuilderExtWindows, WindowExtWindows},
    },
    window::{Window, WindowBuilder},
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use wry::{
    http::{Request, Response},
    NewWindowResponse, PageLoadEvent, WebContext, WebView, WebViewBuilder,
    WebViewBuilderExtWindows,
};

const ENTRY: &str = "https://morrow.localhost/renderer/index.html";
const READER_ENTRY: &str = "https://morrow.localhost/renderer/index.html?role=reader";
const COMPOSE_ENTRY: &str = "https://morrow.localhost/renderer/index.html?role=compose";
const TRANSLATE_ENTRY: &str = "https://morrow.localhost/renderer/index.html?role=translate";
const RECEIPT_ENTRY: &str = "https://morrow.localhost/renderer/receipt-pdf-preview.html";
const RECEIPT_FIXTURE: &str = "--receipt-pdf-fixture";
const EVENTS: &str = include_str!("../../desktop-fixture/events.js");
const PRELOAD: &str = include_str!("preload.js");
const SMOKE: &str = include_str!("../../desktop-fixture/smoke.js");
const LIVE_SMOKE: &str = include_str!("live-smoke.js");
const RECEIPT_SMOKE: &str = include_str!("receipt-smoke.js");
const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const LIVE_PROFILE: &str = "--live-profile";
const DEFAULT_LIVE_SMOKE: &str = "--default-live-smoke";
const LIVE_SMOKE_FLAG: &str = "--live-smoke";
const WRITER: &str = "morrow-startup-upgrade-fixture.exe";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";

#[allow(clippy::large_enum_variant)]
enum Backend {
    Fixture(Desktop),
    Live(Box<LiveProfile>),
}

fn monitor_work_area(monitor: &tao::monitor::MonitorHandle) -> Value {
    let scale = monitor.scale_factor();
    let pos = monitor.position().to_logical::<f64>(scale);
    let size = monitor.size().to_logical::<f64>(scale);
    json!({
        "workArea": {
            "x": pos.x,
            "y": pos.y,
            "width": size.width,
            "height": size.height,
        }
    })
}

fn monitor_displays(target: &EventLoopWindowTarget<HostEvent>) -> Value {
    let monitors: Vec<Value> = target
        .available_monitors()
        .map(|monitor| monitor_work_area(&monitor))
        .collect();
    Value::Array(monitors)
}

#[allow(clippy::too_many_arguments)]
fn build_cascaded_child_window(
    target: &EventLoopWindowTarget<HostEvent>,
    title: &str,
    default_width: f64,
    default_height: f64,
    min_width: f64,
    min_height: f64,
    active_secondary_count: usize,
) -> Result<Window, Box<dyn std::error::Error>> {
    let displays = monitor_displays(target);
    let placement = crate::live::cascade_secondary_window_bounds(
        default_width,
        default_height,
        min_width,
        min_height,
        active_secondary_count,
        &displays,
    );
    let mut builder = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(placement.width, placement.height))
        .with_min_inner_size(LogicalSize::new(
            min_width.min(placement.width),
            min_height.min(placement.height),
        ));
    if let Some((x, y)) = placement.position {
        builder = builder.with_position(LogicalPosition::new(x, y));
    }
    Ok(builder.build(target)?)
}

fn apply_outer_window_rect(win: &Window, rect: crate::live::WindowRect) {
    win.set_minimized(false);
    win.set_visible(true);
    let scale = win.scale_factor();
    let inner = win.inner_size().to_logical::<f64>(scale);
    let outer = win.outer_size().to_logical::<f64>(scale);
    let chrome_w = (outer.width - inner.width).max(0.0);
    let chrome_h = (outer.height - inner.height).max(0.0);
    let target_w = (rect.width - chrome_w).max(320.0);
    let target_h = (rect.height - chrome_h).max(240.0);
    win.set_outer_position(LogicalPosition::new(rect.x, rect.y));
    win.set_inner_size(LogicalSize::new(target_w, target_h));
}

fn arrange_windows_side_by_side(
    target: &EventLoopWindowTarget<HostEvent>,
    backend: &Backend,
    main_window: &Window,
    shell_closed: bool,
    reader: Option<&Reader>,
    receipt: Option<&ReceiptWindow>,
) -> bool {
    let Some(reader_child) = reader else {
        return false;
    };
    let companion: Option<(&Window, bool)> = if let Some(receipt_child) = receipt {
        Some((&receipt_child.window, false))
    } else if !shell_closed {
        Some((main_window, true))
    } else {
        None
    };
    let Some((companion_win, companion_is_main)) = companion else {
        return false;
    };
    let displays = match reader_child.window.current_monitor() {
        Some(monitor) => Value::Array(vec![monitor_work_area(&monitor)]),
        None => monitor_displays(target),
    };
    let Some((left, right)) = crate::live::arrange_reader_pair_bounds(&displays) else {
        return false;
    };
    if companion_is_main {
        apply_outer_window_rect(companion_win, left);
        apply_outer_window_rect(&reader_child.window, right);
        save_window_state(companion_win, WindowKind::Main, backend);
    } else {
        apply_outer_window_rect(&reader_child.window, left);
        apply_outer_window_rect(companion_win, right);
    }
    save_window_state(&reader_child.window, WindowKind::Reader, backend);
    companion_win.set_focus();
    reader_child.window.set_focus();
    true
}

fn save_window_state(window: &Window, kind: WindowKind, backend: &Backend) {
    if let Backend::Live(live) = backend {
        let scale = window.scale_factor();
        let size = window.inner_size().to_logical::<f64>(scale);
        let mut patch = json!({ "width": size.width, "height": size.height });
        if let Ok(pos) = window.outer_position() {
            let pos = pos.to_logical::<f64>(scale);
            patch["x"] = json!(pos.x);
            patch["y"] = json!(pos.y);
        }
        let _ = live.save_window_state(kind, &patch);
    }
}

fn apply_placement(
    builder: WindowBuilder,
    backend: &Backend,
    kind: WindowKind,
    default_w: f64,
    default_h: f64,
    displays: &Value,
) -> (WindowBuilder, f64, f64) {
    let bounds = match backend {
        Backend::Fixture(_) => {
            place(
                &Value::Null,
                &Value::Null,
                Some(Size {
                    width: default_w,
                    height: default_h,
                }),
            )
            .bounds
        }
        Backend::Live(live) => {
            let placed = live.place_window(kind, default_w, default_h, displays);
            let b = &placed["value"]["bounds"];
            let width = b["width"].as_f64().unwrap_or(default_w);
            let height = b["height"].as_f64().unwrap_or(default_h);
            let mut builder = builder.with_inner_size(LogicalSize::new(width, height));
            if let (Some(x), Some(y)) = (b["x"].as_f64(), b["y"].as_f64()) {
                builder = builder.with_position(LogicalPosition::new(x, y));
            }
            return (builder, width, height);
        }
    };
    (
        builder.with_inner_size(LogicalSize::new(bounds.width, bounds.height)),
        bounds.width,
        bounds.height,
    )
}

fn read_asset(root: &Path, request: Request<Vec<u8>>) -> Option<(&'static str, Vec<u8>)> {
    let uri = request.uri();
    read_asset_bytes(
        root,
        request.method().as_str(),
        uri.scheme_str(),
        uri.authority().map(|authority| authority.as_str()),
        uri.path(),
        uri.query(),
    )
}

fn asset_response(root: &Path, request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let csp = asset_content_security_policy(request.uri().path());
    let mut response = Response::builder();
    let body = if let Some((mime, bytes)) = read_asset(root, request) {
        response = response
            .header("Content-Type", mime)
            .header("X-Content-Type-Options", "nosniff")
            .header("Content-Security-Policy", csp);
        bytes
    } else {
        response = response.status(404);
        Vec::new()
    };
    response
        .body(Cow::Owned(body))
        .expect("fixed asset headers")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Main,
    Reader(u64),
    Compose(u64),
    Translate(u64),
    ReceiptPdf(u64),
}

impl Source {
    fn window(self) -> IpcWindow {
        match self {
            Self::Main => IpcWindow::Main,
            Self::Reader(_) => IpcWindow::Reader,
            Self::Compose(_) => IpcWindow::Compose,
            Self::Translate(_) => IpcWindow::Translate,
            Self::ReceiptPdf(_) => IpcWindow::ReceiptPdf,
        }
    }

    fn key(self) -> WindowKey {
        match self {
            Self::Main => WindowKey::Main,
            Self::Reader(gen_id) => WindowKey::Reader(gen_id),
            Self::Compose(id) => WindowKey::Compose(id),
            Self::Translate(id) => WindowKey::Translate(id),
            Self::ReceiptPdf(gen) => WindowKey::ReceiptPdf(gen),
        }
    }
}

fn dialog_slot(source: Source) -> Option<DialogSlot> {
    match source {
        Source::Main => Some(DialogSlot::Main),
        Source::Reader(_) => Some(DialogSlot::Reader),
        _ => None,
    }
}

enum HostEvent {
    Bridge(Source, Option<u64>, BridgeRequest),
    BridgeAsyncReply {
        source: Source,
        id: Option<u64>,
        channel: String,
        reveal_token: Option<String>,
        reply: Value,
    },
    ShellActionCompleted {
        source: Source,
        id: Option<u64>,
        reply: Value,
    },
    NativeDialogCompleted {
        token: u64,
        source: Source,
        id: Option<u64>,
        channel: String,
        request: Value,
        spec: NativeDialogKind,
        outcome: NativeDialogOutcome,
    },
    FlushEvents,
    ReaderTitle(u64, String),
    ComposeLoad(u64, PageLoadEvent),
    ReceiptRenderLoaded(u64),
    ReceiptRenderTitle(u64, String),
    ReceiptRenderProbe(u64, String),
    ReceiptRenderProbeError(u64, String),
    ReaderSavePdfMenu(u64),
    ReceiptPdfCaptured(u64, Result<Vec<u8>, String>),
    ReceiptPdfSaved {
        token: u64,
        generation: u64,
        id: Option<u64>,
        reply: Value,
        saved: bool,
    },
    CloseSecondaryWindow(Source),
    WebViewProcessFailed {
        source: Source,
        kind: i32,
    },
    #[allow(dead_code)]
    NotificationClicked(String),
    NewWindowExternalUrl(String),
    OpenExternalUrl {
        url: String,
        reply: std::sync::mpsc::Sender<Result<ExternalUrlWaitFn, String>>,
    },
    SecondInstance(Vec<String>),
    RequestMainQuit,
}

type ExternalUrlWaitFn = Box<dyn FnOnce() -> Result<(), String> + Send>;

#[derive(Default)]
struct QuitGuard {
    confirmed: bool,
    handshake: Option<QuitPromptHandshake>,
    prompt_deadline: Option<Instant>,
    pending_update_install: bool,
    pending_update_nonce: Option<String>,
}

impl QuitGuard {
    fn cancel_pending_update_state(&mut self, live_dir: Option<&Path>) -> Option<String> {
        self.pending_update_install = false;
        if let Some(dir) = live_dir {
            clear_pending_install_commit(dir);
        }
        self.pending_update_nonce.take()
    }
}

fn deliver_pending_update_resume(
    webview: &WebView,
    quit_guard: &mut QuitGuard,
    shell_closed: bool,
) {
    if let Some(nonce) = quit_guard.pending_update_nonce.take() {
        if !shell_closed {
            deliver_quit_prompt_event(webview, "host:updateResume", &json!({ "nonce": nonce }));
        }
    }
}

fn cancel_pending_update_and_resume(
    webview: &WebView,
    backend: &Backend,
    quit_guard: &mut QuitGuard,
    shell_closed: bool,
) {
    let live_dir = match backend {
        Backend::Live(live) => Some(live.directory()),
        Backend::Fixture(_) => None,
    };
    if let Some(nonce) = quit_guard.cancel_pending_update_state(live_dir) {
        if !shell_closed {
            deliver_quit_prompt_event(webview, "host:updateResume", &json!({ "nonce": nonce }));
        }
    }
}

fn app_version() -> String {
    serde_json::from_str::<Value>(include_str!("../../../package.json"))
        .ok()
        .and_then(|val| val["version"].as_str().map(str::to_owned))
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

fn random_quit_nonce_hex() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes)
        .map_err(|err| format!("Unable to generate quit prompt nonce: {err}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn deliver_quit_prompt_event(webview: &WebView, channel: &str, payload: &Value) {
    if let Ok(arg) = js_json_arg(&json!([{
        "channel": channel,
        "payload": payload,
    }])) {
        let _ = webview.evaluate_script(&format!("window.__morrowDeliverEvents({arg});"));
    }
}

fn check_before_quit(
    live: &mut LiveProfile,
    webview: &WebView,
    quit_guard: &mut QuitGuard,
) -> bool {
    if quit_guard.confirmed {
        return true;
    }
    if quit_guard.handshake.is_some() {
        return false;
    }
    let list_reply = live.reply_for_key(
        WindowKey::Main,
        &json!({
            "operation": "invoke",
            "channel": "mail:listScheduled",
            "payload": {}
        }),
    );
    let filtered_rows;
    let prompt_input = if list_reply["value"]["success"] == true {
        if let Some(items) = list_reply["value"]["data"].as_array() {
            let active: Vec<Value> = items
                .iter()
                .filter(|row| matches!(row["status"].as_str(), Some("pending" | "sending")))
                .cloned()
                .collect();
            filtered_rows = Value::Array(active);
            Some(&filtered_rows)
        } else {
            None
        }
    } else {
        None
    };
    let Some(prompt) = build_quit_prompt(prompt_input) else {
        return true;
    };
    let Ok(nonce) = random_quit_nonce_hex() else {
        deliver_pending_update_resume(webview, quit_guard, false);
        return false;
    };
    let Ok(handshake) = QuitPromptHandshake::start(nonce.clone()) else {
        deliver_pending_update_resume(webview, quit_guard, false);
        return false;
    };
    let Ok(mut prompt_val) = serde_json::to_value(&prompt) else {
        deliver_pending_update_resume(webview, quit_guard, false);
        return false;
    };
    if let Some(obj) = prompt_val.as_object_mut() {
        obj.insert("nonce".to_owned(), json!(nonce));
        if obj.get("uncertain").and_then(Value::as_bool) == Some(true) {
            obj.entry("title".to_owned())
                .or_insert_with(|| json!("Quit Morrow Mail?"));
            obj.entry("body".to_owned()).or_insert_with(|| {
                json!("Scheduled messages could not be checked right now. Any pending scheduled messages will not send while Morrow Mail is closed.")
            });
        }
    }
    quit_guard.handshake = Some(handshake);
    quit_guard.prompt_deadline = Some(Instant::now() + Duration::from_secs(3));
    let mut events = Vec::with_capacity(2);
    if let Some(resume_nonce) = quit_guard.pending_update_nonce.take() {
        events.push(json!({
            "channel": "host:updateResume",
            "payload": { "nonce": resume_nonce },
        }));
    }
    events.push(json!({
        "channel": "app:confirmQuitScheduled",
        "payload": prompt_val,
    }));
    if let Ok(arg) = js_json_arg(&Value::Array(events)) {
        let _ = webview.evaluate_script(&format!("window.__morrowDeliverEvents({arg});"));
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn request_exit_when_dialogs_clear(
    active_dialogs: &mut ActiveDialogTracker,
    pending_main_exit: &mut bool,
    control: &mut ControlFlow,
) {
    if active_dialogs.any_active() {
        active_dialogs.cancel_all(crate::os_dialogs_ffi::cancel_owned_dialog);
        *pending_main_exit = true;
    } else {
        *control = ControlFlow::Exit;
    }
}

#[allow(clippy::too_many_arguments)]
fn try_close_main_window(
    window: &Window,
    webview: &WebView,
    backend: &mut Backend,
    quit_guard: &mut QuitGuard,
    smoke: bool,
    receipt_render: &mut Option<ReceiptRenderWindow>,
    reader: &mut Option<Reader>,
    link_notice: &mut Option<LinkNoticeWindow>,
    receipt: &mut Option<ReceiptWindow>,
    receipts: &mut ReceiptWindows,
    compose_windows: &mut HashMap<u64, ComposeWindow>,
    translate: &mut TranslateWindows,
    translate_windows: &mut HashMap<u64, TranslateWindow>,
    shell_lifecycle: &mut ShellLifecycle,
    active_dialogs: &mut ActiveDialogTracker,
    pending_main_close: &mut bool,
    pending_main_exit: &mut bool,
    pending_reader_close: &mut bool,
    pending_reader_open: &mut Option<(Source, Option<u64>, BridgeRequest)>,
    control: &mut ControlFlow,
) {
    match resolve_main_close(
        pending_main_close,
        quit_guard.pending_update_install,
        !compose_windows.is_empty(),
        active_dialogs.any_active(),
        || {
            if !smoke {
                if let Backend::Live(live) = backend {
                    return check_before_quit(live, webview, quit_guard);
                }
            }
            true
        },
    ) {
        MainClosePlan::CancelUpdateAndCloseCompose => {
            cancel_pending_update_and_resume(
                webview,
                backend,
                quit_guard,
                shell_lifecycle.is_shell_closed(),
            );
            for child in compose_windows.values_mut() {
                let _ = child.request_close();
            }
            return;
        }
        MainClosePlan::AbortBeforeQuit => {
            window.set_visible(true);
            window.set_minimized(false);
            window.set_focus();
            let _ = webview.focus();
            return;
        }
        MainClosePlan::WaitForActiveDialogs => {
            active_dialogs.cancel_all(crate::os_dialogs_ffi::cancel_owned_dialog);
            return;
        }
        MainClosePlan::CloseMain => {}
    }
    *pending_reader_close = false;
    if let Some((prev_source, prev_id, _)) = pending_reader_open.take() {
        reject_pending_reader_open(
            prev_source,
            prev_id,
            READER_OPEN_CLOSED_ERROR,
            shell_lifecycle.is_shell_closed(),
            webview,
            reader,
            receipt,
            receipts,
            compose_windows,
            translate_windows,
        );
    }
    save_window_state(window, WindowKind::Main, backend);
    drop(receipt_render.take());
    if close_reader_window(reader, backend, active_dialogs) {
        match backend {
            Backend::Fixture(desktop) => desktop.close_reader(),
            Backend::Live(live) => live.close_reader(None),
        }
    }
    close_receipt(receipt, receipts, backend);
    if let Backend::Live(live) = backend {
        live.close_window(WindowKey::AiSetup);
    }
    if quit_guard.pending_update_install {
        drop(link_notice.take());
        for (id, child) in translate_windows.drain() {
            drop(child);
            translate.remove(id);
            if let Backend::Live(live) = &*backend {
                live.close_window(WindowKey::Translate(id));
            }
        }
    }
    window.set_visible(false);
    if shell_lifecycle.close_main(child_window_counts(
        reader,
        link_notice,
        receipt,
        compose_windows,
        translate_windows,
    )) {
        request_exit_when_dialogs_clear(active_dialogs, pending_main_exit, control);
    }
}

fn spawn_verified_windows_installer(verified: &VerifiedWindowsInstaller) -> io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    let verified_installer = &verified.artifact_path;
    let mut command = Command::new(verified_installer);
    command
        .current_dir(&verified.install_dir)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in [
        "LOCALAPPDATA",
        "APPDATA",
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "TEMP",
        "TMP",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
    ] {
        if let Some(val) = env::var_os(key) {
            command.env(key, val);
        }
    }
    command
        .args(["/S", "/LAUNCH"])
        .arg(windows_wait_pid_arg(std::process::id()))
        .raw_arg(format!("/D={}", verified.install_dir.display()));
    let _child = command.spawn()?;
    Ok(())
}

struct WindowsClipboardSink;

impl ClipboardSink for WindowsClipboardSink {
    fn write_text(&mut self, text: &str) -> Result<(), String> {
        use windows::core::HSTRING;
        use windows::ApplicationModel::DataTransfer::{Clipboard, DataPackage};

        let package = DataPackage::new().map_err(|err| err.to_string())?;
        package
            .SetText(&HSTRING::from(text))
            .map_err(|err| err.to_string())?;
        for attempt in 0..3 {
            match Clipboard::SetContent(&package) {
                Ok(()) => {
                    let _ = Clipboard::Flush();
                    return Ok(());
                }
                Err(err) if attempt < 2 => {
                    std::thread::sleep(Duration::from_millis(10));
                    let _ = err;
                }
                Err(err) => return Err(err.to_string()),
            }
        }
        Err("Failed to write clipboard".to_owned())
    }
}

fn start_windows_external_url_op(url: &str) -> Result<ExternalUrlWaitFn, String> {
    use std::future::IntoFuture as _;
    use windows::core::HSTRING;
    use windows::Foundation::Uri;
    use windows::System::Launcher;

    if !url.starts_with("https://") {
        return Err("Native Windows browser only opens https:// URLs".to_owned());
    }
    let uri = Uri::CreateUri(&HSTRING::from(url)).map_err(|err| err.to_string())?;
    // Initiate LaunchUriAsync on the Win32 STA UI thread; await completion off-thread with a bounded timeout.
    let op = Launcher::LaunchUriAsync(&uri).map_err(|err| err.to_string())?;
    let fut = op.into_future();
    Ok(Box::new(move || {
        crate::live::wait_bool_future_with_timeout(fut, Duration::from_secs(10))
    }))
}

fn windows_external_url_sink(proxy: EventLoopProxy<HostEvent>) -> DispatchedExternalUrlSink {
    DispatchedExternalUrlSink::new(
        std::thread::current().id(),
        // Direct UI-thread calls (e.g. host:updateManual) start LaunchUriAsync without blocking the COM pump.
        |url| start_windows_external_url_op(url).map(|_| ()),
        move |url| {
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            proxy
                .send_event(HostEvent::OpenExternalUrl {
                    url,
                    reply: reply_tx,
                })
                .map_err(|_| "Could not open external browser".to_owned())?;
            let wait_fn = reply_rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| "Could not open external browser".to_owned())??;
            wait_fn()
        },
    )
}

struct WindowsNotificationSink;

impl NotificationSink for WindowsNotificationSink {
    fn is_supported(&self) -> bool {
        false
    }

    fn show(&mut self, _request: &MailNotificationRequest) -> Result<NotificationDelivery, String> {
        Ok(NotificationDelivery::Unsupported)
    }
}

struct WindowsProtocolRegistrar {
    executable: PathBuf,
}

impl WindowsProtocolRegistrar {
    fn new(executable: PathBuf) -> Self {
        Self { executable }
    }
}

impl ProtocolRegistrar for WindowsProtocolRegistrar {
    fn ensure_registered(&mut self) -> Result<(), String> {
        let portable = env::var_os("PORTABLE_EXECUTABLE_FILE").map(PathBuf::from);
        let mut registry = Win32ProtocolRegistry;
        register_message_link_protocol(&mut registry, &self.executable, portable.as_deref())
            .map_err(str::to_owned)
    }
}

struct LinkNoticeWindow {
    _webview: WebView,
    window: Window,
}

fn open_link_notice_window(
    context: &mut WebContext,
    target: &EventLoopWindowTarget<HostEvent>,
    message: &str,
) -> Option<LinkNoticeWindow> {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Morrow Mail</title><style>body{{font-family:Segoe UI,sans-serif;margin:20px;color:#1f2328;background:#fff}}p{{margin:0;font-size:14px;line-height:1.5}}</style></head><body><p>{}</p></body></html>",
        message
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    );
    let window = WindowBuilder::new()
        .with_title("Morrow Mail")
        .with_inner_size(LogicalSize::new(420, 140))
        .with_resizable(false)
        .build(target)
        .ok()?;
    let webview = locked_webview(context)
        .with_javascript_disabled()
        .with_incognito(true)
        .with_download_started_handler(|_, _| false)
        .with_html(&html)
        .build(&window)
        .ok()?;
    window.set_focus();
    Some(LinkNoticeWindow {
        _webview: webview,
        window,
    })
}

struct ReceiptProbeGuard {
    proxy: EventLoopProxy<HostEvent>,
    generation: u64,
    completed: std::sync::atomic::AtomicBool,
}

impl ReceiptProbeGuard {
    fn new(proxy: EventLoopProxy<HostEvent>, generation: u64) -> Self {
        Self {
            proxy,
            generation,
            completed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn complete(&self, raw: String) {
        self.completed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self
            .proxy
            .send_event(HostEvent::ReceiptRenderProbe(self.generation, raw));
    }
}

impl Drop for ReceiptProbeGuard {
    fn drop(&mut self) {
        if !self.completed.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = self.proxy.send_event(HostEvent::ReceiptRenderProbeError(
                self.generation,
                "WebView2 script probe dropped without result".to_owned(),
            ));
        }
    }
}

struct ReceiptWindow {
    generation: u64,
    webview: WebView,
    window: Window,
}

struct ReceiptRenderWindow {
    generation: u64,
    webview: WebView,
    _window: Window,
    for_pdf_export: bool,
    loaded: bool,
    raw_probe: Option<String>,
    probe_error: Option<String>,
    saw_executed_title: bool,
}

#[derive(Default)]
struct LazyReceiptRenderContext {
    // Drop WebContext before its TempDir.
    context: Option<WebContext>,
    profile: webview_profile::LazyTempProfile,
}

impl LazyReceiptRenderContext {
    fn get_or_init(&mut self) -> io::Result<&mut WebContext> {
        if self.context.is_none() {
            let path = self
                .profile
                .get_or_create(webview_profile::RECEIPT_UDF_PREFIX)?;
            self.context = Some(WebContext::new(Some(path.to_owned())));
        }
        Ok(self.context.as_mut().expect("initialized render context"))
    }
}

struct Reader {
    generation: u64,
    webview: WebView,
    window: Window,
    account_id: Option<String>,
    email_id: Option<String>,
}

struct TranslateWindow {
    webview: WebView,
    window: Window,
    smoke_status: &'static str,
}

struct ComposeWindow {
    webview: WebView,
    window: Window,
    ready: bool,
    close_requested: bool,
}

impl ComposeWindow {
    fn request_close(&mut self) -> wry::Result<()> {
        self.close_requested = !self.ready;
        if self.ready {
            self.window.set_focus();
            self.webview.focus()?;
            self.webview
                .evaluate_script("window.__morrowFixtureRequestComposeClose();")?;
        }
        Ok(())
    }
}

fn locked_webview<'a>(context: &'a mut WebContext) -> WebViewBuilder<'a> {
    WebViewBuilder::new_with_web_context(context)
        .with_browser_accelerator_keys(false)
        .with_devtools(false)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
}

fn build_webview(
    context: &mut WebContext,
    window: &Window,
    root: PathBuf,
    preload: &str,
    proxy: EventLoopProxy<HostEvent>,
    source: Source,
) -> wry::Result<WebView> {
    let entry = match source {
        Source::Main => ENTRY,
        Source::Reader(_) => READER_ENTRY,
        Source::Compose(_) => COMPOSE_ENTRY,
        Source::Translate(_) => TRANSLATE_ENTRY,
        Source::ReceiptPdf(_) => RECEIPT_ENTRY,
    };
    let receipt = matches!(source, Source::ReceiptPdf(_));
    let navigated = Cell::new(false);
    let title_proxy = proxy.clone();
    let load_proxy = proxy.clone();
    let new_window_proxy = proxy.clone();
    let process_failed_proxy = proxy.clone();
    let builder = locked_webview(context)
        .with_https_scheme(true)
        .with_custom_protocol("morrow".into(), move |_, request| {
            asset_response(&root, request)
        })
        .with_initialization_script(preload)
        .with_navigation_handler(move |url| url == entry && (!receipt || !navigated.replace(true)))
        .with_new_window_req_handler(move |url, _| {
            if let Some(valid_url) = classify_new_window_external_url(&url, receipt) {
                let _ = new_window_proxy
                    .send_event(HostEvent::NewWindowExternalUrl(valid_url.to_owned()));
            }
            NewWindowResponse::Deny
        })
        .with_document_title_changed_handler(move |title| {
            if let Source::Reader(generation) = source {
                let _ = title_proxy.send_event(HostEvent::ReaderTitle(generation, title));
            }
        })
        .with_on_page_load_handler(move |event, url| {
            if let Source::Compose(id) = source {
                if url == entry {
                    let _ = load_proxy.send_event(HostEvent::ComposeLoad(id, event));
                }
            }
        })
        .with_ipc_handler(move |request| {
            // Wry subscribes to CoreWebView2.WebMessageReceived on this view's top document.
            if request.uri() == entry && request.body().len() <= MAX_COMPOSE_BYTES {
                if let Some((id, request)) = parse_bridge_envelope(request.into_body()) {
                    let _ = proxy.send_event(HostEvent::Bridge(source, id, request));
                }
            }
        })
        .with_url(entry.replacen("https://morrow.", "morrow://", 1));
    let webview = if receipt {
        builder
            .with_download_started_handler(|_, _| false)
            .build(window)?
    } else {
        builder.build(window)?
    };
    let _ = crate::os_dialogs_ffi::attach_process_failed_handler(
        &webview,
        Box::new(move |kind| {
            let _ = process_failed_proxy.send_event(HostEvent::WebViewProcessFailed {
                source,
                kind,
            });
        }),
    );
    Ok(webview)
}

/// Build an isolated receipt-HTML rendering WebView2 with JavaScript disabled (`SetIsScriptEnabled(false)`).
fn build_receipt_render_webview(
    context: &mut WebContext,
    window: &Window,
    html: &str,
    proxy: EventLoopProxy<HostEvent>,
    generation: u64,
) -> wry::Result<WebView> {
    let loaded = Cell::new(false);
    let title_proxy = proxy.clone();
    locked_webview(context)
        .with_javascript_disabled()
        .with_incognito(true)
        .with_focused(false)
        .with_visible(false)
        .with_navigation_handler(move |url| {
            let first = !loaded.replace(true);
            url == "about:blank" || (first && url.starts_with("data:text/html"))
        })
        .with_download_started_handler(|_, _| false)
        .with_document_title_changed_handler(move |title| {
            let _ = title_proxy.send_event(HostEvent::ReceiptRenderTitle(generation, title));
        })
        .with_on_page_load_handler(move |event, _| {
            if matches!(event, PageLoadEvent::Finished) {
                let _ = proxy.send_event(HostEvent::ReceiptRenderLoaded(generation));
            }
        })
        .with_html(html)
        .build(window)
}

fn upgrade_fixture(executable: &Path, directory: &Path, smoke: bool) -> io::Result<()> {
    let RunDirectory {
        path: run,
        pinned: _run_pin,
    } = RunDirectory::open(directory)?;
    let package = executable
        .parent()
        .ok_or_else(|| io::Error::other("Missing launcher directory"))?;
    let package_pin = PinnedDirectory::open(package)?;
    let (_writer, _) = open_regular(&package_pin.dir, WRITER, false, false, FILE_SHARE_READ)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("Expected the canonical startup-upgrade fixture writer: {error}"),
            )
        })?;
    let temp = run
        .parent()
        .expect("validated per-user temporary directory");
    let system_root =
        env::var_os("SystemRoot").ok_or_else(|| io::Error::other("Missing SystemRoot"))?;
    let user = dirs::home_dir().ok_or_else(|| io::Error::other("Missing Windows profile path"))?;
    let handshake = smoke && env::var_os(PRECOMMIT).is_some_and(|value| value == "1");
    let mut command = Command::new(package.join(WRITER));
    command
        .current_dir(&run)
        .env_clear()
        .env("SystemRoot", system_root)
        .env("USERPROFILE", user)
        .env("TEMP", temp)
        .env("TMP", temp);
    if handshake {
        command.env(PRECOMMIT, "1");
    } else {
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
    }
    let mut child = command.spawn()?;
    let complete = if handshake {
        Ok(true)
    } else {
        acknowledge_batches(
            BufReader::new(child.stdout.take().expect("piped writer stdout")),
            child.stdin.take().expect("piped writer stdin"),
        )
    };
    if complete.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    if !complete? || !status.success() {
        return Err(io::Error::other(format!(
            "Startup-upgrade fixture writer did not complete ({status})"
        )));
    }
    Ok(())
}

fn open_reader_window(
    context: &mut WebContext,
    target: &EventLoopWindowTarget<HostEvent>,
    generation: &mut u64,
    backend: &mut Backend,
    owner_window: &Window,
    root: &PathBuf,
    preload: &str,
    proxy: &EventLoopProxy<HostEvent>,
) -> Result<Reader, Box<dyn std::error::Error>> {
    *generation += 1;
    let current_gen = *generation;
    let reader_displays = monitor_displays(target);
    let (reader_builder, _, _) = apply_placement(
        WindowBuilder::new()
            .with_owner_window(owner_window.hwnd())
            .with_title("Message — Morrow Mail"),
        backend,
        WindowKind::Reader,
        900.0,
        680.0,
        &reader_displays,
    );
    let child_window = reader_builder.build(target)?;
    let menu_proxy = proxy.clone();
    let _ = crate::os_dialogs_ffi::install_reader_pdf_menu(
        child_window.hwnd(),
        Box::new(move || {
            let _ = menu_proxy.send_event(HostEvent::ReaderSavePdfMenu(current_gen));
        }),
    );
    let child_webview = build_webview(
        context,
        &child_window,
        root.clone(),
        preload,
        proxy.clone(),
        Source::Reader(current_gen),
    )?;
    child_window.set_focus();
    Ok(Reader {
        generation: current_gen,
        webview: child_webview,
        window: child_window,
        account_id: None,
        email_id: None,
    })
}

fn reply_bridge(webview: &WebView, id: u64, reply: &Value) {
    if let Ok(script) = build_reply_script(Some(id), reply, &[]) {
        let _ = webview.evaluate_script(&script);
    }
}

fn close_receipt(
    receipt: &mut Option<ReceiptWindow>,
    receipts: &mut ReceiptWindows,
    backend: &mut Backend,
) {
    if let Some(child) = receipt.take() {
        receipts.cancel(child.generation);
        if let Backend::Live(live) = backend {
            live.cancel_receipt_preview();
            live.close_window(WindowKey::ReceiptPdf(child.generation));
        }
        drop(child);
    }
}

fn close_reader_window(
    reader: &mut Option<Reader>,
    backend: &mut Backend,
    active_dialogs: &ActiveDialogTracker,
) -> bool {
    if active_dialogs.is_slot_occupied(DialogSlot::Reader) {
        return false;
    }
    if let Some(child) = reader.take() {
        save_window_state(&child.window, WindowKind::Reader, backend);
        if let Backend::Live(live) = backend {
            live.close_window(WindowKey::Reader(child.generation));
        }
        drop(child);
    }
    true
}

fn child_window_counts(
    reader: &Option<Reader>,
    link_notice: &Option<LinkNoticeWindow>,
    receipt: &Option<ReceiptWindow>,
    compose_windows: &HashMap<u64, ComposeWindow>,
    translate_windows: &HashMap<u64, TranslateWindow>,
) -> ChildWindowCounts {
    ChildWindowCounts {
        has_reader: reader.is_some(),
        has_link_notice: link_notice.is_some(),
        has_receipt: receipt.is_some(),
        compose_count: compose_windows.len(),
        translate_count: translate_windows.len(),
    }
}

fn spawn_winrt_shell_action(
    proxy: EventLoopProxy<HostEvent>,
    source: Source,
    id: Option<u64>,
    channel: String,
    mut reply: Value,
    action: ShellActionKind,
) {
    let err_msg = shell_action_error_message(&channel);
    std::thread::spawn(move || {
        if let Err(err) = execute_winrt_shell_action(&action) {
            eprintln!("Windows attachment shell action failed: {err}");
            let mut envelope = dialog_error_envelope(err_msg);
            reply["value"] = envelope["value"].take();
        }
        if id.is_some() {
            let _ = proxy.send_event(HostEvent::ShellActionCompleted { source, id, reply });
        }
    });
}

struct PendingNativeDialog {
    token: u64,
    source: Source,
    id: Option<u64>,
    channel: String,
    request: Value,
    spec: NativeDialogKind,
}

struct DialogCompletionGuard {
    proxy: EventLoopProxy<HostEvent>,
    finished: Arc<AtomicBool>,
    pending: Option<PendingNativeDialog>,
}

impl DialogCompletionGuard {
    fn complete(&mut self, outcome: NativeDialogOutcome) {
        self.finished.store(true, Ordering::Release);
        if let Some(pending) = self.pending.take() {
            let _ = self.proxy.send_event(HostEvent::NativeDialogCompleted {
                token: pending.token,
                source: pending.source,
                id: pending.id,
                channel: pending.channel,
                request: pending.request,
                spec: pending.spec,
                outcome,
            });
        }
    }
}

impl Drop for DialogCompletionGuard {
    fn drop(&mut self) {
        self.complete(NativeDialogOutcome::Cancelled);
    }
}

fn spawn_native_dialog_thread(
    proxy: EventLoopProxy<HostEvent>,
    owner_hwnd: isize,
    cancel_requested: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    pending: PendingNativeDialog,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("morrow-win-dialog".to_owned())
        .spawn(move || {
            let mut guard = DialogCompletionGuard {
                proxy,
                finished,
                pending: Some(pending),
            };
            let outcome = if cancel_requested.load(Ordering::Acquire) {
                NativeDialogOutcome::Cancelled
            } else {
                guard
                    .pending
                    .as_ref()
                    .map_or(NativeDialogOutcome::Cancelled, |item| {
                        crate::os_dialogs_ffi::run_native_dialog(owner_hwnd, &item.spec)
                    })
            };
            guard.complete(outcome);
        })
}

fn execute_winrt_shell_action(action: &ShellActionKind) -> Result<(), String> {
    use crate::native_shell::is_safe_regular_dir;
    use windows::core::HSTRING;
    use windows::Storage::StorageFile;
    use windows::System::{FolderLauncherOptions, Launcher};

    let clean = normalize_clean_path(action.path())
        .ok_or_else(|| "Invalid Windows attachment path".to_owned())?;
    if !crate::native_shell::is_safe_regular_single_link_file(&clean) {
        return Err("Refusing unsafe attachment path".to_owned());
    }
    let path_str = clean
        .to_str()
        .ok_or_else(|| "Non-UTF8 attachment path".to_owned())?;
    let file = StorageFile::GetFileFromPathAsync(&HSTRING::from(path_str))
        .map_err(|e| e.to_string())?
        .join()
        .map_err(|e| e.to_string())?;
    match action {
        ShellActionKind::LaunchFile(_) => {
            let launched = Launcher::LaunchFileAsync(&file)
                .map_err(|e| e.to_string())?
                .join()
                .map_err(|e| e.to_string())?;
            if !launched {
                return Err("Launcher::LaunchFileAsync returned false".to_owned());
            }
            Ok(())
        }
        ShellActionKind::SelectInFolder(_) => {
            let parent = clean
                .parent()
                .ok_or_else(|| "Missing attachment parent folder".to_owned())?;
            if !is_safe_regular_dir(parent) {
                return Err("Refusing unsafe attachment parent folder".to_owned());
            }
            let parent_str = parent
                .to_str()
                .ok_or_else(|| "Non-UTF8 parent folder path".to_owned())?;
            let options = FolderLauncherOptions::new().map_err(|e| e.to_string())?;
            options
                .ItemsToSelect()
                .map_err(|e| e.to_string())?
                .Append(&file)
                .map_err(|e| e.to_string())?;
            let launched =
                Launcher::LaunchFolderPathWithOptionsAsync(&HSTRING::from(parent_str), &options)
                    .map_err(|e| e.to_string())?
                    .join()
                    .map_err(|e| e.to_string())?;
            if !launched {
                return Err("Launcher::LaunchFolderPathWithOptionsAsync returned false".to_owned());
            }
            Ok(())
        }
    }
}

fn resolve_external_open_reply(reply: &mut Value) -> Option<(ShellActionKind, bool)> {
    if reply.get("value").and_then(|v| v.get("success")) != Some(&Value::Bool(true)) {
        return None;
    }
    let planned = reply
        .get("value")
        .and_then(|v| v.get("data"))
        .and_then(|d| d.get("path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|raw_path| plan_external_open_action(Path::new(raw_path)));
    if planned.is_none() {
        let mut err = dialog_error_envelope("That attachment could not be opened.");
        reply["value"] = err["value"].take();
    }
    planned
}

#[allow(clippy::too_many_arguments)]
fn dispatch_or_record_shell_action(
    channel: &str,
    action: ShellActionKind,
    downgraded_to_select: bool,
    smoke: bool,
    fail_next_shell_action: &mut bool,
    last_shell_action: &mut Option<Value>,
    reply: &mut Value,
    proxy: &EventLoopProxy<HostEvent>,
    source: Source,
    id: Option<u64>,
) -> bool {
    if smoke {
        if *fail_next_shell_action {
            *fail_next_shell_action = false;
            let mut err = dialog_error_envelope(shell_action_error_message(channel));
            reply["value"] = err["value"].take();
            return false;
        }
        let kind = match &action {
            ShellActionKind::LaunchFile(_) => "launchFile",
            ShellActionKind::SelectInFolder(_) => "selectInFolder",
        };
        *last_shell_action = Some(json!({
            "channel": channel,
            "kind": kind,
            "path": action.path().to_string_lossy(),
            "downgradedToSelect": downgraded_to_select,
        }));
        false
    } else {
        spawn_winrt_shell_action(
            proxy.clone(),
            source,
            id,
            channel.to_owned(),
            reply.clone(),
            action,
        );
        id.is_some()
    }
}

fn native_save_authorized(
    channel: &str,
    dialog: &NativeDialogKind,
    outcome: &NativeDialogOutcome,
) -> bool {
    match (channel, dialog, outcome) {
        (
            "mail:mboxPick" | "mail:emlPick",
            NativeDialogKind::OpenMultiFiles { .. },
            NativeDialogOutcome::MultiPaths(paths),
        ) => !paths.is_empty(),
        (
            "mail:importGoogleOauth",
            NativeDialogKind::OpenJsonFile,
            NativeDialogOutcome::SinglePath(_),
        ) => true,
        (
            "mail:attachmentSaveList",
            NativeDialogKind::PickFolder,
            NativeDialogOutcome::SinglePath(_),
        ) => true,
        (
            "timeline:export"
            | "mail:downloadAttachment"
            | "mail:downloadAttachmentsZip"
            | "mail:exportLocalMbox"
            | "host:getDebugLog",
            NativeDialogKind::SaveFile { .. },
            NativeDialogOutcome::SinglePath(_),
        ) => true,
        (
            "mail:exportLocalMessage",
            NativeDialogKind::SaveFile { .. } | NativeDialogKind::PickFolder,
            NativeDialogOutcome::SinglePath(_),
        ) => true,
        _ => false,
    }
}

fn extract_reveal_token(source: Source, channel: &str, request: &Value) -> Option<String> {
    if matches!(source, Source::Main | Source::Reader(_))
        && (channel == "mail:revealSavedAttachment"
            || (channel == "mail:exportLocalMessage" && request["payload"]["action"] == "reveal"))
    {
        request
            .get("payload")
            .and_then(|p| p.get("token"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn reject_pending_reader_open(
    source: Source,
    id: Option<u64>,
    reason: &str,
    shell_closed: bool,
    webview: &WebView,
    reader: &Option<Reader>,
    receipt: &Option<ReceiptWindow>,
    receipts: &ReceiptWindows,
    compose_windows: &HashMap<u64, ComposeWindow>,
    translate_windows: &HashMap<u64, TranslateWindow>,
) {
    let Some(req_id) = id else {
        return;
    };
    let reply_view = match source {
        Source::Main if !shell_closed => Some(webview),
        Source::Reader(gen_id) => reader
            .as_ref()
            .filter(|child| child.generation == gen_id)
            .map(|child| &child.webview),
        Source::ReceiptPdf(gen_id) => receipt
            .as_ref()
            .filter(|child| child.generation == gen_id && receipts.status(gen_id).is_some())
            .map(|child| &child.webview),
        Source::Compose(compose_id) => compose_windows.get(&compose_id).map(|child| &child.webview),
        Source::Translate(translate_id) => translate_windows
            .get(&translate_id)
            .map(|child| &child.webview),
        _ => None,
    };
    if let Some(view) = reply_view {
        let reply = json!({ "error": reason });
        if let Ok(script) = build_reply_script(Some(req_id), &reply, &[]) {
            let _ = view.evaluate_script(&script);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_bridge_reply(
    source: Source,
    id: Option<u64>,
    channel: &str,
    reveal_token: Option<String>,
    update_prepared_nonce: Option<String>,
    mut reply: Value,
    close_translate: Option<u64>,
    cancel_receipt: bool,
    backend: &mut Backend,
    use_persistent_udf: bool,
    webview: &WebView,
    window: &Window,
    reader: &mut Option<Reader>,
    link_notice: &Option<LinkNoticeWindow>,
    receipt: &mut Option<ReceiptWindow>,
    receipts: &mut ReceiptWindows,
    compose: &mut ComposeWindows,
    compose_windows: &mut HashMap<u64, ComposeWindow>,
    translate: &mut TranslateWindows,
    translate_windows: &mut HashMap<u64, TranslateWindow>,
    context: &mut WebContext,
    target: &EventLoopWindowTarget<HostEvent>,
    root: &PathBuf,
    preload: &str,
    proxy: &EventLoopProxy<HostEvent>,
    generation: &mut u64,
    shell_lifecycle: ShellLifecycle,
    quit_guard: &mut QuitGuard,
    saved_locations: &mut SavedLocationLru,
    eml_locations: &mut SavedLocationLru,
    active_dialogs: &mut ActiveDialogTracker,
    pending_receipt_close: &mut bool,
    pending_main_exit: &mut bool,
    recovery_tracker: &mut WebViewRecoveryTracker,
    fail_next_shell_action: &mut bool,
    last_shell_action: &mut Option<Value>,
    smoke: bool,
    result: &mut Result<String, String>,
    control: &mut ControlFlow,
) {
    if matches!(&*backend, Backend::Live(_))
        && webview_profile::is_account_cache_clear_channel(channel, &reply)
    {
        if let Err(err) = webview.clear_all_browsing_data() {
            eprintln!("Failed to clear WebView2 browsing data: {err}");
        }
        if use_persistent_udf {
            if let Backend::Live(live) = &*backend {
                if let Err(err) = webview_profile::mark_udf_clear_pending(live.directory()) {
                    eprintln!("Failed to mark persistent WebView2 profile for clear: {err}");
                }
            }
        }
    }
    let response = reply.as_object_mut().expect("object reply");
    if let Some(info) = response.remove("openTranslate") {
        if let Some(previous) = info["previous"].as_u64() {
            drop(translate_windows.remove(&previous));
        }
        let translate_id = info["id"].as_u64().expect("Translate ID");
        let title = info["title"].as_str().expect("Translate title");
        let active_secondary = compose_windows.len() + translate_windows.len();
        let opened = (|| -> Result<TranslateWindow, Box<dyn std::error::Error>> {
            let child_window = build_cascaded_child_window(
                target,
                title,
                1100.0,
                760.0,
                760.0,
                480.0,
                active_secondary,
            )?;
            let child_webview = build_webview(
                context,
                &child_window,
                root.clone(),
                preload,
                proxy.clone(),
                Source::Translate(translate_id),
            )?;
            child_window.set_focus();
            Ok(TranslateWindow {
                webview: child_webview,
                window: child_window,
                smoke_status: "loading",
            })
        })();
        match opened {
            Ok(child) => {
                translate_windows.insert(translate_id, child);
            }
            Err(error) => {
                eprintln!("Unable to open fixture Translate: {error}");
                translate.remove(translate_id);
                reply = serde_json::json!({ "error": OPEN_FAILED });
            }
        }
    } else if let Some(info) = response.remove("openCompose") {
        let compose_id = info["id"].as_u64().expect("Compose ID");
        let title = info["title"].as_str().expect("Compose title").to_owned();
        let active_secondary = compose_windows.len() + translate_windows.len();
        let opened = (|| -> Result<ComposeWindow, Box<dyn std::error::Error>> {
            let child_window = build_cascaded_child_window(
                target,
                &title,
                1200.0,
                900.0,
                720.0,
                560.0,
                active_secondary,
            )?;
            let child_webview = build_webview(
                context,
                &child_window,
                root.clone(),
                preload,
                proxy.clone(),
                Source::Compose(compose_id),
            )?;
            child_window.set_focus();
            Ok(ComposeWindow {
                webview: child_webview,
                window: child_window,
                ready: false,
                close_requested: false,
            })
        })();
        match opened {
            Ok(child) => {
                compose_windows.insert(compose_id, child);
            }
            Err(error) => {
                compose.remove(compose_id);
                reply = serde_json::json!({ "error": format!("Unable to open fixture Compose: {error}") });
            }
        }
    } else if response.remove("openReader").is_some() {
        let reader_target = response.remove("readerTarget");
        let (target_acct, target_email) = extract_reader_target_ids(reader_target.as_ref());
        if !matches!(source, Source::ReceiptPdf(_)) {
            if active_dialogs.cancel_slot(
                DialogSlot::ReceiptPdf,
                crate::os_dialogs_ffi::cancel_owned_dialog,
            ) {
                *pending_receipt_close = true;
            } else {
                close_receipt(receipt, receipts, backend);
            }
        }
        let closed_existing = if matches!(source, Source::Reader(_)) {
            !active_dialogs.is_slot_occupied(DialogSlot::Reader)
        } else {
            let closing_gen = reader.as_ref().map(|r| r.generation);
            let closed = close_reader_window(reader, backend, active_dialogs);
            if closed {
                if let Some(gen_id) = closing_gen {
                    recovery_tracker.clear(WindowKey::Reader(gen_id));
                }
            }
            closed
        };
        if !closed_existing {
            reply = serde_json::json!({ "error": "Close the open Reader dialog before opening another message." });
        } else {
            match open_reader_window(
                context, target, generation, backend, window, root, preload, proxy,
            ) {
                Ok(mut child) => {
                    child.account_id = target_acct;
                    child.email_id = target_email;
                    if let Some(prev) = reader.replace(child) {
                        recovery_tracker.clear(WindowKey::Reader(prev.generation));
                        save_window_state(&prev.window, WindowKind::Reader, backend);
                        if let Backend::Live(live) = &*backend {
                            live.close_window(WindowKey::Reader(prev.generation));
                        }
                        drop(prev);
                    }
                }
                Err(error) => {
                    match &mut *backend {
                        Backend::Fixture(desktop) => desktop.close_reader(),
                        Backend::Live(live) => live.close_reader(Some(*generation)),
                    }
                    reply = serde_json::json!({ "error": format!("Unable to open fixture Reader: {error}") });
                }
            }
        }
    }
    let response = reply.as_object_mut().expect("object reply");
    let had_update_quit_flag = matches!(source, Source::Main)
        && channel == "host:updatePrepared"
        && response
            .remove("updateQuitAndInstall")
            .and_then(|v| v.as_bool())
            == Some(true);
    let trigger_update_quit = had_update_quit_flag
        && !smoke
        && matches!(&*backend, Backend::Live(live) if !live.is_sandboxed_effects());
    if trigger_update_quit {
        quit_guard.pending_update_install = true;
        quit_guard.pending_update_nonce = update_prepared_nonce;
        let _ = proxy.send_event(HostEvent::RequestMainQuit);
    }
    let title = response.remove("composeTitle");
    let close_id = response.remove("closeCompose").and_then(|id| id.as_u64());
    if let Some(update) = response.remove("translateUpdate") {
        let child_target = update["id"]
            .as_u64()
            .and_then(|id| translate_windows.get(&id));
        if let Some(child) = child_target {
            if let Ok(arg) = js_json_arg(&update["snapshot"]) {
                let _ = child
                    .webview
                    .evaluate_script(&format!("window.__morrowFixtureTranslateUpdate({arg});"));
            }
        }
    }
    let is_fixture = matches!(&*backend, Backend::Fixture(_));
    let translate_event = response.remove("mailTranslateEvent").filter(|_| is_fixture);
    let draft_event = response.remove("aiDraftWriteEvent").filter(|_| is_fixture);
    let update_prepare = response
        .remove("updatePrepareForInstall")
        .filter(|_| is_fixture);
    let update_resume = response.remove("updateResume").filter(|_| is_fixture);
    let update_state = response.remove("updateState").filter(|_| is_fixture);
    let sync_status = response.remove("syncStatus").filter(|_| is_fixture);
    let delivered_events = response.remove("events");
    if channel == "reader:arrangePair" {
        let arranged_ok = match &*backend {
            Backend::Live(live) if live.take_arrange_reader_pair_request() => {
                arrange_windows_side_by_side(
                    target,
                    backend,
                    window,
                    shell_lifecycle.is_shell_closed(),
                    reader.as_ref(),
                    receipt.as_ref(),
                )
            }
            _ => false,
        };
        if !arranged_ok && reply["value"]["ok"] == true {
            reply["value"] = json!({
                "ok": false,
                "message": "Could not place the reader windows side by side."
            });
        }
    }
    let mut defer_shell_reply = false;
    if matches!(source, Source::Main | Source::Reader(_)) {
        if channel == "mail:openAttachmentExternally" {
            if let Some((action, downgraded)) = resolve_external_open_reply(&mut reply) {
                defer_shell_reply = dispatch_or_record_shell_action(
                    channel,
                    action,
                    downgraded,
                    smoke,
                    fail_next_shell_action,
                    last_shell_action,
                    &mut reply,
                    proxy,
                    source,
                    id,
                );
            }
        } else if channel == "mail:revealSavedAttachment"
            || (channel == "mail:exportLocalMessage" && reveal_token.is_some())
        {
            let locations = if channel == "mail:exportLocalMessage" {
                eml_locations
            } else {
                saved_locations
            };
            if let Some(action) =
                resolve_reveal_saved_reply(&mut reply, locations, reveal_token.as_deref())
            {
                defer_shell_reply = dispatch_or_record_shell_action(
                    channel,
                    action,
                    true,
                    smoke,
                    fail_next_shell_action,
                    last_shell_action,
                    &mut reply,
                    proxy,
                    source,
                    id,
                );
            }
        } else if matches!(
            channel,
            "mail:downloadAttachment" | "mail:exportLocalMessage"
        ) {
            if let Some(data) = reply
                .get("value")
                .filter(|v| v.get("success") == Some(&Value::Bool(true)))
                .and_then(|v| v.get("data"))
                .filter(|d| d.is_object())
            {
                let token = data
                    .get("savedLocation")
                    .and_then(|sl| sl.get("token"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let saved_path = data
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .and_then(|raw| normalize_clean_path(Path::new(raw)));
                if let (Some(tok), Some(path)) = (token, saved_path) {
                    let locations = if channel == "mail:exportLocalMessage" {
                        eml_locations
                    } else {
                        saved_locations
                    };
                    locations.insert(tok.to_owned(), path);
                }
            }
        }
    }
    let reply_view = match source {
        Source::Main => webview,
        Source::Reader(_) => &reader.as_ref().expect("current Reader").webview,
        Source::ReceiptPdf(_) => &receipt.as_ref().expect("current receipt").webview,
        Source::Translate(id) => &translate_windows[&id].webview,
        Source::Compose(id) => {
            let child = compose_windows.get_mut(&id).expect("current Compose");
            if let Some(title) = title.as_ref().and_then(serde_json::Value::as_str) {
                child.window.set_title(title);
            }
            &child.webview
        }
    };
    let reply_id = if defer_shell_reply { None } else { id };
    if reply_id.is_some()
        || sync_status.is_some()
        || translate_event.is_some()
        || draft_event.is_some()
        || update_prepare.is_some()
        || update_resume.is_some()
        || update_state.is_some()
        || delivered_events.is_some()
    {
        let eval_result = build_reply_script(
            reply_id,
            &reply,
            &[
                ("__morrowFixtureSyncStatus", sync_status.as_ref()),
                ("__morrowLiveTranslateEvent", translate_event.as_ref()),
                ("__morrowLiveDraftWriteEvent", draft_event.as_ref()),
                (
                    "__morrowLiveUpdatePrepareForInstall",
                    update_prepare.as_ref(),
                ),
                ("__morrowLiveUpdateResume", update_resume.as_ref()),
                ("__morrowLiveUpdateState", update_state.as_ref()),
                ("__morrowDeliverEvents", delivered_events.as_ref()),
            ],
        )
        .map_err(|error| error.to_string())
        .and_then(|script| {
            reply_view
                .evaluate_script(&script)
                .map_err(|e| e.to_string())
        });
        if let Err(error) = eval_result {
            *result = Err(error);
            *control = ControlFlow::Exit;
        }
    }
    if matches!(&*backend, Backend::Live(_)) {
        let _ = proxy.send_event(HostEvent::FlushEvents);
    }
    if cancel_receipt {
        if active_dialogs.cancel_slot(
            DialogSlot::ReceiptPdf,
            crate::os_dialogs_ffi::cancel_owned_dialog,
        ) {
            *pending_receipt_close = true;
        } else {
            close_receipt(receipt, receipts, backend);
            if !shell_lifecycle.is_shell_closed() {
                window.set_focus();
                let _ = webview.focus();
            } else if shell_lifecycle.should_exit(child_window_counts(
                reader,
                link_notice,
                receipt,
                compose_windows,
                translate_windows,
            )) {
                request_exit_when_dialogs_clear(active_dialogs, pending_main_exit, control);
            }
        }
    }
    if let Some(id) = close_translate {
        drop(translate_windows.remove(&id));
        translate.remove(id);
        recovery_tracker.clear(WindowKey::Translate(id));
    }
    if let Some(id) = close_id {
        drop(compose_windows.remove(&id));
        compose.remove(id);
        recovery_tracker.clear(WindowKey::Compose(id));
        if let Backend::Live(live) = backend {
            live.close_window(WindowKey::Compose(id));
        }
        if shell_lifecycle.should_exit(child_window_counts(
            reader,
            link_notice,
            receipt,
            compose_windows,
            translate_windows,
        )) {
            request_exit_when_dialogs_clear(active_dialogs, pending_main_exit, control);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_live_slow_bridge(
    live: &LiveProfile,
    pool: &SpokePool,
    proxy: &EventLoopProxy<HostEvent>,
    use_persistent_udf: bool,
    source: Source,
    id: Option<u64>,
    channel: &str,
    reveal_token: Option<String>,
    request: &Value,
    shell_save_authorized: bool,
) -> Option<Value> {
    if !LiveProfile::is_slow_request(source.window(), request) {
        return None;
    }
    let reply_proxy = proxy.clone();
    let channel_owned = channel.to_owned();
    let profile_dir = live.directory().to_path_buf();
    if let Err(err) = live.spawn_slow_reply_with_shell_save_auth(
        pool,
        source.key(),
        request.clone(),
        shell_save_authorized,
        move |reply| {
            if use_persistent_udf
                && webview_profile::is_account_cache_clear_channel(&channel_owned, &reply)
            {
                if let Err(err) = webview_profile::mark_udf_clear_pending(&profile_dir) {
                    eprintln!("Failed to mark persistent WebView2 profile for clear: {err}");
                }
            }
            let _ = reply_proxy.send_event(HostEvent::BridgeAsyncReply {
                source,
                id,
                channel: channel_owned,
                reveal_token,
                reply,
            });
        },
    ) {
        Some(json!({ "error": err }))
    } else {
        Some(Value::Null)
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_standard_backend(
    backend: &mut Backend,
    origin: Option<Origin>,
    source: Source,
    id: Option<u64>,
    channel: &str,
    request: &Value,
    raw_body: Option<&str>,
    reveal_token: Option<String>,
    spoke_pool: &SpokePool,
    proxy: &EventLoopProxy<HostEvent>,
    use_persistent_udf: bool,
    deferred: &mut bool,
    shell_save_authorized: bool,
) -> Value {
    match backend {
        Backend::Fixture(desktop) => {
            let body_owned;
            let body_str = match raw_body {
                Some(raw) => raw,
                None => {
                    body_owned = request.to_string();
                    &body_owned
                }
            };
            match origin {
                Some(Origin::Main) => desktop.reply(body_str),
                Some(Origin::Reader) => desktop.reply_reader(body_str),
                Some(Origin::Compose(_)) => desktop.reply_compose(body_str),
                None => reply_translate_boot(desktop, request),
            }
        }
        Backend::Live(live) => {
            if let Some(status) = spawn_live_slow_bridge(
                live,
                spoke_pool,
                proxy,
                use_persistent_udf,
                source,
                id,
                channel,
                reveal_token,
                request,
                shell_save_authorized,
            ) {
                if status.is_null() {
                    *deferred = true;
                }
                status
            } else {
                live.reply_for_key_with_shell_save_auth(
                    source.key(),
                    request,
                    shell_save_authorized,
                )
            }
        }
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: morrow-desktop-windows [RESOURCE_ROOT] [--smoke | --receipt-pdf-fixture | --dev-profile DIRECTORY | --isolated-mail-profile DIRECTORY | --live-profile DIRECTORY [--smoke] | --default-live-smoke | --live-smoke | --writer-snapshot [--smoke]], or morrow-desktop-windows --startup-upgrade-fixture DIRECTORY [--smoke]";
    let executable = env::current_exe()?;
    let mut message_link_args = Vec::new();
    let mut filtered_args = Vec::new();
    for arg in env::args_os().skip(1) {
        let lossy = arg.to_string_lossy();
        if lossy.to_ascii_lowercase().starts_with("morrow-message:") {
            message_link_args.push(lossy.into_owned());
        } else {
            filtered_args.push(arg);
        }
    }
    let mut args = filtered_args.into_iter().peekable();
    let explicit_root = if args.peek().is_some_and(|arg| {
        arg != "--smoke"
            && arg != "--dev-profile"
            && arg != ISOLATED_MAIL_FLAG
            && arg != LIVE_PROFILE
            && arg != DEFAULT_LIVE_SMOKE
            && arg != LIVE_SMOKE_FLAG
            && arg != WRITER_SNAPSHOT_FLAG
            && arg != STARTUP_UPGRADE
            && arg != RECEIPT_FIXTURE
    }) {
        args.next().map(PathBuf::from)
    } else {
        None
    };
    let packaged = explicit_root.is_none();
    let receipt_fixture = args.next_if(|arg| arg == RECEIPT_FIXTURE).is_some();
    let live_arg = args.next_if(|arg| arg == LIVE_PROFILE).is_some();
    let default_live_smoke = !live_arg
        && !receipt_fixture
        && args
            .next_if(|arg| arg == DEFAULT_LIVE_SMOKE || arg == LIVE_SMOKE_FLAG)
            .is_some();
    if default_live_smoke && args.next().is_some() {
        return Err(USAGE.into());
    }
    let default_live =
        !live_arg && !default_live_smoke && !receipt_fixture && args.peek().is_none();
    let (live_dir, live_smoke_flag) = if live_arg {
        let dir = PathBuf::from(args.next().ok_or(USAGE)?);
        let smoke = match args.next().as_deref() {
            None => false,
            Some(flag) if flag == "--smoke" && args.next().is_none() => true,
            _ => return Err(USAGE.into()),
        };
        (Some(dir), smoke)
    } else {
        (None, false)
    };
    let upgrade = if !live_arg
        && !default_live_smoke
        && !default_live
        && args.next_if(|arg| arg == STARTUP_UPGRADE).is_some()
    {
        Some(PathBuf::from(args.next().ok_or(USAGE)?))
    } else {
        None
    };
    let (mode, smoke, writer) = if let Some(dir) = live_dir.as_ref() {
        if receipt_fixture || upgrade.is_some() || !dir.is_absolute() {
            return Err(USAGE.into());
        }
        (LaunchMode::Default, live_smoke_flag, false)
    } else if default_live || default_live_smoke {
        (LaunchMode::Default, default_live_smoke, false)
    } else {
        let mode = LaunchMode::parse(args).ok_or(USAGE)?;
        if receipt_fixture && (upgrade.is_some() || !matches!(mode, LaunchMode::Default)) {
            return Err(USAGE.into());
        }
        if upgrade.is_some()
            && (!packaged
                || matches!(
                    mode,
                    LaunchMode::DevProfile(_)
                        | LaunchMode::IsolatedMail(_)
                        | LaunchMode::WriterSnapshot { .. }
                ))
        {
            return Err(USAGE.into());
        }
        let writer = matches!(mode, LaunchMode::WriterSnapshot { .. });
        if writer && packaged {
            return Err(USAGE.into());
        }
        let smoke = matches!(
            mode,
            LaunchMode::Smoke | LaunchMode::WriterSnapshot { smoke: true }
        );
        (mode, smoke, writer)
    };
    let receipt_smoke = smoke && !writer && upgrade.is_none();
    let root = explicit_root.unwrap_or_else(|| executable.with_file_name("app"));
    let root = root.canonicalize().map_err(|error| {
        format!("Cannot open resource root {}: {error}. Stage the development package or supply RESOURCE_ROOT.", root.display())
    })?;
    for asset in ["renderer/index.html", "renderer/features-catalog.js"] {
        let path = root.join(asset);
        if !path.is_file() {
            return Err(format!("Missing renderer asset {}. Generate the features catalog before staging the development package.", path.display()).into());
        }
    }
    if packaged {
        for directory in ["shared", "resources"] {
            let path = root.join(directory);
            if !path.is_dir() {
                return Err(
                    format!("Missing development package directory {}", path.display()).into(),
                );
            }
        }
    }
    let templates = executable.with_file_name("morrow-template-list.exe");
    let local_folders = executable.with_file_name("morrow-local-folder-list.exe");
    let mut backend = if let Some(dir) = live_dir {
        Backend::Live(Box::new(open_sandboxed_live_profile(dir, live_smoke_flag)?))
    } else if default_live || default_live_smoke {
        let dir = crate::live::resolve_default_profile_dir()?;
        Backend::Live(Box::new(LiveProfile::new_default(dir, default_live_smoke)?))
    } else {
        for (helper, required) in [(&templates, true), (&local_folders, packaged)] {
            if required && !helper.is_file() {
                return Err(format!(
                    "Missing helper {}. Place it beside the launcher.",
                    helper.display()
                )
                .into());
            }
        }
        let desktop = Desktop::new(templates, &root, mode)?;
        if writer {
            println!("Synthetic writer snapshot ready");
        }
        if let Some(directory) = upgrade {
            upgrade_fixture(&executable, &directory, smoke)?;
        }
        Backend::Fixture(desktop)
    };
    let live_mode = matches!(backend, Backend::Live(_));
    let live_smoke = smoke && live_mode;
    let mut event_loop = EventLoopBuilder::<HostEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let mut instance_guard: Option<SingleInstanceGuard> = None;
    if let Backend::Live(live) = &mut backend {
        if !live_smoke && !live.is_sandboxed_effects() {
            match reconcile_windows_install_recovery(live.directory(), &app_version()) {
                Ok(Some(msg)) => eprintln!("{msg}"),
                Ok(None) => {}
                Err(err) => eprintln!("Windows update recovery check warning: {err}"),
            }
            live.set_clipboard_sink(Box::new(WindowsClipboardSink));
            live.set_external_url_sink(Box::new(windows_external_url_sink(proxy.clone())));
            live.set_notification_sink(Box::new(WindowsNotificationSink));
            if packaged {
                live.set_protocol_registrar(Box::new(WindowsProtocolRegistrar::new(
                    executable.clone(),
                )));
            }
        }
        let si_proxy = proxy.clone();
        match acquire_or_handoff(live.directory(), &message_link_args, move |args| {
            let _ = si_proxy.send_event(HostEvent::SecondInstance(args));
        })? {
            AcquireOutcome::Primary(guard) => {
                instance_guard = Some(guard);
            }
            AcquireOutcome::SecondaryForwarded => {
                return Ok(());
            }
        }
    }
    let instance_port = instance_guard.as_ref().map(SingleInstanceGuard::port);
    let displays = monitor_displays(&event_loop);
    let main_title = if live_mode {
        "Morrow Mail"
    } else {
        "Morrow Mail — native fixture"
    };
    let build_main_window = |target: &EventLoopWindowTarget<HostEvent>,
                             backend: &Backend|
     -> Result<Window, Box<dyn std::error::Error>> {
        let (main_builder, bounds_w, bounds_h) = apply_placement(
            WindowBuilder::new().with_title(main_title),
            backend,
            WindowKind::Main,
            1160.0,
            760.0,
            &displays,
        );
        let minimum = shell_minimum_size(
            &morrow_desktop_runtime::windows::Frame {
                x: None,
                y: None,
                width: bounds_w,
                height: bounds_h,
            },
            Platform::Win32,
        );
        Ok(main_builder
            .with_min_inner_size(LogicalSize::new(
                minimum["minWidth"].as_f64().expect("minimum width"),
                minimum["minHeight"].as_f64().expect("minimum height"),
            ))
            .build(target)?)
    };
    let writer_script;
    let smoke_script = if live_smoke {
        format!("async function runTemplatesSmoke() {{\n{LIVE_SMOKE}\n}}")
    } else if smoke && writer {
        writer_script = std::fs::read_to_string(root.join("rust/desktop-fixture/writer-smoke.js"))?;
        format!("async function runTemplatesSmoke() {{\n{writer_script}\n}}")
    } else if receipt_smoke {
        format!("async function runTemplatesSmoke() {{\nif (location.href === mainEntry) {{\n{RECEIPT_SMOKE}\n}}\n{SMOKE}\n}}")
    } else if smoke {
        format!("async function runTemplatesSmoke() {{\n{SMOKE}\n}}")
    } else {
        String::new()
    };
    let preload = format!("(() => {{\n{EVENTS}\n{smoke_script}\n{PRELOAD}\n}})();");
    let sandboxed_effects = matches!(&backend, Backend::Live(live) if live.is_sandboxed_effects());
    let use_persistent_udf =
        webview_profile::should_use_persistent_udf(live_mode, live_smoke, sandboxed_effects);
    let initial_profile = webview_profile::select_main_profile(
        match &backend {
            Backend::Live(live) => Some(live.directory()),
            Backend::Fixture(_) => None,
        },
        live_mode,
        live_smoke,
        sandboxed_effects,
    )?;
    if !use_persistent_udf {
        println!(
            "WebView2 fixture profile: {}",
            initial_profile.path().display()
        );
    }
    let (profile_storage, (window, mut context, webview)) =
        webview_profile::open_main_with_fallback(initial_profile, |udf_path, _persistent| {
            let window = build_main_window(&event_loop, &backend)?;
            let mut context = WebContext::new(Some(udf_path.to_path_buf()));
            let webview = build_webview(
                &mut context,
                &window,
                root.clone(),
                &preload,
                proxy.clone(),
                Source::Main,
            )?;
            Ok::<_, Box<dyn std::error::Error>>((window, context, webview))
        })?;
    let mut render_context = LazyReceiptRenderContext::default();
    if let Backend::Live(live) = &backend {
        let flush_proxy = proxy.clone();
        live.set_event_wake(move || {
            let _ = flush_proxy.send_event(HostEvent::FlushEvents);
        });
    }
    let mut spoke_pool = SpokePool::new(MAX_SPOKE_WORKERS);
    let mut reader: Option<Reader> = None;
    let mut link_notice: Option<LinkNoticeWindow> = None;
    let mut compose = ComposeWindows::default();
    let mut compose_windows = HashMap::<u64, ComposeWindow>::new();
    let mut translate = TranslateWindows::default();
    let mut translate_windows = HashMap::<u64, TranslateWindow>::new();
    let mut receipts = ReceiptWindows::default();
    let mut receipt = None;
    let mut receipt_render: Option<ReceiptRenderWindow> = None;
    let mut render_generation = 0u64;
    let open_receipt_render = |render_context: &mut LazyReceiptRenderContext,
                               target: &EventLoopWindowTarget<HostEvent>,
                               render_generation: &mut u64,
                               html: &str,
                               for_pdf_export: bool|
     -> Result<ReceiptRenderWindow, Box<dyn std::error::Error>> {
        *render_generation = render_generation
            .checked_add(1)
            .ok_or("Receipt render overflow")?;
        let gen = *render_generation;
        let render_web_context = render_context.get_or_init()?;
        let render_window = WindowBuilder::new()
            .with_owner_window(window.hwnd())
            .with_visible(false)
            .with_title("Receipt render")
            .with_inner_size(LogicalSize::new(794, 1123))
            .build(target)?;
        let render_webview = build_receipt_render_webview(
            render_web_context,
            &render_window,
            html,
            proxy.clone(),
            gen,
        )?;
        Ok(ReceiptRenderWindow {
            generation: gen,
            webview: render_webview,
            _window: render_window,
            for_pdf_export,
            loaded: false,
            raw_probe: None,
            probe_error: None,
            saw_executed_title: false,
        })
    };
    let open_receipt = |context: &mut WebContext,
                        target: &EventLoopWindowTarget<HostEvent>,
                        receipts: &mut ReceiptWindows,
                        backend: &mut Backend,
                        pdf_bytes: Option<Vec<u8>>|
     -> Result<ReceiptWindow, Box<dyn std::error::Error>> {
        let byte_len = pdf_bytes.as_ref().map_or_else(sample_pdf_len, Vec::len);
        let is_live_pdf = pdf_bytes.is_some();
        if let Backend::Live(live) = backend {
            let started = live.start_receipt_preview(byte_len);
            if let Some(err) = started["error"].as_str() {
                return Err(err.into());
            }
        }
        let generation = match pdf_bytes {
            Some(bytes) => receipts.start_with_bytes(bytes),
            None => receipts.start(),
        }
        .ok_or("A receipt PDF preview is already open")?;
        let title = if is_live_pdf {
            "Save message as PDF — Morrow Mail"
        } else {
            "Message PDF preview — synthetic fixture"
        };
        let opened = (|| {
            let child_window = WindowBuilder::new()
                .with_owner_window(window.hwnd())
                .with_title(title)
                .with_inner_size(LogicalSize::new(840, 680))
                .build(target)?;
            let child_webview = build_webview(
                context,
                &child_window,
                root.clone(),
                &preload,
                proxy.clone(),
                Source::ReceiptPdf(generation),
            )?;
            child_window.set_focus();
            Ok(ReceiptWindow {
                generation,
                webview: child_webview,
                window: child_window,
            })
        })();
        if opened.is_err() {
            receipts.cancel(generation);
            if let Backend::Live(live) = backend {
                live.cancel_receipt_preview();
                live.close_window(WindowKey::ReceiptPdf(generation));
            }
        }
        opened
    };
    if receipt_fixture {
        receipt = Some(open_receipt(
            &mut context,
            &event_loop,
            &mut receipts,
            &mut backend,
            None,
        )?);
    }
    let mut shell_lifecycle = ShellLifecycle::default();
    let mut recovery_tracker = WebViewRecoveryTracker::default();
    let mut pending_recoveries: Vec<(Instant, Source, u8)> = Vec::new();
    let mut quit_guard = QuitGuard::default();
    let mut saved_locations = SavedLocationLru::default();
    let mut eml_locations = SavedLocationLru::default();
    let mut active_dialogs = ActiveDialogTracker::default();
    let mut dialog_seq: u64 = 0;
    let mut pending_main_close = false;
    let mut pending_main_exit = false;
    let mut pending_reader_close = false;
    let mut pending_receipt_close = false;
    let mut pending_second_instance: Option<Vec<String>> = None;
    let mut pending_reader_open: Option<(Source, Option<u64>, BridgeRequest)> = None;
    let mut smoke_native_panel_queue = VecDeque::<Value>::new();
    let mut smoke_confirm_queue = VecDeque::<bool>::new();
    let mut fail_next_shell_action = false;
    let mut last_shell_action: Option<Value> = None;
    let smoke_scratch = if live_smoke {
        Some(
            tempfile::Builder::new()
                .prefix("morrow-win-smoke-")
                .tempdir()?,
        )
    } else {
        None
    };
    let mut generation = 0;
    let mut smoke_readers_closed = 0;
    let close_reader = |reader: &mut Option<Reader>,
                        backend: &mut Backend,
                        active_dialogs: &ActiveDialogTracker,
                        focus_main: bool|
     -> bool {
        if !close_reader_window(reader, backend, active_dialogs) {
            return false;
        }
        match backend {
            Backend::Fixture(desktop) => desktop.close_reader(),
            Backend::Live(live) => live.close_reader(None),
        }
        if focus_main {
            window.set_focus();
            let _ = webview.focus();
        }
        true
    };
    println!("WebView2 Runtime: {}", wry::webview_version()?);
    if live_mode && !live_smoke && extract_message_link_args(&message_link_args).is_some() {
        let _ = proxy.send_event(HostEvent::SecondInstance(message_link_args.clone()));
    }
    let deadline =
        smoke.then(|| Instant::now() + Duration::from_secs(if receipt_smoke { 45 } else { 30 }));
    let mut result: Result<String, String> =
        Err("WebView2 window closed before smoke completed".to_owned());
    let exit_code = event_loop.run_return(|event, target, control| {
        let now = Instant::now();
        let dialog_cancel_wait = active_dialogs
            .has_pending_cancellations()
            .then(|| now + Duration::from_millis(50));
        let recovery_wait = pending_recoveries.iter().map(|(at, _, _)| *at).min();
        let next_wait = [
            deadline,
            quit_guard.prompt_deadline,
            dialog_cancel_wait,
            recovery_wait,
        ]
        .into_iter()
        .flatten()
        .min();
        *control = next_wait.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        if !pending_recoveries.is_empty() {
            let mut due = Vec::new();
            pending_recoveries.retain(|entry| {
                if now >= entry.0 {
                    due.push((entry.1, entry.2));
                    false
                } else {
                    true
                }
            });
            for (rec_source, attempt) in due {
                recovery_tracker.finish_recovery(rec_source.key());
                let target_view: Option<(&WebView, &str)> = match rec_source {
                    Source::Main if !shell_lifecycle.is_shell_closed() => Some((&webview, ENTRY)),
                    Source::Reader(gen_id) => reader
                        .as_ref()
                        .filter(|r| r.generation == gen_id)
                        .map(|r| (&r.webview, READER_ENTRY)),
                    Source::Compose(id) => compose_windows
                        .get(&id)
                        .map(|c| (&c.webview, COMPOSE_ENTRY)),
                    Source::Translate(id) => translate_windows
                        .get(&id)
                        .map(|t| (&t.webview, TRANSLATE_ENTRY)),
                    _ => None,
                };
                if let Some((view, entry_url)) = target_view {
                    eprintln!(
                        "WebView2 process recovered in-place (attempt {attempt}/{})",
                        crate::webview_policy::MAX_WEBVIEW_RECOVERY_ATTEMPTS
                    );
                    if view.reload().is_err() {
                        let _ = view.load_url(&entry_url.replacen("https://morrow.", "morrow://", 1));
                    }
                }
            }
        }
        if active_dialogs.has_pending_cancellations() {
            active_dialogs.retry_cancellations(crate::os_dialogs_ffi::cancel_owned_dialog);
        }
        if deadline.is_some_and(|time| now >= time) {
            result = Err("WebView2 smoke timed out".into());
            *control = ControlFlow::Exit;
            return;
        }
        if quit_guard.prompt_deadline.is_some_and(|time| now >= time) {
            quit_guard.prompt_deadline = None;
            let dismissed_nonce = quit_guard.handshake.as_mut().and_then(|hs| {
                let n = hs.nonce().to_owned();
                hs.on_timeout().map(|_| n)
            });
            if let Some(nonce) = dismissed_nonce {
                quit_guard.handshake = None;
                cancel_pending_update_and_resume(
                    &webview,
                    &backend,
                    &mut quit_guard,
                    shell_lifecycle.is_shell_closed(),
                );
                if !shell_lifecycle.is_shell_closed() {
                    deliver_quit_prompt_event(
                        &webview,
                        "app:dismissQuitScheduled",
                        &json!({ "nonce": nonce }),
                    );
                }
            }
        }
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } if window_id == window.id() => {
                try_close_main_window(
                    &window,
                    &webview,
                    &mut backend,
                    &mut quit_guard,
                    smoke,
                    &mut receipt_render,
                    &mut reader,
                    &mut link_notice,
                    &mut receipt,
                    &mut receipts,
                    &mut compose_windows,
                    &mut translate,
                    &mut translate_windows,
                    &mut shell_lifecycle,
                    &mut active_dialogs,
                    &mut pending_main_close,
                    &mut pending_main_exit,
                    &mut pending_reader_close,
                    &mut pending_reader_open,
                    control,
                );
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } if reader.as_ref().is_some_and(|child| child.window.id() == window_id) => {
                if active_dialogs.cancel_slot(
                    DialogSlot::Reader,
                    crate::os_dialogs_ffi::cancel_owned_dialog,
                ) {
                    pending_reader_close = true;
                } else {
                    let closing_gen = reader.as_ref().map(|child| child.generation);
                    if close_reader(
                        &mut reader,
                        &mut backend,
                        &active_dialogs,
                        !shell_lifecycle.is_shell_closed(),
                    ) {
                        if let Some(gen_id) = closing_gen {
                            recovery_tracker.clear(WindowKey::Reader(gen_id));
                        }
                    }
                    if shell_lifecycle.should_exit(child_window_counts(
                        &reader,
                        &link_notice,
                        &receipt,
                        &compose_windows,
                        &translate_windows,
                    )) {
                        request_exit_when_dialogs_clear(
                            &mut active_dialogs,
                            &mut pending_main_exit,
                            control,
                        );
                    }
                }
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, window_id, .. } => {
                if link_notice.as_ref().is_some_and(|n| n.window.id() == window_id) {
                    drop(link_notice.take());
                    if shell_lifecycle.should_exit(child_window_counts(
                        &reader,
                        &link_notice,
                        &receipt,
                        &compose_windows,
                        &translate_windows,
                    )) {
                        request_exit_when_dialogs_clear(
                            &mut active_dialogs,
                            &mut pending_main_exit,
                            control,
                        );
                    }
                    return;
                }
                if receipt.as_ref().is_some_and(|child| child.window.id() == window_id) {
                    if active_dialogs.cancel_slot(
                        DialogSlot::ReceiptPdf,
                        crate::os_dialogs_ffi::cancel_owned_dialog,
                    ) {
                        pending_receipt_close = true;
                    } else {
                        close_receipt(&mut receipt, &mut receipts, &mut backend);
                        if !shell_lifecycle.is_shell_closed() {
                            window.set_focus();
                            let _ = webview.focus();
                        } else if shell_lifecycle.should_exit(child_window_counts(
                            &reader,
                            &link_notice,
                            &receipt,
                            &compose_windows,
                            &translate_windows,
                        )) {
                            request_exit_when_dialogs_clear(
                                &mut active_dialogs,
                                &mut pending_main_exit,
                                control,
                            );
                        }
                    }
                    return;
                }
                let translate_id = translate_windows.iter()
                    .find(|(_, child)| child.window.id() == window_id)
                    .map(|(&id, _)| id);
                if let Some(id) = translate_id {
                    drop(translate_windows.remove(&id));
                    translate.remove(id);
                    recovery_tracker.clear(WindowKey::Translate(id));
                    if let Backend::Live(live) = &mut backend {
                        live.close_window(WindowKey::Translate(id));
                    }
                    if shell_lifecycle.should_exit(child_window_counts(
                        &reader,
                        &link_notice,
                        &receipt,
                        &compose_windows,
                        &translate_windows,
                    )) {
                        request_exit_when_dialogs_clear(
                            &mut active_dialogs,
                            &mut pending_main_exit,
                            control,
                        );
                    }
                    return;
                }
                if let Some(child) = compose_windows.values_mut().find(|child| child.window.id() == window_id) {
                    if let Err(error) = child.request_close() {
                        eprintln!("Unable to request fixture Compose close: {error}");
                    }
                }
            }
            Event::UserEvent(HostEvent::RequestMainQuit) => {
                try_close_main_window(
                    &window,
                    &webview,
                    &mut backend,
                    &mut quit_guard,
                    smoke,
                    &mut receipt_render,
                    &mut reader,
                    &mut link_notice,
                    &mut receipt,
                    &mut receipts,
                    &mut compose_windows,
                    &mut translate,
                    &mut translate_windows,
                    &mut shell_lifecycle,
                    &mut active_dialogs,
                    &mut pending_main_close,
                    &mut pending_main_exit,
                    &mut pending_reader_close,
                    &mut pending_reader_open,
                    control,
                );
            }
            Event::UserEvent(HostEvent::SecondInstance(args)) => {
                let link_arg = extract_message_link_args(&args);
                if link_arg.is_some()
                    && active_dialogs.cancel_slot(
                        DialogSlot::Reader,
                        crate::os_dialogs_ffi::cancel_owned_dialog,
                    )
                {
                    pending_second_instance = Some(args);
                    return;
                }
                match shell_lifecycle.handle_second_instance(link_arg.is_some()) {
                    SecondInstanceAction::OpenMessageLink => {
                        let link_opt = link_arg.expect("message link argument");
                        if !close_reader(
                            &mut reader,
                            &mut backend,
                            &active_dialogs,
                            !shell_lifecycle.is_shell_closed(),
                        ) {
                            pending_second_instance = Some(args);
                            let _ = active_dialogs.cancel_slot(
                                DialogSlot::Reader,
                                crate::os_dialogs_ffi::cancel_owned_dialog,
                            );
                            return;
                        }
                        let open_res = match &mut backend {
                            Backend::Live(live) => Some(live.open_local_message_link(link_opt.as_deref())),
                            Backend::Fixture(_) => None,
                        };
                        match open_res {
                            Some(Ok(seed)) => match open_reader_window(
                                &mut context,
                                target,
                                &mut generation,
                                &mut backend,
                                &window,
                                &root,
                                &preload,
                                &proxy,
                            ) {
                                Ok(mut child) => {
                                    let (acct, email) = extract_reader_target_ids(Some(&seed));
                                    child.account_id = acct;
                                    child.email_id = email;
                                    reader = Some(child);
                                }
                                Err(_) => {
                                    if let Backend::Live(live) = &mut backend {
                                        live.close_reader(Some(generation));
                                    }
                                    if !live_smoke {
                                        link_notice = open_link_notice_window(
                                            &mut context,
                                            target,
                                            LOCAL_LINK_UNAVAILABLE,
                                        );
                                    }
                                }
                            },
                            Some(Err(notice)) => {
                                if !live_smoke {
                                    link_notice =
                                        open_link_notice_window(&mut context, target, notice);
                                }
                            }
                            None => {}
                        }
                        if shell_lifecycle.should_exit(child_window_counts(
                            &reader,
                            &link_notice,
                            &receipt,
                            &compose_windows,
                            &translate_windows,
                        )) {
                            request_exit_when_dialogs_clear(
                                &mut active_dialogs,
                                &mut pending_main_exit,
                                control,
                            );
                        }
                    }
                    SecondInstanceAction::ShowMainWindow => {
                        pending_main_close = false;
                        pending_main_exit = false;
                        active_dialogs.reclaim_finished(DialogSlot::Main);
                        window.set_visible(true);
                        window.set_minimized(false);
                        window.set_focus();
                        let _ = webview.focus();
                    }
                }
            }
            Event::UserEvent(HostEvent::NotificationClicked(notification_id)) => {
                if let Backend::Live(live) = &mut backend {
                    if !shell_lifecycle.is_shell_closed() {
                        pending_main_close = false;
                        pending_main_exit = false;
                        active_dialogs.reclaim_finished(DialogSlot::Main);
                        window.set_visible(true);
                        window.set_minimized(false);
                        window.set_focus();
                        let _ = webview.focus();
                    }
                    if live.activate_notification(&notification_id) {
                        let _ = proxy.send_event(HostEvent::FlushEvents);
                    }
                }
            }
            Event::UserEvent(HostEvent::ComposeLoad(id, event)) => {
                if let Some(child) = compose_windows.get_mut(&id) {
                    child.ready = matches!(event, PageLoadEvent::Finished);
                    if child.ready && child.close_requested {
                        if let Err(error) = child.request_close() {
                            eprintln!("Unable to request fixture Compose close: {error}");
                        }
                    }
                }
            }
            Event::UserEvent(HostEvent::ReaderTitle(generation, title)) => {
                if let Some(child) = reader.as_ref().filter(|child| child.generation == generation) {
                    child.window.set_title(&title);
                }
            }
            Event::UserEvent(HostEvent::ReceiptRenderLoaded(gen)) => {
                if let Some(render) = receipt_render.as_mut().filter(|r| r.generation == gen) {
                    if render.for_pdf_export {
                        let pdf_proxy = proxy.clone();
                        crate::os_dialogs_ffi::print_webview_to_pdf_bytes(
                            &render.webview,
                            Box::new(move |outcome| {
                                let _ = pdf_proxy
                                    .send_event(HostEvent::ReceiptPdfCaptured(gen, outcome));
                            }),
                        );
                    } else {
                        let probe_guard = ReceiptProbeGuard::new(proxy.clone(), gen);
                        if let Err(error) = render
                            .webview
                            .evaluate_script_with_callback("document.title", move |raw| {
                                probe_guard.complete(raw);
                            })
                        {
                            render.probe_error = Some(error.to_string());
                            render.loaded = true;
                        }
                    }
                }
            }
            Event::UserEvent(HostEvent::ReaderSavePdfMenu(gen_id)) => {
                let target_ids = reader
                    .as_ref()
                    .filter(|r| r.generation == gen_id)
                    .map(|r| (r.account_id.clone(), r.email_id.clone()));
                if target_ids.is_none() || receipt.is_some() || receipt_render.is_some() {
                    return;
                }
                match (&mut backend, target_ids.unwrap()) {
                    (Backend::Live(live), (Some(acct), Some(email))) => {
                        let mut prepared = live.prepare_receipt_pdf(&acct, &email, "html");
                        if prepared["value"]["html"]
                            .as_str()
                            .is_none_or(str::is_empty)
                        {
                            prepared = live.prepare_receipt_pdf(&acct, &email, "plain");
                        }
                        if let Some(html) = prepared["value"]["html"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                        {
                            match open_receipt_render(
                                &mut render_context,
                                target,
                                &mut render_generation,
                                html,
                                true,
                            ) {
                                Ok(render) => receipt_render = Some(render),
                                Err(err) => {
                                    eprintln!("Could not prepare receipt PDF render: {err}");
                                }
                            }
                        }
                    }
                    (Backend::Live(_), _) => {
                        // Live mode without valid target IDs fails silently; never fall back to synthetic fixture PDF.
                    }
                    (Backend::Fixture(_), _) => {
                        if let Ok(child) = open_receipt(
                            &mut context,
                            target,
                            &mut receipts,
                            &mut backend,
                            None,
                        ) {
                            receipt = Some(child);
                        }
                    }
                }
            }
            Event::UserEvent(HostEvent::ReceiptPdfCaptured(gen, outcome)) => {
                if receipt_render.as_ref().is_some_and(|r| r.generation == gen) {
                    drop(receipt_render.take());
                } else {
                    return;
                }
                if reader.is_none() || receipt.is_some() || shell_lifecycle.is_shell_closed() {
                    return;
                }
                match outcome {
                    Ok(pdf_bytes) => {
                        match open_receipt(
                            &mut context,
                            target,
                            &mut receipts,
                            &mut backend,
                            Some(pdf_bytes),
                        ) {
                            Ok(child) => receipt = Some(child),
                            Err(err) => eprintln!("Could not open receipt PDF preview: {err}"),
                        }
                    }
                    Err(err) => eprintln!("Could not capture receipt PDF: {err}"),
                }
            }
            Event::UserEvent(HostEvent::ReceiptPdfSaved {
                token,
                generation: gen_id,
                id,
                mut reply,
                mut saved,
            }) => {
                let was_cancelled = active_dialogs
                    .complete(DialogSlot::ReceiptPdf, token)
                    .is_some_and(|entry| entry.cancel_requested.load(Ordering::Acquire));
                if was_cancelled {
                    reply = json!({ "value": {} });
                    saved = false;
                }
                if let Some(child) = receipt.as_ref().filter(|c| c.generation == gen_id) {
                    if let Some(req_id) = id {
                        reply_bridge(&child.webview, req_id, &reply);
                    }
                }
                if (saved || pending_receipt_close)
                    && !active_dialogs.is_slot_occupied(DialogSlot::ReceiptPdf)
                {
                    pending_receipt_close = false;
                    close_receipt(&mut receipt, &mut receipts, &mut backend);
                    if !shell_lifecycle.is_shell_closed() {
                        window.set_focus();
                        let _ = webview.focus();
                    } else if shell_lifecycle.should_exit(child_window_counts(
                        &reader,
                        &link_notice,
                        &receipt,
                        &compose_windows,
                        &translate_windows,
                    )) {
                        request_exit_when_dialogs_clear(
                            &mut active_dialogs,
                            &mut pending_main_exit,
                            control,
                        );
                    }
                }
                if pending_main_close && !active_dialogs.any_active() {
                    try_close_main_window(
                        &window,
                        &webview,
                        &mut backend,
                        &mut quit_guard,
                        smoke,
                        &mut receipt_render,
                        &mut reader,
                        &mut link_notice,
                        &mut receipt,
                        &mut receipts,
                        &mut compose_windows,
                        &mut translate,
                        &mut translate_windows,
                        &mut shell_lifecycle,
                        &mut active_dialogs,
                        &mut pending_main_close,
                        &mut pending_main_exit,
                        &mut pending_reader_close,
                        &mut pending_reader_open,
                        control,
                    );
                }
                if pending_main_exit && !active_dialogs.any_active() {
                    *control = ControlFlow::Exit;
                }
            }
            Event::UserEvent(HostEvent::CloseSecondaryWindow(close_source)) => match close_source {
                Source::Reader(gen_id)
                    if reader.as_ref().is_some_and(|child| child.generation == gen_id) =>
                {
                    if active_dialogs.cancel_slot(
                        DialogSlot::Reader,
                        crate::os_dialogs_ffi::cancel_owned_dialog,
                    ) {
                        pending_reader_close = true;
                    } else {
                        close_reader(
                            &mut reader,
                            &mut backend,
                            &active_dialogs,
                            !shell_lifecycle.is_shell_closed(),
                        );
                        recovery_tracker.clear(WindowKey::Reader(gen_id));
                        if shell_lifecycle.should_exit(child_window_counts(
                            &reader,
                            &link_notice,
                            &receipt,
                            &compose_windows,
                            &translate_windows,
                        )) {
                            request_exit_when_dialogs_clear(
                                &mut active_dialogs,
                                &mut pending_main_exit,
                                control,
                            );
                        }
                    }
                }
                Source::Translate(id) if translate_windows.contains_key(&id) => {
                    drop(translate_windows.remove(&id));
                    translate.remove(id);
                    recovery_tracker.clear(WindowKey::Translate(id));
                    if let Backend::Live(live) = &mut backend {
                        live.close_window(WindowKey::Translate(id));
                    }
                    if shell_lifecycle.should_exit(child_window_counts(
                        &reader,
                        &link_notice,
                        &receipt,
                        &compose_windows,
                        &translate_windows,
                    )) {
                        request_exit_when_dialogs_clear(
                            &mut active_dialogs,
                            &mut pending_main_exit,
                            control,
                        );
                    }
                }
                _ => {}
            },
            Event::UserEvent(HostEvent::WebViewProcessFailed {
                source: failed_source,
                kind,
            }) => {
                if smoke {
                    result = Err(format!("WebView2 content process failed (kind={kind})"));
                    *control = ControlFlow::Exit;
                    return;
                }
                if matches!(failed_source, Source::ReceiptPdf(_)) {
                    if active_dialogs.cancel_slot(
                        DialogSlot::ReceiptPdf,
                        crate::os_dialogs_ffi::cancel_owned_dialog,
                    ) {
                        pending_receipt_close = true;
                    } else {
                        close_receipt(&mut receipt, &mut receipts, &mut backend);
                    }
                    return;
                }
                match recovery_tracker.record_failure(failed_source.key(), kind, Instant::now()) {
                    RecoveryDecision::Ignore => {}
                    RecoveryDecision::BrowserProcessExited => {
                        eprintln!(
                            "WebView2 browser process exited (kind={kind}); existing controller is invalidated and cannot reload in-place"
                        );
                    }
                    RecoveryDecision::ReloadAfter { attempt, delay } => {
                        eprintln!(
                            "WebView2 process exited (kind={kind}); scheduling in-place recovery {attempt}/{}",
                            crate::webview_policy::MAX_WEBVIEW_RECOVERY_ATTEMPTS
                        );
                        pending_recoveries.push((Instant::now() + delay, failed_source, attempt));
                    }
                    RecoveryDecision::Exhausted => {
                        eprintln!(
                            "WebView2 process failed repeatedly (kind={kind}); auto-reload paused to preserve window state"
                        );
                    }
                }
            }
            Event::UserEvent(HostEvent::ReceiptRenderTitle(gen, title)) => {
                if let Some(render) = receipt_render.as_mut().filter(|r| r.generation == gen) {
                    if title == "executed" {
                        render.saw_executed_title = true;
                    }
                }
            }
            Event::UserEvent(HostEvent::ReceiptRenderProbe(gen, raw)) => {
                if let Some(render) = receipt_render.as_mut().filter(|r| r.generation == gen) {
                    render.raw_probe = Some(raw);
                    render.loaded = true;
                }
            }
            Event::UserEvent(HostEvent::ReceiptRenderProbeError(gen, error)) => {
                if let Some(render) = receipt_render.as_mut().filter(|r| r.generation == gen) {
                    render.probe_error.get_or_insert(error);
                    render.loaded = true;
                }
            }
            Event::UserEvent(HostEvent::FlushEvents) => {
                if let Backend::Live(live) = &mut backend {
                    for (key, batch) in live.drain_all_events() {
                        let target_view = match key {
                            WindowKey::Main => (!pending_main_exit).then_some(&webview),
                            WindowKey::Reader(gen_id) => reader
                                .as_ref()
                                .filter(|r| r.generation == gen_id)
                                .map(|r| &r.webview),
                            WindowKey::Compose(id) => compose_windows.get(&id).map(|c| &c.webview),
                            WindowKey::Translate(id) => {
                                translate_windows.get(&id).map(|t| &t.webview)
                            }
                            WindowKey::AiSetup | WindowKey::ReceiptPdf(_) => None,
                        };
                        if let Some(view) = target_view {
                            if let Ok(arg) = js_json_arg(&json!(batch)) {
                                let _ = view.evaluate_script(&format!(
                                    "window.__morrowDeliverEvents({arg});"
                                ));
                            }
                        }
                    }
                }
            }
            Event::UserEvent(HostEvent::BridgeAsyncReply {
                source,
                id,
                channel,
                reveal_token,
                reply,
            }) => {
                let still_open = match source {
                    Source::Main => !pending_main_exit,
                    Source::Reader(gen_id) => {
                        reader.as_ref().is_some_and(|child| child.generation == gen_id)
                    }
                    Source::Compose(cid) => compose_windows.contains_key(&cid),
                    Source::Translate(tid) => translate_windows.contains_key(&tid),
                    Source::ReceiptPdf(rid) => receipts.status(rid).is_some(),
                };
                if !still_open {
                    return;
                }
                finalize_bridge_reply(
                    source,
                    id,
                    &channel,
                    reveal_token,
                    None,
                    reply,
                    None,
                    false,
                    &mut backend,
                    use_persistent_udf,
                    &webview,
                    &window,
                    &mut reader,
                    &link_notice,
                    &mut receipt,
                    &mut receipts,
                    &mut compose,
                    &mut compose_windows,
                    &mut translate,
                    &mut translate_windows,
                    &mut context,
                    target,
                    &root,
                    &preload,
                    &proxy,
                    &mut generation,
                    shell_lifecycle,
                    &mut quit_guard,
                    &mut saved_locations,
                    &mut eml_locations,
                    &mut active_dialogs,
                    &mut pending_receipt_close,
                    &mut pending_main_exit,
                    &mut recovery_tracker,
                    &mut fail_next_shell_action,
                    &mut last_shell_action,
                    smoke,
                    &mut result,
                    control,
                );
            }
            Event::UserEvent(HostEvent::ShellActionCompleted { source, id, reply }) => {
                let reply_view = match source {
                    Source::Main if !pending_main_exit => Some(&webview),
                    Source::Reader(gen_id) => reader
                        .as_ref()
                        .filter(|child| child.generation == gen_id)
                        .map(|child| &child.webview),
                    _ => None,
                };
                if let (Some(view), Some(req_id)) = (reply_view, id) {
                    if let Err(error) = build_reply_script(Some(req_id), &reply, &[])
                        .map_err(|e| e.to_string())
                        .and_then(|script| view.evaluate_script(&script).map_err(|e| e.to_string()))
                    {
                        result = Err(error);
                        *control = ControlFlow::Exit;
                    }
                }
            }
            Event::UserEvent(HostEvent::NativeDialogCompleted {
                token,
                source,
                id,
                channel,
                request,
                spec,
                outcome,
            }) => {
                let was_cancelled = dialog_slot(source)
                    .and_then(|slot| active_dialogs.complete(slot, token))
                    .is_some_and(|entry| entry.cancel_requested.load(Ordering::Acquire));
                let outcome = if was_cancelled {
                    NativeDialogOutcome::Cancelled
                } else {
                    outcome
                };
                let still_open = match source {
                    Source::Main => !pending_main_exit,
                    Source::Reader(gen_id) => {
                        reader.as_ref().is_some_and(|child| child.generation == gen_id)
                    }
                    _ => false,
                };
                if still_open {
                    let origin = match source {
                        Source::Main => Some(Origin::Main),
                        Source::Reader(_) => Some(Origin::Reader),
                        _ => None,
                    };
                    let mut deferred = false;
                    let shell_save_authorized = native_save_authorized(&channel, &spec, &outcome);
                    let reply = match apply_dialog_outcome(&spec, &request, outcome) {
                        Ok(next_request) => dispatch_standard_backend(
                            &mut backend,
                            origin,
                            source,
                            id,
                            &channel,
                            &next_request,
                            None,
                            None,
                            &spoke_pool,
                            &proxy,
                            use_persistent_udf,
                            &mut deferred,
                            shell_save_authorized,
                        ),
                        Err(message) => dialog_error_envelope(&message),
                    };
                    if !deferred {
                        finalize_bridge_reply(
                            source,
                            id,
                            &channel,
                            None,
                            None,
                            reply,
                            None,
                            false,
                            &mut backend,
                            use_persistent_udf,
                            &webview,
                            &window,
                            &mut reader,
                            &link_notice,
                            &mut receipt,
                            &mut receipts,
                            &mut compose,
                            &mut compose_windows,
                            &mut translate,
                            &mut translate_windows,
                            &mut context,
                            target,
                            &root,
                            &preload,
                            &proxy,
                            &mut generation,
                            shell_lifecycle,
                            &mut quit_guard,
                            &mut saved_locations,
                            &mut eml_locations,
                            &mut active_dialogs,
                            &mut pending_receipt_close,
                            &mut pending_main_exit,
                            &mut recovery_tracker,
                            &mut fail_next_shell_action,
                            &mut last_shell_action,
                            smoke,
                            &mut result,
                            control,
                        );
                    }
                }
                if pending_reader_close && !active_dialogs.is_slot_occupied(DialogSlot::Reader) {
                    pending_reader_close = false;
                    let closing_gen = reader.as_ref().map(|child| child.generation);
                    if close_reader(
                        &mut reader,
                        &mut backend,
                        &active_dialogs,
                        !shell_lifecycle.is_shell_closed(),
                    ) {
                        if let Some(gen_id) = closing_gen {
                            recovery_tracker.clear(WindowKey::Reader(gen_id));
                        }
                    }
                    if shell_lifecycle.should_exit(child_window_counts(
                        &reader,
                        &link_notice,
                        &receipt,
                        &compose_windows,
                        &translate_windows,
                    )) {
                        request_exit_when_dialogs_clear(
                            &mut active_dialogs,
                            &mut pending_main_exit,
                            control,
                        );
                    }
                }
                if pending_main_close && !active_dialogs.any_active() {
                    try_close_main_window(
                        &window,
                        &webview,
                        &mut backend,
                        &mut quit_guard,
                        smoke,
                        &mut receipt_render,
                        &mut reader,
                        &mut link_notice,
                        &mut receipt,
                        &mut receipts,
                        &mut compose_windows,
                        &mut translate,
                        &mut translate_windows,
                        &mut shell_lifecycle,
                        &mut active_dialogs,
                        &mut pending_main_close,
                        &mut pending_main_exit,
                        &mut pending_reader_close,
                        &mut pending_reader_open,
                        control,
                    );
                }
                if !pending_main_close
                    && !pending_main_exit
                    && !active_dialogs.is_slot_occupied(DialogSlot::Reader)
                {
                    if let Some(si_args) = pending_second_instance.take() {
                        let _ = proxy.send_event(HostEvent::SecondInstance(si_args));
                    } else if let Some((req_source, req_id, request)) =
                        pending_reader_open.take()
                    {
                        let _ = proxy.send_event(HostEvent::Bridge(req_source, req_id, request));
                    }
                }
                if pending_main_exit && !active_dialogs.any_active() {
                    *control = ControlFlow::Exit;
                }
            }
            Event::UserEvent(HostEvent::Bridge(source, id, bridge)) => {
                let origin = match source {
                    Source::Main if !shell_lifecycle.is_shell_closed() => Some(Origin::Main),
                    Source::Reader(generation)
                        if reader.as_ref().is_some_and(|child| child.generation == generation) => Some(Origin::Reader),
                    Source::Compose(id) if compose_windows.contains_key(&id) => Some(Origin::Compose(id)),
                    Source::Translate(id) if translate_windows.contains_key(&id) => None,
                    Source::ReceiptPdf(id) if receipts.status(id).is_some() => None,
                    _ => return,
                };
                if id == Some(0) {
                    if smoke && !matches!(source, Source::ReceiptPdf(_)) {
                        let outcome: Result<String, String> = serde_json::from_value(bridge.value)
                            .unwrap_or_else(|_| Err("Invalid WebView2 smoke result".into()));
                        if matches!(source, Source::Reader(_)) && outcome.is_ok() {
                            close_reader(
                                &mut reader,
                                &mut backend,
                                &active_dialogs,
                                !shell_lifecycle.is_shell_closed(),
                            );
                            smoke_readers_closed += 1;
                        } else if let Source::Translate(id) = source {
                            if outcome.is_err() {
                                result = outcome;
                                *control = ControlFlow::Exit;
                            } else if let Some(child) = translate_windows.get_mut(&id) {
                                child.smoke_status = "passed";
                            }
                        } else if !matches!(source, Source::Compose(_)) || outcome.is_err() {
                            result = outcome;
                            *control = ControlFlow::Exit;
                        }
                    }
                    return;
                }
                let request = &bridge.value;
                if matches!(
                    source,
                    Source::Main | Source::Compose(_) | Source::ReceiptPdf(_) | Source::Reader(_)
                ) && request["operation"] == "invoke"
                    && request["channel"].as_str() == Some("reader:open")
                    && active_dialogs.cancel_slot(
                        DialogSlot::Reader,
                        crate::os_dialogs_ffi::cancel_owned_dialog,
                    )
                {
                    if let Some((prev_source, prev_id, _)) =
                        replace_pending_slot(&mut pending_reader_open, (source, id, bridge))
                    {
                        reject_pending_reader_open(
                            prev_source,
                            prev_id,
                            READER_OPEN_SUPERSEDED_ERROR,
                            shell_lifecycle.is_shell_closed(),
                            &webview,
                            &reader,
                            &receipt,
                            &receipts,
                            &compose_windows,
                            &translate_windows,
                        );
                    }
                    return;
                }
                let body = &bridge.wire[bridge.body_span];
                let request = bridge.value;
                let channel = request["channel"].as_str().unwrap_or_default();
                let op_name = request["operation"].as_str().unwrap_or_default();
                if matches!(source, Source::Main | Source::Reader(_))
                    && op_name == "invoke"
                    && channel == "reader:openExternalLink"
                {
                    let ext_reply = if body.len() > max_payload_bytes(channel) {
                        json!({ "error": "Invalid bridge request" })
                    } else {
                        let raw = request
                            .pointer("/payload/url")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        match &backend {
                            Backend::Fixture(_) => {
                                match morrow_ipc_dispatcher::spoke::validate_external_url(raw) {
                                    Ok(_) => json!({ "value": true }),
                                    Err(err) => json!({ "error": err }),
                                }
                            }
                            Backend::Live(live) => match live.open_external_url(raw) {
                                Ok(_) => json!({ "value": true }),
                                Err(err) => json!({ "error": err }),
                            },
                        }
                    };
                    if let Some(req_id) = id {
                        let target_wv = match source {
                            Source::Main => (!shell_lifecycle.is_shell_closed()).then_some(&webview),
                            Source::Reader(gen_id) => reader
                                .as_ref()
                                .filter(|r| r.generation == gen_id)
                                .map(|r| &r.webview),
                            _ => None,
                        };
                        if let Some(wv) = target_wv {
                            let _ = reply_bridge(wv, req_id, &ext_reply);
                        }
                    }
                    return;
                }
                if matches!(source, Source::Reader(_) | Source::Translate(_))
                    && op_name == "invoke"
                    && channel == "host:closeSecondaryWindow"
                {
                    let close_reply = if body.len() > max_payload_bytes(channel) {
                        json!({ "error": "Invalid bridge request" })
                    } else {
                        if smoke && matches!(source, Source::Reader(_)) {
                            smoke_readers_closed += 1;
                        }
                        let _ = proxy.send_event(HostEvent::CloseSecondaryWindow(source));
                        json!({ "value": true })
                    };
                    if let Some(req_id) = id {
                        let target_wv = match source {
                            Source::Reader(gen_id) => reader
                                .as_ref()
                                .filter(|r| r.generation == gen_id)
                                .map(|r| &r.webview),
                            Source::Translate(tid) => {
                                translate_windows.get(&tid).map(|t| &t.webview)
                            }
                            _ => None,
                        };
                        if let Some(wv) = target_wv {
                            let _ = reply_bridge(wv, req_id, &close_reply);
                        }
                    }
                    return;
                }
                if let Source::Reader(gen_id) = source {
                    if op_name == "invoke" && channel == "mail:openEmail" {
                        if let Some(r) = reader.as_mut().filter(|r| r.generation == gen_id) {
                            let (acct, email) = extract_reader_target_ids(request.get("payload"));
                            r.account_id = acct;
                            r.email_id = email;
                        }
                    }
                }
                let smoke_hook = smoke && id.is_some() && request["operation"] == "invoke"
                    && matches!((source, channel),
                        (Source::Main, "reader:smokeStatus")
                        | (Source::Main | Source::Compose(_), "compose:smokeWindow")
                        | (Source::Main | Source::Translate(_), "translate:smokeWindow"))
                    || receipt_smoke && id.is_some() && request["operation"] == "invoke"
                        && matches!((source, channel), (Source::Main, "receipt-pdf:smokeWindow"))
                    || live_smoke && id.is_some() && request["operation"] == "invoke"
                        && matches!((source, channel), (Source::Main, "live:smokeWindowAction"));
                let admission = if body.len() > max_payload_bytes(channel) {
                    Err("Invalid bridge request")
                } else if smoke_hook {
                    Ok(None)
                } else {
                    admit(source.window(), id, &request).map(Some)
                };
                let unsupported = || json!({ "error": "Unsupported channel" });
                let mut close_translate = None;
                let mut cancel_receipt = false;
                let mut deferred = false;
                let allow_main_draft_epoch = !smoke && matches!(&backend, Backend::Live(_));
                let reply = if matches!(op_name, "subscribe" | "unsubscribe" | "navigate")
                    && admission == Ok(Some(Owner::Bus))
                {
                    match &mut backend {
                        Backend::Live(live) => live.reply_for_key(source.key(), &request),
                        Backend::Fixture(_) => match op_name {
                            "subscribe" => json!({ "value": { "subscriptionId": 1 } }),
                            _ => json!({ "value": true }),
                        },
                    }
                } else {
                    match admission {
                        Err(error) => json!({ "error": error }),
                        Ok(Some(Owner::Compose)) => origin
                            .and_then(|origin| {
                                compose.reply_with_live_draft_authority(
                                    origin,
                                    &request,
                                    allow_main_draft_epoch,
                                )
                            })
                            .unwrap_or_else(|| match &mut backend {
                                Backend::Fixture(_) => unsupported(),
                                Backend::Live(live) => {
                                    if let Some(status) = spawn_live_slow_bridge(
                                        live,
                                        &spoke_pool,
                                        &proxy,
                                        use_persistent_udf,
                                        source,
                                        id,
                                        channel,
                                        None,
                                        &request,
                                        false,
                                    ) {
                                        if status.is_null() {
                                            deferred = true;
                                        }
                                        status
                                    } else {
                                        live.reply_for_key(source.key(), &request)
                                    }
                                }
                            }),
                        Ok(Some(Owner::Translate)) => {
                            let origin = match source {
                                Source::Main | Source::Reader(_) => TranslateOrigin::Producer,
                                Source::Translate(id) => TranslateOrigin::Translate(id),
                                _ => TranslateOrigin::Other,
                            };
                            translate.reply(origin, &request).unwrap_or_else(|| match &mut backend {
                                Backend::Fixture(_) => unsupported(),
                                Backend::Live(live) => {
                                    if let Some(status) = spawn_live_slow_bridge(
                                        live,
                                        &spoke_pool,
                                        &proxy,
                                        use_persistent_udf,
                                        source,
                                        id,
                                        channel,
                                        None,
                                        &request,
                                        false,
                                    ) {
                                        if status.is_null() {
                                            deferred = true;
                                        }
                                        status
                                    } else {
                                        live.reply_for_key(source.key(), &request)
                                    }
                                }
                            })
                        }
                        Ok(Some(Owner::ReceiptPdf)) => {
                            let Source::ReceiptPdf(generation) = source else { return };
                            let command = InvokeChannel::try_from(channel).expect("routed receipt channel");
                            cancel_receipt = command == InvokeChannel::ReceiptPdfCancel;
                            if command == InvokeChannel::ReceiptPdfSave
                                && !smoke
                                && matches!(&backend, Backend::Live(_))
                            {
                                if let Some(pdf_bytes) = receipts.pdf_bytes(generation) {
                                    active_dialogs.reclaim_finished(DialogSlot::ReceiptPdf);
                                    let owner_hwnd = receipt
                                        .as_ref()
                                        .filter(|c| c.generation == generation)
                                        .map_or(0, |c| c.window.hwnd());
                                    if active_dialogs.is_slot_occupied(DialogSlot::ReceiptPdf)
                                        || owner_hwnd == 0
                                    {
                                        json!({ "value": {} })
                                    } else {
                                        dialog_seq = dialog_seq.wrapping_add(1);
                                        let token = dialog_seq;
                                        let cancel_requested = Arc::new(AtomicBool::new(false));
                                        let finished = Arc::new(AtomicBool::new(false));
                                        let thread_cancel = Arc::clone(&cancel_requested);
                                        let thread_finished = Arc::clone(&finished);
                                        let bytes_owned = pdf_bytes.to_vec();
                                        let save_proxy = proxy.clone();
                                        match std::thread::Builder::new()
                                            .name("morrow-receipt-pdf-save".to_owned())
                                            .spawn(move || {
                                                let spec = NativeDialogKind::SaveFile {
                                                    default_name: "message-receipt.pdf".to_owned(),
                                                    target_key: crate::native_shell::SaveTargetKey::FilePath,
                                                    allow_cancelled_flag: false,
                                                };
                                                let outcome = crate::os_dialogs_ffi::run_native_dialog(
                                                    owner_hwnd, &spec,
                                                );
                                                let (reply, saved) =
                                                    if thread_cancel.load(Ordering::Acquire) {
                                                        (json!({ "value": {} }), false)
                                                    } else {
                                                        match outcome {
                                                            NativeDialogOutcome::SinglePath(path) => {
                                                                match write_pdf_bytes_safely(
                                                                    &path,
                                                                    &bytes_owned,
                                                                ) {
                                                                    Ok(clean_dest) => (
                                                                        json!({
                                                                            "value": {
                                                                                "ok": true,
                                                                                "saved": true,
                                                                                "path": clean_dest.to_string_lossy(),
                                                                            }
                                                                        }),
                                                                        true,
                                                                    ),
                                                                    Err(msg) => (
                                                                        json!({ "value": { "error": msg } }),
                                                                        false,
                                                                    ),
                                                                }
                                                            }
                                                            NativeDialogOutcome::Cancelled => {
                                                                (json!({ "value": {} }), false)
                                                            }
                                                            NativeDialogOutcome::ValidationError(msg) => (
                                                                json!({ "value": { "error": msg } }),
                                                                false,
                                                            ),
                                                            _ => (json!({ "value": {} }), false),
                                                        }
                                                    };
                                                thread_finished.store(true, Ordering::Release);
                                                let _ = save_proxy.send_event(
                                                    HostEvent::ReceiptPdfSaved {
                                                        token,
                                                        generation,
                                                        id,
                                                        reply,
                                                        saved,
                                                    },
                                                );
                                            }) {
                                            Ok(handle) => {
                                                active_dialogs.insert(
                                                    DialogSlot::ReceiptPdf,
                                                    ActiveDialogEntry {
                                                        token,
                                                        owner_hwnd,
                                                        request_id: None,
                                                        cancel_requested,
                                                        finished,
                                                        handle: Some(handle),
                                                    },
                                                );
                                                deferred = true;
                                                Value::Null
                                            }
                                            Err(_) => json!({
                                                "value": { "error": "The PDF could not be saved. Try again." }
                                            }),
                                        }
                                    }
                                } else {
                                    json!({ "value": receipts.reply(generation, command).expect("current receipt") })
                                }
                            } else {
                                json!({ "value": receipts.reply(generation, command).expect("current receipt") })
                            }
                        }
                        Ok(Some(Owner::Bus | Owner::Main | Owner::Reader | Owner::AiSetup)) => {
                            if matches!(source, Source::Main) && channel == "app:quitScheduledShown" {
                                if let Ok(nonce) = parse_quit_scheduled_shown(
                                    request.get("payload").unwrap_or(&Value::Null),
                                ) {
                                    if let Some(hs) = quit_guard.handshake.as_mut() {
                                        if hs.on_shown(&nonce) {
                                            quit_guard.prompt_deadline = None;
                                        }
                                    }
                                }
                                json!({ "value": Value::Null })
                            } else if matches!(source, Source::Main) && channel == "app:quitScheduledChoice" {
                                if let Ok((nonce, choice)) = parse_quit_scheduled_choice(
                                    request.get("payload").unwrap_or(&Value::Null),
                                ) {
                                    let rt_choice = match choice {
                                        DedicatedQuitChoice::Quit => RuntimeQuitChoice::Quit,
                                        DedicatedQuitChoice::Stay => RuntimeQuitChoice::Stay,
                                        DedicatedQuitChoice::View => RuntimeQuitChoice::View,
                                    };
                                    if let Some(hs) = quit_guard.handshake.as_mut() {
                                        if let Some(res) = hs.on_choice(&nonce, rt_choice) {
                                            quit_guard.prompt_deadline = None;
                                            quit_guard.handshake = None;
                                            if res == QuitResolution::Quit {
                                                quit_guard.confirmed = true;
                                                let _ = proxy.send_event(HostEvent::RequestMainQuit);
                                            } else {
                                                cancel_pending_update_and_resume(
                                                    &webview,
                                                    &backend,
                                                    &mut quit_guard,
                                                    shell_lifecycle.is_shell_closed(),
                                                );
                                            }
                                        }
                                    }
                                }
                                json!({ "value": Value::Null })
                            } else if matches!(source, Source::Reader(_))
                                && channel == "reader:copyLocalMessageLink"
                                && !reader
                                    .as_ref()
                                    .is_some_and(|r| r.window.is_visible() && !r.window.is_minimized())
                            {
                                json!({ "value": { "ok": false, "message": LOCAL_LINK_UNAVAILABLE } })
                            } else if op_name == "invoke"
                                && channel == "mail:cancelAttachmentRequest"
                                && dialog_slot(source).is_some_and(|slot| {
                                    request
                                        .pointer("/payload/requestId")
                                        .and_then(Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .is_some_and(|req_id| {
                                            active_dialogs.cancel_by_request_id(
                                                slot,
                                                req_id,
                                                crate::os_dialogs_ffi::cancel_owned_dialog,
                                            )
                                        })
                                })
                            {
                                json!({ "value": { "success": true, "data": true } })
                            } else if let Some(spec) = native_dialog_spec(
                                source.window(),
                                op_name,
                                channel,
                                request.get("payload").unwrap_or(&Value::Null),
                            ) {
                                if smoke {
                                    if matches!(spec, NativeDialogKind::ConfirmUnsubscribe) {
                                        let confirmed = if live_smoke {
                                            smoke_confirm_queue.pop_front().unwrap_or(false)
                                        } else {
                                            false
                                        };
                                        match apply_dialog_outcome(
                                            &spec,
                                            &request,
                                            NativeDialogOutcome::Confirmed(confirmed),
                                        ) {
                                            Ok(next_request) => dispatch_standard_backend(
                                                &mut backend,
                                                origin,
                                                source,
                                                id,
                                                channel,
                                                &next_request,
                                                None,
                                                None,
                                                &spoke_pool,
                                                &proxy,
                                                use_persistent_udf,
                                                &mut deferred,
                                                false,
                                            ),
                                            Err(message) => dialog_error_envelope(&message),
                                        }
                                    } else if live_smoke && !smoke_native_panel_queue.is_empty() {
                                        let sim = smoke_native_panel_queue
                                            .pop_front()
                                            .unwrap_or_default();
                                        let outcome = parse_smoke_native_panel(&spec, &sim);
                                        let shell_save_authorized = native_save_authorized(channel, &spec, &outcome);
                                        match apply_dialog_outcome(&spec, &request, outcome) {
                                            Ok(next_request) => dispatch_standard_backend(
                                                &mut backend,
                                                origin,
                                                source,
                                                id,
                                                channel,
                                                &next_request,
                                                None,
                                                None,
                                                &spoke_pool,
                                                &proxy,
                                                use_persistent_udf,
                                                &mut deferred,
                                                shell_save_authorized,
                                            ),
                                            Err(message) => dialog_error_envelope(&message),
                                        }
                                    } else {
                                        let sanitized = sanitize_unhandled_timeline_export_request(
                                            channel,
                                            &request,
                                        );
                                        dispatch_standard_backend(
                                            &mut backend,
                                            origin,
                                            source,
                                            id,
                                            channel,
                                            &sanitized,
                                            None,
                                            None,
                                            &spoke_pool,
                                            &proxy,
                                            use_persistent_udf,
                                            &mut deferred,
                                            false,
                                        )
                                    }
                                } else {
                                    let slot = dialog_slot(source).expect("Main or Reader dialog slot");
                                    active_dialogs.reclaim_finished(slot);
                                    if active_dialogs.is_slot_occupied(slot) {
                                        dialog_error_envelope(
                                            "A native dialog is already open for this window.",
                                        )
                                    } else {
                                        let owner_hwnd = match source {
                                            Source::Main if !shell_lifecycle.is_shell_closed() => {
                                                window.hwnd()
                                            }
                                            Source::Reader(gen_id) => reader
                                                .as_ref()
                                                .filter(|r| r.generation == gen_id)
                                                .map_or(0, |r| r.window.hwnd()),
                                            _ => 0,
                                        };
                                        if owner_hwnd == 0 {
                                            dialog_error_envelope("Window closed")
                                        } else {
                                            dialog_seq = dialog_seq.wrapping_add(1);
                                            let token = dialog_seq;
                                            let cancel_requested = Arc::new(AtomicBool::new(false));
                                            let finished = Arc::new(AtomicBool::new(false));
                                            match spawn_native_dialog_thread(
                                                proxy.clone(),
                                                owner_hwnd,
                                                Arc::clone(&cancel_requested),
                                                Arc::clone(&finished),
                                                PendingNativeDialog {
                                                    token,
                                                    source,
                                                    id,
                                                    channel: channel.to_owned(),
                                                    request: request.clone(),
                                                    spec,
                                                },
                                            ) {
                                                Ok(handle) => {
                                                    let dialog_request_id = matches!(
                                                        channel,
                                                        "mail:downloadAttachment"
                                                            | "mail:downloadAttachmentsZip"
                                                            | "mail:attachmentSaveList"
                                                    )
                                                    .then(|| {
                                                        request
                                                            .pointer("/payload/requestId")
                                                            .and_then(Value::as_str)
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty())
                                                            .map(str::to_owned)
                                                    })
                                                    .flatten();
                                                    active_dialogs.insert(
                                                        slot,
                                                        ActiveDialogEntry {
                                                            token,
                                                            owner_hwnd,
                                                            request_id: dialog_request_id,
                                                            cancel_requested,
                                                            finished,
                                                            handle: Some(handle),
                                                        },
                                                    );
                                                    deferred = true;
                                                    Value::Null
                                                }
                                                Err(_) => dialog_error_envelope(
                                                    "Failed to start native dialog.",
                                                ),
                                            }
                                        }
                                    }
                                }
                            } else {
                                let sanitized_opt = matches!(
                                    channel,
                                    "timeline:export"
                                        | "host:getDebugLog"
                                        | "mail:mboxPick"
                                        | "mail:emlPick"
                                        | "mail:importGoogleOauth"
                                        | "mail:attachmentSaveList"
                                        | "mail:downloadAttachment"
                                        | "mail:downloadAttachmentsZip"
                                        | "mail:exportLocalMbox"
                                        | "mail:exportLocalMessage"
                                )
                                .then(|| sanitize_unhandled_timeline_export_request(channel, &request));
                                let req_ref = sanitized_opt.as_ref().unwrap_or(&request);
                                let raw_ref = if sanitized_opt.is_some() {
                                    None
                                } else {
                                    Some(body)
                                };
                                let reveal_token = extract_reveal_token(source, channel, req_ref);
                                dispatch_standard_backend(
                                    &mut backend,
                                    origin,
                                    source,
                                    id,
                                    channel,
                                    req_ref,
                                    raw_ref,
                                    reveal_token,
                                    &spoke_pool,
                                    &proxy,
                                    use_persistent_udf,
                                    &mut deferred,
                                    false,
                                )
                            }
                        }
                    Ok(None) if channel == "translate:smokeWindow" => {
                    if let Source::Translate(id) = source {
                        translate_windows.get_mut(&id).expect("current Translate").smoke_status = "ready";
                        serde_json::json!({ "value": true })
                    } else {
                        let target_id = request["payload"]["id"].as_u64();
                        let child = target_id.and_then(|id| translate_windows.get(&id));
                        if request["payload"]["close"] == true {
                            close_translate = target_id;
                            serde_json::json!({ "value": null })
                        } else {
                            serde_json::json!({ "value": child.map(|child| child.smoke_status) })
                        }
                    }
                    }
                    Ok(None) if channel == "reader:smokeStatus" => json!({ "value": smoke_readers_closed }),
                    Ok(None) if channel == "compose:smokeWindow" => {
                            let payload = &request["payload"];
                            let target_id = match origin {
                                Some(Origin::Compose(id)) => Some(id),
                                _ => payload["id"].as_u64(),
                            };
                            let child = target_id.and_then(|id| compose_windows.get_mut(&id));
                            if let Some(child) = child {
                                if matches!(source, Source::Main) && payload["close"] == true {
                                    if let Err(error) = child.request_close() {
                                        result = Err(error.to_string());
                                        *control = ControlFlow::Exit;
                                        return;
                                    }
                                }
                                serde_json::json!({ "value": child.window.title() })
                            } else {
                                serde_json::json!({ "value": null })
                            }
                    }
                    Ok(None) if channel == "live:smokeWindowAction" => {
                        let payload = &request["payload"];
                        let action = payload["action"].as_str().unwrap_or_default();
                        match (action, &mut backend) {
                            ("saveMainBounds", Backend::Live(_)) => {
                                if let (Some(w), Some(h)) = (payload["width"].as_f64(), payload["height"].as_f64()) {
                                    window.set_inner_size(LogicalSize::new(w, h));
                                }
                                save_window_state(&window, WindowKind::Main, &backend);
                                match &backend {
                                    Backend::Live(live) => live.place_window(WindowKind::Main, 1160.0, 760.0, &Value::Null),
                                    Backend::Fixture(_) => unreachable!(),
                                }
                            }
                            ("saveReaderBounds", Backend::Live(_)) => {
                                if let Some(child) = reader.as_ref() {
                                    if let (Some(w), Some(h)) = (payload["width"].as_f64(), payload["height"].as_f64()) {
                                        child.window.set_inner_size(LogicalSize::new(w, h));
                                    }
                                    save_window_state(&child.window, WindowKind::Reader, &backend);
                                    json!({ "value": true })
                                } else {
                                    json!({ "value": false })
                                }
                            }
                            ("prepareReceiptHtml", Backend::Live(live)) => {
                                let acct = payload["accountId"].as_str().unwrap_or_default();
                                let email = payload["emailId"].as_str().unwrap_or_default();
                                let pres = payload["presentation"].as_str().unwrap_or("plain");
                                let prepared = live.prepare_receipt_pdf(acct, email, pres);
                                if let Some(html) = prepared["value"]["html"].as_str() {
                                    drop(receipt_render.take());
                                    match open_receipt_render(
                                        &mut render_context,
                                        target,
                                        &mut render_generation,
                                        html,
                                        false,
                                    ) {
                                        Ok(render) => {
                                            receipt_render = Some(render);
                                            prepared
                                        }
                                        Err(error) => json!({ "error": error.to_string() }),
                                    }
                                } else {
                                    prepared
                                }
                            }
                            ("checkReceiptRenderScriptDisabled", Backend::Live(_)) => {
                                drop(receipt_render.take());
                                let hostile = "<!doctype html><html><head><title>clean</title></head><body><script>document.title='executed';</script><img src=\"x\" onerror=\"document.title='executed'\"><p>inert</p></body></html>";
                                match open_receipt_render(
                                    &mut render_context,
                                    target,
                                    &mut render_generation,
                                    hostile,
                                    false,
                                ) {
                                    Ok(render) => {
                                        receipt_render = Some(render);
                                        json!({ "value": true })
                                    }
                                    Err(error) => json!({ "error": error.to_string() }),
                                }
                            }
                            ("receiptState", Backend::Live(_)) => json!({
                                "value": {
                                    "readerOpen": reader.is_some(),
                                    "pdfOpen": receipt.is_some(),
                                    "readersClosed": smoke_readers_closed,
                                    "renderLoaded": receipt_render.as_ref().is_some_and(|r| r.loaded),
                                    "renderScriptBlocked": receipt_render.as_ref().is_some_and(|r| {
                                        crate::live::receipt_render_script_blocked(
                                            r.loaded,
                                            r.saw_executed_title,
                                            r.raw_probe.as_deref(),
                                            r.probe_error.as_deref(),
                                        )
                                    }),
                                    "renderRawProbe": receipt_render.as_ref().and_then(|r| r.raw_probe.as_deref()),
                                    "renderProbeError": receipt_render.as_ref().and_then(|r| r.probe_error.as_deref()),
                                    "renderSawExecutedTitle": receipt_render.as_ref().is_some_and(|r| r.saw_executed_title),
                                }
                            }),
                            ("readSmokeClipboard", Backend::Live(live)) => {
                                json!({ "value": live.smoke_clipboard_text() })
                            }
                            ("openMessageLink", Backend::Live(_)) => {
                                if !close_reader(
                                    &mut reader,
                                    &mut backend,
                                    &active_dialogs,
                                    !shell_lifecycle.is_shell_closed(),
                                ) {
                                    json!({ "value": { "ok": false, "message": "Close the open Reader dialog first." } })
                                } else {
                                let link = payload["link"].as_str();
                                let open_res = match &mut backend {
                                    Backend::Live(live) => live.open_local_message_link(link),
                                    Backend::Fixture(_) => unreachable!(),
                                };
                                match open_res {
                                    Ok(seed) => {
                                        match open_reader_window(
                                            &mut context,
                                            target,
                                            &mut generation,
                                            &mut backend,
                                            &window,
                                            &root,
                                            &preload,
                                            &proxy,
                                        ) {
                                            Ok(mut child) => {
                                                let (acct, email) =
                                                    extract_reader_target_ids(Some(&seed));
                                                child.account_id = acct;
                                                child.email_id = email;
                                                reader = Some(child);
                                                json!({ "value": { "ok": true, "keepUnread": seed["keepUnread"] } })
                                            }
                                            Err(error) => {
                                                if let Backend::Live(live) = &mut backend {
                                                    live.close_reader(Some(generation));
                                                }
                                                json!({ "error": error.to_string() })
                                            }
                                        }
                                    }
                                    Err(notice) => {
                                        let last_notice = match &backend {
                                            Backend::Live(live) => live.last_link_notice(),
                                            Backend::Fixture(_) => None,
                                        };
                                        json!({ "value": { "ok": false, "message": notice, "lastNotice": last_notice } })
                                    }
                                }
                                }
                            }
                            ("instanceState", Backend::Live(_)) => json!({
                                "value": {
                                    "bound": instance_port.is_some(),
                                    "port": instance_port,
                                    "hasBearerToken": instance_port.is_some(),
                                }
                            }),
                            ("sandboxStatus", Backend::Live(live)) => {
                                json!({ "value": live.sandbox_status() })
                            }
                            ("seedUpdateQuiescence", Backend::Live(live)) => {
                                live.seed_smoke_update_ready("9.9.9");
                                json!({ "value": live.sandbox_status()["updater"] })
                            }
                            ("queueConfirm", Backend::Live(_)) => {
                                if let Some(result_bool) = payload["result"].as_bool() {
                                    smoke_confirm_queue.push_back(result_bool);
                                }
                                json!({ "value": true })
                            }
                            ("queueNativePanel", Backend::Live(_)) => {
                                let mut entry = if payload.is_object() {
                                    payload.clone()
                                } else {
                                    json!({})
                                };
                                if let Some(scratch_name) =
                                    payload["scratchFilename"].as_str().filter(|s| !s.is_empty())
                                {
                                    if let Some(dir) = smoke_scratch.as_ref() {
                                        let safe_name = crate::native_shell::sanitize_panel_filename(
                                            Some(&json!(scratch_name)),
                                            "smoke-file.bin",
                                        );
                                        if let Some(clean_dir) = normalize_clean_path(dir.path()) {
                                            if let Some(obj) = entry.as_object_mut() {
                                                obj.insert(
                                                    "path".to_owned(),
                                                    json!(clean_dir
                                                        .join(safe_name)
                                                        .to_string_lossy()),
                                                );
                                            }
                                        }
                                    }
                                }
                                smoke_native_panel_queue.push_back(entry);
                                json!({ "value": true })
                            }
                            ("lastShellAction", Backend::Live(_)) => {
                                json!({ "value": last_shell_action.take().unwrap_or(Value::Null) })
                            }
                            ("failNextShellAction", Backend::Live(_)) => {
                                fail_next_shell_action = true;
                                json!({ "value": true })
                            }
                            _ => unsupported(),
                        }
                    }
                    Ok(None) if channel == "receipt-pdf:smokeWindow" => {
                        let payload = &request["payload"];
                        if payload["open"] == true {
                            match open_receipt(&mut context, target, &mut receipts, &mut backend, None) {
                                Ok(child) => {
                                    let generation = child.generation;
                                    receipt = Some(child);
                                    json!({ "value": generation })
                                }
                                Err(error) => json!({ "error": error.to_string() }),
                            }
                        } else {
                            let child = receipt.as_ref().filter(|child| payload["id"] == child.generation);
                            if let Some(child) = child.filter(|_| payload["exercise"] == true) {
                                let exercise = include_str!("receipt-smoke-window.js");
                                match js_json_arg(&json!(SAVE_UNAVAILABLE)) {
                                    Ok(expected) => {
                                        if let Err(error) = child.webview.evaluate_script(&format!("({exercise})({expected});")) {
                                            result = Err(error.to_string());
                                            *control = ControlFlow::Exit;
                                            return;
                                        }
                                    }
                                    Err(error) => {
                                        result = Err(error.to_string());
                                        *control = ControlFlow::Exit;
                                        return;
                                    }
                                }
                            }
                            json!({ "value": child.and_then(|child| receipts.status(child.generation)) })
                        }
                    }
                    _ => unsupported(),
                }
                };
                if deferred {
                    return;
                }
                let reveal_token = extract_reveal_token(source, channel, &request);
                let update_prepared_nonce =
                    (matches!(source, Source::Main) && channel == "host:updatePrepared")
                        .then(|| {
                            request
                                .get("payload")
                                .and_then(|p| p.get("nonce"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                        .flatten();
                finalize_bridge_reply(
                    source,
                    id,
                    channel,
                    reveal_token,
                    update_prepared_nonce,
                    reply,
                    close_translate,
                    cancel_receipt,
                    &mut backend,
                    use_persistent_udf,
                    &webview,
                    &window,
                    &mut reader,
                    &link_notice,
                    &mut receipt,
                    &mut receipts,
                    &mut compose,
                    &mut compose_windows,
                    &mut translate,
                    &mut translate_windows,
                    &mut context,
                    target,
                    &root,
                    &preload,
                    &proxy,
                    &mut generation,
                    shell_lifecycle,
                    &mut quit_guard,
                    &mut saved_locations,
                    &mut eml_locations,
                    &mut active_dialogs,
                    &mut pending_receipt_close,
                    &mut pending_main_exit,
                    &mut recovery_tracker,
                    &mut fail_next_shell_action,
                    &mut last_shell_action,
                    smoke,
                    &mut result,
                    control,
                );
            }
            Event::UserEvent(HostEvent::NewWindowExternalUrl(url)) => match &backend {
                Backend::Fixture(_) => {
                    let _ = morrow_ipc_dispatcher::spoke::validate_external_url(&url);
                }
                Backend::Live(live) => {
                    let _ = live.open_external_url(&url);
                }
            },
            Event::UserEvent(HostEvent::OpenExternalUrl { url, reply }) => {
                let _ = reply.send(start_windows_external_url_op(&url));
            }
            _ => {}
        }
    });
    active_dialogs.cleanup_on_exit(
        crate::os_dialogs_ffi::cancel_owned_dialog,
        crate::os_dialogs_ffi::pump_sent_messages,
        Duration::from_secs(2),
    );
    spoke_pool.shutdown();
    drop(receipt_render);
    drop(link_notice);
    drop(receipt);
    drop(translate_windows);
    drop(compose_windows);
    drop(reader);
    drop(webview);
    drop(window);
    drop(render_context);
    drop(context);
    drop(profile_storage);
    if use_persistent_udf {
        if let Backend::Live(live) = &backend {
            if let Err(err) = webview_profile::consume_pending_udf_clear(live.directory()) {
                eprintln!("Deferred WebView2 cache clear will retry on next launch: {err}");
            }
        }
    }

    if exit_code != 0 {
        return Err(format!("Native window exited with status {exit_code}").into());
    }
    let live_profile_dir = match &backend {
        Backend::Live(live) => Some(live.directory().to_path_buf()),
        Backend::Fixture(_) => None,
    };
    let should_install_update = !smoke
        && quit_guard.pending_update_install
        && matches!(&backend, Backend::Live(live) if !live.is_sandboxed_effects());
    match &backend {
        Backend::Fixture(desktop) => {
            let (fixture_reads, rust_reads) = desktop.counts();
            if smoke {
                println!("WebView2 {}", result?);
                if receipt_smoke {
                    println!("WebView2 synthetic Receipt PDF passed (render, Save refusal, cancel, reopen)");
                }
                if !writer && (rust_reads != 4 || fixture_reads == 0) {
                    return Err(format!(
                        "Native reply counts differ (fixture={fixture_reads}, Rust={rust_reads})"
                    )
                    .into());
                }
            }
            println!(
                "WebView2 closed; fixture replies={fixture_reads}, Rust Templates replies={rust_reads}"
            );
        }
        Backend::Live(live) => {
            let live_reads = live.counts();
            if smoke {
                println!("WebView2 {}", result?);
                if receipt_smoke {
                    println!("WebView2 synthetic Receipt PDF passed (render, Save refusal, cancel, reopen)");
                }
                if live_reads == 0 {
                    return Err("Native live check failed (live=0)".into());
                }
            }
            println!("WebView2 closed; live Rust replies={live_reads}");
        }
    }
    drop(backend);
    drop(instance_guard);
    if let Some(profile_dir) = live_profile_dir {
        if should_install_update {
            let current_exe = env::current_exe()?;
            match dispatch_windows_install_commit(
                &profile_dir,
                &current_exe,
                &app_version(),
                &Win32InstallRegistry,
                spawn_verified_windows_installer,
            ) {
                Ok(Some(_)) | Ok(None) => {}
                Err(err) => {
                    eprintln!("Skipped Windows update installer launch: {err}");
                }
            }
        } else {
            clear_pending_install_commit(&profile_dir);
        }
    }
    Ok(())
}

fn open_sandboxed_live_profile(dir: PathBuf, smoke: bool) -> io::Result<LiveProfile> {
    LiveProfile::new_with_mode(dir, smoke)
}

struct BridgeRequest {
    value: Value,
    wire: String,
    body_span: Range<usize>,
}

/// Accept both bridge envelopes while enforcing the original string-wrapped byte limit.
fn parse_bridge_envelope(raw: String) -> Option<(Option<u64>, BridgeRequest)> {
    let envelope = raw.trim_end().strip_suffix(']')?;
    let (_, suffix) = envelope.split_once(',')?;
    let body = suffix.trim();
    if body.starts_with('"') {
        let (id, wire): (Option<u64>, String) = serde_json::from_str(&raw).ok()?;
        let value = serde_json::from_str(&wire).unwrap_or_default();
        let body_span = 0..wire.len();
        return Some((
            id,
            BridgeRequest {
                value,
                wire,
                body_span,
            },
        ));
    }
    if raw.len() > (MAX_COMPOSE_BYTES - 2) / 2
        && raw.len() + 2 + body.matches(['"', '\\']).count() > MAX_COMPOSE_BYTES
    {
        return None;
    }
    let (id, value): (Option<u64>, Value) = serde_json::from_str(&raw).ok()?;
    // The legacy fixture dispatcher still needs the original JSON text and byte count.
    let start = envelope.len() - suffix.trim_start().len();
    let end = start + body.len();
    Some((
        id,
        BridgeRequest {
            value,
            wire: raw,
            body_span: start..end,
        },
    ))
}

/// Keep JSON.parse semantics for keys such as __proto__, and escape script delimiters
/// while appending the single serialized JSON value directly to the reply script.
fn write_js_json_arg(out: &mut String, value: &Value) -> Result<(), serde_json::Error> {
    let raw = serde_json::to_string(value)?;
    out.push_str("JSON.parse(\"");
    let mut start = 0;
    for (index, matched) in raw.match_indices(['"', '\\', '<', '>', '&', '\u{2028}', '\u{2029}']) {
        out.push_str(&raw[start..index]);
        out.push_str(match matched {
            "\"" => "\\\"",
            "\\" => "\\\\",
            "<" => "\\u003c",
            ">" => "\\u003e",
            "&" => "\\u0026",
            "\u{2028}" => "\\u2028",
            _ => "\\u2029",
        });
        start = index + matched.len();
    }
    out.push_str(&raw[start..]);
    out.push_str("\")");
    Ok(())
}

fn js_json_arg(value: &Value) -> Result<String, serde_json::Error> {
    let mut out = String::new();
    write_js_json_arg(&mut out, value)?;
    Ok(out)
}

fn build_reply_script(
    id: Option<u64>,
    reply: &Value,
    events: &[(&str, Option<&Value>)],
) -> Result<String, serde_json::Error> {
    use std::fmt::Write;

    let mut out = String::new();
    if let Some(id) = id {
        write!(out, "window.__morrowFixtureReply({id}, ").expect("writing to String cannot fail");
        write_js_json_arg(&mut out, reply)?;
        out.push_str(");");
    }
    for (handler, payload) in events {
        if let Some(data) = payload {
            out.push_str("window.");
            out.push_str(handler);
            out.push('(');
            write_js_json_arg(&mut out, data)?;
            out.push_str(");");
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_js_json_arg(arg: &str) -> Value {
        let inner = arg
            .strip_prefix("JSON.parse(")
            .and_then(|rest| rest.strip_suffix(')'))
            .expect("JSON.parse(...) wrapper");
        let raw_json: String = serde_json::from_str(inner).expect("escaped JS string literal");
        serde_json::from_str(&raw_json).expect("inner JSON payload")
    }

    #[test]
    fn js_json_arg_escapes_script_breaks_and_line_separators_losslessly() {
        let evil = json!({
            "subject": "Hi </script><img onerror=alert(1)>&\u{2028}\u{2029}",
            "__proto__": { "polluted": true },
            "lines": "a\nb\r\nc\"d\\e"
        });
        let encoded = js_json_arg(&evil).expect("encode evil payload");
        assert!(!encoded.contains('<'));
        assert!(!encoded.contains('>'));
        assert!(!encoded.contains('&'));
        assert!(!encoded.contains('\u{2028}'));
        assert!(!encoded.contains('\u{2029}'));
        assert!(!encoded.contains("</script>"));
        assert!(encoded.contains("\\u003c/script\\u003e"));
        assert!(encoded.contains("\\u0026"));
        assert!(encoded.contains("\\u2028"));
        assert!(encoded.contains("\\u2029"));
        assert_eq!(decode_js_json_arg(&encoded), evil);
    }

    #[test]
    fn build_reply_script_safely_encodes_reply_and_all_live_events() {
        let trap = "x\u{2028}y\u{2029}z</script>&<>";
        let reply = json!({ "value": { "accountId": trap } });
        let sync = json!({ "message": trap });
        let tr = json!({ "reqId": trap, "type": "error" });
        let draft = json!({ "reqId": trap, "type": "error" });

        let script = build_reply_script(
            Some(42),
            &reply,
            &[
                ("__morrowFixtureSyncStatus", Some(&sync)),
                ("__morrowLiveTranslateEvent", Some(&tr)),
                ("__morrowLiveDraftWriteEvent", Some(&draft)),
            ],
        )
        .expect("script");
        assert!(script.starts_with("window.__morrowFixtureReply(42, JSON.parse("));
        assert!(script.contains("window.__morrowFixtureSyncStatus(JSON.parse("));
        assert!(script.contains("window.__morrowLiveTranslateEvent(JSON.parse("));
        assert!(script.contains("window.__morrowLiveDraftWriteEvent(JSON.parse("));
        assert!(!script.contains('<'));
        assert!(!script.contains('>'));
        assert!(!script.contains('&'));
        assert!(!script.contains('\u{2028}'));
        assert!(!script.contains('\u{2029}'));
    }

    #[test]
    fn js_json_arg_matches_legacy_double_serialization() {
        let payload = json!({
            "ascii": "SGVsbG8gd29ybGQ+/=",
            "cjk": "中文測試 日本語 한국어",
            "e2_family": "€—‘’“”•…\u{2028}\u{2029}",
            "html": "</script><img src=x onerror=alert(1)>&\"'\\",
            "__proto__": { "admin": true },
            "controls": "\u{0000}\u{0008}\u{000c}\n\r\t\u{001f}"
        });

        let raw = serde_json::to_string(&payload).unwrap();
        let quoted = serde_json::to_string(&raw).unwrap();
        let mut legacy = String::with_capacity(quoted.len());
        for ch in quoted.chars() {
            match ch {
                '<' => legacy.push_str("\\u003c"),
                '>' => legacy.push_str("\\u003e"),
                '&' => legacy.push_str("\\u0026"),
                '\u{2028}' => legacy.push_str("\\u2028"),
                '\u{2029}' => legacy.push_str("\\u2029"),
                _ => legacy.push(ch),
            }
        }
        let expected = format!("JSON.parse({legacy})");
        assert_eq!(js_json_arg(&payload).unwrap(), expected);
    }

    #[test]
    fn parse_bridge_envelope_supports_single_pass_and_legacy_wire_formats() {
        let body = r#"{"operation":"invoke","channel":"mail:getSyncStatus","payload":{"a":1}}"#;
        let single_wire = format!("[7,{body}]");
        let (id, request) = parse_bridge_envelope(single_wire).expect("single-pass wire");
        assert_eq!(id, Some(7));
        assert_eq!(request.value["channel"], "mail:getSyncStatus");
        assert_eq!(request.value["payload"]["a"], 1);
        assert_eq!(&request.wire[request.body_span], body);

        let null_wire = r#"[null,{"operation":"navigate"}]"#;
        let (id, request) = parse_bridge_envelope(null_wire.to_owned()).expect("null id wire");
        assert_eq!(id, None);
        assert_eq!(request.value["operation"], "navigate");
        assert_eq!(
            &request.wire[request.body_span],
            r#"{"operation":"navigate"}"#
        );

        let smoke_wire = r#"[0,{"Ok":"passed"}]"#;
        let (id, request) = parse_bridge_envelope(smoke_wire.to_owned()).expect("smoke wire");
        assert_eq!(id, Some(0));
        assert_eq!(
            serde_json::from_value::<Result<String, String>>(request.value).unwrap(),
            Ok("passed".to_owned())
        );

        let legacy_wire = serde_json::to_string(&(Some(9u64), body)).unwrap();
        let (id, request) = parse_bridge_envelope(legacy_wire).expect("legacy wire");
        assert_eq!(id, Some(9));
        assert_eq!(request.value["channel"], "mail:getSyncStatus");
        assert_eq!(&request.wire[request.body_span], body);

        assert!(parse_bridge_envelope("not json".to_owned()).is_none());
        assert!(parse_bridge_envelope("[1]".to_owned()).is_none());
    }

    #[test]
    fn quit_guard_cancel_clears_commit_returns_nonce_once_and_ignores_wrong_choice_nonce() {
        let dir = tempfile::Builder::new()
            .prefix("morrow-win-qg-")
            .tempdir()
            .unwrap();
        let updates = dir.path().join("updates");
        std::fs::create_dir_all(&updates).unwrap();
        let commit_path = updates.join("pending-install-commit.json");
        std::fs::write(&commit_path, b"{\"schemaVersion\":1}").unwrap();

        let future_deadline = Instant::now() + Duration::from_secs(3);
        let mut qg = QuitGuard {
            confirmed: false,
            handshake: Some(QuitPromptHandshake::start("q-win-1".to_owned()).unwrap()),
            prompt_deadline: Some(future_deadline),
            pending_update_install: true,
            pending_update_nonce: Some("win-upd-9".to_owned()),
        };

        assert!(qg
            .handshake
            .as_mut()
            .unwrap()
            .on_choice("wrong-nonce", RuntimeQuitChoice::Quit)
            .is_none());
        assert_eq!(qg.prompt_deadline, Some(future_deadline));
        assert!(qg.pending_update_install);

        assert_eq!(
            qg.cancel_pending_update_state(Some(dir.path())),
            Some("win-upd-9".to_owned())
        );
        assert!(!qg.pending_update_install);
        assert!(!commit_path.exists());
        assert_eq!(qg.cancel_pending_update_state(Some(dir.path())), None);
    }

    #[test]
    fn open_sandboxed_live_profile_forwards_smoke_flag_to_live_sqlite() {
        let live_dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let live = open_sandboxed_live_profile(live_dir.path().to_path_buf(), false).unwrap();
        assert!(live.is_sandboxed_effects());
        assert!(live_dir.path().join("mail.sqlite").is_file());

        let smoke_dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let smoke = open_sandboxed_live_profile(smoke_dir.path().to_path_buf(), true).unwrap();
        assert!(smoke.is_sandboxed_effects());
        assert!(!smoke_dir.path().join("mail.sqlite").exists());
    }

    #[test]
    fn external_open_reply_rejects_when_plan_returns_none_instead_of_returning_success() {
        let tmp = tempfile::Builder::new()
            .prefix("morrow-win-open-")
            .tempdir()
            .unwrap();
        let safe_txt = tmp.path().join("notes.txt");
        std::fs::write(&safe_txt, b"hello").unwrap();

        for mut reply in [
            json!({ "value": { "success": true, "data": { "path": tmp.path().join("bad.").to_string_lossy() } } }),
            json!({ "value": { "success": true, "data": { "path": tmp.path().join("bad ").to_string_lossy() } } }),
            json!({ "value": { "success": true, "data": { "path": tmp.path().join("missing.txt").to_string_lossy() } } }),
            json!({ "value": { "success": true, "data": {} } }),
            json!({ "value": { "success": true } }),
        ] {
            assert_eq!(resolve_external_open_reply(&mut reply), None);
            assert_eq!(reply["value"]["success"], false, "{reply}");
            assert_eq!(reply["value"]["error"]["code"], "invalid", "{reply}");
            assert!(
                reply["value"]["error"]["message"]
                    .as_str()
                    .is_some_and(|m| !m.is_empty()),
                "{reply}"
            );
        }

        let mut backend_err = json!({
            "value": {
                "success": false,
                "error": { "code": "not-found", "message": "Missing attachment" }
            }
        });
        assert_eq!(resolve_external_open_reply(&mut backend_err), None);
        assert_eq!(backend_err["value"]["success"], false);
        assert_eq!(backend_err["value"]["error"]["code"], "not-found");

        let mut ok_reply = json!({
            "value": { "success": true, "data": { "path": safe_txt.to_string_lossy() } }
        });
        let expected_clean = normalize_clean_path(&safe_txt).unwrap();
        assert_eq!(
            resolve_external_open_reply(&mut ok_reply),
            Some((ShellActionKind::LaunchFile(expected_clean), false))
        );
        assert_eq!(ok_reply["value"]["success"], true);
    }
}
