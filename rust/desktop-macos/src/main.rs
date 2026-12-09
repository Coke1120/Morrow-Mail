#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/compose.rs"]
mod compose;
#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
mod live;
#[path = "../../startup-upgrade-fixture/src/run_directory.rs"]
mod run_directory;
mod single_instance;
#[path = "../../desktop-fixture/startup_upgrade.rs"]
mod startup_upgrade;
#[path = "../../desktop-fixture/templates.rs"]
mod templates;
#[path = "../../desktop-fixture/translate.rs"]
mod translate;

use compose::{ComposeWindows, Origin, MAX_COMPOSE_BYTES};
use dev_profile::{LaunchMode, ISOLATED_MAIL_FLAG, WRITER_SNAPSHOT_FLAG};
use live::{LiveProfile, WindowKind};
use morrow_desktop_runtime::{
    live_core::async_ipc::{is_slow_spoke_channel, SpokePool, MAX_SPOKE_WORKERS},
    quit::{
        prompt as build_quit_prompt, QuitChoice as RuntimeQuitChoice, QuitPromptHandshake,
        QuitResolution,
    },
    windows::{place, Size},
};
use morrow_ipc_bridge::EventChannel;
use morrow_ipc_dispatcher::{
    dedicated::{
        classify_payload, parse_quit_scheduled_choice, parse_quit_scheduled_shown,
        QuitChoice as DedicatedQuitChoice,
    },
    max_payload_bytes, normalize_error, route,
    session::WindowKey,
    Operation, Owner, Rejection, Window,
};
use serde_json::{json, Value};
use single_instance::{acquire_or_handoff, AcquireOutcome, SingleInstanceGuard};
use startup_upgrade::acknowledge_batches;
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};
use templates::Desktop;
use translate::{reply_translate_boot, TranslateOrigin, TranslateWindows};

const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const LIVE_PROFILE: &str = "--live-profile";
const DEFAULT_LIVE_SMOKE: &str = "--default-live-smoke";
const LIVE_SMOKE_FLAG: &str = "--live-smoke";
const UPGRADE_WRITER: &str = "morrow-startup-upgrade-fixture";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";

#[allow(clippy::large_enum_variant)]
enum Backend {
    Fixture(Desktop),
    Live(Box<LiveProfile>),
}

#[derive(serde::Deserialize)]
#[serde(tag = "source", content = "request", rename_all = "camelCase")]
enum HostRequest {
    Main(Value),
    Reader(Value),
    AiSetup(Value),
    ReaderClosed,
    Compose {
        id: u64,
        body: Value,
    },
    ComposeClosed(u64),
    Translate {
        id: u64,
        body: Value,
    },
    TranslateClosed(u64),
    ReceiptPdf(Value),
    PlaceWindow {
        #[serde(default)]
        kind: Option<WindowKind>,
        width: f64,
        height: f64,
        displays: Value,
    },
    SaveWindowState {
        kind: WindowKind,
        patch: Value,
    },
    #[serde(rename_all = "camelCase")]
    PrepareReceiptPdf {
        account_id: String,
        email_id: String,
        presentation: String,
    },
    #[serde(rename_all = "camelCase")]
    StartReceiptPreview {
        byte_len: usize,
    },
    CancelReceiptPreview,
    OpenUrl {
        url: Option<String>,
    },
    OpenExternalLink {
        url: Option<String>,
    },
    BeforeQuit,
    #[serde(rename_all = "camelCase")]
    QuitPromptTimeout {
        nonce: String,
    },
    ConfirmQuitAnyway,
    SmokeClipboard,
    SmokeExternalUrls,
    SmokeNotifications,
    SmokeSecretsService,
    #[serde(rename_all = "camelCase")]
    NotificationSupport {
        supported: bool,
    },
    #[serde(rename_all = "camelCase")]
    NotificationDeliveryResult {
        ok: bool,
        #[serde(default)]
        unsupported: bool,
    },
    #[serde(rename_all = "camelCase")]
    NotificationClicked {
        id: String,
    },
}

fn dispatch_subscription(
    window: Window,
    body: &Value,
    backend: &mut BackendRef<'_>,
    key: WindowKey,
) -> Option<Value> {
    let op = body.get("operation").and_then(Value::as_str)?;
    if !matches!(op, "subscribe" | "unsubscribe" | "navigate") {
        return None;
    }
    let body_len = serde_json::to_vec(body).map_or(usize::MAX, |v| v.len());
    if body_len > morrow_ipc_dispatcher::DEFAULT_MAX_PAYLOAD_BYTES {
        return Some(json!({ "error": "Invalid bridge request" }));
    }
    Some(match backend {
        BackendRef::Live(live) => live.reply_for_key(key, body),
        BackendRef::Fixture(_) => match op {
            "subscribe" => {
                let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
                if matches!(
                    window,
                    Window::Main | Window::Reader | Window::Compose | Window::Translate
                ) && EventChannel::try_from(channel).is_ok()
                {
                    json!({ "value": { "subscriptionId": 1 } })
                } else {
                    json!({ "error": "Unsupported channel" })
                }
            }
            "unsubscribe" | "navigate" => json!({ "value": true }),
            _ => unreachable!(),
        },
    })
}

