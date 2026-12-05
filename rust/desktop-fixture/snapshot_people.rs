#![forbid(unsafe_code)]

use super::{super::BRIDGE_REQUEST_BYTES, sender_preview};
use icu_collator::Collator;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const SENDER_PAGE_SIZE: usize = 50;
const SUGGEST_LIMIT: usize = 8;
const EXTRA_SIGHTING_MS: f64 = 604_800_000.0;
const RECIPIENT_BATCH: usize = 128;

pub(super) fn invoke(
    db: &Connection,
    channel: &str,
    payload: &Value,
    accounts: &[(String, String)],
) -> Value {
    let failure = |code, message| {
        json!({
            "success": false, "error": { "code": code, "message": message, "status": 0, "retryable": false }
        })
    };
    let allowed = json!(accounts.iter().map(|(id, _)| id).collect::<Vec<_>>()).to_string();
    let data = if channel == "mail:searchSender" {
        let address = trim(payload["address"].as_str().unwrap_or_default());
        if !sender_address(address) {
            return failure("invalid", "That sender has no email address.");
        }
        sender_history(db, payload, &allowed, address)
            .map_err(|_| ("search", "Local sender history could not be read. Retry."))
    } else {
        suggestions(db, payload["query"].as_str().unwrap_or_default(), &allowed)
            .map(|rows| json!({ "suggestions": rows }))
            .map_err(|_| {
                (
                    "search",
                    "Local recipient suggestions could not be read. Retry.",
                )
            })
    };
    match data {
        Ok(data) => json!({ "success": true, "data": data }),
        Err((code, message)) => failure(code, message),
    }
}

fn trim(text: &str) -> &str {
    text.trim_matches(js_space)
}

fn js_space(ch: char) -> bool {
    (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}'
}

fn angle_addresses(text: &str) -> impl Iterator<Item = &str> {
    text.split('<')
        .skip(1)
        .filter_map(|piece| piece.split_once('>').map(|(address, _)| address))
        .filter(|address| !address.is_empty())
}

fn sender_address(text: &str) -> bool {
    text.len() <= 254
        && text.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && local
                    .bytes()
                    .all(|ch| ch.is_ascii_alphanumeric() || b"._%+-".contains(&ch))
                && domain.rsplit_once('.').is_some_and(|(host, suffix)| {
                    !host.is_empty()
                        && host
                            .bytes()
                            .all(|ch| ch.is_ascii_alphanumeric() || b".-".contains(&ch))
                        && suffix.len() >= 2
                        && suffix.bytes().all(|ch| ch.is_ascii_alphabetic())
                })
        })
}

fn sender_matches(header: &str, address: &str) -> bool {
    let mut angled = angle_addresses(header).peekable();
    if angled.peek().is_some() {
        angled.any(|candidate| trim(candidate).eq_ignore_ascii_case(address))
    } else {
        trim(header).eq_ignore_ascii_case(address)
    }
}

fn message_id(text: &str) -> String {
    let text = trim(text);
    trim(
        text.strip_prefix('<')
            .and_then(|text| text.strip_suffix('>'))
            .unwrap_or(text),
    )
    .to_lowercase()
}

#[derive(Default)]
struct Seen {
    ids: HashSet<String>,
    ordered: Vec<String>,
}

impl Seen {
    fn from_resume(value: &Value) -> Self {
        let mut seen = Self::default();
        for id in value
            .as_array()
            .into_iter()
            .flatten()
            .take(5000)
            .filter_map(Value::as_str)
        {
            seen.add(id);
        }
        seen
    }

    fn add(&mut self, id: &str) {
        if self.ids.insert(id.into()) {
            self.ordered.push(id.into());
        }
    }
}

struct SenderHit {
    id: String,
    order: usize,
    subject: String,
    date: String,
    list_sort_ts: Option<i64>,
    stamp: Option<i64>,
    unread: bool,
    message_id: String,
    rfc: String,
}

