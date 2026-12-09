#![forbid(unsafe_code)]

use std::{
    env,
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use jiff::Timestamp;
use morrow_desktop_runtime::{
    compose_window, cron, diagnostics,
    live_core::{
        is_allowed_readable_file, ClipboardOutput, ExternalUrlOutput, LiveCore,
        MemorySandboxSecrets, PlatformEffects,
    },
    mail_list_table, paths, private_checklist, quit, reader_window, settings, translate_window,
    windows,
};
use morrow_ipc_dispatcher::Window;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Default)]
struct ParityEffects {
    secrets: MemorySandboxSecrets,
}

impl PlatformEffects for ParityEffects {
    fn platform_tag(&self) -> &'static str {
        std::env::consts::OS
    }

    fn update_nonce_prefix(&self) -> &'static str {
        "parity-upd"
    }

    fn manual_update_message(&self) -> &'static str {
        "Manual update in parity fixture."
    }

    fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
        Ok(ClipboardOutput::InMemory)
    }

    fn smoke_clipboard_text(&self) -> Option<&str> {
        None
    }

    fn open_external_url(&mut self, _url: &str) -> Result<ExternalUrlOutput, String> {
        Ok(ExternalUrlOutput::Recorded)
    }

    fn smoke_external_urls(&self) -> &[String] {
        &[]
    }

    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        let meta = fs::symlink_metadata(directory)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Profile directory must be a non-symlink directory",
            ));
        }
        fs::canonicalize(directory)
    }

    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        if !is_allowed_readable_file(filename) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid profile file",
            ));
        }
        let path = directory.join(filename);
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Profile file must be a regular non-symlink file",
            ));
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(0x0100);
        }
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(0o400000);
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(0o100000);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Profile file must not have extra hard links",
                ));
            }
        }
        opts.open(path)
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.secrets.get_raw(account)
    }

    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        self.secrets.set_raw(account, secret_json)
    }

    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        self.secrets.delete_raw(account)
    }

    fn secrets_service(&self) -> &str {
        "memory"
    }

    fn secrets_status(&self) -> Value {
        json!({ "mode": "memory", "sandboxed": true })
    }
}

