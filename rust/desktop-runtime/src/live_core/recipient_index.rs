use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
};

use rusqlite::{params, Connection, ErrorCode};
use serde_json::{json, Value};

pub const SUGGEST_LIMIT: usize = 8;
pub const MAX_RECIPIENTS: usize = 50_000;
pub const EXTRA_SIGHTING_MS: i128 = 7 * 24 * 60 * 60 * 1000;
const MAX_INCREMENTAL_CHANGES: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DbIdentity {
    #[cfg(unix)]
    pub(crate) dev: u64,
    #[cfg(unix)]
    pub(crate) ino: u64,
    pub(crate) generation: Option<String>,
}

#[derive(Clone, Debug)]
struct RecipientStats {
    name: String,
    count: u32,
    last_seen: i64,
}

impl RecipientStats {
    fn record(&mut self, stamp: i64, name: String, increment_count: bool) {
        if increment_count {
            self.count = self.count.saturating_add(1);
        }
        if stamp >= self.last_seen {
            self.last_seen = stamp;
            if !name.is_empty() {
                self.name = name;
            }
        } else if self.name.is_empty() && !name.is_empty() {
            self.name = name;
        }
    }

    fn score(&self) -> i128 {
        i128::from(self.last_seen).saturating_add(
            i128::from(self.count.saturating_sub(1)).saturating_mul(EXTRA_SIGHTING_MS),
        )
    }
}

#[derive(Clone, Debug)]
struct RecipientRecord {
    email: String,
    name: String,
    name_lower: String,
    score: i128,
    last_seen: i64,
}

#[derive(Clone, Copy, Default)]
struct MessageHeaderColumns {
    has_to_json: bool,
    has_cc_json: bool,
    has_bcc_json: bool,
    has_is_draft: bool,
}

impl MessageHeaderColumns {
    fn detect(db: &Connection) -> rusqlite::Result<Self> {
        let mut cols = Self::default();
        let mut stmt = db.prepare_cached("PRAGMA table_info(messages)")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(1)?;
            match name.as_str() {
                "to_json" => cols.has_to_json = true,
                "cc_json" => cols.has_cc_json = true,
                "bcc_json" => cols.has_bcc_json = true,
                "is_draft" => cols.has_is_draft = true,
                _ => {}
            }
        }
        Ok(cols)
    }

    fn select_head_sql(&self, filter_id: bool) -> String {
        let to_expr = if self.has_to_json { "to_json" } else { "'[]'" };
        let cc_expr = if self.has_cc_json { "cc_json" } else { "'[]'" };
        let bcc_expr = if self.has_bcc_json {
            "bcc_json"
        } else {
            "'[]'"
        };
        let mut where_parts = Vec::new();
        if self.has_is_draft {
            where_parts.push("is_draft = 0");
        }
        if filter_id {
            where_parts.push("id COLLATE BINARY = ?1");
        }
        let where_clause = if where_parts.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_parts.join(" AND "))
        };
        // Only touch record-head columns (col < 20) to avoid 40KB+ body overflow page I/O.
        format!(
            "SELECT id, account_id, from_addr, {to_expr}, {cc_expr}, {bcc_expr}, list_sort_ts
             FROM main.messages{where_clause}"
        )
    }
}

#[derive(Default)]
pub struct RecipientIndex {
    warmed: bool,
    db_identity: Option<DbIdentity>,
    has_revision_tables: bool,
    indexed_revision: i64,
    indexed_data_version: i64,
    seen_messages: HashSet<u64>,
    stats: HashMap<String, RecipientStats>,
    ranked: Vec<RecipientRecord>,
}