fn sender_history(
    db: &Connection,
    payload: &Value,
    allowed: &str,
    address: &str,
) -> rusqlite::Result<Value> {
    let mut account_query = db.prepare(
        "SELECT id, email, COALESCE(label, ''), COALESCE(display_name, '') FROM main.accounts
         WHERE id COLLATE BINARY IN (SELECT value FROM json_each(?1))
         ORDER BY created_at, id COLLATE BINARY",
    )?;
    let accounts = account_query
        .query_map([allowed], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut query = db.prepare(
        "SELECT id, subject, date_iso, list_sort_ts, unread, rfc_message_id,
                from_addr, from_address, from_display_name,
                COALESCE(list_sort_ts, CAST(ROUND(unixepoch(date_iso, 'subsec') * 1000) AS INTEGER))
         FROM main.messages WHERE account_id COLLATE BINARY = ?1 ORDER BY id COLLATE BINARY",
    )?;

    let offset = payload["resume"]["snapshotOffset"]
        .as_u64()
        .and_then(|offset| usize::try_from(offset).ok());
    let resume = if offset.is_some() {
        &Value::Null
    } else {
        &payload["resume"]
    };
    let prefer = payload["preferAccountId"].as_str().unwrap_or_default();
    let retry = payload["retryAccountId"]
        .as_str()
        .filter(|id| !id.is_empty());
    let current = payload["currentId"].as_str();
    let current_rfc = message_id(payload["currentMessageId"].as_str().unwrap_or_default());
    let mut seen_ids = Seen::from_resume(&resume["seenIds"]);
    let mut seen_rfc = Seen::from_resume(&resume["seenRfc"]);
    let mut cursors = Map::new();
    let mut exhausted = Map::new();
    let mut statuses = Map::new();
    let mut summaries = Vec::new();
    let mut groups = Vec::<Vec<SenderHit>>::new();
    let mut by_rfc = HashMap::new();
    let mut survivors = Vec::new();
    let mut whole_snapshot = retry.is_none() && seen_ids.ids.is_empty() && seen_rfc.ids.is_empty();
    let collation = Collator::try_new(Default::default(), Default::default())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;

    for (order, (account, email, label, name)) in accounts.iter().enumerate() {
        let id = account.as_str();
        let was_exhausted = resume["exhausted"][id] == true;
        let refill = retry.map_or(!was_exhausted, |target| target == id);
        // Resolve buffer IDs inside this account's snapshot query before checking From.
        let buffered: HashSet<_> = resume["buffers"][id]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["id"].as_str())
            .collect();
        whole_snapshot &= refill && buffered.is_empty();
        cursors.insert(account.clone(), Value::Null);
        exhausted.insert(account.clone(), json!(refill || was_exhausted));
        statuses.insert(account.clone(), json!({ "status": "ok", "message": "" }));
        summaries.push(json!({
            "accountId": id, "email": email, "label": label, "name": name, "status": "ok", "message": ""
        }));
        if !refill && buffered.is_empty() {
            continue;
        }
        let mut hits = Vec::new();
        let mut rows = query.query([account])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let buffered = buffered.contains(id.as_str());
            if id.is_empty() || seen_ids.ids.contains(&id) || (!refill && !buffered) {
                continue;
            }
            let message_id: String = row.get::<_, Option<_>>(5)?.unwrap_or_default();
            let rfc = self::message_id(&message_id);
            if !buffered && seen_rfc.ids.contains(&rfc) && !rfc.is_empty() {
                continue;
            }
            let from = sender_preview(row.get(6)?, row.get(7)?, row.get(8)?);
            if sender_matches(&from, address) {
                hits.push((
                    buffered,
                    SenderHit {
                        id,
                        order,
                        rfc,
                        message_id,
                        subject: row.get(1)?,
                        date: row.get(2)?,
                        list_sort_ts: row.get(3)?,
                        stamp: row.get(9)?,
                        unread: row.get::<_, i64>(4)? == 1,
                    },
                ));
            }
        }
        hits.sort_by(|(a_buffer, a), (b_buffer, b)| {
            b_buffer
                .cmp(a_buffer)
                .then_with(|| b.stamp.cmp(&a.stamp))
                .then_with(|| collation.compare(&a.id, &b.id))
        });
        for (_, hit) in hits {
            if hit.rfc.is_empty() {
                survivors.push(hit);
            } else {
                let index = *by_rfc.entry(hit.rfc.clone()).or_insert_with(|| {
                    groups.push(Vec::new());
                    groups.len() - 1
                });
                groups[index].push(hit);
            }
        }
    }

    for mut group in groups {
        let winner = group
            .iter()
            .position(|hit| accounts[hit.order].0 == prefer)
            .unwrap_or_else(|| {
                group
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        a.order
                            .cmp(&b.order)
                            .then_with(|| collation.compare(&a.id, &b.id))
                    })
                    .unwrap()
                    .0
            });
        let winner = group.remove(winner);
        seen_rfc.add(&winner.rfc);
        for hit in group {
            seen_ids.add(&hit.id);
        }
        survivors.push(winner);
    }
    survivors.sort_by(|a, b| {
        b.stamp
            .cmp(&a.stamp)
            .then_with(|| (accounts[b.order].0 == prefer).cmp(&(accounts[a.order].0 == prefer)))
            .then_with(|| a.order.cmp(&b.order))
            .then_with(|| collation.compare(&a.id, &b.id))
    });

    // Keep larger continuations within the bridge request limit. The admitted snapshot
    // stays byte-for-byte identical, so the next request can rebuild the same order.
    let start = offset.unwrap_or(0);
    let next_offset = start.saturating_add(SENDER_PAGE_SIZE);
    let more = survivors.len() > next_offset;
    let compact = offset.is_some() || (whole_snapshot && survivors.len() > 64);
    let mut page = Vec::new();
    let mut buffers: HashMap<&str, Vec<Value>> = HashMap::new();
    for (index, row) in survivors.into_iter().skip(start).enumerate() {
        if compact && index == SENDER_PAGE_SIZE {
            break;
        }
        let account = accounts[row.order].0.as_str();
        let public = json!({
            "id": row.id, "accountId": account, "subject": row.subject, "date": row.date,
            "listSortTs": row.list_sort_ts, "unread": row.unread, "messageId": row.message_id,
            "current": current == Some(row.id.as_str()) || (!current_rfc.is_empty() && row.rfc == current_rfc),
        });
        if index < SENDER_PAGE_SIZE {
            seen_ids.add(&row.id);
            page.push(public);
        } else {
            buffers.entry(account).or_default().push(public);
        }
    }
    let all_accounts_done = exhausted.values().all(|value| value == true);
    let resume = json!({ "buffers": buffers, "seenIds": seen_ids.ordered, "seenRfc": seen_rfc.ordered,
        "cursors": cursors, "exhausted": exhausted, "statuses": statuses });
    let needs_offset = whole_snapshot && more && {
        let mut next_payload = payload.clone();
        next_payload["resume"] = resume.clone();
        let request =
            json!({ "channel": "mail:searchSender", "payload": next_payload }).to_string();
        // WKWebView's host JSON serializer escapes slashes before applying its byte limit.
        request.len() + request.bytes().filter(|&byte| byte == b'/').count() > BRIDGE_REQUEST_BYTES
    };
    let resume = if compact || needs_offset {
        json!({ "snapshotOffset": next_offset })
    } else {
        resume
    };
    Ok(json!({
        "rows": page, "accounts": summaries, "exhausted": !more && all_accounts_done, "resume": resume,
    }))
}

