use morrow_fs_guard::{
    create_private_dir_nofollow, ensure_clean_absolute_path, inspect_regular_dir,
    open_regular_file_nofollow as guard_open_regular_file_nofollow, write_file_atomic_nofollow,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    io::{self, Read},
    path::Path,
    sync::{Mutex, MutexGuard},
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const MAX_STORE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_TODOS: usize = 500;
pub const MAX_CHAT_TURN_BYTES: usize = 32 * 1024;
pub const MAX_CUSTOM_SKILLS: usize = 40;
pub const MAX_SKILL_NAME: usize = 80;
pub const MAX_SKILL_DESCRIPTION: usize = 240;
pub const MAX_SKILL_INSTRUCTION: usize = 4000;
pub const CHAT_KEEP: usize = 40;
const RUN_HISTORY_KEEP: usize = 40;
pub const STALE_MS: u64 = 5 * 60 * 1000;
pub const MIN_INTERVAL_MINUTES: u16 = 1;
pub const MAX_INTERVAL_MINUTES: u16 = 10_080;
pub const SCHEDULE_NOTE: &str = "Auto-run is off. This skill runs only when you ask.";
pub const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrainCategory {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub collapse_view: bool,
}

pub fn default_categories() -> Vec<BrainCategory> {
    vec![
        BrainCategory {
            id: "needs-you".into(),
            name: "Needs You".into(),
            description: "Messages that need a reply or a decision from you.".into(),
            collapse_view: false,
        },
        BrainCategory {
            id: "upcoming-today".into(),
            name: "Upcoming Today".into(),
            description: "Meetings, deadlines, and mail tied to today.".into(),
            collapse_view: false,
        },
        BrainCategory {
            id: "worth-a-look".into(),
            name: "Worth a look".into(),
            description: "Useful mail that can wait a little.".into(),
            collapse_view: false,
        },
        BrainCategory {
            id: "fyi".into(),
            name: "FYI".into(),
            description: "Newsletters, receipts, and notices to skim.".into(),
            collapse_view: true,
        },
        BrainCategory {
            id: "other".into(),
            name: "Other".into(),
            description: "Everything else.".into(),
            collapse_view: true,
        },
    ]
}

#[derive(Clone, Debug)]
pub struct SkillDef {
    pub id: String,
    pub name: String,
    pub description: String,
    pub instruction: String,
    pub source: &'static str,
    pub moves: bool,
    pub calendar: bool,
    pub person: bool,
}

pub fn builtin_catalog() -> Vec<SkillDef> {
    vec![
        SkillDef {
            id: "morning-brief".into(),
            name: "Morning Brief".into(),
            description: "What needs you this morning.".into(),
            instruction: "Summarize what the user should deal with this morning. Prioritize unread mail that needs a reply. Do not invent messages.".into(),
            source: "catalog",
            moves: false,
            calendar: false,
            person: false,
        },
        SkillDef {
            id: "catch-me-up".into(),
            name: "Catch Me Up".into(),
            description: "Summarize recent inbox mail.".into(),
            instruction: "Catch the user up on recent inbox mail they have not handled. Group by sender or topic. Do not invent messages.".into(),
            source: "catalog",
            moves: false,
            calendar: false,
            person: false,
        },
        SkillDef {
            id: "organize-inbox".into(),
            name: "Organize Inbox".into(),
            description: "Propose label or folder moves for you to confirm.".into(),
            instruction: "Propose a label or folder name for messages that should move, using the category names. Put those in moves. Do not claim anything was moved.".into(),
            source: "catalog",
            moves: true,
            calendar: false,
            person: false,
        },
        SkillDef {
            id: "plan-my-week".into(),
            name: "Plan My Week".into(),
            description: "Plan the week from calendar or mail.".into(),
            instruction: "Build a week plan. Use calendar events when they are present. If calendarNote says mail only, do not invent events.".into(),
            source: "catalog",
            moves: false,
            calendar: true,
            person: false,
        },
        SkillDef {
            id: "newsletter-digest".into(),
            name: "Newsletter Digest".into(),
            description: "Summarize newsletters in the inbox.".into(),
            instruction: "Summarize only messages that look like newsletters, promotions, or bulk mail. If none qualify, say so and leave sections empty.".into(),
            source: "catalog",
            moves: false,
            calendar: false,
            person: false,
        },
        SkillDef {
            id: "brief-this-person".into(),
            name: "Brief This Person".into(),
            description: "A short brief on one sender.".into(),
            instruction: "Write a short brief about the person in the person field, using only the messages provided.".into(),
            source: "catalog",
            moves: false,
            calendar: false,
            person: true,
        },
        SkillDef {
            id: "meeting-prep".into(),
            name: "Meeting Prep".into(),
            description: "Prep from upcoming events and related mail.".into(),
            instruction: "Prepare the user for upcoming meetings using calendar events and mail that relates to them. If there are no events, say calendar is unavailable and do not invent meetings.".into(),
            source: "catalog",
            moves: false,
            calendar: true,
            person: false,
        },
    ]
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub fn now_iso() -> String {
    iso_from_ms(now_ms())
}

/// Format epoch milliseconds as UTC ISO-8601 (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn iso_from_ms(ms: u64) -> String {
    let total_secs = (ms / 1000) as i64;
    let millis = (ms % 1000) as u32;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Howard Hinnant civil-from-days algorithm (UTC).
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn weekday_from_days(z: i64) -> u32 {
    // 1970-01-01 was Thursday (4)
    (z + 4).rem_euclid(7) as u32
}

pub fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let m = i64::from(month);
    let d = i64::from(day);
    let y = year.checked_sub(i64::from(m <= 2))?;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(doe)?
        .checked_sub(719_468)
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut acc: u64 = 0;
    for &b in bytes {
        acc = acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(acc)
}

pub fn parse_iso_opt(s: Option<&str>) -> Option<u64> {
    let raw = s?.trim();
    let bytes = raw.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = i64::try_from(parse_ascii_digits(&bytes[0..4])?).ok()?;
    let month = u32::try_from(parse_ascii_digits(&bytes[5..7])?).ok()?;
    let day = u32::try_from(parse_ascii_digits(&bytes[8..10])?).ok()?;
    let hour = parse_ascii_digits(&bytes[11..13])?;
    let minute = parse_ascii_digits(&bytes[14..16])?;
    let rest = bytes[17..]
        .strip_suffix(b"Z")
        .or_else(|| bytes[17..].strip_suffix(b"z"))?;
    let (sec_bytes, ms_val) = if let Some(dot) = rest.iter().position(|&b| b == b'.') {
        let (s_part, frac_part) = (&rest[..dot], &rest[dot + 1..]);
        if frac_part.is_empty() || !frac_part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let ms = u64::from(frac_part[0] - b'0') * 100
            + frac_part.get(1).map_or(0, |b| u64::from(b - b'0')) * 10
            + frac_part.get(2).map_or(0, |b| u64::from(b - b'0'));
        (s_part, ms)
    } else {
        (rest, 0)
    };
    if sec_bytes.len() != 2 {
        return None;
    }
    let second = parse_ascii_digits(sec_bytes)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?;
    secs.checked_mul(1000)?.checked_add(ms_val)
}

pub fn clip_str(value: &str, max: usize) -> String {
    value.trim().chars().take(max).collect()
}

pub fn strip_controls(value: &str, keep_newlines: bool) -> String {
    value
        .chars()
        .filter(|c| !c.is_control() || (keep_newlines && (*c == '\n' || *c == '\r')))
        .collect()
}

pub fn clean_collapsed(value: &str, max: usize) -> String {
    strip_controls(value, false)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

pub fn address_in(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    for token in lower.split(|c: char| {
        !c.is_ascii_alphanumeric() && !matches!(c, '.' | '_' | '%' | '+' | '-' | '@')
    }) {
        if let Some((local, domain)) = token.split_once('@') {
            if !local.is_empty()
                && !domain.is_empty()
                && !domain.contains('@')
                && domain.contains('.')
                && domain.rsplit('.').next().is_some_and(|tld| {
                    tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic())
                })
            {
                return token.to_owned();
            }
        }
    }
    String::new()
}

/// Open a regular file without following symlinks/reparse points or hardlink aliases.
pub fn open_regular_file_nofollow(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        inspect_regular_dir(parent)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.message))?;
    }
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(err),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    let (file, _) = guard_open_regular_file_nofollow(path)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.message))?;
    Ok(file)
}

