#![forbid(unsafe_code)]

use crate::headers::cached_name_matches;
use crate::identity;
use morrow_ipc_dispatcher::spoke::SpokeHost;
use morrow_mail_rules::confirmed_writes::{IntentRecord, MutationState};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const ATTACHMENT_CAP: u64 = 25 * 1024 * 1024;
pub const LOCAL_ACCOUNT_ID: &str = "__morrow_local__";
const MAIL_DB: &str = "mail.sqlite";
const TEMPLATES_DB: &str = "templates.sqlite";
const LOCAL_FOLDERS_DB: &str = "local-folders.sqlite";
const SETTINGS_FILE: &str = "settings.json";
const JOURNAL_FILE: &str = "mail-writes.morrowj1";
const SQLITE_BUSY_TIMEOUT_MS: u64 = 5_000;
const PREPARED_STATEMENT_CACHE_CAPACITY: usize = 32;
const MAX_VERIFIED_JOURNAL_DBS: usize = 64;
const MAX_CACHED_TABLE_SCHEMAS: usize = 128;

static NONCE: AtomicU64 = AtomicU64::new(1);
static VERIFIED_DELETE_JOURNAL_DBS: OnceLock<Mutex<HashSet<DbFileIdentity>>> = OnceLock::new();
type TableColumnCache = HashMap<(DbFileIdentity, i64, String), Arc<HashSet<String>>>;
static TABLE_COLUMN_CACHE: OnceLock<Mutex<TableColumnCache>> = OnceLock::new();
#[cfg(test)]
thread_local! {
    static TABLE_INFO_PRAGMA_EXECUTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INJECT_TABLE_INFO_BUSY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DbFileIdentity {
    path: PathBuf,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    creation_time: u64,
}

impl DbFileIdentity {
    fn from_path_and_meta(path: PathBuf, meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                path,
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt as _;
            Self {
                path,
                creation_time: meta.creation_time(),
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = meta;
            Self { path }
        }
    }
}

fn ensure_delete_journal_mode(conn: &Connection, identity: &DbFileIdentity, wal_sidecar: &Path) {
    let wal_exists = wal_sidecar.exists();
    if !wal_exists {
        let cache = VERIFIED_DELETE_JOURNAL_DBS.get_or_init(|| Mutex::new(HashSet::new()));
        let guard = cache.lock().unwrap_or_else(|err| err.into_inner());
        if guard.contains(identity) {
            return;
        }
    }

    let current_mode: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap_or_default();
    let is_delete = if current_mode.eq_ignore_ascii_case("delete") && !wal_exists {
        true
    } else {
        conn.pragma_update(None, "journal_mode", "DELETE").is_ok()
            && conn
                .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
                .map(|mode| mode.eq_ignore_ascii_case("delete"))
                .unwrap_or(false)
    };

    if is_delete && !wal_sidecar.exists() {
        let cache = VERIFIED_DELETE_JOURNAL_DBS.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = cache.lock().unwrap_or_else(|err| err.into_inner());
        if guard.len() >= MAX_VERIFIED_JOURNAL_DBS {
            guard.clear();
        }
        guard.insert(identity.clone());
    }
}

pub fn ok(data: Value) -> Value {
    json!({ "value": { "success": true, "data": data } })
}

pub fn fail(code: &str, message: &str) -> Value {
    json!({
        "value": {
            "success": false,
            "error": {
                "code": code,
                "message": message,
                "status": 0,
                "retryable": false
            }
        }
    })
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub fn now_iso() -> String {
    let ms = now_ms().max(0) as u64;
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

pub fn random_hex(bytes: usize) -> String {
    let seq = NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(seq.to_le_bytes());
    hasher.update(pid.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    let hex = encode_hex(&digest);
    hex.chars().take(bytes.saturating_mul(2)).collect()
}

pub fn new_uuid() -> String {
    let h = random_hex(16);
    format!(
        "{}-{}-4{}-8{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

pub fn rfc_message_id(email: &str) -> String {
    let domain = email
        .split('@')
        .nth(1)
        .map(str::trim)
        .filter(|d| !d.is_empty() && !d.contains(['\r', '\n', '>', '<', ' ']))
        .unwrap_or("morrow.local");
    format!("<morrow.{}.{}@{domain}>", now_ms(), random_hex(8))
}

pub fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

pub fn parse_timestamp_ms(value: &Value) -> Option<i64> {
    if let Some(n) = value.as_i64() {
        return Some(n);
    }
    if let Some(n) = value.as_f64().filter(|f| f.is_finite()) {
        return Some(n as i64);
    }
    let s = value.as_str()?.trim();
    if let Ok(n) = s.parse::<i64>() {
        return Some(n);
    }
    parse_iso_utc_ms(s)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

fn parse_two_ascii_digits(bytes: &[u8]) -> Option<i64> {
    match bytes {
        [a, b] if a.is_ascii_digit() && b.is_ascii_digit() => {
            Some(i64::from(a - b'0') * 10 + i64::from(b - b'0'))
        }
        _ => None,
    }
}

fn parse_iso_utc_ms(s: &str) -> Option<i64> {
    let (date, time_and_tz) = s.split_once('T').or_else(|| s.split_once('t'))?;
    let (time, offset_ms) = if let Some(rest) = time_and_tz
        .strip_suffix('Z')
        .or_else(|| time_and_tz.strip_suffix('z'))
    {
        (rest, 0i64)
    } else {
        let tz_pos = time_and_tz.rfind(['+', '-'])?;
        let (rest, tz) = time_and_tz.split_at(tz_pos);
        let tz_bytes = tz.as_bytes();
        if tz_bytes.len() != 6 || tz_bytes[3] != b':' {
            return None;
        }
        let sign = if tz_bytes[0] == b'+' { 1i64 } else { -1i64 };
        let tz_hour = parse_two_ascii_digits(&tz_bytes[1..3])?;
        let tz_min = parse_two_ascii_digits(&tz_bytes[4..6])?;
        if tz_hour > 23 || tz_min > 59 {
            return None;
        }
        (rest, sign * (tz_hour * 3_600_000 + tz_min * 60_000))
    };

    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;
    let max_day = days_in_month(year, month)?;
    if dp.next().is_some() || !(1..=max_day).contains(&day) {
        return None;
    }

    let (hms, ms) = if let Some((hms_part, frac)) = time.split_once('.') {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let bytes = frac.as_bytes();
        let d0 = i64::from(bytes[0] - b'0');
        let d1 = bytes.get(1).map_or(0, |&b| i64::from(b - b'0'));
        let d2 = bytes.get(2).map_or(0, |&b| i64::from(b - b'0'));
        (hms_part, d0 * 100 + d1 * 10 + d2)
    } else {
        (time, 0)
    };

    let mut tp = hms.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let min: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next().unwrap_or("0").parse().ok()?;
    if tp.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=59).contains(&sec)
    {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let time_ms = hour * 3_600_000 + min * 60_000 + sec * 1000 + ms;
    days.checked_mul(86_400_000)?
        .checked_add(time_ms)?
        .checked_sub(offset_ms)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let max_day = days_in_month(year, month)?;
    if !(1..=max_day).contains(&day) {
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

pub fn format_iso_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

pub fn profile_dir(host: &dyn SpokeHost) -> Result<&Path, Value> {
    host.profile_dir().ok_or_else(|| {
        fail(
            "mail_not_ready",
            "Local mail is still opening. Try again when the mailbox is ready.",
        )
    })
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x0400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn ensure_safe_profile_dir(profile: &Path) -> Result<(), Value> {
    let meta = fs::symlink_metadata(profile)
        .map_err(|_| fail("unsafe_path", "Profile directory metadata check failed."))?;
    if !meta.is_dir() || meta.file_type().is_symlink() || is_reparse_point(&meta) {
        return Err(fail(
            "unsafe_path",
            "Refusing symlink or non-directory profile path.",
        ));
    }
    Ok(())
}

fn ensure_safe_regular_file_meta(
    path: &Path,
    allow_missing: bool,
) -> Result<Option<fs::Metadata>, Value> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || is_reparse_point(&meta) || !meta.is_file() {
                return Err(fail("unsafe_path", "Refusing symlink or non-regular file."));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.nlink() != 1 {
                    return Err(fail("unsafe_path", "Refusing multi-link file."));
                }
            }
            Ok(Some(meta))
        }
        Err(err) if allow_missing && err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(fail("unsafe_path", "Path metadata check failed.")),
    }
}

fn ensure_safe_regular_file(path: &Path, allow_missing: bool) -> Result<bool, Value> {
    Ok(ensure_safe_regular_file_meta(path, allow_missing)?.is_some())
}

#[cfg(windows)]
fn strip_windows_verbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
        std::path::PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        std::path::PathBuf::from(stripped)
    } else {
        path
    }
}

#[cfg(not(windows))]
fn strip_windows_verbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    path
}

fn check_db_and_sidecars(
    profile: &Path,
    db_name: &str,
    allow_missing: bool,
) -> Result<Option<(PathBuf, DbFileIdentity, PathBuf)>, Value> {
    ensure_safe_profile_dir(profile)?;
    let db_path = profile.join(db_name);
    let Some(meta) = ensure_safe_regular_file_meta(&db_path, allow_missing)? else {
        return Ok(None);
    };
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = profile.join(format!("{db_name}{suffix}"));
        ensure_safe_regular_file(&sidecar, true)?;
    }
    let canon_dir = fs::canonicalize(profile)
        .map(strip_windows_verbatim)
        .map_err(|_| fail("unsafe_path", "Database directory could not be resolved."))?;
    let canon_db = canon_dir.join(db_name);
    let wal_sidecar = canon_dir.join(format!("{db_name}-wal"));
    let identity = DbFileIdentity::from_path_and_meta(canon_db.clone(), &meta);
    Ok(Some((canon_db, identity, wal_sidecar)))
}

pub fn open_mail_rw(profile: &Path) -> Result<Connection, Value> {
    let (canon_db, identity, wal_sidecar) = match check_db_and_sidecars(profile, MAIL_DB, true) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return Err(fail(
                "mail_not_ready",
                "Local mail is still opening. Try again when the mailbox is ready.",
            ));
        }
        Err(_) => {
            return Err(fail("mail_db", "Local mail database path is unsafe."));
        }
    };
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| fail("mail_db", "Local mail database could not be opened."))?;
    conn.set_prepared_statement_cache_capacity(PREPARED_STATEMENT_CACHE_CAPACITY);
    let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
    let _ = conn.pragma_update(None, "foreign_keys", false);
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "trusted_schema", false);
    ensure_delete_journal_mode(&conn, &identity, &wal_sidecar);
    Ok(conn)
}