impl RecipientIndex {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Ensures the in-memory recipient index is warmed and synchronized with `db`,
    /// reading only record-head columns (`col < 20`) and using `recipient_revision` /
    /// `recipient_changes` when available.
    pub(crate) fn sync(
        &mut self,
        db: &Connection,
        db_identity: Option<DbIdentity>,
        data_version: i64,
    ) -> rusqlite::Result<()> {
        let same_identity = self.db_identity == db_identity && db_identity.is_some();
        if !self.warmed || !same_identity {
            return self.rebuild(db, db_identity, data_version);
        }

        if self.has_revision_tables {
            let current_rev = read_recipient_revision(db)?;
            let Some(current_rev) = current_rev else {
                return self.rebuild(db, db_identity, data_version);
            };
            let rebuild_rev = read_recipient_rebuild_revision(db)?;
            if rebuild_rev > self.indexed_revision || current_rev < self.indexed_revision {
                return self.rebuild(db, db_identity, data_version);
            }
            if current_rev == self.indexed_revision {
                self.indexed_data_version = data_version;
                return Ok(());
            }
            return self.apply_incremental(db, current_rev, db_identity, data_version);
        }

        if data_version != self.indexed_data_version {
            return self.rebuild(db, db_identity, data_version);
        }
        Ok(())
    }

    /// Queries the pre-ranked in-memory recipient index, returning up to `SUGGEST_LIMIT`
    /// `{ "email": String, "name": String }` entries.
    pub fn query(&self, raw_query: &str) -> Vec<Value> {
        let mut suggestions = Vec::with_capacity(SUGGEST_LIMIT);
        if raw_query.is_empty() {
            for rec in self.ranked.iter().take(SUGGEST_LIMIT) {
                suggestions.push(json!({
                    "email": rec.email,
                    "name": rec.name,
                }));
            }
            return suggestions;
        }
        let needle = suggestion_query(raw_query);
        if needle.is_empty() {
            return suggestions;
        }
        for rec in &self.ranked {
            if rec.email.contains(&needle) || rec.name_lower.contains(&needle) {
                suggestions.push(json!({
                    "email": rec.email,
                    "name": rec.name,
                }));
                if suggestions.len() >= SUGGEST_LIMIT {
                    break;
                }
            }
        }
        suggestions
    }

    #[cfg(test)]
    pub(crate) fn insert_synthetic_for_test(
        &mut self,
        email: &str,
        name: &str,
        count: u32,
        last_seen: i64,
    ) {
        self.stats.insert(
            email.to_lowercase(),
            RecipientStats {
                name: name.to_owned(),
                count,
                last_seen,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn finalize_for_test(&mut self) {
        self.rebuild_ranked();
        self.warmed = true;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.ranked.len()
    }

    fn rebuild(
        &mut self,
        db: &Connection,
        db_identity: Option<DbIdentity>,
        data_version: i64,
    ) -> rusqlite::Result<()> {
        let tx = db.unchecked_transaction()?;
        let cols = MessageHeaderColumns::detect(&tx)?;
        let has_rev = has_recipient_revision_tables(&tx)?;
        let rev = if has_rev {
            read_recipient_revision(&tx)?.unwrap_or(0)
        } else {
            0
        };
        let sql = cols.select_head_sql(false);
        let mut stmt = tx.prepare_cached(&sql)?;
        let mut rows = stmt.query([])?;

        let mut next_seen = HashSet::new();
        let mut next_stats = HashMap::new();
        let mut row_scratch = Vec::with_capacity(8);

        while let Some(row) = rows.next()? {
            ingest_message_row(row, &mut row_scratch, &mut next_seen, &mut next_stats)?;
        }

        self.db_identity = db_identity;
        self.has_revision_tables = has_rev;
        self.indexed_revision = rev;
        self.indexed_data_version = data_version;
        self.seen_messages = next_seen;
        self.stats = next_stats;
        self.rebuild_ranked();
        self.warmed = true;
        Ok(())
    }

    fn apply_incremental(
        &mut self,
        db: &Connection,
        current_rev: i64,
        db_identity: Option<DbIdentity>,
        data_version: i64,
    ) -> rusqlite::Result<()> {
        let tx = db.unchecked_transaction()?;
        let mut change_stmt = tx.prepare_cached(
            "SELECT DISTINCT id FROM main.recipient_changes
             WHERE revision > ?1
             ORDER BY revision ASC
             LIMIT ?2",
        )?;
        let changed_ids = change_stmt
            .query_map(
                params![self.indexed_revision, (MAX_INCREMENTAL_CHANGES + 1) as i64],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(change_stmt);

        if changed_ids.len() > MAX_INCREMENTAL_CHANGES {
            drop(tx);
            return self.rebuild(db, db_identity, data_version);
        }

        let cols = MessageHeaderColumns::detect(&tx)?;
        let sql = cols.select_head_sql(true);
        let mut msg_stmt = tx.prepare_cached(&sql)?;
        let mut row_scratch = Vec::with_capacity(8);
        for id in &changed_ids {
            let mut rows = msg_stmt.query([id])?;
            while let Some(row) = rows.next()? {
                ingest_message_row(
                    row,
                    &mut row_scratch,
                    &mut self.seen_messages,
                    &mut self.stats,
                )?;
            }
        }
        self.indexed_revision = current_rev;
        self.indexed_data_version = data_version;
        self.rebuild_ranked();
        Ok(())
    }

    fn rebuild_ranked(&mut self) {
        let mut ranked: Vec<RecipientRecord> = self
            .stats
            .iter()
            .map(|(email, stats)| RecipientRecord {
                email: email.clone(),
                name: stats.name.clone(),
                name_lower: stats.name.to_lowercase(),
                score: stats.score(),
                last_seen: stats.last_seen,
            })
            .collect();
        ranked.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.last_seen.cmp(&a.last_seen))
                .then_with(|| a.email.cmp(&b.email))
        });
        if ranked.len() > MAX_RECIPIENTS {
            ranked.truncate(MAX_RECIPIENTS);
            let keep: HashSet<String> = ranked.iter().map(|r| r.email.clone()).collect();
            self.stats.retain(|email, _| keep.contains(email));
        }
        self.ranked = ranked;
    }
}

pub(crate) fn is_interrupted(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _) if ffi_err.code == ErrorCode::OperationInterrupted
    )
}