/// Safely read a UTF-8 regular file bounded to `max_bytes`.
pub fn read_regular_text_bounded(path: &Path, max_bytes: u64) -> io::Result<Option<String>> {
    let file = match open_regular_file_nofollow(path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if meta.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Store file exceeds size limit",
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if (bytes.len() as u64) > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Store file exceeds size limit",
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8"))
}

pub fn read_json_or(path: &Path, fallback: Value) -> Result<Value, String> {
    match read_regular_text_bounded(path, MAX_STORE_BYTES) {
        Ok(Some(raw)) => Ok(serde_json::from_str(&raw).unwrap_or(fallback)),
        Ok(None) => Ok(fallback),
        Err(err) => Err(err.to_string()),
    }
}

fn ensure_safe_dir_for_atomic_write(path: &Path) -> Result<(std::path::PathBuf, String), String> {
    ensure_clean_absolute_path(path).map_err(|e| e.message)?;
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "Missing store filename".to_owned())?
        .to_owned();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "Missing parent directory".to_owned())?;

    let mut missing = Vec::new();
    let mut cursor = parent.to_path_buf();
    loop {
        match fs::symlink_metadata(&cursor) {
            Ok(_) => {
                inspect_regular_dir(&cursor).map_err(|e| e.message)?;
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let Some(up) = cursor.parent().map(Path::to_path_buf) else {
                    return Err("Missing parent root directory".to_owned());
                };
                missing.push(cursor);
                cursor = up;
            }
            Err(err) => return Err(err.to_string()),
        }
    }

    for part in missing.into_iter().rev() {
        create_private_dir_nofollow(&part).map_err(|e| e.message)?;
    }

    let (real_parent, _) = inspect_regular_dir(parent).map_err(|e| e.message)?;
    Ok((real_parent, filename))
}

pub fn write_json_atomic(path: &Path, value: &Value, _private_mode: bool) -> Result<(), String> {
    let (parent, filename) = ensure_safe_dir_for_atomic_write(path)?;
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    if (bytes.len() as u64) > MAX_STORE_BYTES {
        return Err("Store file exceeds size limit".into());
    }
    write_file_atomic_nofollow(&parent, &filename, &bytes).map_err(|e| e.message)?;
    Ok(())
}

pub fn is_user_skill_id(id: &str) -> bool {
    let trimmed = id.trim();
    trimmed
        .strip_prefix("user:")
        .and_then(|rest| Uuid::parse_str(rest).ok())
        .is_some()
}

pub fn read_setting_cadence(profile_dir: &Path) -> String {
    let val =
        read_json_or(&profile_dir.join("settings.json"), json!({})).unwrap_or_else(|_| json!({}));
    match val["brainRefreshCadence"].as_str() {
        Some("manual") => "manual".into(),
        Some("weekly") => "weekly".into(),
        _ => "daily".into(),
    }
}

pub fn mark_read_completes_agent_todos(profile_dir: &Path) -> bool {
    read_json_or(&profile_dir.join("settings.json"), json!({}))
        .ok()
        .and_then(|v| v["markReadCompletesAgentTodos"].as_bool())
        .unwrap_or(false)
}

#[derive(Clone, Debug)]
pub struct BrainStore {
    pub user_rules: Vec<Value>,
    pub generated: Option<Value>,
    pub refresh_attempt_at: Option<String>,
    pub categories: Vec<BrainCategory>,
    pub activity: Vec<Value>,
}

impl Default for BrainStore {
    fn default() -> Self {
        Self {
            user_rules: Vec::new(),
            generated: None,
            refresh_attempt_at: None,
            categories: default_categories(),
            activity: Vec::new(),
        }
    }
}