pub fn open_mail_ro_if_present(profile: &Path) -> Result<Option<Connection>, Value> {
    let (canon_db, _, _) = match check_db_and_sidecars(profile, MAIL_DB, true) {
        Ok(Some(found)) => found,
        Ok(None) => return Ok(None),
        Err(_) => {
            return Err(fail("mail_db", "Local mail database path is unsafe."));
        }
    };
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| fail("mail_db", "Local mail database could not be opened."))?;
    conn.set_prepared_statement_cache_capacity(PREPARED_STATEMENT_CACHE_CAPACITY);
    let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "trusted_schema", false);
    Ok(Some(conn))
}

pub fn open_templates_rw_if_present(profile: &Path) -> Option<Connection> {
    let Ok(Some((canon_db, identity, wal_sidecar))) =
        check_db_and_sidecars(profile, TEMPLATES_DB, true)
    else {
        return None;
    };
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    conn.set_prepared_statement_cache_capacity(PREPARED_STATEMENT_CACHE_CAPACITY);
    let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "trusted_schema", false);
    ensure_delete_journal_mode(&conn, &identity, &wal_sidecar);
    Some(conn)
}

pub fn open_local_ro(profile: &Path) -> Result<Connection, Value> {
    let Ok(Some((canon_db, _, _))) = check_db_and_sidecars(profile, LOCAL_FOLDERS_DB, false) else {
        return Err(fail(
            "local_archive",
            "Local Folders database is unavailable.",
        ));
    };
    let conn = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|_| {
        fail(
            "local_archive",
            "Local Folders database could not be opened.",
        )
    })?;
    conn.set_prepared_statement_cache_capacity(PREPARED_STATEMENT_CACHE_CAPACITY);
    let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
    let _ = conn.pragma_update(None, "temp_store", "MEMORY");
    let _ = conn.pragma_update(None, "trusted_schema", false);
    Ok(conn)
}

pub fn load_settings(profile: &Path) -> Value {
    const SETTINGS_CAP: u64 = 1024 * 1024;
    let parsed = (|| -> Option<Value> {
        ensure_safe_profile_dir(profile).ok()?;
        let path = profile.join(SETTINGS_FILE);
        ensure_safe_regular_file(&path, false).ok()?;
        let file = private_followup_options().read(true).open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || is_reparse_point(&metadata) || metadata.len() > SETTINGS_CAP {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return None;
            }
        }
        let mut bytes = Vec::new();
        file.take(SETTINGS_CAP + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= SETTINGS_CAP)
            .then(|| serde_json::from_slice(&bytes).ok())
            .flatten()
    })()
    .unwrap_or_default();
    let brain = parsed.get("brainCompose").unwrap_or(&parsed);
    identity::normalize_settings(brain).unwrap_or_else(|_| json!({}))
}

pub fn append_morrowj1_record(
    profile: &Path,
    request_id: &str,
    account_id: &str,
    op: &str,
    payload: &[u8],
    state: MutationState,
    receipt_id: Option<String>,
) -> Result<(), Value> {
    let record = IntentRecord {
        request_id: request_id.to_owned(),
        account_id: account_id.to_owned(),
        op: op.to_owned(),
        payload_sha256: sha256_hex(payload),
        state,
        receipt_id,
    };
    let frame = record
        .encode_morrowj1()
        .map_err(|err| fail(err.code, err.message))?;
    ensure_safe_profile_dir(profile)
        .map_err(|_| fail("journal_write", "MORROWJ1 profile path is unsafe."))?;
    let journal_path = profile.join(JOURNAL_FILE);
    ensure_safe_regular_file(&journal_path, true)
        .map_err(|_| fail("journal_write", "MORROWJ1 journal path is unsafe."))?;
    let mut file = private_followup_options()
        .create(true)
        .append(true)
        .open(&journal_path)
        .map_err(|_| fail("journal_write", "Could not persist MORROWJ1 intent frame."))?;
    let metadata = file
        .metadata()
        .map_err(|_| fail("journal_write", "Could not verify MORROWJ1 journal metadata."))?;
    if !metadata.is_file() || is_reparse_point(&metadata) {
        return Err(fail("journal_write", "MORROWJ1 journal path is unsafe."));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(fail("journal_write", "MORROWJ1 journal path is unsafe."));
        }
    }
    file.write_all(&frame)
        .and_then(|()| file.sync_all())
        .map_err(|_| fail("journal_write", "Could not flush MORROWJ1 intent frame."))
}

pub fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list(?1) WHERE schema = 'main' AND type = 'table')",
        [table],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn table_column_cache_key(conn: &Connection, table: &str) -> Option<(DbFileIdentity, i64, String)> {
    let path = conn.path().filter(|p| !p.is_empty())?;
    let meta = fs::metadata(path).ok()?;
    let schema_version: i64 = conn
        .pragma_query_value(None, "schema_version", |row| row.get(0))
        .ok()?;
    Some((
        DbFileIdentity::from_path_and_meta(PathBuf::from(path), &meta),
        schema_version,
        table.to_owned(),
    ))
}

