use crate::{
    consent_client::sha256_hex,
    mailbox,
    store::{
        address_in, clean_collapsed, clip_str, now_iso, now_ms, parse_iso_opt, write_json_atomic,
    },
};
use morrow_ipc_dispatcher::spoke::SpokeHost;
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::{Mutex, MutexGuard},
};

pub const THRESHOLD: u64 = 3;
const MAX_PATTERNS: usize = 80;
const MAX_SENDERS: usize = 12;
const MAX_PATTERN_ID: usize = 2048;
const MAX_OBSERVATIONS: usize = 256;

pub fn pile_id(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "needs-you" | "needs you" | "todo" => Some("needs-you"),
        "fyi" => Some("fyi"),
        "other" => Some("other"),
        _ => None,
    }
}

pub fn pile_name(id: &str) -> &'static str {
    match id {
        "needs-you" => "Needs You",
        "fyi" => "FYI",
        "other" => "Other",
        _ => "",
    }
}

fn action_label(action: &str) -> Option<&'static str> {
    match action {
        "mark-read" => Some("Mark as read"),
        "reply" => Some("Reply"),
        "reply-all" => Some("Reply All"),
        _ => None,
    }
}

fn valid_pattern_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_PATTERN_ID
}

fn encode_component_like_js(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for byte in key.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn make_pattern_id(prefix: &str, key: &str) -> String {
    let encoded = format!("{prefix}{}", encode_component_like_js(key));
    if encoded.len() <= MAX_PATTERN_ID {
        encoded
    } else {
        format!("{prefix}sha256:{}", sha256_hex(key.as_bytes()))
    }
}

#[derive(Clone, Debug, Default)]
struct LearningStore {
    patterns: Vec<Value>,
    revoked: BTreeMap<String, f64>,
}

// Serialize read/modify/write sections on agent-learning.json (mirrors AgentStore::lock()).
fn lock_store() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn load_store(ai_dir: &Path) -> Option<LearningStore> {
    let path = ai_dir.join("agent-learning.json");
    let raw = match crate::store::read_regular_text_bounded(&path, crate::store::MAX_STORE_BYTES) {
        Ok(Some(s)) => s,
        Ok(None) => return Some(LearningStore::default()),
        Err(_) => return None,
    };
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    if parsed["version"].as_u64() != Some(1) {
        return None;
    }
    let raw_patterns = parsed["patterns"].as_array()?;
    if raw_patterns.len() > MAX_PATTERNS {
        return None;
    }
    let raw_revoked = parsed["revoked"].as_object()?;
    let mut patterns = Vec::with_capacity(raw_patterns.len());
    let mut seen_ids = HashSet::new();
    for row in raw_patterns {
        let normalized = normalize_pattern(row)?;
        let id = normalized["id"].as_str()?.to_owned();
        if !seen_ids.insert(id) {
            return None;
        }
        patterns.push(normalized);
    }
    let mut revoked = BTreeMap::new();
    for (k, v) in raw_revoked {
        let num = v.as_f64().filter(|n| n.is_finite())?;
        if !valid_pattern_id(k) {
            return None;
        }
        revoked.insert(k.clone(), num);
    }
    Some(LearningStore { patterns, revoked })
}

fn save_store(ai_dir: &Path, store: &LearningStore) -> Result<(), String> {
    let val = json!({
        "version": 1,
        "patterns": store.patterns,
        "revoked": store.revoked,
    });
    write_json_atomic(&ai_dir.join("agent-learning.json"), &val, false)
}

fn normalize_pattern(row: &Value) -> Option<Value> {
    let obj = row.as_object()?;
    let id = obj.get("id")?.as_str()?;
    let kind = obj.get("kind")?.as_str()?;
    let count = obj.get("count")?.as_u64()?;
    if !valid_pattern_id(id) || !(1..=100_000).contains(&count) {
        return None;
    }
    let learned = obj.get("learned")?.as_bool()?;
    if learned != (count >= THRESHOLD) {
        return None;
    }
    let updated_at = obj.get("updatedAt")?.as_str()?;
    let last_begun_at = match obj.get("lastBegunAt") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_f64().filter(|n| n.is_finite())?),
    };
    let mut begun_ats: Vec<f64> = Vec::new();
    if let Some(arr) = obj.get("begunAts") {
        let items = arr.as_array()?;
        if items.len() > MAX_OBSERVATIONS {
            return None;
        }
        for v in items {
            let n = v.as_f64().filter(|n| n.is_finite())?;
            if !begun_ats.contains(&n) {
                begun_ats.push(n);
            }
        }
    } else if let Some(last) = last_begun_at {
        begun_ats.push(last);
    }

    let mut out = json!({
        "id": id,
        "kind": kind,
        "count": count,
        "learned": learned,
        "updatedAt": updated_at,
        "begunAts": begun_ats,
    });
    if let Some(last) = last_begun_at {
        out["lastBegunAt"] = json!(last);
    }

    match kind {
        "category" => {
            let from_id = pile_id(obj.get("fromCategoryId")?.as_str()?)?;
            let to_id = pile_id(obj.get("toCategoryId")?.as_str()?)?;
            if from_id == to_id {
                return None;
            }
            let from_name = clean_collapsed(obj.get("fromName")?.as_str()?, 40);
            let to_name = clean_collapsed(obj.get("toName")?.as_str()?, 40);
            let raw_senders = obj.get("senders")?.as_array()?;
            if raw_senders.len() > MAX_SENDERS {
                return None;
            }
            let mut senders = Vec::new();
            for s in raw_senders {
                let addr = address_in(s.as_str()?);
                if addr.is_empty() {
                    return None;
                }
                if !senders.contains(&addr) && senders.len() < MAX_SENDERS {
                    senders.push(addr);
                }
            }
            out["fromCategoryId"] = json!(from_id);
            out["toCategoryId"] = json!(to_id);
            out["fromName"] = json!(if from_name.is_empty() {
                pile_name(from_id).to_owned()
            } else {
                from_name
            });
            out["toName"] = json!(if to_name.is_empty() {
                pile_name(to_id).to_owned()
            } else {
                to_name
            });
            out["senders"] = json!(senders);
            Some(out)
        }
        "action" => {
            let action = obj.get("action")?.as_str()?;
            action_label(action)?;
            let scope = obj.get("scope")?.as_str()?;
            if !matches!(scope, "sender" | "thread") {
                return None;
            }
            let raw_key = obj.get("key")?.as_str()?;
            let key = if scope == "sender" {
                address_in(raw_key)
            } else {
                clip_str(raw_key, 120)
            };
            if key.is_empty() {
                return None;
            }
            out["action"] = json!(action);
            out["scope"] = json!(scope);
            out["key"] = json!(key);
            Some(out)
        }
        "suggestion" => {
            let choice = obj.get("choice")?.as_str()?;
            if !matches!(choice, "open" | "dismiss") {
                return None;
            }
            let class_name = clean_collapsed(obj.get("className")?.as_str()?, 80);
            if class_name.is_empty() {
                return None;
            }
            out["choice"] = json!(choice);
            out["className"] = json!(class_name);
            Some(out)
        }
        _ => None,
    }
}

