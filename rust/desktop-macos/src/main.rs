#![forbid(unsafe_code)]

use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

const ROWS: &str = r#"[
  {"id":"alpha","name":"alpha","subject":"多語 🌱","htmlBody":"<p><strong>Two &amp; 三</strong></p>"},
  {"id":"zulu","name":"Zulu","subject":"Plain","htmlBody":"<p>One</p>"}
]"#;

struct Desktop {
    templates: PathBuf,
    fixture_reads: usize,
    rust_reads: usize,
}

#[derive(Deserialize)]
struct Request {
    channel: String,
    payload: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateMailbox {
    account_id: String,
}

impl Desktop {
    fn list_templates(&mut self, mailbox: Option<TemplateMailbox>) -> Option<Value> {
        let rows = match mailbox.as_ref().map(|mailbox| mailbox.account_id.as_str()) {
            Some("populated") => serde_json::from_str(ROWS).ok()?,
            Some("empty") => json!([]),
            _ => Value::Null,
        };
        let input = serde_json::to_vec(&json!({ "ready": true, "rows": rows })).ok()?;
        // shortcut: fixed fixture input on the UI thread, use async dispatch and a deadline for live data.
        let mut child = Command::new(&self.templates)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let sent = child
            .stdin
            .take()
            .expect("piped Templates stdin")
            .write_all(&input);
        let output = child.wait_with_output().ok()?;
        sent.ok()?;
        if !output.status.success() {
            return None;
        }
        let reply = serde_json::from_slice(&output.stdout).ok()?;
        self.rust_reads += 1;
        Some(reply)
    }

    fn invoke(&mut self, request: Request) -> Result<Value, &'static str> {
        let success = |data| json!({ "success": true, "data": data });
        let fixture = match request.channel.as_str() {
            "mail:listTemplates" => {
                let mailbox = serde_json::from_value(request.payload.unwrap_or(Value::Null)).ok();
                return self
                    .list_templates(mailbox)
                    .ok_or("Templates helper failed");
            }
            "mail:listAccounts" => success(json!([{
                "id": "populated", "email": "populated@example.test", "profile": "custom", "folders": []
            }])),
            "mail:listImapSmtpPresets" => success(json!([])),
            "mail:getBodySyncStatus"
            | "mail:getSyncStatus"
            | "mail:oauthStatus"
            | "mail:localFolders"
            | "mail:listSnoozed"
            | "mail:takeNotificationTarget"
            | "mail:listScheduled" => success(Value::Null),
            "morrow:configGetOnboarding" => json!({ "status": "existing" }),
            "morrow:configGetChangelogSeen" | "app:getVersion" => json!("1.0.0"),
            "host:updateGetState"
            | "config:getTheme"
            | "morrow:configGetAccent"
            | "morrow:configGetAiWriteAutoOpenOnReply"
            | "morrow:configGetAutoLoadRemoteImages"
            | "morrow:configGetCompactMessageList"
            | "morrow:configGetComposeQuoteWidth"
            | "morrow:configGetConversationViewEnabled"
            | "morrow:configGetDateFormat"
            | "morrow:configGetDefaultScheduleDelayMinutes"
            | "morrow:configGetLayoutPanes"
            | "morrow:configGetMailColumnOrder"
            | "morrow:configGetMailColumnWidths"
            | "morrow:configGetMailHiddenColumns"
            | "morrow:configGetMailNotificationPreview"
            | "morrow:configGetMailNotificationsEnabled"
            | "morrow:configGetMailView"
            | "morrow:configGetMarkReadCompletesAgentTodos"
            | "morrow:configGetShowFolderChips"
            | "morrow:configGetSidebarAccountFoldersExpanded"
            | "morrow:configGetSidebarCollapsedFolders"
            | "morrow:configGetSidebarGmailFoldersExpanded"
            | "morrow:configGetSidebarOutlookFoldersExpanded"
            | "morrow:configGetSnoozeEffective"
            | "morrow:configGetSyncHorizonDays"
            | "morrow:configGetTimeFormat"
            | "morrow:configGetTranslateTargetLanguage"
            | "morrow:configGetUndoSendDelaySeconds" => Value::Null,
            _ => return Err("Unsupported channel"),
        };
        self.fixture_reads += 1;
        Ok(fixture)
    }
}

fn serve(desktop: &mut Desktop, input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    for request in input.lines() {
        let response = match serde_json::from_str(&request?) {
            Ok(request) => match desktop.invoke(request) {
                Ok(value) => json!({ "value": value }),
                Err(error) => json!({ "error": error }),
            },
            Err(_) => json!({ "error": "Invalid bridge request" }),
        };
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
    let mut desktop = Desktop {
        templates,
        fixture_reads: 0,
        rust_reads: 0,
    };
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
    if !status.success() || (smoke && (desktop.rust_reads != 4 || desktop.fixture_reads == 0)) {
        return Err(io::Error::other(format!(
            "Native check failed (status={status}, fixture={}, Rust={})",
            desktop.fixture_reads, desktop.rust_reads
        ))
        .into());
    }
    println!(
        "WKWebView closed; fixture replies={}, Rust Templates replies={}",
        desktop.fixture_reads, desktop.rust_reads
    );
    Ok(())
}