fn dispatch(window: Window, body: &Value, handle: impl FnOnce(Owner, &str) -> Value) -> Value {
    let Some(channel) = body["channel"]
        .as_str()
        .filter(|channel| channel.len() <= 180)
    else {
        return json!({ "error": "Unsupported channel" });
    };
    let body_len = serde_json::to_vec(body).map_or(usize::MAX, |v| v.len());
    if body_len > max_payload_bytes(channel) {
        return json!({ "error": "Invalid bridge request" });
    }
    let Ok(operation) = serde_json::from_value::<Operation>(body["operation"].clone()) else {
        return json!({ "error": "Invalid bridge request" });
    };
    let payload = match body.get("payload") {
        None | Some(Value::Null) => classify_payload(channel, None, 0),
        Some(value) => classify_payload(channel, Some(value), 1),
    };
    let payload = match payload {
        Ok(p) => p,
        Err(Rejection::InvalidPayload) => return json!({ "error": "Invalid payload" }),
        Err(Rejection::UnsupportedChannel) => return json!({ "error": "Unsupported channel" }),
    };
    match route(window, operation, channel, payload) {
        Ok(Owner::Event) => json!({ "value": EventChannel::try_from(channel).is_ok() }),
        Ok(owner) => {
            let mut reply = handle(owner, channel);
            if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
                reply["value"] = json!(normalize_error(&reply["value"]["error"]));
            }
            reply
        }
        Err(Rejection::InvalidPayload) => json!({ "error": "Invalid payload" }),
        Err(Rejection::UnsupportedChannel) => json!({ "error": "Unsupported channel" }),
    }
}

#[allow(dead_code)]
fn serve(
    desktop: &mut Desktop,
    input: impl BufRead,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let mut compose = ComposeWindows::default();
    let mut translate = TranslateWindows::default();
    let mut backend = BackendRef::Fixture(desktop);
    let shared_output: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(output)));
    serve_loop(
        &mut backend,
        &mut compose,
        &mut translate,
        false,
        input,
        shared_output,
    )
}

enum BackendRef<'a> {
    Fixture(&'a mut Desktop),
    Live(&'a mut LiveProfile),
}

fn write_reply(
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
    request_id: Option<u64>,
    mut response: Value,
) -> io::Result<()> {
    if let Some(id) = request_id {
        if let Some(obj) = response.as_object_mut() {
            obj.insert("requestId".to_owned(), json!(id));
        }
    }
    let mut guard = output
        .lock()
        .map_err(|_| io::Error::other("Host reply pipe poisoned"))?;
    writeln!(guard, "{response}")?;
    guard.flush()
}

fn spawn_live_slow_if_needed(
    spoke_pool: &SpokePool,
    output: &Arc<Mutex<Box<dyn Write + Send>>>,
    request_id: Option<u64>,
    live: &LiveProfile,
    window: Window,
    key: WindowKey,
    body: &Value,
) -> Option<Value> {
    if !is_slow_spoke_channel(window, body) {
        return None;
    }
    let live_bg = live.clone();
    let out_bg = Arc::clone(output);
    let body_bg = body.clone();
    if let Err(err) = spoke_pool.spawn(move || {
        let mut reply = live_bg.reply_for_key(key, &body_bg);
        if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
            reply["value"] = json!(normalize_error(&reply["value"]["error"]));
        }
        let _ = write_reply(&out_bg, request_id, reply);
    }) {
        return Some(json!({ "error": err }));
    }
    Some(Value::Null)
}

#[derive(Default)]
struct QuitGuard {
    confirmed: bool,
    handshake: Option<QuitPromptHandshake>,
}

fn write_host_action(output: &Arc<Mutex<Box<dyn Write + Send>>>, frame: Value) -> io::Result<()> {
    let mut guard = output
        .lock()
        .map_err(|_| io::Error::other("Host reply pipe poisoned"))?;
    writeln!(guard, "{frame}")?;
    guard.flush()
}

