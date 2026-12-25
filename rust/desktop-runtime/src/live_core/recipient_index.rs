use std::{
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
};

use morrow_ipc_dispatcher::runtime_seam::DomainMutation;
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
    dirty: bool,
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

    /// Post-commit notification wired from `MailDbEngine` / `SpokeHost` `DomainMutationSink`.
    /// Executes strictly outside SQLite write locks with zero I/O.
    pub(crate) fn on_domain_mutation(&mut self, mutation: &DomainMutation) {
        match mutation {
            DomainMutation::MessagesUpserted { .. }
            | DomainMutation::MessagesDeleted { .. }
            | DomainMutation::FoldersChanged { .. } => {
                self.dirty = true;
                if !self.has_revision_tables {
                    self.indexed_data_version = -1;
                }
            }
            DomainMutation::FlagsChanged { .. } | DomainMutation::DraftChanged { .. } => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn is_dirty(&self) -> bool {
        self.dirty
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
            let res = self.apply_incremental(db, db_identity, data_version);
            if res.is_ok() {
                self.dirty = false;
            }
            return res;
        }

        if self.dirty || data_version != self.indexed_data_version {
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
        self.dirty = false;
        self.warmed = true;
        Ok(())
    }

    fn apply_incremental(
        &mut self,
        db: &Connection,
        db_identity: Option<DbIdentity>,
        data_version: i64,
    ) -> rusqlite::Result<()> {
        let tx = db.unchecked_transaction()?;
        let Some(tx_current_rev) = read_recipient_revision(&tx)? else {
            drop(tx);
            return self.rebuild(db, db_identity, data_version);
        };
        let tx_rebuild_rev = read_recipient_rebuild_revision(&tx)?;
        if tx_rebuild_rev > self.indexed_revision || tx_current_rev < self.indexed_revision {
            drop(tx);
            return self.rebuild(db, db_identity, data_version);
        }
        if tx_current_rev == self.indexed_revision {
            self.indexed_data_version = data_version;
            return Ok(());
        }

        let mut change_stmt = tx.prepare_cached(
            "SELECT id FROM main.recipient_changes
             WHERE revision > ?1 AND revision <= ?2
             ORDER BY revision ASC
             LIMIT ?3",
        )?;
        let changed_ids = change_stmt
            .query_map(
                params![
                    self.indexed_revision,
                    tx_current_rev,
                    (MAX_INCREMENTAL_CHANGES + 1) as i64
                ],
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
        self.indexed_revision = tx_current_rev;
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
        for part in split_header_addresses(raw_from) {
            if let Some(email) = recipient_address(part) {
                let name = header_name(part, &email);
                record_person(email, name);
            }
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
                header_name(header, &email)
            } else {
                recipient_name(
                    item.get("name").and_then(Value::as_str).unwrap_or_default(),
                    &email,
                )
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

fn precompute_comment_ends(text: &str) -> HashMap<usize, usize> {
    let mut ends = HashMap::new();
    if !text.contains('(') || !text.contains(')') {
        return ends;
    }
    let mut stack: Vec<(isize, usize)> = Vec::new();
    let mut balance: isize = 0;
    let mut backslash_odd = false;

    for (i, ch) in text.char_indices() {
        if ch == '\\' {
            backslash_odd = !backslash_odd;
            continue;
        }
        let escaped = backslash_odd;
        backslash_odd = false;

        match ch {
            '(' => {
                if escaped {
                    stack.push((balance - 1, i));
                } else {
                    stack.push((balance, i));
                    balance += 1;
                }
            }
            ')' if !escaped => {
                balance -= 1;
                let end_idx = i + ch.len_utf8();
                while stack.last().is_some_and(|&(target, _)| target == balance) {
                    if let Some((_, open_idx)) = stack.pop() {
                        ends.insert(open_idx, end_idx);
                    }
                }
            }
            _ => {}
        }
    }
    ends
}

fn split_header_addresses(raw: &str) -> Vec<&str> {
    let comment_ends = precompute_comment_ends(raw);
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut angle_depth = 0usize;
    let mut unclosed_quote = false;
    let mut cursor = 0usize;

    while let Some(ch) = raw[cursor..].chars().next() {
        let i = cursor;
        cursor += ch.len_utf8();

        if ch == '"' && angle_depth == 0 && !unclosed_quote {
            let mut end = None;
            let mut qchars = raw[cursor..].char_indices();
            while let Some((rel, qch)) = qchars.next() {
                if qch == '\\' {
                    qchars.next();
                    continue;
                }
                if qch == '"' {
                    end = Some(cursor + rel + qch.len_utf8());
                    break;
                }
            }
            if let Some(end_idx) = end {
                cursor = end_idx;
                continue;
            }
            unclosed_quote = true;
        }
        if ch == '(' && angle_depth == 0 {
            if let Some(&end_idx) = comment_ends.get(&i) {
                cursor = end_idx;
                continue;
            }
        }
        match ch {
            '<' => angle_depth += 1,
            '>' => angle_depth = angle_depth.saturating_sub(1),
            ',' | ';' if angle_depth == 0 => {
                parts.push(&raw[start..i]);
                start = i + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    parts
}

fn strip_balanced_comments(text: &str) -> String {
    let comment_ends = precompute_comment_ends(text);
    let mut out = String::with_capacity(text.len());
    let mut unclosed_quote = false;
    let mut cursor = 0usize;

    while let Some(ch) = text[cursor..].chars().next() {
        let i = cursor;
        cursor += ch.len_utf8();

        if ch == '"' && !unclosed_quote {
            let mut end = None;
            let mut qchars = text[cursor..].char_indices();
            while let Some((rel, qch)) = qchars.next() {
                if qch == '\\' {
                    qchars.next();
                    continue;
                }
                if qch == '"' {
                    end = Some(cursor + rel + qch.len_utf8());
                    break;
                }
            }
            if let Some(end_idx) = end {
                out.push_str(&text[i..end_idx]);
                cursor = end_idx;
                continue;
            }
            unclosed_quote = true;
            out.push('"');
            continue;
        }
        if ch == '(' {
            if let Some(&end_idx) = comment_ends.get(&i) {
                out.push(' ');
                cursor = end_idx;
                continue;
            }
            out.push('(');
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_single_quoted_string(text: &str) -> bool {
    let mut chars = text.chars();
    if chars.next() != Some('"') {
        return false;
    }
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if chars.next().is_none() {
                return false;
            }
            continue;
        }
        if ch == '"' {
            return chars.next().is_none();
        }
    }
    false
}

fn unescape_quoted_string(text: &str) -> String {
    let inner = &text[1..text.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn has_unquoted_email_token(text: &str) -> bool {
    let mut unquoted = String::with_capacity(text.len());
    let mut chars = text.char_indices();
    while let Some((_, ch)) = chars.next() {
        if ch == '"' {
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
                unquoted.push(' ');
                chars = snapshot;
                continue;
            }
        }
        unquoted.push(ch);
    }

    for raw_token in unquoted.split_whitespace() {
        let token = raw_token.trim_matches(|ch: char| {
            matches!(
                ch,
                '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';' | ':' | '"' | '\''
            )
        });
        if let Some((local, domain)) = token.split_once('@') {
            if !local.is_empty()
                && !domain.contains('@')
                && domain
                    .char_indices()
                    .any(|(index, ch)| ch == '.' && index > 0 && index + 1 < domain.len())
            {
                return true;
            }
        }
    }
    false
}

fn recipient_address(text: &str) -> Option<String> {
    let stripped = strip_balanced_comments(text);
    let text = trim_js(&stripped);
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

fn clean_name(text: &str) -> String {
    let text = trim_js(text);
    let unquoted =
        if !text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) && is_single_quoted_string(text) {
            let unescaped = unescape_quoted_string(text);
            trim_js(&unescaped).to_owned()
        } else {
            text.to_owned()
        };
    if unquoted.encode_utf16().count() > 200
        || unquoted.contains(|ch| matches!(ch, '\0'..='\u{1f}' | '\u{7f}'))
    {
        String::new()
    } else {
        unquoted
    }
}

fn recipient_name(text: &str, email: &str) -> String {
    if text.contains(['\r', '\n', '\u{2028}', '\u{2029}']) {
        return String::new();
    }
    let name = clean_name(text);
    if name.to_lowercase() == email {
        String::new()
    } else {
        name
    }
}

fn header_name(text: &str, email: &str) -> String {
    let stripped = strip_balanced_comments(text);
    let Some((name, address)) = trim_js(&stripped)
        .strip_suffix('>')
        .and_then(|header| header.rsplit_once('<'))
    else {
        return String::new();
    };
    if address.is_empty() || address.contains('>') {
        return String::new();
    }
    let raw_prefix = trim_js(name);
    if !is_single_quoted_string(raw_prefix) && has_unquoted_email_token(raw_prefix) {
        return String::new();
    }
    recipient_name(raw_prefix, email)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db_identity() -> Option<DbIdentity> {
        Some(DbIdentity {
            #[cfg(unix)]
            dev: 1,
            #[cfg(unix)]
            ino: 1,
            generation: Some("gen-1".to_owned()),
        })
    }

    fn setup_test_db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                from_addr TEXT,
                to_json TEXT,
                cc_json TEXT,
                bcc_json TEXT,
                list_sort_ts INTEGER,
                is_draft INTEGER DEFAULT 0
            );
            CREATE TABLE recipient_revision (
                id INTEGER PRIMARY KEY,
                value INTEGER NOT NULL
            );
            CREATE TABLE recipient_changes (
                id TEXT PRIMARY KEY,
                revision INTEGER NOT NULL
            );
            CREATE INDEX idx_recipient_changes_rev ON recipient_changes (revision);
            INSERT INTO recipient_revision (id, value) VALUES (1, 1), (2, 0);",
        )
        .unwrap();
        db
    }

    #[test]
    fn w15_rust2_blocks_spoofed_display_name_and_parses_multi_author_comments_and_escapes() {
        let db = setup_test_db();
        let rows = [
            ("m1", "ceo@company.com <attacker@evil.example>", "[]"),
            ("m2", "Alice @ Work <alice.work@example.com>", "[]"),
            ("m3", "\"Carol @ HQ\" <carol@example.com>", "[]"),
            (
                "m4",
                "\"Alice\" <alice@example.com>, \"Bob\" <bob@example.com>",
                "[]",
            ),
            (
                "m5",
                "dave@example.com (Doe, Dave); \"Eve, Jr.\" <eve@example.com>",
                "[]",
            ),
            ("m6", "comment.bare@example.com (Bare Comment)", "[]"),
            (
                "m7",
                "Grace Hopper <grace@example.com> (Engineering > Core)",
                "[]",
            ),
            ("m8", "\"Bob \\\"BJ\\\" Jones\" <bj@example.com>", "[]"),
            ("m9", "\"Ops \\\\ Core\" <opscore@example.com>", "[]"),
            (
                "m10",
                "Team <Ops> <ops@example.invalid>",
                "[\"\\\"Lead <wrong@example.invalid>\\\" <lead@example.invalid>\"]",
            ),
            (
                "m11",
                "\"陳大文\" <chan@example.com>, 張三 (部門, 測試) <zhang@example.com>",
                "[]",
            ),
        ];
        for (i, (id, from_addr, to_json)) in rows.iter().enumerate() {
            db.execute(
                "INSERT INTO messages (id, account_id, from_addr, to_json, cc_json, bcc_json, list_sort_ts, is_draft)
                 VALUES (?1, 'acc-1', ?2, ?3, '[]', '[]', ?4, 0)",
                params![id, from_addr, to_json, 1_800_000_000_000i64 + i as i64],
            )
            .unwrap();
        }

        let mut index = RecipientIndex::default();
        index.sync(&db, test_db_identity(), 1).unwrap();

        assert!(
            index.query("ceo").is_empty(),
            "spoofed unquoted email display name must not be indexed under 'ceo'"
        );
        let attacker = index.query("attacker@evil.example");
        assert_eq!(attacker.len(), 1);
        assert_eq!(attacker[0]["name"], "");

        let alice_work = index.query("alice.work@example.com");
        assert_eq!(alice_work.len(), 1);
        assert_eq!(alice_work[0]["name"], "Alice @ Work");

        let carol = index.query("carol@example.com");
        assert_eq!(carol.len(), 1);
        assert_eq!(carol[0]["name"], "Carol @ HQ");

        let alice = index.query("alice@example.com");
        assert_eq!(alice.len(), 1);
        assert_eq!(alice[0]["name"], "Alice");

        let bob = index.query("bob@example.com");
        assert_eq!(bob.len(), 1);
        assert_eq!(bob[0]["name"], "Bob");

        let dave = index.query("dave@example.com");
        assert_eq!(dave.len(), 1);

        let eve = index.query("eve@example.com");
        assert_eq!(eve.len(), 1);
        assert_eq!(eve[0]["name"], "Eve, Jr.");

        let comment_bare = index.query("comment.bare@example.com");
        assert_eq!(comment_bare.len(), 1);

        let grace = index.query("grace@example.com");
        assert_eq!(grace.len(), 1);
        assert_eq!(grace[0]["name"], "Grace Hopper");

        let bj = index.query("bj@example.com");
        assert_eq!(bj.len(), 1);
        assert_eq!(bj[0]["name"], "Bob \"BJ\" Jones");

        let opscore = index.query("opscore@example.com");
        assert_eq!(opscore.len(), 1);
        assert_eq!(opscore[0]["name"], "Ops \\ Core");

        let ops = index.query("ops@example.invalid");
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0]["email"], "ops@example.invalid");

        let lead = index.query("lead@example.invalid");
        assert_eq!(lead.len(), 1);
        assert_eq!(lead[0]["email"], "lead@example.invalid");

        let chan = index.query("chan@example.com");
        assert_eq!(chan.len(), 1);
        assert_eq!(chan[0]["name"], "陳大文");

        let zhang = index.query("zhang@example.com");
        assert_eq!(zhang.len(), 1);
        assert_eq!(zhang[0]["name"], "張三");
    }

    #[test]
    fn w15_rust2_apply_incremental_rebuilds_on_tx_compaction_race_and_bounds_revision() {
        let db = setup_test_db();
        db.execute(
            "INSERT INTO messages (id, account_id, from_addr, to_json, cc_json, bcc_json, list_sort_ts, is_draft)
             VALUES ('m1', 'acc-1', 'Initial <initial@example.com>', '[]', '[]', '[]', 1000, 0)",
            [],
        )
        .unwrap();

        let id = test_db_identity();
        let mut index = RecipientIndex::default();
        index.sync(&db, id.clone(), 1).unwrap();
        assert_eq!(index.query("initial@example.com").len(), 1);
        assert_eq!(index.indexed_revision, 1);

        // Simulate concurrent compaction between sync() pre-check and apply_incremental() tx:
        // messages replaced, recipient_changes cleared, current_rev=2, rebuild_rev=2.
        db.execute_batch(
            "DELETE FROM messages WHERE id = 'm1';
             INSERT INTO messages (id, account_id, from_addr, to_json, cc_json, bcc_json, list_sort_ts, is_draft)
             VALUES ('m2', 'acc-1', 'Compacted <after.compact@example.com>', '[]', '[]', '[]', 2000, 0);
             DELETE FROM recipient_changes;
             UPDATE recipient_revision SET value = 2 WHERE id = 1;
             UPDATE recipient_revision SET value = 2 WHERE id = 2;",
        )
        .unwrap();

        // Directly calling apply_incremental simulates entering with a compaction race inside tx.
        index.apply_incremental(&db, id.clone(), 2).unwrap();
        assert!(
            index.query("initial@example.com").is_empty(),
            "compaction rebuild inside tx must purge deleted recipient"
        );
        assert_eq!(index.query("after.compact@example.com").len(), 1);
        assert_eq!(index.indexed_revision, 2);

        // Incremental upper-bound check: rev 3 is committed, rev 99 is beyond tx_current_rev=3.
        db.execute_batch(
            "INSERT INTO messages (id, account_id, from_addr, to_json, cc_json, bcc_json, list_sort_ts, is_draft)
             VALUES
               ('m3', 'acc-1', 'Inc <inc@example.com>', '[]', '[]', '[]', 3000, 0),
               ('m99', 'acc-1', 'Future <future@example.com>', '[]', '[]', '[]', 4000, 0);
             INSERT INTO recipient_changes (id, revision) VALUES ('m3', 3), ('m99', 99);
             UPDATE recipient_revision SET value = 3 WHERE id = 1;",
        )
        .unwrap();

        index.sync(&db, id, 3).unwrap();
        assert_eq!(index.query("inc@example.com").len(), 1);
        assert!(
            index.query("future@example.com").is_empty(),
            "incremental sync must bound recipient_changes by revision <= tx_current_rev"
        );
        assert_eq!(index.indexed_revision, 3);

        let plan: Vec<String> = db
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM main.recipient_changes
                 WHERE revision > ?1 AND revision <= ?2
                 ORDER BY revision ASC
                 LIMIT ?3",
            )
            .unwrap()
            .query_map(params![2i64, 3i64, 2001i64], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(
            plan.iter().all(|line| !line.contains("DISTINCT")),
            "query plan must not create a temp B-tree for DISTINCT: {plan:?}"
        );
    }

    #[test]
    fn w15_rust2_unclosed_comments_parse_in_linear_time() {
        let db = setup_test_db();
        let unclosed_all = format!("{} <a@b.c>", "(".repeat(20_000));
        let unclosed_with_trailing_close = format!("{}) <b@c.d>", "(".repeat(20_000));
        let escaped_after_quote = "\"a ( b\"\\(comment) <c@d.e>";
        db.execute(
            "INSERT INTO messages (id, account_id, from_addr, to_json, cc_json, bcc_json, list_sort_ts, is_draft)
             VALUES
               ('m1', 'acc-1', ?1, '[]', '[]', '[]', 1000, 0),
               ('m2', 'acc-1', ?2, '[]', '[]', '[]', 2000, 0),
               ('m3', 'acc-1', ?3, '[]', '[]', '[]', 3000, 0)",
            params![
                unclosed_all,
                unclosed_with_trailing_close,
                escaped_after_quote
            ],
        )
        .unwrap();

        let started = std::time::Instant::now();
        let mut index = RecipientIndex::default();
        index.sync(&db, test_db_identity(), 1).unwrap();
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "sync with 20k unclosed comments took too long: {elapsed:?}"
        );

        let a = index.query("a@b.c");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0]["email"], "a@b.c");

        let b = index.query("b@c.d");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0]["email"], "b@c.d");

        let c = index.query("c@d.e");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0]["email"], "c@d.e");
        assert_eq!(c[0]["name"], "\"a ( b\"\\");
    }
}