fn row_label(row: &Value) -> String {
    match row["kind"].as_str().unwrap_or("") {
        "category" => format!(
            "{} -> {}",
            row["fromName"].as_str().unwrap_or(""),
            row["toName"].as_str().unwrap_or("")
        ),
        "action" => {
            let action = action_label(row["action"].as_str().unwrap_or("")).unwrap_or("");
            let who = if row["scope"].as_str() == Some("thread") {
                format!("thread {}", row["key"].as_str().unwrap_or(""))
            } else {
                row["key"].as_str().unwrap_or("").to_owned()
            };
            format!("{action} · {who}")
        }
        _ => {
            let verb = if row["choice"].as_str() == Some("dismiss") {
                "Dismiss"
            } else {
                "Open"
            };
            format!("{verb} \"{}\"", row["className"].as_str().unwrap_or(""))
        }
    }
}

fn public_row(row: &Value) -> Value {
    let kind = row["kind"].as_str().unwrap_or("");
    let m = match kind {
        "category" => json!({
            "fromCategoryId": row["fromCategoryId"],
            "toCategoryId": row["toCategoryId"],
            "fromName": row["fromName"],
            "toName": row["toName"],
        }),
        "action" => json!({
            "action": row["action"],
            "scope": row["scope"],
            "key": row["key"],
        }),
        _ => json!({
            "class": row["className"],
            "choice": row["choice"],
        }),
    };
    let mut out = json!({
        "id": row["id"],
        "kind": kind,
        "label": row_label(row),
        "count": row["count"],
        "threshold": THRESHOLD,
        "learned": row["learned"].as_bool() == Some(true),
        "updatedAt": row["updatedAt"].as_str().unwrap_or(""),
        "match": m,
    });
    if kind == "category" {
        out["senders"] = row["senders"].clone();
    } else if kind == "action" {
        out["actionLabel"] =
            json!(action_label(row["action"].as_str().unwrap_or("")).unwrap_or(""));
    }
    out
}

