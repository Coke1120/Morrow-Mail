use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};

use super::{db, updater, PlatformEffects, MAIL_DB};

const LIVE_BUSY_TIMEOUT_MS: u64 = 5_000;
const LARGE_MESSAGES_THRESHOLD_OFFSET: i64 = 2_000;
const LEGACY_HEAL_STATE_KEY: &str = "legacy_heal_v1";
const DEFERRED_INDEXES_STATE_KEY: &str = "deferred_indexes_v1";
const BODY_FILL_INDEX_STATE_KEY: &str = "body_fill_index_v1";
const PERF_INDEXES_STATE_KEY: &str = "perf_indexes_v1";
const MAIL_ACTIONS_MAINT_STATE_KEY: &str = "mail_actions_maint_v1";
const ATTACHMENTS_META_INDEX_STATE_KEY: &str = "attachments_meta_index_v1";

const CORE_TABLES_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS morrow_storage (
    id INTEGER PRIMARY KEY,
    generation TEXT NOT NULL,
    sequence INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS accounts (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL,
    username TEXT NOT NULL DEFAULT '',
    profile TEXT NOT NULL DEFAULT 'custom',
    imap_host TEXT NOT NULL DEFAULT '',
    imap_port INTEGER NOT NULL DEFAULT 993,
    imap_tls INTEGER NOT NULL DEFAULT 1,
    smtp_host TEXT NOT NULL DEFAULT '',
    smtp_port INTEGER NOT NULL DEFAULT 465,
    smtp_tls INTEGER NOT NULL DEFAULT 1,
    delimiter TEXT NOT NULL DEFAULT '/',
    auth_error TEXT,
    created_at INTEGER NOT NULL DEFAULT 0,
    display_name TEXT,
    label TEXT,
    auth_kind TEXT NOT NULL DEFAULT 'password',
    mail_transport TEXT NOT NULL DEFAULT 'imap',
    gmail_generation INTEGER,
    send_as_json TEXT
);

CREATE TABLE IF NOT EXISTS folders (
    account_id TEXT NOT NULL,
    path TEXT NOT NULL,
    name TEXT NOT NULL,
    well_known TEXT,
    provider_id TEXT,
    unread INTEGER NOT NULL DEFAULT 0,
    total INTEGER NOT NULL DEFAULT 0,
    uid_validity INTEGER NOT NULL DEFAULT 0,
    uid_cursor INTEGER NOT NULL DEFAULT 0,
    synced_at INTEGER,
    initial_sync_done INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (account_id, path)
);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    uid INTEGER NOT NULL DEFAULT 0,
    uid_validity INTEGER NOT NULL DEFAULT 0,
    thread_id TEXT NOT NULL DEFAULT '',
    rfc_message_id TEXT,
    in_reply_to TEXT,
    subject TEXT NOT NULL DEFAULT '',
    snippet TEXT NOT NULL DEFAULT '',
    from_addr TEXT NOT NULL DEFAULT '',
    from_address TEXT,
    from_display_name TEXT,
    to_json TEXT NOT NULL DEFAULT '[]',
    cc_json TEXT NOT NULL DEFAULT '[]',
    bcc_json TEXT NOT NULL DEFAULT '[]',
    date_iso TEXT NOT NULL DEFAULT '',
    date_source TEXT,
    list_sort_ts INTEGER NOT NULL DEFAULT 0,
    unread INTEGER NOT NULL DEFAULT 0,
    starred INTEGER NOT NULL DEFAULT 0,
    replied INTEGER NOT NULL DEFAULT 0,
    forwarded INTEGER NOT NULL DEFAULT 0,
    is_draft INTEGER NOT NULL DEFAULT 0,
    draft_pending INTEGER NOT NULL DEFAULT 0,
    has_attachments INTEGER NOT NULL DEFAULT 0,
    has_body INTEGER,
    body_complete INTEGER NOT NULL DEFAULT 0,
    body_retry_blocked INTEGER NOT NULL DEFAULT 0,
    body_warning TEXT,
    gmail_id TEXT,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    recipient_headers_json TEXT,
    dsn_redraft_json TEXT,
    disposition_json TEXT,
    list_unsubscribe_json TEXT,
    text_body TEXT,
    html_body TEXT
);

CREATE TABLE IF NOT EXISTS gmail_messages (
    account_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    local_uid INTEGER,
    labels_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (account_id, provider_id)
);

CREATE TABLE IF NOT EXISTS gmail_aliases (
    account_id TEXT NOT NULL,
    folder_path TEXT NOT NULL,
    uid INTEGER NOT NULL,
    uid_validity INTEGER NOT NULL,
    provider_id TEXT NOT NULL,
    PRIMARY KEY (account_id, folder_path, uid, uid_validity)
);

CREATE TABLE IF NOT EXISTS imap_dispositions (
    account_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    folder_path TEXT,
    uid INTEGER,
    uid_validity INTEGER,
    disposition_json TEXT,
    updated_at INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account_id, message_id)
);