fn recipient_address(text: &str) -> Option<String> {
    let text = trim(text);
    if text.contains(['\r', '\n', '\0']) {
        return None;
    }
    let bare = trim(angle_addresses(text).next().unwrap_or(text));
    let (local, domain) = bare.split_once('@')?;
    if local.is_empty()
        || !domain
            .char_indices()
            .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
        || domain.contains('@')
        || bare
            .chars()
            .any(|ch| js_space(ch) || matches!(ch, '<' | '>' | ',' | ';' | ':' | '"' | '\\'))
    {
        return None;
    }
    Some(bare.to_lowercase())
}

fn clean_name(text: &str) -> &str {
    let text = trim(text);
    let text = if !text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) {
        trim(
            text.strip_prefix('"')
                .and_then(|text| text.strip_suffix('"'))
                .unwrap_or(text),
        )
    } else {
        text
    };
    if text.encode_utf16().count() > 200
        || text.contains(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}'))
    {
        ""
    } else {
        text
    }
}

fn header_name<'a>(text: &'a str, email: &str) -> &'a str {
    let Some((name, address)) = trim(text)
        .strip_suffix('>')
        .and_then(|header| header.rsplit_once('<'))
    else {
        return "";
    };
    if address.is_empty() || address.contains('>') {
        ""
    } else {
        recipient_name(name, email)
    }
}