fn choice_stamp(row: &Value) -> f64 {
    if let Some(ts) = row["lastBegunAt"].as_f64().filter(|n| n.is_finite()) {
        return ts;
    }
    parse_iso_opt(row["updatedAt"].as_str()).map_or(0.0, |ms| ms as f64)
}

fn suppressed_classes(patterns: &[Value]) -> Vec<String> {
    let mut times: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    for row in patterns {
        if row["kind"].as_str() != Some("suggestion")
            || row["count"].as_u64().unwrap_or(0) < THRESHOLD
        {
            continue;
        }
        let class_name = row["className"].as_str().unwrap_or("").to_owned();
        if class_name.is_empty() {
            continue;
        }
        let entry = times.entry(class_name).or_insert((0.0, 0.0));
        let stamp = choice_stamp(row);
        if row["choice"].as_str() == Some("open") {
            entry.0 = entry.0.max(stamp);
        } else {
            entry.1 = entry.1.max(stamp);
        }
    }
    times
        .into_iter()
        .filter_map(|(name, (open_ts, dismiss_ts))| {
            (dismiss_ts > 0.0 && dismiss_ts >= open_ts).then_some(name)
        })
        .collect()
}

fn present(store: &LearningStore) -> Value {
    let mut rows: Vec<Value> = store.patterns.iter().map(public_row).collect();
    rows.sort_by(|a, b| {
        let la = a["learned"].as_bool() == Some(true);
        let lb = b["learned"].as_bool() == Some(true);
        lb.cmp(&la)
            .then_with(|| {
                let ua = a["updatedAt"].as_str().unwrap_or("");
                let ub = b["updatedAt"].as_str().unwrap_or("");
                ub.cmp(ua)
            })
            .then_with(|| {
                let aa = a["label"].as_str().unwrap_or("");
                let bb = b["label"].as_str().unwrap_or("");
                aa.cmp(bb)
            })
            .then_with(|| Ordering::Equal)
    });
    json!({
        "threshold": THRESHOLD,
        "patterns": rows,
        "suppressed": suppressed_classes(&store.patterns),
    })
}

pub fn list(ai_dir: &Path) -> Option<Value> {
    load_store(ai_dir).map(|s| present(&s))
}

pub fn view_or_empty(ai_dir: &Path) -> Value {
    list(ai_dir)
        .unwrap_or_else(|| json!({ "threshold": THRESHOLD, "patterns": [], "suppressed": [] }))
}

fn allow_pattern(store: &LearningStore, id: &str, begun_at: Option<f64>) -> bool {
    let Some(&revoked_at) = store.revoked.get(id) else {
        return true;
    };
    begun_at.is_some_and(|t| t > revoked_at)
}

fn bump_pattern(
    store: &mut LearningStore,
    id: &str,
    begun_at: Option<f64>,
    seen: &mut HashSet<String>,
    create: impl FnOnce() -> Value,
) -> Option<usize> {
    if seen.contains(id) || !allow_pattern(store, id, begun_at) {
        return None;
    }
    seen.insert(id.to_owned());
    if let Some(pos) = store
        .patterns
        .iter()
        .position(|r| r["id"].as_str() == Some(id))
    {
        let count = store.patterns[pos]["count"].as_u64().unwrap_or(0);
        if count >= 100_000 {
            return None;
        }
        if let Some(t) = begun_at {
            if store.patterns[pos]["lastBegunAt"].as_f64() == Some(t)
                || store.patterns[pos]["begunAts"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|v| v.as_f64() == Some(t)))
            {
                return None;
            }
        }
        let next_count = count + 1;
        store.patterns[pos]["count"] = json!(next_count);
        store.patterns[pos]["learned"] = json!(next_count >= THRESHOLD);
        store.patterns[pos]["updatedAt"] = json!(now_iso());
        if let Some(t) = begun_at {
            let prev = store.patterns[pos]["lastBegunAt"].as_f64();
            store.patterns[pos]["lastBegunAt"] = json!(prev.map_or(t, |p| p.max(t)));
            let mut ats = store.patterns[pos]["begunAts"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            ats.push(json!(t));
            if ats.len() > MAX_OBSERVATIONS {
                let keep = ats.len() - MAX_OBSERVATIONS;
                ats = ats.split_off(keep);
            }
            store.patterns[pos]["begunAts"] = Value::Array(ats);
        }
        return Some(pos);
    }

    if store.patterns.len() >= MAX_PATTERNS {
        return None;
    }
    let mut created = create();
    created["id"] = json!(id);
    created["count"] = json!(1);
    created["learned"] = json!(1 >= THRESHOLD);
    created["updatedAt"] = json!(now_iso());
    if let Some(t) = begun_at {
        created["lastBegunAt"] = json!(t);
        created["begunAts"] = json!([t]);
    } else {
        created["begunAts"] = json!([]);
    }
    store.patterns.push(created);
    Some(store.patterns.len() - 1)
}