pub fn table_columns(conn: &Connection, table: &str) -> Arc<HashSet<String>> {
    if table.is_empty()
        || !table
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Arc::new(HashSet::new());
    }
    let cache_key = table_column_cache_key(conn, table);
    if let Some(ref key) = cache_key {
        let cache = TABLE_COLUMN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let guard = cache.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(cols) = guard.get(key) {
            return Arc::clone(cols);
        }
    }
    #[cfg(test)]
    TABLE_INFO_PRAGMA_EXECUTIONS.with(|count| count.set(count.get() + 1));
    let cols_res: rusqlite::Result<HashSet<String>> = (|| {
        #[cfg(test)]
        if INJECT_TABLE_INFO_BUSY.with(|flag| flag.replace(false)) {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("injected transient SQLITE_BUSY".to_owned()),
            ));
        }
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect()
    })();
    match cols_res {
        Ok(cols) => {
            let cols = Arc::new(cols);
            if let Some(key) = cache_key {
                let cache = TABLE_COLUMN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
                let mut guard = cache.lock().unwrap_or_else(|err| err.into_inner());
                if guard.len() >= MAX_CACHED_TABLE_SCHEMAS {
                    guard.clear();
                }
                guard.insert(key, Arc::clone(&cols));
            }
            cols
        }
        Err(_) => Arc::new(HashSet::new()),
    }
}

pub fn table_has_column(conn: &Connection, table: &str, col: &str) -> bool {
    table_columns(conn, table).contains(col)
}

#[derive(Debug, Clone)]
pub struct AccountRow {
    pub id: String,
    pub email: String,
    pub display_name: String,
    pub send_as_json: String,
    pub auth_error: Option<String>,
    pub mail_transport: String,
    pub label: Option<String>,
    pub created_at: i64,
}

impl AccountRow {
    pub fn to_identity_input(&self) -> Value {
        json!({
            "id": self.id,
            "email": self.email,
            "display_name": self.display_name,
            "send_as_json": self.send_as_json,
        })
    }

    pub fn to_view_value(&self) -> Value {
        let cache: Value = serde_json::from_str(&self.send_as_json).unwrap_or_default();
        let mut view = json!({
            "id": self.id,
            "email": self.email,
            "senderName": self.display_name,
        });
        if cache["email"] == self.email && cache["identities"].is_array() {
            view["sendAs"] = cache["identities"].clone();
        }
        view
    }
}

fn account_select_sql(conn: &Connection) -> String {
    let cols = table_columns(conn, "accounts");
    let has_email = cols.contains("email");
    let has_transport = cols.contains("mail_transport");
    let has_display = cols.contains("display_name");
    let has_send_as = cols.contains("send_as_json");
    let has_auth_error = cols.contains("auth_error");
    let has_label = cols.contains("label");
    let has_created_at = cols.contains("created_at");
    format!(
        "SELECT id, {email}, {display}, {send_as}, {auth_error}, {transport}, {label}, {created_at}
         FROM accounts",
        email = if has_email {
            "COALESCE(email, '')"
        } else {
            "''"
        },
        display = if has_display {
            "COALESCE(display_name, '')"
        } else {
            "''"
        },
        send_as = if has_send_as {
            "COALESCE(send_as_json, '')"
        } else {
            "''"
        },
        auth_error = if has_auth_error { "auth_error" } else { "NULL" },
        transport = if has_transport {
            "COALESCE(mail_transport, 'imap')"
        } else {
            "'imap'"
        },
        label = if has_label { "label" } else { "NULL" },
        created_at = if has_created_at {
            "COALESCE(created_at, 0) AS created_at"
        } else {
            "0 AS created_at"
        },
    )
}

fn map_account_row(row: &Row<'_>) -> rusqlite::Result<AccountRow> {
    Ok(AccountRow {
        id: row.get(0)?,
        email: row.get(1)?,
        display_name: row.get(2)?,
        send_as_json: row.get(3)?,
        auth_error: row.get(4)?,
        mail_transport: row.get(5)?,
        label: row.get(6)?,
        created_at: row.get(7)?,
    })
}

pub fn get_account(conn: &Connection, account_id: &str) -> Option<AccountRow> {
    if account_id.is_empty() || account_id.len() > 256 {
        return None;
    }
    let sql = format!("{} WHERE id COLLATE BINARY = ?1", account_select_sql(conn));
    conn.query_row(&sql, [account_id], map_account_row)
        .optional()
        .ok()
        .flatten()
}

pub fn list_accounts(conn: &Connection) -> Vec<AccountRow> {
    let sql = format!(
        "{} ORDER BY created_at ASC, id ASC",
        account_select_sql(conn)
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], map_account_row) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

