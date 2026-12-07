use std::{collections::HashSet, sync::LazyLock};

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Value};

use crate::round;

static CHANNEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""([a-zA-Z][A-Za-z0-9_\-]*:[^"\n]{1,180})""#).unwrap());

pub struct Ipc<'a> {
    channels: HashSet<&'a str>,
    seen: HashSet<(&'static str, &'a str)>,
}

impl<'a> Ipc<'a> {
    /// Use only the bundled first-party preload, or None if it could not be read.
    pub fn new(preload: Option<&'a str>) -> Self {
        let channels = preload
            .into_iter()
            .flat_map(|source| CHANNEL.captures_iter(source))
            .filter_map(|capture| {
                let name = capture.get(1)?.as_str();
                let tail = name.split_once(':')?.1;
                (tail.encode_utf16().count() <= 180).then_some(name)
            })
            .collect();
        Self {
            channels,
            seen: HashSet::new(),
        }
    }

    pub fn ipc(&mut self, kind: &str, channel: Option<&str>, argc: &Value) -> Option<String> {
        let event = if kind == "send" { "send" } else { "invoke" };
        let name = channel
            .and_then(|name| self.channels.get(name).copied())
            .unwrap_or("unknown");
        self.seen
            .insert((event, name))
            .then(|| format!("{event} {name} argc={}", shown(argc, 0, 1_000_000)))
    }
}

fn integer(value: &Value, min: i64, max: i64) -> Option<i64> {
    let value = value.as_f64()?;
    (value.fract() == 0.0 && value >= min as f64 && value <= max as f64).then_some(value as i64)
}

fn shown(value: &Value, min: i64, max: i64) -> String {
    integer(value, min, max).map_or_else(|| "unknown".into(), |n| n.to_string())
}

pub fn console(level: &Value, line: &Value) -> (String, bool) {
    (
        format!(
            "[console] level={} line={}",
            shown(level, 0, 3),
            shown(line, 0, 10_000_000)
        ),
        integer(level, 2, 3).is_some(),
    )
}

pub fn load_failure(code: &Value) -> String {
    format!("[fail-load] code={}", shown(code, -65535, 65535))
}

const STAGES: &[&str] = &[
    "startup.mail",
    "startup.db",
    "startup.copy",
    "startup.journal",
    "startup.migrate",
    "startup.initialize",
    "startup.body-backfill",
    "startup.summaries",
    "startup.index",
    "startup.admit",
    "db.transaction",
    "db.index",
    "db.list.headers",
    "db.list.full",
    "db.sync.reconcile",
    "db.sync.ingest",
    "db.search",
    "db.body.pending",
    "db.list.merged",
    "db.list.summary",
    "db.thread.headers",
    "db.thread.full",
    "storage.journal",
    "storage.replay",
    "storage.checkpoint",
    "storage.checkpoint.copy",
    "storage.checkpoint.replay",
    "storage.checkpoint.publish",
    "keychain.wait",
    "ipc.mail.list",
    "ipc.mail.open",
    "ipc.mail.thread",
    "ipc.mail.sync",
    "ipc.other",
];

fn stage(name: &str) -> Option<&'static str> {
    STAGES.iter().copied().find(|known| *known == name)
}

pub fn ipc_stage(channel: &str) -> &'static str {
    match channel {
        "mail:listFromCache"
        | "mail:listFromCacheAggregate"
        | "mail:listWindowRead"
        | "mail:loadMoreAggregate" => "ipc.mail.list",
        "mail:openEmail" | "mail:readEmail" | "mail:readCachedBody" => "ipc.mail.open",
        "mail:listThreadMessages" | "mail:getLocalThreadMembers" => "ipc.mail.thread",
        "mail:listFromNetwork" => "ipc.mail.sync",
        _ => "ipc.other",
    }
}

fn rounded(n: f64) -> f64 {
    if n.is_finite() && n >= 0.0 {
        round(n * 100.0) / 100.0
    } else {
        0.0
    }
}

pub fn phase(enabled: bool, name: &str, event: &str) -> Option<Value> {
    let name = stage(name)?;
    (enabled && ["start", "complete", "failed", "cancelled"].contains(&event))
        .then(|| json!({ "stage": name, "event": event }))
}

/// Raw event-loop measurements are supplied by the host in nanoseconds.
pub fn event_loop(mean: f64, p99: f64, max: f64) -> Value {
    json!({ "stage": "main.loop", "resolutionMs": 20, "meanMs": rounded(mean / 1e6),
        "p99Ms": rounded(p99 / 1e6), "maxMs": rounded(max / 1e6) })
}

#[derive(Default)]
struct Totals {
    count: u32,
    total: f64,
    max: f64,
    over_50: u32,
    over_100: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    stage: &'static str,
    count: u32,
    mean_ms: f64,
    max_ms: f64,
    #[serde(rename = "over50ms")]
    over_50: u32,
    #[serde(rename = "over100ms")]
    over_100: u32,
}

#[derive(Serialize)]
pub struct Snapshot {
    enabled: bool,
    stages: Vec<Summary>,
}

pub struct Performance {
    enabled: bool,
    stats: Vec<(&'static str, Totals)>,
}

impl Performance {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            stats: Vec::new(),
        }
    }

    pub fn record(&mut self, name: &str, duration: f64) {
        if !self.enabled || !duration.is_finite() || duration < 0.0 {
            return;
        }
        let Some(name) = stage(name) else {
            return;
        };
        let index = self
            .stats
            .iter()
            .position(|(stage, _)| *stage == name)
            .unwrap_or_else(|| {
                self.stats.push((name, Totals::default()));
                self.stats.len() - 1
            });
        let row = &mut self.stats[index].1;
        if row.count >= 1_000_000 {
            return;
        }
        row.count += 1;
        row.total += duration;
        row.max = row.max.max(duration);
        row.over_50 += u32::from(duration > 50.0);
        row.over_100 += u32::from(duration > 100.0);
    }

    pub fn snapshot(&mut self, reset: bool) -> Snapshot {
        let stages = self
            .stats
            .iter()
            .map(|(stage, row)| Summary {
                stage,
                count: row.count,
                mean_ms: rounded(row.total / f64::from(row.count)),
                max_ms: rounded(row.max),
                over_50: row.over_50,
                over_100: row.over_100,
            })
            .collect();
        if reset {
            self.stats.clear();
        }
        Snapshot {
            enabled: self.enabled,
            stages,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_catalog_is_exact_and_deduplicated_by_event() {
        let mut ipc = Ipc::new(Some(r#"invoke("mail:list"); send("mail:open")"#));
        assert_eq!(
            ipc.ipc("invoke", Some("mail:list"), &json!(2)).as_deref(),
            Some("invoke mail:list argc=2")
        );
        assert_eq!(ipc.ipc("invoke", Some("mail:list"), &json!(3)), None);
        assert_eq!(
            ipc.ipc("send", Some("mail:secret"), &json!(-1)).as_deref(),
            Some("send unknown argc=unknown")
        );
        assert_eq!(ipc.ipc("send", Some("mail:other"), &json!(1)), None);
    }
}