fn handle_before_quit(backend: &mut BackendRef<'_>, quit_guard: &mut QuitGuard) -> Value {
    if quit_guard.confirmed {
        return json!({ "value": { "allowQuit": true } });
    }
    let BackendRef::Live(live) = backend else {
        return json!({ "value": { "allowQuit": true } });
    };
    if quit_guard.handshake.is_some() {
        return json!({ "value": { "allowQuit": false, "alreadyPending": true } });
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
        return json!({ "value": { "allowQuit": true } });
    };
    let Ok(nonce) = single_instance::random_hex(16) else {
        return json!({ "error": "Unable to generate quit prompt nonce" });
    };
    let Ok(handshake) = QuitPromptHandshake::start(nonce.clone()) else {
        return json!({ "error": "Unable to start quit prompt handshake" });
    };
    let mut prompt_val = match serde_json::to_value(&prompt) {
        Ok(val) => val,
        Err(_) => return json!({ "error": "Unable to serialize quit prompt" }),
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
    json!({
        "value": {
            "allowQuit": false,
            "prompt": prompt_val,
        }
    })
}

struct DispatchCtx<'a, 'b> {
    backend: &'a mut BackendRef<'b>,
    compose: &'a mut ComposeWindows,
    translate: &'a mut TranslateWindows,
    quit_guard: &'a mut QuitGuard,
    spoke_pool: &'a SpokePool,
    output: &'a Arc<Mutex<Box<dyn Write + Send>>>,
    smoke: bool,
}

fn try_dispatch_window(
    window: Window,
    key: WindowKey,
    body: &Value,
    request_id: Option<u64>,
    ctx: &mut DispatchCtx<'_, '_>,
) -> Option<Value> {
    if let Some(sub_reply) = dispatch_subscription(window, body, ctx.backend, key) {
        return Some(sub_reply);
    }
    let mut deferred = false;
    let reply = dispatch(window, body, |owner, channel| {
        if window == Window::Main && owner == Owner::Main {
            if channel == "app:quitScheduledShown" {
                if let Ok(nonce) =
                    parse_quit_scheduled_shown(body.get("payload").unwrap_or(&Value::Null))
                {
                    if let Some(hs) = ctx.quit_guard.handshake.as_mut() {
                        let _ = hs.on_shown(&nonce);
                    }
                }
                return json!({ "value": Value::Null });
            }
            if channel == "app:quitScheduledChoice" {
                if let Ok((nonce, choice)) =
                    parse_quit_scheduled_choice(body.get("payload").unwrap_or(&Value::Null))
                {
                    let rt_choice = match choice {
                        DedicatedQuitChoice::Quit => RuntimeQuitChoice::Quit,
                        DedicatedQuitChoice::Stay => RuntimeQuitChoice::Stay,
                        DedicatedQuitChoice::View => RuntimeQuitChoice::View,
                    };
                    if let Some(hs) = ctx.quit_guard.handshake.as_mut() {
                        if let Some(res) = hs.on_choice(&nonce, rt_choice) {
                            ctx.quit_guard.handshake = None;
                            if res == QuitResolution::Quit {
                                ctx.quit_guard.confirmed = true;
                                let _ = write_host_action(
                                    ctx.output,
                                    json!({ "hostAction": "terminateNow" }),
                                );
                            }
                        }
                    }
                }
                return json!({ "value": Value::Null });
            }
        }
        let allow_main_draft_epoch = !ctx.smoke && matches!(ctx.backend, BackendRef::Live(_));
        let local = match (window, owner) {
            (Window::Main, Owner::Translate) => {
                ctx.translate.reply(TranslateOrigin::Producer, body)
            }
            (Window::Main, Owner::Compose) => ctx.compose.reply_with_live_draft_authority(
                Origin::Main,
                body,
                allow_main_draft_epoch,
            ),
            (Window::Reader, Owner::Translate) => {
                ctx.translate.reply(TranslateOrigin::Producer, body)
            }
            (Window::Reader, Owner::Compose) => {
                ctx.compose
                    .reply_with_live_draft_authority(Origin::Reader, body, false)
            }
            (Window::Compose, Owner::Compose) => {
                if let WindowKey::Compose(id) = key {
                    ctx.compose.reply(Origin::Compose(id), body)
                } else {
                    None
                }
            }
            (Window::Compose, Owner::Translate) => {
                ctx.translate.reply(TranslateOrigin::Other, body)
            }
            (Window::Translate, Owner::Translate) => {
                if let WindowKey::Translate(id) = key {
                    ctx.translate.reply(TranslateOrigin::Translate(id), body)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(reply) = local {
            return reply;
        }
        match ctx.backend {
            BackendRef::Fixture(desktop) => match window {
                Window::Main => desktop.reply(&body.to_string()),
                Window::Reader => desktop.reply_reader(&body.to_string()),
                Window::AiSetup => json!({ "error": "Unsupported in fixture mode" }),
                Window::Compose => desktop.reply_compose(&body.to_string()),
                Window::Translate => reply_translate_boot(desktop, body),
                Window::ReceiptPdf => json!({ "error": "Unsupported channel" }),
            },
            BackendRef::Live(live) => {
                if let Some(status) = spawn_live_slow_if_needed(
                    ctx.spoke_pool,
                    ctx.output,
                    request_id,
                    live,
                    window,
                    key,
                    body,
                ) {
                    if status.is_null() {
                        deferred = true;
                    }
                    return status;
                }
                live.reply_for_key(key, body)
            }
        }
    });
    if deferred {
        None
    } else {
        Some(reply)
    }
}

fn serve_loop(
    backend: &mut BackendRef<'_>,
    compose: &mut ComposeWindows,
    translate: &mut TranslateWindows,
    smoke: bool,
    input: impl BufRead,
    output: Arc<Mutex<Box<dyn Write + Send>>>,
) -> io::Result<()> {
    let mut spoke_pool = SpokePool::new(MAX_SPOKE_WORKERS);
    let mut quit_guard = QuitGuard::default();
    for request in input.lines() {
        let request = request?;
        let raw_value = serde_json::from_str::<Value>(&request).ok();
        let request_id = raw_value
            .as_ref()
            .and_then(|val| val.get("requestId"))
            .and_then(Value::as_u64);
        let parsed = raw_value.and_then(|val| serde_json::from_value::<HostRequest>(val).ok());
        let response = match parsed {
            Some(HostRequest::Main(body)) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                };
                let Some(reply) =
                    try_dispatch_window(Window::Main, WindowKey::Main, &body, request_id, &mut ctx)
                else {
                    continue;
                };
                reply
            }
            Some(HostRequest::Reader(body)) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                };
                let Some(reply) = try_dispatch_window(
                    Window::Reader,
                    WindowKey::Reader(1),
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::AiSetup(body)) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                };
                let Some(reply) = try_dispatch_window(
                    Window::AiSetup,
                    WindowKey::AiSetup,
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::Compose { id, body }) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                };
                let Some(reply) = try_dispatch_window(
                    Window::Compose,
                    WindowKey::Compose(id),
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::Translate { id, body }) if request.len() <= MAX_COMPOSE_BYTES => {
                let mut ctx = DispatchCtx {
                    backend,
                    compose,
                    translate,
                    quit_guard: &mut quit_guard,
                    spoke_pool: &spoke_pool,
                    output: &output,
                    smoke,
                };
                let Some(reply) = try_dispatch_window(
                    Window::Translate,
                    WindowKey::Translate(id),
                    &body,
                    request_id,
                    &mut ctx,
                ) else {
                    continue;
                };
                reply
            }
            Some(HostRequest::ReceiptPdf(body)) => {
                dispatch(Window::ReceiptPdf, &body, |owner, channel| match owner {
                    Owner::ReceiptPdf => match backend {
                        BackendRef::Fixture(_) => json!({ "pdfAction": channel }),
                        BackendRef::Live(live) => live.reply_receipt_pdf(channel),
                    },
                    _ => json!({ "error": "Unsupported channel" }),
                })
            }
            Some(HostRequest::PlaceWindow {
                kind,
                width,
                height,
                displays,
            }) => match backend {
                BackendRef::Fixture(_) => {
                    json!({ "value": place(&Value::Null, &displays, Some(Size { width, height })) })
                }
                BackendRef::Live(live) => {
                    live.place_window(kind.unwrap_or(WindowKind::Other), width, height, &displays)
                }
            },
            Some(HostRequest::SaveWindowState { kind, patch }) => match backend {
                BackendRef::Fixture(_) => json!({ "value": Value::Null }),
                BackendRef::Live(live) => live.save_window_state(kind, &patch),
            },
            Some(HostRequest::PrepareReceiptPdf {
                account_id,
                email_id,
                presentation,
            }) => match backend {
                BackendRef::Fixture(_) => json!({ "error": "Unsupported in fixture mode" }),
                BackendRef::Live(live) => {
                    live.prepare_receipt_pdf(&account_id, &email_id, &presentation)
                }
            },
            Some(HostRequest::StartReceiptPreview { byte_len }) => match backend {
                BackendRef::Fixture(_) => json!({ "value": { "id": 1 } }),
                BackendRef::Live(live) => live.start_receipt_preview(byte_len),
            },
            Some(HostRequest::CancelReceiptPreview) => {
                if let BackendRef::Live(live) = backend {
                    live.cancel_receipt_preview();
                }
                json!({ "value": null })
            }
            Some(HostRequest::OpenUrl { url }) => match backend {
                BackendRef::Fixture(_) => {
                    json!({ "error": "That local message link is unavailable." })
                }
                BackendRef::Live(live) => live.open_local_link_url(url.as_deref()),
            },
            Some(HostRequest::OpenExternalLink { url }) => {
                let raw = url.as_deref().unwrap_or("");
                match backend {
                    BackendRef::Fixture(_) => {
                        match morrow_ipc_dispatcher::spoke::validate_external_url(raw) {
                            Ok(_) => json!({ "value": true }),
                            Err(err) => json!({ "error": err }),
                        }
                    }
                    BackendRef::Live(live) => match live.open_external_url(raw) {
                        Ok(_) => json!({ "value": true }),
                        Err(err) => json!({ "error": err }),
                    },
                }
            }
            Some(HostRequest::BeforeQuit) => handle_before_quit(backend, &mut quit_guard),
            Some(HostRequest::QuitPromptTimeout { nonce }) => {
                if quit_guard
                    .handshake
                    .as_mut()
                    .is_some_and(|hs| hs.nonce() == nonce && hs.on_timeout().is_some())
                {
                    quit_guard.handshake = None;
                }
                json!({ "value": true })
            }
            Some(HostRequest::ConfirmQuitAnyway) => {
                quit_guard.handshake = None;
                quit_guard.confirmed = true;
                json!({ "value": true })
            }
            Some(HostRequest::SmokeClipboard) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.smoke_clipboard_text() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::SmokeExternalUrls) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.smoke_external_urls() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::SmokeNotifications) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.smoke_mail_notifications() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::SmokeSecretsService) if smoke => match backend {
                BackendRef::Live(live) => json!({ "value": live.secrets_service() }),
                BackendRef::Fixture(_) => json!({ "error": "Unsupported channel" }),
            },
            Some(HostRequest::NotificationSupport { supported }) => {
                if let BackendRef::Live(live) = backend {
                    live.set_notifications_supported(supported);
                }
                json!({ "value": true })
            }
            Some(HostRequest::NotificationDeliveryResult { ok, unsupported }) => {
                if let BackendRef::Live(live) = backend {
                    live.record_notification_delivery_result(ok, unsupported);
                }
                json!({ "value": true })
            }
            Some(HostRequest::NotificationClicked { id }) => {
                let matched = match backend {
                    BackendRef::Live(live) => live.activate_notification(&id),
                    BackendRef::Fixture(_) => false,
                };
                json!({ "value": matched })
            }
            Some(HostRequest::TranslateClosed(id)) => {
                translate.remove(id);
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::Translate(id));
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::ReaderClosed) => {
                match backend {
                    BackendRef::Fixture(desktop) => desktop.close_reader(),
                    BackendRef::Live(live) => live.close_reader(),
                }
                serde_json::json!({ "value": null })
            }
            Some(HostRequest::ComposeClosed(id)) => {
                compose.remove(id);
                if let BackendRef::Live(live) = backend {
                    live.close_window(WindowKey::Compose(id));
                }
                serde_json::json!({ "value": null })
            }
            _ => serde_json::json!({ "error": "Invalid bridge request" }),
        };
        write_reply(&output, request_id, response)?;
    }
    spoke_pool.shutdown();
    Ok(())
}