pub fn folder_by_well_known(conn: &Connection, account_id: &str, role: &str) -> Option<String> {
    conn.query_row(
        "SELECT path FROM folders WHERE account_id = ?1 AND UPPER(COALESCE(well_known, '')) = UPPER(?2) LIMIT 1",
        params![account_id, role],
        |row| row.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

#[derive(Debug, Clone)]
pub struct MessageRow {
    pub id: String,
    pub account_id: String,
    pub folder_path: String,
    pub uid: i64,
    pub uid_validity: i64,
    pub thread_id: String,
    pub rfc_message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub subject: String,
    pub from_addr: String,
    pub from_address: String,
    pub from_display_name: String,
    pub to_json: String,
    pub cc_json: String,
    pub bcc_json: String,
    pub date_iso: String,
    pub date_source: Option<String>,
    pub is_draft: i64,
    pub has_attachments: i64,
    pub html_body: Option<String>,
    pub text_body: Option<String>,
    pub attachments_json: String,
    pub body_complete: i64,
    pub body_warning: Option<String>,
    pub recipient_headers_json: Option<String>,
    pub dsn_redraft_json: Option<String>,
    pub disposition_json: Option<String>,
    pub gmail_id: Option<String>,
    pub list_sort_ts: i64,
    pub forwarded: i64,
    pub draft_pending: i64,
    pub list_unsubscribe_json: Option<String>,
    pub snippet: String,
}

pub(crate) fn col_or_null(conn: &Connection, col: &str, fallback: &str) -> String {
    if table_has_column(conn, "messages", col) {
        col.to_owned()
    } else {
        fallback.to_owned()
    }
}

pub fn message_select_sql(conn: &Connection) -> String {
    message_projection(conn, "html_body, text_body, attachments_json")
}

pub(crate) fn followup_message_select_sql(conn: &Connection, include_text: bool) -> String {
    let bodies = if include_text {
        "substr(html_body, 1, 16384), substr(text_body, 1, 600), '[]'"
    } else {
        "NULL, NULL, '[]'"
    };
    message_projection(conn, bodies)
}

fn message_projection(conn: &Connection, bodies: &str) -> String {
    let cols = table_columns(conn, "messages");
    let col = |name: &'static str, fallback: &'static str| {
        if cols.contains(name) {
            name
        } else {
            fallback
        }
    };
    format!(
        "SELECT id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, in_reply_to,
                subject, from_addr, {from_address}, {from_display_name},
                to_json, cc_json, bcc_json, date_iso, {date_source}, is_draft,
                has_attachments, {bodies}, body_complete,
                {body_warning}, {recipient_headers_json}, {dsn_redraft_json}, {disposition_json}, {gmail_id},
                {list_sort_ts}, {forwarded}, {draft_pending}, {list_unsubscribe_json}, {snippet}
         FROM messages",
        from_address = col("from_address", "NULL"),
        from_display_name = col("from_display_name", "NULL"),
        date_source = col("date_source", "NULL"),
        body_warning = col("body_warning", "NULL"),
        recipient_headers_json = col("recipient_headers_json", "NULL"),
        dsn_redraft_json = col("dsn_redraft_json", "NULL"),
        disposition_json = col("disposition_json", "NULL"),
        gmail_id = col("gmail_id", "NULL"),
        list_sort_ts = col("list_sort_ts", "0"),
        forwarded = col("forwarded", "0"),
        draft_pending = col("draft_pending", "0"),
        list_unsubscribe_json = col("list_unsubscribe_json", "NULL"),
        snippet = col("snippet", "''"),
    )
}

pub fn map_message_row(row: &Row<'_>) -> rusqlite::Result<MessageRow> {
    let from_addr: String = row.get(9)?;
    let from_address_opt: Option<String> = row.get(10)?;
    Ok(MessageRow {
        id: row.get(0)?,
        account_id: row.get(1)?,
        folder_path: row.get(2)?,
        uid: row.get(3)?,
        uid_validity: row.get(4)?,
        thread_id: row.get(5)?,
        rfc_message_id: row.get(6)?,
        in_reply_to: row.get(7)?,
        subject: row.get(8)?,
        from_address: from_address_opt.unwrap_or_else(|| crate::address(&from_addr)),
        from_addr,
        from_display_name: row.get::<_, Option<String>>(11)?.unwrap_or_default(),
        to_json: row.get(12)?,
        cc_json: row.get(13)?,
        bcc_json: row.get(14)?,
        date_iso: row.get(15)?,
        date_source: row.get(16)?,
        is_draft: row.get(17)?,
        has_attachments: row.get(18)?,
        html_body: row.get(19)?,
        text_body: row.get(20)?,
        attachments_json: row.get(21)?,
        body_complete: row.get(22)?,
        body_warning: row.get(23)?,
        recipient_headers_json: row.get(24)?,
        dsn_redraft_json: row.get(25)?,
        disposition_json: row.get(26)?,
        gmail_id: row.get(27)?,
        list_sort_ts: row.get::<_, Option<i64>>(28)?.unwrap_or_default(),
        forwarded: row.get::<_, Option<i64>>(29)?.unwrap_or_default(),
        draft_pending: row.get::<_, Option<i64>>(30)?.unwrap_or_default(),
        list_unsubscribe_json: row.get(31)?,
        snippet: row.get::<_, Option<String>>(32)?.unwrap_or_default(),
    })
}

pub(crate) fn get_followup_message(
    conn: &Connection,
    account_id: &str,
    id: &str,
) -> Option<MessageRow> {
    let sql = format!(
        "{} WHERE account_id = ?1 AND id = ?2",
        followup_message_select_sql(conn, false)
    );
    conn.query_row(&sql, params![account_id, id], map_message_row)
        .ok()
}

pub fn get_message(conn: &Connection, id: &str) -> Option<MessageRow> {
    if id.is_empty() {
        return None;
    }
    let sql = format!("{} WHERE id = ?1", message_select_sql(conn));
    conn.query_row(&sql, [id], map_message_row)
        .optional()
        .ok()
        .flatten()
}

pub fn draft_revision(row: &MessageRow) -> String {
    if row.is_draft == 0 {
        return String::new();
    }
    let mut parts = vec![
        json!(row.id),
        json!(row.account_id),
        json!(row.folder_path),
        json!(row.rfc_message_id),
        json!(row.in_reply_to),
        json!(row.thread_id),
        json!(row.subject),
        json!(row.from_addr),
        json!(row.to_json),
        json!(row.cc_json),
        json!(row.bcc_json),
        json!(row.html_body),
        json!(row.text_body),
        json!(row.attachments_json),
        json!(row.date_iso),
    ];
    // Match `host/mail/db.js:1985` order: thread_id precedes in_reply_to.
    parts.swap(4, 5);
    if let Some(disp) = &row.disposition_json {
        if !disp.is_empty() {
            parts.push(json!(disp));
        }
    }
    if !row.from_display_name.is_empty() {
        let row_val = json!({
            "from_addr": row.from_addr,
            "from_address": row.from_address,
            "from_display_name": row.from_display_name,
        });
        if !cached_name_matches(&row_val, &[]) {
            parts.push(json!(row.from_display_name));
        }
    }
    let bytes = serde_json::to_vec(&parts).unwrap_or_default();
    sha256_hex(&bytes)
}

pub fn json_string_array(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

pub fn outgoing_has_file_attachments(attachments: &[Value]) -> bool {
    attachments
        .iter()
        .any(|item| item.is_object() && item.get("contentId").is_none_or(Value::is_null))
}

pub fn message_detail(row: &MessageRow) -> Value {
    let attachments = json_string_array(&row.attachments_json);
    let recipient_headers: Value = row
        .recipient_headers_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({ "replyTo": [] }));
    json!({
        "id": row.id,
        "accountId": row.account_id,
        "folderId": row.folder_path,
        "threadId": row.thread_id,
        "messageId": row.rfc_message_id,
        "inReplyTo": row.in_reply_to,
        "subject": row.subject,
        "from": row.from_addr,
        "fromAddress": row.from_address,
        "fromDisplayName": row.from_display_name,
        "to": json_string_array(&row.to_json),
        "cc": json_string_array(&row.cc_json),
        "bcc": json_string_array(&row.bcc_json),
        "replyTo": recipient_headers["replyTo"],
        "recipientHeaders": recipient_headers,
        "date": row.date_iso,
        "isDraft": row.is_draft != 0,
        "hasAttachments": outgoing_has_file_attachments(&attachments),
        "attachments": attachments,
        "htmlBody": row.html_body,
        "textBody": row.text_body,
        "bodyComplete": row.body_complete == 1,
        "bodyWarning": row.body_warning,
        "draftRevision": draft_revision(row),
    })
}

fn find_tag_end(
    bytes: &[u8],
    start: usize,
    last_gt: Option<usize>,
    failed_states: &mut Option<Vec<u8>>,
) -> Option<usize> {
    let last_gt = last_gt?;
    if start > last_gt {
        return None;
    }
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        if let Some(ref failed) = failed_states {
            let bit = match quote {
                None => 1u8,
                Some(b'\'') => 2u8,
                Some(_) => 4u8,
            };
            if (failed[i] & bit) != 0 {
                return None;
            }
        }
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'>' => return Some(i),
                b'"' | b'\'' => quote = Some(b),
                _ => {}
            }
        }
        i += 1;
    }
    let failed = failed_states.get_or_insert_with(|| vec![0u8; bytes.len()]);
    let mut j = start;
    let mut mark_quote: Option<u8> = None;
    while j < bytes.len() {
        let bit = match mark_quote {
            None => 1u8,
            Some(b'\'') => 2u8,
            Some(_) => 4u8,
        };
        if (failed[j] & bit) != 0 {
            break;
        }
        failed[j] |= bit;
        let b = bytes[j];
        if let Some(q) = mark_quote {
            if b == q {
                mark_quote = None;
            }
        } else if matches!(b, b'"' | b'\'') {
            mark_quote = Some(b);
        }
        j += 1;
    }
    None
}

fn find_closing_raw_tag_end(bytes: &[u8], start: usize, tag: &[u8]) -> Option<usize> {
    let mut i = start;
    while i + 2 + tag.len() < bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag.len()].eq_ignore_ascii_case(tag)
        {
            let after = bytes[i + 2 + tag.len()];
            if after == b'>' {
                return Some(i + 2 + tag.len());
            }
            if after.is_ascii_whitespace() || after == b'/' {
                let mut k = i + 2 + tag.len();
                let mut quote: Option<u8> = None;
                while k < bytes.len() {
                    let b = bytes[k];
                    if let Some(q) = quote {
                        if b == q {
                            quote = None;
                        }
                    } else if b == b'>' {
                        return Some(k);
                    } else if matches!(b, b'"' | b'\'') {
                        quote = Some(b);
                    }
                    k += 1;
                }
                return None;
            }
        }
        i += 1;
    }
    None
}