CREATE TABLE IF NOT EXISTS message_fts_doc (
    message_id TEXT PRIMARY KEY,
    subject TEXT NOT NULL,
    sender TEXT NOT NULL,
    body TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS message_fts (
    term TEXT NOT NULL,
    message_id TEXT NOT NULL,
    field TEXT NOT NULL,
    PRIMARY KEY (term, message_id, field)
);

CREATE TABLE IF NOT EXISTS recipient_revision (
    id INTEGER PRIMARY KEY,
    value INTEGER NOT NULL
);

INSERT OR IGNORE INTO recipient_revision (id, value) VALUES (1, 0);

CREATE TABLE IF NOT EXISTS recipient_changes (
    id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS recipient_changes_revision ON recipient_changes(revision);

CREATE TABLE IF NOT EXISTS scheduled_sends (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    send_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    error TEXT,
    message_id TEXT,
    receipt_json TEXT,
    summary_json TEXT,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sent_followups (
    account_id TEXT NOT NULL,
    rfc_id TEXT NOT NULL,
    due_at INTEGER NOT NULL,
    source_json TEXT NOT NULL,
    PRIMARY KEY (account_id, rfc_id)
);

CREATE TABLE IF NOT EXISTS personal_followups (
    account_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    due_at INTEGER NOT NULL,
    label TEXT NOT NULL,
    source_json TEXT NOT NULL,
    PRIMARY KEY (account_id, message_id)
);

CREATE TABLE IF NOT EXISTS sent_followup_history (
    account_id TEXT NOT NULL,
    rfc_id TEXT NOT NULL,
    cleared_at INTEGER NOT NULL,
    subject TEXT NOT NULL,
    reply_json TEXT NOT NULL,
    PRIMARY KEY (account_id, rfc_id)
);

CREATE TABLE IF NOT EXISTS followup_thread_closures (
    account_id TEXT NOT NULL,
    thread_key TEXT NOT NULL,
    closed_reason TEXT NOT NULL CHECK (closed_reason IN ('done', 'handled_by_other')),
    closed_last_ts INTEGER NOT NULL,
    closed_message_id TEXT NOT NULL DEFAULT '',
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, thread_key)
);

CREATE TABLE IF NOT EXISTS followup_semantic_cache (
    account_id TEXT NOT NULL,
    thread_key TEXT NOT NULL,
    latest_message_id TEXT NOT NULL,
    target_fp TEXT NOT NULL,
    verdict TEXT NOT NULL CHECK (verdict IN ('needs_you', 'handled_by_other', 'closed_polite', 'uncertain')),
    evaluated_at INTEGER NOT NULL,
    PRIMARY KEY (account_id, thread_key)
);

CREATE TABLE IF NOT EXISTS attachment_bytes (
    account_id TEXT NOT NULL,
    email_id TEXT NOT NULL,
    attachment_id TEXT NOT NULL,
    filename TEXT,
    mime TEXT,
    data BLOB NOT NULL,
    PRIMARY KEY (account_id, email_id, attachment_id)
);

CREATE TABLE IF NOT EXISTS zip_attachments (
    account_id TEXT NOT NULL,
    email_id TEXT NOT NULL,
    attachment_id TEXT NOT NULL,
    filename TEXT,
    data BLOB NOT NULL,
    PRIMARY KEY (account_id, email_id, attachment_id)
);

"#;

const MAIL_SCHEMA_STATE_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mail_schema_state (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

pub(super) fn ensure_reminder_notification_tables(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(MAIL_SCHEMA_STATE_DDL)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS reminder_notification_state (
            account_id TEXT NOT NULL,
            kind TEXT NOT NULL CHECK (kind IN ('snooze', 'sent_followup', 'personal_followup', 'unowned_thread')),
            item_key TEXT NOT NULL,
            due_ms INTEGER NOT NULL,
            notified_ms INTEGER NOT NULL,
            PRIMARY KEY (account_id, kind, item_key)
        );
        CREATE INDEX IF NOT EXISTS reminder_notification_state_notified_idx
            ON reminder_notification_state(account_id, notified_ms);",
    )
}

const TRIGGERS_AND_SUPPORT_INDEXES_DDL: &str = r#"
CREATE INDEX IF NOT EXISTS message_fts_message ON message_fts(message_id, term, field);
CREATE INDEX IF NOT EXISTS recipient_headers_page ON messages(is_draft, id);

CREATE TRIGGER IF NOT EXISTS recipient_headers_insert
AFTER INSERT ON messages
WHEN COALESCE(NEW.is_draft, 0) = 0
BEGIN
    UPDATE recipient_revision SET value = value + 1 WHERE id = 1;
    INSERT OR REPLACE INTO recipient_changes(id, revision)
    SELECT NEW.id, value FROM recipient_revision WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS recipient_headers_update
AFTER UPDATE OF from_addr, to_json, cc_json, bcc_json, is_draft ON messages
WHEN COALESCE(NEW.is_draft, 0) = 0
BEGIN
    UPDATE recipient_revision SET value = value + 1 WHERE id = 1;
    INSERT OR REPLACE INTO recipient_changes(id, revision)
    SELECT NEW.id, value FROM recipient_revision WHERE id = 1;
END;

CREATE TRIGGER IF NOT EXISTS recipient_headers_delete
AFTER DELETE ON messages
WHEN COALESCE(OLD.is_draft, 0) = 0
BEGIN
    UPDATE recipient_revision SET value = value + 1 WHERE id = 1;
    INSERT OR REPLACE INTO recipient_revision(id, value)
    SELECT 2, value FROM recipient_revision WHERE id = 1;
    DELETE FROM recipient_changes;
END;
"#;

const ACCOUNT_COLUMNS: &[(&str, &str)] = &[
    ("email", "TEXT NOT NULL DEFAULT ''"),
    ("username", "TEXT NOT NULL DEFAULT ''"),
    ("profile", "TEXT NOT NULL DEFAULT 'custom'"),
    ("imap_host", "TEXT NOT NULL DEFAULT ''"),
    ("imap_port", "INTEGER NOT NULL DEFAULT 993"),
    ("imap_tls", "INTEGER NOT NULL DEFAULT 1"),
    ("smtp_host", "TEXT NOT NULL DEFAULT ''"),
    ("smtp_port", "INTEGER NOT NULL DEFAULT 465"),
    ("smtp_tls", "INTEGER NOT NULL DEFAULT 1"),
    ("delimiter", "TEXT NOT NULL DEFAULT '/'"),
    ("auth_error", "TEXT"),
    ("created_at", "INTEGER NOT NULL DEFAULT 0"),
    ("display_name", "TEXT"),
    ("label", "TEXT"),
    ("auth_kind", "TEXT NOT NULL DEFAULT 'password'"),
    ("mail_transport", "TEXT NOT NULL DEFAULT 'imap'"),
    ("gmail_generation", "INTEGER"),
    ("send_as_json", "TEXT"),
];

const FOLDER_COLUMNS: &[(&str, &str)] = &[
    ("name", "TEXT NOT NULL DEFAULT ''"),
    ("well_known", "TEXT"),
    ("provider_id", "TEXT"),
    ("unread", "INTEGER NOT NULL DEFAULT 0"),
    ("total", "INTEGER NOT NULL DEFAULT 0"),
    ("uid_validity", "INTEGER NOT NULL DEFAULT 0"),
    ("uid_cursor", "INTEGER NOT NULL DEFAULT 0"),
    ("synced_at", "INTEGER"),
    ("initial_sync_done", "INTEGER NOT NULL DEFAULT 1"),
];

const MESSAGE_COLUMNS: &[(&str, &str)] = &[
    ("account_id", "TEXT NOT NULL DEFAULT ''"),
    ("folder_path", "TEXT NOT NULL DEFAULT ''"),
    ("uid", "INTEGER NOT NULL DEFAULT 0"),
    ("uid_validity", "INTEGER NOT NULL DEFAULT 0"),
    ("thread_id", "TEXT NOT NULL DEFAULT ''"),
    ("rfc_message_id", "TEXT"),
    ("in_reply_to", "TEXT"),
    ("subject", "TEXT NOT NULL DEFAULT ''"),
    ("snippet", "TEXT NOT NULL DEFAULT ''"),
    ("from_addr", "TEXT NOT NULL DEFAULT ''"),
    ("from_address", "TEXT"),
    ("from_display_name", "TEXT"),
    ("to_json", "TEXT NOT NULL DEFAULT '[]'"),
    ("cc_json", "TEXT NOT NULL DEFAULT '[]'"),
    ("bcc_json", "TEXT NOT NULL DEFAULT '[]'"),
    ("date_iso", "TEXT NOT NULL DEFAULT ''"),
    ("date_source", "TEXT"),
    ("list_sort_ts", "INTEGER NOT NULL DEFAULT 0"),
    ("unread", "INTEGER NOT NULL DEFAULT 0"),
    ("starred", "INTEGER NOT NULL DEFAULT 0"),
    ("replied", "INTEGER NOT NULL DEFAULT 0"),
    ("forwarded", "INTEGER NOT NULL DEFAULT 0"),
    ("is_draft", "INTEGER NOT NULL DEFAULT 0"),
    ("draft_pending", "INTEGER NOT NULL DEFAULT 0"),
    ("has_attachments", "INTEGER NOT NULL DEFAULT 0"),
    ("has_body", "INTEGER"),
    ("body_complete", "INTEGER NOT NULL DEFAULT 0"),
    ("body_retry_blocked", "INTEGER NOT NULL DEFAULT 0"),
    ("body_warning", "TEXT"),
    ("gmail_id", "TEXT"),
    ("attachments_json", "TEXT NOT NULL DEFAULT '[]'"),
    ("recipient_headers_json", "TEXT"),
    ("dsn_redraft_json", "TEXT"),
    ("disposition_json", "TEXT"),
    ("list_unsubscribe_json", "TEXT"),
    ("text_body", "TEXT"),
    ("html_body", "TEXT"),
];

const SCHEDULED_SEND_COLUMNS: &[(&str, &str)] = &[
    ("account_id", "TEXT NOT NULL DEFAULT ''"),
    ("payload_json", "TEXT NOT NULL DEFAULT '{}'"),
    ("send_at", "INTEGER NOT NULL DEFAULT 0"),
    ("status", "TEXT NOT NULL DEFAULT 'pending'"),
    ("error", "TEXT"),
    ("message_id", "TEXT"),
    ("receipt_json", "TEXT"),
    ("summary_json", "TEXT"),
    ("created_at", "INTEGER NOT NULL DEFAULT 0"),
];

fn apply_create_security_flags(opts: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        opts.custom_flags(0x0100);
        #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
        opts.custom_flags(0o400000);
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        opts.custom_flags(0o100000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let _ = opts;
}

fn validate_live_directory(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<PathBuf, String> {
    effects
        .validate_profile_dir(directory)
        .map_err(|err| format!("Refusing unsafe live profile directory: {err}"))?;
    let dir_meta = fs::symlink_metadata(directory)
        .map_err(|err| format!("Live profile directory unavailable: {err}"))?;
    if db::is_reparse_or_symlink_meta(&dir_meta) || !dir_meta.is_dir() {
        return Err("Refusing symlink, reparse point, or non-directory profile path".to_owned());
    }
    let canon = fs::canonicalize(directory)
        .map(updater::strip_windows_verbatim)
        .map_err(|err| format!("Could not canonicalize live profile directory: {err}"))?;
    let canon_meta = fs::symlink_metadata(&canon)
        .map_err(|err| format!("Canonical profile directory unavailable: {err}"))?;
    if db::is_reparse_or_symlink_meta(&canon_meta) || !canon_meta.is_dir() {
        return Err("Canonical profile path is not a regular directory".to_owned());
    }
    Ok(canon)
}

fn verify_existing_regular_db(
    effects: &dyn PlatformEffects,
    directory: &Path,
    canon_db: &Path,
) -> Result<(), String> {
    let lmeta = fs::symlink_metadata(canon_db)
        .map_err(|err| format!("Could not inspect existing {MAIL_DB}: {err}"))?;
    if !db::is_single_link_regular_meta(&lmeta) {
        return Err(format!(
            "Refusing symlink, reparse point, non-regular, or multi-link {MAIL_DB}"
        ));
    }
    let file = effects
        .open_regular_profile_file(directory, MAIL_DB)
        .map_err(|err| format!("Could not open {MAIL_DB}: {err}"))?;
    let fmeta = file
        .metadata()
        .map_err(|err| format!("Could not stat open {MAIL_DB}: {err}"))?;
    if !db::is_single_link_regular_meta(&fmeta) {
        return Err(format!("Refusing unverified {MAIL_DB} handle"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return Err(format!("{MAIL_DB} changed during verification"));
        }
    }
    Ok(())
}

fn ensure_mail_db_file(
    effects: &dyn PlatformEffects,
    directory: &Path,
    canon_dir: &Path,
) -> Result<(PathBuf, bool), String> {
    let canon_db = canon_dir.join(MAIL_DB);
    match fs::symlink_metadata(&canon_db) {
        Ok(meta) => {
            if !db::is_single_link_regular_meta(&meta) {
                return Err(format!(
                    "Refusing symlink, reparse point, non-regular, or multi-link {MAIL_DB}"
                ));
            }
            verify_existing_regular_db(effects, directory, &canon_db)?;
            Ok((canon_db, false))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            apply_create_security_flags(&mut opts);
            match opts.open(&canon_db) {
                Ok(file) => {
                    let fmeta = file
                        .metadata()
                        .map_err(|e| format!("Could not stat created {MAIL_DB}: {e}"))?;
                    if !db::is_single_link_regular_meta(&fmeta) {
                        return Err(format!(
                            "Created {MAIL_DB} failed single-link regular check"
                        ));
                    }
                    Ok((canon_db, true))
                }
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                    verify_existing_regular_db(effects, directory, &canon_db)?;
                    Ok((canon_db, false))
                }
                Err(create_err) => Err(format!("Could not create {MAIL_DB}: {create_err}")),
            }
        }
        Err(err) => Err(format!("Could not inspect {MAIL_DB}: {err}")),
    }
}

fn list_table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM pragma_table_info(?1, 'main')")
        .map_err(|err| format!("Failed to inspect {table} columns: {err}"))?;
    let rows = stmt
        .query_map([table], |row| row.get::<_, String>(0))
        .map_err(|err| format!("Failed to query {table} columns: {err}"))?;
    let mut cols = HashSet::new();
    for row in rows {
        let name = row.map_err(|err| format!("Failed to read {table} column name: {err}"))?;
        cols.insert(name.to_ascii_lowercase());
    }
    Ok(cols)
}

fn backfill_table_columns(
    conn: &Connection,
    table: &str,
    specs: &[(&str, &str)],
) -> Result<usize, String> {
    let mut cols = list_table_columns(conn, table)?;
    let mut added = 0usize;
    for &(col, def) in specs {
        let lower = col.to_ascii_lowercase();
        if cols.contains(&lower) {
            continue;
        }
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {def}"), [])
            .map_err(|err| format!("Failed to backfill {table}.{col}: {err}"))?;
        cols.insert(lower);
        added += 1;
    }
    Ok(added)
}

fn ensure_morrow_storage_seed(conn: &Connection) -> Result<(), String> {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM morrow_storage WHERE id = 1)",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("Failed to check morrow_storage row: {err}"))?;
    if !exists {
        let generation = morrow_mail_engine::storage::try_random_hex(16)
            .map_err(|_| "OS CSPRNG unavailable for morrow_storage generation".to_owned())?;
        conn.execute(
            "INSERT OR IGNORE INTO morrow_storage (id, generation, sequence) VALUES (1, ?1, 0)",
            [generation],
        )
        .map_err(|err| format!("Failed to seed morrow_storage row: {err}"))?;
    }
    Ok(())
}

fn heal_legacy_message_rows(conn: &Connection) -> Result<(), String> {
    // Self-heal v2.1.4 metadata-only rows falsely marked body_complete = 1.
    conn.execute(
        "UPDATE messages
         SET body_complete = 0
         WHERE COALESCE(draft_pending, 0) = 0
           AND COALESCE(body_complete, 0) = 1
           AND html_body IS NULL
           AND recipient_headers_json IS NULL",
        [],
    )
    .map_err(|err| format!("Failed to heal legacy body_complete rows: {err}"))?;
    conn.execute(
        "UPDATE messages
         SET has_body = CASE
             WHEN COALESCE(trim(html_body), '') != '' OR COALESCE(trim(text_body), '') != '' THEN 1
             ELSE 0
         END
         WHERE has_body IS NULL",
        [],
    )
    .map_err(|err| format!("Failed to backfill legacy has_body rows: {err}"))?;
    Ok(())
}

fn is_large_messages_table(conn: &Connection) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM messages LIMIT 1 OFFSET ?1)",
        [LARGE_MESSAGES_THRESHOLD_OFFSET],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn schema_state_flag(conn: &Connection, key: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.mail_schema_state WHERE key = ?1 AND value = '1')",
        [key],
        |row| row.get(0),
    )
    .unwrap_or(false)
}