fn upgrade_fixture(directory: &Path, bundle: Option<&Path>, smoke: bool) -> io::Result<()> {
    let (binary, owner) = match bundle {
        Some(macos) => (
            macos.join(UPGRADE_WRITER),
            run_directory::packaged(directory)?,
        ),
        None => {
            let target = Path::new(env!("CARGO_MANIFEST_DIR"))
                .canonicalize()?
                .with_file_name("startup-upgrade-fixture")
                .join("target");
            let owner = run_directory::source(directory, &target)?;
            (target.join("debug").join(UPGRADE_WRITER), owner)
        }
    };
    run_directory::check_backup(directory, &owner)?;
    if binary.canonicalize().ok().as_deref() != Some(binary.as_path())
        || !fs::symlink_metadata(&binary)?.is_file()
    {
        return Err(io::Error::other(format!(
            "Expected the canonical startup-upgrade fixture writer at {}",
            binary.display()
        )));
    }
    let handshake = smoke && env::var_os(PRECOMMIT).is_some_and(|value| value == "1");
    let mut command = Command::new(binary);
    command.current_dir(directory).env_clear();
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

fn split_url_scheme(arg: &str) -> Option<&str> {
    if arg.starts_with('/') || arg.starts_with('.') || arg.starts_with('-') {
        return None;
    }
    let colon = arg.find(':')?;
    let scheme = &arg[..colon];
    let valid_scheme = !scheme.is_empty()
        && scheme.as_bytes()[0].is_ascii_alphabetic()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    valid_scheme.then_some(scheme)
}

trait GuardedChild {
    type Status;
    fn kill_child(&mut self) -> io::Result<()>;
    fn wait_child(&mut self) -> io::Result<Self::Status>;
}

impl GuardedChild for std::process::Child {
    type Status = std::process::ExitStatus;

    fn kill_child(&mut self) -> io::Result<()> {
        self.kill()
    }

    fn wait_child(&mut self) -> io::Result<Self::Status> {
        self.wait()
    }
}

struct ChildGuard<T: GuardedChild>(Option<T>);

impl<T: GuardedChild> ChildGuard<T> {
    fn new(child: T) -> Self {
        Self(Some(child))
    }

    fn kill(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill_child();
        }
    }

    fn wait(&mut self) -> io::Result<T::Status> {
        let mut child = self.0.take().expect("child already waited");
        child.wait_child()
    }
}