impl BrainStore {
    pub fn load(ai_dir: &Path) -> Self {
        let Ok(Some(raw)) = read_regular_text_bounded(&ai_dir.join("brain.json"), MAX_STORE_BYTES)
        else {
            return Self::default();
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return Self::default();
        };
        let user_rules = map
            .get("userRules")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let generated = map.get("generated").filter(|v| v.is_object()).cloned();
        let refresh_attempt_at = map
            .get("refreshAttemptAt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let parsed_cats = map
            .get("categories")
            .and_then(|v| serde_json::from_value::<Vec<BrainCategory>>(v.clone()).ok())
            .filter(|cats| !cats.is_empty() && !is_legacy_categories(cats))
            .unwrap_or_else(default_categories);
        let activity = map
            .get("activity")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Self {
            user_rules,
            generated,
            refresh_attempt_at,
            categories: parsed_cats,
            activity,
        }
    }

    pub fn save(&self, ai_dir: &Path) -> Result<(), String> {
        let val = json!({
            "userRules": self.user_rules,
            "generated": self.generated,
            "refreshAttemptAt": self.refresh_attempt_at,
            "categories": self.categories,
            "activity": self.activity,
        });
        write_json_atomic(&ai_dir.join("brain.json"), &val, true)
    }

    pub fn push_activity(&mut self, kind: &str, detail: &str) {
        let id = format!(
            "act-{}-{}",
            Uuid::new_v4().simple(),
            self.activity.len() + 1
        );
        let entry = json!({
            "id": id,
            "kind": kind,
            "at": now_iso(),
            "detail": clip_str(detail, 240),
        });
        self.activity.insert(0, entry);
        self.activity.truncate(30);
    }

    pub fn writing_brief(&self) -> String {
        let mut out = Vec::new();
        for rule in &self.user_rules {
            if rule.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let Some(s) = rule
                .get("value")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(format!("- {s}"));
            }
        }
        if let Some(writing) = self
            .generated
            .as_ref()
            .and_then(|g| g.get("writing"))
            .and_then(Value::as_array)
        {
            for item in writing {
                let text = item
                    .as_str()
                    .or_else(|| item.get("value").and_then(Value::as_str));
                if let Some(s) = text.map(str::trim).filter(|s| !s.is_empty()) {
                    out.push(format!("- {s}"));
                }
            }
        }
        out.truncate(8);
        out.join("\n")
    }
}

fn is_legacy_categories(cats: &[BrainCategory]) -> bool {
    if cats.len() != 3 {
        return false;
    }
    cats[0].id == "cat-primary" && cats[1].id == "cat-updates" && cats[2].id == "cat-social"
}

#[derive(Clone, Debug, Default)]
pub struct AgentStore {
    load_error: Option<String>,
    pub installed_skill_ids: Option<Vec<String>>,
    pub runs: Vec<Value>,
    precheck_runs: Vec<Value>,
    pub triage: Option<Value>,
    pub proposals: Vec<Value>,
    pub todos: Map<String, Value>,
    pub schedules: Vec<Value>,
}

impl AgentStore {
    // Serialize read/modify/write sections only. Model calls and event delivery run outside this lock.
    pub fn lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    pub fn load(ai_dir: &Path) -> Self {
        let raw = match read_regular_text_bounded(&ai_dir.join("agent.json"), MAX_STORE_BYTES) {
            Ok(Some(raw)) => raw,
            Ok(None) => return Self::default(),
            Err(err) => {
                return Self {
                    load_error: Some(err.to_string()),
                    ..Self::default()
                }
            }
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return Self {
                load_error: Some("Invalid agent.json".into()),
                ..Self::default()
            };
        };
        Self {
            load_error: None,
            installed_skill_ids: map.get("installedSkillIds").and_then(Value::as_array).map(
                |arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.trim().to_owned()))
                        .filter(|s| !s.is_empty())
                        .collect()
                },
            ),
            runs: map
                .get("runs")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            precheck_runs: map
                .get("precheckRuns")
                .and_then(Value::as_array)
                .map(|runs| runs.iter().take(RUN_HISTORY_KEEP).cloned().collect())
                .unwrap_or_default(),
            triage: map.get("triage").filter(|v| v.is_object()).cloned(),
            proposals: map
                .get("proposals")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            todos: {
                let mut todos = map
                    .get("todos")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                Self::prune_todos_map(&mut todos);
                todos
            },
            schedules: map
                .get("schedules")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        }
    }

    pub fn prune_todos_map(todos: &mut Map<String, Value>) {
        if todos.len() <= MAX_TODOS {
            return;
        }
        let mut entries: Vec<(u64, String)> = todos
            .iter()
            .map(|(k, v)| (parse_iso_opt(v["at"].as_str()).unwrap_or(0), k.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let remove_count = todos.len() - MAX_TODOS;
        for (_, key) in entries.into_iter().take(remove_count) {
            todos.remove(&key);
        }
    }

    pub fn set_todo(&mut self, message_id: String, status: &str, at: String) {
        self.todos
            .insert(message_id, json!({ "status": status, "at": at }));
        Self::prune_todos_map(&mut self.todos);
    }

    pub fn save(&self, ai_dir: &Path) -> Result<(), String> {
        if let Some(err) = &self.load_error {
            return Err(format!("Agent data could not be read. {err}"));
        }
        let todos = if self.todos.len() > MAX_TODOS {
            let mut pruned = self.todos.clone();
            Self::prune_todos_map(&mut pruned);
            pruned
        } else {
            self.todos.clone()
        };
        let val = json!({
            "installedSkillIds": self.installed_skill_ids,
            "runs": self.runs,
            "precheckRuns": self.precheck_runs,
            "triage": self.triage,
            "proposals": self.proposals,
            "todos": todos,
            "schedules": self.schedules,
        });
        write_json_atomic(&ai_dir.join("agent.json"), &val, false)
    }

    pub(crate) fn has_load_error(&self) -> bool {
        self.load_error.is_some()
    }

    fn next_run_sequence(&self) -> u64 {
        self.runs
            .iter()
            .chain(&self.precheck_runs)
            .filter_map(|row| row["seq"].as_u64())
            .max()
            .unwrap_or_default()
            .saturating_add(1)
    }

    pub fn remember_run(&mut self, mut entry: Value) {
        entry["seq"] = json!(self.next_run_sequence());
        self.runs.insert(0, entry);
        self.runs.truncate(RUN_HISTORY_KEEP);
    }

    pub fn remember_precheck_block(&mut self, skill_key: &str, reason: &str, mut entry: Value) {
        entry["seq"] = json!(self.next_run_sequence());
        let mut count = 1u64;
        self.precheck_runs.retain(|row| {
            let same = row["skillId"].as_str().or_else(|| row["kind"].as_str()) == Some(skill_key)
                && row["reason"].as_str() == Some(reason);
            if same {
                count = count.saturating_add(row["collapsedCount"].as_u64().unwrap_or(1).max(1));
            }
            !same
        });
        entry["collapsedCount"] = json!(count);
        self.precheck_runs.insert(0, entry);
        self.precheck_runs.truncate(RUN_HISTORY_KEEP);
    }

    pub fn recent_runs(&self) -> Vec<&Value> {
        let mut runs: Vec<_> = self
            .runs
            .iter()
            .take(RUN_HISTORY_KEEP)
            .chain(&self.precheck_runs)
            .collect();
        runs.sort_by_key(|row| {
            std::cmp::Reverse((
                parse_iso_opt(row["at"].as_str()).unwrap_or_default(),
                row["seq"].as_u64().unwrap_or_default(),
            ))
        });
        runs
    }
}

pub fn skill_input_fingerprint(
    prompt: &Value,
    skill: &SkillDef,
    folder_paths: Vec<&str>,
) -> String {
    let input = json!([
        "skill-input-v1",
        skill.id,
        skill.instruction,
        skill.calendar,
        skill.person,
        prompt,
        folder_paths
    ]);
    crate::consent_client::sha256_hex(input.to_string().as_bytes())
}

pub fn load_custom_document(ai_dir: &Path) -> Result<(Map<String, Value>, Vec<Value>), String> {
    let path = ai_dir.join("custom-skills.json");
    let raw = match read_regular_text_bounded(&path, MAX_STORE_BYTES) {
        Ok(Some(s)) => s,
        Ok(None) => return Ok((Map::new(), Vec::new())),
        Err(_) => {
            return Err("Custom skills could not be read. The file was left in place.".into())
        }
    };
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|_| "Custom skills could not be read. The file was left in place.".to_owned())?;
    let Some(mut obj) = parsed.as_object().cloned() else {
        return Ok((Map::new(), Vec::new()));
    };
    let skills = obj
        .remove("skills")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    Ok((obj, skills))
}

