#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/compose.rs"]
mod compose;
#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
#[path = "../../startup-upgrade-fixture/src/run_directory.rs"]
mod run_directory;
#[path = "../../desktop-fixture/startup_upgrade.rs"]
mod startup_upgrade;
#[path = "../../desktop-fixture/templates.rs"]
mod templates;
#[path = "../../desktop-fixture/translate.rs"]
mod translate;

use compose::{ComposeWindows, Origin, MAX_COMPOSE_BYTES};
use dev_profile::{LaunchMode, ISOLATED_MAIL_FLAG, WRITER_SNAPSHOT_FLAG};
use startup_upgrade::acknowledge_batches;
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use templates::Desktop;
use translate::{reply_translate_boot, TranslateOrigin, TranslateWindows};

const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const UPGRADE_WRITER: &str = "morrow-startup-upgrade-fixture";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";

#[derive(serde::Deserialize)]
#[serde(tag = "source", content = "request", rename_all = "camelCase")]
enum HostRequest {
    Main(serde_json::Value),
    Reader(serde_json::Value),
    ReaderClosed,
    Compose { id: u64, body: serde_json::Value },
    ComposeClosed(u64),
    Translate { id: u64, body: serde_json::Value },
    TranslateClosed(u64),
}

fn serve(desktop: &mut Desktop, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut compose = ComposeWindows::default();
    let mut translate = TranslateWindows::default();
    for request in input.lines() {
        let request = request?;
        let response = match serde_json::from_str(&request) {
            Ok(HostRequest::Main(body)) if request.len() <= MAX_COMPOSE_BYTES => translate
                .reply(TranslateOrigin::Producer, &body)
                .or_else(|| compose.reply(Origin::Main, &body))
                .unwrap_or_else(|| desktop.reply(&body.to_string())),
            Ok(HostRequest::Reader(body)) if request.len() <= MAX_COMPOSE_BYTES => translate
                .reply(TranslateOrigin::Producer, &body)
                .or_else(|| compose.reply(Origin::Reader, &body))
                .unwrap_or_else(|| desktop.reply_reader(&body.to_string())),
            Ok(HostRequest::Compose { id, body }) if request.len() <= MAX_COMPOSE_BYTES => {
                translate
                    .reply(TranslateOrigin::Other, &body)
                    .or_else(|| compose.reply(Origin::Compose(id), &body))
                    .unwrap_or_else(|| desktop.reply_compose(&body.to_string()))
            }
            Ok(HostRequest::Translate { id, body }) if request.len() <= MAX_COMPOSE_BYTES => {
                translate
                    .reply(TranslateOrigin::Translate(id), &body)
                    .unwrap_or_else(|| reply_translate_boot(desktop, &body))
            }
            Ok(HostRequest::TranslateClosed(id)) => {
                translate.remove(id);
                serde_json::json!({ "value": null })
            }
            Ok(HostRequest::ReaderClosed) => {
                desktop.close_reader();
                serde_json::json!({ "value": null })
            }
            Ok(HostRequest::ComposeClosed(id)) => {
                compose.remove(id);
                serde_json::json!({ "value": null })
            }
            _ => serde_json::json!({ "error": "Invalid bridge request" }),
        };
        writeln!(output, "{response}")?;
        output.flush()?;
    }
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

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: morrow-desktop-macos [REPO_ROOT] [--smoke | --dev-profile DIRECTORY | --isolated-mail-profile DIRECTORY | --writer-snapshot [--smoke] | --startup-upgrade-fixture DIRECTORY [--smoke]] (REPO_ROOT required outside a bundle)";
    let executable = env::current_exe()?.canonicalize()?;
    let bundle_dir = executable
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"));
    let mut args = env::args_os().skip(1).peekable();
    let root = if args.peek().is_some_and(|arg| {
        arg != "--smoke"
            && arg != "--dev-profile"
            && arg != ISOLATED_MAIL_FLAG
            && arg != WRITER_SNAPSHOT_FLAG
            && arg != STARTUP_UPGRADE
    }) {
        args.next().map(PathBuf::from)
    } else {
        bundle_dir.map(|dir| dir.join("../Resources"))
    };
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
    let root = root.ok_or(USAGE)?.canonicalize()?;
    if !root.join("renderer/features-catalog.js").is_file() {
        return Err("Generate the features catalog before opening the renderer".into());
    }
    let templates = executable.with_file_name("morrow-template-list");
    if !templates.is_file() {
        return Err("Build both binaries in rust/desktop-macos".into());
    }
    let mut desktop = Desktop::new(templates, &root, mode)?;
    if let Some(directory) = upgrade {
        upgrade_fixture(&directory, bundle_dir, smoke)?;
    }
    let adapter = match bundle_dir {
        Some(dir) => dir.join("morrow-webview"),
        None => PathBuf::from(concat!(env!("OUT_DIR"), "/morrow-webview")),
    };
    let mut host = Command::new(adapter);
    host.arg(&root).stdin(Stdio::piped()).stdout(Stdio::piped());
    if smoke {
        host.arg(if writer { "--writer-smoke" } else { "--smoke" });
    }
    let mut host = host.spawn()?;
    if writer {
        println!("Synthetic writer snapshot ready");
    }
    let requests = BufReader::new(host.stdout.take().expect("piped host stdout"));
    let replies = host.stdin.take().expect("piped host stdin");
    let served = serve(&mut desktop, requests, replies);
    if served.is_err() {
        let _ = host.kill();
    }
    let status = host.wait()?;
    served?;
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
    Ok(())
}