impl<T: GuardedChild> Drop for ChildGuard<T> {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill_child();
            let _ = child.wait_child();
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: morrow-desktop-macos [REPO_ROOT] [--smoke | --dev-profile DIRECTORY | --isolated-mail-profile DIRECTORY | --live-profile DIRECTORY [--smoke] | --default-live-smoke | --live-smoke | --writer-snapshot [--smoke] | --startup-upgrade-fixture DIRECTORY [--smoke]] (REPO_ROOT required outside a bundle)";
    let executable = env::current_exe()?.canonicalize()?;
    let bundle_dir = executable
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"));
    let mut startup_links = Vec::new();
    let mut filtered_args = Vec::new();
    for raw in env::args_os().skip(1) {
        if let Some(text) = raw.to_str() {
            if bundle_dir.is_some() && text.starts_with("-psn_") {
                continue;
            }
            if let Some(scheme) = split_url_scheme(text) {
                if scheme.eq_ignore_ascii_case("morrow-message") && startup_links.len() < 8 {
                    startup_links.push(text.to_owned());
                }
                continue;
            }
        }
        filtered_args.push(raw);
    }
    let mut args = filtered_args.into_iter().peekable();
    let root = if args.peek().is_some_and(|arg| {
        arg != "--smoke"
            && arg != "--dev-profile"
            && arg != ISOLATED_MAIL_FLAG
            && arg != LIVE_PROFILE
            && arg != DEFAULT_LIVE_SMOKE
            && arg != LIVE_SMOKE_FLAG
            && arg != WRITER_SNAPSHOT_FLAG
            && arg != STARTUP_UPGRADE
    }) {
        args.next().map(PathBuf::from)
    } else {
        bundle_dir.map(|dir| dir.join("../Resources"))
    };

    let (mut backend, smoke, writer) = if args.next_if(|arg| arg == LIVE_PROFILE).is_some() {
        let dir = PathBuf::from(args.next().ok_or(USAGE)?);
        let smoke = match args.next().as_deref() {
            None => false,
            Some(flag) if flag == "--smoke" && args.next().is_none() => true,
            _ => return Err(USAGE.into()),
        };
        let live = LiveProfile::new_with_mode(dir, smoke)?;
        (Backend::Live(Box::new(live)), smoke, false)
    } else if args
        .next_if(|arg| arg == DEFAULT_LIVE_SMOKE || arg == LIVE_SMOKE_FLAG)
        .is_some()
    {
        if args.next().is_some() {
            return Err(USAGE.into());
        }
        let dir = live::resolve_default_profile_dir()?;
        let live = LiveProfile::new_default(dir, true)?;
        (Backend::Live(Box::new(live)), true, false)
    } else if args.peek().is_none() {
        let dir = live::resolve_default_profile_dir()?;
        let live = LiveProfile::new_default(dir, false)?;
        (Backend::Live(Box::new(live)), false, false)
    } else {
        let upgrade = if args.next_if(|arg| arg == STARTUP_UPGRADE).is_some() {
            Some(PathBuf::from(args.next().ok_or(USAGE)?))
        } else {
            None
        };
        let mode = LaunchMode::parse(args).ok_or(USAGE)?;
        if upgrade.is_some()
            && matches!(
                mode,
                LaunchMode::DevProfile(_)
                    | LaunchMode::IsolatedMail(_)
                    | LaunchMode::WriterSnapshot { .. }
            )
        {
            return Err(USAGE.into());
        }
        let writer = matches!(mode, LaunchMode::WriterSnapshot { .. });
        if writer && bundle_dir.is_some() {
            return Err(USAGE.into());
        }
        let smoke = matches!(
            mode,
            LaunchMode::Smoke | LaunchMode::WriterSnapshot { smoke: true }
        );
        let root_check = root.as_deref().ok_or(USAGE)?.canonicalize()?;
        let templates = executable.with_file_name("morrow-template-list");
        if !templates.is_file() {
            return Err("Build both binaries in rust/desktop-macos".into());
        }
        let desktop = Desktop::new(templates, &root_check, mode)?;
        if let Some(directory) = upgrade {
            upgrade_fixture(&directory, bundle_dir, smoke)?;
        }
        (Backend::Fixture(desktop), smoke, writer)
    };

    let root = root.ok_or(USAGE)?.canonicalize()?;
    if !root.join("renderer/features-catalog.js").is_file() {
        return Err("Generate the features catalog before opening the renderer".into());
    }

    #[derive(Default)]
    struct HandoffPipe {
        pipe: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
        queued_activations: Vec<Vec<String>>,
    }

    fn filter_message_links(args: &[String]) -> Vec<String> {
        args.iter()
            .filter(|arg| {
                split_url_scheme(arg)
                    .is_some_and(|scheme| scheme.eq_ignore_ascii_case("morrow-message"))
            })
            .take(8)
            .cloned()
            .collect()
    }

    let handoff_pipe = Arc::new(Mutex::new(HandoffPipe::default()));
    let mut _instance_guard: Option<SingleInstanceGuard> = None;
    let mut data_store_uuid: Option<String> = None;
    if let Backend::Live(ref live) = backend {
        if !smoke {
            let si_pipe = Arc::clone(&handoff_pipe);
            match acquire_or_handoff(live.directory(), &startup_links, move |args| {
                let urls = filter_message_links(&args);
                let frame = json!({
                    "hostAction": "activateApp",
                    "urls": urls,
                });
                if let Ok(mut slot) = si_pipe.lock() {
                    if let Some(ref pipe) = slot.pipe {
                        let _ = write_host_action(pipe, frame);
                    } else if slot.queued_activations.len() < 8 {
                        slot.queued_activations.push(urls);
                    }
                }
            })? {
                AcquireOutcome::Primary(guard) => {
                    _instance_guard = Some(guard);
                }
                AcquireOutcome::SecondaryForwarded => return Ok(()),
            }
            data_store_uuid = Some(live::website_data_store_uuid(live.directory())?);
        }
    }

