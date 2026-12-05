use crate::{
    compose::{ComposeWindows, Origin, MAX_COMPOSE_BYTES},
    dev_profile::{LaunchMode, ISOLATED_MAIL_FLAG, WRITER_SNAPSHOT_FLAG},
    fixture_ipc::{admit, large_request},
    receipt::{ReceiptWindows, SAVE_UNAVAILABLE},
    run_directory::{open_regular, PinnedDirectory, RunDirectory},
    startup_upgrade::acknowledge_batches,
    templates::Desktop,
    translate::{reply_translate_boot, TranslateOrigin, TranslateWindows, OPEN_FAILED},
};
use morrow_desktop_runtime::{
    paths::Platform,
    windows::{place, shell_minimum_size, Size},
};
use morrow_ipc_bridge::InvokeChannel;
use morrow_ipc_dispatcher::{Owner, Window as IpcWindow};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    cell::Cell,
    collections::HashMap,
    env, fs,
    io::{self, BufReader},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tao::{
    dpi::LogicalSize,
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
    http::{Method, Request, Response},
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
const RECEIPT_SMOKE: &str = include_str!("receipt-smoke.js");
const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const WRITER: &str = "morrow-startup-upgrade-fixture.exe";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";

fn read_asset(root: &Path, request: Request<Vec<u8>>) -> Option<(&'static str, Vec<u8>)> {
    let uri = request.uri();
    if request.method() != Method::GET
        || uri.scheme_str() != Some("morrow")
        || uri.authority()?.as_str() != "localhost"
        || (uri.query().is_some()
            && (uri.path() != "/renderer/index.html"
                || !matches!(
                    uri.query(),
                    Some("role=reader" | "role=compose" | "role=translate")
                )))
    {
        return None;
    }
    let path = Path::new(uri.path().strip_prefix('/')?);
    let mut parts = path.components();
    let Component::Normal(directory) = parts.next()? else {
        return None;
    };
    if !matches!(directory.to_str()?, "renderer" | "resources" | "shared")
        || !parts.all(|part| matches!(part, Component::Normal(_)))
    {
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
        "ttf"
            if uri.path() == "/renderer/vendor/pdfjs/standard_fonts/LiberationSans-Regular.ttf" =>
        {
            "font/ttf"
        }
        _ => return None,
    };
    Some((mime, fs::read(file).ok()?))
}

fn asset_response(root: &Path, request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let mut response = Response::builder();
    let body = if let Some((mime, bytes)) = read_asset(root, request) {
        response = response
            .header("Content-Type", mime)
            .header("X-Content-Type-Options", "nosniff")
            .header(
                "Content-Security-Policy",
                "frame-src 'none'; img-src 'self' data: blob:; form-action 'none'",
            );
        bytes
    } else {
        response = response.status(404);
        Vec::new()
    };
    response
        .body(Cow::Owned(body))
        .expect("fixed asset headers")
}

#[derive(Clone, Copy)]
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
}

enum HostEvent {
    Bridge(Source, Option<u64>, String),
    ReaderTitle(u64, String),
    ComposeLoad(u64, PageLoadEvent),
}

struct ReceiptWindow {
    generation: u64,
    webview: WebView,
    window: Window,
}

