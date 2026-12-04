#![forbid(unsafe_code)]

#[path = "../../desktop-fixture/templates.rs"]
mod templates;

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
    let mut args = env::args_os().skip(1);
    let root = args.next().map(PathBuf::from);
    let smoke = match args.next().as_deref() {
        None => false,
        Some(flag) if flag == "--smoke" => true,
        _ => return Err("usage: morrow-desktop-macos REPO_ROOT [--smoke]".into()),
    };
    let root = root
        .filter(|_| args.next().is_none())
        .ok_or("usage: morrow-desktop-macos REPO_ROOT [--smoke]")?
        .canonicalize()?;
    if !root.join("renderer/features-catalog.js").is_file() {
        return Err("Generate the features catalog before opening the renderer".into());
    }
    let templates = env::current_exe()?.with_file_name("morrow-template-list");
    if !templates.is_file() {
        return Err("Build both binaries in rust/desktop-macos".into());
    }
    let mut desktop = Desktop::new(templates, smoke.then_some(root.as_path()));
    let mut host = Command::new(concat!(env!("OUT_DIR"), "/morrow-webview"));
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
