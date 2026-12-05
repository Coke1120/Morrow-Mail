#![forbid(unsafe_code)]

use std::io;

use jiff::Timestamp;
use morrow_desktop_runtime::{cron, diagnostics, paths, quit, settings, windows};
use serde::Deserialize;
use serde_json::{json, Value};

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
    let rows: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    serde_json::to_writer(
        io::stdout().lock(),
        &rows.iter().map(run).collect::<Vec<_>>(),
    )?;
    Ok(())
}