pub fn save_custom_document(
    ai_dir: &Path,
    mut meta: Map<String, Value>,
    skills: Vec<Value>,
) -> Result<(), String> {
    meta.insert("skills".into(), Value::Array(skills));
    write_json_atomic(
        &ai_dir.join("custom-skills.json"),
        &Value::Object(meta),
        true,
    )
}

pub fn list_custom_skills(ai_dir: &Path) -> Vec<SkillDef> {
    let Ok((_, raw_skills)) = load_custom_document(ai_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_skills {
        let Some(id) = raw.get("id").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !is_user_skill_id(id) || !seen.insert(id.to_owned()) {
            continue;
        }
        let name = clean_collapsed(raw["name"].as_str().unwrap_or(""), MAX_SKILL_NAME);
        let instruction = strip_controls(raw["instruction"].as_str().unwrap_or(""), true)
            .replace("\r\n", "\n")
            .trim()
            .chars()
            .take(MAX_SKILL_INSTRUCTION)
            .collect::<String>();
        if name.is_empty() || instruction.is_empty() {
            continue;
        }
        let description = clean_collapsed(
            raw["description"].as_str().unwrap_or(""),
            MAX_SKILL_DESCRIPTION,
        );
        out.push(SkillDef {
            id: id.to_owned(),
            name,
            description,
            instruction,
            source: "user",
            moves: raw["moves"].as_bool().unwrap_or(false),
            calendar: raw["calendar"].as_bool().unwrap_or(false),
            person: raw["person"].as_bool().unwrap_or(false),
        });
    }
    out
}

pub fn all_skills(ai_dir: &Path) -> Vec<SkillDef> {
    let mut out = builtin_catalog();
    out.extend(list_custom_skills(ai_dir));
    out
}

pub fn skill_by_id(ai_dir: &Path, id: &str) -> Option<SkillDef> {
    all_skills(ai_dir).into_iter().find(|s| s.id == id)
}

pub fn installed_skill_ids(ai_dir: &Path, store: &AgentStore) -> Vec<String> {
    let custom: Vec<String> = list_custom_skills(ai_dir)
        .into_iter()
        .map(|s| s.id)
        .collect();
    let catalog: Vec<String> = builtin_catalog().into_iter().map(|s| s.id).collect();
    let mut known: HashSet<String> = catalog.iter().cloned().collect();
    for id in &custom {
        known.insert(id.clone());
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |id: String| {
        if !id.is_empty() && seen.insert(id.clone()) {
            out.push(id);
        }
    };
    match &store.installed_skill_ids {
        None => {
            for id in catalog.into_iter().chain(custom) {
                push(id);
            }
        }
        Some(stored) => {
            for id in stored {
                if known.contains(id) || is_user_skill_id(id) {
                    push(id.clone());
                }
            }
            for id in custom {
                push(id);
            }
        }
    }
    out
}

pub fn public_skill(skill: &SkillDef, schedule: Option<&Value>) -> Value {
    let paused = schedule
        .and_then(|s| s["paused"].as_bool())
        .unwrap_or(false);
    let active = schedule.is_some() && !paused;
    let kind = schedule.and_then(|s| s["kind"].as_str()).unwrap_or("");
    let schedule_mode = if schedule.is_none() {
        "disabled"
    } else if paused {
        "paused"
    } else {
        kind
    };
    let every_minutes = if kind == "interval" {
        schedule.and_then(|s| s["everyMinutes"].as_u64())
    } else {
        None
    };
    let cron = if kind == "cron" {
        schedule.and_then(|s| s["cron"].as_str()).unwrap_or("")
    } else {
        ""
    };
    let schedule_note = match schedule {
        None => SCHEDULE_NOTE.to_owned(),
        Some(_) if paused => "Paused. This skill runs only when you ask.".to_owned(),
        Some(_) if kind == "interval" => format!(
            "Every {} minutes while Morrow Mail is open. Nothing is sent.",
            every_minutes.unwrap_or(60)
        ),
        Some(_) => format!("Cron {cron} while Morrow Mail is open. Nothing is sent."),
    };
    json!({
        "id": skill.id,
        "name": skill.name,
        "description": skill.description,
        "source": skill.source,
        "custom": skill.source == "user",
        "instruction": if skill.source == "user" { &skill.instruction } else { "" },
        "moves": skill.moves,
        "calendar": skill.calendar,
        "person": skill.person,
        "runMode": if active { "scheduled" } else { "on_demand" },
        "schedule": schedule_mode,
        "kind": kind,
        "everyMinutes": every_minutes,
        "cron": cron,
        "paused": paused,
        "nextRunAt": schedule.and_then(|s| s["nextRunAt"].as_str()).filter(|s| !s.is_empty()),
        "lastRunAt": schedule.and_then(|s| s["lastRunAt"].as_str()).filter(|s| !s.is_empty()),
        "lastError": schedule.and_then(|s| s["lastError"].as_str()).unwrap_or(""),
        "contactEmail": schedule.and_then(|s| s["contactEmail"].as_str()).unwrap_or(""),
        "scheduleNote": schedule_note,
    })
}

pub fn list_home_skills(ai_dir: &Path, store: &AgentStore) -> Vec<Value> {
    let mut by_id = BTreeMap::new();
    for sched in &store.schedules {
        if let Some(id) = sched["skillId"].as_str() {
            by_id.insert(id.to_owned(), sched);
        }
    }
    installed_skill_ids(ai_dir, store)
        .into_iter()
        .filter_map(|id| skill_by_id(ai_dir, &id))
        .map(|skill| public_skill(&skill, by_id.get(&skill.id).copied()))
        .collect()
}

pub fn list_library_skills(ai_dir: &Path, store: &AgentStore) -> Vec<Value> {
    let installed: HashSet<String> = installed_skill_ids(ai_dir, store).into_iter().collect();
    builtin_catalog()
        .into_iter()
        .filter(|s| !installed.contains(&s.id))
        .map(|s| public_skill(&s, None))
        .collect()
}

pub fn read_memory(ai_dir: &Path) -> Value {
    let val = read_json_or(&ai_dir.join("agent-memory.json"), json!({ "notes": "" }))
        .unwrap_or_else(|_| json!({ "notes": "" }));
    let notes = clip_str(val["notes"].as_str().unwrap_or(""), 2000);
    json!({ "notes": notes })
}

pub fn write_memory(ai_dir: &Path, notes: &str) -> Result<Value, String> {
    let clipped = clip_str(notes, 2000);
    let doc = json!({ "notes": clipped });
    write_json_atomic(&ai_dir.join("agent-memory.json"), &doc, true)?;
    Ok(doc)
}

fn chat_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn json_byte_len(value: &Value) -> usize {
    serde_json::to_vec(value)
        .map(|b| b.len())
        .unwrap_or(usize::MAX)
}

fn bound_chat_turn(next: &mut Value) {
    if json_byte_len(next) <= MAX_CHAT_TURN_BYTES {
        return;
    }
    for (key, empty) in [
        ("triage", Value::Null),
        ("reply", Value::Null),
        ("sections", json!([])),
        ("drafts", json!([])),
        ("followUps", json!([])),
        ("proposals", json!([])),
    ] {
        if let Some(obj) = next.as_object_mut() {
            obj.insert(key.to_owned(), empty);
        }
        if json_byte_len(next) <= MAX_CHAT_TURN_BYTES {
            return;
        }
    }
    if let Some(text) = next.get("text").and_then(Value::as_str).map(str::to_owned) {
        next["text"] = json!(clip_str(&text, 2000));
    }
}

fn read_turns_unlocked(ai_dir: &Path) -> Result<Vec<Value>, String> {
    let path = ai_dir.join("agent-chat.json");
    let raw = match read_regular_text_bounded(&path, MAX_STORE_BYTES) {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(Vec::new()),
        Err(err) => return Err(format!("Agent chat history could not be read. {err}")),
    };
    let val: Value = serde_json::from_str(&raw)
        .map_err(|_| "Agent chat history could not be read. Invalid agent-chat.json".to_owned())?;
    let Some(obj) = val.as_object() else {
        return Err("Agent chat history could not be read. Invalid agent-chat.json".to_owned());
    };
    let turns_val = match obj.get("turns") {
        Some(Value::Array(arr)) => arr,
        None => return Ok(Vec::new()),
        Some(_) => {
            return Err("Agent chat history could not be read. Invalid agent-chat.json".to_owned());
        }
    };
    let mut turns: Vec<Value> = turns_val
        .iter()
        .filter(|t| matches!(t["role"].as_str(), Some("user" | "agent")))
        .cloned()
        .collect();
    if turns.len() > CHAT_KEEP {
        let keep_from = turns.len() - CHAT_KEEP;
        turns = turns.split_off(keep_from);
    }
    Ok(turns)
}

pub fn read_turns(ai_dir: &Path) -> Result<Vec<Value>, String> {
    let _guard = chat_lock();
    read_turns_unlocked(ai_dir)
}

pub fn append_chat_turn(ai_dir: &Path, turn: Value) -> Result<(Value, Vec<Value>), String> {
    let _guard = chat_lock();
    let mut turns = read_turns_unlocked(ai_dir)?;
    let role = if turn["role"].as_str() == Some("user") {
        "user"
    } else {
        "agent"
    };
    let mut next = json!({
        "id": format!("turn-{}", Uuid::new_v4().simple()),
        "at": now_iso(),
        "role": role,
        "kind": clip_str(turn["kind"].as_str().unwrap_or("chat"), 20),
        "text": clip_str(turn["text"].as_str().unwrap_or(""), 4000),
        "error": turn["error"].as_bool().unwrap_or(false),
        "name": clip_str(turn["name"].as_str().unwrap_or(""), 120),
        "skillId": clip_str(turn["skillId"].as_str().unwrap_or(""), 80),
        "note": clip_str(turn["note"].as_str().unwrap_or(""), 400),
        "sections": turn["sections"].as_array().cloned().unwrap_or_default(),
        "drafts": turn["drafts"].as_array().cloned().unwrap_or_default(),
        "followUps": turn["followUps"].as_array().cloned().unwrap_or_default(),
        "proposals": turn["proposals"].as_array().cloned().unwrap_or_default(),
        "triage": if turn["triage"].is_object() { turn["triage"].clone() } else { Value::Null },
        "reply": if turn["reply"].is_object() { turn["reply"].clone() } else { Value::Null },
    });
    bound_chat_turn(&mut next);
    turns.push(next.clone());
    if turns.len() > CHAT_KEEP {
        let keep_from = turns.len() - CHAT_KEEP;
        turns = turns.split_off(keep_from);
    }
    loop {
        let doc = json!({ "version": 1, "turns": turns });
        let bytes_len = serde_json::to_vec_pretty(&doc)
            .map(|b| b.len() as u64)
            .unwrap_or(u64::MAX);
        if bytes_len <= MAX_STORE_BYTES || turns.len() <= 1 {
            write_json_atomic(&ai_dir.join("agent-chat.json"), &doc, true)?;
            break;
        }
        turns.remove(0);
    }
    Ok((next, turns))
}

#[derive(Clone, Debug)]
struct CronField {
    allowed: Vec<u32>,
}

impl CronField {
    fn first(&self) -> u32 {
        self.allowed[0]
    }

    fn next_at_or_after(&self, value: u32) -> Option<u32> {
        let idx = self.allowed.partition_point(|&v| v < value);
        self.allowed.get(idx).copied()
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn parse_cron_digits(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    Some(text.bytes().fold(0u32, |n, ch| {
        n.saturating_mul(10).saturating_add(u32::from(ch - b'0'))
    }))
}

fn parse_cron_field(
    token: &str,
    min: u32,
    max: u32,
    allow_seven_sunday: bool,
) -> Option<CronField> {
    let field_max = if allow_seven_sunday { max.max(7) } else { max };
    let mut allowed = vec![false; (max + 1) as usize];
    for part in token.split(',') {
        let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
            let s = parse_cron_digits(rhs)?;
            if s == 0 {
                return None;
            }
            (lhs, s)
        } else {
            (part, 1)
        };
        let (start, end) = if range_part == "*" {
            (min, field_max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let s = parse_cron_digits(a)?;
            let e = parse_cron_digits(b)?;
            if s > e || s < min || e > field_max {
                return None;
            }
            (s, e)
        } else {
            let v = parse_cron_digits(range_part)?;
            if v < min || v > field_max {
                return None;
            }
            (v, v)
        };
        let mut cur = start;
        while cur <= end {
            let mapped = if allow_seven_sunday && cur == 7 {
                0
            } else {
                cur
            };
            allowed[mapped as usize] = true;
            match cur.checked_add(step) {
                Some(next) => cur = next,
                None => break,
            }
        }
    }
    let vals: Vec<u32> = allowed
        .iter()
        .enumerate()
        .filter_map(|(idx, &on)| on.then_some(idx as u32))
        .collect();
    (!vals.is_empty()).then_some(CronField { allowed: vals })
}

pub fn next_cron_ms(expr: &str, from_ms: u64) -> Option<u64> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    let minutes = parse_cron_field(fields[0], 0, 59, false)?;
    let hours = parse_cron_field(fields[1], 0, 23, false)?;
    let dom = parse_cron_field(fields[2], 1, 31, false)?;
    let months = parse_cron_field(fields[3], 1, 12, false)?;
    let dow = parse_cron_field(fields[4], 0, 6, true)?;

    // Start from the next whole minute after from_ms and jump forward across
    // year/month/day/hour/minute fields. Span up to 8 years so leap-day schedules
    // (including across non-leap century boundaries like 2096 -> 2104) resolve
    // while impossible dates (e.g. Feb 31) fail fast in microseconds.
    let start_min = (from_ms / 60_000).checked_add(1)?;
    let start_secs = i64::try_from(start_min.checked_mul(60)?).ok()?;
    let start_days = start_secs.div_euclid(86_400);
    let start_sod = start_secs.rem_euclid(86_400) as u32;
    let (start_year, mut month, mut day) = civil_from_days(start_days);
    let mut year = start_year;
    let mut hour = start_sod / 3600;
    let mut minute = (start_sod % 3600) / 60;
    let max_year = start_year.saturating_add(8);

    while year <= max_year {
        match months.next_at_or_after(month) {
            Some(m) if m == month => {}
            Some(m) => {
                month = m;
                day = 1;
                hour = 0;
                minute = 0;
            }
            None => {
                year = year.checked_add(1)?;
                month = months.first();
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }
        }

        let dim = days_in_month(year, month);
        let mut found_day = None;
        let mut candidate_day = day;
        while let Some(d) = dom.next_at_or_after(candidate_day) {
            if d > dim {
                break;
            }
            let days = days_from_civil(year, month, d)?;
            if dow.allowed.binary_search(&weekday_from_days(days)).is_ok() {
                found_day = Some(d);
                break;
            }
            candidate_day = d + 1;
        }
        match found_day {
            Some(d) if d == day => {}
            Some(d) => {
                day = d;
                hour = 0;
                minute = 0;
            }
            None => {
                if month == 12 {
                    year = year.checked_add(1)?;
                    month = months.first();
                } else {
                    month += 1;
                }
                day = 1;
                hour = 0;
                minute = 0;
                continue;
            }
        }

        match hours.next_at_or_after(hour) {
            Some(h) if h == hour => {}
            Some(h) => {
                hour = h;
                minute = 0;
            }
            None => {
                day += 1;
                hour = 0;
                minute = 0;
                if day > dim {
                    if month == 12 {
                        year = year.checked_add(1)?;
                        month = months.first();
                    } else {
                        month += 1;
                    }
                    day = 1;
                }
                continue;
            }
        }

        match minutes.next_at_or_after(minute) {
            Some(min) => {
                let days = days_from_civil(year, month, day)?;
                let total_secs = days
                    .checked_mul(86_400)?
                    .checked_add(i64::from(hour) * 3600 + i64::from(min) * 60)?;
                return u64::try_from(total_secs).ok()?.checked_mul(1_000);
            }
            None => {
                hour += 1;
                minute = 0;
                if hour >= 24 {
                    day += 1;
                    hour = 0;
                    if day > dim {
                        if month == 12 {
                            year = year.checked_add(1)?;
                            month = months.first();
                        } else {
                            month += 1;
                        }
                        day = 1;
                    }
                }
                continue;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn prechecks_keep_full_execution_history_and_sort_same_time_by_sequence() {
        let dir = TempDir::new().unwrap();
        let mut store = AgentStore::default();
        let at = "2026-12-19T08:00:00.000Z";
        for id in 0..40 {
            store.remember_run(json!({ "id": id, "at": at, "status": "completed" }));
        }
        for number in 0..45 {
            let skill = format!("skill-{number}");
            store.remember_precheck_block(
                &skill,
                "empty_cache",
                json!({ "skillId": skill, "at": at, "status": "not_started", "reason": "empty_cache" }),
            );
        }
        store.save(dir.path()).unwrap();
        let mut store = AgentStore::load(dir.path());
        for reason in ["empty_cache", "consent_required"] {
            store.remember_precheck_block(
                "skill-44",
                reason,
                json!({ "skillId": "skill-44", "at": at, "status": "not_started", "reason": reason }),
            );
        }
        let history = store.recent_runs();
        assert_eq!(history.len(), 80);
        assert_eq!(history[0]["reason"], "consent_required");
        assert_eq!(history[0]["collapsedCount"], 1);
        assert_eq!(history[1]["reason"], "empty_cache");
        assert_eq!(history[1]["collapsedCount"], 2);
        assert_eq!(history[0]["seq"], 87);
        assert_eq!(history[40]["id"], 39);
        assert_eq!(history[79]["id"], 0);
    }

    #[test]
    fn write_json_atomic_guards_parent_symlinks_traversal_and_0o700_dirs() {
        let dir = TempDir::new().unwrap();

        assert!(write_json_atomic(Path::new("relative.json"), &json!({}), true).is_err());
        assert!(write_json_atomic(&dir.path().join("..").join("escape.json"), &json!({}), true).is_err());

        let nested_file = dir.path().join("nested").join("deep").join("brain.json");
        write_json_atomic(&nested_file, &json!({ "ok": true }), true).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            let parent_mode = fs::metadata(dir.path().join("nested")).unwrap().permissions().mode() & 0o777;
            assert_eq!(parent_mode, 0o700);
            let deep_mode = fs::metadata(dir.path().join("nested").join("deep")).unwrap().permissions().mode() & 0o777;
            assert_eq!(deep_mode, 0o700);
            let file_mode = fs::metadata(&nested_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);

            let real_dir = dir.path().join("real-dir");
            fs::create_dir_all(&real_dir).unwrap();
            let sym_dir = dir.path().join("sym-dir");
            symlink(&real_dir, &sym_dir).unwrap();
            assert!(
                write_json_atomic(&sym_dir.join("brain.json"), &json!({ "bad": 1 }), true).is_err(),
                "must refuse symlinked parent directory"
            );
            assert!(
                write_json_atomic(&sym_dir.join("sub").join("brain.json"), &json!({ "bad": 1 }), true).is_err(),
                "must refuse symlinked ancestor directory"
            );

            let target = dir.path().join("outside.json");
            fs::write(&target, "{}").unwrap();
            let sym_file = dir.path().join("sym-file.json");
            symlink(&target, &sym_file).unwrap();
            assert!(
                write_json_atomic(&sym_file, &json!({ "bad": 1 }), true).is_err(),
                "must refuse symlinked destination file"
            );
        }
    }

    #[test]
    fn r10_days_from_civil_and_parse_iso_reject_overflow() {
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil((i64::MAX / 400) * 400, 1, 1), None);
        assert_eq!(days_from_civil(1970, 1, 1), Some(0));
        assert!(parse_iso_opt(Some("2026-12-08T10:00:00.123Z")).is_some());
        assert_eq!(parse_iso_opt(Some("0000-01-01T00:00:00Z")), None);
    }

    #[test]
    fn r11_cron_supports_0_to_7_sunday_without_wrap_and_rejects_overflow_panic() {
        // 2026-12-14T00:00:00.000Z is a Monday.
        let mon_midnight_ms = parse_iso_opt(Some("2026-12-14T00:00:00Z")).unwrap();
        let mon_0900_ms = parse_iso_opt(Some("2026-12-14T09:00:00Z")).unwrap();
        let sun_0900_ms = parse_iso_opt(Some("2026-12-20T09:00:00Z")).unwrap();
        let fri_0900_ms = parse_iso_opt(Some("2026-12-18T09:00:00Z")).unwrap();

        // 1-7 and 0-7 must both cover every day of the week (starting Monday 09:00, not skipping to Sunday).
        assert_eq!(next_cron_ms("0 9 * * 1-7", mon_midnight_ms), Some(mon_0900_ms));
        assert_eq!(next_cron_ms("0 9 * * 0-7", mon_midnight_ms), Some(mon_0900_ms));

        // 7 and 7-7 mean Sunday only; 5-7/2 means Friday and Sunday.
        assert_eq!(next_cron_ms("0 9 * * 7", mon_midnight_ms), Some(sun_0900_ms));
        assert_eq!(next_cron_ms("0 9 * * 7-7", mon_midnight_ms), Some(sun_0900_ms));
        assert_eq!(next_cron_ms("0 9 * * 5-7/2", mon_midnight_ms), Some(fri_0900_ms));
        assert_eq!(
            next_cron_ms("0 9 * * 5-7/2", fri_0900_ms),
            Some(sun_0900_ms)
        );

        // Inverted/invalid weekday or step expressions return None cleanly.
        assert_eq!(next_cron_ms("0 9 * * 7-1", mon_midnight_ms), None);
        assert_eq!(next_cron_ms("0 9 * * 8", mon_midnight_ms), None);
        assert_eq!(next_cron_ms("0 9 * * 1-5/0", mon_midnight_ms), None);
        assert_eq!(next_cron_ms("0 9 * * 1-5/+2", mon_midnight_ms), None);

        // Oversized stride never panics with u32 overflow and matches the start value (Monday).
        assert_eq!(
            next_cron_ms("0 9 * * 1-5/4294967295", mon_midnight_ms),
            Some(mon_0900_ms)
        );
        assert_eq!(
            next_cron_ms("0 9 * * 1-5/99999999999", mon_midnight_ms),
            Some(mon_0900_ms)
        );
        assert_eq!(
            next_cron_ms("0 9 * * 1-5/4294967295", mon_0900_ms),
            Some(parse_iso_opt(Some("2026-12-21T09:00:00Z")).unwrap())
        );
    }

    #[test]
    fn r13_parse_iso_opt_handles_fractional_seconds_and_rejects_malformed_utf8_without_panic() {
        let base_ms = parse_iso_opt(Some("2026-12-15T12:00:00Z")).unwrap();
        assert_eq!(parse_iso_opt(Some("2026-12-15t12:00:00z")), Some(base_ms));
        // 1, 2, 3, and 6 fractional digits
        assert_eq!(
            parse_iso_opt(Some("2026-12-15T12:00:00.1Z")),
            Some(base_ms + 100)
        );
        assert_eq!(
            parse_iso_opt(Some("2026-12-15T12:00:00.12Z")),
            Some(base_ms + 120)
        );
        assert_eq!(
            parse_iso_opt(Some("2026-12-15T12:00:00.123Z")),
            Some(base_ms + 123)
        );
        assert_eq!(
            parse_iso_opt(Some("2026-12-15T12:00:00.123456Z")),
            Some(base_ms + 123)
        );
        assert_eq!(
            parse_iso_opt(Some("2026-12-15T12:00:00.005Z")),
            Some(base_ms + 5)
        );
        assert_eq!(
            parse_iso_opt(Some("  2026-12-15T12:00:00.5Z  ")),
            Some(base_ms + 500)
        );

        // Negative cases: non-ASCII UTF-8, empty fractional seconds, non-digit tokens, bad lengths
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.1你Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.你Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.123你Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.12aZ")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.+1Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00.1.2Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:00")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:+0Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:000Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:0.1Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:00:你Z")), None);
        assert_eq!(parse_iso_opt(Some("2026-12-15T12:你:00Z")), None);
        assert_eq!(parse_iso_opt(Some("你1-12-15T12:00:00Z")), None);
        assert_eq!(parse_iso_opt(None), None);
    }

    #[test]
    fn w6_next_cron_ms_jump_forward_supports_leap_day_and_fast_fails_invalid_dates() {
        use std::time::{Duration, Instant};

        let from_2025 = parse_iso_opt(Some("2025-03-01T00:00:00Z")).unwrap();
        let leap_2028 = parse_iso_opt(Some("2028-02-29T09:00:00Z")).unwrap();
        assert_eq!(next_cron_ms("0 9 29 2 *", from_2025), Some(leap_2028));

        // 2100 is not a leap year; 8-year span covers 2096-03-01 -> 2104-02-29.
        let from_2096 = parse_iso_opt(Some("2096-03-01T00:00:00Z")).unwrap();
        let leap_2104 = parse_iso_opt(Some("2104-02-29T09:00:00Z")).unwrap();
        assert_eq!(next_cron_ms("0 9 29 2 *", from_2096), Some(leap_2104));

        // Impossible calendar dates must return None in milliseconds (no 527k-minute scan).
        let started = Instant::now();
        assert_eq!(next_cron_ms("0 9 31 2 *", from_2025), None);
        assert_eq!(next_cron_ms("0 9 31 4,6,9,11 *", from_2025), None);
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "impossible cron dates should fail fast, took {:?}",
            started.elapsed()
        );

        // Preserve dom AND dow semantics (Friday the 13th in Feb 2026) and year rollover.
        let from_2026 = parse_iso_opt(Some("2026-01-01T00:00:00Z")).unwrap();
        let fri_13_feb_2026 = parse_iso_opt(Some("2026-02-13T09:00:00Z")).unwrap();
        assert_eq!(next_cron_ms("0 9 13 * 5", from_2026), Some(fri_13_feb_2026));

        let end_of_2026 = parse_iso_opt(Some("2026-12-31T23:58:00Z")).unwrap();
        let start_of_2027 = parse_iso_opt(Some("2027-01-01T00:00:00Z")).unwrap();
        assert_eq!(next_cron_ms("0 0 * * *", end_of_2026), Some(start_of_2027));
    }

    #[test]
    fn todos_are_bounded_with_oldest_eviction_and_lru_refresh() {
        let dir = TempDir::new().unwrap();
        let mut store = AgentStore::default();
        let base_ms = parse_iso_opt(Some("2026-12-01T00:00:00Z")).unwrap();
        for i in 0..(MAX_TODOS + 40) {
            let ts = iso_from_ms(base_ms + (i as u64) * 1_000);
            store.set_todo(format!("msg-{i:04}"), "done", ts);
        }
        assert_eq!(store.todos.len(), MAX_TODOS);
        assert!(
            !store.todos.contains_key("msg-0000"),
            "oldest todo must be evicted"
        );
        assert!(
            !store.todos.contains_key("msg-0039"),
            "oldest 40 todos must be evicted"
        );
        assert!(store.todos.contains_key("msg-0040"));

        // Refreshing msg-0040 moves it to newest (LRU) so the next insert evicts msg-0041 instead.
        let refresh_ts = iso_from_ms(base_ms + ((MAX_TODOS + 100) as u64) * 1_000);
        store.set_todo("msg-0040".into(), "done", refresh_ts);
        let newest_ts = iso_from_ms(base_ms + ((MAX_TODOS + 101) as u64) * 1_000);
        store.set_todo("msg-newest".into(), "done", newest_ts);
        assert_eq!(store.todos.len(), MAX_TODOS);
        assert!(store.todos.contains_key("msg-0040"));
        assert!(!store.todos.contains_key("msg-0041"));
        assert!(store.todos.contains_key("msg-newest"));

        store.save(dir.path()).unwrap();
        let meta = fs::metadata(dir.path().join("agent.json")).unwrap();
        assert!(meta.len() < MAX_STORE_BYTES);

        let reloaded = AgentStore::load(dir.path());
        assert!(!reloaded.has_load_error());
        assert_eq!(reloaded.todos.len(), MAX_TODOS);
    }

    #[test]
    fn chat_turns_serialize_concurrent_appends_bound_payload_and_preserve_unreadable_file() {
        use std::thread;

        let dir = TempDir::new().unwrap();

        // 1. Concurrent appends do not lose updates.
        let mut handles = Vec::new();
        for idx in 0..8 {
            let ai_dir = dir.path().to_path_buf();
            handles.push(thread::spawn(move || {
                append_chat_turn(
                    &ai_dir,
                    json!({ "role": "user", "kind": "chat", "text": format!("msg-{idx}") }),
                )
                .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let turns = read_turns(dir.path()).unwrap();
        assert_eq!(turns.len(), 8);

        // 2. Oversized embedded payload is bounded per turn so agent-chat.json stays small.
        let huge_blob = "x".repeat(MAX_CHAT_TURN_BYTES * 2);
        let (bounded_turn, _) = append_chat_turn(
            dir.path(),
            json!({
                "role": "agent",
                "kind": "skill",
                "text": "Summary survives",
                "triage": { "huge": huge_blob },
                "sections": [{ "blob": "y".repeat(MAX_CHAT_TURN_BYTES) }],
            }),
        )
        .unwrap();
        assert_eq!(bounded_turn["text"], json!("Summary survives"));
        assert!(json_byte_len(&bounded_turn) <= MAX_CHAT_TURN_BYTES);

        // 3. Oversized or corrupt agent-chat.json returns Err and preserves original file intact.
        let chat_path = dir.path().join("agent-chat.json");
        let oversized = vec![b' '; (MAX_STORE_BYTES as usize) + 128];
        fs::write(&chat_path, &oversized).unwrap();
        assert!(read_turns(dir.path()).is_err());
        assert!(append_chat_turn(
            dir.path(),
            json!({ "role": "user", "kind": "chat", "text": "must not wipe" })
        )
        .is_err());
        assert_eq!(
            fs::metadata(&chat_path).unwrap().len(),
            oversized.len() as u64,
            "oversized agent-chat.json must be preserved on disk"
        );

        let corrupt = b"{not-valid-json";
        fs::write(&chat_path, corrupt).unwrap();
        assert!(read_turns(dir.path()).is_err());
        assert!(append_chat_turn(
            dir.path(),
            json!({ "role": "user", "kind": "chat", "text": "must not wipe corrupt" })
        )
        .is_err());
        assert_eq!(
            fs::read(&chat_path).unwrap(),
            corrupt,
            "corrupt agent-chat.json must be preserved on disk"
        );
    }
}