fn recipient_name<'a>(text: &'a str, email: &str) -> &'a str {
    if text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) {
        return "";
    }
    let name = clean_name(text);
    if name.to_lowercase() == email {
        ""
    } else {
        name
    }
}

fn suggestion_query(query: &str) -> Vec<u16> {
    let mut prefix: Vec<_> = query.encode_utf16().take(200).collect();
    let trailing = prefix
        .last()
        .copied()
        .filter(|unit| (0xd800..=0xdbff).contains(unit));
    // Keep a split surrogate in the JS slice through trimming and lowercasing.
    if trailing.is_some() {
        *prefix.last_mut().unwrap() = 0xfffd;
    }
    let text = trim(&String::from_utf16_lossy(&prefix)).to_lowercase();
    let angled;
    let text = if let Some((_, token)) = text.rsplit_once('<') {
        angled = token.replace(['>', '"'], "");
        trim(&angled)
    } else {
        &text
    };
    let text = text.replace(|ch| matches!(ch, '\0'..='\u{1f}'), "");
    let mut units: Vec<_> = text.encode_utf16().collect();
    if let Some(unit) = trailing {
        *units.last_mut().unwrap() = unit;
    }
    units.truncate(200);
    units
}

struct CopyGroup {
    touch: (usize, usize),
    people: HashMap<String, (f64, String)>,
}

#[derive(Default)]
struct Recipient {
    count: usize,
    last_seen: f64,
    name: String,
}

impl Recipient {
    fn score(&self) -> f64 {
        self.last_seen + (self.count - 1) as f64 * EXTRA_SIGHTING_MS
    }

    fn record(&mut self, stamp: f64, name: String) {
        self.count += 1;
        if stamp >= self.last_seen {
            self.last_seen = stamp;
            if !name.is_empty() {
                self.name = name;
            }
        } else if self.name.is_empty() {
            self.name = name;
        }
    }
}