fn set_schema_state_flag(conn: &Connection, key: &str) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO mail_schema_state (key, value) VALUES (?1, '1')",
        [key],
    )
    .map_err(|err| format!("Failed to update mail_schema_state {key}: {err}"))?;
    Ok(())
}

pub(crate) fn needs_deferred_mail_schema_maintenance(conn: &Connection) -> bool {
    if !db::has_table(conn, "mail_schema_state") {
        return true;
    }
    !(schema_state_flag(conn, LEGACY_HEAL_STATE_KEY)
        && schema_state_flag(conn, DEFERRED_INDEXES_STATE_KEY)
        && schema_state_flag(conn, BODY_FILL_INDEX_STATE_KEY)
        && schema_state_flag(conn, PERF_INDEXES_STATE_KEY)
        && schema_state_flag(conn, MAIL_ACTIONS_MAINT_STATE_KEY)
        && schema_state_flag(conn, ATTACHMENTS_META_INDEX_STATE_KEY))
}

pub(crate) fn apply_deferred_mail_schema_maintenance(conn: &mut Connection) -> Result<bool, String> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| format!("Failed to begin deferred maintenance on {MAIL_DB}: {err}"))?;
    tx.execute_batch(MAIL_SCHEMA_STATE_DDL)
        .map_err(|err| format!("Failed to create mail_schema_state on {MAIL_DB}: {err}"))?;

    let mut did_work = false;
    if !schema_state_flag(&tx, LEGACY_HEAL_STATE_KEY) {
        heal_legacy_message_rows(&tx)?;
        set_schema_state_flag(&tx, LEGACY_HEAL_STATE_KEY)?;
        did_work = true;
    }
    if !schema_state_flag(&tx, DEFERRED_INDEXES_STATE_KEY)
        || !schema_state_flag(&tx, PERF_INDEXES_STATE_KEY)
    {
        db::ensure_deferred_mail_indexes(&tx)?;
        set_schema_state_flag(&tx, DEFERRED_INDEXES_STATE_KEY)?;
        set_schema_state_flag(&tx, PERF_INDEXES_STATE_KEY)?;
        did_work = true;
    }
    if !schema_state_flag(&tx, BODY_FILL_INDEX_STATE_KEY) {
        db::ensure_body_fill_mail_index(&tx)?;
        set_schema_state_flag(&tx, BODY_FILL_INDEX_STATE_KEY)?;
        did_work = true;
    }
    if !schema_state_flag(&tx, MAIL_ACTIONS_MAINT_STATE_KEY) {
        db::ensure_mail_actions_maintenance(&tx)?;
        set_schema_state_flag(&tx, MAIL_ACTIONS_MAINT_STATE_KEY)?;
        did_work = true;
    }
    if !schema_state_flag(&tx, ATTACHMENTS_META_INDEX_STATE_KEY) {
        db::ensure_attachments_meta_mail_index(&tx)?;
        set_schema_state_flag(&tx, ATTACHMENTS_META_INDEX_STATE_KEY)?;
        did_work = true;
    }

    tx.commit()
        .map_err(|err| format!("Failed to commit deferred maintenance on {MAIL_DB}: {err}"))?;
    Ok(did_work)
}

