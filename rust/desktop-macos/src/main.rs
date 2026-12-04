#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/dev_profile.rs"]
mod dev_profile;
#[path = "../../desktop-fixture/templates.rs"]
mod templates;

use dev_profile::LaunchMode;
use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
};
use templates::Desktop;

fn serve(desktop: &mut Desktop, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    for request in input.lines() {
        let response = desktop.reply(&request?);
        writeln!(output, "{response}")?;
        output.flush()?;
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    const USAGE: &str = "usage: morrow-desktop-macos [REPO_ROOT] [--smoke | --dev-profile DIRECTORY] (REPO_ROOT required outside a bundle)";
    let executable = env::current_exe()?;
    let bundle_dir = executable
        .parent()
        .filter(|dir| dir.ends_with("Contents/MacOS"));
    let mut args = env::args_os().skip(1).peekable();
    let root = if args
        .peek()
        .is_some_and(|arg| arg != "--smoke" && arg != "--dev-profile")
    {
        args.next().map(PathBuf::from)
    } else {
        bundle_dir.map(|dir| dir.join("../Resources"))
    };
    let mode = LaunchMode::parse(args).ok_or(USAGE)?;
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