fn decode_plain_entity_at(input: &str, start: usize) -> Option<(char, usize)> {
    let bytes = input.as_bytes();
    let after_amp = start + 1;
    if after_amp >= bytes.len() {
        return None;
    }
    if bytes[after_amp] == b'#' {
        let mut idx = after_amp + 1;
        if idx >= bytes.len() {
            return None;
        }
        let radix = if matches!(bytes[idx], b'x' | b'X') {
            idx += 1;
            16u32
        } else {
            10u32
        };
        let mut cp: u32 = 0;
        let mut count = 0usize;
        while idx < bytes.len() {
            let d = match radix {
                16 if bytes[idx].is_ascii_hexdigit() => (bytes[idx] as char).to_digit(16)?,
                10 if bytes[idx].is_ascii_digit() => u32::from(bytes[idx] - b'0'),
                _ => break,
            };
            cp = cp.saturating_mul(radix).saturating_add(d).min(0x11_0000);
            count += 1;
            idx += 1;
        }
        if count == 0 || bytes.get(idx) != Some(&b';') {
            return None;
        }
        let ch = if cp == 0 || (0xD800..=0xDFFF).contains(&cp) || cp > 0x10_FFFF {
            '\u{FFFD}'
        } else {
            char::from_u32(cp).unwrap_or('\u{FFFD}')
        };
        return Some((ch, idx + 1));
    }

    let mut idx = after_amp;
    while idx < bytes.len() && bytes[idx].is_ascii_alphanumeric() && idx - after_amp < 16 {
        idx += 1;
    }
    if idx == after_amp || bytes.get(idx) != Some(&b';') {
        return None;
    }
    let name = &input[after_amp..idx];
    let ch = if name.eq_ignore_ascii_case("amp") {
        '&'
    } else if name.eq_ignore_ascii_case("lt") {
        '<'
    } else if name.eq_ignore_ascii_case("gt") {
        '>'
    } else if name.eq_ignore_ascii_case("quot") {
        '"'
    } else if name.eq_ignore_ascii_case("apos") {
        '\''
    } else if name.eq_ignore_ascii_case("nbsp") {
        ' '
    } else {
        return None;
    };
    Some((ch, idx + 1))
}

pub fn strip_html_plain(html: &str) -> String {
    let bytes = html.as_bytes();
    let last_gt = bytes.iter().rposition(|&b| b == b'>');
    let mut failed_states: Option<Vec<u8>> = None;
    let mut out = String::with_capacity(html.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                if let Some(rel) = html[i + 4..].find("-->") {
                    i = i + 4 + rel + 3;
                } else {
                    i = bytes.len();
                }
                out.push(' ');
                continue;
            }

            let raw_tag: Option<&[u8]> = if i + 6 < bytes.len()
                && bytes[i + 1..i + 6].eq_ignore_ascii_case(b"style")
                && (bytes[i + 6].is_ascii_whitespace() || matches!(bytes[i + 6], b'/' | b'>'))
            {
                Some(b"style")
            } else if i + 7 < bytes.len()
                && bytes[i + 1..i + 7].eq_ignore_ascii_case(b"script")
                && (bytes[i + 7].is_ascii_whitespace() || matches!(bytes[i + 7], b'/' | b'>'))
            {
                Some(b"script")
            } else {
                None
            };

            if let Some(tag) = raw_tag {
                if let Some(gt_pos) =
                    find_tag_end(bytes, i + 1 + tag.len(), last_gt, &mut failed_states)
                {
                    let self_closing = gt_pos > i + 1 + tag.len() && bytes[gt_pos - 1] == b'/';
                    if self_closing {
                        i = gt_pos + 1;
                    } else if let Some(close_gt) = find_closing_raw_tag_end(bytes, gt_pos + 1, tag)
                    {
                        i = close_gt + 1;
                    } else {
                        i = bytes.len();
                    }
                    out.push(' ');
                    continue;
                }
                out.push('<');
                i += 1;
                continue;
            }

            let is_tag_start = match bytes.get(i + 1) {
                Some(&b) if b.is_ascii_alphabetic() => true,
                Some(b'/') => bytes.get(i + 2).is_some_and(u8::is_ascii_alphabetic),
                Some(b'!' | b'?') => true,
                _ => false,
            };
            if is_tag_start {
                if let Some(gt_pos) = find_tag_end(bytes, i + 1, last_gt, &mut failed_states) {
                    i = gt_pos + 1;
                    out.push(' ');
                    continue;
                }
            }
            out.push('<');
            i += 1;
            continue;
        }

        if bytes[i] == b'&' {
            if let Some((ch, next_idx)) = decode_plain_entity_at(html, i) {
                out.push(ch);
                i = next_idx;
            } else {
                out.push('&');
                i += 1;
            }
            continue;
        }

        let start = i;
        i += 1;
        while i < bytes.len() && bytes[i] != b'<' && bytes[i] != b'&' {
            i += 1;
        }
        out.push_str(&html[start..i]);
    }

    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn insert_message_row(conn: &Connection, rec: &Value) -> Result<(), Value> {
    let mut cols = vec![
        "id",
        "account_id",
        "folder_path",
        "uid",
        "uid_validity",
        "thread_id",
        "rfc_message_id",
        "in_reply_to",
        "subject",
        "snippet",
        "from_addr",
        "to_json",
        "cc_json",
        "bcc_json",
        "date_iso",
        "list_sort_ts",
        "unread",
        "starred",
        "is_draft",
        "has_attachments",
        "html_body",
        "text_body",
        "attachments_json",
        "body_complete",
    ];
    let mut vals: Vec<rusqlite::types::Value> = vec![
        text_val(&rec["id"]),
        text_val(&rec["accountId"]),
        text_val(&rec["folderPath"]),
        int_val(rec["uid"].as_i64().unwrap_or(0)),
        int_val(rec["uidValidity"].as_i64().unwrap_or(0)),
        text_val(&rec["threadId"]),
        opt_text_val(&rec["rfcMessageId"]),
        opt_text_val(&rec["inReplyTo"]),
        text_val(&rec["subject"]),
        text_val(&rec["snippet"]),
        text_val(&rec["from"]),
        text_val_or(&rec["toJson"], "[]"),
        text_val_or(&rec["ccJson"], "[]"),
        text_val_or(&rec["bccJson"], "[]"),
        text_val(&rec["date"]),
        int_val(rec["listSortTs"].as_i64().unwrap_or(0)),
        int_val(i64::from(rec["unread"].as_bool().unwrap_or(false))),
        int_val(i64::from(rec["starred"].as_bool().unwrap_or(false))),
        int_val(i64::from(rec["isDraft"].as_bool().unwrap_or(false))),
        int_val(i64::from(rec["hasAttachments"].as_bool().unwrap_or(false))),
        opt_text_val(&rec["htmlBody"]),
        opt_text_val(&rec["textBody"]),
        text_val_or(&rec["attachmentsJson"], "[]"),
        int_val(i64::from(rec["bodyComplete"].as_bool().unwrap_or(true))),
    ];
    let existing_cols = table_columns(conn, "messages");
    for (col, key, default) in [
        ("from_address", "from", None),
        ("from_display_name", "fromDisplayName", None),
        (
            "recipient_headers_json",
            "recipientHeadersJson",
            Some("{\"replyTo\":[]}"),
        ),
        ("draft_pending", "draftPending", Some("1")),
        ("dsn_redraft_json", "dsnRedraftJson", None),
        ("disposition_json", "dispositionJson", None),
    ] {
        if existing_cols.contains(col) {
            cols.push(col);
            if col == "draft_pending" {
                vals.push(int_val(i64::from(rec[key].as_bool().unwrap_or(false))));
            } else if let Some(s) = rec[key].as_str() {
                vals.push(rusqlite::types::Value::Text(s.to_owned()));
            } else if let Some(d) = default {
                vals.push(rusqlite::types::Value::Text(d.to_owned()));
            } else {
                vals.push(rusqlite::types::Value::Null);
            }
        }
    }
    let placeholders = (1..=cols.len())
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO messages ({}) VALUES ({placeholders})",
        cols.join(", ")
    );
    conn.execute(&sql, rusqlite::params_from_iter(vals))
        .map_err(|_| fail("mail_db", "Failed to save message record."))?;
    Ok(())
}