pub(crate) fn read_db_identity(db: &Connection, _path: &std::path::Path) -> Option<DbIdentity> {
    let generation = db
        .prepare_cached("SELECT generation FROM main.morrow_storage WHERE id = 1")
        .ok()
        .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, String>(0)).ok());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(_path).ok()?;
        Some(DbIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            generation,
        })
    }
    #[cfg(not(unix))]
    {
        Some(DbIdentity { generation })
    }
}

fn has_recipient_revision_tables(db: &Connection) -> rusqlite::Result<bool> {
    let has_rev: bool = db
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('recipient_revision') WHERE schema = 'main' AND type = 'table')",
        )?
        .query_row([], |row| row.get(0))?;
    if !has_rev {
        return Ok(false);
    }
    db.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list('recipient_changes') WHERE schema = 'main' AND type = 'table')",
    )?
    .query_row([], |row| row.get(0))
}

fn read_recipient_revision(db: &Connection) -> rusqlite::Result<Option<i64>> {
    match db
        .prepare_cached("SELECT value FROM main.recipient_revision WHERE id = 1")?
        .query_row([], |row| row.get::<_, i64>(0))
    {
        Ok(val) => Ok(Some(val)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Some(0)),
        Err(err) => Err(err),
    }
}

fn read_recipient_rebuild_revision(db: &Connection) -> rusqlite::Result<i64> {
    match db
        .prepare_cached("SELECT value FROM main.recipient_revision WHERE id = 2")?
        .query_row([], |row| row.get::<_, i64>(0))
    {
        Ok(val) => Ok(val),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(0),
        Err(err) => Err(err),
    }
}

fn message_hash(account_id: &str, message_id: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    account_id.hash(&mut hasher);
    0u8.hash(&mut hasher);
    message_id.hash(&mut hasher);
    hasher.finish()
}