    let adapter = match bundle_dir {
        Some(dir) => dir.join("morrow-webview"),
        None => PathBuf::from(concat!(env!("OUT_DIR"), "/morrow-webview")),
    };
    let mut host = Command::new(adapter);
    host.arg(&root).stdin(Stdio::piped()).stdout(Stdio::piped());
    if smoke {
        host.arg(if matches!(backend, Backend::Live(_)) {
            "--live-smoke"
        } else if writer {
            "--writer-smoke"
        } else {
            "--smoke"
        });
    } else if matches!(backend, Backend::Live(_)) {
        host.arg("--live");
        if let Some(ref uuid) = data_store_uuid {
            host.arg("--data-store-id").arg(uuid);
        }
    }
    if startup_links.len() == 1 {
        host.arg(&startup_links[0]);
    } else if startup_links.len() > 1 {
        host.arg("morrow-message://invalid-multiple");
    }
    let mut child = host.spawn()?;
    if writer {
        println!("Synthetic writer snapshot ready");
    }
    let requests = BufReader::new(child.stdout.take().expect("piped host stdout"));
    let replies: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(
        child.stdin.take().expect("piped host stdin"),
    )));
    if let Ok(mut slot) = handoff_pipe.lock() {
        slot.pipe = Some(Arc::clone(&replies));
        for urls in slot.queued_activations.drain(..) {
            let _ = write_host_action(
                &replies,
                json!({ "hostAction": "activateApp", "urls": urls }),
            );
        }
    }
    let mut host = ChildGuard::new(child);
    let served = {
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend_ref = match &mut backend {
            Backend::Fixture(desktop) => BackendRef::Fixture(desktop),
            Backend::Live(live) => {
                live.attach_window_pipe(Arc::clone(&replies));
                if !smoke {
                    live.attach_host_pipe(Arc::clone(&replies));
                    let event_live = live.clone();
                    let event_pipe = Arc::clone(&replies);
                    live.set_event_wake(move || {
                        for (key, batch) in event_live.drain_all_events() {
                            if batch.is_empty() {
                                continue;
                            }
                            let (window_target, window_id) = match key {
                                WindowKey::Main => ("main", None),
                                WindowKey::Reader(_) => ("reader", None),
                                WindowKey::Compose(id) => ("compose", Some(id)),
                                WindowKey::Translate(id) => ("translate", Some(id)),
                                WindowKey::AiSetup | WindowKey::ReceiptPdf(_) => continue,
                            };
                            let frame = json!({
                                "hostAction": "deliverEvents",
                                "windowTarget": window_target,
                                "windowId": window_id,
                                "events": batch,
                            });
                            if let Ok(mut guard) = event_pipe.lock() {
                                let _ = writeln!(guard, "{frame}");
                                let _ = guard.flush();
                            }
                        }
                    });
                }
                BackendRef::Live(live)
            }
        };
        serve_loop(
            &mut backend_ref,
            &mut compose,
            &mut translate,
            smoke,
            requests,
            replies,
        )
    };
    if served.is_err() {
        host.kill();
    }
    let status = host.wait()?;
    served?;
    match &backend {
        Backend::Fixture(desktop) => {
            let (fixture_reads, rust_reads) = desktop.counts();
            if !status.success() || (smoke && !writer && (rust_reads != 4 || fixture_reads == 0)) {
                return Err(io::Error::other(format!(
                    "Native check failed (status={status}, fixture={}, Rust={})",
                    fixture_reads, rust_reads
                ))
                .into());
            }
            println!(
                "WKWebView closed; fixture replies={}, Rust Templates replies={}",
                fixture_reads, rust_reads
            );
        }
        Backend::Live(live) => {
            let live_reads = live.counts();
            if !status.success() || (smoke && live_reads == 0) {
                return Err(io::Error::other(format!(
                    "Native live check failed (status={status}, live={live_reads})"
                ))
                .into());
            }
            println!("WKWebView closed; live Rust replies={live_reads}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_public_error_envelope_without_changing_transport_errors() {
        let request = json!({ "operation": "invoke", "channel": "mail:previewAttachmentData" });
        let envelope = dispatch(Window::Reader, &request, |_, _| {
            json!({ "value": { "success": false, "error": {
                "code": "invalid_attachment", "message": "Attachment unavailable"
            } } })
        });
        assert_eq!(
            envelope,
            json!({ "value": { "success": false, "error": {
                "code": "invalid_attachment", "message": "Attachment unavailable",
                "status": 0, "retryable": false
            } } })
        );
        let rejection = dispatch(
            Window::Reader,
            &request,
            |_, _| json!({ "error": "Unsupported channel" }),
        );
        assert_eq!(rejection, json!({ "error": "Unsupported channel" }));
    }

    #[test]
    fn serve_loop_flushes_open_external_url_sideband_frame_before_dispatch_returns() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let s = String::from_utf8_lossy(&line).into_owned();
                    self.tx
                        .send(s)
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('acc-1', 'a@example.invalid', 'A', 'google');",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let live = LiveProfile::new_native_pipe_for_test(dir.path().to_path_buf()).unwrap();
        live.attach_host_pipe(Arc::clone(&shared_out));

        // Drive an immediate open_external_url through LiveProfile -> MacOsEffects -> PipeExternalUrlSink
        // while a blocking callback wait simulates OAuth loopback waiting on browser launch.
        let (cb_tx, cb_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let out_for_thread = Arc::clone(&shared_out);
        let worker = std::thread::spawn(move || {
            let core_live = live;
            assert_eq!(
                core_live
                    .open_external_url_for_test("https://accounts.google.com/o/oauth2/v2/auth"),
                Ok(morrow_desktop_runtime::live_core::ExternalUrlOutput::Launched)
            );
            // Wait until the reader confirms it received the sideband frame BEFORE returning final reply.
            cb_rx.recv().unwrap();
            let reply = core_live.reply_for_key(
                WindowKey::Main,
                &json!({ "channel": "app:getVersion", "payload": null }),
            );
            let mut g = out_for_thread.lock().unwrap();
            writeln!(g, "{reply}").unwrap();
            g.flush().unwrap();
            done_tx.send(()).unwrap();
        });

        // Reader receives the sideband frame BEFORE cb_tx unblocks the worker!
        let sideband_line = rx.recv().unwrap();
        let sideband: Value = serde_json::from_str(sideband_line.trim()).unwrap();
        assert_eq!(sideband["hostAction"], "openExternalUrl");
        assert_eq!(
            sideband["url"],
            "https://accounts.google.com/o/oauth2/v2/auth"
        );
        assert!(done_rx.try_recv().is_err());

        cb_tx.send(()).unwrap();
        let final_line = rx.recv().unwrap();
        let final_reply: Value = serde_json::from_str(final_line.trim()).unwrap();
        let expected_version: Value =
            serde_json::from_str::<Value>(include_str!("../../../package.json")).unwrap()
                ["version"]
                .clone();
        assert_eq!(final_reply["value"], expected_version);
        worker.join().unwrap();
    }

    #[test]
    fn serve_loop_preserves_request_id_and_handles_concurrent_slow_and_fast_requests() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let s = String::from_utf8_lossy(&line).into_owned();
                    self.tx
                        .send(s)
                        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "closed"))?;
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'a@example.invalid', 'A', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_with_mode(dir.path().to_path_buf(), true).unwrap();
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);

        let slow_req = json!({
            "requestId": 101,
            "source": "main",
            "request": { "operation": "invoke", "channel": "mail:listFromNetwork", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }
        });
        let fast_req = json!({
            "requestId": 102,
            "source": "main",
            "request": { "operation": "invoke", "channel": "mail:listAccounts" }
        });
        let input_data = format!("{slow_req}\n{fast_req}\n");
        let cursor = io::Cursor::new(input_data.into_bytes());
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            cursor,
            shared_out,
        )
        .unwrap();

        let lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        let fast_reply = lines.iter().find(|v| v["requestId"] == 102).unwrap();
        let slow_reply = lines.iter().find(|v| v["requestId"] == 101).unwrap();
        assert_eq!(fast_reply["value"]["success"], true);
        assert_eq!(fast_reply["value"]["data"][0]["id"], "syn-1");
        assert_eq!(slow_reply["value"]["success"], false);
    }

    #[test]
    fn child_guard_kills_and_reaps_unwaited_child_on_drop_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeChild {
            kills: Arc<AtomicUsize>,
            waits: Arc<AtomicUsize>,
        }
        impl GuardedChild for FakeChild {
            type Status = ();
            fn kill_child(&mut self) -> io::Result<()> {
                self.kills.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            fn wait_child(&mut self) -> io::Result<()> {
                self.waits.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let kills = Arc::new(AtomicUsize::new(0));
        let waits = Arc::new(AtomicUsize::new(0));
        {
            let _guard = ChildGuard::new(FakeChild {
                kills: Arc::clone(&kills),
                waits: Arc::clone(&waits),
            });
        }
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert_eq!(waits.load(Ordering::SeqCst), 1);

        let mut waited_guard = ChildGuard::new(FakeChild {
            kills: Arc::clone(&kills),
            waits: Arc::clone(&waits),
        });
        waited_guard.wait().unwrap();
        drop(waited_guard);
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert_eq!(waits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn before_quit_and_quit_scheduled_handshake_block_until_confirmed_and_emit_terminate() {
        use std::sync::mpsc;

        struct ChannelWriter {
            tx: mpsc::Sender<String>,
            pending: Vec<u8>,
        }
        impl Write for ChannelWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.pending.extend_from_slice(buf);
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    let _ = self.tx.send(String::from_utf8_lossy(&line).into_owned());
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::Builder::new()
            .prefix("morrow-dev-profile-")
            .tempdir()
            .unwrap();
        let db = rusqlite::Connection::open(dir.path().join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE scheduled_sends (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                send_at INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                error TEXT,
                message_id TEXT,
                receipt_json TEXT,
                created_at INTEGER NOT NULL
            );
            INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
            VALUES ('sched-1', 'acc-1', '{\"subject\":\"Pending Invoice\"}', 1893456000000, 'pending', 1700000000000),
                   ('sched-failed', 'acc-1', '{\"subject\":\"Failed Item\"}', 1893456000000, 'failed', 1700000000000);",
        )
        .unwrap();
        drop(db);

        let (tx, rx) = mpsc::channel::<String>();
        let shared_out: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(ChannelWriter {
                tx,
                pending: Vec::new(),
            })));
        let mut live = LiveProfile::new_with_mode(dir.path().to_path_buf(), true).unwrap();
        let mut compose = ComposeWindows::default();
        let mut translate = TranslateWindows::default();
        let mut backend = BackendRef::Live(&mut live);

        let mut quit_guard = QuitGuard::default();
        let first_prompt = handle_before_quit(&mut backend, &mut quit_guard);
        assert_eq!(first_prompt["value"]["allowQuit"], false);
        assert_eq!(first_prompt["value"]["prompt"]["count"], 1);
        assert_eq!(
            first_prompt["value"]["prompt"]["items"][0]["subject"],
            "Pending Invoice"
        );
        let nonce1 = first_prompt["value"]["prompt"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!nonce1.is_empty());

        // Second BeforeQuit while prompt is active preserves existing nonce.
        let dup_prompt = handle_before_quit(&mut backend, &mut quit_guard);
        assert_eq!(dup_prompt["value"]["allowQuit"], false);
        assert_eq!(dup_prompt["value"]["alreadyPending"], true);

        // Wrong nonce is ignored; Stay clears handshake without confirming quit.
        let stay_req = json!({
            "requestId": 1,
            "source": "main",
            "request": {
                "operation": "send",
                "channel": "app:quitScheduledChoice",
                "payload": { "nonce": "wrong-nonce", "choice": "quit" }
            }
        });
        let shown_req = json!({
            "requestId": 2,
            "source": "main",
            "request": {
                "operation": "send",
                "channel": "app:quitScheduledShown",
                "payload": { "nonce": nonce1 }
            }
        });
        let stay_valid_req = json!({
            "requestId": 3,
            "source": "main",
            "request": {
                "operation": "send",
                "channel": "app:quitScheduledChoice",
                "payload": { "nonce": nonce1, "choice": "stay" }
            }
        });
        let input_data = format!("{stay_req}\n{shown_req}\n{stay_valid_req}\n");
        serve_loop(
            &mut backend,
            &mut compose,
            &mut translate,
            true,
            io::Cursor::new(input_data.into_bytes()),
            Arc::clone(&shared_out),
        )
        .unwrap();
        let stay_lines: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        assert_eq!(stay_lines.len(), 3);
        assert!(stay_lines.iter().all(|v| v["value"].is_null()));

        // Exercise full BeforeQuit -> shown -> quit inside one serve_loop session.
        let reqs = [
            json!({ "requestId": 10, "source": "beforeQuit" }),
            json!({
                "requestId": 11,
                "source": "openExternalLink",
                "request": { "url": "https://example.com/safe" }
            }),
            json!({
                "requestId": 12,
                "source": "openExternalLink",
                "request": { "url": "http://evil.invalid/bad" }
            }),
        ];
        let loop_input = reqs.iter().map(|v| format!("{v}\n")).collect::<String>();
        let mut backend2 = BackendRef::Live(&mut live);
        serve_loop(
            &mut backend2,
            &mut compose,
            &mut translate,
            true,
            io::Cursor::new(loop_input.into_bytes()),
            Arc::clone(&shared_out),
        )
        .unwrap();
        let batch1: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        let before_resp = batch1.iter().find(|v| v["requestId"] == 10).unwrap();
        assert_eq!(before_resp["value"]["allowQuit"], false);
        let nonce2 = before_resp["value"]["prompt"]["nonce"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!nonce2.is_empty());
        assert_eq!(
            batch1.iter().find(|v| v["requestId"] == 11).unwrap()["value"],
            true
        );
        assert!(batch1.iter().find(|v| v["requestId"] == 12).unwrap()["error"].is_string());

        // Drive quit confirmation in a single serve_loop and verify terminateNow + allowQuit on re-check.
        let mut qg = QuitGuard::default();
        let bq = handle_before_quit(&mut backend2, &mut qg);
        let nonce3 = bq["value"]["prompt"]["nonce"].as_str().unwrap().to_owned();
        let r_shown = json!({
            "operation": "send",
            "channel": "app:quitScheduledShown",
            "payload": { "nonce": nonce3 }
        });
        let r_quit = json!({
            "operation": "send",
            "channel": "app:quitScheduledChoice",
            "payload": { "nonce": nonce3, "choice": "quit" }
        });
        let pool = SpokePool::new(1);
        {
            let mut ctx = DispatchCtx {
                backend: &mut backend2,
                compose: &mut compose,
                translate: &mut translate,
                quit_guard: &mut qg,
                spoke_pool: &pool,
                output: &shared_out,
                smoke: true,
            };
            let _ =
                try_dispatch_window(Window::Main, WindowKey::Main, &r_shown, Some(20), &mut ctx);
            let _ = try_dispatch_window(Window::Main, WindowKey::Main, &r_quit, Some(21), &mut ctx);
        }
        let frames: Vec<Value> = rx
            .try_iter()
            .map(|s| serde_json::from_str::<Value>(s.trim()).unwrap())
            .collect();
        assert!(frames.iter().any(|f| f["hostAction"] == "terminateNow"));
        assert!(qg.confirmed);
        let after_confirm = handle_before_quit(&mut backend2, &mut qg);
        assert_eq!(after_confirm["value"]["allowQuit"], true);

        // Live non-smoke Main retains valid ordinaryDraftResume draftBodyEpoch; smoke & Reader strip it.
        let resume_open = json!({
            "operation": "invoke",
            "channel": "compose:open",
            "payload": {
                "ordinaryDraftResume": true,
                "draftId": "draft-live-1",
                "accountId": "acc-live",
                "draftBodyEpoch": 4,
                "body": "<p>Live</p>"
            }
        });
        let pull_seed = json!({ "operation": "invoke", "channel": "compose:pullSeed" });
        for (smoke_flag, origin_win, origin_key, expect_epoch) in [
            (false, Window::Main, WindowKey::Main, Some(4u64)),
            (true, Window::Main, WindowKey::Main, None),
            (false, Window::Reader, WindowKey::Reader(1), None),
        ] {
            let mut ctx = DispatchCtx {
                backend: &mut backend2,
                compose: &mut compose,
                translate: &mut translate,
                quit_guard: &mut qg,
                spoke_pool: &pool,
                output: &shared_out,
                smoke: smoke_flag,
            };
            let opened =
                try_dispatch_window(origin_win, origin_key, &resume_open, Some(30), &mut ctx)
                    .unwrap();
            let cid = opened["value"]["id"].as_u64().unwrap();
            let seed = try_dispatch_window(
                Window::Compose,
                WindowKey::Compose(cid),
                &pull_seed,
                Some(31),
                &mut ctx,
            )
            .unwrap();
            assert_eq!(seed["value"]["draftBodyEpoch"].as_u64(), expect_epoch);
        }
    }
}