/// Ensures `mail.sqlite` exists with hardened permissions (`O_NOFOLLOW` + `0o600`),
/// `trusted_schema = OFF`, core tables, triggers, indexes, and legacy Electron
/// column/data backfills. Must only be called when `core.live_sqlite == true`.
pub(crate) fn ensure_live_mail_db(
    effects: &dyn PlatformEffects,
    directory: &Path,
) -> Result<Vec<String>, String> {
    ensure_live_mail_db_with_options(effects, directory, false)
}

pub(crate) fn ensure_live_mail_db_with_options(
    effects: &dyn PlatformEffects,
    directory: &Path,
    force_heal: bool,
) -> Result<Vec<String>, String> {
    let mut notes = Vec::new();
    let canon_dir = validate_live_directory(effects, directory)?;
    db::check_db_sidecars_with_mode(effects, directory, MAIL_DB, db::SidecarMode::LiveSqlite)
        .map_err(|(err, _)| {
            err["error"]["message"]
                .as_str()
                .unwrap_or("Refusing unsafe mail.sqlite sidecar")
                .to_owned()
        })?;

    let (canon_db, created) = ensure_mail_db_file(effects, directory, &canon_dir)?;
    if created {
        notes.push(format!("created {MAIL_DB}"));
    }

    let mut conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|err| format!("Failed to open live {MAIL_DB}: {err}"))?;

    conn.busy_timeout(Duration::from_millis(LIVE_BUSY_TIMEOUT_MS))
        .map_err(|err| format!("Failed to set busy_timeout on {MAIL_DB}: {err}"))?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(|err| format!("Failed to disable trusted_schema on {MAIL_DB}: {err}"))?;
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(|err| format!("Failed to configure temp_store on {MAIL_DB}: {err}"))?;
    if matches!(
        db::ensure_delete_journal_mode(&conn, directory, MAIL_DB),
        Ok(true)
    ) {
        notes.push(format!("normalized {MAIL_DB} to DELETE"));
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| format!("Failed to begin schema transaction on {MAIL_DB}: {err}"))?;

    tx.execute_batch(CORE_TABLES_DDL)
        .map_err(|err| format!("Failed to apply core schema on {MAIL_DB}: {err}"))?;
    ensure_reminder_notification_tables(&tx)
        .map_err(|err| format!("Failed to create reminder notification tables on {MAIL_DB}: {err}"))?;
    ensure_morrow_storage_seed(&tx)?;

    let mut added_cols = 0usize;
    added_cols += backfill_table_columns(&tx, "accounts", ACCOUNT_COLUMNS)?;
    added_cols += backfill_table_columns(&tx, "folders", FOLDER_COLUMNS)?;
    added_cols += backfill_table_columns(&tx, "messages", MESSAGE_COLUMNS)?;
    added_cols += backfill_table_columns(&tx, "scheduled_sends", SCHEDULED_SEND_COLUMNS)?;
    if added_cols > 0 {
        notes.push(format!("backfilled {added_cols} legacy columns"));
    }

    tx.execute_batch(TRIGGERS_AND_SUPPORT_INDEXES_DDL)
        .map_err(|err| format!("Failed to install triggers/indexes on {MAIL_DB}: {err}"))?;

    let large_messages = is_large_messages_table(&tx);
    let mut indexed = db::ensure_live_mail_indexes(&tx);
    if !large_messages || added_cols > 0 {
        heal_legacy_message_rows(&tx)?;
        set_schema_state_flag(&tx, LEGACY_HEAL_STATE_KEY)?;
        indexed += db::ensure_deferred_mail_indexes(&tx)?;
        set_schema_state_flag(&tx, DEFERRED_INDEXES_STATE_KEY)?;
        set_schema_state_flag(&tx, PERF_INDEXES_STATE_KEY)?;
        indexed += db::ensure_body_fill_mail_index(&tx)?;
        set_schema_state_flag(&tx, BODY_FILL_INDEX_STATE_KEY)?;
        let _ = db::ensure_mail_actions_maintenance(&tx)?;
        set_schema_state_flag(&tx, MAIL_ACTIONS_MAINT_STATE_KEY)?;
        indexed += db::ensure_attachments_meta_mail_index(&tx)?;
        set_schema_state_flag(&tx, ATTACHMENTS_META_INDEX_STATE_KEY)?;
    } else if force_heal {
        let _ = tx.execute(
            "DELETE FROM mail_schema_state WHERE key = ?1",
            [LEGACY_HEAL_STATE_KEY],
        );
        notes.push("queued deferred legacy message heal".to_owned());
    } else if needs_deferred_mail_schema_maintenance(&tx) {
        notes.push("deferred large-db legacy heal and partial indexes".to_owned());
    }
    if indexed > 0 {
        notes.push(format!("ensured {indexed} messages indexes"));
    }

    tx.commit()
        .map_err(|err| format!("Failed to commit schema transaction on {MAIL_DB}: {err}"))?;

    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_core::{ClipboardOutput, ExternalUrlOutput};
    use serde_json::{json, Value};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[derive(Default)]
    struct LocalEffects;

    impl PlatformEffects for LocalEffects {
        fn platform_tag(&self) -> &'static str {
            "test"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "test"
        }
        fn manual_update_message(&self) -> &'static str {
            "test"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Err("unsupported".to_owned())
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(&mut self, _url: &str) -> Result<ExternalUrlOutput, String> {
            Err("unsupported".to_owned())
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
            fs::canonicalize(directory)
        }
        fn open_regular_profile_file(
            &self,
            directory: &Path,
            filename: &str,
        ) -> io::Result<fs::File> {
            fs::File::open(directory.join(filename))
        }
        fn read_secret(&self, _account: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn write_secret(&mut self, _account: &str, _secret_json: &str) -> Result<(), String> {
            Ok(())
        }
        fn delete_secret(&mut self, _account: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn secrets_service(&self) -> &str {
            "test"
        }
        fn secrets_status(&self) -> Value {
            json!({})
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morrow-mail-schema-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn index_columns(conn: &Connection, index_name: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!("PRAGMA main.index_info('{index_name}')"))
            .unwrap();
        let mut rows: Vec<(i64, String)> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(2)?))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows.sort_by_key(|(seq, _)| *seq);
        rows.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn legacy_small_db_auto_upgrades_fts_covering_and_perf_indexes() {
        let dir = temp_dir("small-upgrade");
        let effects = LocalEffects;
        ensure_live_mail_db(&effects, &dir).unwrap();

        let db_path = dir.join(MAIL_DB);
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "DROP INDEX IF EXISTS message_fts_message;
                 CREATE INDEX message_fts_message ON message_fts(message_id);
                 DROP INDEX IF EXISTS messages_account_thread;
                 DROP INDEX IF EXISTS messages_drafts_sort;
                 DELETE FROM mail_schema_state WHERE key = 'perf_indexes_v1';
                 CREATE TABLE IF NOT EXISTS mail_actions (
                     id TEXT PRIMARY KEY,
                     batch_id TEXT NOT NULL,
                     message_id TEXT NOT NULL,
                     account_id TEXT NOT NULL,
                     generation INTEGER NOT NULL,
                     intent_json TEXT NOT NULL,
                     prior_json TEXT NOT NULL,
                     prior_row_json TEXT,
                     source_json TEXT NOT NULL,
                     phase TEXT NOT NULL,
                     receipt TEXT,
                     error TEXT,
                     undo_op_id TEXT,
                     created_at INTEGER NOT NULL
                 );
                 DROP INDEX IF EXISTS idx_mail_actions_message_generation;
                 DROP INDEX IF EXISTS idx_mail_actions_message_open_phase;",
            )
            .unwrap();
            assert_eq!(
                index_columns(&conn, "message_fts_message"),
                vec!["message_id"]
            );
        }

        ensure_live_mail_db(&effects, &dir).unwrap();
        // Second call must be idempotent.
        ensure_live_mail_db(&effects, &dir).unwrap();

        let ro = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(
            index_columns(&ro, "message_fts_message"),
            vec!["message_id", "term", "field"]
        );
        assert_eq!(
            index_columns(&ro, "messages_account_thread"),
            vec!["account_id", "thread_id", "list_sort_ts", "id"]
        );
        assert_eq!(
            index_columns(&ro, "messages_drafts_sort"),
            vec!["is_draft", "list_sort_ts", "id"]
        );
        assert_eq!(
            index_columns(&ro, "idx_mail_actions_message_generation"),
            vec!["message_id", "generation"]
        );
        assert_eq!(
            index_columns(&ro, "idx_mail_actions_message_open_phase"),
            vec!["message_id", "phase"]
        );
        assert!(!needs_deferred_mail_schema_maintenance(&ro));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_large_db_defers_and_applies_perf_index_upgrade() {
        let dir = temp_dir("large-upgrade");
        let effects = LocalEffects;
        ensure_live_mail_db(&effects, &dir).unwrap();

        let db_path = dir.join(MAIL_DB);
        {
            let mut conn = Connection::open(&db_path).unwrap();
            let tx = conn.transaction().unwrap();
            for i in 0..2050 {
                tx.execute(
                    "INSERT INTO messages (id, account_id, folder_path, thread_id, list_sort_ts, is_draft)
                     VALUES (?1, 'a1', 'INBOX', ?2, ?3, 0)",
                    rusqlite::params![format!("m-{i}"), format!("t-{}", i / 5), i],
                )
                .unwrap();
            }
            tx.execute_batch(
                "DROP INDEX IF EXISTS message_fts_message;
                 CREATE INDEX message_fts_message ON message_fts(message_id);
                 DROP INDEX IF EXISTS messages_account_thread;
                 DROP INDEX IF EXISTS messages_drafts_sort;
                 DELETE FROM mail_schema_state WHERE key = 'perf_indexes_v1';",
            )
            .unwrap();
            tx.commit().unwrap();
        }

        // Startup on large DB defers the upgrade without blocking.
        let notes = ensure_live_mail_db(&effects, &dir).unwrap();
        assert!(
            notes.iter().any(|n| n.contains("deferred")),
            "expected deferred maintenance note, got {notes:?}"
        );

        let mut rw = Connection::open(&db_path).unwrap();
        rw.pragma_update(None, "trusted_schema", false).unwrap();
        assert!(needs_deferred_mail_schema_maintenance(&rw));
        assert!(apply_deferred_mail_schema_maintenance(&mut rw).unwrap());
        assert!(!needs_deferred_mail_schema_maintenance(&rw));
        assert_eq!(
            index_columns(&rw, "message_fts_message"),
            vec!["message_id", "term", "field"]
        );
        assert_eq!(
            index_columns(&rw, "messages_account_thread"),
            vec!["account_id", "thread_id", "list_sort_ts", "id"]
        );
        assert_eq!(
            index_columns(&rw, "messages_drafts_sort"),
            vec!["is_draft", "list_sort_ts", "id"]
        );
        assert!(!apply_deferred_mail_schema_maintenance(&mut rw).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_large_db_with_prior_flags_defers_and_applies_attachments_meta_index() {
        let dir = temp_dir("attachments-meta-upgrade");
        let effects = LocalEffects;
        ensure_live_mail_db(&effects, &dir).unwrap();

        let db_path = dir.join(MAIL_DB);
        // Small DB startup must immediately create messages_attachments_meta and set its state key.
        {
            let ro = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert!(schema_state_flag(&ro, ATTACHMENTS_META_INDEX_STATE_KEY));
            assert_eq!(
                index_columns(&ro, "messages_attachments_meta"),
                vec![
                    "account_id",
                    "folder_path",
                    "list_sort_ts",
                    "id",
                    "date_source",
                    "is_draft",
                ]
            );
        }

        // Simulate an upgraded large DB (>2,000 rows) that already has deferred_indexes_v1 = '1'
        // and perf_indexes_v1 = '1' (and all prior state flags) but lacks attachments_meta_index_v1.
        {
            let mut conn = Connection::open(&db_path).unwrap();
            let tx = conn.transaction().unwrap();
            for i in 0..2050 {
                tx.execute(
                    "INSERT INTO messages (id, account_id, folder_path, thread_id, list_sort_ts, is_draft, has_attachments)
                     VALUES (?1, 'a1', 'INBOX', ?2, ?3, 0, ?4)",
                    rusqlite::params![format!("m-{i}"), format!("t-{}", i / 5), i, if i % 10 == 0 { 1 } else { 0 }],
                )
                .unwrap();
            }
            tx.execute_batch(
                "DROP INDEX IF EXISTS messages_attachments_meta;
                 DELETE FROM mail_schema_state WHERE key = 'attachments_meta_index_v1';",
            )
            .unwrap();
            tx.commit().unwrap();
        }

        // Synchronous startup on >2k DB defers creating the new partial index without blocking.
        let notes = ensure_live_mail_db(&effects, &dir).unwrap();
        assert!(
            notes.iter().any(|n| n.contains("deferred")),
            "expected deferred maintenance note, got {notes:?}"
        );

        let mut rw = Connection::open(&db_path).unwrap();
        rw.pragma_update(None, "trusted_schema", false).unwrap();
        assert!(schema_state_flag(&rw, DEFERRED_INDEXES_STATE_KEY));
        assert!(schema_state_flag(&rw, PERF_INDEXES_STATE_KEY));
        assert!(!schema_state_flag(&rw, ATTACHMENTS_META_INDEX_STATE_KEY));
        assert!(index_columns(&rw, "messages_attachments_meta").is_empty());
        assert!(needs_deferred_mail_schema_maintenance(&rw));

        // Background deferred maintenance creates messages_attachments_meta and records attachments_meta_index_v1 = '1'.
        assert!(apply_deferred_mail_schema_maintenance(&mut rw).unwrap());
        assert!(!needs_deferred_mail_schema_maintenance(&rw));
        assert!(schema_state_flag(&rw, ATTACHMENTS_META_INDEX_STATE_KEY));
        assert_eq!(
            index_columns(&rw, "messages_attachments_meta"),
            vec![
                "account_id",
                "folder_path",
                "list_sort_ts",
                "id",
                "date_source",
                "is_draft",
            ]
        );
        assert!(!apply_deferred_mail_schema_maintenance(&mut rw).unwrap());

        let _ = fs::remove_dir_all(&dir);
    }
}