fn ingest_message_row(
    row: &rusqlite::Row<'_>,
    msg_seen: &mut Vec<String>,
    seen_messages: &mut HashSet<u64>,
    stats: &mut HashMap<String, RecipientStats>,
) -> rusqlite::Result<()> {
    let id: String = row.get(0)?;
    let account_id: String = row.get(1)?;
    let from_addr: Option<String> = row.get(2)?;
    let to_json: Option<String> = row.get(3)?;
    let cc_json: Option<String> = row.get(4)?;
    let bcc_json: Option<String> = row.get(5)?;
    let stamp = row.get::<_, Option<i64>>(6)?.unwrap_or(0).max(0);

    let msg_key = message_hash(&account_id, &id);
    let is_new = seen_messages.insert(msg_key);

    msg_seen.clear();
    let mut record_person = |email: String, name: String| {
        if msg_seen.iter().any(|existing| existing == &email) {
            return;
        }
        msg_seen.push(email.clone());
        match stats.get_mut(&email) {
            Some(entry) => entry.record(stamp, name, is_new),
            None => {
                stats.insert(
                    email,
                    RecipientStats {
                        name,
                        count: 1,
                        last_seen: stamp,
                    },
                );
            }
        }
    };

    if let Some(raw_from) = from_addr.as_deref() {
        if let Some(email) = recipient_address(raw_from) {
            let name = header_name(raw_from, &email).to_owned();
            record_person(email, name);
        }
    }

    for raw_json in [to_json.as_deref(), cc_json.as_deref(), bcc_json.as_deref()]
        .into_iter()
        .flatten()
    {
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw_json) else {
            continue;
        };
        for item in items {
            let address = item.as_str().or_else(|| {
                item.get("address")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| item.get("email").and_then(Value::as_str))
            });
            let Some(email) = address.and_then(recipient_address) else {
                continue;
            };
            let name = if let Some(header) = item.as_str() {
                header_name(header, &email).to_owned()
            } else {
                recipient_name(
                    item.get("name").and_then(Value::as_str).unwrap_or_default(),
                    &email,
                )
                .to_owned()
            };
            record_person(email, name);
        }
    }
    Ok(())
}

fn trim_js(text: &str) -> &str {
    text.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
}

fn last_angled(text: &str) -> Option<&str> {
    let mut last = None;
    let mut angle_start: Option<usize> = None;
    let mut chars = text.char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch == '"' && angle_start.is_none() {
            let mut snapshot = chars.clone();
            let mut closed = false;
            while let Some((_, qch)) = snapshot.next() {
                if qch == '\\' {
                    snapshot.next();
                    continue;
                }
                if qch == '"' {
                    closed = true;
                    break;
                }
            }
            if closed {
                chars = snapshot;
                continue;
            }
        }
        match ch {
            '<' => angle_start = Some(i + 1),
            '>' => {
                if let Some(start) = angle_start.take().filter(|&start| start < i) {
                    last = Some(&text[start..i]);
                }
            }
            _ => {}
        }
    }
    last
}

fn recipient_address(text: &str) -> Option<String> {
    let text = trim_js(text);
    if text.contains(['\r', '\n', '\0']) {
        return None;
    }
    let bare = trim_js(last_angled(text).unwrap_or(text));
    let (local, domain) = bare.split_once('@')?;
    if local.is_empty()
        || !domain
            .char_indices()
            .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
        || domain.contains('@')
        || bare.chars().any(|ch| {
            (ch.is_whitespace() && ch != '\u{85}')
                || ch == '\u{feff}'
                || matches!(ch, '<' | '>' | ',' | ';' | ':' | '"' | '\\')
        })
    {
        return None;
    }
    Some(bare.to_lowercase())
}

fn clean_name(text: &str) -> &str {
    let text = trim_js(text);
    let text = if !text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) {
        trim_js(
            text.strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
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

fn header_name<'a>(text: &'a str, email: &str) -> &'a str {
    let Some((name, address)) = trim_js(text)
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

fn suggestion_query(raw: &str) -> String {
    let trimmed = trim_js(raw).to_lowercase();
    let sliced = if let Some((_, token)) = trimmed.rsplit_once('<') {
        trim_js(&token.replace(['>', '"'], "")).to_owned()
    } else {
        trimmed
    };
    let cleaned: String = sliced
        .chars()
        .filter(|ch| !matches!(ch, '\0'..='\u{1f}'))
        .take(200)
        .collect();
    cleaned
}