fn read<'a, T: Deserialize<'a>>(value: &'a Value) -> T {
    T::deserialize(value).expect("valid fixture shape")
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn run(row: &Value) -> Value {
    let enabled = row["enabled"] == true;
    match text(&row["op"]) {
        "paths" => json!(paths::resolve(
            read(&row["platform"]),
            text(&row["home"]),
            &read(&row["env"]),
            row["electron"].as_str(),
            row["fallback"].as_str(),
        )),
        "join" => json!(paths::join(
            read(&row["platform"]),
            &read::<Vec<&str>>(&row["parts"])
        )),
        "settings" => settings::recover(row["file"].as_str()),
        "windows" => {
            let shell = windows::read_shell(row["shell"].as_str());
            let reader = windows::read_reader(row["reader"].as_str());
            json!({
                "shell": shell, "reader": reader,
                "shellUpdate": windows::update_shell(shell, &row["shellPatch"]),
                "readerUpdate": windows::update_reader(reader, &row["readerPatch"]),
            })
        }
        "placement" => {
            let placed = windows::place(
                &row["saved"],
                &row["displays"],
                row.get("fallback").map(read),
            );
            let minimum = windows::shell_minimum_size(&placed.bounds, read(&row["platform"]));
            json!({ "placed": placed, "minimum": minimum })
        }
        "cron" => {
            let zone = row["zone"].as_str().map_or(cron::TimeZone::UTC, |zone| {
                cron::TimeZone::posix(zone).unwrap()
            });
            let timestamp = row["from"]
                .as_i64()
                .and_then(|ms| Timestamp::from_millisecond(ms).ok());
            let parsed = cron::parse(text(&row["expr"]));
            let date = timestamp.map(|time| zone.to_datetime(time));
            let matches = parsed
                .as_ref()
                .zip(date)
                .is_some_and(|(cron, date)| cron.matches(date));
            let next = parsed
                .as_ref()
                .zip(timestamp)
                .and_then(|(cron, time)| cron.next(time, &zone))
                .map(|time| time.as_millisecond());
            json!({ "parsed": parsed, "matches": matches, "next": next })
        }
        "prompt" => json!(quit::prompt(row.get("rows"))),
        "quit" => quit_steps(row),
        "ipc" => {
            let mut ipc = diagnostics::Ipc::new(row["source"].as_str());
            let (mut lines, mut error, mut note) = (Vec::new(), Vec::new(), Vec::new());
            for event in row["events"].as_array().unwrap() {
                match text(&event["type"]) {
                    "ipc" => lines.extend(ipc.ipc(
                        text(&event["kind"]),
                        event["channel"].as_str(),
                        &event["argc"],
                    )),
                    "console" => {
                        let (line, severe) = diagnostics::console(&event["level"], &event["line"]);
                        if severe {
                            note.push(line.clone());
                            error.push(line.clone());
                        }
                        lines.push(line);
                    }
                    "loadFailure" => {
                        let line = diagnostics::load_failure(&event["code"]);
                        error.push(line.clone());
                        lines.push(line);
                    }
                    _ => unreachable!(),
                }
            }
            json!({ "lines": lines, "error": error, "note": note })
        }
        "performance" => {
            let mut perf = diagnostics::Performance::new(enabled);
            let mut snapshots = Vec::new();
            for event in row["events"].as_array().unwrap() {
                match text(&event["type"]) {
                    "stage" | "ipc" => {
                        let name = if event["type"] == "ipc" {
                            diagnostics::ipc_stage(text(&event["channel"]))
                        } else {
                            text(&event["stage"])
                        };
                        let duration = event["duration"].as_f64().unwrap_or(f64::NAN);
                        for _ in 0..event["repeat"].as_u64().unwrap_or(1) {
                            perf.record(name, duration);
                        }
                    }
                    "snapshot" => snapshots.push(perf.snapshot(event["reset"] == true)),
                    _ => unreachable!(),
                }
            }
            json!(snapshots)
        }
        "phase" => diagnostics::phase(enabled, text(&row["stage"]), text(&row["event"]))
            .unwrap_or(Value::Null),
        "eventLoop" => {
            let n = |key| row[key].as_f64().unwrap_or(f64::NAN);
            diagnostics::event_loop(n("mean"), n("p99"), n("max"))
        }
        "readerWindow" => json!({
            "title": reader_window::reader_window_title(row["subject"].as_str()),
            "seed": match reader_window::sanitize_reader_seed(&row["seed"]) {
                Ok(seed) => json!({ "ok": true, "seed": seed }),
                Err(error) => json!({ "ok": false, "error": error }),
            },
            "bounds": reader_window::reader_window_bounds(
                row.get("parent").filter(|v| !v.is_null()),
                row["index"].as_f64().unwrap_or(0.0),
                &row["saved"],
                &row["displays"],
            ),
            "canonical": reader_window::canonical_reader_bounds(&row["bounds"], &row["originShift"]),
            "pair": reader_window::reader_pair_bounds(
                &read(&row["pairLeft"]),
                &read(&row["pairRight"]),
                &read(&row["pairArea"]),
            ),
        }),
        "composeWindow" => {
            let work_area: Option<reader_window::ReaderRect> =
                row.get("workArea").filter(|v| !v.is_null()).map(read);
            json!({
                "title": compose_window::compose_window_title(&row["seed"]),
                "seed": match compose_window::sanitize_compose_seed(&row["seed"]) {
                    Ok(seed) => json!({ "ok": true, "seed": seed }),
                    Err(error) => json!({ "ok": false, "error": error }),
                },
                "bounds": compose_window::compose_window_bounds(
                    row.get("parent").filter(|v| !v.is_null()),
                    row["index"].as_f64().unwrap_or(0.0),
                    work_area.as_ref(),
                ),
            })
        }
        "translateWindow" => {
            let mut reg = translate_window::TranslateRegistry::default();
            let opened = reg.open(1, &row["seed"]);
            let snapshots = if opened.is_ok() {
                let mut list = vec![reg.pull_seed(1).unwrap()];
                for ev in row["events"].as_array().into_iter().flatten() {
                    if let Some(update) = reg.report(ev) {
                        list.push(json!({ "title": update.title, "snapshot": update.snapshot }));
                    }
                }
                list
            } else {
                vec![]
            };
            json!({
                "title": translate_window::translate_window_title(
                    row["subject"].as_str(),
                    row["language"].as_str(),
                ),
                "seed": match translate_window::sanitize_translate_seed(&row["seed"]) {
                    Ok(seed) => json!({ "ok": true, "seed": seed }),
                    Err(error) => json!({ "ok": false, "error": error }),
                },
                "bounds": translate_window::translate_window_bounds(
                    row.get("parent").filter(|v| !v.is_null()),
                    row["index"].as_f64().unwrap_or(0.0),
                ),
                "snapshots": snapshots,
            })
        }
        "mailListTable" => {
            let (reply, text) = mail_list_table::copy_mail_list_table(&row["rows"], |target| {
                let epoch = target
                    .get("bodyEpoch")
                    .and_then(Value::as_i64)
                    .unwrap_or(-1);
                if epoch < 0 {
                    return String::new();
                }
                let acct = target["accountId"].as_str().unwrap_or_default();
                let msg = target["messageId"].as_str().unwrap_or_default();
                if acct.is_empty() || msg.is_empty() {
                    String::new()
                } else {
                    format!("morrow-message://open/v1/{acct}/{msg}/{epoch}")
                }
            });
            json!({ "reply": reply, "text": text })
        }
        "privateChecklist" => {
            let mut items: Vec<private_checklist::ChecklistItem> = Vec::new();
            let mut next_idx = 0u64;
            let mut results = Vec::new();
            for params in row["actions"].as_array().into_iter().flatten() {
                let res = private_checklist::parse_action(params).and_then(|action| {
                    private_checklist::apply_action(items.clone(), action, || {
                        next_idx += 1;
                        format!("00000000-0000-4000-8000-{next_idx:012}")
                    })
                });
                match res {
                    Ok(updated) => {
                        items = updated;
                        results.push(json!({ "ok": true, "items": items }));
                    }
                    Err(message) => {
                        results.push(json!({ "ok": false, "message": message }));
                    }
                }
            }
            json!(results)
        }
        _ => panic!("unknown fixture operation"),
    }
}

fn quit_steps(row: &Value) -> Value {
    use quit::{Decision as D, Event as E};
    let mut controller = quit::Controller::default();
    let platform = read(&row["platform"]);
    let mut results = Vec::new();
    for step in row["steps"].as_array().unwrap() {
        let mut trace = Vec::new();
        for event in step.as_array().unwrap() {
            let action: E = read(event);
            let Some(decision) = controller.transition(action, platform, event["warning"] == true)
            else {
                continue;
            };
            match action {
                E::Close | E::BeforeQuit => {
                    let disposition = match decision {
                        D::Prompt => D::Blocked,
                        other => other,
                    };
                    trace.push(json!([
                        event["action"],
                        disposition,
                        disposition != D::Allow
                    ]));
                    if decision == D::Prompt || decision == D::Cleanup {
                        trace.push(json!(decision));
                    }
                }
                _ => trace.push(json!(decision)),
            }
        }
        results.push(json!({ "trace": trace, "state": controller.state() }));
    }
    json!(results)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref().and_then(|s| s.to_str()) == Some("--smoke-readonly") {
        let profile_dir = PathBuf::from(
            args.next()
                .ok_or("Usage: parity --smoke-readonly <profile_dir>")?,
        );
        let core = LiveCore::new(profile_dir, ParityEffects::default())?;
        let requests: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
        let replies: Vec<Value> = requests
            .iter()
            .map(|req| core.reply(Window::Main, req))
            .collect();
        serde_json::to_writer(io::stdout().lock(), &replies)?;
        return Ok(());
    }

    let rows: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    serde_json::to_writer(
        io::stdout().lock(),
        &rows.iter().map(run).collect::<Vec<_>>(),
    )?;
    Ok(())
}