fn text_val(v: &Value) -> rusqlite::types::Value {
    rusqlite::types::Value::Text(v.as_str().unwrap_or("").to_owned())
}

fn text_val_or(v: &Value, default: &str) -> rusqlite::types::Value {
    rusqlite::types::Value::Text(v.as_str().unwrap_or(default).to_owned())
}

fn opt_text_val(v: &Value) -> rusqlite::types::Value {
    v.as_str().map_or(rusqlite::types::Value::Null, |s| {
        rusqlite::types::Value::Text(s.to_owned())
    })
}

fn int_val(i: i64) -> rusqlite::types::Value {
    rusqlite::types::Value::Integer(i)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn storage_openers_reject_symlinks_and_hardlinks() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("morrow-b23-storage-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let real_db = dir.join("real.sqlite");
        Connection::open(&real_db).unwrap();

        symlink(&real_db, dir.join(MAIL_DB)).unwrap();
        symlink(&real_db, dir.join(TEMPLATES_DB)).unwrap();
        symlink(&real_db, dir.join(LOCAL_FOLDERS_DB)).unwrap();
        symlink(&real_db, dir.join(JOURNAL_FILE)).unwrap();

        assert!(open_mail_rw(&dir).is_err());
        assert!(open_mail_ro_if_present(&dir).is_err());
        assert!(open_templates_rw_if_present(&dir).is_none());
        assert!(open_local_ro(&dir).is_err());
        assert!(append_morrowj1_record(
            &dir,
            "req-1",
            "acct-1",
            "test",
            b"{}",
            MutationState::Prepared,
            None,
        )
        .is_err());

        fs::remove_file(dir.join(MAIL_DB)).unwrap();
        fs::hard_link(&real_db, dir.join(MAIL_DB)).unwrap();
        assert!(open_mail_rw(&dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r10_days_from_civil_and_parse_iso_reject_overflow() {
        assert_eq!(days_from_civil(i64::MAX, 1, 1), None);
        assert_eq!(days_from_civil(i64::MIN, 1, 1), None);
        assert_eq!(days_from_civil((i64::MAX / 400) * 400, 1, 1), None);
        assert_eq!(parse_iso_utc_ms("999999999999999-01-01T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("999999999-01-01T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("-999999999-01-01T00:00:00Z"), None);
        assert!(parse_iso_utc_ms("2026-12-08T10:00:00.123Z").is_some());
    }
}

#[cfg(test)]
mod strip_html_plain_tests {
    use super::strip_html_plain;

    #[test]
    fn r13_s9_strip_html_plain_suppresses_style_script_comments_decodes_entities_and_keeps_orphan_lt(
    ) {
        assert_eq!(
            strip_html_plain(
                "<style type=\"text/css\">.x{color:red}</style><script>alert(\"1 > 0\")</script><!-- secret -->Hello &amp; world&#33; &#x1F642;"
            ),
            "Hello & world! 🙂"
        );
        assert_eq!(
            strip_html_plain(
                "<STYLE>.a{display:none}</STYLE><SCRIPT SRC=\"a.js\"/>Keep&nbsp;&apos;it&apos; &QUOT;safe\u{FFFD}&quot; &#0; &#xD800; &#x110000;"
            ),
            "Keep 'it' \"safe\u{FFFD}\" \u{FFFD} \u{FFFD} \u{FFFD}"
        );
        assert_eq!(strip_html_plain("a < b and c > d"), "a < b and c > d");
        assert_eq!(strip_html_plain("price < 100"), "price < 100");
        assert_eq!(strip_html_plain("<3 and a <div"), "<3 and a <div");
        assert_eq!(strip_html_plain("<p title=\"1 > 0\">ok</p>"), "ok");
        assert_eq!(
            strip_html_plain("&lt;script&gt;keep&lt;/script&gt;"),
            "<script>keep</script>"
        );
        let adversarial = format!("{}\" >", "<a ".repeat(10_000));
        let stripped = strip_html_plain(&adversarial);
        assert!(stripped.starts_with("<a "));
    }
}

const FOLLOWUP_SETTINGS_FILE: &str = "followup-settings.json";
const FOLLOWUP_SETTINGS_CAP: u64 = 64 * 1024;
static FOLLOWUP_SETTINGS_WRITES: Mutex<u64> = Mutex::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FollowupSettings {
    pub version: u32,
    pub proactive_enabled: bool,
    pub awaiting_reply_hours: u32,
    pub waiting_on_others_days: u32,
    pub hide_handled_and_cc: bool,
    pub semantic_check_enabled: bool,
    pub proactive_notifications: ProactiveNotificationSettings,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProactiveNotificationSettings {
    pub due_reminders_enabled: bool,
    pub unowned_threads_enabled: bool,
    pub daily_cap: u8,
    pub quiet_hours_enabled: bool,
    pub quiet_hours_start: String,
    pub quiet_hours_end: String,
}

fn quiet_time(value: &str) -> bool {
    matches!(value.as_bytes(), [a, b, b':', c, d] if [a, b, c, d].into_iter().all(u8::is_ascii_digit)
        && (a - b'0') * 10 + (b - b'0') < 24 && *c < b'6')
}

fn normalize_followup_settings(value: &Value) -> FollowupSettings {
    let value = if value["version"] == 1 {
        value
    } else {
        &Value::Null
    };
    let notice = &value["proactiveNotifications"];
    let time = |key: &str, default: &str| {
        notice[key]
            .as_str()
            .filter(|value| quiet_time(value))
            .unwrap_or(default)
            .to_owned()
    };
    let quiet_hours_start = time("quietHoursStart", "22:00");
    let quiet_hours_end = time("quietHoursEnd", "08:00");
    FollowupSettings {
        version: 1,
        proactive_enabled: value["proactiveEnabled"].as_bool().unwrap_or(true),
        awaiting_reply_hours: value["awaitingReplyHours"]
            .as_u64()
            .filter(|value| matches!(value, 12 | 24 | 48 | 72))
            .unwrap_or(24) as u32,
        waiting_on_others_days: value["waitingOnOthersDays"]
            .as_u64()
            .filter(|value| matches!(value, 3 | 5 | 7 | 14))
            .unwrap_or(7) as u32,
        hide_handled_and_cc: value["hideHandledAndCc"].as_bool().unwrap_or(true),
        semantic_check_enabled: value["semanticCheckEnabled"].as_bool().unwrap_or(false),
        proactive_notifications: ProactiveNotificationSettings {
            due_reminders_enabled: notice["dueRemindersEnabled"].as_bool().unwrap_or(true),
            unowned_threads_enabled: notice["unownedThreadsEnabled"].as_bool().unwrap_or(true),
            daily_cap: notice["dailyCap"].as_u64().unwrap_or(2).min(5) as u8,
            quiet_hours_enabled: notice["quietHoursEnabled"] == true
                && quiet_hours_start != quiet_hours_end,
            quiet_hours_start,
            quiet_hours_end,
        },
    }
}

fn private_followup_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        // O_NOFOLLOW and O_NONBLOCK also reject symlink/FIFO swaps at open.
        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        options.custom_flags(0x0100 | 0x0004);
        #[cfg(all(
            target_os = "linux",
            not(any(target_arch = "arm", target_arch = "aarch64"))
        ))]
        options.custom_flags(0o400000 | 0o4000);
        #[cfg(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")))]
        options.custom_flags(0o100000 | 0o4000);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    options
}

pub fn load_followup_settings(profile_dir: &Path) -> FollowupSettings {
    let value = (|| {
        ensure_safe_profile_dir(profile_dir).ok()?;
        let path = profile_dir.join(FOLLOWUP_SETTINGS_FILE);
        ensure_safe_regular_file(&path, false).ok()?;
        let file = private_followup_options().read(true).open(path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file()
            || is_reparse_point(&metadata)
            || metadata.len() > FOLLOWUP_SETTINGS_CAP
        {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return None;
            }
        }
        let mut bytes = Vec::new();
        file.take(FOLLOWUP_SETTINGS_CAP + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 <= FOLLOWUP_SETTINGS_CAP)
            .then(|| serde_json::from_slice(&bytes).ok())
            .flatten()
    })()
    .unwrap_or(Value::Null);
    normalize_followup_settings(&value)
}

pub fn followup_settings_snapshot(profile_dir: &Path) -> (FollowupSettings, u64) {
    let revision = FOLLOWUP_SETTINGS_WRITES
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    (load_followup_settings(profile_dir), *revision)
}

pub fn with_current_followup_settings<T>(
    profile_dir: &Path,
    expected: &(FollowupSettings, u64),
    run: impl FnOnce() -> T,
) -> Option<T> {
    let revision = FOLLOWUP_SETTINGS_WRITES
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    (*revision == expected.1 && load_followup_settings(profile_dir) == expected.0).then(run)
}

pub fn save_followup_settings(
    profile_dir: &Path,
    patch: &Value,
) -> Result<FollowupSettings, Value> {
    let invalid = || fail("followup_settings", "Choose valid follow-up settings.");
    let patch = patch
        .as_object()
        .filter(|fields| fields.len() <= 7)
        .ok_or_else(invalid)?;
    let mut revision = FOLLOWUP_SETTINGS_WRITES
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    let previous = load_followup_settings(profile_dir);
    let mut merged = json!(previous);
    for (key, value) in patch {
        if key == "proactiveNotifications" {
            let fields = value
                .as_object()
                .filter(|fields| fields.len() <= 6)
                .ok_or_else(invalid)?;
            for (field, value) in fields {
                if merged[key].get(field).is_none() {
                    return Err(invalid());
                }
                merged[key][field] = value.clone();
            }
        } else {
            if merged.get(key).is_none() {
                return Err(invalid());
            }
            merged[key] = value.clone();
        }
    }
    let settings = normalize_followup_settings(&merged);
    if json!(settings) != merged {
        return Err(invalid());
    }

    let path = profile_dir.join(FOLLOWUP_SETTINGS_FILE);
    ensure_safe_regular_file(&path, true)?;
    let write_error = || fail("followup_settings", "Could not save follow-up settings.");
    let bytes = serde_json::to_vec(&settings).map_err(|_| write_error())?;
    // The name only avoids collisions. Exclusive creation establishes ownership of the file.
    for _ in 0..2 {
        let temp = profile_dir.join(format!(
            ".followup-settings-{}-{}.tmp",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = match private_followup_options()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(write_error()),
        };
        let flushed = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        if flushed.and_then(|()| fs::rename(&temp, &path)).is_err() {
            let _ = fs::remove_file(temp);
            return Err(write_error());
        }
        if settings != previous {
            *revision = revision.wrapping_add(1);
        }
        return Ok(settings);
    }
    Err(write_error())
}

#[cfg(test)]
mod w4_rs1_storage_tests {
    use super::*;
    use std::time::Instant;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morrow-compose-storage-{tag}-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn open_mail_rw_skips_delete_pragma_write_under_shared_reader_and_caches_identity() {
        let dir = unique_test_dir("shared-reader");
        let db_path = dir.join(MAIL_DB);
        {
            let setup = Connection::open(&db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "DELETE").unwrap();
            setup
                .execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);")
                .unwrap();
        }

        // Hold a SHARED read lock on mail.sqlite; an unconditional `PRAGMA journal_mode = DELETE`
        // would stall waiting for a write lock upgrade, whereas read-only probe + identity cache
        // succeeds immediately.
        let reader = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let started = Instant::now();
        let rw1 = open_mail_rw(&dir).unwrap();
        let mode1: String = rw1
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(mode1.eq_ignore_ascii_case("delete"), "got {mode1}");
        drop(rw1);

        let rw2 = open_mail_rw(&dir).unwrap();
        let mode2: String = rw2
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(mode2.eq_ignore_ascii_case("delete"), "got {mode2}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "open_mail_rw must not stall on SHARED reader"
        );
        drop(rw2);
        drop(reader);

        let ro = open_mail_ro_if_present(&dir).unwrap().unwrap();
        let ro_count: i64 = ro
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ro_count, 1);
        drop(ro);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_rw_converts_wal_back_to_delete_for_mail_and_templates() {
        let dir = unique_test_dir("wal-to-delete");
        for name in [MAIL_DB, TEMPLATES_DB] {
            let db_path = dir.join(name);
            let setup = Connection::open(&db_path).unwrap();
            setup.pragma_update(None, "journal_mode", "WAL").unwrap();
            setup
                .execute_batch("CREATE TABLE k (id INTEGER PRIMARY KEY); INSERT INTO k VALUES (1);")
                .unwrap();
        }

        let mail_conn = open_mail_rw(&dir).unwrap();
        let mail_mode: String = mail_conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(
            mail_mode.eq_ignore_ascii_case("delete"),
            "mail.sqlite must be converted back to DELETE, got {mail_mode}"
        );
        drop(mail_conn);

        let tpl_conn = open_templates_rw_if_present(&dir).unwrap();
        let tpl_mode: String = tpl_conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert!(
            tpl_mode.eq_ignore_ascii_case("delete"),
            "templates.sqlite must be converted back to DELETE, got {tpl_mode}"
        );
        drop(tpl_conn);

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod w7_rust3_storage_tests {
    use super::*;

    #[test]
    fn parse_iso_utc_ms_supports_offsets_calendar_days_and_ascii_fraction() {
        let base_utc = parse_iso_utc_ms("2026-01-01T00:00:00Z").expect("valid UTC");
        assert_eq!(
            parse_iso_utc_ms("2026-01-01T08:00:00+08:00"),
            Some(base_utc)
        );
        assert_eq!(
            parse_iso_utc_ms("2025-12-31T19:00:00-05:00"),
            Some(base_utc)
        );
        assert_eq!(
            parse_iso_utc_ms("2026-01-01T00:00:00+00:00"),
            Some(base_utc)
        );
        assert_eq!(
            parse_iso_utc_ms("2026-01-01T00:00:00-00:00"),
            Some(base_utc)
        );
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00+24:00"), None);
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00+08:60"), None);
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00+0800"), None);
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00"), None);

        // Leap-year and per-month day validation
        assert!(parse_iso_utc_ms("2024-02-29T00:00:00Z").is_some());
        assert!(parse_iso_utc_ms("2000-02-29T00:00:00Z").is_some());
        assert_eq!(parse_iso_utc_ms("2025-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("1900-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-04-31T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-06-31T00:00:00Z"), None);

        // Fractional seconds must be non-empty ASCII digits
        assert_eq!(
            parse_iso_utc_ms("2026-01-01T00:00:00.1Z"),
            Some(base_utc + 100)
        );
        assert_eq!(
            parse_iso_utc_ms("2026-01-01T00:00:00.12Z"),
            Some(base_utc + 120)
        );
        assert_eq!(
            parse_iso_utc_ms("2026-01-01T00:00:00.123456Z"),
            Some(base_utc + 123)
        );
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00.Z"), None);
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00.123abcZ"), None);
        assert_eq!(parse_iso_utc_ms("2026-01-01T00:00:00.+12Z"), None);
    }

    #[test]
    fn table_columns_caches_per_schema_version_and_invalidates_on_alter_table() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w7-rust3-table-info-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join(MAIL_DB);
        {
            let setup = Connection::open(&db_path).unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE messages (
                        id TEXT PRIMARY KEY,
                        account_id TEXT NOT NULL,
                        folder_path TEXT NOT NULL
                    );",
                )
                .unwrap();
        }

        let conn = open_mail_rw(&dir).unwrap();
        let before = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        for _ in 0..50 {
            let sql = followup_message_select_sql(&conn, false);
            assert!(sql.contains("FROM messages"));
            assert!(!table_has_column(&conn, "messages", "snippet"));
        }
        let after_cached = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert!(
            after_cached.saturating_sub(before) <= 2,
            "expected cached PRAGMA table_info (delta <= 2), got delta {}",
            after_cached.saturating_sub(before)
        );

        // ALTER TABLE increments schema_version and invalidates the cache immediately.
        conn.execute_batch("ALTER TABLE messages ADD COLUMN snippet TEXT;")
            .unwrap();
        assert!(table_has_column(&conn, "messages", "snippet"));
        assert!(followup_message_select_sql(&conn, false).contains(", snippet"));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_columns_transient_busy_error_does_not_poison_cache() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w7-rust3-table-info-busy-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join(MAIL_DB);
        {
            let setup = Connection::open(&db_path).unwrap();
            setup
                .execute_batch(
                    "CREATE TABLE messages (
                        id TEXT PRIMARY KEY,
                        account_id TEXT NOT NULL,
                        folder_path TEXT NOT NULL
                    );
                    CREATE TABLE drafts (
                        id TEXT PRIMARY KEY,
                        body TEXT NOT NULL
                    );",
                )
                .unwrap();
        }

        let conn = open_mail_rw(&dir).unwrap();
        // 1. PRAGMA schema_version succeeds (cache_key is Some), then PRAGMA table_info
        //    encounters a transient SQLITE_BUSY error: result must be empty and NOT cached.
        let key = table_column_cache_key(&conn, "messages").expect("expected valid cache key");
        INJECT_TABLE_INFO_BUSY.with(|flag| flag.set(true));
        let failed = table_columns(&conn, "messages");
        assert!(failed.is_empty());
        {
            let cache = TABLE_COLUMN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
            let guard = cache.lock().unwrap_or_else(|err| err.into_inner());
            assert!(
                !guard.contains_key(&key),
                "transient PRAGMA table_info error must not poison TABLE_COLUMN_CACHE"
            );
        }

        let before_retry = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        let recovered = table_columns(&conn, "messages");
        assert!(recovered.contains("id"));
        assert!(recovered.contains("account_id"));
        assert!(recovered.contains("folder_path"));
        let after_retry = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(after_retry.saturating_sub(before_retry), 1);

        // Subsequent lookup hits the now-populated cache without re-running PRAGMA table_info.
        assert!(table_has_column(&conn, "messages", "account_id"));
        let after_hit = TABLE_INFO_PRAGMA_EXECUTIONS.with(std::cell::Cell::get);
        assert_eq!(after_hit, after_retry);

        // 2. Real cross-connection EXCLUSIVE lock contention must also recover cleanly.
        conn.busy_timeout(Duration::ZERO).unwrap();
        let locker = Connection::open(&db_path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        assert!(table_columns(&conn, "drafts").is_empty());
        locker.execute_batch("ROLLBACK;").unwrap();
        drop(locker);

        let drafts_cols = table_columns(&conn, "drafts");
        assert!(drafts_cols.contains("id"));
        assert!(drafts_cols.contains("body"));

        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod w17_rust2_storage_tests {
    use super::*;

    fn unique_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w17-rust2-storage-{tag}-{}-{}",
            std::process::id(),
            NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_settings_rejects_oversized_and_unsafe_paths_while_loading_valid_file() {
        let dir = unique_test_dir("settings-valid-and-cap");
        let valid_json = json!({
            "brainCompose": {
                "ccByDomain": { "example.test": ["cc@example.test"] }
            }
        });
        fs::write(dir.join(SETTINGS_FILE), valid_json.to_string()).unwrap();
        let loaded = load_settings(&dir);
        assert_eq!(loaded["ccByDomain"]["example.test"], json!(["cc@example.test"]));

        // Oversized (> 1 MiB) settings.json must be rejected.
        let padding = " ".repeat(1024 * 1024 + 32);
        let huge = format!("{{\"brainCompose\":{{\"ccByDomain\":{{\"example.test\":[\"cc@example.test\"]}}}}{padding}}}");
        fs::write(dir.join(SETTINGS_FILE), huge).unwrap();
        assert_eq!(load_settings(&dir), json!({}));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Symlink settings.json must be rejected.
            let outside = unique_test_dir("settings-outside");
            let secret = outside.join("secret.json");
            fs::write(&secret, valid_json.to_string()).unwrap();
            let sym_profile = unique_test_dir("settings-symlink");
            symlink(&secret, sym_profile.join(SETTINGS_FILE)).unwrap();
            assert_eq!(load_settings(&sym_profile), json!({}));

            // Hardlink settings.json (nlink == 2) must be rejected.
            let hl_profile = unique_test_dir("settings-hardlink");
            fs::hard_link(&secret, hl_profile.join(SETTINGS_FILE)).unwrap();
            assert_eq!(load_settings(&hl_profile), json!({}));

            // Symlink profile directory must be rejected by load_settings and check_db_and_sidecars.
            let real_profile = unique_test_dir("profile-real");
            fs::write(real_profile.join(SETTINGS_FILE), valid_json.to_string()).unwrap();
            let link_parent = unique_test_dir("profile-link-parent");
            let link_profile = link_parent.join("profile-link");
            symlink(&real_profile, &link_profile).unwrap();
            assert_eq!(load_settings(&link_profile), json!({}));
            assert!(check_db_and_sidecars(&link_profile, MAIL_DB, true).is_err());

            let _ = fs::remove_dir_all(&outside);
            let _ = fs::remove_dir_all(&sym_profile);
            let _ = fs::remove_dir_all(&hl_profile);
            let _ = fs::remove_dir_all(&real_profile);
            let _ = fs::remove_dir_all(&link_parent);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_morrowj1_record_enforces_safe_profile_and_rejects_symlinks_and_hardlinks() {
        let dir = unique_test_dir("journal-ok");
        append_morrowj1_record(
            &dir,
            "req-1",
            "acc-1",
            "send",
            b"payload",
            MutationState::Prepared,
            None,
        )
        .expect("regular profile journal write should succeed");
        assert!(dir.join(JOURNAL_FILE).is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Symlink journal target must be rejected without modifying the outside file.
            let outside = unique_test_dir("journal-outside");
            let target = outside.join("victim.txt");
            fs::write(&target, b"untouched").unwrap();
            let sym_profile = unique_test_dir("journal-symlink");
            symlink(&target, sym_profile.join(JOURNAL_FILE)).unwrap();
            assert!(append_morrowj1_record(
                &sym_profile,
                "req-2",
                "acc-1",
                "send",
                b"payload",
                MutationState::Prepared,
                None,
            )
            .is_err());
            assert_eq!(fs::read(&target).unwrap(), b"untouched");

            // Hardlink journal target (nlink == 2) must be rejected.
            let hl_profile = unique_test_dir("journal-hardlink");
            fs::hard_link(&target, hl_profile.join(JOURNAL_FILE)).unwrap();
            assert!(append_morrowj1_record(
                &hl_profile,
                "req-3",
                "acc-1",
                "send",
                b"payload",
                MutationState::Prepared,
                None,
            )
            .is_err());
            assert_eq!(fs::read(&target).unwrap(), b"untouched");

            // Symlink profile directory must be rejected.
            let link_parent = unique_test_dir("journal-link-parent");
            let link_profile = link_parent.join("profile-link");
            symlink(&dir, &link_profile).unwrap();
            assert!(append_morrowj1_record(
                &link_profile,
                "req-4",
                "acc-1",
                "send",
                b"payload",
                MutationState::Prepared,
                None,
            )
            .is_err());

            let _ = fs::remove_dir_all(&outside);
            let _ = fs::remove_dir_all(&sym_profile);
            let _ = fs::remove_dir_all(&hl_profile);
            let _ = fs::remove_dir_all(&link_parent);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
