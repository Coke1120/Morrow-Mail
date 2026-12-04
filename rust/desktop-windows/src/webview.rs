use crate::{
    dev_profile::LaunchMode,
    run_directory::{open_regular, PinnedDirectory, RunDirectory},
    startup_upgrade::acknowledge_batches,
    templates::Desktop,
};
use std::{
    borrow::Cow,
    env, fs,
    io::{self, BufReader},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::run_return::EventLoopExtRunReturn,
    window::WindowBuilder,
};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use wry::{
    http::{Method, Request, Response},
    NewWindowResponse, WebContext, WebViewBuilder, WebViewBuilderExtWindows,
};

const ENTRY: &str = "https://morrow.localhost/renderer/index.html";
const EVENTS: &str = include_str!("../../desktop-fixture/events.js");
const PRELOAD: &str = include_str!("preload.js");
const SMOKE: &str = include_str!("../../desktop-fixture/smoke.js");
const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const WRITER: &str = "morrow-startup-upgrade-fixture.exe";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";

fn read_asset(root: &Path, request: Request<Vec<u8>>) -> Option<(&'static str, Vec<u8>)> {
    let uri = request.uri();
    if request.method() != Method::GET
        || uri.scheme_str() != Some("morrow")
        || uri.authority()?.as_str() != "localhost"
        || uri.query().is_some()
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
    const USAGE: &str = "usage: morrow-desktop-windows [RESOURCE_ROOT] [--smoke | --dev-profile DIRECTORY], or morrow-desktop-windows --startup-upgrade-fixture DIRECTORY [--smoke]";
    let executable = env::current_exe()?;
    let mut args = env::args_os().skip(1).peekable();
    let explicit_root = if args
        .peek()
        .is_some_and(|arg| arg != "--smoke" && arg != "--dev-profile" && arg != STARTUP_UPGRADE)
    {
        args.next().map(PathBuf::from)
    } else {
        None
    };
    let packaged = explicit_root.is_none();
    let upgrade = if args.next_if(|arg| arg == STARTUP_UPGRADE).is_some() {
        Some(PathBuf::from(args.next().ok_or(USAGE)?))
    } else {
        None
    };
    let mode = LaunchMode::parse(args).ok_or(USAGE)?;
    if upgrade.is_some() && (!packaged || matches!(mode, LaunchMode::DevProfile(_))) {
        return Err(USAGE.into());
    }
    let smoke = matches!(mode, LaunchMode::Smoke);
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
    if let Some(directory) = upgrade {
        upgrade_fixture(&executable, &directory, smoke)?;
    }
    let mut event_loop = EventLoopBuilder::<(u64, String)>::with_user_event().build();
    let window = WindowBuilder::new()
        .with_title("Morrow Mail — native fixture")
        .with_inner_size(LogicalSize::new(1160, 760))
        .build(&event_loop)?;
    let profile = tempfile::Builder::new()
        .prefix("morrow-webview2-")
        .tempdir()?;
    println!("WebView2 fixture profile: {}", profile.path().display());
    let mut context = WebContext::new(Some(profile.path().to_owned()));
    let proxy = event_loop.create_proxy();
    let smoke_script = if smoke {
        format!("async function runTemplatesSmoke() {{\n{SMOKE}\n}}")
    } else {
        String::new()
    };
    let preload = format!("(() => {{\n{EVENTS}\n{smoke_script}\n{PRELOAD}\n}})();");
    let webview = WebViewBuilder::new_with_web_context(&mut context)
        .with_https_scheme(true)
        .with_browser_accelerator_keys(false)
        .with_devtools(false)
        .with_custom_protocol("morrow".into(), move |_, request| {
            asset_response(&root, request)
        })
        .with_initialization_script(preload)
        .with_navigation_handler(|url| url == ENTRY)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_ipc_handler(move |request| {
            // Wry's WebView2 callback comes from CoreWebView2.WebMessageReceived (the top document).
            if request.uri() == ENTRY && request.body().len() <= 8300 {
                if let Ok(message) = serde_json::from_str(request.body()) {
                    let _ = proxy.send_event(message);
                }
            }
        })
        .with_url("morrow://localhost/renderer/index.html")
        .build(&window)?;
    println!("WebView2 Runtime: {}", wry::webview_version()?);
    let deadline = smoke.then(|| Instant::now() + Duration::from_secs(30));
    let mut result: Result<String, String> =
        Err("WebView2 window closed before smoke completed".to_owned());
    let exit_code = event_loop.run_return(|event, _, control| {
        *control = deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        if deadline.is_some_and(|time| Instant::now() >= time) {
            result = Err("WebView2 smoke timed out".into());
            *control = ControlFlow::Exit;
            return;
        }
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control = ControlFlow::Exit;
            }
            Event::UserEvent((0, body)) if smoke => {
                result = serde_json::from_str(&body)
                    .unwrap_or_else(|_| Err("Invalid WebView2 smoke result".into()));
                *control = ControlFlow::Exit;
            }
            Event::UserEvent((id, body)) if id != 0 => {
                let mut reply = desktop.reply(&body);
                let sync_status = reply
                    .as_object_mut()
                    .and_then(|reply| reply.remove("syncStatus"));
                let mut script = format!("window.__morrowFixtureReply({id}, {reply});");
                if let Some(data) = sync_status {
                    script.push_str(&format!("window.__morrowFixtureSyncStatus({data});"));
                }
                if let Err(error) = webview.evaluate_script(&script) {
                    result = Err(error.to_string());
                    *control = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
    drop(webview);
    drop(window);
    drop(context);

    let (fixture_reads, rust_reads) = desktop.counts();
    if exit_code != 0 {
        return Err(format!("Native window exited with status {exit_code}").into());
    }
    if smoke {
        println!("WebView2 {}", result?);
        if rust_reads != 4 || fixture_reads == 0 {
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