fn sender_of(
    host: Option<&dyn SpokeHost>,
    item: &Value,
    profile_dir: Option<&Path>,
) -> String {
    for key in ["from", "sender", "email"] {
        let addr = address_in(item[key].as_str().unwrap_or(""));
        if !addr.is_empty() {
            return addr;
        }
    }
    let msg_id = clip_str(item["messageId"].as_str().unwrap_or(""), 120);
    if msg_id.is_empty() {
        return String::new();
    }
    if let Some(dir) = profile_dir {
        if let Some(msg) = mailbox::message_by_id_with_host(host, dir, &msg_id) {
            return address_in(&msg.from);
        }
    }
    String::new()
}

fn thread_of(
    host: Option<&dyn SpokeHost>,
    item: &Value,
    profile_dir: Option<&Path>,
) -> String {
    let direct = clip_str(item["threadId"].as_str().unwrap_or(""), 120);
    if !direct.is_empty() {
        return direct;
    }
    let msg_id = clip_str(item["messageId"].as_str().unwrap_or(""), 120);
    if msg_id.is_empty() {
        return String::new();
    }
    if let Some(dir) = profile_dir {
        if let Some(msg) = mailbox::message_by_id_with_host(host, dir, &msg_id) {
            return clip_str(&msg.thread_id, 120);
        }
    }
    String::new()
}

#[cfg(test)]
pub fn observe(ai_dir: &Path, profile_dir: Option<&Path>, input: &Value) -> Option<Value> {
    observe_with_host(None, ai_dir, profile_dir, input)
}