struct Reader {
    generation: u64,
    webview: WebView,
    window: Window,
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
    let builder = WebViewBuilder::new_with_web_context(context)
        .with_https_scheme(true)
        .with_browser_accelerator_keys(false)
        .with_devtools(false)
        .with_custom_protocol("morrow".into(), move |_, request| {
            asset_response(&root, request)
        })
        .with_initialization_script(preload)
        .with_navigation_handler(move |url| url == entry && (!receipt || !navigated.replace(true)))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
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
                if let Ok((id, body)) =
                    serde_json::from_str::<(Option<u64>, String)>(request.body())
                {
                    let _ = proxy.send_event(HostEvent::Bridge(source, id, body));
                }
            }
        })
        .with_url(entry.replacen("https://morrow.", "morrow://", 1));
    if receipt {
        builder.with_download_started_handler(|_, _| false).build(window)
    } else {
        builder.build(window)
    }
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

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: morrow-desktop-windows [RESOURCE_ROOT] [--smoke | --receipt-pdf-fixture | --dev-profile DIRECTORY | --isolated-mail-profile DIRECTORY | --writer-snapshot [--smoke]], or morrow-desktop-windows --startup-upgrade-fixture DIRECTORY [--smoke]";
    let executable = env::current_exe()?;
    let mut args = env::args_os().skip(1).peekable();
    let explicit_root = if args.peek().is_some_and(|arg| {
        arg != "--smoke"
            && arg != "--dev-profile"
            && arg != ISOLATED_MAIL_FLAG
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
    let upgrade = if args.next_if(|arg| arg == STARTUP_UPGRADE).is_some() {
        Some(PathBuf::from(args.next().ok_or(USAGE)?))
    } else {
        None
    };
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
    for (helper, required) in [(&templates, true), (&local_folders, packaged)] {
        if required && !helper.is_file() {
            return Err(format!(
                "Missing helper {}. Place it beside the launcher.",
                helper.display()
            )
            .into());
        }
    }

    let mut desktop = Desktop::new(templates, &root, mode)?;
    if writer {
        println!("Synthetic writer snapshot ready");
    }
    if let Some(directory) = upgrade {
        upgrade_fixture(&executable, &directory, smoke)?;
    }
    let mut event_loop = EventLoopBuilder::<HostEvent>::with_user_event().build();
    let bounds = place(
        &Value::Null,
        &Value::Null,
        Some(Size {
            width: 1160.0,
            height: 760.0,
        }),
    )
    .bounds;
    let minimum = shell_minimum_size(&bounds, Platform::Win32);
    let window = WindowBuilder::new()
        .with_title("Morrow Mail — native fixture")
        .with_inner_size(LogicalSize::new(bounds.width, bounds.height))
        .with_min_inner_size(LogicalSize::new(
            minimum["minWidth"].as_f64().expect("minimum width"),
            minimum["minHeight"].as_f64().expect("minimum height"),
        ))
        .build(&event_loop)?;
    let profile = tempfile::Builder::new()
        .prefix("morrow-webview2-")
        .tempdir()?;
    println!("WebView2 fixture profile: {}", profile.path().display());
    let mut context = WebContext::new(Some(profile.path().to_owned()));
    let proxy = event_loop.create_proxy();
    let writer_script;
    let smoke_script = if smoke && writer {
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
    let webview = build_webview(
        &mut context,
        &window,
        root.clone(),
        &preload,
        proxy.clone(),
        Source::Main,
    )?;
    let mut reader: Option<Reader> = None;
    let mut compose = ComposeWindows::default();
    let mut compose_windows = HashMap::<u64, ComposeWindow>::new();
    let mut translate = TranslateWindows::default();
    let mut translate_windows = HashMap::<u64, TranslateWindow>::new();
    let mut receipts = ReceiptWindows::default();
    let mut receipt = None;
    let open_receipt = |context: &mut WebContext,
                        target: &EventLoopWindowTarget<HostEvent>,
                        receipts: &mut ReceiptWindows|
     -> Result<ReceiptWindow, Box<dyn std::error::Error>> {
        let generation = receipts
            .start()
            .ok_or("A fixture receipt is already open")?;
        let opened = (|| {
            let window = WindowBuilder::new()
                .with_owner_window(window.hwnd())
                .with_title("Message PDF preview — synthetic fixture")
                .with_inner_size(LogicalSize::new(840, 680))
                .build(target)?;
            let webview = build_webview(
                context,
                &window,
                root.clone(),
                &preload,
                proxy.clone(),
                Source::ReceiptPdf(generation),
            )?;
            window.set_focus();
            Ok(ReceiptWindow {
                generation,
                webview,
                window,
            })
        })();
        if opened.is_err() {
            receipts.cancel(generation);
        }
        opened
    };
    if receipt_fixture {
        receipt = Some(open_receipt(&mut context, &event_loop, &mut receipts)?);
    }
    let close_receipt = |receipt: &mut Option<ReceiptWindow>, receipts: &mut ReceiptWindows| {
        if let Some(child) = receipt.take() {
            receipts.cancel(child.generation);
            drop(child);
        }
    };
    let mut shell_closed = false;
    let mut generation = 0;
    let mut smoke_readers_closed = 0;
    let close_reader = |reader: &mut Option<Reader>, desktop: &mut Desktop| {
        drop(reader.take());
        desktop.close_reader();
        window.set_focus();
        let _ = webview.focus();
    };
    println!("WebView2 Runtime: {}", wry::webview_version()?);
    let deadline = smoke.then(|| Instant::now() + Duration::from_secs(if receipt_smoke { 45 } else { 30 }));
    let mut result: Result<String, String> =
        Err("WebView2 window closed before smoke completed".to_owned());
    let exit_code = event_loop.run_return(|event, target, control| {
        *control = deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        if deadline.is_some_and(|time| Instant::now() >= time) {
            result = Err("WebView2 smoke timed out".into());
            *control = ControlFlow::Exit;
            return;
        }
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } if window_id == window.id() => {
                close_reader(&mut reader, &mut desktop);
                close_receipt(&mut receipt, &mut receipts);
                shell_closed = true;
                window.set_visible(false);
                if compose_windows.is_empty() && translate_windows.is_empty() {
                    *control = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                window_id,
                ..
            } if reader.as_ref().is_some_and(|child| child.window.id() == window_id) => {
                close_reader(&mut reader, &mut desktop);
            }
            Event::WindowEvent { event: WindowEvent::CloseRequested, window_id, .. } => {
                if receipt.as_ref().is_some_and(|child| child.window.id() == window_id) {
                    close_receipt(&mut receipt, &mut receipts);
                    window.set_focus();
                    let _ = webview.focus();
                    return;
                }
                let translate_id = translate_windows.iter()
                    .find(|(_, child)| child.window.id() == window_id)
                    .map(|(&id, _)| id);
                if let Some(id) = translate_id {
                    drop(translate_windows.remove(&id));
                    translate.remove(id);
                    if shell_closed && compose_windows.is_empty() && translate_windows.is_empty() {
                        *control = ControlFlow::Exit;
                    }
                    return;
                }
                if let Some(child) = compose_windows.values_mut().find(|child| child.window.id() == window_id) {
                    if let Err(error) = child.request_close() {
                        eprintln!("Unable to request fixture Compose close: {error}");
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
            Event::UserEvent(HostEvent::Bridge(source, id, body)) => {
                let origin = match source {
                    Source::Main if !shell_closed => Some(Origin::Main),
                    Source::Reader(generation)
                        if reader.as_ref().is_some_and(|child| child.generation == generation) => Some(Origin::Reader),
                    Source::Compose(id) if compose_windows.contains_key(&id) => Some(Origin::Compose(id)),
                    Source::Translate(id) if translate_windows.contains_key(&id) => None,
                    Source::ReceiptPdf(id) if receipts.status(id).is_some() => None,
                    _ => return,
                };
                if id == Some(0) {
                    if smoke && !matches!(source, Source::ReceiptPdf(_)) {
                        let outcome: Result<String, String> = serde_json::from_str(&body)
                            .unwrap_or_else(|_| Err("Invalid WebView2 smoke result".into()));
                        if matches!(source, Source::Reader(_)) && outcome.is_ok() {
                            close_reader(&mut reader, &mut desktop);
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
                let request: Value = serde_json::from_str(&body).unwrap_or_default();
                let channel = request["channel"].as_str().unwrap_or_default();
                let smoke_hook = smoke && id.is_some() && request["operation"] == "invoke"
                    && matches!((source, channel),
                        (Source::Main, "reader:smokeStatus")
                        | (Source::Main | Source::Compose(_), "compose:smokeWindow")
                        | (Source::Main | Source::Translate(_), "translate:smokeWindow"))
                    || receipt_smoke && id.is_some() && request["operation"] == "invoke"
                        && matches!((source, channel), (Source::Main, "receipt-pdf:smokeWindow"));
                let admission = if body.len() > 4096 && !large_request(channel) {
                    Err("Invalid bridge request")
                } else if smoke_hook {
                    Ok(None)
                } else {
                    admit(source.window(), id, &request).map(Some)
                };
                let unsupported = || json!({ "error": "Unsupported channel" });
                let mut close_translate = None;
                let mut cancel_receipt = false;
                let mut reply = match admission {
                    Err(error) => json!({ "error": error }),
                    Ok(Some(Owner::Compose)) => origin
                        .and_then(|origin| compose.reply(origin, &request))
                        .unwrap_or_else(unsupported),
                    Ok(Some(Owner::Translate)) => {
                        let origin = match source {
                            Source::Main | Source::Reader(_) => TranslateOrigin::Producer,
                            Source::Translate(id) => TranslateOrigin::Translate(id),
                            _ => TranslateOrigin::Other,
                        };
                        translate.reply(origin, &request).unwrap_or_else(unsupported)
                    }
                    Ok(Some(Owner::ReceiptPdf)) => {
                        let Source::ReceiptPdf(generation) = source else { return };
                        let command = InvokeChannel::try_from(channel).expect("routed receipt channel");
                        cancel_receipt = command == InvokeChannel::ReceiptPdfCancel;
                        json!({ "value": receipts.reply(generation, command).expect("current receipt") })
                    }
                    Ok(Some(Owner::Bus | Owner::Main | Owner::Reader)) => match origin {
                        Some(Origin::Main) => desktop.reply(&body),
                        Some(Origin::Reader) => desktop.reply_reader(&body),
                        Some(Origin::Compose(_)) => desktop.reply_compose(&body),
                        None => reply_translate_boot(&mut desktop, &request),
                    },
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
                    Ok(None) if channel == "receipt-pdf:smokeWindow" => {
                        let payload = &request["payload"];
                        if payload["open"] == true {
                            match open_receipt(&mut context, target, &mut receipts) {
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
                                let expected = json!(SAVE_UNAVAILABLE);
                                if let Err(error) = child.webview.evaluate_script(&format!("({exercise})({expected});")) {
                                    result = Err(error.to_string());
                                    *control = ControlFlow::Exit;
                                    return;
                                }
                            }
                            json!({ "value": child.and_then(|child| receipts.status(child.generation)) })
                        }
                    }
                    _ => unsupported(),
                };
                let response = reply.as_object_mut().expect("object reply");
                if let Some(info) = response.remove("openTranslate") {
                    if let Some(previous) = info["previous"].as_u64() {
                        drop(translate_windows.remove(&previous));
                    }
                    let translate_id = info["id"].as_u64().expect("Translate ID");
                    let title = info["title"].as_str().expect("Translate title");
                    let opened = (|| -> Result<TranslateWindow, Box<dyn std::error::Error>> {
                        let window = WindowBuilder::new()
                            .with_title(title)
                            .with_inner_size(LogicalSize::new(1100, 760))
                            .with_min_inner_size(LogicalSize::new(760, 480))
                            .build(target)?;
                        let webview = build_webview(
                            &mut context, &window, root.clone(), &preload, proxy.clone(),
                            Source::Translate(translate_id),
                        )?;
                        window.set_focus();
                        Ok(TranslateWindow { webview, window, smoke_status: "loading" })
                    })();
                    match opened {
                        Ok(child) => { translate_windows.insert(translate_id, child); }
                        Err(error) => {
                            eprintln!("Unable to open fixture Translate: {error}");
                            translate.remove(translate_id);
                            reply = serde_json::json!({ "error": OPEN_FAILED });
                        }
                    }
                } else if let Some(info) = response.remove("openCompose") {
                    let compose_id = info["id"].as_u64().expect("Compose ID");
                    let title = info["title"].as_str().expect("Compose title").to_owned();
                    let opened = (|| -> Result<ComposeWindow, Box<dyn std::error::Error>> {
                        let window = WindowBuilder::new()
                            .with_title(&title)
                            .with_inner_size(LogicalSize::new(1200, 900))
                            .with_min_inner_size(LogicalSize::new(720, 560))
                            .build(target)?;
                        let webview = build_webview(
                            &mut context, &window, root.clone(), &preload, proxy.clone(),
                            Source::Compose(compose_id),
                        )?;
                        window.set_focus();
                        Ok(ComposeWindow { webview, window, ready: false, close_requested: false })
                    })();
                    match opened {
                        Ok(child) => { compose_windows.insert(compose_id, child); }
                        Err(error) => {
                            compose.remove(compose_id);
                            reply = serde_json::json!({ "error": format!("Unable to open fixture Compose: {error}") });
                        }
                    }
                } else if response.remove("openReader").is_some() {
                    generation += 1;
                    let opened = (|| -> Result<Reader, Box<dyn std::error::Error>> {
                        let window = WindowBuilder::new()
                            .with_owner_window(window.hwnd())
                            .with_title("Message — Morrow Mail")
                            .with_inner_size(LogicalSize::new(900, 680))
                            .build(target)?;
                        let webview = build_webview(
                            &mut context, &window, root.clone(), &preload, proxy.clone(),
                            Source::Reader(generation),
                        )?;
                        window.set_focus();
                        Ok(Reader { generation, webview, window })
                    })();
                    match opened {
                        Ok(child) => reader = Some(child),
                        Err(error) => {
                            desktop.close_reader();
                            reply = serde_json::json!({ "error": format!("Unable to open fixture Reader: {error}") });
                        }
                    }
                }
                let response = reply.as_object_mut().expect("object reply");
                let title = response.remove("composeTitle");
                let close_id = response.remove("closeCompose").and_then(|id| id.as_u64());
                if let Some(update) = response.remove("translateUpdate") {
                    let target = update["id"].as_u64().and_then(|id| translate_windows.get(&id));
                    if let Some(child) = target {
                        let snapshot = &update["snapshot"];
                        let _ = child.webview.evaluate_script(&format!("window.__morrowFixtureTranslateUpdate({snapshot});"));
                    }
                }
                let reply_view = match source {
                    Source::Main => &webview,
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
                if let Some(id) = id {
                    let sync_status = reply.as_object_mut().and_then(|reply| reply.remove("syncStatus"));
                    let mut script = format!("window.__morrowFixtureReply({id}, {reply});");
                    if let Some(data) = sync_status {
                        script.push_str(&format!("window.__morrowFixtureSyncStatus({data});"));
                    }
                    if let Err(error) = reply_view.evaluate_script(&script) {
                        result = Err(error.to_string());
                        *control = ControlFlow::Exit;
                    }
                }
                if cancel_receipt {
                    close_receipt(&mut receipt, &mut receipts);
                    window.set_focus();
                    let _ = webview.focus();
                }
                if let Some(id) = close_translate {
                    drop(translate_windows.remove(&id));
                    translate.remove(id);
                }
                if let Some(id) = close_id {
                    drop(compose_windows.remove(&id));
                    compose.remove(id);
                    if shell_closed && compose_windows.is_empty() && translate_windows.is_empty() {
                        *control = ControlFlow::Exit;
                    }
                }
            }
            _ => {}
        }
    });
    drop(receipt);
    drop(translate_windows);
    drop(compose_windows);
    drop(reader);
    drop(webview);
    drop(window);
    drop(context);

    let (fixture_reads, rust_reads) = desktop.counts();
    if exit_code != 0 {
        return Err(format!("Native window exited with status {exit_code}").into());
    }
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
    Ok(())
}