fn suggestions(db: &Connection, query: &str, allowed: &str) -> rusqlite::Result<Vec<Value>> {
    let needle = suggestion_query(query);
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut query = db.prepare(
        "SELECT account_id, id, gmail_id, from_addr, from_address, from_display_name,
                to_json, cc_json, bcc_json, list_sort_ts
         FROM main.messages WHERE is_draft = 0 AND id COLLATE BINARY > ''
           AND account_id COLLATE BINARY IN (SELECT value FROM json_each(?1))
         ORDER BY id COLLATE BINARY",
    )?;
    let mut rows = query.query([allowed])?;
    let mut copies = HashMap::new();
    let mut index = 0;
    while let Some(row) = rows.next()? {
        let account: String = row.get(0)?;
        let id: String = row.get(1)?;
        let gmail_id: Option<String> = row.get(2)?;
        let key = (account, gmail_id.filter(|id| !id.is_empty()).unwrap_or(id));
        let batch = index / RECIPIENT_BATCH;
        let group = copies.entry(key).or_insert_with(|| CopyGroup {
            touch: (batch, index),
            people: HashMap::new(),
        });
        // The worker reapplies touched groups in first-touch order within each batch.
        if group.touch.0 != batch {
            group.touch = (batch, index);
        }
        index += 1;

        let from: String = row.get(3)?;
        let from_address: Option<String> = row.get(4)?;
        let display_name: Option<String> = row.get(5)?;
        let stamp = row.get::<_, Option<i64>>(9)?.unwrap_or(0).max(0) as f64;
        if let Some(email) = from_address
            .as_deref()
            .and_then(recipient_address)
            .or_else(|| recipient_address(&from))
        {
            let name = display_name
                .as_deref()
                .map_or_else(|| header_name(&from, &email), clean_name);
            group
                .people
                .entry(email)
                .or_insert_with(|| (stamp, name.into()));
        }
        for column in 6..=8 {
            let raw: Option<String> = row.get(column)?;
            let Ok(list) = serde_json::from_str::<Vec<Value>>(raw.as_deref().unwrap_or_default())
            else {
                continue;
            };
            for person in list {
                let address = person.as_str().or_else(|| {
                    person["address"]
                        .as_str()
                        .filter(|text| !text.is_empty())
                        .or_else(|| person["email"].as_str())
                });
                let Some(email) = address.and_then(recipient_address) else {
                    continue;
                };
                let name = if let Some(header) = person.as_str() {
                    header_name(header, &email)
                } else {
                    recipient_name(person["name"].as_str().unwrap_or_default(), &email)
                };
                group
                    .people
                    .entry(email)
                    .or_insert_with(|| (stamp, name.into()));
            }
        }
    }
    let mut groups: Vec<_> = copies.into_values().collect();
    groups.sort_unstable_by_key(|group| group.touch);
    let mut people = HashMap::<String, Recipient>::new();
    for group in groups {
        for (email, (stamp, name)) in group.people {
            people.entry(email).or_default().record(stamp, name);
        }
    }
    let matches = |text: &str| {
        text.encode_utf16()
            .collect::<Vec<_>>()
            .windows(needle.len())
            .any(|window| window == needle)
    };
    let mut ranked: Vec<_> = people
        .into_iter()
        .filter(|(email, person)| matches(email) || matches(&person.name.to_lowercase()))
        .collect();
    let collation = Collator::try_new(Default::default(), Default::default())
        .map_err(|_| rusqlite::Error::InvalidQuery)?;
    ranked.sort_by(|(a_email, a), (b_email, b)| {
        b.score()
            .total_cmp(&a.score())
            .then_with(|| b.last_seen.total_cmp(&a.last_seen))
            .then_with(|| collation.compare(a_email, b_email))
            .then_with(|| a_email.cmp(b_email))
    });
    Ok(ranked
        .into_iter()
        .take(SUGGEST_LIMIT)
        .map(|(email, person)| json!({ "email": email, "name": person.name }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::{IsolatedMail, DB};
    use super::*;
    use rusqlite::{params, MAIN_DB};

    fn checkpoint(seed: impl FnOnce(&Connection)) -> (tempfile::TempDir, IsolatedMail) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER, label TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('selected','selected@example.invalid',1,'Work','陳É'),
                ('other','other@example.invalid',1,NULL,NULL),
                ('excluded','excluded@example.test',0,NULL,NULL),
                ('wrong-folder','wrong-folder@example.invalid',0,NULL,NULL);
             CREATE TABLE folders (account_id TEXT, path TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('selected','INBOX','inbox'), ('other','INBOX','inbox'),
                ('excluded','INBOX','inbox'), ('wrong-folder','inbox','inbox');
             CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, sequence INTEGER, generation TEXT);
             INSERT INTO morrow_storage VALUES (1, 0, '01234567-89ab-cdef-0123-456789abcdef');
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT, subject TEXT DEFAULT '',
                date_iso TEXT DEFAULT '', list_sort_ts INTEGER, unread INTEGER DEFAULT 0,
                rfc_message_id TEXT, from_addr TEXT DEFAULT '', from_address TEXT, from_display_name TEXT,
                gmail_id TEXT, to_json TEXT, cc_json TEXT, bcc_json TEXT, is_draft INTEGER DEFAULT 0);",
        ).unwrap();
        seed(&db);
        let profile = tempfile::Builder::new()
            .prefix("morrow-dev-profile-people-")
            .tempdir()
            .unwrap();
        std::fs::write(profile.path().join(DB), &db.serialize(MAIN_DB).unwrap()[..]).unwrap();
        let mail = IsolatedMail::new(profile.path().into());
        (profile, mail)
    }

    #[test]
    fn sender_history_pages_rehydrate_only_exact_scoped_matches() {
        let (_profile, mail) = checkpoint(|db| {
            for index in 0..55 {
                let id = format!("history-{index:02}");
                let rfc = match index {
                    0 => " <ShArEd@example.invalid> ".into(),
                    1 => "shared@example.invalid".into(),
                    _ => format!("<{id}@example.invalid>"),
                };
                db.execute(
                    "INSERT INTO messages (id, account_id, subject, list_sort_ts, from_addr, rfc_message_id, unread)
                     VALUES (?1, ?2, 'SQLite subject', ?3, '陳É <HiStOrY@EXAMPLE.INVALID>', ?4, 1)",
                    params![id, ["selected", "other"][index % 2], index as i64, rfc],
                ).unwrap();
            }
            db.execute_batch(
                "INSERT INTO messages (id, account_id, list_sort_ts, from_addr) VALUES
                 ('wrong-address','selected',100,'history@example.invalid <other@example.invalid>'),
                 ('wrong-inbox','wrong-folder',101,'history@example.invalid'),
                 ('excluded-row','excluded',102,'history@example.invalid');",
            )
            .unwrap();
        });
        let run = |payload| mail.invoke("mail:searchSender", &payload).unwrap();
        assert_eq!(
            run(json!({ "address": "Name <history@example.invalid>" })),
            json!({
                "success": false, "error": { "code": "invalid", "message": "That sender has no email address.",
                    "status": 0, "retryable": false }
            })
        );
        let mut payload = json!({
            "address": " HISTORY@EXAMPLE.INVALID ", "preferAccountId": "selected",
            "currentMessageId": "<shared@EXAMPLE.INVALID>", "limit": 1,
        });
        let first = run(payload.clone());
        assert_eq!(first["success"], true);
        let first = &first["data"];
        assert_eq!(first["rows"].as_array().unwrap().len(), 50);
        assert_eq!(first["rows"][0]["id"], "history-54");
        assert_eq!(first["accounts"][0]["accountId"], "other");
        assert_eq!(first["accounts"][1]["label"], "Work");
        assert_eq!(first["accounts"][1]["name"], "陳É");
        assert_eq!(first["resume"]["seenIds"][0], "history-01");
        assert_eq!(first["resume"]["seenRfc"][0], "history-53@example.invalid");
        assert_eq!(
            first["resume"]["exhausted"],
            json!({ "other": true, "selected": true })
        );
        assert_eq!(first["exhausted"], false);

        payload["resume"] = first["resume"].clone();
        payload["resume"]["buffers"]["selected"][0]["subject"] = json!("Injected");
        payload["resume"]["buffers"]["selected"][0]["accountId"] = json!("excluded");
        payload["resume"]["buffers"]["selected"][0]["listSortTs"] = json!(0);
        payload["resume"]["buffers"]["selected"]
            .as_array_mut()
            .unwrap()
            .extend([
                json!({ "id": "history-03" }),
                json!({ "id": "wrong-address" }),
                json!({ "id": "excluded-row" }),
            ]);
        payload["resume"]["cursors"]["selected"] = json!({ "nextLink": "bogus" });
        let second = run(payload);
        let second = &second["data"];
        let rows = second["rows"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["history-04", "history-03", "history-02", "history-00"]
        );
        assert_eq!(rows[0]["subject"], "SQLite subject");
        assert_eq!(rows[0]["accountId"], "selected");
        assert_eq!(rows[0]["listSortTs"], 4);
        assert_eq!(rows[3]["current"], true);
        assert_eq!(
            second["resume"]["cursors"],
            json!({ "other": null, "selected": null })
        );
        assert_eq!(second["exhausted"], true);
    }

    #[test]
    fn long_history_continues_within_bridge_budget() {
        let (_profile, mail) = checkpoint(|db| {
            for index in 0..115 {
                db.execute(
                    "INSERT INTO messages (id, account_id, subject, list_sort_ts, from_addr)
                     VALUES (?1, 'selected', ?2, ?3, 'history@example.invalid')",
                    params![format!("row-{index:03}"), "測".repeat(100), index],
                )
                .unwrap();
            }
        });
        let mut payload = json!({ "address": "history@example.invalid" });
        for (start, count) in [(114, 50), (64, 50), (14, 15)] {
            let request = json!({ "channel": "mail:searchSender", "payload": payload });
            assert!(request.to_string().len() <= 4096);
            let reply = mail.invoke("mail:searchSender", &payload).unwrap();
            let data = &reply["data"];
            assert_eq!(data["rows"].as_array().unwrap().len(), count);
            assert_eq!(data["rows"][0]["id"], format!("row-{start:03}"));
            assert_eq!(data["exhausted"], count < 50);
            payload["resume"] = data["resume"].clone();
        }
    }

    #[test]
    fn suggestions_rank_four_headers_and_collapse_only_same_account_copies() {
        let (_profile, mail) = checkpoint(|db| {
            db.execute_batch(
                r#"INSERT INTO messages (id, account_id, list_sort_ts, gmail_id, from_addr, from_address,
                    from_display_name, to_json, cc_json, bcc_json, is_draft) VALUES
                ('a','selected',100,'copy','Old <legacy@example.invalid>','陳@example.invalid','"陳É"',
                 '["陳@example.invalid",{"email":"dest-to@example.invalid","name":"First"}]',
                 '["dest-cc@example.invalid"]','["Hidden <dest-bcc@example.invalid>"]',0),
                ('b','selected',200,'copy','陳@example.invalid',NULL,'Wrong copy name',NULL,NULL,NULL,0),
                ('c','other',300,'copy','陳@example.invalid',NULL,'',NULL,NULL,NULL,0),
                ('d','selected',604800200,NULL,'other@example.invalid',NULL,NULL,NULL,NULL,NULL,0),
                ('draft','selected',900000000,NULL,'draft-only@example.invalid',NULL,NULL,NULL,NULL,NULL,1),
                ('hidden','excluded',900000000,NULL,'excluded-only@example.invalid',NULL,NULL,NULL,NULL,NULL,0),
                ('hidden-folder','wrong-folder',900000000,NULL,'excluded-only@example.invalid',NULL,NULL,NULL,NULL,NULL,0);"#,
            ).unwrap();
            for index in 0..10 {
                db.execute(
                    "INSERT INTO messages (id, account_id, list_sort_ts, to_json)
                     VALUES (?1, 'selected', 100, ?2)",
                    params![
                        format!("extra-{index}"),
                        json!([format!("limit-{index}@example.invalid")]).to_string()
                    ],
                )
                .unwrap();
            }
        });
        let run = |query| {
            let reply = mail
                .invoke("mail:suggestRecipients", &json!({ "query": query }))
                .unwrap();
            assert_eq!(reply["success"], true);
            reply["data"]["suggestions"].as_array().unwrap().clone()
        };
        let chinese = json!({ "email": "陳@example.invalid", "name": "陳É" });
        assert_eq!(run(json!("陳é")), std::slice::from_ref(&chinese));
        let ranked = run(json!("example.invalid"));
        assert_eq!(ranked[0], chinese);
        assert_eq!(ranked[1]["email"], "other@example.invalid");
        assert_eq!(
            run(json!("Name <DEST-\u{0001}>")),
            [
                json!({ "email": "dest-bcc@example.invalid", "name": "Hidden" }),
                json!({ "email": "dest-cc@example.invalid", "name": "" }),
                json!({ "email": "dest-to@example.invalid", "name": "First" }),
            ]
        );
        assert_eq!(run(json!("limit-")).len(), 8);
        for query in [
            json!("draft-only"),
            json!("excluded-only"),
            json!("legacy"),
            json!(" "),
            json!(10),
        ] {
            assert!(run(query).is_empty());
        }
        assert_eq!(
            suggestion_query(&format!("{}😀", " ".repeat(199))),
            [0xd83d]
        );
    }
}