pub fn observe_with_host(
    host: Option<&dyn SpokeHost>,
    ai_dir: &Path,
    profile_dir: Option<&Path>,
    input: &Value,
) -> Option<Value> {
    let _guard = lock_store();
    let mut store = load_store(ai_dir)?;
    let Some(obj) = input.as_object() else {
        return Some(present(&store));
    };
    if obj.get("automatic").and_then(Value::as_bool) == Some(true)
        || matches!(
            obj.get("source").and_then(Value::as_str),
            Some("learned" | "automatic")
        )
    {
        return Some(present(&store));
    }

    let before = serde_json::to_string(&store.patterns).ok();
    let begun_at = obj
        .get("begunAt")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite());
    let mut seen = HashSet::new();
    let items: Vec<&Value> = obj
        .get("items")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).take(40).collect())
        .unwrap_or_default();

    match obj.get("kind").and_then(Value::as_str).unwrap_or("") {
        "category" => {
            if let (Some(from_id), Some(to_id)) = (
                pile_id(
                    obj.get("fromCategoryId")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ),
                pile_id(
                    obj.get("toCategoryId")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ),
            ) {
                if from_id != to_id {
                    let id = format!("category:{from_id}:{to_id}");
                    let mut senders = Vec::new();
                    for item in &items {
                        let addr = sender_of(host, item, profile_dir);
                        if !addr.is_empty() && !senders.contains(&addr) {
                            senders.push(addr);
                        }
                    }
                    let from_name = clean_collapsed(
                        obj.get("fromName").and_then(Value::as_str).unwrap_or(""),
                        40,
                    );
                    let to_name = clean_collapsed(
                        obj.get("toName").and_then(Value::as_str).unwrap_or(""),
                        40,
                    );
                    let fn_str = if from_name.is_empty() {
                        pile_name(from_id).to_owned()
                    } else {
                        from_name
                    };
                    let tn_str = if to_name.is_empty() {
                        pile_name(to_id).to_owned()
                    } else {
                        to_name
                    };
                    if let Some(pos) = bump_pattern(&mut store, &id, begun_at, &mut seen, || {
                        json!({
                            "kind": "category",
                            "fromCategoryId": from_id,
                            "toCategoryId": to_id,
                            "fromName": fn_str,
                            "toName": tn_str,
                            "senders": [],
                        })
                    }) {
                        let mut existing = store.patterns[pos]["senders"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default();
                        for email in senders {
                            if existing.len() >= MAX_SENDERS {
                                break;
                            }
                            if !existing.iter().any(|v| v.as_str() == Some(&email)) {
                                existing.push(json!(email));
                            }
                        }
                        store.patterns[pos]["senders"] = Value::Array(existing);
                    }
                }
            }
        }
        "action" => {
            let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
            if action_label(action).is_some() {
                for item in &items {
                    let email = sender_of(host, item, profile_dir);
                    if !email.is_empty() {
                        let id = make_pattern_id(&format!("action:{action}:sender:"), &email);
                        bump_pattern(&mut store, &id, begun_at, &mut seen, || {
                            json!({
                                "kind": "action",
                                "action": action,
                                "scope": "sender",
                                "key": email,
                            })
                        });
                    }
                    let thread = thread_of(host, item, profile_dir);
                    if !thread.is_empty() {
                        let id = make_pattern_id(&format!("action:{action}:thread:"), &thread);
                        bump_pattern(&mut store, &id, begun_at, &mut seen, || {
                            json!({
                                "kind": "action",
                                "action": action,
                                "scope": "thread",
                                "key": thread,
                            })
                        });
                    }
                }
            }
        }
        "suggestion" => {
            let class_raw = obj
                .get("className")
                .or_else(|| obj.get("class"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let class_name = clean_collapsed(class_raw, 80);
            let choice = obj.get("choice").and_then(Value::as_str).unwrap_or("");
            if !class_name.is_empty() && matches!(choice, "open" | "dismiss") {
                let id = make_pattern_id(&format!("suggestion:{choice}:"), &class_name);
                bump_pattern(&mut store, &id, begun_at, &mut seen, || {
                    json!({
                        "kind": "suggestion",
                        "choice": choice,
                        "className": class_name,
                    })
                });
            }
        }
        _ => {}
    }

    if serde_json::to_string(&store.patterns).ok() != before {
        save_store(ai_dir, &store).ok()?;
    }
    Some(present(&store))
}

pub fn forget(ai_dir: &Path, params: &Value) -> Option<Value> {
    let _guard = lock_store();
    let mut store = load_store(ai_dir)?;
    let id = params["id"].as_str().unwrap_or("").trim();
    if !valid_pattern_id(id) || !store.patterns.iter().any(|r| r["id"].as_str() == Some(id)) {
        return Some(present(&store));
    }
    store.patterns.retain(|r| r["id"].as_str() != Some(id));
    store.revoked.insert(id.to_owned(), now_ms() as f64);
    save_store(ai_dir, &store).ok()?;
    Some(present(&store))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use tempfile::TempDir;

    #[test]
    fn concurrent_observe_and_forget_does_not_lose_updates_or_resurrect_rules() {
        let dir = TempDir::new().unwrap();
        let ai_dir = dir.path().to_path_buf();

        // Pre-seed 20 patterns to forget concurrently while another thread observes 20 new patterns.
        let mut forget_ids = Vec::new();
        for i in 0..20 {
            let class_name = format!("seed-rule-{i}");
            let id = make_pattern_id("suggestion:open:", &class_name);
            forget_ids.push(id);
            for _ in 0..THRESHOLD {
                observe(
                    &ai_dir,
                    None,
                    &json!({
                        "kind": "suggestion",
                        "choice": "open",
                        "className": class_name,
                    }),
                )
                .unwrap();
            }
        }

        let barrier = Arc::new(Barrier::new(2));

        let ai_dir_forget = ai_dir.clone();
        let barrier_forget = Arc::clone(&barrier);
        let forget_ids_clone = forget_ids.clone();
        let t_forget = thread::spawn(move || {
            barrier_forget.wait();
            for id in &forget_ids_clone {
                forget(&ai_dir_forget, &json!({ "id": id })).unwrap();
            }
        });

        let ai_dir_observe = ai_dir.clone();
        let barrier_observe = Arc::clone(&barrier);
        let t_observe = thread::spawn(move || {
            barrier_observe.wait();
            for i in 0..20 {
                observe(
                    &ai_dir_observe,
                    None,
                    &json!({
                        "kind": "suggestion",
                        "choice": "dismiss",
                        "className": format!("live-rule-{i}"),
                    }),
                )
                .unwrap();
            }
        });

        t_forget.join().unwrap();
        t_observe.join().unwrap();

        let store = load_store(&ai_dir).expect("agent-learning.json must remain valid");
        let remaining_ids: HashSet<String> = store
            .patterns
            .iter()
            .filter_map(|p| p["id"].as_str().map(str::to_owned))
            .collect();

        for id in &forget_ids {
            assert!(
                !remaining_ids.contains(id),
                "forgotten rule was resurrected: {id}"
            );
            assert!(
                store.revoked.contains_key(id),
                "forgotten rule lost from revoked map: {id}"
            );
        }
        for i in 0..20 {
            let expected = make_pattern_id("suggestion:dismiss:", &format!("live-rule-{i}"));
            assert!(
                remaining_ids.contains(&expected),
                "observed rule lost under concurrent forget: {expected}"
            );
        }
    }
}
