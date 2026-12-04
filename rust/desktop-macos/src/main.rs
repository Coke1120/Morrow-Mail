#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
#[path = "../../startup-upgrade-fixture/src/run_directory.rs"]
mod run_directory;
#[path = "../../desktop-fixture/templates.rs"]
mod templates;

use dev_profile::LaunchMode;
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use templates::Desktop;

const STARTUP_UPGRADE: &str = "--startup-upgrade-fixture";
const UPGRADE_WRITER: &str = "morrow-startup-upgrade-fixture";
const PRECOMMIT: &str = "MORROW_STARTUP_FIXTURE_PRECOMMIT";

fn serve(desktop: &mut Desktop, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    for request in input.lines() {
        let response = desktop.reply(&request?);
        writeln!(output, "{response}")?;
        output.flush()?;
    }
    Ok(())
}

fn acknowledge_batches(input: impl BufRead, mut writer: impl Write) -> io::Result<bool> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid startup-upgrade progress",
        )
    };
    let count = |line: &str, prefix| {
        line.strip_prefix(prefix)
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse::<usize>().ok())
            .ok_or_else(invalid)
    };
    let mut records = input.lines();
    let Some(start) = records.next().transpose()? else {
        return Ok(false);
    };
    let mut remaining = count(&start, "pending ")?;
    let mut output = io::stdout().lock();
    writeln!(output, "{start}")?;
    for record in records {
        let record = record?;
        let changed = count(&record, "batch ")?;
        if !(1..=64).contains(&changed) || changed > remaining {
            return Err(invalid());
        }
        remaining -= changed;
        writeln!(output, "{record}")?;
        writer.write_all(b"continue\n")?;
    }
    Ok(remaining == 0)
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
    const USAGE: &str = "usage: morrow-desktop-macos [REPO_ROOT] [--smoke | --dev-profile DIRECTORY | --startup-upgrade-fixture DIRECTORY [--smoke]] (REPO_ROOT required outside a bundle)";
    let executable = env::current_exe()?.canonicalize()?;
    let bundle_dir = executable
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"));
    let mut args = env::args_os().skip(1).peekable();
    let root = if args
        .peek()
        .is_some_and(|arg| arg != "--smoke" && arg != "--dev-profile" && arg != STARTUP_UPGRADE)
    {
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
    if upgrade.is_some() && matches!(mode, LaunchMode::DevProfile(_)) {
        return Err(USAGE.into());
    }
    let smoke = matches!(mode, LaunchMode::Smoke);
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
        host.arg("--smoke");
    }
    let mut host = host.spawn()?;
    let requests = BufReader::new(host.stdout.take().expect("piped host stdout"));
    let replies = host.stdin.take().expect("piped host stdin");
    let served = serve(&mut desktop, requests, replies);
    if served.is_err() {
        let _ = host.kill();
    }
    let status = host.wait()?;
    served?;
    let (fixture_reads, rust_reads) = desktop.counts();
    if !status.success() || (smoke && (rust_reads != 4 || fixture_reads == 0)) {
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
