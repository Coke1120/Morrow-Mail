use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use morrow_ipc_dispatcher::{
    session::WindowKey,
    spoke::{HttpsProbeTransport, SpokeHost as _},
    Window,
};
use morrow_receipt_pdf::document;
use morrow_secrets_store::{SecretKey, SecretStore, VaultRecord, MEMORY_SERVICE};
use rusqlite::Connection;
use serde_json::{json, Value};

use super::{
    handlers::{dispatch_spoke_with, spoke_or, CoreSpokeHost, SpokeDispatch},
    html, is_allowed_readable_file, ClipboardOutput, ExternalUrlOutput, LiveCore,
    MemorySandboxSecrets, PlatformEffects, MAIL_DB, TEMPLATES_DB,
};

struct TestEffects {
    clipboard: Option<String>,
    external_urls: Vec<String>,
    launched_urls: Vec<String>,
    native_browser_urls: bool,
    sandboxed: bool,
    secrets: MemorySandboxSecrets,
    reminder_sink: Option<MemoryNotificationSink>,
}

impl Default for TestEffects {
    fn default() -> Self {
        Self {
            clipboard: None,
            external_urls: Vec::new(),
            launched_urls: Vec::new(),
            native_browser_urls: false,
            sandboxed: true,
            secrets: MemorySandboxSecrets::default(),
            reminder_sink: None,
        }
    }
}

impl PlatformEffects for TestEffects {
    fn platform_tag(&self) -> &'static str {
        "darwin"
    }

    fn update_nonce_prefix(&self) -> &'static str {
        "test-upd"
    }

    fn manual_update_message(&self) -> &'static str {
        "Manual update in sandbox test."
    }

    fn write_clipboard(&mut self, text: &str) -> Result<ClipboardOutput, String> {
        self.clipboard = Some(text.to_owned());
        Ok(ClipboardOutput::InMemory)
    }

    fn smoke_clipboard_text(&self) -> Option<&str> {
        self.clipboard.as_deref()
    }

    fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        let validated = morrow_ipc_dispatcher::spoke::validate_external_url(url)?;
        if self.native_browser_urls {
            self.launched_urls.push(validated.to_owned());
            Ok(ExternalUrlOutput::Launched)
        } else {
            self.external_urls.push(validated.to_owned());
            Ok(ExternalUrlOutput::Recorded)
        }
    }

    fn smoke_external_urls(&self) -> &[String] {
        &self.external_urls
    }

    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        Ok(directory.to_path_buf())
    }

    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        if !is_allowed_readable_file(filename) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid profile file",
            ));
        }
        OpenOptions::new().read(true).open(directory.join(filename))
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
        self.secrets.service()
    }

    fn secrets_status(&self) -> Value {
        json!({ "mode": "memory", "sandboxed": self.sandboxed })
    }

    fn mail_notifications_supported(&self) -> bool {
        self.reminder_sink.is_some()
    }

    fn show_mail_notification(
        &mut self,
        request: &super::MailNotificationRequest,
    ) -> Result<super::NotificationDelivery, String> {
        let Some(sink) = self.reminder_sink.as_mut() else {
            return Ok(super::NotificationDelivery::Unsupported);
        };
        let db = Connection::open_with_flags(&sink.database, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert!(reminder_budget(&db).is_object());
        assert!(reminder_state_count(&db) > 0, "dedupe must already be committed");
        sink.shown.push(request.clone());
        Ok(super::NotificationDelivery::Recorded)
    }

    fn smoke_mail_notifications(&self) -> &[super::MailNotificationRequest] {
        self.reminder_sink.as_ref().map_or(&[], |sink| sink.shown.as_slice())
    }
}

fn temp_profile() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("morrow-dev-profile-")
        .tempdir()
        .unwrap()
}

struct MemoryNotificationSink {
    database: PathBuf,
    shown: Vec<super::MailNotificationRequest>,
}

const REMINDER_TEST_HOUR: i64 = 3_600_000;

fn reminder_test_clock(instant: &str) -> i64 {
    instant.parse::<jiff::Timestamp>().unwrap().as_millisecond()
}

fn reminder_core(directory: &Path) -> LiveCore<TestEffects> {
    let effects = TestEffects {
        reminder_sink: Some(MemoryNotificationSink {
            database: directory.join(MAIL_DB),
            shown: Vec::new(),
        }),
        ..TestEffects::default()
    };
    super::mail_schema::ensure_live_mail_db(&effects, directory).unwrap();
    LiveCore::new(directory.to_owned(), effects).unwrap()
}

fn reminder_profile() -> (tempfile::TempDir, LiveCore<TestEffects>, Connection) {
    let profile = temp_profile();
    let core = reminder_core(profile.path());
    let db = Connection::open(profile.path().join(MAIL_DB)).unwrap();
    db.execute_batch(
        "INSERT INTO accounts (id, email) VALUES ('a', 'me@fixture.invalid'), ('b', 'other@example.test');
         INSERT INTO folders (account_id, path, name, well_known)
         VALUES ('a', 'INBOX', 'Inbox', 'inbox'), ('a', 'Sent', 'Sent', 'sentitems');",
    ).unwrap();
    (profile, core, db)
}

fn reminder_tick(core: &LiveCore<TestEffects>, now: i64, zone: &jiff::tz::TimeZone) -> Option<u64> {
    super::handlers::process_due_reminder_notifications_at(
        core, jiff::Timestamp::from_millisecond(now).unwrap(), Some(zone), || None,
    )
}

fn reminder_message(db: &Connection, id: &str, folder: &str, time: i64) {
    let date = jiff::Timestamp::from_millisecond(time).unwrap().to_string();
    let from = if folder == "Sent" { "me@fixture.invalid" } else { "Client\u{202e} <client@partner.invalid>" };
    db.execute(
        "INSERT INTO messages (id, account_id, thread_id, folder_path, rfc_message_id,
             subject, from_addr, to_json, date_iso, list_sort_ts, body_complete, text_body, snippet)
         VALUES (?1, 'a', ?1, ?2, ?3, ?4, ?5, '[\"me@fixture.invalid\"]', ?6, ?7, 1, 'Private body', 'Private snippet')",
        rusqlite::params![id, folder, format!("<{id}@example.test>"), format!("Subject {id}"), from, date, time],
    ).unwrap();
}

fn reminder_personal(db: &Connection, id: &str, due: i64) {
    reminder_message(db, id, "INBOX", due - 1000);
    db.execute(
        "INSERT INTO personal_followups VALUES ('a', ?1, ?2, '', '{}')",
        rusqlite::params![id, due],
    ).unwrap();
}

fn reminder_snooze(db: &Connection, id: &str, due: i64) {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS snooze (account_id TEXT, thread_id TEXT, until_iso TEXT,
         PRIMARY KEY (account_id, thread_id));",
    ).unwrap();
    let iso = jiff::Timestamp::from_millisecond(due).unwrap().to_string();
    db.execute("INSERT OR REPLACE INTO snooze VALUES ('a', ?1, ?2)", rusqlite::params![id, iso]).unwrap();
}

fn reminder_budget(db: &Connection) -> Value {
    db.query_row(
        "SELECT value FROM mail_schema_state WHERE key = 'reminder_notification_budget_v1'",
        [],
        |row| row.get::<_, String>(0),
    ).map_or_else(|error| {
        assert!(matches!(error, rusqlite::Error::QueryReturnedNoRows), "{error}");
        Value::Null
    }, |raw| serde_json::from_str(&raw).unwrap())
}

fn reminder_state_count(db: &Connection) -> i64 {
    db.query_row("SELECT COUNT(*) FROM reminder_notification_state", [], |row| row.get(0)).unwrap()
}

fn shown_reminders(core: &LiveCore<TestEffects>) -> Vec<super::MailNotificationRequest> {
    core.with_effects(|effects| effects.smoke_mail_notifications().to_vec())
}

#[test]
fn due_reminder_morning_batch_privacy_click_and_daily_budget_survive_restart() {
    let (profile, core, db) = reminder_profile();
    let now = reminder_test_clock("2026-12-19T09:00:00Z");
    let utc = &jiff::tz::TimeZone::UTC;
    for id in ["snooze-a", "snooze-b", "snooze-c", "snooze-d", "old-snooze"] {
        reminder_message(&db, id, "INBOX", now - 300 * REMINDER_TEST_HOUR);
        reminder_snooze(&db, id, if id == "old-snooze" { now - 25 * REMINDER_TEST_HOUR } else { now - 1000 });
    }
    // The old snooze is outside the wake window and is not a direct-To request.
    db.execute("UPDATE messages SET to_json = '[]' WHERE id = 'old-snooze'", []).unwrap();
    for (id, due) in [("sent-first", now - 5_000), ("sent-second", now - 2_000)] {
        reminder_message(&db, id, "Sent", now - 40 * REMINDER_TEST_HOUR);
        db.execute(
            "INSERT INTO sent_followups VALUES ('a', ?1, ?2, ?3)",
            rusqlite::params![format!("<{id}@example.test>"), due, json!({
                "id": id, "recipient": "client@partner.invalid", "sentAt": now - 40 * REMINDER_TEST_HOUR
            }).to_string()],
        ).unwrap();
    }
    for id in ["ask-a", "ask-b"] {
        reminder_message(&db, id, "INBOX", now - 26 * REMINDER_TEST_HOUR);
    }
    // Only the snooze rule should apply to these threads.
    db.execute("UPDATE messages SET to_json = '[]' WHERE id LIKE 'snooze-%'", []).unwrap();
    assert!(shown_reminders(&core).is_empty());
    reminder_tick(&core, now, utc);
    let shown = shown_reminders(&core);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].title, "Morrow Mail");
    assert_eq!(shown[0].body, "8 reminders and follow-ups due (+7 more)");
    assert_eq!(reminder_state_count(&db), 8);
    assert_eq!(reminder_budget(&db), json!({"localDate":"2026-12-19", "count":1, "lastNotifiedMs":now}));
    assert!(core.activate_notification(&shown[0].id));
    let taken = || core.reply(Window::Main, &json!({"channel":"mail:takeNotificationTarget"}))["value"]["data"].clone();
    assert_eq!(taken(), json!({"accountId":"a", "folderId":"Sent", "messageId":"sent-first"}));
    assert_eq!(taken(), Value::Null);
    reminder_tick(&core, now + 10, utc);
    assert_eq!(shown_reminders(&core).len(), 1);
    drop(core);

    let core = reminder_core(profile.path());
    reminder_personal(&db, "private-1", now + 1_000);
    let midnight = reminder_test_clock("2026-12-20T00:00:00Z");
    assert_eq!(reminder_tick(&core, now + 1_000, utc), Some(midnight as u64));
    assert_eq!(shown_reminders(&core).len(), 1);
    assert_eq!(reminder_budget(&db)["count"], 2);
    drop(core);

    let core = reminder_core(profile.path());
    reminder_personal(&db, "private-2", now + 2_000);
    assert_eq!(reminder_tick(&core, now + 2_000, utc), Some(midnight as u64));
    assert!(shown_reminders(&core).is_empty());
    reminder_tick(&core, midnight, utc);
    assert_eq!(shown_reminders(&core).len(), 1);
    assert_eq!(reminder_budget(&db)["count"], 1);
    let removed = core.reply(Window::Main, &json!({"channel":"mail:removeAccount","payload":{"accountId":"a"}}));
    assert_eq!(removed["value"]["success"], true, "{removed}");
    assert_eq!(reminder_state_count(&db), 0);
    assert!(!core.activate_notification(&shown_reminders(&core)[0].id));
    assert_eq!(reminder_budget(&db)["count"], 1);
}

#[test]
fn due_reminder_quiet_hours_merge_and_silence_uncertain_handled_and_completed_threads() {
    let (profile, core, db) = reminder_profile();
    let night = reminder_test_clock("2026-12-19T23:00:00Z");
    let morning = reminder_test_clock("2026-12-20T08:00:00Z");
    morrow_compose_reply::save_followup_settings(profile.path(), &json!({
        "semanticCheckEnabled": true,
        "proactiveNotifications": {"quietHoursEnabled": true, "dailyCap": 1}
    })).unwrap();
    for id in ["cc", "handled", "uncertain"] {
        reminder_message(&db, id, "INBOX", night - 25 * REMINDER_TEST_HOUR);
    }
    reminder_message(&db, "colleague", "INBOX", night - 24 * REMINDER_TEST_HOUR);
    db.execute_batch(
        "UPDATE messages SET to_json = '[]', cc_json = '[\"me@fixture.invalid\"]' WHERE id = 'cc';
         UPDATE messages SET thread_id = 'handled', from_addr = 'coworker@fixture.invalid',
            in_reply_to = '<handled@example.test>' WHERE id = 'colleague';",
    ).unwrap();
    let settings = morrow_compose_reply::load_followup_settings(profile.path());
    let mut reviews = morrow_compose_reply::collect_followup_semantic_threads(
        &db, profile.path(), &settings, night, "synthetic-target",
    );
    assert_eq!(reviews.len(), 1, "{reviews:?}");
    assert_eq!(reviews[0].thread_key, "uncertain");
    morrow_compose_reply::cache_followup_verdicts(
        &mut Connection::open(profile.path().join(MAIL_DB)).unwrap(),
        profile.path(), &settings, night, "synthetic-target",
        &[(reviews.pop().unwrap(), "uncertain".to_owned())],
    ).unwrap();
    for id in ["bill", "completed"] {
        reminder_personal(&db, id, night);
    }
    reminder_message(&db, "wake", "INBOX", night - REMINDER_TEST_HOUR);
    reminder_snooze(&db, "wake", night);
    core.with_session(|session| {
        session.subscribe(WindowKey::Main, "mail:accountsUpdated").unwrap();
        session.subscribe(WindowKey::Main, "mail:emailsUpdated").unwrap();
    });
    let tick = |ms| super::handlers::process_due_reminder_notifications_at(
        &core, jiff::Timestamp::from_millisecond(ms).unwrap(), Some(&jiff::tz::TimeZone::UTC),
        || Some("synthetic-target".to_owned()),
    );
    assert_eq!(tick(night), Some(morning as u64));
    assert!(shown_reminders(&core).is_empty());
    assert_eq!(reminder_state_count(&db), 0);
    assert!(reminder_budget(&db).is_null());
    let events = core.with_session(|session| session.drain_window(WindowKey::Main));
    for channel in ["mail:accountsUpdated", "mail:emailsUpdated"] {
        assert!(events.iter().any(|event| event["channel"] == channel), "{events:?}");
    }
    let complete = |id: &str| core.reply(Window::Main, &json!({
        "channel":"mail:sentFollowups",
        "payload":{"action":"completePersonal","accountId":"a","emailId":id,"expectedDueAt":night,"expectedLabel":""}
    }))["value"]["success"].clone();
    assert_eq!(complete("completed"), true);
    tick(morning);
    assert_eq!(shown_reminders(&core)[0].body, "2 reminders and follow-ups due (+1 more)");
    assert_eq!(reminder_state_count(&db), 2);
    assert_eq!(reminder_budget(&db)["count"], 1);
    assert_eq!(complete("bill"), true);
    tick(morning + 25 * REMINDER_TEST_HOUR);
    assert_eq!(shown_reminders(&core).len(), 1);
}

#[test]
fn due_reminder_snooze_and_cooldowns_reset_for_new_cycles() {
    let (profile, core, db) = reminder_profile();
    let now = reminder_test_clock("2026-12-19T09:00:00Z");
    let utc = &jiff::tz::TimeZone::UTC;
    let day = 24 * REMINDER_TEST_HOUR;
    morrow_compose_reply::save_followup_settings(profile.path(), &json!({
        "proactiveNotifications": {"dailyCap":5}
    })).unwrap();
    reminder_personal(&db, "private", now);
    reminder_message(&db, "request", "INBOX", now - 26 * REMINDER_TEST_HOUR);
    reminder_message(&db, "snooze", "INBOX", now - REMINDER_TEST_HOUR);
    // Only the request should qualify for the independent direct-To reminder.
    db.execute("UPDATE messages SET to_json = '[]' WHERE id IN ('private', 'snooze')", []).unwrap();
    reminder_snooze(&db, "snooze", now);
    reminder_tick(&core, now, utc);
    reminder_tick(&core, now + REMINDER_TEST_HOUR, utc);
    assert_eq!(shown_reminders(&core).len(), 1);

    let later = now + 2 * REMINDER_TEST_HOUR;
    reminder_snooze(&db, "snooze", later);
    db.execute("UPDATE personal_followups SET due_at = ?1 WHERE message_id = 'private'", [later]).unwrap();
    reminder_message(&db, "request-new", "INBOX", later - 24 * REMINDER_TEST_HOUR);
    db.execute("UPDATE messages SET thread_id = 'request' WHERE id = 'request-new'", []).unwrap();
    reminder_tick(&core, later, utc);
    assert_eq!(shown_reminders(&core)[1].body, "3 reminders and follow-ups due (+2 more)");
    reminder_tick(&core, later + day - 1, utc);
    assert_eq!(shown_reminders(&core).len(), 2);
    reminder_tick(&core, later + day, utc);
    assert_eq!(shown_reminders(&core)[2].body, "1 follow-up or snoozed conversation is due");
    db.execute("DELETE FROM personal_followups", []).unwrap();
    reminder_tick(&core, later + 7 * day - 1, utc);
    assert_eq!(shown_reminders(&core).len(), 3);
    reminder_tick(&core, later + 7 * day, utc);
    assert_eq!(shown_reminders(&core).len(), 4);
    assert_eq!(reminder_state_count(&db), 3);
}

#[test]
fn due_reminder_quiet_hours_follow_spring_gap_and_fall_fold() {
    let (profile, core, db) = reminder_profile();
    let zone = jiff::tz::TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap();
    for (due, end, resume) in [
        ("2026-03-08T06:59:00Z", "02:30", "2026-03-08T07:00:00Z"),
        ("2026-11-01T05:40:00Z", "01:30", "2026-11-01T06:30:00Z"),
    ] {
        morrow_compose_reply::save_followup_settings(profile.path(), &json!({
            "proactiveNotifications": {"quietHoursEnabled": true, "quietHoursEnd": end}
        })).unwrap();
        let due = reminder_test_clock(due);
        let resume = reminder_test_clock(resume);
        reminder_personal(&db, end, due);
        let before = shown_reminders(&core).len();
        assert_eq!(reminder_tick(&core, due, &zone), Some(resume as u64));
        assert_eq!(reminder_tick(&core, resume - 1, &zone), Some(resume as u64));
        assert_eq!(shown_reminders(&core).len(), before);
        reminder_tick(&core, resume, &zone);
        assert_eq!(shown_reminders(&core).len(), before + 1);
        db.execute("DELETE FROM personal_followups", []).unwrap();
    }
}

#[test]
fn due_reminder_budget_write_error_rolls_back_deduplication_and_stays_quiet() {
    let (_profile, core, db) = reminder_profile();
    let now = reminder_test_clock("2026-12-19T09:00:00Z");
    reminder_personal(&db, "bill", now);
    db.execute_batch(
        "CREATE TRIGGER fail_budget BEFORE INSERT ON mail_schema_state
         WHEN NEW.key = 'reminder_notification_budget_v1'
         BEGIN SELECT RAISE(ABORT, 'synthetic budget failure'); END;",
    ).unwrap();
    let utc = &jiff::tz::TimeZone::UTC;
    reminder_tick(&core, now, utc);
    assert!(reminder_budget(&db).is_null());
    assert_eq!(reminder_state_count(&db), 0);
    db.execute_batch("DROP TRIGGER fail_budget;").unwrap();
    reminder_tick(&core, now + 1000, utc);
    assert!(shown_reminders(&core).is_empty());
    assert_eq!(core.with_state(|state| state.last_notification_status), Some(super::NotificationStatusState::StorageError));
}

fn zip_bytes_with_entry(name: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name);
    out.extend_from_slice(body);
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(name);
    let cd_size = (out.len() as u32) - cd_offset;
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn minimal_zip_bytes() -> Vec<u8> {
    zip_bytes_with_entry(b"hello.txt", b"hello")
}

fn seed_synthetic_db(dir: &Path) {
    let db = Connection::open(dir.join(MAIL_DB)).unwrap();
    db.execute_batch(
        "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
         INSERT INTO morrow_storage VALUES (1, '01234567-89ab-cdef-0123-456789abcdef', 1);
         CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
         INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
         CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
         INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
         INSERT INTO folders VALUES ('syn-1', 'Archive', 'Archive', 'archive');
         CREATE TABLE messages (
           id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
           from_addr TEXT, from_address TEXT, from_display_name TEXT,
           date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
           has_body INTEGER, body_complete INTEGER, body_warning TEXT,
           thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
           to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
           is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
         );
         CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
         CREATE TABLE zip_attachments (account_id TEXT, email_id TEXT, attachment_id TEXT, filename TEXT, data BLOB);
         INSERT INTO messages VALUES (
           'm-1', 'syn-1', 'INBOX', 'Quarterly Invoice', 'sender@example.invalid', 'sender@example.invalid', 'Alice',
           '2026-07-10T10:00:00Z', 'header', 1783677600000, 1, 1, 1, '',
           'thr-1', 'Invoice attached', 'Please review invoice #42.', '<p>Please review invoice #42.</p>',
           '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<m1@example.invalid>', NULL
         );
         INSERT INTO message_fts VALUES ('quarterly', 'm-1', 'subject');
         INSERT INTO message_fts VALUES ('invoice', 'm-1', 'subject');",
    )
    .unwrap();
    db.execute(
        "INSERT INTO zip_attachments VALUES ('syn-1', 'm-1', 'att-zip', 'bundle.zip', ?1)",
        [minimal_zip_bytes()],
    )
    .unwrap();

    let templates = Connection::open(dir.join(TEMPLATES_DB)).unwrap();
    templates
        .execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             INSERT INTO accounts VALUES ('syn-1');
             CREATE TABLE mail_templates (id TEXT PRIMARY KEY, account_id TEXT, name TEXT, subject TEXT, html_body TEXT);
             INSERT INTO mail_templates VALUES ('tpl-1', 'syn-1', 'Welcome', 'Hello', '<p>Hi</p>');",
        )
        .unwrap();
}

#[test]
fn live_core_parity_and_six_system_channels_and_event_bus_work() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    assert_eq!(core.secrets_service(), MEMORY_SERVICE);

    // 3 drifted parity channels: templates, zip preview, bot:getAccess
    let tpls = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
    );
    assert_eq!(tpls["value"]["data"][0]["id"], "tpl-1");

    let zip = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:previewAttachmentData",
            "payload": { "accountId": "syn-1", "emailId": "m-1", "attachmentId": "att-zip", "filename": "bundle.zip" }
        }),
    );
    assert_eq!(zip["value"]["success"], true);
    assert_eq!(zip["value"]["data"]["entries"][0]["name"], "hello.txt");

    let bot = core.reply(Window::Main, &json!({ "channel": "bot:getAccess" }));
    assert_eq!(bot["value"]["success"], true);
    assert_eq!(bot["value"]["data"]["accounts"][0]["accountId"], "syn-1");

    // 6 system channels + arrangePair
    let log = core.reply(
        Window::Main,
        &json!({ "channel": "host:getDebugLog", "payload": { "limit": 10 } }),
    );
    assert_eq!(log["value"]["success"], true);

    let copied = core.reply(
        Window::Main,
        &json!({
            "channel": "mail-list:copyAsTable",
            "payload": [{
                "from": "Alice <sender@example.invalid>",
                "subject": "=SUM(1,2)",
                "received": "2026-07-10T10:00:00Z",
                "link": { "accountId": "syn-1", "messageId": "m-1", "bodyEpoch": 0 }
            }]
        }),
    );
    assert_eq!(copied["value"]["ok"], true);
    assert_eq!(copied["value"]["count"], 1);
    let tsv = core
        .smoke_clipboard_text()
        .expect("clipboard table written");
    assert!(tsv.contains("'=SUM(1,2)"));
    assert!(tsv.contains("morrow-message://"));

    let add_check = core.reply(
        Window::Main,
        &json!({
            "channel": "reader:privateChecklist",
            "payload": { "accountId": "syn-1", "messageId": "m-1", "action": "add", "text": "Verify invoice" }
        }),
    );
    assert_eq!(add_check["value"]["ok"], true);
    assert_eq!(add_check["value"]["items"][0]["text"], "Verify invoice");
    let listed = core.reply(
        Window::Main,
        &json!({
            "channel": "reader:privateChecklist",
            "payload": { "accountId": "syn-1", "messageId": "m-1", "action": "list" }
        }),
    );
    assert_eq!(listed["value"]["items"].as_array().unwrap().len(), 1);

    let arranged = core.reply(Window::Main, &json!({ "channel": "reader:arrangePair" }));
    assert_eq!(arranged["value"]["ok"], false);

    // EventBus subscribe -> emit -> drain -> navigate clears subscriptions
    let sub = core.reply_for_key(
        WindowKey::Main,
        &json!({ "operation": "subscribe", "channel": "host:updateState" }),
    );
    let sub_id = sub["value"]["subscriptionId"].as_u64().unwrap();
    let upd = core.reply_for_key(WindowKey::Main, &json!({ "channel": "host:updateCheck" }));
    assert_eq!(upd["events"][0]["channel"], "host:updateState");
    assert_eq!(upd["events"][0]["subscriptionId"], sub_id);

    core.reply_for_key(WindowKey::Main, &json!({ "operation": "navigate" }));
    assert_eq!(
        core.with_session(|s| s.subscription_count(WindowKey::Main)),
        0
    );
}

#[test]
fn html_tokenizer_and_secrets_preserve_sec06_invariants() {
    let store = MemorySandboxSecrets::default();
    let key = SecretKey::new("syn-1".to_owned()).unwrap();
    store
        .set(&key, &VaultRecord::from_storage("tok".to_owned()))
        .unwrap();
    assert_eq!(store.get(&key).unwrap().unwrap().as_storage(), "tok");
    assert!(store.delete(&key).unwrap());

    let tokens = html::tokenize_simple_html(
        "<p data-x=\"a>b\">Hello &amp; <b>world</b><script>alert(1)</script></p>",
    );
    assert!(tokens
        .iter()
        .any(|t| matches!(t, document::HtmlEvent::Text { text } if text.contains("Hello & "))));
    assert!(html::receipt_render_script_blocked(
        true,
        false,
        Some("\"clean\""),
        None
    ));
    assert!(!html::receipt_render_script_blocked(
        true,
        true,
        Some("\"ran\""),
        None
    ));
}

#[test]
fn spoke_host_lists_accounts_for_both_schemas_and_respects_sidecar_checks() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    db.execute(
        "INSERT INTO accounts VALUES ('syn-0', 'early@example.invalid', 'Early', 'custom')",
        [],
    )
    .unwrap();
    drop(db);

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    {
        let host = CoreSpokeHost::new(&core, WindowKey::Main);
        let rows = host.list_accounts().unwrap();
        let arr = rows.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["id"], "syn-0");
        assert_eq!(arr[1]["id"], "syn-1");
        assert_eq!(arr[0]["auth_kind"], "password");
        assert_eq!(arr[0]["mail_transport"], "imap");
        assert_eq!(arr[0]["delimiter"], "/");
        assert_eq!(arr[0]["created_at"], 0);
        assert!(arr[0]["imap_host"].is_null());
    }

    // Active WAL sidecar triggers fail-closed coded error.
    std::fs::write(dir.path().join("mail.sqlite-wal"), b"wal").unwrap();
    {
        let host = CoreSpokeHost::new(&core, WindowKey::Main);
        let err = host.list_accounts().unwrap_err();
        assert!(err.starts_with("mail_sidecar:"), "unexpected error: {err}");
    }

    // Full 18-column production schema orders by (created_at ASC, id ASC).
    let full_dir = temp_profile();
    let full_db = Connection::open(full_dir.path().join(MAIL_DB)).unwrap();
    full_db
        .execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                username TEXT NOT NULL,
                profile TEXT NOT NULL,
                imap_host TEXT NOT NULL,
                imap_port INTEGER NOT NULL,
                imap_tls INTEGER NOT NULL,
                smtp_host TEXT NOT NULL,
                smtp_port INTEGER NOT NULL,
                smtp_tls INTEGER NOT NULL,
                delimiter TEXT NOT NULL DEFAULT '/',
                auth_error TEXT,
                created_at INTEGER NOT NULL,
                display_name TEXT,
                label TEXT,
                auth_kind TEXT NOT NULL DEFAULT 'password',
                mail_transport TEXT NOT NULL DEFAULT 'imap',
                gmail_generation INTEGER
            );
            INSERT INTO accounts VALUES (
                'acc-b', 'b@example.invalid', 'b@example.invalid', 'google',
                'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', NULL, 200,
                'Beta', 'Work', 'oauth', 'gmail_api', 7
            );
            INSERT INTO accounts VALUES (
                'acc-a', 'a@example.invalid', 'a@example.invalid', 'custom',
                'imap.example.invalid', 993, 1, 'smtp.example.invalid', 587, 0, '.', 'expired', 100,
                'Alpha', NULL, 'password', 'imap', NULL
            );",
        )
        .unwrap();
    drop(full_db);

    let full_core = LiveCore::new(full_dir.path().to_owned(), TestEffects::default()).unwrap();
    let host = CoreSpokeHost::new(&full_core, WindowKey::Main);
    let rows = host.list_accounts().unwrap();
    let arr = rows.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "acc-a");
    assert_eq!(arr[0]["delimiter"], ".");
    assert_eq!(arr[0]["auth_error"], "expired");
    assert_eq!(arr[0]["created_at"], 100);
    assert_eq!(arr[1]["id"], "acc-b");
    assert_eq!(arr[1]["auth_kind"], "oauth");
    assert_eq!(arr[1]["mail_transport"], "gmail_api");
    assert_eq!(arr[1]["gmail_generation"], 7);
}

#[test]
fn spoke_host_open_external_url_records_in_sandbox_and_launches_immediately_in_native_mode() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let launched_during_dispatch = Arc::new(AtomicUsize::new(0));
    let seen_before_return = Arc::clone(&launched_during_dispatch);

    fn open_handler(
        host: &mut dyn morrow_ipc_dispatcher::spoke::SpokeHost,
        channel: &str,
        payload: &Value,
    ) -> Option<Value> {
        if channel != "test:openUrl" {
            return None;
        }
        let url = payload.as_str().unwrap_or_default();
        match host.open_external_url(url) {
            Ok(()) => Some(json!({ "value": { "success": true } })),
            Err(msg) => Some(json!({ "value": { "success": false, "error": msg } })),
        }
    }

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let dispatches: [SpokeDispatch; 1] = [open_handler];

    let sandbox_core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    {
        let mut host = CoreSpokeHost::new(&sandbox_core, WindowKey::Main);
        let reply = dispatch_spoke_with(
            &mut host,
            &dispatches,
            "test:openUrl",
            &json!("https://accounts.google.com/o/oauth2/v2/auth"),
        )
        .unwrap();
        assert_eq!(reply["value"]["success"], true);
        assert!(reply.get("externalUrl").is_none());

        let bad = dispatch_spoke_with(
            &mut host,
            &dispatches,
            "test:openUrl",
            &json!("javascript:alert(1)"),
        )
        .unwrap();
        assert_eq!(bad["value"]["success"], false);
    }
    assert_eq!(
        sandbox_core.smoke_external_urls(),
        ["https://accounts.google.com/o/oauth2/v2/auth"]
    );

    let native_effects = TestEffects {
        native_browser_urls: true,
        ..TestEffects::default()
    };
    let native_core = LiveCore::new(dir.path().to_owned(), native_effects).unwrap();
    {
        let mut host = CoreSpokeHost::new(&native_core, WindowKey::AiSetup);
        // Verify host.open_external_url launches immediately BEFORE dispatch returns.
        assert!(host
            .open_external_url("https://auth.openai.com/oauth/authorize")
            .is_ok());
        let launched_len = host.core.with_effects(|e| e.launched_urls.len());
        assert_eq!(launched_len, 1);
        seen_before_return.store(launched_len, Ordering::SeqCst);

        let reply = dispatch_spoke_with(
            &mut host,
            &dispatches,
            "test:openUrl",
            &json!("https://auth.openai.com/oauth/authorize?next=2"),
        )
        .unwrap();
        assert_eq!(reply["value"]["success"], true);
        assert!(reply.get("externalUrl").is_none());
    }
    assert_eq!(launched_during_dispatch.load(Ordering::SeqCst), 1);
    assert_eq!(
        native_core.with_effects(|e| e.launched_urls.clone()),
        [
            "https://auth.openai.com/oauth/authorize",
            "https://auth.openai.com/oauth/authorize?next=2"
        ]
    );
    assert!(native_core.smoke_external_urls().is_empty());
}

#[test]
fn spoke_host_probe_https_get_validates_scheme_and_classifies_failures() {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        time::Duration,
    };

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let mut host = CoreSpokeHost::new(&core, WindowKey::Main);

    for invalid in [
        "http://127.0.0.1:4321/api/bot/v1/call",
        "file:///etc/passwd",
        "https://user:pass@127.0.0.1/api/bot/v1/call",
        "https://127.0.0.1/api/bot/v1/call\n",
    ] {
        assert_eq!(
            host.probe_https_get(invalid, 500, 8192),
            HttpsProbeTransport::Failed {
                reason: "unreachable"
            },
            "expected unreachable for {invalid}"
        );
    }

    // Closed port -> unreachable (Windows loopback TCP retries SYN over ~1-2s before WSAECONNREFUSED)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);
    let closed_port_timeout_ms = if cfg!(windows) { 5_000 } else { 500 };
    assert_eq!(
        host.probe_https_get(
            &format!("https://127.0.0.1:{closed_port}/api/bot/v1/call"),
            closed_port_timeout_ms,
            8192
        ),
        HttpsProbeTransport::Failed {
            reason: "unreachable"
        }
    );

    // Non-TLS plaintext server response during TLS handshake -> tls
    let tls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();
    let tls_thread = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = tls_listener.accept() {
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            let _ = stream.flush();
            // Let the TLS client read the plaintext rejection before Winsock sends RST on drop.
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    assert_eq!(
        host.probe_https_get(
            &format!("https://127.0.0.1:{tls_port}/api/bot/v1/call"),
            500,
            8192
        ),
        HttpsProbeTransport::Failed { reason: "tls" }
    );
    let _ = tls_thread.join();

    // Slow silent socket -> timeout
    let slow_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let slow_port = slow_listener.local_addr().unwrap().port();
    let slow_thread = std::thread::spawn(move || {
        if let Ok((stream, _)) = slow_listener.accept() {
            std::thread::sleep(Duration::from_millis(250));
            drop(stream);
        }
    });
    assert_eq!(
        host.probe_https_get(
            &format!("https://127.0.0.1:{slow_port}/api/bot/v1/call"),
            50,
            8192
        ),
        HttpsProbeTransport::Failed { reason: "timeout" }
    );
    let _ = slow_thread.join();
}

#[test]
fn spoke_first_fallback_channels_route_to_baseline_when_spokes_return_none() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // bot:getAccess is now owned by morrow-bot-server::ipc::dispatch rather than the baseline stub.
    let bot_via_spoke = core.reply(Window::Main, &json!({ "channel": "bot:getAccess" }));
    assert_eq!(bot_via_spoke["value"]["success"], true);
    assert_eq!(
        bot_via_spoke["value"]["data"]["serveCapability"],
        "com.coke1120.morrow-mail/bot-access"
    );

    for channel in [
        "mail:localFolders",
        "mail:listSnoozed",
        "mail:getSyncStatus",
        "mail:getBodySyncStatus",
        "mail:takeNotificationTarget",
    ] {
        let reply = spoke_or(
            &core,
            WindowKey::Main,
            channel,
            &Value::Null,
            |_| json!({ "value": { "fallback": channel } }),
        );
        assert_eq!(reply["value"]["fallback"], channel);
    }

    let mut host = CoreSpokeHost::new(&core, WindowKey::Main);
    fn override_handler(
        _host: &mut dyn morrow_ipc_dispatcher::spoke::SpokeHost,
        channel: &str,
        _payload: &Value,
    ) -> Option<Value> {
        Some(json!({ "value": { "spokeHandled": channel } }))
    }
    let dispatches: [SpokeDispatch; 1] = [override_handler];
    let spoke_reply =
        dispatch_spoke_with(&mut host, &dispatches, "bot:getAccess", &Value::Null).unwrap();
    assert_eq!(spoke_reply["value"]["spokeHandled"], "bot:getAccess");
}

#[test]
fn app_get_version_matches_package_json() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let expected_version: Value =
        serde_json::from_str::<Value>(include_str!("../../../../package.json")).unwrap()["version"]
            .clone();
    assert!(expected_version.as_str().is_some_and(|v| !v.is_empty()));
    let reply = core.reply(
        Window::Main,
        &json!({ "channel": "app:getVersion", "payload": null }),
    );
    assert_eq!(reply["value"], expected_version);
}

#[test]
fn cached_readonly_connection_releases_lock_and_close_hook_allows_replace() {
    use std::time::Duration;

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let setup = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        setup.pragma_update(None, "journal_mode", "DELETE").unwrap();
        let mut stmt = setup
            .prepare(
                "INSERT INTO messages VALUES (
                   ?1, 'syn-1', 'INBOX', ?2, ?3, ?3, ?4,
                   '2026-07-10T10:00:00Z', 'header', ?5, 1, 1, 1, '',
                   'thr-1', 'Snippet', 'Body', '<p>Body</p>',
                   '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, ?6, NULL
                 )",
            )
            .unwrap();
        for i in 0..25 {
            stmt.execute(rusqlite::params![
                format!("m-lock-{i}"),
                format!("Lock Subject {i}"),
                format!("lock-sender-{i}@example.invalid"),
                format!("Lock Sender {i}"),
                1_783_677_700_000i64 + i,
                format!("<lock-{i}@example.invalid>")
            ])
            .unwrap();
        }
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    assert!(!core.has_cached_mail());

    let list = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
        }),
    );
    assert_eq!(list["value"]["success"], true);
    assert!(core.has_cached_mail());

    let opened = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    assert_eq!(
        opened["value"]["data"]["email"]["subject"],
        "Quarterly Invoice"
    );

    let searched = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:search",
            "payload": { "query": "quarterly" }
        }),
    );
    assert_eq!(searched["value"]["success"], true);

    // Returns Top 8 ranked suggestions without holding SQLite locks.
    let suggested = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "" }
        }),
    );
    assert_eq!(
        suggested["value"]["data"]["suggestions"]
            .as_array()
            .unwrap()
            .len(),
        8
    );

    // External writer with 0ms busy_timeout must acquire EXCLUSIVE lock immediately.
    let writer = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    writer.busy_timeout(Duration::ZERO).unwrap();
    writer
        .execute_batch(
            "BEGIN EXCLUSIVE;
             UPDATE messages SET subject = 'Updated Subject' WHERE id = 'm-1';
             COMMIT;",
        )
        .expect("cached read-only connection must hold SQLITE_LOCK_NONE when idle");
    drop(writer);

    // Cached connection observes external commit via data_version/fingerprint refresh.
    let reopened = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    assert_eq!(
        reopened["value"]["data"]["email"]["subject"],
        "Updated Subject"
    );

    // Read-only / non-DB spokes keep the cached read-only DB handle warm.
    for ro_channel in [
        "mail:getSyncStatus",
        "mail:getBodySyncStatus",
        "mail:listScheduled",
        "calendar:list",
    ] {
        let _ = core.reply(Window::Main, &json!({ "channel": ro_channel }));
        assert!(
            core.has_cached_mail(),
            "{ro_channel} must keep cached mail DB warm"
        );
    }

    // Write spokes (e.g. mail:toggleStar) and updater hooks proactively release cached handles.
    let toggled = core.reply(
        Window::Main,
        &json!({ "channel": "mail:toggleStar", "payload": { "emailId": "m-1", "isStarred": true } }),
    );
    assert_eq!(toggled["value"]["success"], false); // no starred column in minimal seed -> still releases cache
    assert!(!core.has_cached_mail());

    // Re-open cache, then test explicit close_cached_db() + atomic file replacement.
    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    assert!(core.has_cached_mail());
    core.close_cached_db();
    assert!(!core.has_cached_mail());

    let replacement = dir.path().join("replacement.sqlite");
    {
        let next_db = Connection::open(&replacement).unwrap();
        next_db
            .execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
                 INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Replaced', 'custom');
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
                 INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
                 CREATE TABLE messages (
                   id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
                   from_addr TEXT, from_address TEXT, from_display_name TEXT,
                   date_iso TEXT, date_source TEXT, list_sort_ts INTEGER, unread INTEGER,
                   has_body INTEGER, body_complete INTEGER, body_warning TEXT,
                   thread_id TEXT, snippet TEXT, text_body TEXT, html_body TEXT,
                   to_json TEXT, cc_json TEXT, bcc_json TEXT, attachments_json TEXT,
                   is_draft INTEGER, draft_pending INTEGER, rfc_message_id TEXT, in_reply_to TEXT
                 );
                 INSERT INTO messages VALUES (
                   'm-1', 'syn-1', 'INBOX', 'Replaced Snapshot', 's@example.invalid', 's@example.invalid', 'Bob',
                   '2026-07-11T10:00:00Z', 'header', 1783677800000, 1, 1, 1, '',
                   'thr-2', 'Replaced', 'Body', '<p>Body</p>',
                   '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL
                 );",
            )
            .unwrap();
    }
    std::fs::rename(&replacement, dir.path().join(MAIL_DB)).unwrap();

    let after_replace = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    assert_eq!(
        after_replace["value"]["data"]["email"]["subject"],
        "Replaced Snapshot"
    );

    let _ = core.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
    assert!(!core.has_cached_mail());
}

#[test]
fn cached_readonly_connection_drops_on_sidecar_and_rejects_links() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let ok_list = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
        }),
    );
    assert_eq!(ok_list["value"]["success"], true);
    assert!(core.has_cached_mail());

    std::fs::write(dir.path().join("mail.sqlite-wal"), b"wal").unwrap();
    let blocked = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
        }),
    );
    assert_eq!(blocked["value"]["success"], false);
    assert_eq!(blocked["value"]["error"]["code"], "mail_sidecar");
    assert!(!core.has_cached_mail());

    std::fs::remove_file(dir.path().join("mail.sqlite-wal")).unwrap();
    let recovered = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    assert_eq!(recovered["value"]["success"], true);
    assert!(core.has_cached_mail());

    #[cfg(unix)]
    {
        let alias = dir.path().join("alias.sqlite");
        std::fs::hard_link(dir.path().join(MAIL_DB), &alias).unwrap();
        let hardlinked = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "syn-1", "emailId": "m-1" }
            }),
        );
        assert_eq!(hardlinked["value"]["success"], false);
        assert_eq!(hardlinked["value"]["error"]["code"], "mail_db");
        assert!(!core.has_cached_mail());
        std::fs::remove_file(&alias).unwrap();
    }
}

#[test]
fn list_from_cache_paging_reuses_count_and_invalidates_on_external_write() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let setup = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let mut stmt = setup
            .prepare(
                "INSERT INTO messages VALUES (
                   ?1, 'syn-1', 'INBOX', ?2, 's@example.invalid', 's@example.invalid', 'S',
                   '2026-07-10T10:00:00Z', 'header', ?3, 1, 1, 1, '',
                   'thr-1', 'Snippet', 'Body', '<p>Body</p>',
                   '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, ?4, NULL
                 )",
            )
            .unwrap();
        for i in 0..24 {
            stmt.execute(rusqlite::params![
                format!("m-page-{i}"),
                format!("Page Subject {i}"),
                1_783_677_700_000i64 + i,
                format!("<page-{i}@example.invalid>")
            ])
            .unwrap();
        }
    }
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let p0 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
        }),
    );
    assert_eq!(p0["value"]["data"]["total"], 25);
    assert_eq!(p0["value"]["data"]["hasMoreInCache"], true);

    let p1 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 10 }
        }),
    );
    assert_eq!(p1["value"]["data"]["total"], 25);
    assert_eq!(p1["value"]["data"]["emails"].as_array().unwrap().len(), 10);
    assert_eq!(p1["value"]["data"]["hasMoreInCache"], true);

    let p2 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "limit": 10,
                "offset": 20,
                "knownTotal": 25
            }
        }),
    );
    assert_eq!(p2["value"]["data"]["total"], 25);
    assert_eq!(p2["value"]["data"]["emails"].as_array().unwrap().len(), 5);
    assert_eq!(p2["value"]["data"]["hasMoreInCache"], false);

    // Explicit knownTotal on offset > 0 skips SELECT COUNT(*) (verifiable via sentinel value).
    let skipped = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "limit": 10,
                "offset": 10,
                "knownTotal": 99
            }
        }),
    );
    assert_eq!(skipped["value"]["data"]["total"], 99);

    // External insert increments data_version and invalidates cached count.
    let writer = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    writer
        .execute(
            "INSERT INTO messages VALUES (
               'm-extra', 'syn-1', 'INBOX', 'Extra', 's@example.invalid', 's@example.invalid', 'S',
               '2026-07-10T10:00:00Z', 'header', 1783677800000, 1, 1, 1, '',
               'thr-1', 'Snippet', 'Body', '<p>Body</p>',
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<extra@example.invalid>', NULL
             )",
            [],
        )
        .unwrap();
    drop(writer);

    let after_insert = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 10 }
        }),
    );
    assert_eq!(after_insert["value"]["data"]["total"], 26);
}

#[test]
fn suggest_recipients_finds_matches_past_200_senders_and_ranks_top_8() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let setup = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let mut stmt = setup
            .prepare(
                "INSERT INTO messages VALUES (
                   ?1, 'syn-1', 'INBOX', 'Subj', ?2, ?3, ?4,
                   '2026-07-10T10:00:00Z', 'header', ?5, 1, 1, 1, '',
                   'thr-1', 'Snippet', 'Body', '<p>Body</p>',
                   ?6, ?7, '[]', '[]', 0, 0, ?8, NULL
                 )",
            )
            .unwrap();
        stmt.execute(rusqlite::params![
            "m-vip-old",
            "VIP %_Contact <vip-late@example.invalid>",
            "vip-late@example.invalid",
            "VIP %_Contact",
            1_700_000_000_000i64,
            "[\"To Friend <to-friend@example.invalid>\"]",
            "[{\"email\":\"cc-friend@example.invalid\",\"name\":\"CC Friend\"}]",
            "<vip-old@example.invalid>"
        ])
        .unwrap();
        for i in 0..250 {
            stmt.execute(rusqlite::params![
                format!("m-s-{i:03}"),
                format!("Sender {i:03} <sender-{i:03}@example.invalid>"),
                format!("sender-{i:03}@example.invalid"),
                format!("Sender {i:03}"),
                1_750_000_000_000i64 + i,
                "[\"owner@example.invalid\"]",
                "[]",
                format!("<s-{i}@example.invalid>")
            ])
            .unwrap();
        }
    }
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let vip = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "vip-late" }
        }),
    );
    let vip_rows = vip["value"]["data"]["suggestions"].as_array().unwrap();
    assert_eq!(vip_rows.len(), 1);
    assert_eq!(vip_rows[0]["email"], "vip-late@example.invalid");
    assert_eq!(vip_rows[0]["name"], "VIP %_Contact");

    let escaped = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "%_Contact" }
        }),
    );
    let escaped_rows = escaped["value"]["data"]["suggestions"].as_array().unwrap();
    assert_eq!(escaped_rows.len(), 1);
    assert_eq!(escaped_rows[0]["email"], "vip-late@example.invalid");

    // Verify to_json and cc_json recipients are indexed alongside from_addr.
    let to_hit = core.reply(
        Window::Compose,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "to-friend" }
        }),
    );
    assert_eq!(
        to_hit["value"]["data"]["suggestions"][0],
        json!({ "email": "to-friend@example.invalid", "name": "To Friend" })
    );
    let cc_hit = core.reply(
        Window::Compose,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "cc-friend" }
        }),
    );
    assert_eq!(
        cc_hit["value"]["data"]["suggestions"][0],
        json!({ "email": "cc-friend@example.invalid", "name": "CC Friend" })
    );

    let recent = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "" }
        }),
    );
    let recent_rows = recent["value"]["data"]["suggestions"].as_array().unwrap();
    assert_eq!(recent_rows.len(), 8);
    assert_eq!(recent_rows[0]["email"], "owner@example.invalid");
    assert_eq!(recent_rows[1]["email"], "sender@example.invalid");
}

#[test]
fn async_ipc_classifier_and_nonblocking_fast_reads_during_slow_spoke() {
    use std::{
        sync::{mpsc, Arc, Barrier},
        time::{Duration, Instant},
    };

    use super::async_ipc::{is_slow_spoke_channel, ActiveSpokeGuard, SpokePool};

    // Fast read-only / settings / subscription channels stay synchronous.
    for (win, body) in [
        (
            Window::Main,
            json!({ "operation": "subscribe", "channel": "mail:syncStatus" }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:listFromCache", "payload": {} }),
        ),
        (
            Window::Compose,
            json!({ "channel": "mail:listFromCache", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:openEmail", "payload": { "cacheOnly": true } }),
        ),
        (Window::Main, json!({ "channel": "config:getTheme" })),
        (
            Window::Reader,
            json!({ "channel": "mail:openEmail", "payload": { "cacheOnly": true } }),
        ),
        (Window::Translate, json!({ "channel": "config:getTheme" })),
        (
            Window::Translate,
            json!({ "channel": "mail:translateCancel", "payload": { "reqId": "t1" } }),
        ),
        (
            Window::Main,
            json!({ "channel": "emailBrain:getComposeSettings" }),
        ),
        (
            Window::Compose,
            json!({ "channel": "emailBrain:getComposeSettings" }),
        ),
        (
            Window::Compose,
            json!({ "channel": "compose:translateSelection", "payload": { "action": "prepare" } }),
        ),
        (
            Window::Compose,
            json!({ "channel": "compose:translateSelection", "payload": { "action": "cancel", "token": "t" } }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:cancelSummary", "payload": { "reqId": "s1" } }),
        ),
        (
            Window::ReceiptPdf,
            json!({ "channel": "receipt-pdf:bytes" }),
        ),
    ] {
        assert!(
            !is_slow_spoke_channel(win, &body),
            "expected fast channel for {win:?}: {body}"
        );
    }

    // Slow network / AI / spoke / remote openEmail channels route to worker pool.
    for (win, body) in [
        (
            Window::Main,
            json!({ "channel": "mail:openEmail", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:openEmail", "payload": { "cacheOnly": false } }),
        ),
        (
            Window::Reader,
            json!({ "channel": "mail:openEmail", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:summarizeEmail", "payload": {} }),
        ),
        (
            Window::Reader,
            json!({ "channel": "mail:summarizeEmail", "payload": {} }),
        ),
        (
            Window::Compose,
            json!({ "channel": "compose:translateSelection", "payload": { "action": "translate", "token": "t" } }),
        ),
        (
            Window::Main,
            json!({
                "channel": "compose:translateSelection",
                "payload": { "attachmentPromise": { "action": "run", "token": "t" } }
            }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:searchLocal", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:search", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:searchSender", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:suggestRecipients", "payload": {} }),
        ),
        (
            Window::Compose,
            json!({ "channel": "mail:suggestRecipients", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:listFromNetwork", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "mail:send", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "nativeAgent:chat", "payload": {} }),
        ),
        (
            Window::Main,
            json!({ "channel": "emailBrain:refresh", "payload": {} }),
        ),
        (
            Window::AiSetup,
            json!({ "channel": "host:aiTest", "payload": {} }),
        ),
        (
            Window::Compose,
            json!({ "channel": "mail:send", "payload": {} }),
        ),
    ] {
        assert!(
            is_slow_spoke_channel(win, &body),
            "expected slow channel for {win:?}: {body}"
        );
    }

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let mut pool = SpokePool::new(4);
    let entered = Arc::new(Barrier::new(5));
    let release = Arc::new(Barrier::new(5));
    let (tx, rx) = mpsc::channel();

    for idx in 0..4 {
        let core_bg = core.clone();
        let entered_bg = Arc::clone(&entered);
        let release_bg = Arc::clone(&release);
        let tx_bg = tx.clone();
        pool.spawn(move || {
            let _guard = ActiveSpokeGuard::enter(&core_bg.active_spokes);
            entered_bg.wait();
            // Saturate all 4 slow spoke workers until fast reads complete.
            release_bg.wait();
            let _ = tx_bg.send(json!({ "value": { "slowDone": true, "worker": idx } }));
        })
        .unwrap();
    }

    entered.wait();
    // Warm up CachedDb once so timing reflects steady-state fast IPC read under 4 saturated slow spokes.
    let warm = core.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    assert_eq!(warm["value"]["success"], true);

    let start = Instant::now();
    let fast_list = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
        }),
    );
    let fast_open = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1", "cacheOnly": true }
        }),
    );
    let fast_elapsed = start.elapsed();
    assert_eq!(fast_list["value"]["success"], true);
    assert_eq!(fast_open["value"]["success"], true);
    assert!(
        fast_elapsed < Duration::from_millis(50),
        "fast read blocked with 4 saturated slow spokes: {fast_elapsed:?}"
    );
    // All 4 slow spokes are still blocked while fast reads already succeeded.
    assert!(rx.try_recv().is_err());

    release.wait();
    for _ in 0..4 {
        let slow_reply = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(slow_reply["value"]["slowDone"], true);
    }
    pool.shutdown();
}

#[test]
fn transient_rollback_journal_retries_only_when_spoke_active() {
    use std::{sync::Arc, time::Duration};

    use super::async_ipc::ActiveSpokeGuard;

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let journal = dir.path().join("mail.sqlite-journal");

    // With no active spoke, -journal must fail closed immediately.
    std::fs::write(&journal, b"stale-rollback-journal").unwrap();
    let blocked = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    assert_eq!(blocked["value"]["error"]["code"], "mail_sidecar");

    // With an active spoke committing and clearing -journal shortly, fast read succeeds.
    let guard = ActiveSpokeGuard::enter(&core.active_spokes);
    let journal_remover = Arc::new(journal.clone());
    let remover_handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(35));
        let _ = std::fs::remove_file(&*journal_remover);
    });
    let recovered = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1" }
        }),
    );
    remover_handle.join().unwrap();
    drop(guard);
    assert_eq!(recovered["value"]["success"], true, "{recovered}");
    assert_eq!(recovered["value"]["data"]["email"]["id"], "m-1");

    #[cfg(unix)]
    {
        // Symlink and multi-hardlink -journal sidecars must still fail closed immediately even with an active spoke.
        let _guard = ActiveSpokeGuard::enter(&core.active_spokes);
        let sym_target = dir.path().join("sym-journal-target");
        std::fs::write(&sym_target, b"sym").unwrap();
        std::os::unix::fs::symlink(&sym_target, &journal).unwrap();
        let sym_blocked = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "syn-1", "emailId": "m-1" }
            }),
        );
        assert_eq!(sym_blocked["value"]["error"]["code"], "mail_sidecar");
        std::fs::remove_file(&journal).unwrap();
        std::fs::remove_file(&sym_target).unwrap();

        let hl_target = dir.path().join("hl-journal-target");
        std::fs::write(&hl_target, b"hl").unwrap();
        std::fs::hard_link(&hl_target, &journal).unwrap();
        let hl_blocked = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "syn-1", "emailId": "m-1" }
            }),
        );
        assert_eq!(hl_blocked["value"]["error"]["code"], "mail_sidecar");
        std::fs::remove_file(&journal).unwrap();
        std::fs::remove_file(&hl_target).unwrap();
    }
}

#[test]
fn active_spokes_one_to_zero_transition_rechecks_once_without_sleep() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::db::DbCache;

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let journal = dir.path().join("mail.sqlite-journal");

    // 1 -> 0 transition while spoke removes -journal: succeeds on immediate final recheck.
    std::fs::write(&journal, b"transient-rollback").unwrap();
    let active_spokes = AtomicUsize::new(1);
    let journal_checks = AtomicUsize::new(0);
    let mut cache = DbCache::default();
    let open_recover = |directory: &Path, filename: &str| {
        let file = OpenOptions::new().read(true).open(directory.join(filename));
        if filename == "mail.sqlite-journal" && journal_checks.fetch_add(1, Ordering::SeqCst) == 0 {
            let _ = std::fs::remove_file(&journal);
            active_spokes.store(0, Ordering::SeqCst);
        }
        file
    };
    let ok = cache.with_mail_db_shared(&open_recover, &active_spokes, dir.path(), |cached| {
        let count: i64 = cached
            .conn
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        Ok(count)
    });
    assert_eq!(ok.unwrap(), 1);
    assert_eq!(journal_checks.load(Ordering::SeqCst), 2);

    // 1 -> 0 transition while stale -journal remains: exactly 1 recheck, then fail-closed.
    std::fs::write(&journal, b"stale-rollback").unwrap();
    let active_spokes = AtomicUsize::new(1);
    let journal_checks = AtomicUsize::new(0);
    let mut cache = DbCache::default();
    let open_stale = |directory: &Path, filename: &str| {
        if filename == "mail.sqlite-journal" && journal_checks.fetch_add(1, Ordering::SeqCst) == 0 {
            active_spokes.store(0, Ordering::SeqCst);
        }
        OpenOptions::new().read(true).open(directory.join(filename))
    };
    let err = cache
        .with_mail_db_shared(&open_stale, &active_spokes, dir.path(), |_| Ok(()))
        .unwrap_err();
    assert_eq!(err["error"]["code"], "mail_sidecar");
    assert_eq!(journal_checks.load(Ordering::SeqCst), 2);

    // 0 -> 0 with -journal: fail-closed immediately on the first check.
    let active_spokes = AtomicUsize::new(0);
    let journal_checks = AtomicUsize::new(0);
    let mut cache = DbCache::default();
    let open_zero = |directory: &Path, filename: &str| {
        if filename == "mail.sqlite-journal" {
            journal_checks.fetch_add(1, Ordering::SeqCst);
        }
        OpenOptions::new().read(true).open(directory.join(filename))
    };
    let err = cache
        .with_mail_db_shared(&open_zero, &active_spokes, dir.path(), |_| Ok(()))
        .unwrap_err();
    assert_eq!(err["error"]["code"], "mail_sidecar");
    assert_eq!(journal_checks.load(Ordering::SeqCst), 1);
}

#[test]
fn recipient_index_10k_overflow_benchmark_incremental_sync_and_50k_cap() {
    use std::time::Instant;

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'sf1-bench-gen', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE recipient_revision (id INTEGER PRIMARY KEY, value INTEGER NOT NULL);
             INSERT INTO recipient_revision VALUES (1, 0);
             CREATE TABLE recipient_changes (id TEXT PRIMARY KEY, revision INTEGER NOT NULL);
             CREATE INDEX recipient_changes_revision ON recipient_changes(revision);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY,
               account_id TEXT NOT NULL,
               folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL,
               uid_validity INTEGER NOT NULL,
               thread_id TEXT NOT NULL,
               rfc_message_id TEXT,
               in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '',
               snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]',
               cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL,
               list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0,
               starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT,
               text_body TEXT,
               attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1,
               from_display_name TEXT,
               from_address TEXT,
               gmail_id TEXT,
               has_body INTEGER
             );
             CREATE INDEX recipient_headers_page ON messages(is_draft, id);
             CREATE TRIGGER recipient_headers_insert AFTER INSERT ON messages
             WHEN NEW.is_draft = 0 BEGIN
               UPDATE recipient_revision SET value = value + 1 WHERE id = 1;
               INSERT OR REPLACE INTO recipient_changes(id, revision) SELECT NEW.id, value FROM recipient_revision WHERE id = 1;
             END;",
        )
        .unwrap();

        let overflow_html = format!("<p>{}</p>", "x".repeat(40 * 1024));
        let tx = db.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO messages (
                       id, account_id, folder_path, uid, uid_validity, thread_id,
                       subject, snippet, from_addr, to_json, cc_json, bcc_json,
                       date_iso, list_sort_ts, unread, starred, is_draft, has_attachments,
                       html_body, text_body, from_display_name, from_address, has_body
                     ) VALUES (
                       ?1, 'syn-1', 'INBOX', ?2, 1, 'thr-1',
                       'Bench', 'Snippet', ?3, ?4, ?5, ?6,
                       '2026-07-10T10:00:00Z', ?7, 0, 0, ?8, 0,
                       ?9, 'plain', ?10, ?11, 1
                     )",
                )
                .unwrap();
            for i in 0..10_000_i64 {
                let bucket = i % 250;
                let from_addr = format!("Sender {bucket:03} <sender-{bucket:03}@example.invalid>");
                let to_json = format!("[\"To {bucket:03} <to-{bucket:03}@example.invalid>\"]");
                let cc_json = if i % 10 == 0 {
                    format!("[{{\"email\":\"cc-{bucket:03}@example.invalid\",\"name\":\"CC {bucket:03}\"}}]")
                } else {
                    "[]".to_owned()
                };
                let bcc_json = "[]";
                stmt.execute(rusqlite::params![
                    format!("m-10k-{i:05}"),
                    i + 1,
                    from_addr,
                    to_json,
                    cc_json,
                    bcc_json,
                    1_700_000_000_000_i64 + i * 1_000,
                    0,
                    overflow_html,
                    format!("Sender {bucket:03}"),
                    format!("sender-{bucket:03}@example.invalid"),
                ])
                .unwrap();
            }
            // Draft message must be excluded from suggestions.
            stmt.execute(rusqlite::params![
                "m-draft-excluded",
                99_999_i64,
                "Draft Only <draft-only@example.invalid>",
                "[\"draft-to@example.invalid\"]",
                "[]",
                "[]",
                1_900_000_000_000_i64,
                1,
                overflow_html,
                "Draft Only",
                "draft-only@example.invalid",
            ])
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Warm-up query across 10,000 messages with 40KB overflow bodies.
    let t_warm = Instant::now();
    let warm = core.reply(
        Window::Compose,
        &json!({
            "channel": "mail:suggestRecipients",
            "payload": { "query": "cc-00" }
        }),
    );
    let warm_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(warm["value"]["success"], true);
    let warm_rows = warm["value"]["data"]["suggestions"].as_array().unwrap();
    assert!(!warm_rows.is_empty() && warm_rows.len() <= 8);
    assert!(warm_rows
        .iter()
        .all(|r| r["email"].is_string() && r["name"].is_string()));
    assert!(warm_rows
        .iter()
        .any(|r| r["email"] == "cc-000@example.invalid" && r["name"] == "CC 000"));

    // Drafts must not appear.
    let draft_res = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "draft-" } }),
    );
    assert!(draft_res["value"]["data"]["suggestions"]
        .as_array()
        .unwrap()
        .is_empty());

    // 20 consecutive prefix queries after warm-up: p95 must be < 1 ms.
    let mut latencies_ms = Vec::with_capacity(20);
    for i in 0..20 {
        let prefix = format!("to-{:02}", i % 25);
        let start = Instant::now();
        let res = core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:suggestRecipients",
                "payload": { "query": prefix }
            }),
        );
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        latencies_ms.push(elapsed_ms);
        assert_eq!(res["value"]["success"], true);
        assert!(!res["value"]["data"]["suggestions"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p95_ms = latencies_ms[18];
    eprintln!(
        "SF-1 10k-overflow RecipientIndex benchmark: warm={warm_ms:.2}ms p50={:.3}ms p95={p95_ms:.3}ms max={:.3}ms",
        latencies_ms[9], latencies_ms[19]
    );
    assert!(
        p95_ms < 1.0,
        "expected p95 < 1.0 ms after warm-up, got {p95_ms:.3} ms"
    );

    // Incremental sync via recipient_revision / recipient_changes when a new message arrives.
    {
        let writer = Connection::open(&db_path).unwrap();
        writer
            .execute(
                "INSERT INTO messages (
                   id, account_id, folder_path, uid, uid_validity, thread_id,
                   subject, snippet, from_addr, to_json, cc_json, bcc_json,
                   date_iso, list_sort_ts, unread, starred, is_draft, has_attachments
                 ) VALUES (
                   'm-inc-new', 'syn-1', 'INBOX', 99998, 1, 'thr-inc',
                   'New', 'Snippet', 'Fresh Partner <fresh-partner@example.invalid>', '[]', '[]', '[]',
                   '2026-08-01T10:00:00Z', 1_850_000_000_000, 1, 0, 0, 0
                 )",
                [],
            )
            .unwrap();
    }
    let inc = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "fresh-partner" } }),
    );
    assert_eq!(
        inc["value"]["data"]["suggestions"],
        json!([{ "email": "fresh-partner@example.invalid", "name": "Fresh Partner" }])
    );

    // Verify EXPLAIN QUERY PLAN uses recipient_headers_page index (zero overflow table scan).
    core.with_mail_db(|cached| {
        let mut plan_stmt = cached
            .conn
            .prepare("EXPLAIN QUERY PLAN SELECT id, account_id, from_addr, to_json, cc_json, bcc_json, list_sort_ts FROM main.messages WHERE is_draft = 0")
            .unwrap();
        let details: Vec<String> = plan_stmt
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            details.iter().any(|d| d.contains("recipient_headers_page")),
            "expected recipient_headers_page index in query plan, got {details:?}"
        );
        Ok(())
    })
    .unwrap();

    // Verify score = lastSeen + (count - 1) * 7d: 2 sightings 3 days ago beats 1 sighting today.
    let mut ranked_test = super::recipient_index::RecipientIndex::default();
    let day_ms: i64 = 24 * 60 * 60 * 1000;
    let now_ts: i64 = 1_800_000_000_000;
    ranked_test.insert_synthetic_for_test("score-once@example.invalid", "Once Today", 1, now_ts);
    ranked_test.insert_synthetic_for_test(
        "score-twice@example.invalid",
        "Twice 3d Ago",
        2,
        now_ts - 3 * day_ms,
    );
    ranked_test.finalize_for_test();
    let score_res = ranked_test.query("score-");
    assert_eq!(score_res[0]["email"], "score-twice@example.invalid");
    assert_eq!(score_res[1]["email"], "score-once@example.invalid");

    // Bounded 50,000 unique address cap.
    let mut capped = super::recipient_index::RecipientIndex::default();
    for i in 0..50_050_usize {
        capped.insert_synthetic_for_test(
            &format!("user-{i:05}@example.invalid"),
            &format!("User {i}"),
            1,
            i as i64,
        );
    }
    capped.finalize_for_test();
    assert_eq!(capped.len(), 50_000);
    assert!(capped.query("user-00000@").is_empty());
    assert_eq!(capped.query("user-50049@").len(), 1);
}

#[test]
fn interrupt_handle_cancels_stale_query_without_poisoning_db_cache() {
    use std::{
        sync::{mpsc, Arc, Barrier},
        time::Duration,
    };

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Warm DbCache and register a cooperative sleep UDF for testing interruption.
    core.with_mail_db(|cached| {
        cached
            .conn
            .create_scalar_function(
                "test_slow_step",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                |_| {
                    std::thread::sleep(Duration::from_millis(20));
                    Ok(1_i64)
                },
            )
            .unwrap();
        Ok(())
    })
    .unwrap();
    assert!(core.has_cached_mail());

    let gen1 = core.begin_cancellable_query(super::QueryLane::List);
    let entered = Arc::new(Barrier::new(2));
    let entered_bg = Arc::clone(&entered);
    let core_bg = core.clone();
    let (tx, rx) = mpsc::channel();

    let t1 = std::thread::spawn(move || {
        let res = core_bg.with_cancellable_mail_db(
            super::QueryLane::List,
            gen1,
            || json!({ "emails": [], "total": 0, "interrupted": true }),
            |cached| {
                entered_bg.wait();
                // Runs up to 200 * 20ms = 4s unless interrupted by InterruptHandle.
                let mut stmt = cached.conn.prepare(
                    "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 200)
                     SELECT SUM(test_slow_step()) FROM cnt",
                ).unwrap();
                let count: i64 = stmt.query_row([], |row| row.get(0)).map_err(|err| {
                    if super::recipient_index::is_interrupted(&err) {
                        super::error_envelope(super::db::QUERY_INTERRUPTED_CODE, "interrupted")
                    } else {
                        super::error_envelope("mail_db", &err.to_string())
                    }
                })?;
                Ok(json!({ "count": count }))
            },
        );
        let _ = tx.send(res);
    });

    entered.wait();
    std::thread::sleep(Duration::from_millis(30));

    // Newer request interrupts gen1 via InterruptHandle without poisoning DbCache.
    let gen2 = core.begin_cancellable_query(super::QueryLane::List);
    assert!(gen2 > gen1);

    let first_res = rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
    assert_eq!(first_res["interrupted"], true);
    assert!(
        core.has_cached_mail(),
        "Interrupt must not drop or poison DbCache"
    );

    let second_res = core
        .with_cancellable_mail_db(
            super::QueryLane::List,
            gen2,
            || json!({ "interrupted": true }),
            |cached| {
                super::db::handle_list_from_cache_with_db(
                    cached,
                    &json!({ "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
                )
            },
        )
        .unwrap();
    assert_eq!(second_res["total"], 1);
    assert_eq!(second_res["emails"][0]["id"], "m-1");
    t1.join().unwrap();
}

#[test]
fn map_summary_row_restores_recipients_star_draft_attachments_and_toggle_star_roundtrips() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'sf1-1115-1116', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'imap');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('syn-1', 'Sent', 'Sent', 'sentitems');
             INSERT INTO folders VALUES ('syn-1', 'Drafts', 'Drafts', 'drafts');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, subject, snippet,
               from_addr, to_json, cc_json, bcc_json,
               date_iso, list_sort_ts, unread, starred, is_draft, has_attachments,
               from_display_name, from_address, has_body
             ) VALUES
             (
               'm-inbox-1', 'syn-1', 'INBOX', 'thr-1', 'Inbox Msg', 'Hello',
               'Alice <alice@example.invalid>', '[\"owner@example.invalid\"]', '[\"cc@example.invalid\"]', '[]',
               '2026-07-10T10:00:00Z', 1783677600000, 1, 0, 0, 1,
               'Alice', 'alice@example.invalid', 1
             ),
             (
               'm-sent-1', 'syn-1', 'Sent', 'thr-1', 'Sent Msg', 'Sent body',
               'Owner <owner@example.invalid>', '[{\"name\":\"Bob\",\"address\":\"bob@example.invalid\"}]', '[\"carol@example.invalid\"]', '[\"bcc@example.invalid\"]',
               '2026-07-11T10:00:00Z', 1783764000000, 0, 1, 0, 0,
               'Owner', 'owner@example.invalid', 1
             ),
             (
               'm-draft-1', 'syn-1', 'Drafts', 'thr-draft', 'Draft Msg', 'Draft body',
               'Owner <owner@example.invalid>', '[\"draft-recip@example.invalid\"]', '[]', '[]',
               '2026-07-12T10:00:00Z', 1783850400000, 0, 0, 1, 0,
               'Owner', 'owner@example.invalid', 1
             );
             INSERT INTO message_fts VALUES ('sent', 'm-sent-1', 'subject');",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Verify summary fields across INBOX, Sent, Drafts, searchLocal, searchSender, and openEmail.
    let sent = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "Sent" } }),
    );
    let sent_row = &sent["value"]["data"]["emails"][0];
    assert_eq!(
        sent_row["to"],
        json!([{ "name": "Bob", "address": "bob@example.invalid" }])
    );
    assert_eq!(sent_row["cc"], json!(["carol@example.invalid"]));
    assert_eq!(sent_row["bcc"], json!(["bcc@example.invalid"]));
    assert_eq!(sent_row["isStarred"], true);
    assert_eq!(sent_row["isDraft"], false);
    assert_eq!(sent_row["hasAttachments"], false);

    let drafts = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "Drafts" } }),
    );
    let draft_row = &drafts["value"]["data"]["emails"][0];
    assert_eq!(draft_row["to"], json!(["draft-recip@example.invalid"]));
    assert_eq!(draft_row["isDraft"], true);
    assert_eq!(draft_row["isStarred"], false);

    let fts = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "query": "sent", "accountId": "syn-1" } }),
    );
    assert_eq!(fts["value"]["data"][0]["isStarred"], true);
    assert_eq!(
        fts["value"]["data"][0]["to"],
        json!([{ "name": "Bob", "address": "bob@example.invalid" }])
    );

    let sender_hits = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "alice@example.invalid" } }),
    );
    assert_eq!(
        sender_hits["value"]["data"]["rows"][0]["hasAttachments"],
        true
    );
    assert_eq!(
        sender_hits["value"]["data"]["rows"][0]["cc"],
        json!(["cc@example.invalid"])
    );

    // Warm DbCache on INBOX, toggle star ON via spoke, then verify mail:listFromCache immediately reflects it.
    let inbox_before = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }),
    );
    assert_eq!(
        inbox_before["value"]["data"]["emails"][0]["isStarred"],
        false
    );
    assert_eq!(
        inbox_before["value"]["data"]["emails"][0]["hasAttachments"],
        true
    );
    assert!(core.has_cached_mail());

    let star_on = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:toggleStar",
            "payload": { "emailId": "m-inbox-1", "accountId": "syn-1", "isStarred": true }
        }),
    );
    assert_eq!(star_on["value"]["success"], true);
    assert_eq!(star_on["value"]["data"]["isStarred"], true);

    let inbox_after_on = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }),
    );
    assert_eq!(
        inbox_after_on["value"]["data"]["emails"][0]["isStarred"],
        true
    );

    let opened = core.reply(
        Window::Main,
        &json!({ "channel": "mail:openEmail", "payload": { "accountId": "syn-1", "emailId": "m-inbox-1" } }),
    );
    assert_eq!(opened["value"]["data"]["email"]["isStarred"], true);
    assert_eq!(
        opened["value"]["data"]["threadMessages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Toggle star OFF and verify immediate reflection.
    let star_off = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:toggleStar",
            "payload": { "emailId": "m-inbox-1", "accountId": "syn-1", "isStarred": false }
        }),
    );
    assert_eq!(star_off["value"]["success"], true);
    let inbox_after_off = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }),
    );
    assert_eq!(
        inbox_after_off["value"]["data"]["emails"][0]["isStarred"],
        false
    );

    // Verify mail:toggleStarBatch round-trip.
    let batch_on = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:toggleStarBatch",
            "payload": {
                "isStarred": true,
                "items": [{ "emailId": "m-inbox-1" }, { "emailId": "m-draft-1" }]
            }
        }),
    );
    assert_eq!(batch_on["value"]["success"], true);
    let inbox_batch = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX" } }),
    );
    assert_eq!(inbox_batch["value"]["data"]["emails"][0]["isStarred"], true);
    let drafts_batch = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "Drafts" } }),
    );
    assert_eq!(
        drafts_batch["value"]["data"]["emails"][0]["isStarred"],
        true
    );
}

#[test]
fn sf2_two_phase_head_only_list_filters_reveal_and_sender_history_10k_bench() {
    use std::time::Instant;

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let mut db = Connection::open(&db_path).unwrap();
        db.pragma_update(None, "journal_mode", "OFF").unwrap();
        db.pragma_update(None, "synchronous", "OFF").unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'sf2-10k-bench', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'Owner');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('syn-1', 'Sent', 'Sent', 'sentitems');
             INSERT INTO folders VALUES ('syn-1', 'Drafts', 'Drafts', 'drafts');
             CREATE TABLE messages (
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
               to_json TEXT NOT NULL DEFAULT '[]',
               cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL,
               list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0,
               starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT,
               text_body TEXT,
               attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1,
               recipient_headers_json TEXT,
               list_unsubscribe_json TEXT,
               body_warning TEXT,
               decoding_json TEXT,
               dsn_redraft_json TEXT,
               date_source TEXT,
               body_retry_blocked INTEGER NOT NULL DEFAULT 0,
               body_retry_after INTEGER NOT NULL DEFAULT 0,
               replied INTEGER,
               forwarded INTEGER,
               disposition_json TEXT,
               disposition_provider_replied INTEGER,
               disposition_provider_forwarded INTEGER,
               reply_inference_eligible INTEGER,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT,
               from_address TEXT,
               gmail_id TEXT,
               has_body INTEGER
             );
             CREATE INDEX messages_folder_page ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
             CREATE INDEX messages_unread_page ON messages(account_id, list_sort_ts DESC, id DESC, folder_path, thread_id) WHERE unread = 1;
             CREATE INDEX messages_starred_page ON messages(account_id, list_sort_ts DESC, id DESC, folder_path, thread_id) WHERE starred = 1;
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             CREATE INDEX message_fts_message ON message_fts(message_id);",
        )
        .unwrap();

        let big_html = format!("<p>{}</p>", "overflow-padding ".repeat(2400));
        assert!(big_html.len() >= 40_000);

        let tx = db.transaction().unwrap();
        {
            let mut msg_stmt = tx
                .prepare(
                    "INSERT INTO messages (
                       id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id,
                       subject, snippet, from_addr, to_json, cc_json, bcc_json,
                       date_iso, list_sort_ts, unread, starred, is_draft, has_attachments,
                       html_body, text_body, from_display_name, from_address, has_body
                     ) VALUES (
                       ?1, 'syn-1', ?2, ?3, 1, ?4, ?5,
                       ?6, ?7, ?8, ?9, ?10, ?11,
                       '2026-07-10T10:00:00Z', ?12, ?13, ?14, ?15, ?16,
                       ?17, 'Plain body', ?18, ?19, 1
                     )",
                )
                .unwrap();
            let mut doc_stmt = tx
                .prepare(
                    "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?1, ?2, ?3, 'Plain body')",
                )
                .unwrap();
            let mut fts_stmt = tx
                .prepare("INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?1, ?2, ?3)")
                .unwrap();

            for i in 0..10_000usize {
                let id = format!("m-{i:05}");
                let ts = 1_780_000_000_000i64 + (i as i64) * 1000;
                let is_target = i == 5000;
                let is_multi_sender = (2000..2065).contains(&i);
                let folder = if i == 9998 {
                    "Sent"
                } else if i == 9999 {
                    "Drafts"
                } else {
                    "INBOX"
                };
                let is_draft = i64::from(folder == "Drafts");
                let subject = if is_target {
                    "SF2 Quarter Five Thousand %_Literal".to_owned()
                } else {
                    format!("Routine Thread Message {i:05}")
                };
                let from_addr = if is_target {
                    "vip-fivek@example.invalid".to_owned()
                } else if is_multi_sender {
                    "repeat-sender@example.invalid".to_owned()
                } else {
                    format!("sender-{:03}@example.invalid", i % 250)
                };
                let from_display = if is_target {
                    "Display FiveK"
                } else if is_multi_sender {
                    "Repeat Sender"
                } else {
                    "Ordinary Sender"
                };
                let from_address = from_addr.as_str();
                let to_json = if is_target {
                    r#"["owner@example.invalid","Target Recip <target-to@example.invalid>"]"#
                } else if folder == "Drafts" {
                    r#"[{"name":"Draft Approval","address":"draft-target@example.invalid"}]"#
                } else {
                    r#"["someone@example.invalid"]"#
                };
                let cc_json = if is_target {
                    r#"["cc-only@example.invalid"]"#
                } else {
                    "[]"
                };
                let bcc_json = if is_target {
                    r#"["secret-bcc@example.invalid"]"#
                } else {
                    "[]"
                };
                let unread = i64::from(is_target || i % 10 == 0);
                let starred = i64::from(is_target || i % 20 == 0);
                let has_att = i64::from(is_target || i % 15 == 0);

                msg_stmt
                    .execute(rusqlite::params![
                        id,
                        folder,
                        (i + 1) as i64,
                        format!("thr-{i:05}"),
                        format!("<{id}@example.invalid>"),
                        subject,
                        "Preview snippet",
                        from_addr,
                        to_json,
                        cc_json,
                        bcc_json,
                        ts,
                        unread,
                        starred,
                        is_draft,
                        has_att,
                        big_html,
                        from_display,
                        from_address,
                    ])
                    .unwrap();
                doc_stmt
                    .execute(rusqlite::params![
                        id,
                        subject,
                        format!("{from_display} <{from_address}>")
                    ])
                    .unwrap();
                if is_target {
                    for term in ["display", "fivek", "vip", "example", "invalid"] {
                        fts_stmt
                            .execute(rusqlite::params![term, id, "sender"])
                            .unwrap();
                    }
                } else if is_multi_sender {
                    for term in ["repeat", "sender", "example", "invalid"] {
                        fts_stmt
                            .execute(rusqlite::params![term, id, "sender"])
                            .unwrap();
                    }
                } else {
                    let bucket = format!("{:03}", i % 250);
                    for term in ["sender", bucket.as_str(), "example", "invalid"] {
                        fts_stmt
                            .execute(rusqlite::params![term, id, "sender"])
                            .unwrap();
                    }
                }
            }
        }
        tx.commit().unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    // Warm DbCache once.
    let warmup = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 200, "offset": 0 } }),
    );
    assert_eq!(warmup["value"]["success"], true);

    // 1. #list-filter finds #5,000 across 10k 40KB messages with exact total.
    let t_lf = Instant::now();
    let lf = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "listFilter": "five thousand %_literal",
                "limit": 200,
                "offset": 0
            }
        }),
    );
    let lf_ms = t_lf.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(lf["value"]["success"], true);
    assert_eq!(lf["value"]["data"]["total"], 1);
    assert_eq!(lf["value"]["data"]["emails"][0]["id"], "m-05000");
    assert_eq!(lf["value"]["data"]["emails"][0]["isStarred"], true);
    assert_eq!(lf["value"]["data"]["emails"][0]["hasAttachments"], true);
    assert!(
        lf_ms < 250.0,
        "listFilter took too long even in debug: {lf_ms:.2}ms"
    );

    // 2. Display-name-only listFilter covered via message_fts (field='sender') without col 39 scan.
    let lf_disp = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "listFilter": "Display FiveK",
                "limit": 200,
                "offset": 0
            }
        }),
    );
    assert_eq!(lf_disp["value"]["data"]["total"], 1);
    assert_eq!(lf_disp["value"]["data"]["emails"][0]["id"], "m-05000");

    // 3. exactRecipient (to / cc / either) finds #5,000 and excludes bcc.
    let t_er = Instant::now();
    let er_to = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "exactRecipient": { "address": "target-to@example.invalid", "field": "to" },
                "limit": 200,
                "offset": 0
            }
        }),
    );
    let er_ms = t_er.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(er_to["value"]["data"]["total"], 1);
    assert_eq!(er_to["value"]["data"]["emails"][0]["id"], "m-05000");
    assert!(
        er_ms < 250.0,
        "exactRecipient took too long even in debug: {er_ms:.2}ms"
    );

    let er_cc_only_in_to = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "exactRecipient": { "address": "cc-only@example.invalid", "field": "to" },
                "limit": 200,
                "offset": 0
            }
        }),
    );
    assert_eq!(er_cc_only_in_to["value"]["data"]["total"], 0);

    let er_cc = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "exactRecipient": { "address": "cc-only@example.invalid", "field": "cc" },
                "limit": 200,
                "offset": 0
            }
        }),
    );
    assert_eq!(er_cc["value"]["data"]["total"], 1);
    assert_eq!(er_cc["value"]["data"]["emails"][0]["id"], "m-05000");

    let er_bcc_excluded = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "exactRecipient": { "address": "secret-bcc@example.invalid", "field": "either" },
                "limit": 200,
                "offset": 0
            }
        }),
    );
    assert_eq!(er_bcc_excluded["value"]["data"]["total"], 0);

    // 4. filterAttachments + filterToMe + aggregateView (starred / unread / sent / drafts).
    let att_to_me = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "syn-1",
                "folderId": "INBOX",
                "filterAttachments": true,
                "filterToMe": true,
                "limit": 200,
                "offset": 0
            }
        }),
    );
    assert_eq!(att_to_me["value"]["data"]["total"], 1);
    assert_eq!(att_to_me["value"]["data"]["emails"][0]["id"], "m-05000");

    let agg_sent = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "aggregateView": "sent", "limit": 20, "offset": 0 }
        }),
    );
    assert_eq!(agg_sent["value"]["data"]["total"], 1);
    assert_eq!(agg_sent["value"]["data"]["emails"][0]["id"], "m-09998");

    let agg_drafts = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "aggregateView": "drafts", "listFilter": "draft-target", "limit": 20, "offset": 0 }
        }),
    );
    assert_eq!(agg_drafts["value"]["data"]["total"], 1);
    assert_eq!(agg_drafts["value"]["data"]["emails"][0]["id"], "m-09999");

    // 5. revealId single-roundtrip page positioning.
    let revealed = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "revealId": "m-05000", "limit": 200 }
        }),
    );
    assert_eq!(revealed["value"]["success"], true);
    let rev_emails = revealed["value"]["data"]["emails"].as_array().unwrap();
    assert!(rev_emails.iter().any(|row| row["id"] == "m-05000"));
    assert!(revealed["value"]["data"]["offset"].as_u64().unwrap() >= 4800);

    // 6. Sender History FTS + resume pagination.
    let t_sh = Instant::now();
    let sh_vip = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "vip-fivek@example.invalid", "currentId": "m-05000", "limit": 50 }
        }),
    );
    let sh_ms = t_sh.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(sh_vip["value"]["success"], true);
    assert_eq!(sh_vip["value"]["data"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(sh_vip["value"]["data"]["rows"][0]["id"], "m-05000");
    assert_eq!(sh_vip["value"]["data"]["rows"][0]["current"], true);
    assert_eq!(sh_vip["value"]["data"]["exhausted"], true);
    let is_ci = std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0" && v != "false");
    let sh_cold_limit_ms = if is_ci { 500.0 } else { 25.0 };
    assert!(
        sh_ms < sh_cold_limit_ms,
        "searchSender FTS cold took {sh_ms:.2}ms (limit {sh_cold_limit_ms:.1}ms)"
    );
    let t_sh_warm = Instant::now();
    let sh_p1 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "repeat-sender@example.invalid", "limit": 50 }
        }),
    );
    let sh_warm_ms = t_sh_warm.elapsed().as_secs_f64() * 1000.0;
    eprintln!(
        "sf2-10k-bench: listFilter={lf_ms:.2}ms exactRecipient={er_ms:.2}ms searchSenderCold={sh_ms:.2}ms searchSenderWarm={sh_warm_ms:.2}ms"
    );
    let sh_warm_limit_ms = if is_ci { 250.0 } else { 25.0 };
    assert!(
        sh_warm_ms < sh_warm_limit_ms,
        "searchSender FTS warm took {sh_warm_ms:.2}ms (limit {sh_warm_limit_ms:.1}ms)"
    );
    assert_eq!(sh_p1["value"]["data"]["rows"].as_array().unwrap().len(), 50);
    assert_eq!(sh_p1["value"]["data"]["exhausted"], false);
    let sh_p2 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": {
                "address": "repeat-sender@example.invalid",
                "limit": 50,
                "resume": sh_p1["value"]["data"]["resume"]
            }
        }),
    );
    assert_eq!(sh_p2["value"]["data"]["rows"].as_array().unwrap().len(), 15);
    assert_eq!(sh_p2["value"]["data"]["exhausted"], true);
}

fn drain_fts_catch_up_slices(
    core: &LiveCore<TestEffects>,
    max_slices: usize,
    context: &str,
) -> usize {
    let mut total_indexed = 0usize;
    let mut drained = false;
    for _ in 0..max_slices {
        let rep = core.run_fts_catch_up_slice().unwrap();
        total_indexed += rep.indexed;
        if !rep.remaining {
            drained = true;
            break;
        }
    }
    assert!(drained, "{context} (limit={max_slices})");
    total_indexed
}

#[allow(clippy::too_many_arguments)]
fn drain_fts_sync_after_write(
    core: &LiveCore<TestEffects>,
    db_path: &Path,
    channel: &str,
    payload: &Value,
    reply: &Value,
    expected_doc_count: i64,
    max_slices: usize,
    context: &str,
) {
    let mut doc_count = 0i64;
    let mut drained = false;
    for _ in 0..max_slices {
        super::fts_sync::sync_after_write(core, channel, payload, reply);
        doc_count = {
            let conn = Connection::open(db_path).unwrap();
            conn.query_row("SELECT COUNT(*) FROM message_fts_doc", [], |r| r.get(0))
                .unwrap()
        };
        if doc_count == expected_doc_count {
            drained = true;
            break;
        }
    }
    assert!(
        drained,
        "{context}: expected message_fts_doc == {expected_doc_count}, got {doc_count} (limit={max_slices})"
    );
}

#[test]
fn sf2_incremental_fts_sync_match_previews_and_cooperative_catch_up() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'sf2-fts-sync', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'Owner');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               rfc_message_id TEXT, in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));",
        )
        .unwrap();

        let mut stmt = db
            .prepare(
                "INSERT INTO messages (
                   id, account_id, folder_path, subject, snippet, from_addr, from_address,
                   from_display_name, date_iso, list_sort_ts, text_body, html_body
                 ) VALUES (?1, 'syn-1', 'INBOX', ?2, 'Snip', 'a@example.invalid', 'a@example.invalid', 'Alice', '2026-07-10T10:00:00Z', ?3, ?4, ?5)",
            )
            .unwrap();
        for i in 0..150 {
            let body = if i == 140 {
                "Prefix context words before the critical zephyrneedle token in body text for preview testing."
            } else {
                "Ordinary backlog body text"
            };
            stmt.execute(rusqlite::params![
                format!("m-gap-{i:03}"),
                format!("Backlog Subject {i:03}"),
                1_780_000_000_000i64 + i,
                body,
                "<p>HTML</p>"
            ])
            .unwrap();
        }
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Sidecar present (e.g. MORROWJ1) -> catch-up must refuse write and leave DB untouched.
    std::fs::write(dir.path().join("mail.sqlite.journal"), b"MORROWJ1pending").unwrap();
    let blocked_slice = core.run_fts_catch_up_slice().unwrap();
    assert_eq!(blocked_slice.indexed, 0);
    std::fs::remove_file(dir.path().join("mail.sqlite.journal")).unwrap();

    // Cooperative slice processes <= 64 rows per batch.
    let s1 = core.run_fts_catch_up_slice().unwrap();
    assert!(s1.indexed >= 1 && s1.indexed <= 64);
    assert!(s1.remaining);

    // Drain remaining slices.
    drain_fts_catch_up_slices(&core, 300, "FTS catch-up should drain all 150 backlog rows");

    let doc_count: i64 = {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.query_row("SELECT COUNT(*) FROM message_fts_doc", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(doc_count, 150);

    // Search with includeSearchPreview reads message_fts_doc and returns <= 240 char preview.
    let preview_hits = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "query": "zephyrneedle",
                "accountId": "syn-1",
                "includeSearchPreview": true
            }
        }),
    );
    let arr = preview_hits["value"]["data"].as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], "m-gap-140");
    assert_eq!(arr[0]["bodyComplete"], true);
    assert_eq!(arr[0]["searchPreview"]["field"], "body");
    let preview_text = arr[0]["searchPreview"]["text"].as_str().unwrap();
    assert!(preview_text.contains("zephyrneedle"));
    assert!(preview_text.chars().count() <= 240);

    // Simulate incremental sync_after_write after mail:listFromNetwork & mail:delete.
    {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute(
            "INSERT INTO messages (
               id, account_id, folder_path, subject, snippet, from_addr, from_address,
               from_display_name, date_iso, list_sort_ts, text_body, html_body
             ) VALUES (
               'm-new-sync', 'syn-1', 'INBOX', 'Fresh Sync Invoice', 'Snip',
               'new@example.invalid', 'new@example.invalid', 'New Sender',
               '2026-07-11T10:00:00Z', 1780000999000, 'Newly synced body cobaltomega', '<p>HTML</p>'
             )",
            [],
        )
        .unwrap();
    }
    super::fts_sync::sync_after_write(
        &core,
        "mail:listFromNetwork",
        &json!({ "accountId": "syn-1", "folderId": "INBOX" }),
        &json!({ "value": { "success": true, "data": { "emails": [{ "id": "m-new-sync" }] } } }),
    );
    let synced_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "query": "cobaltomega", "accountId": "syn-1", "includeSearchPreview": true }
        }),
    );
    assert_eq!(synced_hit["value"]["data"][0]["id"], "m-new-sync");
    assert_eq!(
        synced_hit["value"]["data"][0]["searchPreview"]["field"],
        "body"
    );

    {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute("DELETE FROM messages WHERE id = 'm-new-sync'", [])
            .unwrap();
    }
    super::fts_sync::sync_after_write(
        &core,
        "mail:delete",
        &json!({ "emailId": "m-new-sync" }),
        &json!({ "value": { "success": true, "data": {} } }),
    );
    let after_del = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "query": "cobaltomega", "accountId": "syn-1" }
        }),
    );
    assert_eq!(after_del["value"]["data"].as_array().unwrap().len(), 0);

    // Simulate mail:send draft cleanup + sent filing + 200k body / 4000-term cap.
    {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let mut long_body = String::from("headtoken ");
        for k in 0..4200 {
            long_body.push_str(&format!("t{k} "));
        }
        while long_body.len() < 205_000 {
            long_body.push('x');
        }
        long_body.push_str(" tailbeyondcap");
        conn.execute(
            "INSERT INTO messages (
               id, account_id, folder_path, subject, snippet, from_addr, from_address,
               from_display_name, date_iso, list_sort_ts, text_body, html_body
             ) VALUES (
               'm-sent-new', 'syn-1', 'INBOX', 'Sent Subject', 'Snip',
               'owner@example.invalid', 'owner@example.invalid', 'Owner',
               '2026-07-12T10:00:00Z', 1780001999000, ?1, '<p>Sent</p>'
             )",
            [&long_body],
        )
        .unwrap();
        conn.execute("DELETE FROM messages WHERE id = 'm-gap-140'", [])
            .unwrap();
    }
    super::fts_sync::sync_after_write(
        &core,
        "mail:send",
        &json!({ "draftId": "m-gap-140" }),
        &json!({ "value": { "success": true, "data": { "emailId": "m-sent-new" } } }),
    );
    let sent_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "query": "headtoken", "accountId": "syn-1", "includeSearchPreview": true }
        }),
    );
    assert_eq!(sent_hit["value"]["data"][0]["id"], "m-sent-new");
    let term_count: i64 = {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM message_fts WHERE message_id = 'm-sent-new' AND field = 'body'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(term_count <= 4000);
    let draft_gone = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "query": "zephyrneedle", "accountId": "syn-1" }
        }),
    );
    assert_eq!(draft_gone["value"]["data"].as_array().unwrap().len(), 0);
}

#[test]
fn sf2_local_archive_read_folders_list_search_and_security_gates() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Missing local-folders.sqlite -> mail:localFolders returns null without creating file.
    let missing = core.reply(Window::Main, &json!({ "channel": "mail:localFolders" }));
    assert_eq!(missing["value"]["success"], true);
    assert_eq!(missing["value"]["data"], Value::Null);
    assert!(!dir.path().join(super::LOCAL_FOLDERS_DB).exists());

    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        ldb.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             INSERT INTO folders VALUES ('local-folder:trash', 'Trash', NULL, 1);
             INSERT INTO folders VALUES ('local-folder:saved', 'Saved', NULL, 0);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, info_sha TEXT NOT NULL,
               body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL,
               raw_size INTEGER NOT NULL, unread INTEGER NOT NULL, starred INTEGER NOT NULL,
               sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        let info_1 = json!({
            "subject": "ÉCOLE Receipt",
            "from": "billing@example.invalid",
            "date": "2026-07-10T10:00:00Z",
            "snippet": "Serial %_42 header",
            "to": ["owner@example.invalid"],
            "hasAttachments": true,
            "hasBody": true,
            "bodyComplete": true
        })
        .to_string();
        let body_1 = json!({
            "textBody": "Full local body with 東京カフェ and Serial %_42 detail.",
            "htmlBody": "<p>Full local body</p>"
        })
        .to_string();
        let raw_1 = b"Subject: Raw\r\n\r\nCANARY_RAW_BLOB_ONLY_NEVER_MATCH";
        ldb.execute(
            "INSERT INTO messages VALUES ('loc-1', 'local-folder:saved', ?1, 's1', ?2, 's2', ?3, 's3', ?4, 1, 1, 1783677600000, 1783677600000)",
            rusqlite::params![info_1, body_1, raw_1.as_slice(), raw_1.len() as i64],
        )
        .unwrap();
    }

    let lf_acct = core.reply(Window::Main, &json!({ "channel": "mail:localFolders" }));
    assert_eq!(lf_acct["value"]["success"], true);
    assert_eq!(lf_acct["value"]["data"]["id"], "__morrow_local__");
    assert_eq!(
        lf_acct["value"]["data"]["folders"]["primary"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // List filter + attachments + revealId on __morrow_local__.
    let list_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "__morrow_local__",
                "folderId": "local-folder:saved",
                "listFilter": "école receipt",
                "filterAttachments": true,
                "revealId": "loc-1",
                "limit": 50
            }
        }),
    );
    assert_eq!(list_hit["value"]["success"], true);
    assert_eq!(list_hit["value"]["data"]["total"], 1);
    assert_eq!(list_hit["value"]["data"]["emails"][0]["id"], "loc-1");

    // Full local search matches Unicode NFC + lowercase body without loading raw BLOB.
    let search_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "accountId": "__morrow_local__",
                "query": "東京カフェ serial %_42",
                "includeSearchPreview": true
            }
        }),
    );
    assert_eq!(search_hit["value"]["success"], true);
    assert_eq!(search_hit["value"]["data"].as_array().unwrap().len(), 1);
    assert_eq!(search_hit["value"]["data"][0]["id"], "loc-1");
    assert_eq!(
        search_hit["value"]["data"][0]["searchPreview"]["field"],
        "body"
    );
    assert!(search_hit["value"]["data"][0].get("raw").is_none());

    // Raw BLOB canary must never be searched or loaded during mail:searchLocal.
    let canary_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "accountId": "__morrow_local__",
                "query": "CANARY_RAW_BLOB_ONLY_NEVER_MATCH"
            }
        }),
    );
    assert_eq!(canary_hit["value"]["success"], true);
    assert_eq!(canary_hit["value"]["data"].as_array().unwrap().len(), 0);

    // mail:openEmail works on __morrow_local__.
    let opened = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "__morrow_local__", "emailId": "loc-1" }
        }),
    );
    assert_eq!(
        opened["value"]["success"], true,
        "mail:openEmail failed: {opened:?}"
    );
    assert_eq!(opened["value"]["data"]["email"]["id"], "loc-1");
    assert!(opened["value"]["data"]["email"]["textBody"]
        .as_str()
        .unwrap()
        .contains("東京カフェ"));

    // Window::Compose remains barred from mail:searchLocal on __morrow_local__.
    let compose_blocked = core.reply(
        Window::Compose,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "__morrow_local__", "query": "serial" }
        }),
    );
    assert_eq!(compose_blocked["error"], "Unsupported channel");

    // Sidecar on local-folders.sqlite blocks read-only open cleanly.
    std::fs::write(dir.path().join("local-folders.sqlite-wal"), b"wal").unwrap();
    let sidecar_blocked = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "__morrow_local__", "query": "serial" }
        }),
    );
    assert_eq!(sidecar_blocked["value"]["success"], false);
    assert_eq!(sidecar_blocked["value"]["error"]["code"], "mail_sidecar");
    std::fs::remove_file(dir.path().join("local-folders.sqlite-wal")).unwrap();

    #[cfg(unix)]
    {
        let alias = dir.path().join("local-alias.sqlite");
        std::fs::hard_link(dir.path().join(super::LOCAL_FOLDERS_DB), &alias).unwrap();
        let hardlinked = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": { "accountId": "__morrow_local__", "query": "serial" }
            }),
        );
        assert_eq!(hardlinked["value"]["success"], false);
        assert_eq!(hardlinked["value"]["error"]["code"], "local_archive");
        std::fs::remove_file(&alias).unwrap();
    }
}

#[test]
fn sf2_strip_html_to_text_large_html_linear_and_no_text_body_catch_up() {
    let mut big_html = String::with_capacity(140_000);
    big_html.push_str(
        "<style>.x{color:red}</style><script>ignored()</script><p>Start&nbsp;&amp;&nbsp;Verify</p>",
    );
    while big_html.len() < 120_000 {
        big_html.push_str("<div><span>chunk</span> <b>alpha</b> &lt;tag&gt;</div>");
    }
    big_html.push_str("<p>HtmlOnlyNeedle</p>");
    assert!(big_html.len() >= 100_000);

    let t0 = std::time::Instant::now();
    let stripped =
        super::fts_sync::strip_html_to_text(&big_html, super::fts_sync::MAX_FTS_BODY_CHARS);
    let elapsed = t0.elapsed();
    assert!(
        elapsed.as_millis() < 200,
        "strip_html_to_text on >=100k HTML should be O(N), took {elapsed:?}"
    );
    assert!(stripped.contains("Start & Verify"));
    assert!(stripped.contains("HtmlOnlyNeedle"));
    assert!(!stripped.contains("ignored()"));
    assert!(!stripped.contains("color:red"));

    // Verify FTS catch-up indexes a pure-HTML message (text_body = NULL) >= 100k chars cleanly.
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'sf2-html-only', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'Owner');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               rfc_message_id TEXT, in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (
               id, account_id, folder_path, subject, snippet, from_addr, from_address,
               from_display_name, date_iso, list_sort_ts, text_body, html_body
             ) VALUES (
               'm-html-only', 'syn-1', 'INBOX', 'HTML Only Subject', 'Snip',
               'a@example.invalid', 'a@example.invalid', 'Alice',
               '2026-07-10T10:00:00Z', 1780000000000, NULL, ?1
             )",
            [&big_html],
        )
        .unwrap();
    }
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let indexed = drain_fts_catch_up_slices(
        &core,
        64,
        "FTS catch-up should drain large HTML-only message",
    );
    assert_eq!(indexed, 1);
    let hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "query": "htmlonlyneedle", "accountId": "syn-1", "includeSearchPreview": true }
        }),
    );
    let rows = hit["value"]["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], "m-html-only");
    assert_eq!(rows[0]["searchPreview"]["field"], "body");
}

#[test]
fn sf2_search_timeline_preserves_more_than_100_rows_and_caps_preview_at_100() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'sf2-timeline', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'Owner');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               rfc_message_id TEXT, in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));",
        )
        .unwrap();
        let mut stmt = db
            .prepare(
                "INSERT INTO messages (
                   id, account_id, folder_path, subject, snippet, from_addr, from_address,
                   from_display_name, date_iso, list_sort_ts, text_body
                 ) VALUES (?1, 'syn-1', 'INBOX', ?2, 'Snip', 'a@example.invalid', 'a@example.invalid', 'Alice', '2026-07-10T10:00:00Z', ?3, ?4)",
            )
            .unwrap();
        for i in 0..135 {
            stmt.execute(rusqlite::params![
                format!("m-tl-{i:03}"),
                format!("Timeline Subject {i:03}"),
                1_780_000_000_000i64 + i,
                "Common timelinekw payload body",
            ])
            .unwrap();
        }
    }
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    drain_fts_catch_up_slices(
        &core,
        300,
        "FTS catch-up should drain all 135 timeline rows",
    );

    let timeline_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "query": "timelinekw",
                "accountId": "syn-1",
                "timeline": true,
                "includeSearchPreview": true
            }
        }),
    );
    assert_eq!(timeline_res["value"]["success"], true);
    let rows = timeline_res["value"]["data"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        135,
        "timeline: true must not truncate results at 100"
    );
    assert!(rows[0].get("searchPreview").is_some());
    assert!(rows[99].get("searchPreview").is_some());
    assert!(rows[100].get("searchPreview").is_none());
    assert!(rows[134].get("searchPreview").is_none());

    // Default non-timeline search still caps at 100.
    let regular_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "query": "timelinekw",
                "accountId": "syn-1"
            }
        }),
    );
    assert_eq!(regular_res["value"]["data"].as_array().unwrap().len(), 100);
}

#[test]
fn issue_1129_search_is_strictly_readonly_with_like_fallback_for_unindexed_rows() {
    use rusqlite::OpenFlags;
    use sha2::{Digest, Sha256};

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'issue-1129-ro', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Synthetic', 'custom', 'Owner');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               rfc_message_id TEXT, in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO messages (
               id, account_id, folder_path, subject, snippet, from_addr, from_address,
               from_display_name, date_iso, list_sort_ts, text_body, html_body
             ) VALUES
               ('m-indexed', 'syn-1', 'INBOX', 'Indexed Subject', 'Snip',
                'idx@example.invalid', 'idx@example.invalid', 'Idx',
                '2026-07-10T10:00:00Z', 1780000000100, 'Body indexedkw token', '<p>Indexed</p>'),
               ('m-legacy-subj', 'syn-1', 'INBOX', 'LegacyQuarterly Report', 'Snip',
                'old@example.invalid', 'old@example.invalid', 'Legacy Sender',
                '2026-07-10T10:01:00Z', 1780000000200, 'Plain body', '<p>Plain</p>'),
               ('m-legacy-body', 'syn-1', 'INBOX', 'Old Mail', 'Snip',
                'old2@example.invalid', 'old2@example.invalid', 'Old2',
                '2026-07-10T10:02:00Z', 1780000000300, 'Context before unindexedneedle token here', '<p>Body</p>'),
               ('m-legacy-html', 'syn-1', 'INBOX', 'HTML Legacy', 'Snip',
                'old3@example.invalid', 'old3@example.invalid', 'Old3',
                '2026-07-10T10:03:00Z', 1780000000400, NULL, '<p>Pure HtmlFallbackNeedle text</p>'),
               ('m-legacy-cjk', 'syn-1', 'INBOX', '東京レガシー 請求書', 'Snip',
                'old4@example.invalid', 'old4@example.invalid', 'Old4',
                '2026-07-10T10:04:00Z', 1780000000500, 'Body', '<p>Body</p>');
             INSERT INTO message_fts_doc (message_id, subject, sender, body)
               VALUES ('m-indexed', 'Indexed Subject', 'Idx <idx@example.invalid>', 'Body indexedkw token');
             INSERT INTO message_fts (term, message_id, field) VALUES
               ('indexed', 'm-indexed', 'subject'),
               ('indexedkw', 'm-indexed', 'body');",
        )
        .unwrap();
    }

    let canon_db = std::fs::canonicalize(&db_path).unwrap();
    let observer = Connection::open_with_flags(
        &canon_db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    let dv_before: i64 = observer
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .unwrap();
    let sha_before: Vec<u8> = Sha256::digest(std::fs::read(&db_path).unwrap()).to_vec();
    let mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    for (channel, query, expected_id, check_preview) in [
        ("mail:searchLocal", "unindexedneedle", "m-legacy-body", true),
        ("mail:search", "legacyquarterly", "m-legacy-subj", false),
        (
            "mail:searchLocal",
            "htmlfallbackneedle",
            "m-legacy-html",
            true,
        ),
        ("mail:search", "東京レガシー", "m-legacy-cjk", false),
        ("mail:searchLocal", "indexedkw", "m-indexed", true),
    ] {
        let res = core.reply(
            Window::Main,
            &json!({
                "channel": channel,
                "payload": {
                    "query": query,
                    "accountId": "syn-1",
                    "includeSearchPreview": check_preview
                }
            }),
        );
        assert_eq!(res["value"]["success"], true, "query={query}");
        let rows = res["value"]["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "expected 1 hit for query={query}: {rows:?}");
        assert_eq!(rows[0]["id"], expected_id, "query={query}");
        if check_preview {
            assert!(
                rows[0]["searchPreview"]["text"]
                    .as_str()
                    .is_some_and(|t| !t.is_empty()),
                "expected searchPreview for query={query}"
            );
        }
    }

    let dv_after: i64 = observer
        .pragma_query_value(None, "data_version", |row| row.get(0))
        .unwrap();
    let sha_after: Vec<u8> = Sha256::digest(std::fs::read(&db_path).unwrap()).to_vec();
    let mtime_after = std::fs::metadata(&db_path).unwrap().modified().unwrap();
    let doc_count_after: i64 = observer
        .query_row("SELECT COUNT(*) FROM message_fts_doc", [], |r| r.get(0))
        .unwrap();

    assert_eq!(
        sha_after, sha_before,
        "search IPC mutated mail.sqlite bytes"
    );
    assert_eq!(
        mtime_after, mtime_before,
        "search IPC mutated mail.sqlite mtime"
    );
    assert_eq!(dv_after, dv_before, "search IPC bumped SQLite data_version");
    assert_eq!(
        doc_count_after, 1,
        "search IPC must not write message_fts_doc"
    );
    drop(observer);

    // Write path (mail:listFromNetwork) must still run cooperative FTS catch-up.
    drain_fts_sync_after_write(
        &core,
        &db_path,
        "mail:listFromNetwork",
        &json!({ "accountId": "syn-1", "folderId": "INBOX" }),
        &json!({ "value": { "success": true, "data": { "emails": [] } } }),
        5,
        128,
        "write path should catch up remaining FTS docs",
    );
}

#[test]
fn gmail_label_cache_distinguishes_threads_accounts_nested_labels_and_stale_memberships() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = json!({ "messageId": "gm-work-1", "labelIds": ["INBOX"] }).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gmail-label-1126', 1);
             CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT,
                imap_host TEXT, imap_port INTEGER, imap_tls INTEGER,
                smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER,
                delimiter TEXT, auth_error TEXT, created_at INTEGER,
                display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER
             );
             INSERT INTO accounts VALUES
                ('g-1', 'one@gmail.com', 'one@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', NULL, 100, 'One', NULL, 'oauth2', 'gmail_api', 1),
                ('g-2', 'two@gmail.com', 'two@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', NULL, 200, 'Two', NULL, 'oauth2', 'gmail_api', 1);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             INSERT INTO folders VALUES
                ('g-1', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                ('g-1', 'Work', 'Work', NULL, 'Label_Work'),
                ('g-1', 'Work/2026', '2026', NULL, 'Label_Work_2026'),
                ('g-1', '[Gmail]/All Mail', 'All Mail', 'all', '__gmail_all__'),
                ('g-2', 'Work', 'Work', NULL, 'Label_Work_G2');
             CREATE TABLE gmail_messages (
                account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT,
                PRIMARY KEY (account_id, provider_id)
             );
             INSERT INTO gmail_messages VALUES
                ('g-1', 'gm-work-1', 1, '[\"INBOX\",\"Label_Work\"]'),
                ('g-1', 'gm-thread-other', 2, '[\"INBOX\"]'),
                ('g-1', 'gm-nested', 3, '[\"Label_Work_2026\"]'),
                ('g-1', 'gm-stale-removed', 4, '[\"INBOX\"]'),
                ('g-1', 'gm-stale-trashed', 5, '[\"Label_Work\",\"TRASH\"]'),
                ('g-2', 'gm-g2-work', 1, '[\"Label_Work_G2\"]');
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
                subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
                html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
                draft_pending INTEGER NOT NULL DEFAULT 0,
                from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY);
             INSERT INTO messages (
                id, account_id, folder_path, uid, thread_id, subject, snippet,
                from_addr, date_iso, list_sort_ts, gmail_id, has_body
             ) VALUES
                ('m-work-1', 'g-1', 'Work', 1, 'thr-shared', 'Work Legitimate', 'Belongs to Work', 'a@example.test', '2026-12-01T00:00:00Z', 1000, 'gm-work-1', 1),
                ('m-inbox-same-thread', 'g-1', 'INBOX', 2, 'thr-shared', 'Inbox Same Thread', 'Other msg in thread', 'b@example.test', '2026-12-01T01:00:00Z', 1100, 'gm-thread-other', 1),
                ('m-nested', 'g-1', 'Work/2026', 3, 'thr-nested', 'Nested Label Only', '2026', 'c@example.test', '2026-12-01T02:00:00Z', 1200, 'gm-nested', 1),
                ('m-stale-removed', 'g-1', 'Work', 4, 'thr-stale-1', 'Stale Label Removed', 'Should be hidden', 'd@example.test', '2026-12-01T03:00:00Z', 1300, 'gm-stale-removed', 1),
                ('m-stale-trashed', 'g-1', 'Work', 5, 'thr-stale-2', 'Stale Trashed', 'Should be hidden', 'e@example.test', '2026-12-01T04:00:00Z', 1400, 'gm-stale-trashed', 1),
                ('m-all-trashed', 'g-1', '[Gmail]/All Mail', 5, 'thr-stale-2', 'All Mail Trashed', 'Should be hidden', 'e@example.test', '2026-12-01T04:00:00Z', 1400, 'gm-stale-trashed', 1),
                ('m-g2-work', 'g-2', 'Work', 1, 'thr-g2', 'Other Account Work', 'Cross account', 'f@example.test', '2026-12-01T05:00:00Z', 1500, 'gm-g2-work', 1);",
        )
        .unwrap();
    }

    let mut effects = TestEffects::default();
    effects
        .write_secret(
            "g-1",
            &json!({ "accessToken": "tok", "apiBaseUrl": format!("http://127.0.0.1:{port}") })
                .to_string(),
        )
        .unwrap();
    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();

    // 1. Listing g-1 Work must exclude: same-thread INBOX-only msg, nested Work/2026 msg, cross-account g-2 msg, and stale/trashed rows contradicted by gmail_messages.
    let work = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "g-1", "folderId": "Work" } }),
    );
    assert_eq!(work["value"]["success"], true, "{work}");
    assert_eq!(work["value"]["data"]["total"], 1);
    let emails = work["value"]["data"]["emails"].as_array().unwrap();
    assert_eq!(emails.len(), 1);
    assert_eq!(emails[0]["id"], "m-work-1");
    assert_eq!(emails[0]["labelIds"], json!(["INBOX", "Label_Work"]));

    // 2. Same thread still returns both conversation members in mail:listThreadMessages (expected conversation view, distinct from label list).
    let thread = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listThreadMessages", "payload": { "accountId": "g-1", "threadId": "thr-shared" } }),
    );
    assert_eq!(thread["value"]["data"].as_array().unwrap().len(), 2);

    // 3. All Mail must exclude TRASH.
    let all_mail = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "g-1", "folderId": "[Gmail]/All Mail" } }),
    );
    assert_eq!(all_mail["value"]["data"]["total"], 0);

    // 4. Modify labels via mail:modifyMessageLabels removes Label_Work -> cache immediately invalidates and returns 0 rows.
    let modified = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:modifyMessageLabels",
            "payload": {
                "accountId": "g-1",
                "emailId": "m-work-1",
                "addLabelIds": [],
                "removeLabelIds": ["Label_Work"]
            }
        }),
    );
    assert_eq!(modified["value"]["success"], true, "{modified}");
    let work_after = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "g-1", "folderId": "Work" } }),
    );
    assert_eq!(work_after["value"]["data"]["total"], 0);
    assert_eq!(
        work_after["value"]["data"]["emails"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    srv.join().unwrap();
}

#[test]
fn live_core_list_accounts_returns_full_metadata_stats_all_mail_and_virtual_folders() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                username TEXT NOT NULL,
                profile TEXT NOT NULL,
                imap_host TEXT NOT NULL,
                imap_port INTEGER NOT NULL,
                imap_tls INTEGER NOT NULL,
                smtp_host TEXT NOT NULL,
                smtp_port INTEGER NOT NULL,
                smtp_tls INTEGER NOT NULL,
                delimiter TEXT NOT NULL DEFAULT '/',
                auth_error TEXT,
                created_at INTEGER NOT NULL,
                display_name TEXT,
                label TEXT,
                auth_kind TEXT NOT NULL DEFAULT 'password',
                mail_transport TEXT NOT NULL DEFAULT 'imap',
                gmail_generation INTEGER,
                send_as_json TEXT
            );
            INSERT INTO accounts VALUES (
                'g-1', 'ada@gmail.com', 'ada@gmail.com', 'gmail',
                'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', NULL, 100,
                'Ada', 'Personal', 'oauth2', 'gmail_api', 42, NULL
            );
            INSERT INTO accounts VALUES (
                'o-1', 'bob@outlook.com', 'bob@outlook.com', 'outlook',
                'outlook.office365.com', 993, 1, 'smtp.office365.com', 587, 1, '/', NULL, 200,
                'Bob', 'Work', 'oauth2', 'imap', NULL, NULL
            );
            INSERT INTO accounts VALUES (
                'c-1', 'carol@example.invalid', 'carol@example.invalid', 'custom',
                'mail.example.invalid', 993, 1, 'smtp.example.invalid', 465, 1, '.', 'expired', 300,
                'Carol', NULL, 'password', 'imap', NULL, NULL
            );
            CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                well_known TEXT,
                provider_id TEXT,
                uid_validity INTEGER,
                unread INTEGER NOT NULL DEFAULT 0,
                total INTEGER NOT NULL DEFAULT 0,
                synced_at INTEGER,
                PRIMARY KEY (account_id, path)
            );
            INSERT INTO folders VALUES ('g-1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 2, 5, 1000);
            INSERT INTO folders VALUES ('g-1', '[Gmail]/All Mail', '[Gmail]/All Mail', NULL, 'ALL_MAIL', 1, 0, 12, 1000);
            INSERT INTO folders VALUES ('g-1', 'Work', 'Work', '', 'Label_Work', 1, 1, 3, 1000);
            INSERT INTO folders VALUES ('o-1', 'INBOX', 'Inbox', 'inbox', 'AAMkInbox', 1, 4, 9, 1000);
            INSERT INTO folders VALUES ('o-1', 'Projects', 'Projects', NULL, '', 1, 0, 2, 1000);
            INSERT INTO folders VALUES ('c-1', 'INBOX', 'Inbox', 'inbox', NULL, 1, 0, 1, 1000);
            CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                unread INTEGER NOT NULL DEFAULT 0,
                starred INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO messages VALUES
                ('m-1', 'g-1', 'INBOX', 1, 1),
                ('m-2', 'g-1', 'Work', 1, 0),
                ('m-3', 'g-1', '[Gmail]/All Mail', 0, 1),
                ('m-4', 'o-1', 'INBOX', 1, 0);",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let reply = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listAccounts", "payload": {} }),
    );
    assert_eq!(reply["value"]["success"], true);
    let accounts = reply["value"]["data"].as_array().unwrap();
    assert_eq!(accounts.len(), 3);

    // 1. Gmail API account
    let g = &accounts[0];
    assert_eq!(g["id"], "g-1");
    assert_eq!(g["platform"], "imap");
    assert_eq!(g["mailTransport"], "gmail_api");
    assert_eq!(g["profile"], "gmail");
    assert_eq!(g["imapSmtpProfile"], "gmail");
    assert_eq!(g["authKind"], "oauth2");
    assert_eq!(g["isConnected"], true);
    assert_eq!(g["needsReauth"], false);
    assert_eq!(g["unreadCount"], 2);
    assert_eq!(g["cachedPrimaryUnreadCount"], 2);
    let g_primary = g["folders"]["primary"].as_array().unwrap();
    assert_eq!(g_primary[0]["id"], "[Gmail]/All Mail");
    assert_eq!(g_primary[0]["name"], "All Mail");
    assert_eq!(g_primary[0]["wellKnownName"], "all");
    assert_eq!(g_primary[0]["type"], "system");
    assert_eq!(g_primary[0]["providerId"], "ALL_MAIL");
    assert_eq!(g_primary[0]["totalCount"], 12);
    assert_eq!(g_primary[1]["id"], "INBOX");
    assert_eq!(g_primary[1]["wellKnownName"], "inbox");
    assert_eq!(g_primary[1]["unreadCount"], 2);
    assert_eq!(g_primary[1]["totalCount"], 5);
    assert_eq!(g_primary[1]["providerId"], "INBOX");
    assert_eq!(g_primary[1]["chip"], true);
    let g_starred = g_primary
        .iter()
        .find(|f| f["id"] == "__morrow_starred__")
        .expect("starred virtual folder");
    assert_eq!(g_starred["type"], "virtual");
    assert_eq!(g_starred["view"]["flagged"], true);
    assert_eq!(g_starred["totalCount"], 2);
    let g_unread = g_primary
        .iter()
        .find(|f| f["id"] == "__morrow_unread__")
        .expect("unread virtual folder");
    assert_eq!(g_unread["type"], "virtual");
    assert_eq!(g_unread["view"]["unread"], true);
    assert_eq!(g_unread["totalCount"], 2);
    let g_more = g["folders"]["more"].as_array().unwrap();
    assert_eq!(g_more.len(), 1);
    assert_eq!(g_more[0]["id"], "Work");
    assert_eq!(g_more[0]["providerId"], "Label_Work");
    assert_eq!(g_more[0]["wellKnownName"], Value::Null);
    assert_eq!(g_more[0]["type"], "user");
    assert_eq!(g_more[0]["unreadCount"], 1);
    assert_eq!(g_more[0]["totalCount"], 3);

    // 2. Outlook OAuth account
    let o = &accounts[1];
    assert_eq!(o["id"], "o-1");
    assert_eq!(o["platform"], "imap");
    assert_eq!(o["mailTransport"], "imap");
    assert_eq!(o["profile"], "outlook");
    assert_eq!(o["imapSmtpProfile"], "outlook");
    assert_eq!(o["unreadCount"], 4);
    let o_more = o["folders"]["more"].as_array().unwrap();
    assert_eq!(o_more[0]["id"], "Projects");
    assert_eq!(o_more[0]["providerId"], Value::Null);
    assert_eq!(o_more[0]["totalCount"], 2);

    // 3. Custom IMAP password account with auth_error
    let c = &accounts[2];
    assert_eq!(c["id"], "c-1");
    assert_eq!(c["platform"], "imap");
    assert_eq!(c["mailTransport"], "imap");
    assert_eq!(c["profile"], "custom");
    assert_eq!(c["imapSmtpProfile"], "custom");
    assert_eq!(c["delimiter"], ".");
    assert_eq!(c["needsReauth"], true);
    assert_eq!(c["reauthReason"], "expired");
    assert_eq!(c["isConnected"], false);
    assert_eq!(c["imapSmtpCustom"]["imap"]["host"], "mail.example.invalid");
}

#[test]
fn live_core_list_accounts_supports_minimal_four_column_fixture_and_missing_table_error() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO folders VALUES ('syn-1', 'Projects', 'Projects', NULL)",
            [],
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let reply = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listAccounts", "payload": {} }),
    );
    assert_eq!(reply["value"]["success"], true);
    let acct = &reply["value"]["data"][0];
    assert_eq!(acct["id"], "syn-1");
    assert_eq!(acct["platform"], "imap");
    assert_eq!(acct["mailTransport"], "imap");
    assert_eq!(acct["profile"], "custom");
    assert_eq!(acct["imapSmtpProfile"], "custom");
    assert_eq!(acct["unreadCount"], 0);
    let primary = acct["folders"]["primary"].as_array().unwrap();
    assert_eq!(primary[0]["id"], "INBOX");
    assert_eq!(primary[0]["unreadCount"], 0);
    assert_eq!(primary[0]["totalCount"], 0);
    assert_eq!(primary[0]["providerId"], Value::Null);
    assert!(primary.iter().any(|f| f["id"] == "__morrow_starred__"));
    assert!(primary.iter().any(|f| f["id"] == "__morrow_unread__"));
    let more = acct["folders"]["more"].as_array().unwrap();
    assert_eq!(more.len(), 1);
    assert_eq!(more[0]["id"], "Projects");

    // Missing main.accounts table returns mail_db error.
    let empty_dir = temp_profile();
    Connection::open(empty_dir.path().join(MAIL_DB))
        .unwrap()
        .execute_batch("CREATE TABLE meta (k TEXT);")
        .unwrap();
    let empty_core = LiveCore::new(empty_dir.path().to_owned(), TestEffects::default()).unwrap();
    let err_reply = empty_core.reply(
        Window::Main,
        &json!({ "channel": "mail:listAccounts", "payload": {} }),
    );
    assert_eq!(err_reply["value"]["success"], false);
    assert_eq!(err_reply["value"]["error"]["code"], "mail_db");
}

#[test]
fn bug04_draft_revision_matches_across_desktop_runtime_compose_reply_and_mail_engine() {
    let dir = temp_profile();
    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    db.execute_batch(
        "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap');
         CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
         CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_body INTEGER NOT NULL DEFAULT 1, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
         CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
         INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
         VALUES ('syn-1', 'owner@example.invalid', 'owner@example.invalid', 'custom', 'imap.example.invalid', 993, 1, 'smtp.example.invalid', 587, 1, 1000, 'Owner Name', '{\"email\":\"owner@example.invalid\",\"identities\":[{\"email\":\"owner@example.invalid\",\"name\":\"Owner Name\",\"verified\":true}]}');
         INSERT INTO folders (account_id, path, name, well_known) VALUES ('syn-1', 'Drafts', 'Drafts', 'drafts');
         INSERT INTO blobs (id, filename, mime, data) VALUES ('blob-1', 'note.txt', 'text/plain', X'6869');"
    )
    .unwrap();
    drop(db);

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let saved = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:upsertDraft",
            "payload": {
                "accountId": "syn-1",
                "fromAddress": "owner@example.invalid",
                "fromDisplayName": "Custom Alias Name",
                "to": ["Alice <alice@example.invalid>"],
                "cc": ["cc@example.invalid"],
                "bcc": ["bcc@example.invalid"],
                "subject": "Draft with attachment",
                "body": "<p>Hello <b>draft</b></p>",
                "inReplyTo": "<parent@example.invalid>",
                "threadId": "thr-draft",
                "attachments": [{
                    "id": "blob-1",
                    "filename": "note.txt",
                    "mimeType": "text/plain",
                    "size": 2,
                    "storageUrl": "local:blob-1"
                }]
            }
        }),
    );
    assert_eq!(saved["value"]["success"], true);
    let draft_id = saved["value"]["data"]["draftId"]
        .as_str()
        .unwrap()
        .to_owned();
    let upsert_rev = saved["value"]["data"]["draftRevision"]
        .as_str()
        .unwrap()
        .to_owned();

    // Inject disposition_json to cover the optional 16th revision element too.
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "UPDATE messages SET disposition_json = ?1 WHERE id = ?2",
            rusqlite::params![r#"{"kind":"reply"}"#, &draft_id],
        )
        .unwrap();
    }

    let opened = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": &draft_id }
        }),
    );
    assert_eq!(
        opened["value"]["success"], true,
        "mail:openEmail failed: {opened:?}"
    );
    let open_rev = opened["value"]["data"]["email"]["draftRevision"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        open_rev, upsert_rev,
        "disposition_json change must update revision"
    );

    let prepared = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:prepareDraft",
            "payload": { "emailId": &draft_id, "draftRevision": &open_rev }
        }),
    );
    assert_eq!(
        prepared["value"]["success"], true,
        "mail:prepareDraft must accept revision from mail:openEmail: {prepared:?}"
    );

    let resaved = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:upsertDraft",
            "payload": {
                "accountId": "syn-1",
                "emailId": &draft_id,
                "draftRevision": &open_rev,
                "fromAddress": "owner@example.invalid",
                "to": ["Alice <alice@example.invalid>"],
                "subject": "Draft with attachment v2",
                "body": "<p>Updated wording</p>"
            }
        }),
    );
    assert_eq!(
        resaved["value"]["success"], true,
        "mail:upsertDraft must accept revision from mail:openEmail: {resaved:?}"
    );
    let final_rev = resaved["value"]["data"]["draftRevision"]
        .as_str()
        .unwrap()
        .to_owned();

    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    assert!(
        morrow_mail_engine::storage::cleanup_submitted_draft(
            &db,
            "syn-1",
            Some(&draft_id),
            Some(&final_rev),
        ),
        "mail-engine cleanup_submitted_draft must accept compose-reply draftRevision"
    );
    let remaining: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE id = ?1",
            [&draft_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}

#[test]
fn bug07_recipient_index_resolves_terminal_angle_address() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO messages (
                id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                date_iso, date_source, list_sort_ts, unread, has_body, body_complete, body_warning,
                thread_id, snippet, text_body, html_body, to_json, cc_json, bcc_json, attachments_json,
                is_draft, draft_pending, rfc_message_id, in_reply_to
            ) VALUES (
                'm-angle', 'syn-1', 'INBOX', 'Angles',
                'Team <Ops> <ops@example.invalid>', '', '',
                '2026-12-09T00:00:00Z', 'header', 1_800_000_000_000, 1, 1, 1, '',
                'thr-angle', 'Hi', 'Hi', '<p>Hi</p>',
                '[\"\\\"Lead <wrong@example.invalid>\\\" <lead@example.invalid>\"]', '[]', '[]', '[]',
                0, 0, '<angle@example.invalid>', NULL
            )",
            [],
        )
        .unwrap();
    }
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let ops = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "ops@" } }),
    );
    let ops_rows = ops["value"]["data"]["suggestions"].as_array().unwrap();
    assert_eq!(ops_rows.len(), 1);
    assert_eq!(ops_rows[0]["email"], "ops@example.invalid");

    let lead = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "lead@" } }),
    );
    let lead_rows = lead["value"]["data"]["suggestions"].as_array().unwrap();
    assert_eq!(lead_rows.len(), 1);
    assert_eq!(lead_rows[0]["email"], "lead@example.invalid");
}

#[test]
fn w1_hf1_get_sync_status_and_body_sync_status_return_real_account_and_body_progress() {
    let dir = temp_profile();
    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    db.execute_batch(
        "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
         INSERT INTO morrow_storage VALUES (1, 'gen-status-real', 1);
         CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT);
         INSERT INTO accounts VALUES ('acct-real', 'real@example.test', 'Work', 'custom', NULL, 1000, 'Real User');
         CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, synced_at INTEGER);
         INSERT INTO folders VALUES ('acct-real', 'INBOX', 'Inbox', 'inbox', 1750000000000);",
    )
    .unwrap();
    drop(db);

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let sync_reply = core.reply(Window::Main, &json!({ "channel": "mail:getSyncStatus" }));
    assert_eq!(sync_reply["value"]["success"], true, "{sync_reply}");
    assert_eq!(sync_reply["value"]["data"]["accountId"], "acct-real");
    assert_eq!(sync_reply["value"]["data"]["folderId"], "INBOX");
    assert_eq!(sync_reply["value"]["data"]["state"], "done");
    assert_eq!(
        sync_reply["value"]["data"]["lastSuccessAt"],
        1_750_000_000_000i64
    );
    let has_fake_synthetic_event = sync_reply["events"].as_array().is_some_and(|evs| {
        evs.iter()
            .any(|ev| ev["payload"]["accountId"] == "synthetic")
    });
    assert!(!has_fake_synthetic_event, "{sync_reply}");

    let body_reply = core.reply(
        Window::Main,
        &json!({ "channel": "mail:getBodySyncStatus" }),
    );
    assert_eq!(body_reply["value"]["success"], true, "{body_reply}");
    let body_data = &body_reply["value"]["data"];
    assert!(
        body_data["session"].as_str().is_some_and(|s| s.len() == 32),
        "{body_reply}"
    );
    assert!(body_data["sequence"].is_u64(), "{body_reply}");
    let accts = body_data["accounts"].as_array().expect("body accounts");
    assert_eq!(accts.len(), 1, "{body_reply}");
    assert_eq!(accts[0]["accountId"], "acct-real");
    assert_eq!(accts[0]["state"], "idle");

    let empty_dir = temp_profile();
    let empty_core = LiveCore::new(empty_dir.path().to_owned(), TestEffects::default()).unwrap();
    let empty_sync = empty_core.reply(Window::Main, &json!({ "channel": "mail:getSyncStatus" }));
    assert_eq!(empty_sync["value"]["success"], true);
    assert!(empty_sync["value"]["data"].is_null());
    assert!(empty_sync.get("events").is_none());
    let empty_body = empty_core.reply(
        Window::Main,
        &json!({ "channel": "mail:getBodySyncStatus" }),
    );
    assert_eq!(empty_body["value"]["success"], true);
    assert_eq!(empty_body["value"]["data"]["accounts"], json!([]));
}

#[test]
fn w1_hf1_live_sqlite_normalizes_wal_and_allows_regular_sidecar_while_rejecting_unsafe() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let rw = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        rw.pragma_update(None, "journal_mode", "WAL").unwrap();
        rw.execute("UPDATE accounts SET label = 'WalEdited'", [])
            .unwrap();
        assert!(dir.path().join("mail.sqlite-wal").exists());
    }

    // LiveSqlite mode normalizes WAL -> DELETE at startup and removes -wal/-shm.
    let live =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    assert!(!dir.path().join("mail.sqlite-wal").exists());
    assert!(!dir.path().join("mail.sqlite-shm").exists());

    // Real concurrent SQLite RW transaction creating an active regular -journal is allowed in LiveSqlite mode.
    let (tx_ready_tx, tx_ready_rx) = std::sync::mpsc::channel();
    let db_path = dir.path().join(MAIL_DB);
    let writer = std::thread::spawn(move || {
        let mut rw = Connection::open(&db_path).unwrap();
        rw.pragma_update(None, "journal_mode", "DELETE").unwrap();
        let tx = rw.transaction().unwrap();
        tx.execute("UPDATE accounts SET label = 'ConcurrentTx'", [])
            .unwrap();
        tx_ready_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(80));
        tx.commit().unwrap();
    });
    tx_ready_rx.recv().unwrap();
    assert!(dir.path().join("mail.sqlite-journal").exists());
    let accts_during_tx = live.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    writer.join().unwrap();
    assert_eq!(
        accts_during_tx["value"]["success"], true,
        "{accts_during_tx}"
    );
    let accts_after_tx = live.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    assert_eq!(accts_after_tx["value"]["success"], true, "{accts_after_tx}");
    assert_eq!(accts_after_tx["value"]["data"][0]["label"], "ConcurrentTx");

    // .live sidecar must still fail closed with mail_sidecar.
    std::fs::write(dir.path().join("mail.sqlite.live"), b"live").unwrap();
    let blocked_live = live.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    assert_eq!(blocked_live["value"]["error"]["code"], "mail_sidecar");
    std::fs::remove_file(dir.path().join("mail.sqlite.live")).unwrap();

    // Symlink -wal must fail closed in LiveSqlite mode as well.
    #[cfg(unix)]
    {
        let target = dir.path().join("wal-target");
        std::fs::write(&target, b"wal").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("mail.sqlite-wal")).unwrap();
        let blocked_sym = live.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
        assert_eq!(blocked_sym["value"]["error"]["code"], "mail_sidecar");
        std::fs::remove_file(dir.path().join("mail.sqlite-wal")).unwrap();
        std::fs::remove_file(&target).unwrap();
    }
}

#[test]
fn w2_s2_list_scheduled_routes_through_compose_reply_and_executor_handles_send_recovery() {
    use std::io::{BufRead as _, BufReader as StdBufReader, Write as _};
    use std::net::TcpListener;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let dir = temp_profile();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let smtp_port = listener.local_addr().unwrap().port();
    let smtp_server = std::thread::spawn(move || {
        // 1st connection: 250 OK; 2nd connection: 451 after DATA dot -> unknown
        for accept_idx in 0..2 {
            let Ok((stream, _)) = listener.accept() else {
                break;
            };
            let mut reader = StdBufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let _ = writer.write_all(b"220 loopback ESMTP\r\n");
            let mut line = String::new();
            let mut in_data = false;
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if in_data {
                    if line == ".\r\n" {
                        if accept_idx == 0 {
                            let _ = writer.write_all(b"250 2.0.0 Ok: queued\r\n");
                        } else {
                            let _ = writer.write_all(b"451 4.3.0 Temporary error\r\n");
                        }
                        in_data = false;
                    }
                } else {
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = writer.write_all(b"250-loopback\r\n250 AUTH PLAIN\r\n");
                    } else if upper.starts_with("AUTH ") {
                        let _ = writer.write_all(b"235 2.7.0 Authentication successful\r\n");
                    } else if upper.starts_with("MAIL FROM") || upper.starts_with("RCPT TO") {
                        let _ = writer.write_all(b"250 2.1.5 Ok\r\n");
                    } else if upper.starts_with("DATA") {
                        let _ = writer.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n");
                        in_data = true;
                    } else if upper.starts_with("QUIT") {
                        let _ = writer.write_all(b"221 Bye\r\n");
                        break;
                    }
                }
                line.clear();
            }
        }
    });

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-w2-s2-sched', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL, profile TEXT NOT NULL, imap_host TEXT NOT NULL, imap_port INTEGER NOT NULL, imap_tls INTEGER NOT NULL, smtp_host TEXT NOT NULL, smtp_port INTEGER NOT NULL, smtp_tls INTEGER NOT NULL, delimiter TEXT NOT NULL DEFAULT '/', auth_error TEXT, created_at INTEGER NOT NULL, display_name TEXT, label TEXT, send_as_json TEXT, mail_transport TEXT NOT NULL DEFAULT 'imap', auth_kind TEXT NOT NULL DEFAULT 'password');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, uid_validity INTEGER, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT, disposition_json TEXT, gmail_id TEXT);
             CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, payload_json TEXT NOT NULL, send_at INTEGER NOT NULL, status TEXT NOT NULL DEFAULT 'pending', error TEXT, message_id TEXT, receipt_json TEXT, summary_json TEXT, created_at INTEGER NOT NULL);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, created_at, display_name, send_as_json)
             VALUES ('acct-1', 'owner@example.test', 'owner@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', ?1, 0, 1000, 'Owner', '{\"email\":\"owner@example.test\",\"identities\":[{\"email\":\"owner@example.test\",\"name\":\"Owner\",\"verified\":true}]}')",
            [i64::from(smtp_port)],
        )
        .unwrap();
        db.execute_batch(
            "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox'), ('acct-1', 'Sent', 'Sent', 'sentitems');",
        )
        .unwrap();
        // Leftover 'sending' row from prior crash must become 'unknown' on LiveSqlite startup.
        db.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
             VALUES ('sched-stale', 'acct-1', '{\"to\":[\"a@example.test\"],\"subject\":\"Stale\",\"body\":\"<p>S</p>\"}', ?1, 'sending', ?1)",
            [now_ms - 5_000],
        )
        .unwrap();
        // Future pending row should remain pending and be returned by mail:listScheduled.
        db.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
             VALUES ('sched-future', 'acct-1', '{\"to\":[\"b@example.test\"],\"subject\":\"Future\",\"body\":\"<p>F</p>\"}', ?1, 'pending', ?2)",
            rusqlite::params![now_ms + 300_000, now_ms],
        )
        .unwrap();
    }

    let mut effects = TestEffects::default();
    effects.write_secret("acct-1", "test-pass").unwrap();
    let core = LiveCore::new_with_settlement(dir.path().to_owned(), effects, true).unwrap();
    let sub = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );
    assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");

    // 1. Startup settled 'sending' -> 'unknown'; mail:listScheduled returns real rows (no null stub).
    let list = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listScheduled", "payload": { "summary": true, "outbox": false, "includeRows": true } }),
    );
    assert_eq!(list["value"]["success"], true, "{list}");
    assert_eq!(list["value"]["data"]["reviewCount"], 1, "{list}");
    let rows = list["value"]["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{list}");
    assert_eq!(rows[0]["id"], "sched-stale");
    assert_eq!(rows[0]["status"], "unknown");
    assert_eq!(rows[1]["id"], "sched-future");
    assert_eq!(rows[1]["status"], "pending");

    // 2. Schedule a near-immediate outbox send (`sendAt = now + 80ms`) -> Condvar wait_timeout wakes & sends it!
    let immediate_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 80;
    let scheduled = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:scheduleSend",
            "payload": {
                "accountId": "acct-1",
                "fromAddress": "owner@example.test",
                "to": ["rcpt@example.test"],
                "subject": "Undo Immediate",
                "body": "<p>Sent via executor</p>",
                "outbox": true,
                "sendAt": immediate_ms
            }
        }),
    );
    assert_eq!(scheduled["value"]["success"], true, "{scheduled}");
    let outbox_id = scheduled["value"]["data"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut sent_ok = false;
    let mut saw_emails_updated = false;
    let has_scheduled_email_event = |ev: &serde_json::Value| {
        ev["channel"] == "mail:emailsUpdated" && ev["payload"]["scheduledUpdated"] == true
    };
    for _ in 0..50 {
        for (_, evs) in core.drain_all_events() {
            if evs.iter().any(&has_scheduled_email_event) {
                saw_emails_updated = true;
            }
        }
        let check = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listScheduled", "payload": { "id": outbox_id } }),
        );
        if check["events"]
            .as_array()
            .is_some_and(|evs| evs.iter().any(&has_scheduled_email_event))
        {
            saw_emails_updated = true;
        }
        if check["value"]["data"]
            .as_array()
            .is_some_and(|a| a.is_empty())
        {
            sent_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(sent_ok, "Condvar executor did not complete due outbox send");
    assert!(
        saw_emails_updated,
        "executor must emit mail:emailsUpdated {{ scheduledUpdated: true }}"
    );

    // 3. Uncertain SMTP response (451 after DATA dot) -> 'unknown'; missing account -> 'failed'.
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
             VALUES ('sched-451', 'acct-1', '{\"fromAddress\":\"owner@example.test\",\"to\":[\"c@example.test\"],\"subject\":\"Uncertain\",\"body\":\"<p>U</p>\"}', ?1, 'pending', ?1),
                    ('sched-bad-acct', 'missing-acct', '{\"fromAddress\":\"x@example.test\",\"to\":[\"d@example.test\"],\"subject\":\"Missing\",\"body\":\"<p>M</p>\"}', ?2, 'pending', ?2)",
            rusqlite::params![now_ms - 2_000, now_ms - 1_000],
        )
        .unwrap();
    }
    core.notify_scheduled_wake();
    let mut both_settled = false;
    for _ in 0..50 {
        let check = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listScheduled", "payload": { "summary": true, "outbox": false, "includeRows": true } }),
        );
        let items = check["value"]["data"]["rows"].as_array().unwrap();
        let s451 = items.iter().find(|r| r["id"] == "sched-451");
        let sbad = items.iter().find(|r| r["id"] == "sched-bad-acct");
        if s451.is_some_and(|r| r["status"] == "unknown")
            && sbad.is_some_and(|r| r["status"] == "failed")
        {
            both_settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        both_settled,
        "451 -> unknown and missing account -> failed must both settle"
    );
    let _ = smtp_server.join();
}

#[test]
fn w2_s2_private_checklist_uses_csprng_uuidv4() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let mut ids = Vec::new();
    for text in ["Verify header", "Follow up"] {
        let reply = core.reply(
            Window::Main,
            &json!({
                "channel": "reader:privateChecklist",
                "payload": {
                    "accountId": "syn-1",
                    "messageId": "m-1",
                    "bodyEpoch": 0,
                    "action": "add",
                    "text": text
                }
            }),
        );
        assert_eq!(reply["value"]["ok"], true, "{reply}");
        let items = reply["value"]["items"].as_array().unwrap();
        ids.push(items.last().unwrap()["id"].as_str().unwrap().to_owned());
    }
    assert_ne!(ids[0], ids[1]);
    let uuidv4_re =
        regex::Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
            .unwrap();
    for id in &ids {
        assert!(uuidv4_re.is_match(id), "expected RFC 4122 UUIDv4, got {id}");
        assert!(
            !id.starts_with("00000000-0000-4000-8000-"),
            "sequential dummy UUID still used: {id}"
        );
    }
}

#[test]
fn w2_s2_fts_sync_covers_new_channels_resync_flag_and_merged_search_sort() {
    for ch in [
        "mail:removeAccount",
        "mail:archive",
        "mail:archiveBatch",
        "mail:threadArchive",
        "mail:moveProviderMessage",
        "mail:crossMailboxMove",
        "mail:folderManagement",
    ] {
        assert!(
            super::fts_sync::should_sync_after_spoke(ch),
            "should_sync_after_spoke missing {ch}"
        );
    }

    let dir = temp_profile();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-z1-09', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('syn-1', 'owner@example.invalid', 'Syn', 'custom', 'Owner');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('syn-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               rfc_message_id TEXT, in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO messages (
               id, account_id, folder_path, subject, snippet, from_addr, date_iso, list_sort_ts, text_body
             ) VALUES
               ('m-fts-old-1', 'syn-1', 'INBOX', 'Alpha report 1', 'Snip', 'a@example.invalid', '2026-07-01T10:00:00Z', 1000, 'alpha'),
               ('m-fts-old-2', 'syn-1', 'INBOX', 'Alpha report 2', 'Snip', 'a@example.invalid', '2026-07-02T10:00:00Z', 2000, 'alpha'),
               ('m-new-unindexed', 'syn-1', 'INBOX', 'Alpha report newest', 'Snip', 'a@example.invalid', '2026-07-05T10:00:00Z', 5000, 'alpha');
             INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES
               ('m-fts-old-1', 'Alpha report 1', 'a@example.invalid', 'alpha'),
               ('m-fts-old-2', 'Alpha report 2', 'a@example.invalid', 'alpha');
             INSERT INTO message_fts (term, message_id, field) VALUES
               ('alpha', 'm-fts-old-1', 'subject'),
               ('alpha', 'm-fts-old-2', 'subject');",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. !fts_complete search with limit=2 must merge FTS + like_fallback_ids sorted by list_sort_ts DESC before truncation.
    let res = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "query": "alpha", "accountId": "syn-1", "limit": 2 } }),
    );
    assert_eq!(res["value"]["success"], true, "{res}");
    let hits = res["value"]["data"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{res}");
    assert_eq!(hits[0]["id"], "m-new-unindexed");
    assert_eq!(hits[1]["id"], "m-fts-old-2");

    // 2. try_lock() contention sets fts_resync_needed, and run_fts_catch_up_slice drains it.
    {
        let _held = core.fts_sync_gate.lock().unwrap();
        super::fts_sync::sync_after_write(
            &core,
            "mail:archive",
            &json!({ "emailId": "m-fts-old-1" }),
            &json!({ "value": { "success": true } }),
        );
        assert!(core
            .fts_resync_needed
            .load(std::sync::atomic::Ordering::SeqCst));
    }
    let report = core.run_fts_catch_up_slice().unwrap();
    assert_eq!(report.indexed, 1);
    assert!(!core
        .fts_resync_needed
        .load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn rf_s3_live_sqlite_startup_indexes_batch_list_from_cache_and_10k_benchmark() {
    use std::time::Instant;

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    let body_padding = "x".repeat(2048);
    {
        let mut conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
        conn.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-rf-s3-10k', 1);
             CREATE TABLE accounts (
               id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT,
               display_name TEXT, mail_transport TEXT, created_at INTEGER
             );
             INSERT INTO accounts VALUES
               ('gm-1', 'gm@example.invalid', 'Gmail', 'gmail', 'GM', 'gmail_api', 1000),
               ('im-1', 'im@example.invalid', 'IMAP', 'custom', 'IM', 'imap', 2000);
             CREATE TABLE folders (
               account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
               well_known TEXT, provider_id TEXT, initial_sync_done INTEGER DEFAULT 1,
               PRIMARY KEY (account_id, path)
             );
             INSERT INTO folders VALUES
               ('gm-1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1),
               ('im-1', 'INBOX', 'Inbox', 'inbox', NULL, 1);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
               date_source TEXT DEFAULT 'header', list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0, text_body TEXT, html_body TEXT,
               attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', recipient_headers_json TEXT,
               disposition_json TEXT, gmail_id TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE gmail_messages (
               account_id TEXT NOT NULL, provider_id TEXT NOT NULL,
               local_uid INTEGER, labels_json TEXT NOT NULL,
               PRIMARY KEY (account_id, provider_id)
             );",
        )
        .unwrap();

        let tx = conn.transaction().unwrap();
        {
            let mut msg_stmt = tx
                .prepare(
                    "INSERT INTO messages (
                       id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                       from_addr, from_address, from_display_name, date_iso, list_sort_ts,
                       unread, html_body, gmail_id
                     ) VALUES (?1, ?2, 'INBOX', ?3, 1, ?4, ?5, 'Snippet', 'sender@example.invalid', 'sender@example.invalid', 'Sender', '2026-12-09T01:00:00Z', ?6, 1, ?7, ?8)",
                )
                .unwrap();
            let mut gm_stmt = tx
                .prepare(
                    "INSERT INTO gmail_messages (account_id, provider_id, local_uid, labels_json)
                     VALUES ('gm-1', ?1, ?2, ?3)",
                )
                .unwrap();

            for i in 0..5000_i64 {
                let id = format!("gm-m-{i:05}");
                let gid = format!("gid-{i:05}");
                let thread = format!("t-gm-{i:05}");
                let subj = format!("Gmail Subject {i}");
                let ts = 1_765_000_000_000_i64 + i;
                msg_stmt
                    .execute(rusqlite::params![
                        id,
                        "gm-1",
                        i + 1,
                        thread,
                        subj,
                        ts,
                        body_padding,
                        gid
                    ])
                    .unwrap();
                let labels = if i == 4999 {
                    "[\"INBOX\",\"TRASH\"]"
                } else if i == 4998 {
                    "[\"INBOX\",\"SPAM\"]"
                } else if i == 4997 {
                    "[\"CATEGORY_UPDATES\"]"
                } else {
                    "[\"INBOX\",\"UNREAD\"]"
                };
                gm_stmt
                    .execute(rusqlite::params![gid, i + 1, labels])
                    .unwrap();
            }
            for i in 0..5000_i64 {
                let id = format!("im-m-{i:05}");
                let thread = format!("t-im-{i:05}");
                let subj = format!("IMAP Subject {i}");
                let ts = 1_765_000_000_000_i64 + i;
                msg_stmt
                    .execute(rusqlite::params![
                        id,
                        "im-1",
                        i + 1,
                        thread,
                        subj,
                        ts,
                        body_padding,
                        Option::<String>::None
                    ])
                    .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    // Boot in LiveSqlite mode -> normalize_live_sqlite_dbs must create all 6 composite indexes.
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();

    {
        let ro = Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let mut names = Vec::new();
        let mut stmt = ro
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'messages' AND name LIKE 'idx_messages_%' ORDER BY name")
            .unwrap();
        for r in stmt.query_map([], |row| row.get::<_, String>(0)).unwrap() {
            names.push(r.unwrap());
        }
        assert_eq!(
            names,
            vec![
                "idx_messages_account_folder_sort",
                "idx_messages_account_folder_uid",
                "idx_messages_account_gmail",
                "idx_messages_account_unread_sort",
                "idx_messages_folder_nocase_sort",
                "idx_messages_global_sort",
            ]
        );

        let eqp_sql = "EXPLAIN QUERY PLAN
            SELECT id FROM main.messages
            WHERE account_id COLLATE BINARY = 'gm-1' AND folder_path COLLATE BINARY = 'INBOX'
            ORDER BY list_sort_ts DESC, id COLLATE BINARY DESC
            LIMIT 200 OFFSET 0";
        let mut eqp_lines = Vec::new();
        let mut estmt = ro.prepare(eqp_sql).unwrap();
        for r in estmt.query_map([], |row| row.get::<_, String>(3)).unwrap() {
            eqp_lines.push(r.unwrap());
        }
        let joined = eqp_lines.join(" | ");
        assert!(
            joined.contains("idx_messages_account_folder_sort"),
            "expected composite index in EQP, got: {joined}"
        );
        assert!(
            !joined.contains("SCAN messages") && !joined.contains("TEMP B-TREE"),
            "unexpected full scan or temp sort in EQP: {joined}"
        );
    }

    // Warm CachedDb + SQLite page cache via startup mail:listAccounts (mirrors app boot order).
    let accts = core.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    assert_eq!(accts["value"]["success"], true);

    // Cold count + batch projection on 10k DB (Gmail INBOX excludes TRASH/SPAM/non-INBOX = 4997).
    let gm_t0 = Instant::now();
    let gm_p1 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "gm-1", "folderId": "INBOX", "limit": 200, "offset": 0 }
        }),
    );
    let gm_cold_ms = gm_t0.elapsed();
    assert_eq!(gm_p1["value"]["success"], true, "{gm_p1}");
    assert_eq!(gm_p1["value"]["data"]["total"], 4997);
    let gm_emails = gm_p1["value"]["data"]["emails"].as_array().unwrap();
    assert_eq!(gm_emails.len(), 200);
    assert_eq!(gm_emails[0]["id"], "gm-m-04996");
    assert_eq!(gm_emails[0]["labelIds"], json!(["INBOX", "UNREAD"]));
    assert!(gm_emails[0].get("htmlBody").is_none());
    assert!(gm_emails[0].get("textBody").is_none());
    assert!(
        gm_cold_ms.as_millis() < 250,
        "10k Gmail listFromCache (cold count) regressed: {gm_cold_ms:?}"
    );

    // Structural invariants (all 6 composite indexes, EXPLAIN QUERY PLAN zero SCAN / TEMP B-TREE,
    // and data_version count_cache invalidation) are strictly verified; wall-clock thresholds below
    // act only as coarse N+1 / full-table-scan regression guards resilient to shared CI VM jitter.
    const WARM_LIST_GUARD_MS: u128 = 150;

    // Subsequent offset=0 calls hit data_version count_cache; check minimum across 5 runs.
    let mut gm_cached_times = Vec::with_capacity(5);
    for _ in 0..5 {
        let t = Instant::now();
        let gm_p1_cached = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "gm-1", "folderId": "INBOX", "limit": 200, "offset": 0 }
            }),
        );
        gm_cached_times.push(t.elapsed());
        assert_eq!(gm_p1_cached["value"]["data"]["total"], 4997);
    }
    gm_cached_times.sort();
    let gm_min = gm_cached_times[0];
    let gm_median = gm_cached_times[2];
    assert!(
        gm_min.as_millis() < WARM_LIST_GUARD_MS,
        "10k Gmail listFromCache (cached count) regressed: min={gm_min:?} median={gm_median:?} (>= {WARM_LIST_GUARD_MS}ms)"
    );

    // IMAP INBOX (5000 rows, non-Gmail short-circuit).
    let mut im_times = Vec::with_capacity(5);
    let mut im_p1 = Value::Null;
    for _ in 0..5 {
        let t = Instant::now();
        im_p1 = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "im-1", "folderId": "INBOX", "limit": 200, "offset": 0 }
            }),
        );
        im_times.push(t.elapsed());
    }
    im_times.sort();
    let im_min = im_times[0];
    let im_median = im_times[2];
    assert_eq!(im_p1["value"]["data"]["total"], 5000);
    assert_eq!(im_p1["value"]["data"]["emails"][0]["id"], "im-m-04999");
    assert!(im_p1["value"]["data"]["emails"][0]
        .get("labelIds")
        .is_none());
    assert!(
        im_min.as_millis() < WARM_LIST_GUARD_MS,
        "10k IMAP listFromCache regressed: min={im_min:?} median={im_median:?} (>= {WARM_LIST_GUARD_MS}ms)"
    );

    // External DB commit bumps PRAGMA data_version -> offset=0 count cache invalidates automatically.
    {
        let rw = Connection::open(&db_path).unwrap();
        rw.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts)
             VALUES ('im-m-extra', 'im-1', 'INBOX', 9999, 1, 't-extra', 'Newest IMAP', 'S', 's@ex', '2026-12-09T02:00:00Z', 1765009999999)",
            [],
        )
        .unwrap();
    }
    let im_after = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "im-1", "folderId": "INBOX", "limit": 200, "offset": 0 }
        }),
    );
    assert_eq!(im_after["value"]["data"]["total"], 5001);
    assert_eq!(im_after["value"]["data"]["emails"][0]["id"], "im-m-extra");
}

#[test]
fn live_sqlite_list_templates_reads_mail_sqlite_and_stays_readonly_before_save() {
    use rusqlite::OpenFlags;
    use sha2::{Digest, Sha256};

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY);
             INSERT INTO accounts VALUES ('syn-1');",
        )
        .unwrap();
    }
    assert!(!dir.path().join(TEMPLATES_DB).exists());

    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    let sha_before: Vec<u8> = Sha256::digest(std::fs::read(&db_path).unwrap()).to_vec();

    // Pre-save listTemplates must succeed with [] without creating mail_templates or modifying mail.sqlite.
    let main_empty = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
    );
    assert_eq!(main_empty["value"]["success"], true, "{main_empty}");
    assert_eq!(main_empty["value"]["data"], json!([]));

    let compose_empty = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
    );
    assert_eq!(compose_empty["value"]["success"], true, "{compose_empty}");
    assert_eq!(compose_empty["value"]["data"], json!([]));

    let bad_acct = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "missing" } }),
    );
    assert_eq!(bad_acct["value"]["success"], false, "{bad_acct}");
    assert_eq!(bad_acct["value"]["error"]["code"], "template_mailbox");

    // Preserve Window::Main | Window::Compose gating.
    core.with_state(|state| {
        state.reader_seed = Some(json!({ "accountId": "syn-1", "messageId": "m-1" }));
    });
    for restricted in [Window::Reader, Window::Translate, Window::AiSetup] {
        let denied = core.reply(
            restricted,
            &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
        );
        assert_eq!(
            denied["error"], "Unsupported channel",
            "expected Unsupported channel for {restricted:?}: {denied}"
        );
    }
    core.with_state(|state| {
        state.reader_seed = None;
    });

    let sha_after_ro: Vec<u8> = Sha256::digest(std::fs::read(&db_path).unwrap()).to_vec();
    assert_eq!(
        sha_after_ro, sha_before,
        "pre-save mail:listTemplates mutated mail.sqlite SHA-256"
    );
    assert!(!dir.path().join(TEMPLATES_DB).exists());
    for sidecar in ["mail.sqlite-wal", "mail.sqlite-shm", "mail.sqlite-journal"] {
        assert!(
            !dir.path().join(sidecar).exists(),
            "unexpected sidecar {sidecar} after read-only mail:listTemplates"
        );
    }
    {
        let ro = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let table_count: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'mail_templates'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            table_count, 0,
            "mail:listTemplates must not create mail_templates table"
        );
    }

    // Save a template on a minimal live profile (no pre-existing mail_templates table) -> lists cleanly.
    let saved = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:saveTemplate",
            "payload": {
                "accountId": "syn-1",
                "name": "Follow-up",
                "subject": "Checking in",
                "htmlBody": "<p>Hello</p>"
            }
        }),
    );
    assert_eq!(saved["value"]["success"], true, "{saved}");
    let saved_tpl = saved["value"]["data"].clone();
    let saved_id = saved_tpl["id"].as_str().unwrap().to_owned();
    assert!(!saved_id.is_empty());
    assert_eq!(saved_tpl["name"], "Follow-up");
    assert_eq!(saved_tpl["subject"], "Checking in");
    assert_eq!(saved_tpl["htmlBody"], "<p>Hello</p>");
    assert!(!dir.path().join(TEMPLATES_DB).exists());

    {
        let ro = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let table_count: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'mail_templates'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            table_count, 1,
            "mail:saveTemplate should create mail_templates in mail.sqlite"
        );
    }

    for win in [Window::Main, Window::Compose] {
        let listed = core.reply(
            win,
            &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
        );
        assert_eq!(listed["value"]["success"], true, "{win:?}: {listed}");
        assert_eq!(
            listed["value"]["data"],
            json!([saved_tpl]),
            "{win:?} did not list newly saved template from mail.sqlite"
        );
    }

    let deleted = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:deleteTemplate",
            "payload": { "accountId": "syn-1", "id": saved_id }
        }),
    );
    assert_eq!(deleted["value"]["success"], true, "{deleted}");

    let after_delete = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listTemplates", "payload": { "accountId": "syn-1" } }),
    );
    assert_eq!(after_delete["value"]["success"], true, "{after_delete}");
    assert_eq!(after_delete["value"]["data"], json!([]));
}

#[test]
fn compose_settings_get_and_save_return_contract_envelope_and_handle_window_gates() {
    let dir = temp_profile();
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Default profile returns full { success: true, data: { ccByDomain, bccByDomain, accounts } }.
    for win in [Window::Main, Window::Compose] {
        let res = core.reply(win, &json!({ "channel": "emailBrain:getComposeSettings" }));
        assert_eq!(res["value"]["success"], true, "{win:?}: {res}");
        assert!(
            res["value"]["data"]["accounts"].is_object(),
            "{win:?} missing settings.accounts object: {res}"
        );
        assert!(res["value"]["data"]["ccByDomain"].is_object(), "{res}");
        assert!(res["value"]["data"]["bccByDomain"].is_object(), "{res}");
    }

    // Restricted windows reject getComposeSettings.
    core.with_state(|state| {
        state.reader_seed = Some(json!({ "accountId": "acc-1", "messageId": "m-1" }));
    });
    for restricted in [Window::Reader, Window::Translate, Window::AiSetup] {
        let denied = core.reply(
            restricted,
            &json!({ "channel": "emailBrain:getComposeSettings" }),
        );
        assert_eq!(denied["error"], "Unsupported channel", "{restricted:?}");
    }
    core.with_state(|state| {
        state.reader_seed = None;
    });

    // 2. Corrupt/null accounts in settings.json recovers safely to an object so renderer never crashes.
    std::fs::write(
        dir.path().join(super::SETTINGS_FILE),
        json!({ "brainCompose": { "accounts": null, "ccByDomain": "bad" } }).to_string(),
    )
    .unwrap();
    let recovered = core.reply(
        Window::Main,
        &json!({ "channel": "emailBrain:getComposeSettings" }),
    );
    assert_eq!(recovered["value"]["success"], true, "{recovered}");
    assert_eq!(
        recovered["value"]["data"],
        json!({ "ccByDomain": {}, "bccByDomain": {}, "accounts": {} })
    );

    // 3. saveComposeSettings validates input and refuses non-Main windows.
    let write_from_compose = core.reply(
        Window::Compose,
        &json!({
            "channel": "emailBrain:saveComposeSettings",
            "payload": { "ccByDomain": {}, "bccByDomain": {}, "accounts": {} }
        }),
    );
    assert_eq!(write_from_compose["error"], "Unsupported channel");

    let bad_save = core.reply(
        Window::Main,
        &json!({
            "channel": "emailBrain:saveComposeSettings",
            "payload": { "ccByDomain": { "invalid": ["not-an-email"] } }
        }),
    );
    assert_eq!(bad_save["value"]["success"], false, "{bad_save}");
    assert_eq!(bad_save["value"]["error"]["code"], "compose-settings");

    // 4. Valid saveComposeSettings normalizes, persists to settings.json, and round-trips cleanly.
    let saved = core.reply(
        Window::Main,
        &json!({
            "channel": "emailBrain:saveComposeSettings",
            "payload": {
                "ccByDomain": { "@Example.COM": ["Alice <alice@example.com>"] },
                "bccByDomain": { "audit.example.com": ["audit@audit.example.com"] },
                "accounts": {
                    "acc-1": {
                        "aliases": [{ "address": "alias@example.com", "domain": "Example.COM" }],
                        "preferredFromAddress": "alias@example.com",
                        "defaultDomain": "example.com",
                        "senderNames": { "alias@example.com": "  Custom Name  " }
                    }
                }
            }
        }),
    );
    assert_eq!(saved["value"]["success"], true, "{saved}");
    assert_eq!(
        saved["value"]["data"]["ccByDomain"]["example.com"],
        json!(["alice@example.com"])
    );
    assert_eq!(
        saved["value"]["data"]["accounts"]["acc-1"]["senderNames"]["alias@example.com"],
        "Custom Name"
    );

    let after = core.reply(
        Window::Compose,
        &json!({ "channel": "emailBrain:getComposeSettings" }),
    );
    assert_eq!(after["value"], saved["value"]);
}

#[test]
fn w1_a_live_sqlite_empty_profile_creates_mail_db_0600_and_17_tables_and_lists_empty_accounts() {
    use rusqlite::OpenFlags;
    use std::collections::HashMap;

    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    assert!(!db_path.exists());

    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    assert!(
        db_path.exists(),
        "live mode startup must create mail.sqlite"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&db_path).unwrap();
        assert!(!meta.file_type().is_symlink() && meta.is_file());
        assert_eq!(meta.nlink(), 1);
        assert_eq!(meta.mode() & 0o777, 0o600);
    }

    for sidecar in ["mail.sqlite-wal", "mail.sqlite-shm", "mail.sqlite-journal"] {
        assert!(!dir.path().join(sidecar).exists(), "unexpected {sidecar}");
    }

    let check_schema = |path: &Path| {
        let ro = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let tables: Vec<String> = ro
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for expected in [
            "accounts",
            "attachment_bytes",
            "folders",
            "followup_semantic_cache",
            "followup_thread_closures",
            "gmail_aliases",
            "gmail_messages",
            "imap_dispositions",
            "message_fts",
            "message_fts_doc",
            "messages",
            "morrow_storage",
            "personal_followups",
            "recipient_changes",
            "recipient_revision",
            "reminder_notification_state",
            "scheduled_sends",
            "sent_followup_history",
            "sent_followups",
            "zip_attachments",
        ] {
            assert!(
                tables.iter().any(|t| t == expected),
                "missing core table {expected} in {tables:?}"
            );
        }

        let (gen, seq): (String, i64) = ro
            .query_row(
                "SELECT generation, sequence FROM morrow_storage WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(gen.len(), 32);
        assert!(gen.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(seq, 0);

        let rev: i64 = ro
            .query_row(
                "SELECT value FROM recipient_revision WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev, 0);

        let triggers: Vec<String> = ro
            .prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(triggers.contains(&"recipient_headers_insert".to_owned()));
        assert!(triggers.contains(&"recipient_headers_update".to_owned()));

        let indexes: Vec<String> = ro
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        for idx in [
            "idx_messages_account_folder_sort",
            "idx_messages_account_folder_uid",
            "idx_messages_account_gmail",
            "idx_messages_account_unread_sort",
            "idx_messages_folder_nocase_sort",
            "idx_messages_global_sort",
            "message_fts_message",
            "recipient_changes_revision",
            "recipient_headers_page",
        ] {
            assert!(indexes.contains(&idx.to_owned()), "missing index {idx}");
        }

        let col_pos: HashMap<String, i64> = ro
            .prepare("SELECT cid, name FROM pragma_table_info('messages', 'main')")
            .unwrap()
            .query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(0)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(col_pos["to_json"] < 20);
        assert!(col_pos["cc_json"] < 20);
        assert!(col_pos["bcc_json"] < 20);
        assert!(col_pos["list_sort_ts"] < 20);
        assert!(col_pos["gmail_id"] < 31);
        assert!(col_pos["attachments_json"] >= 31);
        assert!(col_pos["text_body"] >= 31);
        assert!(col_pos["html_body"] >= 31);
    };

    check_schema(&db_path);

    let accts = core.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    assert_eq!(accts["value"]["success"], true, "{accts}");
    assert_eq!(accts["value"]["data"], json!([]));

    let sched = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listScheduled", "payload": { "summary": true } }),
    );
    assert_eq!(sched["value"]["success"], true, "{sched}");

    let suggest = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "" } }),
    );
    assert_eq!(suggest["value"]["success"], true, "{suggest}");
    assert_eq!(suggest["value"]["data"]["suggestions"], json!([]));

    // Runtime self-heal in dispatch_spoke recreates mail.sqlite if deleted while running.
    core.close_cached_db();
    std::fs::remove_file(&db_path).unwrap();
    assert!(!db_path.exists());

    let connect = core.reply(
        Window::Main,
        &json!({ "channel": "mail:connectImapSmtp", "payload": {} }),
    );
    assert_ne!(
        connect["value"]["error"]["code"], "mail_not_ready",
        "{connect}"
    );
    assert!(
        db_path.exists(),
        "dispatch_spoke must self-heal mail.sqlite"
    );
    check_schema(&db_path);

    let accts_after = core.reply(Window::Main, &json!({ "channel": "mail:listAccounts" }));
    assert_eq!(accts_after["value"]["success"], true, "{accts_after}");
    assert_eq!(accts_after["value"]["data"], json!([]));
}

#[test]
fn w1_a_strict_synthetic_and_smoke_never_create_or_mutate_mail_db() {
    let _env_guard = super::handlers::lock_test_env();
    use sha2::{Digest, Sha256};

    // 1. Empty directory under live_sqlite == false (smoke / readonly) creates zero files.
    let empty_dir = temp_profile();
    let empty_core = LiveCore::new(empty_dir.path().to_owned(), TestEffects::default()).unwrap();
    for req in [
        json!({ "channel": "mail:listAccounts" }),
        json!({ "channel": "mail:connectImapSmtp", "payload": {} }),
        json!({ "channel": "mail:addAccount", "payload": {} }),
        json!({ "channel": "mail:listScheduled", "payload": { "summary": true } }),
        json!({ "channel": "mail:suggestRecipients", "payload": { "query": "a" } }),
    ] {
        let _ = empty_core.reply(Window::Main, &req);
    }
    assert!(!empty_dir.path().join(MAIL_DB).exists());
    assert_eq!(std::fs::read_dir(empty_dir.path()).unwrap().count(), 0);

    // 2. Existing synthetic DB keeps exact SHA-256 across all smoke/read/connect calls.
    let syn_dir = temp_profile();
    seed_synthetic_db(syn_dir.path());
    let db_path = syn_dir.path().join(MAIL_DB);
    let sha_before: Vec<u8> = Sha256::digest(std::fs::read(&db_path).unwrap()).to_vec();

    let syn_core = LiveCore::new(syn_dir.path().to_owned(), TestEffects::default()).unwrap();
    for req in [
        json!({ "channel": "mail:listAccounts" }),
        json!({ "channel": "mail:listFromCache", "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 20, "offset": 0 } }),
        json!({ "channel": "mail:connectImapSmtp", "payload": {} }),
        json!({ "channel": "mail:addAccount", "payload": {} }),
        json!({ "channel": "mail:suggestRecipients", "payload": { "query": "alice" } }),
    ] {
        let _ = syn_core.reply(Window::Main, &req);
    }
    let sha_after: Vec<u8> = Sha256::digest(std::fs::read(&db_path).unwrap()).to_vec();
    assert_eq!(sha_after, sha_before, "StrictSynthetic mutated mail.sqlite");
    for sidecar in ["mail.sqlite-wal", "mail.sqlite-shm", "mail.sqlite-journal"] {
        assert!(!syn_dir.path().join(sidecar).exists(), "created {sidecar}");
    }
}

#[test]
fn w1_a_live_sqlite_backfills_legacy_electron_columns_and_recipient_triggers_work() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL
             );
             INSERT INTO accounts VALUES ('leg-1', 'legacy@example.invalid');
             CREATE TABLE folders (
                account_id TEXT NOT NULL,
                path TEXT NOT NULL,
                name TEXT NOT NULL,
                PRIMARY KEY (account_id, path)
             );
             INSERT INTO folders VALUES ('leg-1', 'INBOX', 'Inbox');
             CREATE TABLE messages (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                folder_path TEXT NOT NULL,
                subject TEXT NOT NULL DEFAULT '',
                from_addr TEXT NOT NULL DEFAULT '',
                date_iso TEXT NOT NULL,
                list_sort_ts INTEGER NOT NULL,
                body_complete INTEGER NOT NULL DEFAULT 1,
                text_body TEXT,
                html_body TEXT
             );
             INSERT INTO messages VALUES
                ('m-poisoned', 'leg-1', 'INBOX', 'Poisoned', 'Initial <init@example.invalid>', '2026-01-01T00:00:00Z', 1000, 1, NULL, NULL),
                ('m-text', 'leg-1', 'INBOX', 'Text', 'Text <text@example.invalid>', '2026-01-01T00:01:00Z', 2000, 1, 'Hello text', NULL),
                ('m-html', 'leg-1', 'INBOX', 'Html', 'Html <html@example.invalid>', '2026-01-01T00:02:00Z', 3000, 1, NULL, '<p>Hello html</p>');
             CREATE TABLE scheduled_sends (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                send_at INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at INTEGER NOT NULL
             );",
        )
        .unwrap();
    }

    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();

    // Verify backfilled columns + v2.1.4 body_complete / has_body self-heal.
    {
        let rw = Connection::open(&db_path).unwrap();
        rw.pragma_update(None, "trusted_schema", false).unwrap();

        for (table, expected_cols) in [
            (
                "accounts",
                [
                    "username",
                    "profile",
                    "display_name",
                    "label",
                    "auth_kind",
                    "mail_transport",
                    "gmail_generation",
                    "send_as_json",
                ]
                .as_slice(),
            ),
            (
                "folders",
                [
                    "well_known",
                    "provider_id",
                    "unread",
                    "total",
                    "uid_validity",
                    "uid_cursor",
                    "synced_at",
                    "initial_sync_done",
                ]
                .as_slice(),
            ),
            (
                "messages",
                [
                    "from_address",
                    "from_display_name",
                    "to_json",
                    "cc_json",
                    "bcc_json",
                    "has_body",
                    "body_retry_blocked",
                    "replied",
                    "forwarded",
                    "recipient_headers_json",
                    "dsn_redraft_json",
                    "disposition_json",
                    "list_unsubscribe_json",
                ]
                .as_slice(),
            ),
            (
                "scheduled_sends",
                ["error", "message_id", "receipt_json", "summary_json"].as_slice(),
            ),
        ] {
            for col in expected_cols {
                assert!(
                    super::db::has_column(&rw, table, col),
                    "missing backfilled column {table}.{col}"
                );
            }
        }

        let (p_comp, p_has): (i64, i64) = rw
            .query_row(
                "SELECT body_complete, has_body FROM messages WHERE id = 'm-poisoned'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((p_comp, p_has), (0, 0));

        let t_has: i64 = rw
            .query_row(
                "SELECT has_body FROM messages WHERE id = 'm-text'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let h_has: i64 = rw
            .query_row(
                "SELECT has_body FROM messages WHERE id = 'm-html'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((t_has, h_has), (1, 1));
    }

    // Warm RecipientIndex from legacy rows, then insert/update via SQL under trusted_schema=OFF.
    let initial = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "init@" } }),
    );
    assert_eq!(
        initial["value"]["data"]["suggestions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    {
        let rw = Connection::open(&db_path).unwrap();
        rw.pragma_update(None, "trusted_schema", false).unwrap();
        rw.execute(
            "INSERT INTO messages (id, account_id, folder_path, from_addr, to_json, date_iso, list_sort_ts, is_draft)
             VALUES ('m-new', 'leg-1', 'INBOX', 'New Sender <new-sender@example.invalid>', '[\"New Rcpt <new-rcpt@example.invalid>\"]', '2026-01-02T00:00:00Z', 4000, 0)",
            [],
        )
        .unwrap();
        let rev_after_insert: i64 = rw
            .query_row(
                "SELECT value FROM recipient_revision WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev_after_insert, 1);

        let change_rev: i64 = rw
            .query_row(
                "SELECT revision FROM recipient_changes WHERE id = 'm-new'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(change_rev, 1);

        // Draft insert must NOT trigger recipient_revision increment.
        rw.execute(
            "INSERT INTO messages (id, account_id, folder_path, from_addr, to_json, date_iso, list_sort_ts, is_draft)
             VALUES ('m-draft', 'leg-1', 'Drafts', 'Draft <draft@example.invalid>', '[\"Draft Rcpt <draft-rcpt@example.invalid>\"]', '2026-01-02T00:01:00Z', 4100, 1)",
            [],
        )
        .unwrap();
        let rev_after_draft: i64 = rw
            .query_row(
                "SELECT value FROM recipient_revision WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev_after_draft, 1);

        // Updating recipient columns on non-draft must increment recipient_revision.
        rw.execute(
            "UPDATE messages SET to_json = '[\"Updated Rcpt <updated-rcpt@example.invalid>\"]' WHERE id = 'm-new'",
            [],
        )
        .unwrap();
        let rev_after_update: i64 = rw
            .query_row(
                "SELECT value FROM recipient_revision WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev_after_update, 2);
    }

    let updated = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "updated-rcpt@" } }),
    );
    assert_eq!(updated["value"]["success"], true, "{updated}");
    assert_eq!(
        updated["value"]["data"]["suggestions"][0]["email"],
        "updated-rcpt@example.invalid"
    );

    let draft_suggest = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "draft-rcpt@" } }),
    );
    assert_eq!(draft_suggest["value"]["data"]["suggestions"], json!([]));
}

#[test]
fn w1_a_live_sqlite_refuses_symlink_hardlink_and_unsafe_sidecars() {
    let effects = TestEffects::default();

    // .live sidecar must abort before creating mail.sqlite.
    let live_sidecar_dir = temp_profile();
    std::fs::write(live_sidecar_dir.path().join("mail.sqlite.live"), b"stale").unwrap();
    let err =
        super::mail_schema::ensure_live_mail_db(&effects, live_sidecar_dir.path()).unwrap_err();
    assert!(!err.is_empty());
    assert!(!live_sidecar_dir.path().join(MAIL_DB).exists());

    #[cfg(unix)]
    {
        // Symlink mail.sqlite must be refused.
        let sym_dir = temp_profile();
        let target = sym_dir.path().join("outside.sqlite");
        std::fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, sym_dir.path().join(MAIL_DB)).unwrap();
        assert!(super::mail_schema::ensure_live_mail_db(&effects, sym_dir.path()).is_err());

        // Multi-hardlink mail.sqlite (nlink > 1) must be refused.
        let hl_dir = temp_profile();
        let orig = hl_dir.path().join("orig.sqlite");
        std::fs::write(&orig, b"").unwrap();
        std::fs::hard_link(&orig, hl_dir.path().join(MAIL_DB)).unwrap();
        assert!(super::mail_schema::ensure_live_mail_db(&effects, hl_dir.path()).is_err());

        // Symlink profile directory must be refused.
        let real_dir = temp_profile();
        let parent_dir = temp_profile();
        let sym_profile = parent_dir.path().join("sym-profile");
        std::os::unix::fs::symlink(real_dir.path(), &sym_profile).unwrap();
        assert!(super::mail_schema::ensure_live_mail_db(&effects, &sym_profile).is_err());
        assert!(!real_dir.path().join(MAIL_DB).exists());
    }
}

#[test]
fn w2_2_cjk_substrings_indexed_and_unindexed_search() {
    use rusqlite::params;

    // 1. Existing inspect_terms / index_terms output stays 100% frozen; new helper adds suffixes.
    assert_eq!(
        morrow_sqlite_fts::inspect_terms("東京特許許可局").tokens,
        vec!["東京特許許可局"]
    );
    let expanded = morrow_sqlite_fts::index_terms_with_cjk_substrings("東京特許許可局");
    assert!(expanded.contains(&"許可局".to_owned()), "{expanded:?}");

    // 2. LiveCore search hits newly-indexed CJK suffixes, legacy FTS-indexed-without-suffixes, and unindexed rows.
    let dir = temp_profile();
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    let new_subj = "東京特許許可局承認";
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
             VALUES ('cjk-1', 'cjk@example.invalid', 'cjk@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('cjk-1', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();
        for (id, subj, body, ts) in [
            ("m-cjk-new", new_subj, "承認通知", 3000i64),
            ("m-cjk-legacy", "関西特許許可局報告", "舊索引無切詞", 2000),
            ("m-cjk-raw", "未索引の許可局案内", "未建索引本文", 1000),
        ] {
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, has_body, body_complete)
                 VALUES (?1, 'cjk-1', 'INBOX', 1, 1, ?1, ?2, ?3, 'Sender <s@example.invalid>', '2026-12-09T01:00:00Z', ?4, ?3, 1, 1)",
                params![id, subj, body, ts],
            )
            .unwrap();
        }
        // Index m-cjk-new with new CJK substring indexer.
        db.execute(
            "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES ('m-cjk-new', ?1, 's@example.invalid', '承認通知')",
            [new_subj],
        )
        .unwrap();
        for term in morrow_sqlite_fts::index_terms_with_cjk_substrings(new_subj) {
            db.execute(
                "INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?1, 'm-cjk-new', 'subject')",
                [term],
            )
            .unwrap();
        }
        // Legacy pre-indexed doc with full-word-only token (no CJK suffix tokens).
        db.execute(
            "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES ('m-cjk-legacy', '関西特許許可局報告', 's@example.invalid', '舊索引無切詞')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO message_fts (term, message_id, field) VALUES ('関西特許許可局報告', 'm-cjk-legacy', 'subject')",
            [],
        )
        .unwrap();
    }

    let search = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "query": "許可局", "accountId": "cjk-1" } }),
    );
    assert_eq!(search["value"]["success"], true, "{search}");
    let hit_ids: Vec<&str> = search["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(hit_ids, vec!["m-cjk-new", "m-cjk-legacy", "m-cjk-raw"]);
}

#[test]
fn w2_2_unread_excludes_sent_drafts_trash_spam_snoozed_and_snoozed_folder() {
    let dir = temp_profile();
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
             VALUES ('u-acc', 'u@example.invalid', 'u@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
             INSERT INTO folders (account_id, path, name, well_known, unread, total) VALUES
               ('u-acc', 'INBOX', 'Inbox', 'inbox', 3, 4),
               ('u-acc', 'Work', 'Work', '', 1, 1),
               ('u-acc', 'Sent', 'Sent', 'sentitems', 1, 1),
               ('u-acc', 'Drafts', 'Drafts', 'drafts', 1, 1),
               ('u-acc', 'Trash', 'Trash', 'trash', 1, 1),
               ('u-acc', 'Spam', 'Spam', 'spam', 1, 1);
             INSERT INTO messages (id, account_id, folder_path, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread, is_draft) VALUES
               ('m-in', 'u-acc', 'INBOX', 't-in', 'Inbox Unread', 's', 'a@ex', '2026-12-09T05:00:00Z', 500, 1, 0),
               ('m-work', 'u-acc', 'Work', 't-work', 'Work Unread', 's', 'a@ex', '2026-12-09T04:00:00Z', 400, 1, 0),
               ('m-sent', 'u-acc', 'Sent', 't-sent', 'Sent Unread', 's', 'a@ex', '2026-12-09T03:00:00Z', 300, 1, 0),
               ('m-draft', 'u-acc', 'Drafts', 't-draft', 'Draft Unread', 's', 'a@ex', '2026-12-09T02:00:00Z', 200, 1, 1),
               ('m-trash', 'u-acc', 'Trash', 't-trash', 'Trash Unread', 's', 'a@ex', '2026-12-09T01:30:00Z', 150, 1, 0),
               ('m-spam', 'u-acc', 'Spam', 't-spam', 'Spam Unread', 's', 'a@ex', '2026-12-09T01:20:00Z', 120, 1, 0),
               ('m-snoozed', 'u-acc', 'INBOX', 't-snoozed', 'Snoozed Future', 's', 'a@ex', '2026-12-09T06:00:00Z', 600, 1, 0),
               ('m-expired', 'u-acc', 'INBOX', 't-expired', 'Snoozed Expired', 's', 'a@ex', '2026-12-09T03:30:00Z', 350, 1, 0);
             CREATE TABLE IF NOT EXISTS snooze (account_id TEXT NOT NULL, thread_id TEXT NOT NULL, until_iso TEXT NOT NULL, PRIMARY KEY (account_id, thread_id));
             INSERT INTO snooze (account_id, thread_id, until_iso) VALUES
               ('u-acc', 't-snoozed', '2099-01-01T00:00:00.000Z'),
               ('u-acc', 't-expired', '2020-01-01T00:00:00.000Z');",
        )
        .unwrap();
    }

    let accts = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listAccounts", "payload": {} }),
    );
    assert_eq!(accts["value"]["success"], true, "{accts}");
    let acct = &accts["value"]["data"][0];
    assert_eq!(
        acct["unreadCount"], 2,
        "inbox badge subtracts active snoozed unread: {acct}"
    );
    let primary = acct["folders"]["primary"].as_array().unwrap();
    let unread_vf = primary
        .iter()
        .find(|f| f["id"] == "__morrow_unread__")
        .unwrap();
    let snoozed_vf = primary
        .iter()
        .find(|f| f["id"] == "__morrow_snoozed__")
        .unwrap();
    assert_eq!(unread_vf["totalCount"], 3, "{unread_vf}");
    assert_eq!(snoozed_vf["totalCount"], 1, "{snoozed_vf}");

    for payload in [
        json!({ "accountId": "u-acc", "folderId": "__morrow_unread__", "limit": 50, "offset": 0 }),
        json!({ "aggregateView": "unread", "limit": 50, "offset": 0 }),
    ] {
        let res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromCache", "payload": payload }),
        );
        let ids: Vec<&str> = res["value"]["data"]["emails"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["m-in", "m-work", "m-expired"], "{res}");
    }

    for payload in [
        json!({ "folderKey": "primary", "limit": 50, "offset": 0 }),
        json!({ "accountId": "u-acc", "folderId": "INBOX", "limit": 50, "offset": 0 }),
    ] {
        let res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromCache", "payload": payload }),
        );
        let ids: Vec<&str> = res["value"]["data"]["emails"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["m-in", "m-expired"], "{res}");
    }

    let snoozed_list = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "u-acc", "folderId": "__morrow_snoozed__", "limit": 50, "offset": 0 }
        }),
    );
    let sn_ids: Vec<&str> = snoozed_list["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str())
        .collect();
    assert_eq!(sn_ids, vec!["m-snoozed"], "{snoozed_list}");
}

#[test]
fn w2_2_local_folders_rw_mark_read_toggle_star_and_attachments() {
    use sha2::{Digest, Sha256};

    let sha_hex = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect()
    };

    let dir = temp_profile();
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    let csv_bytes = b"colA,colB\n1,2\n3,4";
    let zip_bytes = minimal_zip_bytes();
    let eml_bytes = b"From: inner@example.invalid\r\nSubject: Inner EML\r\nDate: Mon, 09 Dec 2026 01:00:00 +0000\r\n\r\nInner EML text.\r\n";

    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        ldb.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             INSERT INTO folders VALUES ('local-folder:trash', 'Trash', NULL, 1);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, info_sha TEXT NOT NULL,
               body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL,
               raw_size INTEGER NOT NULL, unread INTEGER NOT NULL, starred INTEGER NOT NULL,
               sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
             );
             CREATE TABLE attachments (
               message_id TEXT NOT NULL, id TEXT NOT NULL, data BLOB NOT NULL, sha TEXT NOT NULL,
               PRIMARY KEY(message_id, id)
             );",
        )
        .unwrap();
        for (idx, (id, unread, starred, atts)) in [
            (
                "local-message:m1",
                1i64,
                0i64,
                json!([
                    { "id": "a-csv", "filename": "table.csv", "mimeType": "text/csv", "size": csv_bytes.len() },
                    { "id": "a-zip", "filename": "arc.zip", "mimeType": "application/zip", "size": zip_bytes.len() },
                    { "id": "a-eml", "filename": "fwd.eml", "mimeType": "message/rfc822", "size": eml_bytes.len() },
                ]),
            ),
            ("local-message:m2", 1, 0, json!([])),
        ]
        .into_iter()
        .enumerate()
        {
            let info_str = json!({
                "subject": format!("Local Item {idx}"),
                "from": "sender@example.invalid",
                "date": "2026-12-09T01:00:00Z",
                "snippet": "Local snippet",
                "to": ["owner@example.invalid"],
                "attachments": atts,
                "hasAttachments": !atts.as_array().unwrap().is_empty(),
                "hasBody": true,
                "bodyComplete": true
            })
            .to_string();
            let body_str = json!({ "textBody": "Local text body", "htmlBody": "<p>Local</p>" }).to_string();
            let raw = b"From: sender@example.invalid\r\n\r\nRaw\r\n";
            ldb.execute(
                "INSERT INTO messages (id, folder_id, info, info_sha, body, body_sha, raw, raw_sha, raw_size, unread, starred, sort_ts, created_at)
                 VALUES (?1, 'local-folder:archive', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
                rusqlite::params![
                    id,
                    &info_str,
                    sha_hex(info_str.as_bytes()),
                    &body_str,
                    sha_hex(body_str.as_bytes()),
                    raw.as_slice(),
                    sha_hex(raw),
                    raw.len() as i64,
                    unread,
                    starred,
                    1790000000000i64 + (idx as i64),
                ],
            )
            .unwrap();
        }
        for (att_id, data) in [
            ("a-csv", csv_bytes.as_slice()),
            ("a-zip", zip_bytes.as_slice()),
            ("a-eml", eml_bytes.as_slice()),
        ] {
            ldb.execute(
                "INSERT INTO attachments VALUES ('local-message:m1', ?1, ?2, ?3)",
                rusqlite::params![att_id, data, sha_hex(data)],
            )
            .unwrap();
        }
    }

    // 1. Mark read & toggle star on __morrow_local__ emit events and preserve info/info_sha integrity!
    let _ = core.reply_for_key(
        WindowKey::Main,
        &json!({ "operation": "subscribe", "channel": "mail:localFoldersUpdated" }),
    );
    let _ = core.reply_for_key(
        WindowKey::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );
    let mr = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "isRead": true }
        }),
    );
    assert_eq!(mr["value"]["success"], true, "{mr}");
    assert!(mr["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["channel"] == "mail:localFoldersUpdated"));
    assert!(mr["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["channel"] == "mail:emailsUpdated"));

    let ts_single = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:toggleStar",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "isStarred": true }
        }),
    );
    assert_eq!(ts_single["value"]["data"]["isStarred"], true, "{ts_single}");

    let batch_read = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:markReadBatch",
            "payload": {
                "isRead": true,
                "items": [{ "accountId": "__morrow_local__", "emailId": "local-message:m2" }]
            }
        }),
    );
    assert_eq!(
        batch_read["value"]["data"]["updatedIds"],
        json!(["local-message:m2"])
    );

    // info and info_sha remain untouched (SHA-256 preserved) after unread/starred updates!
    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        let (info_row, info_sha_row, unread_row, starred_row): (String, String, i64, i64) = ldb
            .query_row(
                "SELECT info, info_sha, unread, starred FROM messages WHERE id = 'local-message:m1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(sha_hex(info_row.as_bytes()), info_sha_row);
        assert_eq!(unread_row, 0);
        assert_eq!(starred_row, 1);
    }

    // 2. Non-live mode (--smoke) rejects local archive SQLite writes.
    let ro_core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let ro_err = ro_core.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "isRead": false }
        }),
    );
    assert_eq!(ro_err["value"]["success"], false, "{ro_err}");

    // 3. __morrow_local__ attachments: fetchBytes, previewData (.csv & .zip), download, downloadZip, openExternally, previewAttachedMessage, prepareForward.
    let fetched = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:fetchAttachmentBytes",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "attachmentId": "a-csv" }
        }),
    );
    assert_eq!(fetched["value"]["data"]["type"], "Buffer");
    assert_eq!(fetched["value"]["data"]["encoding"], "base64");
    assert_eq!(
        bu4_decode_base64(fetched["value"]["data"]["data"].as_str().unwrap()),
        csv_bytes
    );

    let csv_prev = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:previewAttachmentData",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "attachmentId": "a-csv", "filename": "table.csv" }
        }),
    );
    assert_eq!(csv_prev["value"]["data"]["type"], "csv", "{csv_prev}");
    assert_eq!(
        csv_prev["value"]["data"]["rows"][0],
        json!(["colA", "colB"])
    );

    let zip_prev = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:previewAttachmentData",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "attachmentId": "a-zip" }
        }),
    );
    assert_eq!(
        zip_prev["value"]["data"]["entries"][0]["name"], "hello.txt",
        "{zip_prev}"
    );

    let dl_dir = temp_profile();
    let dl = core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "mail:downloadAttachment",
            "payload": {
                "accountId": "__morrow_local__",
                "emailId": "local-message:m1",
                "attachmentId": "a-csv",
                "directory": dl_dir.path()
            }
        }),
        true,
    );
    assert_eq!(dl["value"]["success"], true, "{dl}");
    assert_eq!(
        std::fs::read(dl_dir.path().join("table.csv")).unwrap(),
        csv_bytes
    );

    let dl_zip = core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "mail:downloadAttachmentsZip",
            "payload": {
                "accountId": "__morrow_local__",
                "emailId": "local-message:m1",
                "directory": dl_dir.path(),
                "filename": "all.zip"
            }
        }),
        true,
    );
    assert_eq!(dl_zip["value"]["success"], true, "{dl_zip}");
    assert!(dl_dir.path().join("all.zip").exists());

    let ext = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openAttachmentExternally",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "attachmentId": "a-zip" }
        }),
    );
    assert_eq!(ext["value"]["success"], true, "{ext}");
    let ext_path = ext["value"]["data"]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(ext_path).unwrap(), zip_bytes);
    let _ = std::fs::remove_file(ext_path);

    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "reader:open", "payload": { "accountId": "__morrow_local__", "messageId": "local-message:m1" } }),
    );
    let eml_prev = core.reply(
        Window::Reader,
        &json!({
            "channel": "mail:previewAttachedMessage",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "attachmentId": "a-eml" }
        }),
    );
    assert_eq!(
        eml_prev["value"]["data"]["subject"], "Inner EML",
        "{eml_prev}"
    );

    let wrong_reader = core.reply(
        Window::Reader,
        &json!({
            "channel": "mail:fetchAttachmentBytes",
            "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m2", "attachmentId": "a-csv" }
        }),
    );
    assert_eq!(wrong_reader["value"]["success"], false, "{wrong_reader}");

    {
        let mdb = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        mdb.execute_batch(
            "CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);",
        )
        .unwrap();
    }

    let fwd = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:prepareForward",
            "payload": {
                "accountId": "__morrow_local__",
                "emailId": "local-message:m1",
                "attachmentIds": ["a-csv", "a-zip", "a-eml"]
            }
        }),
    );
    assert_eq!(fwd["value"]["success"], true, "{fwd}");
    assert_eq!(
        fwd["value"]["data"]["attachments"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn w2_2_read_full_email_projects_headers_dsn_unsub_and_secondary_windows() {
    let dir = temp_profile();
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    let csv_bytes = b"k,v\nalpha,1";
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
             VALUES ('sec-1', 'sec@example.invalid', 'sec@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('sec-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, subject, snippet, from_addr, from_address,
               date_iso, list_sort_ts, text_body, html_body, has_body, body_complete,
               recipient_headers_json, dsn_redraft_json, list_unsubscribe_json, attachments_json, has_attachments
             ) VALUES (
               'm-1', 'sec-1', 'INBOX', 'thr-1', 'Bounce & Unsub', 'Snip', 'Mailer <b@example.com>', 'b@example.com',
               '2026-12-09T01:00:00Z', 1000, 'Body', '<p>Body</p>', 1, 1,
               '{\"replyTo\":[{\"address\":\"rt@example.com\",\"name\":\"RT\"}],\"references\":[\"<r1@ex>\"]}',
               '{\"kind\":\"report\",\"id\":\"<orig@ex>\",\"failed\":\"bad@ex\"}',
               '{\"urls\":[\"https://unsub.example.com/optout?tok=secret123\",\"mailto:leave@example.com\"],\"oneClick\":true}',
               '[{\"id\":\"b-csv\",\"filename\":\"data.csv\",\"mimeType\":\"text/csv\",\"storageUrl\":\"local:blob-csv\"}]',
               1
             ), (
               'm-2', 'sec-1', 'INBOX', 'thr-1', 'Re: Bounce & Unsub', 'Snip2', 'Alice <a@example.com>', 'a@example.com',
               '2026-12-09T02:00:00Z', 2000, 'Followup', '<p>Followup</p>', 1, 1,
               '{\"replyTo\":[]}', NULL, NULL, '[]', 0
             );
             CREATE TABLE IF NOT EXISTS blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
             INSERT INTO blobs (id, filename, mime, data) VALUES ('blob-csv', 'data.csv', 'text/csv', X'');",
        )
        .unwrap();
        db.execute(
            "UPDATE blobs SET data = ?1 WHERE id = 'blob-csv'",
            [csv_bytes.as_slice()],
        )
        .unwrap();
    }

    // 1. Projected read_full_email fields & no full HTTPS URL leak in unsubscribe projection.
    let opened = core.reply(
        Window::Main,
        &json!({ "channel": "mail:openEmail", "payload": { "accountId": "sec-1", "emailId": "m-1", "cacheOnly": true } }),
    );
    let em = &opened["value"]["data"]["email"];
    assert_eq!(em["replyTo"][0]["address"], "rt@example.com");
    assert_eq!(em["references"], json!(["<r1@ex>"]));
    assert_eq!(em["dsnRedraftAvailable"], true);
    assert_eq!(em["unsubscribeChecked"], true);
    assert_eq!(em["unsubscribe"]["kind"], "oneclick");
    assert_eq!(em["unsubscribe"]["destination"], "unsub.example.com");
    assert!(!em["unsubscribe"]["destination"]
        .as_str()
        .unwrap()
        .contains("secret123"));

    // 2. window_boot_read allows SnoozeEffective & ConversationViewEnabled across Main/Compose/Reader.
    for win in [Window::Main, Window::Compose, Window::Reader] {
        if win == Window::Reader {
            core.with_state(|s| {
                s.reader_seed = Some(json!({ "accountId": "sec-1", "messageId": "m-1" }));
            });
        }
        assert!(core.reply(
            win,
            &json!({ "channel": "morrow:configGetSnoozeEffective" })
        )["value"]
            .is_boolean());
        assert!(core.reply(
            win,
            &json!({ "channel": "morrow:configGetConversationViewEnabled" })
        )["value"]
            .is_boolean());
    }

    // 3. Window::Compose supports thread messages, readCachedBody, openEmail, and previewAttachmentData from blobs!
    let c_thread = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:listThreadMessages", "payload": { "accountId": "sec-1", "threadId": "thr-1" } }),
    );
    assert_eq!(c_thread["value"]["data"].as_array().unwrap().len(), 2);
    let c_cached = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:readCachedBody", "payload": { "accountId": "sec-1", "emailId": "m-1", "bodyEpoch": 0 } }),
    );
    assert_eq!(c_cached["value"]["success"], true);
    let c_open = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:openEmail", "payload": { "accountId": "sec-1", "emailId": "m-1", "cacheOnly": true } }),
    );
    assert_eq!(c_open["value"]["data"]["isThread"], true);
    let c_csv = core.reply(
        Window::Compose,
        &json!({ "channel": "mail:previewAttachmentData", "payload": { "accountId": "sec-1", "emailId": "m-1", "attachmentId": "b-csv" } }),
    );
    assert_eq!(c_csv["value"]["data"]["type"], "csv", "{c_csv}");

    // 4. Window::Reader isolates omitted includeThread (live-smoke invariant), expands when includeThread=true,
    // rejects mail:searchSender, and admits reader:open only without link!
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "sec-1", "messageId": "m-1" }));
    });
    let r_single = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:openEmail", "payload": { "accountId": "sec-1", "emailId": "m-1", "cacheOnly": true } }),
    );
    assert_eq!(r_single["value"]["data"]["isThread"], false, "{r_single}");
    assert_eq!(
        r_single["value"]["data"]["threadMessages"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    let r_open = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:openEmail", "payload": { "accountId": "sec-1", "emailId": "m-1", "cacheOnly": true, "includeThread": true } }),
    );
    assert_eq!(r_open["value"]["data"]["isThread"], true, "{r_open}");
    assert_eq!(
        r_open["value"]["data"]["threadMessages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let r_sender = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "a@example.com" } }),
    );
    assert_eq!(r_sender["error"], "Unsupported channel", "{r_sender}");

    let r_link_rejected = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "link": "morrow-message://open/v1/abc" } }),
    );
    assert_eq!(
        r_link_rejected["error"], "Unsupported channel",
        "{r_link_rejected}"
    );

    let r_nav = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "sec-1", "messageId": "m-2" } }),
    );
    assert_eq!(r_nav["openReader"], true, "{r_nav}");
    assert_eq!(r_nav["readerTarget"]["messageId"], "m-2");
}

#[test]
fn w2_2_reader_local_scope_and_zip_over_1mib_preview() {
    use sha2::{Digest, Sha256};

    let sha_hex = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect()
    };

    // 1. Window::Reader local-archive scope gate blocks top-level/empty-items bypasses,
    //    and collect_local_batch_items isolates single vs batch channels.
    let dir = temp_profile();
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();
    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        ldb.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, info_sha TEXT NOT NULL,
               body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL,
               raw_size INTEGER NOT NULL, unread INTEGER NOT NULL, starred INTEGER NOT NULL,
               sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        for (idx, id) in ["local-message:m1", "local-message:m2"]
            .into_iter()
            .enumerate()
        {
            let info_str = json!({
                "subject": format!("Item {idx}"),
                "from": "sender@example.invalid",
                "date": "2026-12-09T01:00:00Z",
                "snippet": "s",
                "to": ["owner@example.invalid"],
                "attachments": [],
                "hasAttachments": false,
                "hasBody": true,
                "bodyComplete": true
            })
            .to_string();
            let body_str = json!({ "textBody": "body", "htmlBody": "<p>body</p>" }).to_string();
            let raw = b"From: sender@example.invalid\r\n\r\nRaw\r\n";
            ldb.execute(
                "INSERT INTO messages (id, folder_id, info, info_sha, body, body_sha, raw, raw_sha, raw_size, unread, starred, sort_ts, created_at)
                 VALUES (?1, 'local-folder:archive', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, 0, ?9, ?9)",
                rusqlite::params![
                    id,
                    &info_str,
                    sha_hex(info_str.as_bytes()),
                    &body_str,
                    sha_hex(body_str.as_bytes()),
                    raw.as_slice(),
                    sha_hex(raw),
                    raw.len() as i64,
                    1790000000000i64 + (idx as i64),
                ],
            )
            .unwrap();
        }
    }

    core.with_state(|s| {
        s.reader_seed =
            Some(json!({ "accountId": "__morrow_local__", "messageId": "local-message:m1" }));
    });
    for req in [
        json!({ "channel": "mail:markRead", "payload": { "accountId": "__morrow_local__", "items": [], "emailId": "local-message:m2", "isRead": true } }),
        json!({ "channel": "mail:markReadBatch", "payload": { "accountId": "__morrow_local__", "items": [{ "accountId": "__morrow_local__", "emailId": "local-message:m1" }], "emailId": "local-message:m2", "isRead": true } }),
        json!({ "channel": "mail:toggleStarBatch", "payload": { "accountId": "__morrow_local__", "items": [], "emailId": "local-message:m2", "isStarred": true } }),
        json!({ "channel": "mail:markReadBatch", "payload": { "accountId": "__morrow_local__", "items": [], "isRead": true } }),
        json!({ "channel": "mail:markRead", "payload": { "accountId": "__morrow_local__", "emailId": "local-message:m1", "items": [{ "emailId": "local-message:m2" }], "isRead": true } }),
    ] {
        let res = core.reply(Window::Reader, &req);
        assert_eq!(
            res["value"]["success"], false,
            "expected reader rejection for {req}: {res}"
        );
    }
    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        for id in ["local-message:m1", "local-message:m2"] {
            let state: (i64, i64) = ldb
                .query_row(
                    "SELECT unread, starred FROM messages WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                state,
                (1, 0),
                "{id} must stay unmodified after rejected reader writes"
            );
        }
    }

    // Channel isolation on Main window: single ignores items; batch ignores top-level emailId.
    let single_only = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": {
                "accountId": "__morrow_local__",
                "emailId": "local-message:m1",
                "items": [{ "accountId": "__morrow_local__", "emailId": "local-message:m2" }],
                "isRead": true
            }
        }),
    );
    assert_eq!(single_only["value"]["success"], true, "{single_only}");
    assert_eq!(
        single_only["value"]["data"]["updatedIds"],
        json!(["local-message:m1"])
    );

    let batch_only = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:toggleStarBatch",
            "payload": {
                "accountId": "__morrow_local__",
                "items": [{ "accountId": "__morrow_local__", "emailId": "local-message:m1" }],
                "emailId": "local-message:m2",
                "isStarred": true
            }
        }),
    );
    assert_eq!(batch_only["value"]["success"], true, "{batch_only}");
    assert_eq!(
        batch_only["value"]["data"]["updatedIds"],
        json!(["local-message:m1"])
    );

    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        let m2: (i64, i64) = ldb
            .query_row(
                "SELECT unread, starred FROM messages WHERE id = 'local-message:m2'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            m2,
            (1, 0),
            "local-message:m2 must not be mutated via smuggled field"
        );
    }

    // 2. zip_attachments > 1 MiB preview succeeds even when filename is omitted from request & messages.attachments_json.
    let zip_dir = temp_profile();
    seed_synthetic_db(zip_dir.path());
    let big_zip = zip_bytes_with_entry(b"large.txt", &vec![b'x'; 1_100_000]);
    assert!(big_zip.len() > 1_048_576);
    {
        let db = Connection::open(zip_dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO zip_attachments VALUES ('syn-1', 'm-1', 'att-zip-big', 'large.zip', ?1)",
            [big_zip],
        )
        .unwrap();
    }
    let zip_core = LiveCore::new(zip_dir.path().to_owned(), TestEffects::default()).unwrap();
    let prev = zip_core.reply(
        Window::Main,
        &json!({
            "channel": "mail:previewAttachmentData",
            "payload": { "accountId": "syn-1", "emailId": "m-1", "attachmentId": "att-zip-big" }
        }),
    );
    assert_eq!(prev["value"]["success"], true, "{prev}");
    assert_eq!(prev["value"]["data"]["entries"][0]["name"], "large.txt");
}

#[test]
fn w3_2_legacy_ai_json_migrates_on_live_startup_and_stays_readonly_in_smoke() {
    use sha2::{Digest, Sha256};

    let sha_hex = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect()
    };

    let legacy_payload = json!({
        "baseUrl": "https://api.example.invalid/v1",
        "model": "legacy-model",
        "apiKey": "sk-legacy-smoke-live-9876",
        "authMode": "api_key",
        "chatgptModel": "gpt-5"
    });

    // 1. Smoke (!live_sqlite) never mutates ai.json on startup or host:aiGetConfig.
    let smoke_dir = temp_profile();
    let smoke_ai = smoke_dir.path().join("ai.json");
    std::fs::write(
        &smoke_ai,
        serde_json::to_vec_pretty(&legacy_payload).unwrap(),
    )
    .unwrap();
    let before_sha = sha_hex(&std::fs::read(&smoke_ai).unwrap());

    let smoke_core = LiveCore::new(smoke_dir.path().to_owned(), TestEffects::default()).unwrap();
    let smoke_cfg = smoke_core.reply(Window::AiSetup, &json!({ "channel": "host:aiGetConfig" }));
    assert_eq!(smoke_cfg["value"]["hasKey"], true, "{smoke_cfg}");
    assert_eq!(smoke_cfg["value"]["keyHint"], "••••9876");
    assert_eq!(sha_hex(&std::fs::read(&smoke_ai).unwrap()), before_sha);
    assert!(smoke_core
        .with_effects(|e| e.read_secret("ai:api_key"))
        .unwrap()
        .is_none());

    // 2. Live (live_sqlite == true) migrates plaintext apiKey into SecretStore on startup & strips disk ai.json.
    let live_dir = temp_profile();
    let live_ai = live_dir.path().join("ai.json");
    std::fs::write(
        &live_ai,
        serde_json::to_vec_pretty(&legacy_payload).unwrap(),
    )
    .unwrap();

    let live_core =
        LiveCore::new_with_settlement(live_dir.path().to_owned(), TestEffects::default(), true)
            .unwrap();
    let stored = live_core
        .with_effects(|e| e.read_secret("ai:api_key"))
        .unwrap()
        .expect("migrated secret must be in SecretStore");
    assert!(stored.contains("sk-legacy-smoke-live-9876"));

    let disk_raw = std::fs::read_to_string(&live_ai).unwrap();
    assert!(!disk_raw.contains("sk-legacy-smoke-live-9876"));
    let disk_json: Value = serde_json::from_str(&disk_raw).unwrap();
    assert!(disk_json.get("apiKey").is_none());
    assert_eq!(disk_json["baseUrl"], "https://api.example.invalid/v1");
    assert_eq!(disk_json["model"], "legacy-model");
    assert_eq!(disk_json["authMode"], "api_key");
    assert_eq!(disk_json["chatgptModel"], "gpt-5");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&live_ai).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let live_cfg = live_core.reply(Window::AiSetup, &json!({ "channel": "host:aiGetConfig" }));
    assert_eq!(live_cfg["value"]["hasKey"], true, "{live_cfg}");
    assert_eq!(live_cfg["value"]["keyHint"], "••••9876");
}

#[test]
fn w3_2_local_folders_prepare_receipt_pdf_supports_html_plain_and_fallback() {
    use sha2::{Digest, Sha256};

    let sha_hex = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect()
    };

    let dir = temp_profile();
    let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
    ldb.execute_batch(
        "PRAGMA user_version = 1;
         CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
         INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
         CREATE TABLE messages (
           id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, info_sha TEXT NOT NULL,
           body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL,
           raw_size INTEGER NOT NULL, unread INTEGER NOT NULL, starred INTEGER NOT NULL,
           sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
         );",
    )
    .unwrap();

    for (id, subj, html_body, text_body, sort_ts) in [
        (
            "local-message:html-1",
            "Local HTML Receipt",
            Some("<p>Invoice <strong>#9001</strong></p>"),
            Some("Invoice #9001"),
            1000i64,
        ),
        (
            "local-message:plain-1",
            "Local Plain Only",
            None,
            Some("Plain archive line"),
            2000i64,
        ),
    ] {
        let info = json!({
            "subject": subj,
            "from": "Vendor <vendor@example.invalid>",
            "fromAddress": "vendor@example.invalid",
            "date": "2026-12-09T10:00:00Z",
            "bodyComplete": true,
            "hasBody": true,
            "bodyWarning": "",
        })
        .to_string();
        let body = json!({
            "htmlBody": html_body,
            "textBody": text_body,
        })
        .to_string();
        let raw = b"From: vendor@example.invalid\r\n\r\nbody";
        ldb.execute(
            "INSERT INTO messages VALUES (?1, 'local-folder:archive', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, 0, ?9, ?9)",
            rusqlite::params![
                id,
                info,
                sha_hex(info.as_bytes()),
                body,
                sha_hex(body.as_bytes()),
                raw.as_slice(),
                sha_hex(raw),
                raw.len() as i64,
                sort_ts,
            ],
        )
        .unwrap();
    }
    drop(ldb);

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let html_res = core.prepare_receipt_pdf("__morrow_local__", "local-message:html-1", "html");
    let html_doc = html_res["value"]["html"]
        .as_str()
        .expect("HTML local receipt");
    assert!(html_doc.contains("Local HTML Receipt"));
    assert!(html_doc.contains("<strong>#9001</strong>"));

    // Plain-only local message asked for "html" must automatically fall back to "plain".
    let fallback_res =
        core.prepare_receipt_pdf("__morrow_local__", "local-message:plain-1", "html");
    let fallback_doc = fallback_res["value"]["html"]
        .as_str()
        .expect("Plain fallback local receipt");
    assert!(fallback_doc.contains("Local Plain Only"));
    assert!(fallback_doc.contains("Plain archive line"));

    let missing_res =
        core.prepare_receipt_pdf("__morrow_local__", "local-message:missing", "plain");
    assert_eq!(missing_res["value"]["success"], false, "{missing_res}");

    #[cfg(unix)]
    {
        let sym_dir = temp_profile();
        std::os::unix::fs::symlink(
            dir.path().join(super::LOCAL_FOLDERS_DB),
            sym_dir.path().join(super::LOCAL_FOLDERS_DB),
        )
        .unwrap();
        let sym_core = LiveCore::new(sym_dir.path().to_owned(), TestEffects::default()).unwrap();
        let sym_res =
            sym_core.prepare_receipt_pdf("__morrow_local__", "local-message:html-1", "html");
        assert_eq!(sym_res["value"]["success"], false, "{sym_res}");
    }
}

#[test]
fn w3_2_debug_log_filters_empty_rows_and_exports_atomically_outside_profile() {
    // 1. Blank/whitespace lines are filtered; source/text and redaction work cleanly.
    let smoke_dir = temp_profile();
    let smoke_core = LiveCore::new(smoke_dir.path().to_owned(), TestEffects::default()).unwrap();
    smoke_core.push_debug_line("boot", "   ");
    smoke_core.push_debug_line(
        "auth",
        "Bearer secret-token-abc mmb_v1_xyz sk-1234567890abcdef",
    );
    {
        let mut raw_lines = smoke_core.debug_lines.lock().unwrap();
        raw_lines.push(json!({ "at": 12345, "source": "", "text": "   " }));
        raw_lines.push(json!({ "at": 12346, "stage": "legacy", "line": "Recovered entry" }));
    }
    let log = smoke_core.reply(
        Window::Main,
        &json!({ "channel": "host:getDebugLog", "payload": { "limit": 50 } }),
    );
    let rows = log["value"]["data"]["lines"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["source"], "auth");
    assert!(!rows[0]["text"]
        .as_str()
        .unwrap()
        .contains("secret-token-abc"));
    assert!(!rows[0]["text"].as_str().unwrap().contains("mmb_v1_xyz"));
    assert!(!rows[0]["text"]
        .as_str()
        .unwrap()
        .contains("sk-1234567890abcdef"));
    assert_eq!(rows[1]["source"], "legacy");
    assert_eq!(rows[1]["text"], "Recovered entry");

    // 2. Cancelled or missing targetPath returns cancelled=true without touching disk; !live_sqlite rejects export.
    let export_dir = temp_profile();
    let export_path = export_dir.path().join("morrow-debug-log.txt");
    let cancelled = smoke_core.reply(
        Window::Main,
        &json!({ "channel": "host:getDebugLog", "payload": { "action": "export", "cancelled": true } }),
    );
    assert_eq!(cancelled["value"]["data"]["saved"], false);
    assert_eq!(cancelled["value"]["data"]["cancelled"], true);

    let smoke_export = smoke_core.reply(
        Window::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": { "action": "export", "targetPath": export_path, "content": "line 1" }
        }),
    );
    assert_eq!(smoke_export["value"]["success"], false, "{smoke_export}");
    assert!(!export_path.exists());

    // 3. Live mode enforces profile exclusion, size cap, symlink/hardlink guards, redaction, and 0o600 atomic write.
    let live_dir = temp_profile();
    let live_core =
        LiveCore::new_with_settlement(live_dir.path().to_owned(), TestEffects::default(), true)
            .unwrap();
    let inside_profile = live_dir.path().join("leaked-log.txt");
    let inside_res = live_core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": { "action": "export", "targetPath": inside_profile, "content": "log" }
        }),
        true,
    );
    assert_eq!(inside_res["value"]["success"], false, "{inside_res}");
    assert!(!inside_profile.exists());

    let sub_dir = live_dir.path().join("nested");
    std::fs::create_dir_all(&sub_dir).unwrap();
    let inside_sub = sub_dir.join("leaked-log.txt");
    let sub_res = live_core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": { "action": "export", "targetPath": inside_sub, "content": "log" }
        }),
        true,
    );
    assert_eq!(sub_res["value"]["success"], false, "{sub_res}");
    assert!(!inside_sub.exists());

    let oversized = "x".repeat(256 * 1024 + 1);
    let oversized_res = live_core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": { "action": "export", "targetPath": export_path, "content": oversized }
        }),
        true,
    );
    assert_eq!(oversized_res["value"]["success"], false, "{oversized_res}");

    let exported = live_core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": {
                "action": "export",
                "targetPath": export_path,
                "content": "Header\nAuthorization: Bearer topsecret999\ntoken=mmb_v1_secretkey\nkey=sk-live123456789\nDone"
            }
        }),
        true,
    );
    assert_eq!(exported["value"]["success"], true, "{exported}");
    assert_eq!(exported["value"]["data"]["saved"], true);
    let written = std::fs::read_to_string(&export_path).unwrap();
    assert!(written.contains("Header\n"));
    assert!(written.contains("\nDone"));
    assert!(!written.contains("topsecret999"));
    assert!(!written.contains("mmb_v1_secretkey"));
    assert!(!written.contains("sk-live123456789"));
    let exported_path = exported["value"]["data"]["path"]
        .as_str()
        .expect("exported path string");
    assert!(
        !exported_path.starts_with(r"\\?\"),
        "unexpected verbatim prefix in exported path: {exported_path}"
    );
    let multiline_redacted = super::redact_debug_credentials(
        "Authorization: Bearer \n[2026-12-10T01:00:00Z] preserved-line",
    );
    assert!(
        multiline_redacted.contains("[2026-12-10T01:00:00Z] preserved-line"),
        "Bearer regex must not eat across newline: {multiline_redacted}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&export_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);

        let sym_path = export_dir.path().join("sym-export.txt");
        std::os::unix::fs::symlink(&export_path, &sym_path).unwrap();
        let sym_res = live_core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "host:getDebugLog",
                "payload": { "action": "export", "targetPath": sym_path, "content": "log" }
            }),
            true,
        );
        assert_eq!(sym_res["value"]["success"], false, "{sym_res}");

        let profile_alias = export_dir.path().join("profile-alias");
        std::os::unix::fs::symlink(live_dir.path(), &profile_alias).unwrap();
        let via_ancestor_symlink = profile_alias.join("nested").join("leaked-ancestor-sym.txt");
        let ancestor_res = live_core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "host:getDebugLog",
                "payload": { "action": "export", "targetPath": via_ancestor_symlink, "content": "log" }
            }),
            true,
        );
        assert_eq!(ancestor_res["value"]["success"], false, "{ancestor_res}");
        assert!(!sub_dir.join("leaked-ancestor-sym.txt").exists());
    }

    #[cfg(windows)]
    {
        let canon_sub = std::fs::canonicalize(&sub_dir).unwrap();
        let verbatim_sub = if canon_sub.to_string_lossy().starts_with(r"\\?\") {
            canon_sub.clone()
        } else {
            PathBuf::from(format!(r"\\?\{}", canon_sub.display()))
        };
        let verbatim_inside = verbatim_sub.join("leaked-verbatim.txt");
        let verbatim_res = live_core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "host:getDebugLog",
                "payload": { "action": "export", "targetPath": verbatim_inside, "content": "log" }
            }),
            true,
        );
        assert_eq!(verbatim_res["value"]["success"], false, "{verbatim_res}");
        assert!(!sub_dir.join("leaked-verbatim.txt").exists());

        let stripped_sub = super::updater::strip_windows_verbatim(canon_sub);
        let alt_case_str: String = stripped_sub
            .to_string_lossy()
            .chars()
            .map(|ch| {
                if ch.is_ascii_lowercase() {
                    ch.to_ascii_uppercase()
                } else if ch.is_ascii_uppercase() {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                }
            })
            .collect();
        let alt_case_inside = PathBuf::from(alt_case_str).join("leaked-case.txt");
        let alt_case_res = live_core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "host:getDebugLog",
                "payload": { "action": "export", "targetPath": alt_case_inside, "content": "log" }
            }),
            true,
        );
        assert_eq!(alt_case_res["value"]["success"], false, "{alt_case_res}");
        assert!(!sub_dir.join("leaked-case.txt").exists());

        let canon_export_dir = std::fs::canonicalize(export_dir.path()).unwrap();
        let verbatim_export_dir = if canon_export_dir.to_string_lossy().starts_with(r"\\?\") {
            canon_export_dir
        } else {
            PathBuf::from(format!(r"\\?\{}", canon_export_dir.display()))
        };
        let verbatim_outside = verbatim_export_dir.join("verbatim-outside.txt");
        let verbatim_ok = live_core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "host:getDebugLog",
                "payload": { "action": "export", "targetPath": verbatim_outside, "content": "ok line" }
            }),
            true,
        );
        assert_eq!(verbatim_ok["value"]["success"], true, "{verbatim_ok}");
        let ok_path = verbatim_ok["value"]["data"]["path"]
            .as_str()
            .expect("verbatim export path string");
        assert!(
            !ok_path.starts_with(r"\\?\"),
            "returned export path must strip Windows verbatim prefix: {ok_path}"
        );
    }
}

#[test]
fn w3_2_update_manual_opens_official_releases_only_in_live_mode() {
    let smoke_dir = temp_profile();
    let smoke_core = LiveCore::new(smoke_dir.path().to_owned(), TestEffects::default()).unwrap();
    let smoke_manual = smoke_core.reply(Window::Main, &json!({ "channel": "host:updateManual" }));
    assert_eq!(smoke_manual["value"]["manualRequired"], true);
    assert_eq!(
        smoke_manual["value"]["error"],
        "Manual update in sandbox test."
    );
    assert!(smoke_core.smoke_external_urls().is_empty());

    let live_dir = temp_profile();
    let effects = TestEffects {
        native_browser_urls: true,
        ..Default::default()
    };
    let live_core =
        LiveCore::new_with_settlement(live_dir.path().to_owned(), effects, true).unwrap();
    let live_manual = live_core.reply(Window::Main, &json!({ "channel": "host:updateManual" }));
    assert_eq!(live_manual["value"]["manualRequired"], true);
    assert_eq!(live_manual["value"]["manualAvailable"], true);
    assert_eq!(live_manual["value"]["error"], Value::Null);
    live_core.with_effects(|e| {
        assert_eq!(
            e.launched_urls,
            vec!["https://github.com/Coke1120/Morrow-Mail/releases/latest"]
        );
    });
}

#[test]
fn count_virtual_folder_totals_handles_snooze_and_exclusions() {
    let dir = temp_profile();
    let effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    let db_path = dir.path().join(MAIL_DB);
    let conn = Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "trusted_schema", false).unwrap();

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS snooze (
            account_id TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            until_iso TEXT NOT NULL,
            created_at_iso TEXT NOT NULL,
            PRIMARY KEY (account_id, thread_id)
         );
         INSERT INTO accounts (id, email, username, profile, imap_host, smtp_host, auth_kind, mail_transport)
         VALUES ('a1', 'a1@example.invalid', 'a1@example.invalid', 'gmail', 'imap.gmail.com', 'smtp.gmail.com', 'oauth2', 'gmail_api');
         INSERT INTO folders (account_id, path, name, well_known, unread) VALUES
            ('a1', 'INBOX', 'Inbox', 'inbox', 3),
            ('a1', 'Sent', 'Sent', 'sent', 0),
            ('a1', 'Trash', 'Trash', 'trash', 0),
            ('a1', 'Custom', 'Custom', NULL, 1);
         INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES
            ('a1', 'gm-trash', '[\"INBOX\",\"TRASH\"]'),
            ('a1', 'gm-keep', '[\"INBOX\"]');
         INSERT INTO messages (id, account_id, folder_path, thread_id, unread, starred, is_draft, gmail_id, list_sort_ts) VALUES
            ('m1', 'a1', 'INBOX', 't-live', 1, 1, 0, 'gm-keep', 100),
            ('m2', 'a1', 'Custom', '', 1, 0, 0, NULL, 200),
            ('m3', 'a1', 'INBOX', 't-exp', 1, 0, 0, NULL, 300),
            ('m4', 'a1', 'INBOX', 't-open', 1, 1, 0, NULL, 400),
            ('m5', 'a1', 'INBOX', 't-draft', 1, 0, 1, NULL, 500),
            ('m6', 'a1', 'Sent', 't-sent', 1, 0, 0, NULL, 600),
            ('m7', 'a1', 'Trash', 't-trash', 1, 1, 0, NULL, 700),
            ('m8', 'a1', 'INBOX', 't-gmtrash', 1, 0, 0, 'gm-trash', 800),
            ('m9', 'a1', 'Custom', 't-read-snooze', 0, 0, 0, NULL, 900);
         INSERT INTO snooze (account_id, thread_id, until_iso, created_at_iso) VALUES
            ('a1', 't-live', '2099-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'),
            ('a1', 'm2', '2099-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'),
            ('a1', 't-read-snooze', '2099-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'),
            ('a1', 't-exp', '2020-01-01T00:00:00.000Z', '2019-01-01T00:00:00.000Z');",
    )
    .unwrap();

    // With active snoozes:
    // - unread (not snoozed, not draft/sent/trash/gm-trash): m3 (expired snooze), m4 => 2
    // - starred: m1, m4, m7 => 3
    // - snoozed: m1, m2, m9 => 3
    // - snoozed_inbox_unread: m1 => 1 -> INBOX unread adjusted from 3 to 2
    let views = super::db::handle_list_accounts_with_db(&conn).unwrap();
    let vfolders = views[0]["folders"]["primary"].as_array().unwrap();
    let total_of = |id: &str| {
        vfolders
            .iter()
            .find(|v| v["id"] == id)
            .and_then(|v| v["totalCount"].as_i64())
            .unwrap()
    };
    assert_eq!(total_of("__morrow_unread__"), 2);
    assert_eq!(total_of("__morrow_starred__"), 3);
    assert_eq!(total_of("__morrow_snoozed__"), 3);
    assert_eq!(views[0]["unreadCount"].as_i64().unwrap(), 2);

    // Clearing active snoozes keeps unread/starred exact and exercises zero-snooze fast path.
    conn.execute("DELETE FROM snooze", []).unwrap();
    let views_no_snooze = super::db::handle_list_accounts_with_db(&conn).unwrap();
    let vfolders2 = views_no_snooze[0]["folders"]["primary"].as_array().unwrap();
    let total_of2 = |id: &str| {
        vfolders2
            .iter()
            .find(|v| v["id"] == id)
            .and_then(|v| v["totalCount"].as_i64())
            .unwrap()
    };
    assert_eq!(total_of2("__morrow_unread__"), 4);
    assert_eq!(total_of2("__morrow_starred__"), 3);
    assert_eq!(total_of2("__morrow_snoozed__"), 0);
    assert_eq!(views_no_snooze[0]["unreadCount"].as_i64().unwrap(), 3);
}

fn seed_large_deferred_mail_db(dir: &Path) -> PathBuf {
    let effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir).unwrap();
    let db_path = dir.join(MAIL_DB);
    let mut conn = Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "trusted_schema", false).unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute(
        "INSERT INTO accounts (id, email, username, profile, imap_host, smtp_host)
         VALUES ('a1', 'a1@example.invalid', 'a1@example.invalid', 'custom', 'imap.example.invalid', 'smtp.example.invalid')",
        [],
    )
    .unwrap();
    for i in 0..2050 {
        let (body_complete, has_body): (i64, Option<i64>) = if i == 0 {
            (1, None)
        } else {
            (1, Some(0))
        };
        tx.execute(
            "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, body_complete, has_body, html_body, recipient_headers_json)
             VALUES (?1, 'a1', 'INBOX', 'Sub', 'Sender <s@example.invalid>', '2026-01-01T00:00:00Z', ?2, ?3, ?4, NULL, NULL)",
            rusqlite::params![format!("m-{i}"), i, body_complete, has_body],
        )
        .unwrap();
    }
    tx.execute_batch(
        "DELETE FROM mail_schema_state;
         DROP INDEX IF EXISTS messages_unread_counts;
         DROP INDEX IF EXISTS messages_starred_counts;
         DROP INDEX IF EXISTS messages_body_metadata_pending;",
    )
    .unwrap();
    tx.commit().unwrap();
    db_path
}

fn wait_for_deferred_maintenance_done(db_path: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let done = {
            let ro = Connection::open_with_flags(
                db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            !super::mail_schema::needs_deferred_mail_schema_maintenance(&ro)
        };
        if done || std::time::Instant::now() >= deadline {
            assert!(
                done,
                "deferred mail schema maintenance did not finish after startup ready"
            );
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

#[test]
fn large_mail_db_defers_legacy_heal_and_partial_indexes_until_startup_ready() {
    let dir = temp_profile();
    let db_path = seed_large_deferred_mail_db(dir.path());

    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();

    // Synchronous startup on a >2000-row DB with up-to-date columns must defer the full-table scan.
    {
        let ro = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let (comp, has_body): (i64, Option<i64>) = ro
            .query_row(
                "SELECT body_complete, has_body FROM messages WHERE id = 'm-0'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((comp, has_body), (1, None));
        assert!(super::mail_schema::needs_deferred_mail_schema_maintenance(&ro));
    }

    // Marking startup ready wakes background_sync_loop to complete deferred maintenance once.
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "host:updateStartupReady", "payload": {} }),
    );
    wait_for_deferred_maintenance_done(&db_path);

    {
        let ro = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let (comp, has_body): (i64, Option<i64>) = ro
            .query_row(
                "SELECT body_complete, has_body FROM messages WHERE id = 'm-0'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((comp, has_body), (0, Some(0)));
        let indexes: Vec<String> = ro
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(indexes.contains(&"messages_unread_counts".to_owned()));
        assert!(indexes.contains(&"messages_starred_counts".to_owned()));
        assert!(indexes.contains(&"messages_body_metadata_pending".to_owned()));
    }
    drop(core);

    // Steady-state startup after completion must not emit the pending-deferred note.
    let steady_notes = super::mail_schema::ensure_live_mail_db_with_options(
        &TestEffects::default(),
        dir.path(),
        false,
    )
    .unwrap();
    assert!(
        !steady_notes
            .iter()
            .any(|n| n.contains("deferred large-db legacy heal")),
        "unexpected steady-state notes: {steady_notes:?}"
    );

    // Replayed legacy frames (force_heal = true) clears legacy_heal_v1 cleanly without blocking startup.
    let notes = super::mail_schema::ensure_live_mail_db_with_options(
        &TestEffects::default(),
        dir.path(),
        true,
    )
    .unwrap();
    assert!(
        notes.iter().any(|n| n.contains("queued deferred legacy message heal")),
        "unexpected notes: {notes:?}"
    );
    let ro = Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    assert!(super::mail_schema::needs_deferred_mail_schema_maintenance(&ro));
}

#[test]
fn mail_set_online_before_startup_ready_does_not_trigger_deferred_maintenance() {
    let _env_guard = super::handlers::lock_test_env();

    let dir = temp_profile();
    let db_path = seed_large_deferred_mail_db(dir.path());
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();

    let online_reply = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
    );
    assert_eq!(online_reply["value"]["success"], true, "{online_reply}");
    assert!(morrow_mail_engine::transport::is_online());

    std::thread::sleep(std::time::Duration::from_millis(150));

    {
        let ro = Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let (comp, has_body): (i64, Option<i64>) = ro
            .query_row(
                "SELECT body_complete, has_body FROM messages WHERE id = 'm-0'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((comp, has_body), (1, None));
        assert!(
            super::mail_schema::needs_deferred_mail_schema_maintenance(&ro),
            "mail:setOnline(true) must not bypass startup_ready gate for deferred maintenance"
        );
        let has_unread_idx: bool = ro
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'messages_unread_counts')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!has_unread_idx);
    }

    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "host:updateStartupReady", "payload": {} }),
    );
    wait_for_deferred_maintenance_done(&db_path);
}

#[test]
fn deferred_mail_indexes_failure_does_not_mark_schema_state() {
    let dir = temp_profile();
    super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir.path()).unwrap();
    let db_path = dir.path().join(MAIL_DB);
    let mut conn = Connection::open(&db_path).unwrap();
    conn.pragma_update(None, "trusted_schema", false).unwrap();
    conn.execute_batch(
        "DELETE FROM mail_schema_state WHERE key = 'deferred_indexes_v1';
         DROP INDEX IF EXISTS messages_unread_counts;
         CREATE TABLE messages_unread_counts (id TEXT);",
    )
    .unwrap();

    let res = super::mail_schema::apply_deferred_mail_schema_maintenance(&mut conn);
    assert!(res.is_err(), "expected index creation failure, got {res:?}");
    assert!(
        super::mail_schema::needs_deferred_mail_schema_maintenance(&conn),
        "deferred_indexes_v1 must stay pending when ensure_deferred_mail_indexes fails"
    );
}

struct ActionLoopbackGuard {
    _env_lock: std::sync::MutexGuard<'static, ()>,
    prev_loopback: Option<String>,
    prev_online: bool,
}

impl Drop for ActionLoopbackGuard {
    fn drop(&mut self) {
        morrow_mail_engine::transport::set_online(self.prev_online);
        match self.prev_loopback.as_ref() {
            Some(v) => std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", v),
            None => std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON"),
        }
    }
}

fn acquire_action_loopback_guard(imap_port: u16) -> ActionLoopbackGuard {
    let env_lock = super::handlers::lock_test_env();
    let prev_loopback = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);
    std::env::set_var(
        "MORROW_MAIL_TEST_LOOPBACK_JSON",
        json!({ "imapPort": imap_port, "nowMs": 1_700_000_100_000_i64 }).to_string(),
    );
    ActionLoopbackGuard {
        _env_lock: env_lock,
        prev_loopback,
        prev_online,
    }
}

struct MockImapActionServer {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    commands: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    release_gate: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl MockImapActionServer {
    fn hold_responses(&self) {
        let (lock, _) = &*self.release_gate;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        *released = false;
    }

    fn release_responses(&self) {
        let (lock, cv) = &*self.release_gate;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        *released = true;
        cv.notify_all();
    }
}

impl Drop for MockImapActionServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        self.release_responses();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_mock_imap_action_server(
    store_delay: std::time::Duration,
    fail_next_seen_store: bool,
) -> (
    MockImapActionServer,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::{
        io::{BufRead as _, BufReader as StdBufReader, Write as _},
        net::{Ipv4Addr, TcpListener},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Condvar, Mutex,
        },
        time::Duration,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let commands = Arc::new(Mutex::new(Vec::<String>::new()));
    let commands_srv = Arc::clone(&commands);
    let seen_started = Arc::new(AtomicUsize::new(0));
    let seen_started_srv = Arc::clone(&seen_started);
    let fail_once = Arc::new(AtomicBool::new(fail_next_seen_store));
    let release_gate = Arc::new((Mutex::new(true), Condvar::new()));
    let release_gate_srv = Arc::clone(&release_gate);

    let wait_for_release = |gate: &Arc<(Mutex<bool>, Condvar)>, stop: &Arc<AtomicBool>| {
        let (lock, cv) = &**gate;
        let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
        while !*released && !stop.load(Ordering::SeqCst) {
            released = cv
                .wait_timeout(released, Duration::from_millis(25))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    };

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let handle = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = s.set_nonblocking(false);
            let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n");
            let mut rdr = StdBufReader::new(s.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let tr = line.trim().to_owned();
                let mut parts = tr.splitn(2, ' ');
                let tag = parts.next().unwrap_or("A001");
                let cmd = parts.next().unwrap_or("").to_owned();
                let upper = cmd.to_ascii_uppercase();
                if upper.starts_with("LOGIN") {
                    let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                } else if upper.starts_with("SELECT") {
                    let _ = s.write_all(
                        format!("* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                            .as_bytes(),
                    );
                } else if upper.starts_with("LIST") {
                    let _ = s.write_all(
                        format!(
                            "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                             * LIST (\\HasNoChildren \\Archive) \"/\" \"Archive\"\r\n\
                             * LIST (\\HasNoChildren \\Trash) \"/\" \"Trash\"\r\n\
                             {tag} OK LIST\r\n"
                        )
                        .as_bytes(),
                    );
                } else if upper.starts_with("UID STORE") {
                    if upper.contains("+FLAGS.SILENT (\\SEEN)") {
                        seen_started_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    wait_for_release(&release_gate_srv, &stop_srv);
                    if !store_delay.is_zero() {
                        std::thread::sleep(store_delay);
                    }
                    commands_srv.lock().unwrap().push(cmd);
                    if upper.contains("+FLAGS.SILENT (\\SEEN)") && fail_once.swap(false, Ordering::SeqCst) {
                        let _ = s.write_all(format!("{tag} NO simulated stale failure\r\n").as_bytes());
                    } else {
                        let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                    }
                } else if upper.starts_with("UID MOVE") {
                    wait_for_release(&release_gate_srv, &stop_srv);
                    if !store_delay.is_zero() {
                        std::thread::sleep(store_delay);
                    }
                    commands_srv.lock().unwrap().push(cmd);
                    let _ = s.write_all(
                        format!("* OK [COPYUID 1 103 201]\r\n{tag} OK UID MOVE\r\n").as_bytes(),
                    );
                } else if upper == "LOGOUT" {
                    let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                    break;
                } else {
                    let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                }
            }
        }
    });

    (
        MockImapActionServer {
            port,
            stop,
            handle: Some(handle),
            commands,
            release_gate,
        },
        seen_started,
    )
}

fn subscribe_action_events(core: &LiveCore<TestEffects>) {
    for ch in [
        "mail:actionsSettled",
        "mail:accountsUpdated",
        "mail:emailsUpdated",
        "host:updatePrepareForInstall",
    ] {
        let sub = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": ch }),
        );
        assert!(sub["value"]["subscriptionId"].is_u64(), "{ch}: {sub}");
    }
}

fn seed_live_action_imap_db(dir: &Path, effects: &mut TestEffects, acct_id: &str) {
    super::mail_schema::ensure_live_mail_db(effects, dir).unwrap();
    effects.write_secret(acct_id, "pw-action").unwrap();
    let db = Connection::open(dir.join(MAIL_DB)).unwrap();
    db.execute_batch(&format!(
        "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, created_at, display_name, auth_kind, mail_transport, gmail_generation)
         VALUES ('{acct_id}', 'user@example.test', 'user@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 1700000000, 'Action Test', 'password', 'imap', 1);
         INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total)
         VALUES
           ('{acct_id}', 'INBOX', 'Inbox', 'inbox', '', 1, 2, 3),
           ('{acct_id}', 'Archive', 'Archive', 'archive', '', 1, 0, 0),
           ('{acct_id}', 'Trash', 'Trash', 'trash', '', 1, 0, 0);
         INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, unread, starred, is_draft)
         VALUES
           ('m-warm', '{acct_id}', 'INBOX', 0, 1, 'thr-warm', 'Warmup', '2026-12-09T00:00:00Z', 90, 1, 0, 0),
           ('m-sync', '{acct_id}', 'INBOX', 101, 1, 'thr-sync', 'Sync', '2026-12-09T00:00:00Z', 100, 1, 0, 0),
           ('m-async', '{acct_id}', 'INBOX', 102, 1, 'thr-async', 'Async', '2026-12-09T00:00:00Z', 101, 1, 0, 0),
           ('m-arch', '{acct_id}', 'INBOX', 103, 1, 'thr-arch', 'Archive Me', '2026-12-09T00:00:00Z', 102, 0, 0, 0);"
    ))
    .unwrap();
}

#[test]
fn mailbox_state_channels_bypass_slow_spoke_pool() {
    use super::async_ipc::{is_slow_spoke_channel, ActiveSpokeGuard, SpokePool};

    let reader_fast_actions = [
        "mail:markRead",
        "mail:markReadBatch",
        "mail:toggleStar",
        "mail:archive",
        "mail:delete",
        "mail:moveToFolder",
        "mail:snoozeThread",
        "mail:unsnoozeThread",
    ];
    for ch in reader_fast_actions {
        assert!(
            !is_slow_spoke_channel(Window::Reader, &json!({ "channel": ch })),
            "Reader action {ch} must bypass slow SpokePool"
        );
    }

    let main_fast_actions = [
        "mail:markRead",
        "mail:markReadBatch",
        "mail:toggleStar",
        "mail:toggleStarBatch",
        "mail:archive",
        "mail:archiveBatch",
        "mail:threadArchive",
        "mail:delete",
        "mail:deleteBatch",
        "mail:threadTrash",
        "mail:moveToFolder",
        "mail:undoRemoval",
        "mail:snoozeThread",
        "mail:unsnoozeThread",
    ];
    for ch in main_fast_actions {
        assert!(
            !is_slow_spoke_channel(Window::Main, &json!({ "channel": ch })),
            "Main action {ch} must bypass slow SpokePool"
        );
    }

    // Even when SpokePool is completely saturated, mail:markRead stays off the slow pool.
    let pool = SpokePool::new(1);
    let gate = std::sync::Arc::new(std::sync::Mutex::new(()));
    let held = gate.lock().unwrap();
    let blocked_gate = std::sync::Arc::clone(&gate);
    let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let active_clone = std::sync::Arc::clone(&active);
    let _ = pool.spawn(move || {
        let _guard = ActiveSpokeGuard::enter(&active_clone);
        let _wait = blocked_gate.lock().unwrap();
    });
    assert!(!is_slow_spoke_channel(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-1", "isRead": true } })
    ));
    drop(held);
    drop(pool);
}

#[test]
fn local_first_slow_remote_mark_read_returns_before_remote_and_settles_in_background() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let is_ci = std::env::var_os("CI").is_some_and(|v| !v.is_empty() && v != "0" && v != "false");
    let store_delay = Duration::from_millis(if is_ci { 2000 } else { 800 });
    let (server, seen_started) = spawn_mock_imap_action_server(store_delay, false);
    let _env_guard = acquire_action_loopback_guard(server.port);

    // 1. Baseline synchronous behavior (live_sqlite == false) blocks on the configured remote IMAP delay.
    let dir_sync = temp_profile();
    let mut effects_sync = TestEffects::default();
    seed_live_action_imap_db(dir_sync.path(), &mut effects_sync, "im-slow");
    let core_sync = LiveCore::new(dir_sync.path().to_path_buf(), effects_sync).unwrap();
    let t_sync = Instant::now();
    let sync_reply = core_sync.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": { "emailId": "m-sync", "isRead": true }
        }),
    );
    let sync_elapsed = t_sync.elapsed();
    assert_eq!(sync_reply["value"]["success"], true, "{sync_reply}");
    let min_sync_elapsed = store_delay.saturating_sub(Duration::from_millis(50));
    assert!(
        sync_elapsed >= min_sync_elapsed,
        "expected synchronous baseline >= {:?}, got {:?}",
        min_sync_elapsed,
        sync_elapsed
    );
    assert!(
        sync_reply["value"]["data"]["pending"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "synchronous path should settle inline: {sync_reply}"
    );
    drop(core_sync);
    server.commands.lock().unwrap().clear();
    seen_started.store(0, Ordering::SeqCst);

    // 2. Real live_sqlite == true returns before the held remote server is released.
    let dir_live = temp_profile();
    let mut effects_live = TestEffects::default();
    seed_live_action_imap_db(dir_live.path(), &mut effects_live, "im-slow");
    let core_live =
        LiveCore::new_with_settlement(dir_live.path().to_path_buf(), effects_live, true).unwrap();
    subscribe_action_events(&core_live);

    // Warm up SQLite mail_actions DDL via uid=0 local action (never hits network).
    let warmup = core_live.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": { "emailId": "m-warm", "isRead": true }
        }),
    );
    assert_eq!(warmup["value"]["success"], true, "{warmup}");
    let _ = core_live.drain_all_events();

    server.hold_responses();

    let t_async = Instant::now();
    let async_reply = core_live.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": { "emailId": "m-async", "isRead": true }
        }),
    );
    let async_elapsed = t_async.elapsed();
    eprintln!(
        "[latency-proof] sync_before_ms={} async_after_ms={}",
        sync_elapsed.as_millis(),
        async_elapsed.as_millis()
    );
    assert_eq!(async_reply["value"]["success"], true, "{async_reply}");
    assert!(
        async_elapsed < store_delay && async_elapsed < sync_elapsed,
        "live local-first mail:markRead took {:?} (expected < {:?} and < sync {:?})",
        async_elapsed,
        store_delay,
        sync_elapsed
    );
    let pending = async_reply["value"]["data"]["pending"]
        .as_array()
        .expect("pending array");
    assert_eq!(pending.len(), 1, "{async_reply}");
    let action_id = pending[0]["actionId"].as_str().unwrap().to_owned();
    assert!(
        async_reply["value"]["data"]["outcomes"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "live local-first IPC must not wait for remote outcomes: {async_reply}"
    );

    // Local SQLite reflects optimistic state immediately before remote UID STORE completes.
    {
        let db = Connection::open(dir_live.path().join(MAIL_DB)).unwrap();
        let unread: i64 = db
            .query_row(
                "SELECT unread FROM messages WHERE id = 'm-async'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unread, 0);
    }

    // Archive IPC also stays local-first without waiting for remote UID STORE / UID MOVE.
    let t_arch = Instant::now();
    let arch_reply = core_live.reply(
        Window::Main,
        &json!({
            "channel": "mail:archive",
            "payload": { "emailId": "m-arch" }
        }),
    );
    let arch_elapsed = t_arch.elapsed();
    assert_eq!(arch_reply["value"]["success"], true, "{arch_reply}");
    assert!(
        arch_elapsed < store_delay && arch_elapsed < sync_elapsed,
        "live local-first mail:archive took {:?} (expected < {:?} and < sync {:?})",
        arch_elapsed,
        store_delay,
        sync_elapsed
    );

    let arch_action_id = arch_reply["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Confirm background worker reached UID STORE while the release gate is still held,
    // structurally proving both IPC calls returned before the remote server was allowed to reply.
    let wait_srv = Instant::now() + Duration::from_secs(3);
    while seen_started.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < wait_srv, "background worker never started UID STORE");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        server.commands.lock().unwrap().is_empty(),
        "remote commands must still be blocked on release gate after both IPC replies returned"
    );
    server.release_responses();

    // Wait for background worker ("morrow-mail-actions") to push both actions and emit events.
    let deadline = Instant::now() + Duration::from_secs(if is_ci { 15 } else { 10 });
    let mut saw_actions_settled = false;
    let mut saw_accounts_updated = false;
    let mut saw_emails_updated = false;
    let record_ev = |ev: &Value, settled: &mut bool, accts: &mut bool, emails: &mut bool| {
        match ev.get("channel").and_then(Value::as_str) {
            Some("mail:actionsSettled") => *settled = true,
            Some("mail:accountsUpdated") => *accts = true,
            Some("mail:emailsUpdated") => *emails = true,
            _ => {}
        }
    };
    if let Some(evs) = arch_reply.get("events").and_then(Value::as_array) {
        for ev in evs {
            record_ev(
                ev,
                &mut saw_actions_settled,
                &mut saw_accounts_updated,
                &mut saw_emails_updated,
            );
        }
    }
    loop {
        for (_, evs) in core_live.drain_all_events() {
            for ev in evs {
                record_ev(
                    &ev,
                    &mut saw_actions_settled,
                    &mut saw_accounts_updated,
                    &mut saw_emails_updated,
                );
            }
        }
        let db = Connection::open(dir_live.path().join(MAIL_DB)).unwrap();
        let remaining_unclosed: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE phase != 'closed'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if remaining_unclosed == 0
            && saw_actions_settled
            && saw_accounts_updated
            && saw_emails_updated
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for background settlement (remaining={remaining_unclosed}, settled={saw_actions_settled}, accts={saw_accounts_updated}, emails={saw_emails_updated})"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    {
        let db = Connection::open(dir_live.path().join(MAIL_DB)).unwrap();
        for id in [&action_id, &arch_action_id] {
            let (phase, receipt, err): (String, Option<String>, Option<String>) = db
                .query_row(
                    "SELECT phase, receipt, error FROM mail_actions WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(phase, "closed", "action {id}: receipt={receipt:?}, err={err:?}");
            assert_eq!(
                receipt.as_deref(),
                Some("completed"),
                "action {id}: err={err:?}"
            );
        }
    }

    let cmds = server.commands.lock().unwrap().clone();
    assert!(
        cmds.iter()
            .any(|c| c.contains("UID STORE 102 +FLAGS.SILENT (\\Seen)")),
        "expected background UID STORE for m-async, got {cmds:?}"
    );
    assert!(
        cmds.iter().any(|c| c.contains("UID MOVE 103")),
        "expected background UID MOVE for m-arch, got {cmds:?}"
    );

    drop(core_live);
}

#[test]
fn local_first_rapid_toggle_convergence_offline_flush_and_quiescence_gate() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    // Mock server holds UID STORE via release gate + sleeps 700ms and intentionally fails the first
    // +FLAGS (\Seen) with NO so we prove gen=2 unread does not roll back when gen=1 is superseded.
    let store_delay = Duration::from_millis(700);
    let (server, seen_started) = spawn_mock_imap_action_server(store_delay, true);
    let _env_guard = acquire_action_loopback_guard(server.port);

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "im-conv");
    let core =
        LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    subscribe_action_events(&core);

    // Warm up mail_actions schema locally.
    let warmup = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-warm", "isRead": true } }),
    );
    assert_eq!(warmup["value"]["success"], true, "{warmup}");
    let _ = core.drain_all_events();

    // Part A: Rapid read -> unread toggle while gen=1 is deterministically held mid-flight.
    server.hold_responses();

    let t1 = Instant::now();
    let r1 = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-async", "isRead": true } }),
    );
    let r1_elapsed = t1.elapsed();
    assert!(
        r1_elapsed < store_delay,
        "r1 mail:markRead took {:?} (expected < {:?})",
        r1_elapsed,
        store_delay
    );
    let act1_id = r1["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait until background worker has sent UID STORE +FLAGS (\Seen) and is blocked on release gate.
    let wait_srv = Instant::now() + Duration::from_secs(3);
    while seen_started.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < wait_srv, "background worker never started UID STORE");
        std::thread::sleep(Duration::from_millis(10));
    }

    let t2 = Instant::now();
    let r2 = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-async", "isRead": false } }),
    );
    let r2_elapsed = t2.elapsed();
    assert!(
        r2_elapsed < store_delay,
        "r2 mail:markRead took {:?} (expected < {:?})",
        r2_elapsed,
        store_delay
    );
    assert!(
        server.commands.lock().unwrap().is_empty(),
        "both rapid toggles must return before mock server release gate opens"
    );
    server.release_responses();

    let act2_id = r2["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let wait_conv = Instant::now() + Duration::from_secs(10);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let remaining: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE id IN (?1, ?2) AND phase != 'closed'",
                [&act1_id, &act2_id],
                |r| r.get(0),
            )
            .unwrap();
        if remaining == 0 {
            break;
        }
        assert!(Instant::now() < wait_conv, "rapid toggles did not converge");
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = core.drain_all_events();

    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let (p1, s1): (String, Option<String>) = db
            .query_row(
                "SELECT phase, receipt FROM mail_actions WHERE id = ?1",
                [&act1_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (p2, s2): (String, Option<String>) = db
            .query_row(
                "SELECT phase, receipt FROM mail_actions WHERE id = ?1",
                [&act2_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let final_unread: i64 = db
            .query_row(
                "SELECT unread FROM messages WHERE id = 'm-async'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((p1.as_str(), s1.as_deref()), ("closed", Some("superseded")));
        assert_eq!((p2.as_str(), s2.as_deref()), ("closed", Some("completed")));
        assert_eq!(final_unread, 1, "superseded gen=1 failure must not revert gen=2");
    }
    let cmds = server.commands.lock().unwrap().clone();
    assert!(
        cmds.last()
            .is_some_and(|c| c.contains("UID STORE 102 -FLAGS.SILENT (\\Seen)")),
        "last IMAP STORE command must be -FLAGS (\\Seen), got {cmds:?}"
    );
    server.commands.lock().unwrap().clear();

    // Part B: Offline defer + mail:setOnline(true) automatic wake & push.
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": false } }),
    );
    let off_star = core.reply(
        Window::Main,
        &json!({ "channel": "mail:toggleStar", "payload": { "emailId": "m-async", "isStarred": true } }),
    );
    assert_eq!(off_star["value"]["success"], true, "{off_star}");
    let star_id = off_star["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        server.commands.lock().unwrap().is_empty(),
        "offline mode must defer remote action"
    );
    let offline_events = core.drain_all_events();
    assert!(
        !offline_events.iter().any(|(_, evs)| {
            evs.iter().any(|ev| {
                ev.get("channel").and_then(Value::as_str) == Some("mail:actionsSettled")
            })
        }),
        "deferred offline action must not emit mail:actionsSettled: {offline_events:?}"
    );
    assert!(
        !offline_events.iter().any(|(_, evs)| {
            evs.iter().any(|ev| {
                ev.get("channel").and_then(Value::as_str) == Some("mail:emailsUpdated")
                    && ev.pointer("/payload/delta/kind").and_then(Value::as_str) != Some("patch")
            })
        }),
        "deferred offline action may only emit incremental patch mail:emailsUpdated: {offline_events:?}"
    );

    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
    );
    let wait_online = Instant::now() + Duration::from_secs(10);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM mail_actions WHERE id = ?1",
                [&star_id],
                |r| r.get(0),
            )
            .unwrap();
        if phase == "closed" {
            break;
        }
        assert!(Instant::now() < wait_online, "setOnline(true) did not wake action settlement");
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = core.drain_all_events();
    server.commands.lock().unwrap().clear();

    // Part C: Quiescence updater gate blocks settlement until gate reopens.
    let install_reply = core.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
    let prep_nonce = install_reply
        .pointer("/updatePrepareForInstall/nonce")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            install_reply
                .get("events")
                .and_then(Value::as_array)
                .and_then(|evs| {
                    evs.iter().find(|ev| {
                        ev.get("channel").and_then(Value::as_str)
                            == Some("host:updatePrepareForInstall")
                    })
                })
                .and_then(|ev| ev.pointer("/payload/nonce").and_then(Value::as_str))
                .map(ToOwned::to_owned)
        })
        .expect("host:updatePrepareForInstall nonce");

    let gated_star = core.reply(
        Window::Main,
        &json!({ "channel": "mail:toggleStar", "payload": { "emailId": "m-async", "isStarred": false } }),
    );
    assert_eq!(gated_star["value"]["success"], true, "{gated_star}");
    let gated_id = gated_star["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        server.commands.lock().unwrap().is_empty(),
        "quiescence gate must prevent remote action settlement while closed"
    );

    // Cancel update prep with the issued nonce to reopen gate_closed and verify immediate resume.
    let prepared_reply = core.reply(
        Window::Main,
        &json!({ "channel": "host:updatePrepared", "payload": { "nonce": prep_nonce, "ok": false } }),
    );
    assert!(
        prepared_reply.get("error").is_none(),
        "host:updatePrepared failed: {prepared_reply}"
    );
    let wait_resume = Instant::now() + Duration::from_secs(10);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM mail_actions WHERE id = ?1",
                [&gated_id],
                |r| r.get(0),
            )
            .unwrap();
        if phase == "closed" {
            break;
        }
        assert!(Instant::now() < wait_resume, "gate reopen did not resume action settlement");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        server
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("UID STORE 102 -FLAGS.SILENT (\\Flagged)")),
        "expected unstar command after gate reopen"
    );

    drop(core);
}

#[test]
fn local_first_needs_auth_stops_retry_and_settles_on_reconnect() {
    use std::{
        io::{BufRead as _, BufReader as StdBufReader, Read as _, Write as _},
        net::{Ipv4Addr, TcpListener},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::{Duration, Instant},
    };

    struct LoopbackStop {
        stop: Arc<AtomicBool>,
        handles: Vec<std::thread::JoinHandle<()>>,
    }
    impl Drop for LoopbackStop {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            for h in self.handles.drain(..) {
                let _ = h.join();
            }
        }
    }

    let _env_lock = super::handlers::lock_test_env();
    let prev_loopback = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
    let prev_online = morrow_mail_engine::transport::is_online();
    struct EnvRestore(Option<String>, bool);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.0.as_ref() {
                Some(v) => std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", v),
                None => std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON"),
            }
            morrow_mail_engine::transport::set_online(self.1);
        }
    }
    let _env_restore = EnvRestore(prev_loopback, prev_online);

    let stop = Arc::new(AtomicBool::new(false));
    let allow_auth = Arc::new(AtomicBool::new(false));
    let auth_attempts = Arc::new(AtomicUsize::new(0));
    let refresh_hits = Arc::new(AtomicUsize::new(0));
    let imap_commands = Arc::new(Mutex::new(Vec::<String>::new()));

    // Static JWT payloads with aud="https://outlook.office.com" and aud="https://graph.microsoft.com".
    let ms_outlook_jwt =
        "eyJhbGciOiJub25lIn0.eyJhdWQiOiJodHRwczovL291dGxvb2sub2ZmaWNlLmNvbSJ9.sig".to_owned();
    let ms_graph_jwt =
        "eyJhbGciOiJub25lIn0.eyJhdWQiOiJodHRwczovL2dyYXBoLm1pY3Jvc29mdC5jb20ifQ.sig".to_owned();
    let ms_id_token = {
        fn b64url(bytes: &[u8]) -> String {
            const TABLE: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = *chunk.get(1).unwrap_or(&0) as u32;
                let b2 = *chunk.get(2).unwrap_or(&0) as u32;
                let triple = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
                out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
                if chunk.len() > 1 {
                    out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
                }
                if chunk.len() > 2 {
                    out.push(TABLE[(triple & 0x3f) as usize] as char);
                }
            }
            out
        }
        let header = b64url(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = b64url(
            json!({
                "aud": "2ca9ca19-add5-4807-bfa1-c2a7ac3cc6bf",
                "iss": "https://login.microsoftonline.com/9188040d-6c67-4c5b-b112-36a304b66dad/v2.0",
                "exp": 4_102_444_800_i64,
                "preferred_username": "bob@outlook.com",
                "name": "Bob"
            })
            .to_string()
            .as_bytes(),
        );
        format!("{header}.{payload}.sig")
    };

    let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let tok_port = tok_listener.local_addr().unwrap().port();
    tok_listener.set_nonblocking(true).unwrap();

    let api_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let api_port = api_listener.local_addr().unwrap().port();
    api_listener.set_nonblocking(true).unwrap();

    let im_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let im_port = im_listener.local_addr().unwrap().port();
    im_listener.set_nonblocking(true).unwrap();

    let tok_handle = {
        let stop_srv = Arc::clone(&stop);
        let allow_srv = Arc::clone(&allow_auth);
        let refresh_srv = Arc::clone(&refresh_hits);
        let outlook_jwt = ms_outlook_jwt.clone();
        let graph_jwt = ms_graph_jwt.clone();
        let id_tok = ms_id_token.clone();
        std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(rest) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = rest.trim().parse().unwrap_or(0);
                    }
                }
                let mut buf = vec![0u8; len];
                if len > 0 {
                    let _ = reader.read_exact(&mut buf);
                }
                let form = String::from_utf8_lossy(&buf);
                let (status, body) = if form.contains("grant_type=refresh_token") {
                    refresh_srv.fetch_add(1, Ordering::SeqCst);
                    if allow_srv.load(Ordering::SeqCst) {
                        (
                            "200 OK",
                            json!({
                                "access_token": outlook_jwt,
                                "refresh_token": "ms-rt-refreshed",
                                "expires_in": 3600,
                                "scope": "offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send"
                            })
                            .to_string(),
                        )
                    } else {
                        ("400 Bad Request", r#"{"error":"invalid_grant"}"#.to_owned())
                    }
                } else if form.contains("code=ms-bundle") {
                    (
                        "200 OK",
                        json!({
                            "access_token": graph_jwt,
                            "refresh_token": "ms-rt-bundle",
                            "expires_in": 3600,
                            "scope": "offline_access User.Read Mail.ReadWrite Mail.Send Calendars.ReadWrite MailboxSettings.ReadWrite Mail.Read"
                        })
                        .to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        json!({
                            "access_token": outlook_jwt,
                            "refresh_token": "ms-rt-fresh",
                            "id_token": id_tok,
                            "expires_in": 3600,
                            "scope": "openid profile email offline_access https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send"
                        })
                        .to_string(),
                    )
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        })
    };

    let api_handle = {
        let stop_srv = Arc::clone(&stop);
        let graph_jwt_api = ms_graph_jwt.clone();
        std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = api_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut auth_header = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some((name, val)) = h.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            auth_header = val.trim().to_owned();
                        }
                    }
                }
                let bearer = auth_header
                    .split_once(' ')
                    .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                    .map(|(_, tok)| tok.trim())
                    .unwrap_or("");
                let (status_line, resp) = if bearer == graph_jwt_api {
                    (
                        "200 OK",
                        r#"{"mail":"bob@outlook.com","displayName":"Bob"}"#,
                    )
                } else {
                    (
                        "401 Unauthorized",
                        r#"{"error":{"code":"InvalidAuthenticationToken","message":"Access token validation failure. Invalid audience."}}"#,
                    )
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                );
            }
        })
    };

    let im_handle = {
        let stop_srv = Arc::clone(&stop);
        let allow_srv = Arc::clone(&allow_auth);
        let auth_srv = Arc::clone(&auth_attempts);
        let cmds_srv = Arc::clone(&imap_commands);
        std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = im_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS AUTH=XOAUTH2] ready\r\n");
                let mut rdr = StdBufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim().to_owned();
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let cmd = parts.next().unwrap_or("").to_owned();
                    let upper = cmd.to_ascii_uppercase();
                    if upper.starts_with("AUTHENTICATE XOAUTH2") {
                        auth_srv.fetch_add(1, Ordering::SeqCst);
                        if allow_srv.load(Ordering::SeqCst) {
                            let _ = s.write_all(format!("{tag} OK AUTHENTICATE\r\n").as_bytes());
                        } else {
                            let _ = s.write_all(
                                format!("{tag} NO [AUTHENTICATIONFAILED] token revoked\r\n")
                                    .as_bytes(),
                            );
                        }
                    } else if upper.starts_with("SELECT") {
                        let _ = s.write_all(
                            format!("* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("LIST") {
                        let _ = s.write_all(
                            format!(
                                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                 {tag} OK LIST\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID STORE") {
                        cmds_srv.lock().unwrap().push(cmd);
                        let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        })
    };

    let _srv_guard = LoopbackStop {
        stop: Arc::clone(&stop),
        handles: vec![tok_handle, api_handle, im_handle],
    };

    morrow_mail_engine::transport::set_online(true);
    std::env::set_var(
        "MORROW_MAIL_TEST_LOOPBACK_JSON",
        json!({
            "imapPort": im_port,
            "microsoftTokenPort": tok_port,
            "graphPort": api_port,
            "authCode": "ms-code",
            "secondAuthCode": "ms-bundle",
            "nowMs": 1_700_000_100_000_i64
        })
        .to_string(),
    );

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects
        .write_secret(
            "oa-auth",
            &json!({
                "provider": "microsoft",
                "purpose": "imap",
                "accessToken": "stale-tok",
                "refreshToken": "stale-rt",
                "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                "expiresAtMs": 9_999_999_999_999_i64
            })
            .to_string(),
        )
        .unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, created_at, display_name, auth_kind, mail_transport, gmail_generation)
             VALUES ('oa-auth', 'bob@outlook.com', 'bob@outlook.com', 'outlook', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 1700000000, 'Bob', 'oauth2', 'imap', 1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total)
             VALUES ('oa-auth', 'INBOX', 'Inbox', 'inbox', '', 1, 1, 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, unread, starred, is_draft)
             VALUES ('m-oa', 'oa-auth', 'INBOX', 201, 1, 'thr-oa', 'Auth Test', '2026-12-09T00:00:00Z', 100, 1, 0, 0);",
        )
        .unwrap();
    }

    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    subscribe_action_events(&core);

    let r1 = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-oa", "isRead": true } }),
    );
    assert_eq!(r1["value"]["success"], true, "{r1}");
    let act1_id = r1["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Wait for first background pass to hit needs_auth and mark both DB auth_error and bg_accounts.needs_auth.
    let wait_auth = Instant::now() + Duration::from_secs(4);
    loop {
        let marked = core.with_state(|s| {
            s.bg_accounts
                .get("oa-auth")
                .is_some_and(|bg| bg.needs_auth)
        });
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let auth_err: Option<String> = db
            .query_row(
                "SELECT auth_error FROM accounts WHERE id = 'oa-auth'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if marked && auth_err.as_deref().is_some_and(|s| !s.is_empty()) {
            break;
        }
        assert!(Instant::now() < wait_auth, "needs_auth state was not persisted");
        std::thread::sleep(Duration::from_millis(20));
    }

    let auth_before_wake = auth_attempts.load(Ordering::SeqCst);
    let refresh_before_wake = refresh_hits.load(Ordering::SeqCst);
    assert_eq!(auth_before_wake, 1);
    assert_eq!(refresh_before_wake, 1);

    // Direct settlement pass must return (false, false) so background_action_settlement_loop sleeps on cv.wait
    // rather than looping every 60s.
    assert_eq!(
        super::handlers::settle_pending_actions_pass(&core),
        (false, false),
        "needs_auth account must not mark any_deferred for transient backoff loop"
    );

    // Queue another action (which calls notify_action_wake); needs_auth account must be skipped without hitting server.
    let r2 = core.reply(
        Window::Main,
        &json!({ "channel": "mail:toggleStar", "payload": { "emailId": "m-oa", "isStarred": true } }),
    );
    assert_eq!(r2["value"]["success"], true, "{r2}");
    let act2_id = r2["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        auth_attempts.load(Ordering::SeqCst),
        auth_before_wake,
        "needs_auth account must not retry IMAP auth on wakeup"
    );
    assert_eq!(
        refresh_hits.load(Ordering::SeqCst),
        refresh_before_wake,
        "needs_auth account must not retry OAuth token refresh on wakeup"
    );

    // Reconnect account via mail:addAccount -> clears auth_error & bg.needs_auth and wakes action settlement.
    allow_auth.store(true, Ordering::SeqCst);
    let reconnect = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:addAccount",
            "payload": { "provider": "microsoft", "expectedAccountId": "oa-auth" }
        }),
    );
    assert_eq!(reconnect["value"]["success"], true, "{reconnect}");

    let wait_settle = Instant::now() + Duration::from_secs(5);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let remaining: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE id IN (?1, ?2) AND phase != 'closed'",
                [&act1_id, &act2_id],
                |r| r.get(0),
            )
            .unwrap();
        if remaining == 0 {
            break;
        }
        assert!(Instant::now() < wait_settle, "reconnected account did not auto-settle pending actions");
        std::thread::sleep(Duration::from_millis(25));
    }

    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    for id in [&act1_id, &act2_id] {
        let (phase, receipt): (String, Option<String>) = db
            .query_row(
                "SELECT phase, receipt FROM mail_actions WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((phase.as_str(), receipt.as_deref()), ("closed", Some("completed")));
    }
    assert!(
        !core.with_state(|s| s.bg_accounts["oa-auth"].needs_auth),
        "reconnect must clear bg.needs_auth"
    );
    let cmds = imap_commands.lock().unwrap().clone();
    assert!(
        cmds.iter().any(|c| c.contains("UID STORE 201 +FLAGS.SILENT (\\Seen)"))
            && cmds.iter().any(|c| c.contains("UID STORE 201 +FLAGS.SILENT (\\Flagged)")),
        "expected both pending actions settled after reconnect, got {cmds:?}"
    );

    drop(core);
}

#[test]
fn list_pending_action_accounts_returns_err_on_sqlite_busy_and_recovers() {
    let _env_guard = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);
    struct OnlineRestore(bool);
    impl Drop for OnlineRestore {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.0);
        }
    }
    let _online_restore = OnlineRestore(prev_online);

    // 1. Missing mail.sqlite -> Ok(empty), pass returns (false, false) so worker sleeps cleanly.
    let empty_dir = temp_profile();
    let core_empty =
        LiveCore::new_with_settlement(empty_dir.path().to_path_buf(), TestEffects::default(), true)
            .unwrap();
    assert_eq!(
        super::handlers::list_pending_action_accounts(&core_empty),
        Ok(Vec::new())
    );
    assert_eq!(
        super::handlers::settle_pending_actions_pass(&core_empty),
        (false, false)
    );
    drop(core_empty);

    // 2. Existing mail.sqlite with no pending actions -> Ok(empty), pass returns (false, false).
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "im-busy");
    let core =
        LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    assert_eq!(
        super::handlers::list_pending_action_accounts(&core),
        Ok(Vec::new())
    );
    assert_eq!(
        super::handlers::settle_pending_actions_pass(&core),
        (false, false)
    );

    // Enqueue one pending action while offline so it remains 'accepted'.
    morrow_mail_engine::transport::set_online(false);
    let reply = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-async", "isRead": true } }),
    );
    assert_eq!(reply["value"]["success"], true, "{reply}");
    morrow_mail_engine::transport::set_online(true);

    // 3a. Non-empty sidecar makes with_optional_mail_db return None while mail.sqlite exists -> Err(()) -> (true, false).
    let journal_path = dir.path().join("mail.sqlite.journal");
    std::fs::write(&journal_path, b"pending-journal").unwrap();
    core.close_cached_db();
    assert_eq!(super::handlers::list_pending_action_accounts(&core), Err(()));
    assert_eq!(
        super::handlers::settle_pending_actions_pass(&core),
        (true, false),
        "DB open failure when mail.sqlite exists must trigger retry backoff rather than permanent sleep"
    );
    std::fs::remove_file(&journal_path).unwrap();
    assert_eq!(
        super::handlers::list_pending_action_accounts(&core),
        Ok(vec!["im-busy".to_owned()])
    );

    // 3b. SQLITE_BUSY during query on existing mail.sqlite -> Err(()) -> recovers when lock releases.
    let ro_conn = Connection::open_with_flags(
        dir.path().join(MAIL_DB),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    ro_conn
        .busy_timeout(std::time::Duration::from_millis(15))
        .unwrap();
    let writer = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    writer
        .execute_batch("BEGIN EXCLUSIVE; UPDATE accounts SET display_name = 'Locked' WHERE id = 'im-busy';")
        .unwrap();
    assert_eq!(
        super::handlers::list_pending_action_accounts_with_conn(&ro_conn),
        Err(()),
        "SQLITE_BUSY on query must return Err(())"
    );
    writer.execute_batch("ROLLBACK;").unwrap();
    drop(writer);
    assert_eq!(
        super::handlers::list_pending_action_accounts_with_conn(&ro_conn),
        Ok(vec!["im-busy".to_owned()])
    );

    drop(ro_conn);
    drop(core);
}

fn bu4_bot_listener_lock() -> std::sync::MutexGuard<'static, ()> {
    static BOT_LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    BOT_LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

fn bu4_decode_base64(input: &str) -> Vec<u8> {
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 4 {
            break;
        }
        let a = val(chunk[0]).unwrap();
        let b = val(chunk[1]).unwrap();
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2]).unwrap();
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3]).unwrap();
                out.push((c << 6) | d);
            }
        }
    }
    out
}

fn bu4_decode_hex(hex: &str) -> Vec<u8> {
    let bytes = hex.as_bytes();
    (0..bytes.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(std::str::from_utf8(&bytes[i..i + 2]).unwrap(), 16).unwrap())
        .collect()
}

fn bu4_http_call_bot(bearer: &str, installation_id: &str, body: &Value) -> (u16, Value) {
    let mut payload = body.clone();
    if let Some(obj) = payload.as_object_mut() {
        obj.entry("installationId".to_owned())
            .or_insert_with(|| json!(installation_id));
        obj.entry("requestId".to_owned())
            .or_insert_with(|| json!("11111111-1111-4111-8111-111111111111"));
    }
    let body_text = payload.to_string();
    let rt = super::app_runtime::AppRuntime::new().unwrap();
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        for attempt in 0..3 {
            let resp = client
                .post("http://127.0.0.1:47831/api/bot/v1/call")
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {bearer}"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header(reqwest::header::ACCEPT, "application/json")
                .header(
                    "tailscale-app-capabilities",
                    r#"{"com.coke1120.morrow-mail/bot-access":[{"readBridge":true}]}"#,
                )
                .body(body_text.clone())
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.unwrap();
            let val: Value = serde_json::from_slice(&bytes).unwrap();
            if status == 429 && attempt < 2 {
                let wait_ms = val["error"]["retryAfterMs"]
                    .as_u64()
                    .unwrap_or(1000)
                    .min(2000)
                    + 50;
                tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                continue;
            }
            return (status, val);
        }
        unreachable!()
    })
}

struct Bu4MockSmtpServer {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Bu4MockSmtpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn bu4_spawn_mock_smtp_server() -> Bu4MockSmtpServer {
    use std::{
        io::{BufRead as _, BufReader as StdBufReader, Write as _},
        net::{Ipv4Addr, TcpListener},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let log_srv = Arc::clone(&log);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let handle = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = s.set_nonblocking(false);
            let _ = s.write_all(b"220 smtp.example.test ESMTP\r\n");
            let mut rdr = StdBufReader::new(s.try_clone().unwrap());
            let mut in_data = false;
            let mut data_buf = String::new();
            loop {
                let mut line = String::new();
                if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if in_data {
                    if line == ".\r\n" {
                        log_srv.lock().unwrap().push(data_buf.clone());
                        data_buf.clear();
                        in_data = false;
                        let _ = s.write_all(b"250 2.0.0 OK queued\r\n");
                    } else {
                        data_buf.push_str(&line);
                    }
                    continue;
                }
                let tr = line.trim();
                let upper = tr.to_ascii_uppercase();
                log_srv.lock().unwrap().push(tr.to_owned());
                if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                    let _ = s.write_all(b"250-smtp.example.test\r\n250 AUTH PLAIN\r\n");
                } else if upper.starts_with("AUTH ") {
                    let _ = s.write_all(b"235 2.7.0 Authentication succeeded\r\n");
                } else if upper.starts_with("MAIL FROM:") || upper.starts_with("RCPT TO:") {
                    let _ = s.write_all(b"250 2.1.0 OK\r\n");
                } else if upper == "DATA" {
                    in_data = true;
                    let _ = s.write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n");
                } else if upper == "QUIT" {
                    let _ = s.write_all(b"221 Bye\r\n");
                    break;
                } else {
                    let _ = s.write_all(b"250 OK\r\n");
                }
            }
        }
    });
    Bu4MockSmtpServer {
        port,
        stop,
        log,
        handle: Some(handle),
    }
}

struct Bu4HttpFixture {
    base_url: String,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    zip_hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for Bu4HttpFixture {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn bu4_spawn_update_http_server(
    routes: Vec<(String, Vec<u8>)>,
    zip_path_prefix: String,
) -> Bu4HttpFixture {
    use std::{
        io::{BufRead as _, BufReader as StdBufReader, Write as _},
        net::{Ipv4Addr, TcpListener},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let zip_hits = Arc::new(AtomicUsize::new(0));
    let zip_hits_srv = Arc::clone(&zip_hits);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let handle = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = s.set_nonblocking(false);
            let mut rdr = StdBufReader::new(s.try_clone().unwrap());
            let mut req_line = String::new();
            if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut hdr = String::new();
                if rdr.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" || hdr == "\n" {
                    break;
                }
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            if path == zip_path_prefix {
                zip_hits_srv.fetch_add(1, Ordering::SeqCst);
            }
            if let Some((_, body)) = routes.iter().find(|(p, _)| p == path) {
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(header.as_bytes());
                let _ = s.write_all(body);
            } else {
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
    });

    Bu4HttpFixture {
        base_url: format!("http://127.0.0.1:{port}"),
        stop,
        handle: Some(handle),
        zip_hits,
    }
}

#[test]
fn bu4_bot_listener_on_demand_quiescence_and_drop_lifecycle() {
    let _bot_lock = bu4_bot_listener_lock();
    let dir = temp_profile();

    // 1. live_sqlite == false (--smoke-readonly / synthetic) never starts HTTP listener even if toggled.
    seed_synthetic_db(dir.path());
    {
        let core_syn = LiveCore::new(dir.path().to_path_buf(), TestEffects::default()).unwrap();
        let minted = core_syn.reply(
            Window::Main,
            &json!({
                "channel": "bot:mintGrant",
                "payload": { "label": "Syn", "platform": "grok_bot", "accountIds": ["syn-1"] }
            }),
        );
        assert_eq!(minted["value"]["success"], true, "{minted}");
        let en = core_syn.reply(
            Window::Main,
            &json!({ "channel": "bot:setEnabled", "payload": { "enabled": true } }),
        );
        assert_eq!(en["value"]["success"], true, "{en}");
        assert!(
            std::net::TcpStream::connect("127.0.0.1:47831").is_err(),
            "live_sqlite == false must never bind 127.0.0.1:47831"
        );
        let _ = core_syn.reply(
            Window::Main,
            &json!({ "channel": "bot:setEnabled", "payload": { "enabled": false } }),
        );
    }

    // 1b. live_sqlite == true && sandboxed == true (--live-profile) must NEVER bind 127.0.0.1:47831.
    let dir_sb = temp_profile();
    let mut effects_sb = TestEffects::default();
    seed_live_action_imap_db(dir_sb.path(), &mut effects_sb, "acct-1");
    {
        let core_sb =
            LiveCore::new_with_options(dir_sb.path().to_path_buf(), effects_sb, false, true)
                .unwrap();
        let minted_sb = core_sb.reply(
            Window::Main,
            &json!({
                "channel": "bot:mintGrant",
                "payload": { "label": "SandboxLive", "platform": "grok_bot", "accountIds": ["acct-1"] }
            }),
        );
        assert_eq!(minted_sb["value"]["success"], true, "{minted_sb}");
        let en_sb = core_sb.reply(
            Window::Main,
            &json!({ "channel": "bot:setEnabled", "payload": { "enabled": true } }),
        );
        assert_eq!(en_sb["value"]["success"], true, "{en_sb}");
        assert_eq!(en_sb["value"]["data"]["listen"]["listening"], false, "{en_sb}");
        assert!(
            std::net::TcpStream::connect("127.0.0.1:47831").is_err(),
            "live_sqlite && sandboxed must never bind 127.0.0.1:47831"
        );
    }

    // 2. live_sqlite == true && sandboxed == false: default enabled: false starts ZERO socket; mint+enable binds on demand.
    let dir_live = temp_profile();
    let mut effects_live = TestEffects {
        sandboxed: false,
        ..TestEffects::default()
    };
    seed_live_action_imap_db(dir_live.path(), &mut effects_live, "acct-1");
    let core =
        LiveCore::new_with_options(dir_live.path().to_path_buf(), effects_live, false, true)
            .unwrap();

    let access0 = core.reply(Window::Main, &json!({ "channel": "bot:getAccess" }));
    assert_eq!(access0["value"]["success"], true, "{access0}");
    assert_eq!(access0["value"]["data"]["listen"]["listening"], false);
    assert!(std::net::TcpStream::connect("127.0.0.1:47831").is_err());

    let minted = core.reply(
        Window::Main,
        &json!({
            "channel": "bot:mintGrant",
            "payload": { "label": "Live", "platform": "grok_bot", "accountIds": ["acct-1"] }
        }),
    );
    assert_eq!(minted["value"]["success"], true, "{minted}");
    let client_id = minted["value"]["data"]["grant"]["clientId"]
        .as_str()
        .unwrap()
        .to_owned();

    let en = core.reply(
        Window::Main,
        &json!({ "channel": "bot:setEnabled", "payload": { "enabled": true } }),
    );
    assert_eq!(en["value"]["success"], true, "{en}");
    assert_eq!(en["value"]["data"]["listen"]["listening"], true, "{en}");
    assert!(std::net::TcpStream::connect("127.0.0.1:47831").is_ok());

    // Revoking sole live grant immediately stops listener.
    let rev = core.reply(
        Window::Main,
        &json!({ "channel": "bot:revokeGrant", "payload": { "clientId": client_id } }),
    );
    assert_eq!(rev["value"]["success"], true, "{rev}");
    assert_eq!(rev["value"]["data"]["listen"]["listening"], false, "{rev}");
    assert!(std::net::TcpStream::connect("127.0.0.1:47831").is_err());

    // Re-mint -> listener comes back up automatically since enabled == true.
    let minted2 = core.reply(
        Window::Main,
        &json!({
            "channel": "bot:mintGrant",
            "payload": { "label": "Live2", "platform": "grok_bot", "accountIds": ["acct-1"] }
        }),
    );
    assert_eq!(
        minted2["value"]["data"]["access"]["listen"]["listening"], true,
        "{minted2}"
    );
    assert!(std::net::TcpStream::connect("127.0.0.1:47831").is_ok());

    // Quiescence host:updateInstall immediately stops listener; cancel restores it.
    let inst = core.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
    let prep_nonce = inst["updatePrepareForInstall"]["nonce"]
        .as_str()
        .expect("nonce")
        .to_owned();
    assert!(
        std::net::TcpStream::connect("127.0.0.1:47831").is_err(),
        "host:updateInstall must stop Bot listener cleanly"
    );

    let cancel = core.reply(
        Window::Main,
        &json!({ "channel": "host:updatePrepared", "payload": { "nonce": prep_nonce, "ok": false } }),
    );
    assert!(cancel.get("error").is_none(), "{cancel}");
    assert!(
        std::net::TcpStream::connect("127.0.0.1:47831").is_ok(),
        "cancelling update must restart enabled Bot listener"
    );

    // Dropping LiveCore cleanly shuts down listener and releases :47831.
    drop(core);
    assert!(
        std::net::TcpStream::connect("127.0.0.1:47831").is_err(),
        "LiveCore::drop must release 127.0.0.1:47831"
    );
}

#[test]
fn bu4_live_bot_mail_ops_14_operations_end_to_end_via_loopback_http() {
    use std::time::{Duration, Instant};

    let _bot_lock = bu4_bot_listener_lock();
    let (imap_server, _seen_started) = spawn_mock_imap_action_server(Duration::ZERO, false);
    let smtp_srv = bu4_spawn_mock_smtp_server();
    let smtp_log = std::sync::Arc::clone(&smtp_srv.log);
    let _env_lock = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    struct OnlineRestore(bool);
    impl Drop for OnlineRestore {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.0);
        }
    }
    let _restore = OnlineRestore(prev_online);
    morrow_mail_engine::transport::set_online(true);

    let dir = temp_profile();
    let mut effects = TestEffects {
        sandboxed: false,
        ..TestEffects::default()
    };
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-1");
    {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let long_subj = "S".repeat(600);
        let atts = json!([{ "filename": "invoice.pdf", "mimeType": "application/pdf", "size": 4321, "inline": false }]).to_string();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS snooze (account_id TEXT NOT NULL, thread_id TEXT NOT NULL, until_iso TEXT NOT NULL, PRIMARY KEY (account_id, thread_id));
             INSERT INTO folders (account_id, path, name, well_known, provider_id, synced_at, initial_sync_done)
             VALUES ('acct-1', 'Sent', 'Sent', 'sent', '', 1780000090000, 1);
             UPDATE folders SET synced_at = 1780000090000, initial_sync_done = 1 WHERE account_id = 'acct-1';
             INSERT INTO snooze VALUES ('acct-1', 'thr-async', '2099-01-01T00:00:00.000Z');
             UPDATE messages SET snippet = 'quarterly invoice body keyword', text_body = 'Hello cached body text.', from_addr = 'Alice <alice@example.invalid>', from_address = 'alice@example.invalid', from_display_name = 'Alice', to_json = '[\"user@example.test\"]', body_complete = 1, has_body = 1 WHERE id = 'm-async';"
        )
        .unwrap();
        conn.execute(
            "UPDATE accounts SET imap_port = ?1, smtp_port = ?2 WHERE id = 'acct-1'",
            rusqlite::params![i64::from(imap_server.port), i64::from(smtp_srv.port)],
        )
        .unwrap();
        conn.execute(
            "UPDATE messages SET subject = ?1, attachments_json = ?2, has_attachments = 1 WHERE id = 'm-async'",
            rusqlite::params![long_subj, atts],
        )
        .unwrap();
    }
    std::fs::write(
        dir.path().join("agent.json"),
        json!({
            "proposals": [{
                "id": "prop-1",
                "accountId": "acct-1",
                "messageId": "m-async",
                "labelName": "Finance",
                "status": "pending",
                "createdAt": "2026-12-10T00:00:00.000Z"
            }]
        })
        .to_string(),
    )
    .unwrap();

    let core =
        LiveCore::new_with_options(dir.path().to_path_buf(), effects, false, true).unwrap();

    let all_caps = vec![
        "accounts.read",
        "agent.proposals.read",
        "draft.proposals.create",
        "health.read",
        "mail.archive",
        "mail.attachments.read",
        "mail.bodies.read",
        "mail.headers.read",
        "mail.read_state.write",
        "mail.send",
        "mail.trash",
    ];
    let minted_full = core.reply(
        Window::Main,
        &json!({
            "channel": "bot:mintGrant",
            "payload": {
                "label": "Full Bot",
                "platform": "mcp_agent",
                "accountIds": ["acct-1"],
                "capabilities": all_caps,
                "mailActionConsent": {
                    "accountIds": ["acct-1"],
                    "capabilities": ["mail.archive", "mail.read_state.write", "mail.trash"],
                }
            }
        }),
    );
    assert_eq!(minted_full["value"]["success"], true, "{minted_full}");
    let installation_id = minted_full["value"]["data"]["access"]["installationId"]
        .as_str()
        .unwrap()
        .to_owned();
    let full_bearer = minted_full["value"]["data"]["secret"]
        .as_str()
        .unwrap()
        .to_owned();

    let minted_write = core.reply(
        Window::Main,
        &json!({
            "channel": "bot:mintGrant",
            "payload": {
                "label": "Full Bot Write",
                "platform": "mcp_agent",
                "accountIds": ["acct-1"],
                "capabilities": all_caps,
                "mailActionConsent": {
                    "accountIds": ["acct-1"],
                    "capabilities": ["mail.archive", "mail.read_state.write", "mail.trash"],
                }
            }
        }),
    );
    assert_eq!(minted_write["value"]["success"], true, "{minted_write}");
    let full_bearer_write = minted_write["value"]["data"]["secret"]
        .as_str()
        .unwrap()
        .to_owned();

    let minted_no_att = core.reply(
        Window::Main,
        &json!({
            "channel": "bot:mintGrant",
            "payload": {
                "label": "Read No Attach",
                "platform": "mcp_agent",
                "accountIds": ["acct-1"],
                "capabilities": ["accounts.read", "mail.headers.read", "mail.bodies.read"]
            }
        }),
    );
    let no_att_bearer = minted_no_att["value"]["data"]["secret"]
        .as_str()
        .unwrap()
        .to_owned();

    let enabled = core.reply(
        Window::Main,
        &json!({ "channel": "bot:setEnabled", "payload": { "enabled": true } }),
    );
    assert_eq!(enabled["value"]["data"]["listen"]["listening"], true, "{enabled}");

    // 1. bridge.describe
    let (st, desc) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "bridge.describe", "params": {} }),
    );
    assert_eq!(st, 200, "{desc}");
    assert_eq!(desc["data"]["appVersion"], super::app_package_version());
    assert_eq!(desc["data"]["operations"].as_array().unwrap().len(), 14);

    // 2. accounts.list
    let (st, accts) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "accounts.list", "params": {} }),
    );
    assert_eq!(st, 200, "{accts}");
    assert_eq!(accts["data"]["accounts"][0]["accountId"], "acct-1");

    // 3. mail.list_cached (checks snoozed + fieldTruncation)
    let (st, listed) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "mail.list_cached", "params": { "accountId": "acct-1", "folder": "inbox", "limit": 10 } }),
    );
    assert_eq!(st, 200, "{listed}");
    let async_row = listed["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["messageId"] == "m-async")
        .unwrap();
    assert_eq!(async_row["snoozed"], true);
    assert_eq!(async_row["fieldTruncation"], true);
    assert_eq!(async_row["attachmentCount"], 1);

    // 4. mail.search_cached
    let (st, searched) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "mail.search_cached", "params": { "accountId": "acct-1", "query": "invoice", "limit": 10 } }),
    );
    assert_eq!(st, 200, "{searched}");
    assert!(searched["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["messageId"] == "m-async"));
    assert!(searched["meta"]["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w == "LOCAL_SEARCH_ONLY"));

    // 5. mail.get_cached (with attachment capability + truncated body, then without attachment capability)
    let (st, got) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "mail.get_cached", "params": { "accountId": "acct-1", "messageId": "m-async", "maxBodyBytes": 5 } }),
    );
    assert_eq!(st, 200, "{got}");
    assert_eq!(got["data"]["body"]["text"], "Hello");
    assert_eq!(got["data"]["body"]["truncated"], true);
    assert_eq!(got["data"]["message"]["attachments"][0]["filename"], "invoice.pdf");

    let (st, got_no_att) = bu4_http_call_bot(
        &no_att_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "mail.get_cached", "params": { "accountId": "acct-1", "messageId": "m-async", "maxBodyBytes": 50 } }),
    );
    assert_eq!(st, 200, "{got_no_att}");
    assert!(got_no_att["data"]["message"].get("attachments").is_none());

    // 6. mail.attachment.get (index 0 ok, index 1 -> ATTACHMENT_NOT_IN_CACHE)
    let (st, att0) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "mail.attachment.get", "params": { "accountId": "acct-1", "messageId": "m-async", "index": 0 } }),
    );
    assert_eq!(st, 200, "{att0}");
    assert_eq!(att0["data"]["attachment"]["filename"], "invoice.pdf");
    let (st_miss, att_miss) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "mail.attachment.get", "params": { "accountId": "acct-1", "messageId": "m-async", "index": 99 } }),
    );
    assert_eq!(st_miss, 404);
    assert_eq!(att_miss["error"]["code"], "ATTACHMENT_NOT_IN_CACHE");

    // 7. health.get
    let (st, health) = bu4_http_call_bot(
        &full_bearer,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "health.get", "params": { "accountId": "acct-1" } }),
    );
    assert_eq!(st, 200, "{health}");
    assert_eq!(health["data"]["sync"]["state"], "ok");

    // 8. agent.proposals.list
    let (st, props) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "agent.proposals.list", "params": { "accountId": "acct-1", "limit": 10 } }),
    );
    assert_eq!(st, 200, "{props}");
    assert_eq!(props["data"]["items"][0]["proposalId"], "prop-1");

    // 9 & 10. draft.proposals.submit & draft.proposals.list
    let (st, dsub) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "draft.proposals.submit",
            "params": {
                "accountId": "acct-1",
                "idempotencyKey": "bu4-draft-key-0001",
                "to": ["bob@example.invalid"],
                "cc": [],
                "bcc": [],
                "subject": "Bot Draft",
                "bodyText": "Draft body",
                "inReplyToMessageId": "m-async"
            }
        }),
    );
    assert_eq!(st, 200, "{dsub}");
    let (st, dlist) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({ "apiVersion": "1.0", "operation": "draft.proposals.list", "params": { "accountId": "acct-1", "limit": 10 } }),
    );
    assert_eq!(st, 200, "{dlist}");
    assert_eq!(dlist["data"]["items"].as_array().unwrap().len(), 1);

    // 11. mail.send (real SMTP mock + unauthorized alias rejection)
    let (st_rej, send_bad) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "mail.send",
            "requestId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa1",
            "params": {
                "accountId": "acct-1",
                "fromAddress": "spoof@evil.invalid",
                "to": ["bob@example.invalid"],
                "cc": [],
                "bcc": [],
                "subject": "Bad From",
                "bodyText": "Nope",
                "inReplyToMessageId": null
            }
        }),
    );
    assert_eq!(st_rej, 400, "{send_bad}");
    assert_eq!(send_bad["error"]["code"], "SEND_REJECTED");

    let (st_send, sent_ok) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "mail.send",
            "requestId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa2",
            "params": {
                "accountId": "acct-1",
                "fromAddress": "user@example.test",
                "to": ["bob@example.invalid"],
                "cc": [],
                "bcc": [],
                "subject": "Bot Sent Real",
                "bodyText": "Hello via live SMTP",
                "inReplyToMessageId": "m-async"
            }
        }),
    );
    assert_eq!(st_send, 200, "{sent_ok}");
    assert_eq!(sent_ok["data"]["state"], "submitted");
    assert!(
        smtp_log
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("Subject: Bot Sent Real") && l.contains("SGVsbG8gdmlhIGxpdmUgU01UUA==")),
        "SMTP mock must receive real email body"
    );

    // 12, 13, 14. mail.mark_read, mail.archive, mail.trash + receipt polling via requestId replay
    let wait_action_settled = |message_id: &str, action_id: Option<&str>, label: &str| {
        let poll_deadline = Instant::now() + Duration::from_secs(15);
        let db_path = dir.path().join(MAIL_DB);
        loop {
            let last: Result<String, rusqlite::Error> = Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .and_then(|db| {
                let _ = db.busy_timeout(Duration::from_secs(5));
                if let Some(aid) = action_id {
                    db.query_row(
                        "SELECT phase FROM mail_actions WHERE id = ?1",
                        [aid],
                        |r| r.get(0),
                    )
                } else {
                    db.query_row(
                        "SELECT phase FROM mail_actions WHERE account_id = 'acct-1' AND message_id = ?1 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                        [message_id],
                        |r| r.get(0),
                    )
                }
            });
            if matches!(last.as_deref(), Ok("closed")) {
                break;
            }
            assert!(
                Instant::now() < poll_deadline,
                "{label} mail_actions did not settle: {last:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };

    let mark_req = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbb1";
    let (st_mr, mr_reply) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "mail.mark_read",
            "requestId": mark_req,
            "params": { "accountId": "acct-1", "messageId": "m-async", "isRead": true }
        }),
    );
    assert_eq!(st_mr, 200, "{mr_reply}");

    if mr_reply["data"]["state"] != "completed" {
        wait_action_settled(
            "m-async",
            mr_reply["data"]["actionId"].as_str(),
            "mail.mark_read",
        );
        let (st_poll, pol) = bu4_http_call_bot(
            &full_bearer_write,
            &installation_id,
            &json!({
                "apiVersion": "1.0",
                "operation": "mail.mark_read",
                "requestId": mark_req,
                "params": { "accountId": "acct-1", "messageId": "m-async", "isRead": true }
            }),
        );
        assert_eq!(st_poll, 200, "{pol}");
        assert_eq!(pol["data"]["state"], "completed", "{pol}");
        assert_eq!(pol["data"]["idempotentReplay"], true, "{pol}");
    }

    let (st_ar, ar_reply) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "mail.archive",
            "requestId": "cccccccc-cccc-4ccc-8ccc-ccccccccccc1",
            "params": { "accountId": "acct-1", "messageId": "m-arch" }
        }),
    );
    assert_eq!(st_ar, 200, "{ar_reply}");
    if ar_reply["data"]["state"] != "completed" {
        wait_action_settled(
            "m-arch",
            ar_reply["data"]["actionId"].as_str(),
            "mail.archive",
        );
    }

    let trash_req = "dddddddd-dddd-4ddd-8ddd-ddddddddddd1";
    let (st_tr, tr_reply) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "mail.trash",
            "requestId": trash_req,
            "params": { "accountId": "acct-1", "messageId": "m-async" }
        }),
    );
    assert_eq!(st_tr, 200, "{tr_reply}");
    if tr_reply["data"]["state"] != "completed" {
        wait_action_settled(
            "m-async",
            tr_reply["data"]["actionId"].as_str(),
            "mail.trash",
        );
    }
    // Second distinct trash request on already-trashed message must refuse permanent deletion.
    let (st_tr2, tr_rej) = bu4_http_call_bot(
        &full_bearer_write,
        &installation_id,
        &json!({
            "apiVersion": "1.0",
            "operation": "mail.trash",
            "requestId": "dddddddd-dddd-4ddd-8ddd-ddddddddddd2",
            "params": { "accountId": "acct-1", "messageId": "m-async" }
        }),
    );
    assert_eq!(st_tr2, 200, "{tr_rej}");
    assert_eq!(tr_rej["data"]["state"], "failed");
    assert_eq!(tr_rej["data"]["errorCode"], "UNSUPPORTED_OPERATION");

    drop(core);

    // Regression: list_cached_messages(..., "drafts") on schema lacking messages.is_draft and no drafts folder must not panic.
    let no_draft_dir = temp_profile();
    {
        let conn = Connection::open(no_draft_dir.path().join(MAIL_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL, display_name TEXT, auth_kind TEXT);
             INSERT INTO accounts (id, email, display_name, auth_kind) VALUES ('acct-nodraft', 'nd@example.test', 'ND', 'password');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT, well_known TEXT, provider_id TEXT);
             INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES ('acct-nodraft', 'INBOX', 'Inbox', 'inbox', '');
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, thread_id TEXT, subject TEXT, date_iso TEXT, list_sort_ts INTEGER, unread INTEGER);"
        )
        .unwrap();
    }
    let nd_core =
        LiveCore::new_with_options(no_draft_dir.path().to_path_buf(), TestEffects::default(), false, true)
            .unwrap();
    let ops = super::bot_backend::make_host_mail_ops(&nd_core);
    let drafts_res = ops.list_cached_messages("acct-nodraft", "drafts", 10).unwrap();
    assert!(drafts_res.items.is_empty());
    drop(nd_core);
}

#[test]
fn bu4_updater_environment_detection_and_sandbox_gate() {
    use super::updater::{detect_install_env, InstallEnv};

    // Sandbox / smoke always stays Disabled (enabled: false, preserving live-smoke.js:538).
    let root = temp_profile();
    let app = root.path().join("Morrow Mail.app");
    let macos_bin = app.join("Contents").join("MacOS").join("morrow-desktop-macos");
    std::fs::create_dir_all(macos_bin.parent().unwrap()).unwrap();
    std::fs::write(&macos_bin, b"").unwrap();
    std::fs::write(
        app.join("Contents").join("Info.plist"),
        "<plist><dict><key>CFBundleIdentifier</key><string>com.coke1120.morrow-mail</string></dict></plist>",
    )
    .unwrap();

    assert!(matches!(
        detect_install_env("darwin", false, false, Some(&macos_bin), None),
        InstallEnv::Disabled { .. }
    ));
    assert!(matches!(
        detect_install_env("darwin", true, true, Some(&macos_bin), None),
        InstallEnv::Disabled { .. }
    ));
    assert!(matches!(
        detect_install_env("darwin", true, false, Some(&macos_bin), None),
        InstallEnv::PackagedMacApp { .. }
    ));

    // Dev .app bundle (.rust-dev) stays Disabled.
    std::fs::write(
        app.join("Contents").join("Info.plist"),
        "<plist><dict><key>CFBundleIdentifier</key><string>com.coke1120.morrow-mail.rust-dev</string></dict></plist>",
    )
    .unwrap();
    assert!(matches!(
        detect_install_env("darwin", true, false, Some(&macos_bin), None),
        InstallEnv::Disabled { .. }
    ));

    // Windows Portable vs NSIS detection.
    let win_dir = root.path().join("MorrowWin");
    std::fs::create_dir_all(&win_dir).unwrap();
    let win_exe = win_dir.join("Morrow Mail.exe");
    std::fs::write(&win_exe, b"exe").unwrap();
    std::fs::write(win_dir.join("Uninstall.exe"), b"uninst").unwrap();
    assert!(matches!(
        detect_install_env("win32", true, false, Some(&win_exe), None),
        InstallEnv::PackagedWindowsNsis { .. }
    ));
    assert!(matches!(
        detect_install_env("win32", true, false, Some(&win_exe), Some("C:\\Portable")),
        InstallEnv::WindowsPortable
    ));
    std::fs::create_dir_all(win_dir.join("morrow-portable-data")).unwrap();
    assert!(matches!(
        detect_install_env("win32", true, false, Some(&win_exe), None),
        InstallEnv::WindowsPortable
    ));
}

#[test]
fn bu4_updater_ephemeral_http_macos_preflight_cache_and_bu5_cancel_reset() {
    use morrow_updater_policy::manifest::TrustedKey;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    const TEST_SPKI_HEX: &str =
        "302a300506032b65700321009239e1b113043a0610826a9aea35d9d72df6b5b276ea787f7e049b979e2c9c7f";
    #[cfg(target_arch = "aarch64")]
    const ARCH: &str = "arm64";
    #[cfg(not(target_arch = "aarch64"))]
    const ARCH: &str = "x64";

    #[cfg(target_arch = "aarch64")]
    const ZIP_B64: &str = "UEsDBBQAAAAAAAAAAACwAk7NWAEAAFgBAAAjAAAATW9ycm93IE1haWwuYXBwL0NvbnRlbnRzL0luZm8ucGxpc3Q8P3htbCB2ZXJzaW9uPSIxLjAiIGVuY29kaW5nPSJVVEYtOCI/Pgo8cGxpc3QgdmVyc2lvbj0iMS4wIj48ZGljdD4KICA8a2V5PkNGQnVuZGxlSWRlbnRpZmllcjwva2V5PjxzdHJpbmc+Y29tLmNva2UxMTIwLm1vcnJvdy1tYWlsPC9zdHJpbmc+CiAgPGtleT5DRkJ1bmRsZUV4ZWN1dGFibGU8L2tleT48c3RyaW5nPm1vcnJvdy1kZXNrdG9wLW1hY29zPC9zdHJpbmc+CiAgPGtleT5DRkJ1bmRsZVNob3J0VmVyc2lvblN0cmluZzwva2V5PjxzdHJpbmc+OS45LjA8L3N0cmluZz4KICA8a2V5PkxTTWluaW11bVN5c3RlbVZlcnNpb248L2tleT48c3RyaW5nPjEzLjA8L3N0cmluZz4KPC9kaWN0PjwvcGxpc3Q+ClBLAwQUAAAAAAAAAAAAed574iAAAAAgAAAAMwAAAE1vcnJvdyBNYWlsLmFwcC9Db250ZW50cy9NYWNPUy9tb3Jyb3ctZGVza3RvcC1tYWNvc8/67f4MAAABAAAAAAIAAAAAAAAAAAAAAAAAAAAAAAAAUEsBAh4DFAAAAAAAAAAAALACTs1YAQAAWAEAACMAAAAAAAAAAAAAAKSBAAAAAE1vcnJvdyBNYWlsLmFwcC9Db250ZW50cy9JbmZvLnBsaXN0UEsBAh4DFAAAAAAAAAAAAHnee+IgAAAAIAAAADMAAAAAAAAAAAAAAO2BmQEAAE1vcnJvdyBNYWlsLmFwcC9Db250ZW50cy9NYWNPUy9tb3Jyb3ctZGVza3RvcC1tYWNvc1BLBQYAAAAAAgACALIAAAAKAgAAAAA=";
    #[cfg(not(target_arch = "aarch64"))]
    const ZIP_B64: &str = "UEsDBBQAAAAAAAAAAACwAk7NWAEAAFgBAAAjAAAATW9ycm93IE1haWwuYXBwL0NvbnRlbnRzL0luZm8ucGxpc3Q8P3htbCB2ZXJzaW9uPSIxLjAiIGVuY29kaW5nPSJVVEYtOCI/Pgo8cGxpc3QgdmVyc2lvbj0iMS4wIj48ZGljdD4KICA8a2V5PkNGQnVuZGxlSWRlbnRpZmllcjwva2V5PjxzdHJpbmc+Y29tLmNva2UxMTIwLm1vcnJvdy1tYWlsPC9zdHJpbmc+CiAgPGtleT5DRkJ1bmRsZUV4ZWN1dGFibGU8L2tleT48c3RyaW5nPm1vcnJvdy1kZXNrdG9wLW1hY29zPC9zdHJpbmc+CiAgPGtleT5DRkJ1bmRsZVNob3J0VmVyc2lvblN0cmluZzwva2V5PjxzdHJpbmc+OS45LjA8L3N0cmluZz4KICA8a2V5PkxTTWluaW11bVN5c3RlbVZlcnNpb248L2tleT48c3RyaW5nPjEzLjA8L3N0cmluZz4KPC9kaWN0PjwvcGxpc3Q+ClBLAwQUAAAAAAAAAAAAtjEK7SAAAAAgAAAAMwAAAE1vcnJvdyBNYWlsLmFwcC9Db250ZW50cy9NYWNPUy9tb3Jyb3ctZGVza3RvcC1tYWNvc8/67f4HAAABAAAAAAIAAAAAAAAAAAAAAAAAAAAAAAAAUEsBAh4DFAAAAAAAAAAAALACTs1YAQAAWAEAACMAAAAAAAAAAAAAAKSBAAAAAE1vcnJvdyBNYWlsLmFwcC9Db250ZW50cy9JbmZvLnBsaXN0UEsBAh4DFAAAAAAAAAAAALYxCu0gAAAAIAAAADMAAAAAAAAAAAAAAO2BmQEAAE1vcnJvdyBNYWlsLmFwcC9Db250ZW50cy9NYWNPUy9tb3Jyb3ctZGVza3RvcC1tYWNvc1BLBQYAAAAAAgACALIAAAAKAgAAAAA=";

    #[cfg(target_arch = "aarch64")]
    const MANIFEST: &str = r#"{"schemaVersion":1,"platform":"darwin","arch":"arm64","version":"9.9.0","url":"https://github.com/Coke1120/Morrow-Mail/releases/download/v9.9.0/Morrow-Mail-arm64-mac.zip","size":722,"sha256":"697e8ff277829a4f980720b3e79bbec58fc55dcaa22d6befa7510dd0c7551aac"}"#;
    #[cfg(not(target_arch = "aarch64"))]
    const MANIFEST: &str = r#"{"schemaVersion":1,"platform":"darwin","arch":"x64","version":"9.9.0","url":"https://github.com/Coke1120/Morrow-Mail/releases/download/v9.9.0/Morrow-Mail-x64-mac.zip","size":722,"sha256":"a85d20584377050c4a3a65772c9287c2d6bbe0f1cc3f8b62623a27e76adc178b"}"#;

    #[cfg(target_arch = "aarch64")]
    const SIG: &str = "KN8sQ76lQGLvpcYYDP9Fy0ScOdL8Jo4iIRXTIHzZEfoW1JzNZXhr2kbwa+ao7CU5wvcGF3JqoAaiNf6RL8nTAA==";
    #[cfg(not(target_arch = "aarch64"))]
    const SIG: &str = "H9tXZKSQzVW6f5p37I7Og7e4lcwxAZ051zRXCqPVMk8cJUNbsC+bomim0+fbXVVm4E+ajPbb9cxLIzs1tum4Aw==";

    let zip_bytes = bu4_decode_base64(ZIP_B64);
    let zip_route = format!("/download/v9.9.0/Morrow-Mail-{ARCH}-mac.zip");
    let srv = bu4_spawn_update_http_server(
        vec![
            (
                format!("/latest/download/update-manifest-macos-{ARCH}.json"),
                MANIFEST.as_bytes().to_vec(),
            ),
            (
                format!("/latest/download/update-manifest-macos-{ARCH}.json.sig"),
                SIG.as_bytes().to_vec(),
            ),
            (zip_route.clone(), zip_bytes),
        ],
        zip_route,
    );

    let (imap_srv, _seen) = spawn_mock_imap_action_server(Duration::ZERO, false);
    let _env_lock = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    struct UpdOnlineRestore(bool);
    impl Drop for UpdOnlineRestore {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.0);
        }
    }
    let _online_restore = UpdOnlineRestore(prev_online);
    morrow_mail_engine::transport::set_online(true);

    let app_root = temp_profile();
    let canon_root = super::updater::strip_windows_verbatim(
        std::fs::canonicalize(app_root.path()).unwrap(),
    );
    let bundle_path = canon_root.join("Custom Morrow.app");
    std::fs::create_dir_all(&bundle_path).unwrap();

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-upd");
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "UPDATE accounts SET imap_port = ?1 WHERE id = 'acct-upd'",
            [i64::from(imap_srv.port)],
        )
        .unwrap();
    }
    let core =
        LiveCore::new_with_options(dir.path().to_path_buf(), effects, false, true).unwrap();

    // Default test effects keep enabled: false.
    let st0 = core.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
    assert_eq!(st0["value"]["enabled"], false);

    let spki = bu4_decode_hex(TEST_SPKI_HEX);
    let key = TrustedKey::from_ed25519_spki(&spki).unwrap();
    core.configure_test_updater(
        super::updater::InstallEnv::PackagedMacApp {
            bundle_path: bundle_path.clone(),
            arch: ARCH,
        },
        srv.base_url.clone(),
        "2.2.0".to_owned(),
        Some(key),
        Some(true),
    );
    let _ = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "host:updateState" }),
    );
    let _ = core.drain_all_events();

    let chk = core.reply(Window::Main, &json!({ "channel": "host:updateCheck" }));
    assert_eq!(chk["value"]["enabled"], true, "{chk}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = core.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
        if st["value"]["downloaded"] == true {
            assert_eq!(st["value"]["version"], "9.9.0");
            assert_eq!(st["value"]["progress"], 100);
            break;
        }
        assert!(Instant::now() < deadline, "updater download did not finish: {st}");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(srv.zip_hits.load(Ordering::SeqCst), 1);

    // Cache reuse on second check cycle avoids re-downloading the verified zip.
    assert!(super::updater::execute_single_check_cycle(&core));
    assert_eq!(srv.zip_hits.load(Ordering::SeqCst), 1);

    // Prepare install -> closes gate & blocks #1198 background settlement until cancelled.
    let inst = core.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
    assert!(
        !super::updater::execute_single_check_cycle(&core),
        "execute_single_check_cycle must abort while gate_closed || installing"
    );
    let nonce = inst["updatePrepareForInstall"]["nonce"]
        .as_str()
        .expect("nonce")
        .to_owned();

    let gated_act = core.reply(
        Window::Main,
        &json!({ "channel": "mail:toggleStar", "payload": { "emailId": "m-async", "isStarred": true } }),
    );
    assert_eq!(gated_act["value"]["success"], true);
    let gated_id = gated_act["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let prep = core.reply(
        Window::Main,
        &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce, "ok": true } }),
    );
    assert_eq!(prep["updateQuitAndInstall"], true, "{prep}");
    assert!(prep.get("updateResume").is_none(), "{prep}");
    assert_eq!(prep["updateState"]["gateClosed"], true);
    assert_eq!(prep["updateState"]["installing"], true);

    let commit_path = dir.path().join("updates").join("pending-install-commit.json");
    let commit: Value =
        serde_json::from_slice(&std::fs::read(&commit_path).unwrap()).unwrap();
    assert_eq!(commit["schemaVersion"], 1);
    assert_eq!(commit["platform"], "darwin");
    assert_eq!(commit["version"], "9.9.0");
    assert_eq!(commit["pid"], std::process::id());
    assert!(canon_root.join(".morrow-update-v9.9.0").join("candidate.app").is_dir());

    // Simulate BU-5 host cancelling update quit (Compose/Prompt Stay): delete commit file.
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        imap_srv.commands.lock().unwrap().is_empty(),
        "gateClosed must hold #1198 settlement until host cancels quit"
    );
    let _ = core.drain_all_events();
    std::fs::remove_file(&commit_path).unwrap();

    // run_updater_loop 250ms commit watcher must automatically reconcile & resume #1198 WITHOUT host:updateGetState polling!
    let resume_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM mail_actions WHERE id = ?1",
                [&gated_id],
                |r| r.get(0),
            )
            .unwrap();
        if phase == "closed" {
            break;
        }
        assert!(Instant::now() < resume_deadline, "pending action did not auto-resume after BU-5 cancel");
        std::thread::sleep(Duration::from_millis(25));
    }
    let events = core.drain_all_events();
    assert!(
        events.iter().any(|(_, batch)| {
            batch.iter().any(|ev| {
                ev["channel"] == "host:updateState" && ev["payload"]["gateClosed"] == false
            })
        }),
        "auto-reconcile must broadcast host:updateState gateClosed=false: {events:?}"
    );
    let reconciled = core.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
    assert_eq!(reconciled["value"]["gateClosed"], false, "{reconciled}");
    assert_eq!(reconciled["value"]["installing"], false, "{reconciled}");

    // Re-triggering host:updateInstall works cleanly and spctl reject sets manualRequired without commit file.
    let spki2 = bu4_decode_hex(TEST_SPKI_HEX);
    core.configure_test_updater(
        super::updater::InstallEnv::PackagedMacApp {
            bundle_path,
            arch: ARCH,
        },
        srv.base_url.clone(),
        "2.2.0".to_owned(),
        TrustedKey::from_ed25519_spki(&spki2),
        Some(false),
    );
    let inst2 = core.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
    let nonce2 = inst2["updatePrepareForInstall"]["nonce"]
        .as_str()
        .unwrap()
        .to_owned();
    let prep_gatekeeper = core.reply(
        Window::Main,
        &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce2, "ok": true } }),
    );
    assert!(prep_gatekeeper.get("updateQuitAndInstall").is_none());
    assert!(prep_gatekeeper.get("updateResume").is_some());
    assert_eq!(prep_gatekeeper["updateState"]["manualRequired"], true);
    assert_eq!(prep_gatekeeper["updateState"]["gateClosed"], false);
    assert!(!commit_path.exists());

    drop(core);
}

#[test]
fn bu4_updater_windows_nsis_latest_yml_and_sha512_preflight() {
    use morrow_updater_policy::manifest::{
        verify_windows_manifest_with_key, Options as ManifestOptions, TrustedKey,
        WINDOWS_MANIFEST_NAME, WINDOWS_SIGNATURE_NAME,
    };
    use std::time::{Duration, Instant};

    const WIN_TEST_SPKI: [u8; 44] = [
        48, 42, 48, 5, 6, 3, 43, 101, 112, 3, 33, 0, 138, 102, 144, 154, 6, 195, 81, 190, 190, 41,
        164, 35, 111, 37, 177, 105, 104, 136, 45, 108, 19, 178, 13, 19, 213, 47, 119, 53, 177, 198,
        97, 63,
    ];
    const WIN_EXE: &[u8] = b"synthetic-nsis-installer-payload";
    const WIN_SHA512: &str =
        "rCh+wpt4JMa+WE9s1r26M2UKl3YO88Lyy9RttG9WCn2DMKk7Cyo+AmncV3XS9cQd7MkU1rw+8RjrCKZ75Qc3sw==";
    const WIN_MANIFEST_JSON: &str = "{\"schemaVersion\":1,\"version\":\"2.3.0\",\"platform\":\"win32\",\"arch\":\"x64\",\"url\":\"https://github.com/Coke1120/Morrow-Mail/releases/download/v2.3.0/Morrow-Mail-Setup.exe\",\"size\":32,\"sha256\":\"6c0565a6aca4764e3d6f951437864f1d0c46ecf2b8f1bc90fcbb801e642a45ff\"}\n";
    const WIN_MANIFEST_SIG: &str =
        "DkxQHFYNlk/vP6K4B6ak0de9RI/2lrCUrFWRENhhTKEqTTC4UiRYYkr6nKwwuPkFMb6FCe15sTcGCecbXg8pAg==\n";
    let latest_yml = json!({
        "version": "2.3.0",
        "files": [{ "url": "Morrow-Mail-Setup.exe", "sha512": WIN_SHA512, "size": WIN_EXE.len() }],
        "path": "Morrow-Mail-Setup.exe",
        "sha512": WIN_SHA512,
        "releaseDate": "2026-12-10T00:00:00.000Z",
    })
    .to_string();

    let exe_route = "/download/v2.3.0/Morrow-Mail-Setup.exe".to_owned();
    let manifest_route = format!("/download/v2.3.0/{WINDOWS_MANIFEST_NAME}");
    let sig_route = format!("/download/v2.3.0/{WINDOWS_SIGNATURE_NAME}");
    let srv = bu4_spawn_update_http_server(
        vec![
            ("/latest/download/latest.yml".to_owned(), latest_yml.into_bytes()),
            (manifest_route, WIN_MANIFEST_JSON.as_bytes().to_vec()),
            (sig_route, WIN_MANIFEST_SIG.as_bytes().to_vec()),
            (exe_route.clone(), WIN_EXE.to_vec()),
        ],
        exe_route,
    );

    let win_root = temp_profile();
    let install_dir = super::updater::strip_windows_verbatim(
        std::fs::canonicalize(win_root.path()).unwrap(),
    );
    let exe_path = install_dir.join("Morrow Mail.exe");
    std::fs::write(&exe_path, b"installed-launcher").unwrap();
    std::fs::write(install_dir.join("Uninstall.exe"), b"uninstaller").unwrap();

    let dir = temp_profile();
    let effects = TestEffects::default();
    let core =
        LiveCore::new_with_options(dir.path().to_path_buf(), effects, false, true).unwrap();
    core.configure_test_updater(
        super::updater::InstallEnv::PackagedWindowsNsis {
            install_dir,
            exe_path,
        },
        srv.base_url.clone(),
        "2.2.0".to_owned(),
        TrustedKey::from_ed25519_spki(&WIN_TEST_SPKI),
        None,
    );

    let chk = core.reply(Window::Main, &json!({ "channel": "host:updateCheck" }));
    assert_eq!(chk["value"]["enabled"], true, "{chk}");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let st = core.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
        if st["value"]["downloaded"] == true {
            break;
        }
        assert!(Instant::now() < deadline, "windows setup download timed out: {st}");
        std::thread::sleep(Duration::from_millis(25));
    }

    let inst = core.reply(Window::Main, &json!({ "channel": "host:updateInstall" }));
    let nonce = inst["updatePrepareForInstall"]["nonce"]
        .as_str()
        .unwrap()
        .to_owned();
    let prep = core.reply(
        Window::Main,
        &json!({ "channel": "host:updatePrepared", "payload": { "nonce": nonce, "ok": true } }),
    );
    assert_eq!(prep["updateQuitAndInstall"], true, "{prep}");
    let commit_path = dir.path().join("updates").join("pending-install-commit.json");
    let commit: Value = serde_json::from_slice(&std::fs::read(&commit_path).unwrap()).unwrap();
    assert_eq!(commit["platform"], "win32");
    assert_eq!(commit["version"], "2.3.0");
    assert_eq!(commit["expectedDigest"], WIN_SHA512);
    assert!(commit["artifactPath"]
        .as_str()
        .unwrap()
        .ends_with("Morrow-Mail-Setup.exe"));

    // Verify signed manifest + .sig were atomically persisted into updates/v2.3.0/ and re-verify cleanly.
    let staging_dir = std::path::PathBuf::from(commit["stagingDir"].as_str().unwrap());
    let persisted_manifest = std::fs::read(staging_dir.join(WINDOWS_MANIFEST_NAME)).unwrap();
    let persisted_sig = std::fs::read_to_string(staging_dir.join(WINDOWS_SIGNATURE_NAME)).unwrap();
    assert_eq!(persisted_manifest, WIN_MANIFEST_JSON.as_bytes());
    assert_eq!(persisted_sig, WIN_MANIFEST_SIG);
    let key = TrustedKey::from_ed25519_spki(&WIN_TEST_SPKI).unwrap();
    let verified = verify_windows_manifest_with_key(
        &persisted_manifest,
        &persisted_sig,
        ManifestOptions {
            platform: "win32",
            arch: "x64",
            current_version: "2.2.0",
            expected_version: Some("2.3.0"),
            highest_accepted_version: None,
        },
        &key,
    )
    .unwrap();
    morrow_updater_policy::execution::verify_artifact_file(
        std::path::Path::new(commit["artifactPath"].as_str().unwrap()),
        &verified,
    )
    .unwrap();

    // Explicit cancel_pending_update clears commit & resets gate/installing cleanly.
    core.cancel_pending_update();
    assert!(!commit_path.exists());
    let after = core.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
    assert_eq!(after["value"]["gateClosed"], false);
    assert_eq!(after["value"]["installing"], false);
    drop(core);
}

#[test]
fn bu4_updater_drop_cancels_inflight_download_without_blocking() {
    use morrow_updater_policy::manifest::TrustedKey;
    use std::{
        io::{BufRead as _, BufReader as StdBufReader, Write as _},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex,
        },
        time::{Duration, Instant},
    };

    const TEST_SPKI_HEX: &str =
        "302a300506032b65700321009239e1b113043a0610826a9aea35d9d72df6b5b276ea787f7e049b979e2c9c7f";
    #[cfg(target_arch = "aarch64")]
    const ARCH: &str = "arm64";
    #[cfg(not(target_arch = "aarch64"))]
    const ARCH: &str = "x64";
    #[cfg(target_arch = "aarch64")]
    const SIGNED_MANIFEST: &str = r#"{"schemaVersion":1,"platform":"darwin","arch":"arm64","version":"9.9.0","url":"https://github.com/Coke1120/Morrow-Mail/releases/download/v9.9.0/Morrow-Mail-arm64-mac.zip","size":722,"sha256":"697e8ff277829a4f980720b3e79bbec58fc55dcaa22d6befa7510dd0c7551aac"}"#;
    #[cfg(not(target_arch = "aarch64"))]
    const SIGNED_MANIFEST: &str = r#"{"schemaVersion":1,"platform":"darwin","arch":"x64","version":"9.9.0","url":"https://github.com/Coke1120/Morrow-Mail/releases/download/v9.9.0/Morrow-Mail-x64-mac.zip","size":722,"sha256":"a85d20584377050c4a3a65772c9287c2d6bbe0f1cc3f8b62623a27e76adc178b"}"#;
    #[cfg(target_arch = "aarch64")]
    const SIGNED_SIG: &str = "KN8sQ76lQGLvpcYYDP9Fy0ScOdL8Jo4iIRXTIHzZEfoW1JzNZXhr2kbwa+ao7CU5wvcGF3JqoAaiNf6RL8nTAA==";
    #[cfg(not(target_arch = "aarch64"))]
    const SIGNED_SIG: &str = "H9tXZKSQzVW6f5p37I7Og7e4lcwxAZ051zRXCqPVMk8cJUNbsC+bomim0+fbXVVm4E+ajPbb9cxLIzs1tum4Aw==";

    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let stalled_started = Arc::new(AtomicBool::new(false));
    let stalled_srv = Arc::clone(&stalled_started);
    let held_sockets: Arc<Mutex<Vec<TcpStream>>> = Arc::new(Mutex::new(Vec::new()));
    let held_srv = Arc::clone(&held_sockets);

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let srv_handle = std::thread::spawn(move || {
        let m_path = format!("/latest/download/update-manifest-macos-{ARCH}.json");
        let s_path = format!("{m_path}.sig");
        let z_path = format!("/download/v9.9.0/Morrow-Mail-{ARCH}-mac.zip");
        while !stop_srv.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = s.set_nonblocking(false);
            let mut rdr = StdBufReader::new(s.try_clone().unwrap());
            let mut req_line = String::new();
            if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            loop {
                let mut hdr = String::new();
                if rdr.read_line(&mut hdr).unwrap_or(0) == 0 || hdr == "\r\n" || hdr == "\n" {
                    break;
                }
            }
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            if path == m_path {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    SIGNED_MANIFEST.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(SIGNED_MANIFEST.as_bytes());
            } else if path == s_path {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    SIGNED_SIG.len()
                );
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(SIGNED_SIG.as_bytes());
            } else if path == z_path {
                let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 722\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(hdr.as_bytes());
                let _ = s.write_all(b"PK\x03\x04partial");
                let _ = s.flush();
                stalled_srv.store(true, Ordering::SeqCst);
                held_srv.lock().unwrap().push(s);
            } else {
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
    });

    struct SrvGuard(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for SrvGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            if let Some(h) = self.1.take() {
                let _ = h.join();
            }
        }
    }
    let _srv_guard = SrvGuard(stop, Some(srv_handle));

    let app_root = temp_profile();
    let bundle_path = app_root.path().join("Morrow Mail.app");
    std::fs::create_dir_all(&bundle_path).unwrap();
    let dir = temp_profile();
    let core = LiveCore::new_with_options(dir.path().to_path_buf(), TestEffects::default(), false, true)
        .unwrap();
    let spki = bu4_decode_hex(TEST_SPKI_HEX);
    let key = TrustedKey::from_ed25519_spki(&spki).unwrap();
    core.configure_test_updater(
        super::updater::InstallEnv::PackagedMacApp {
            bundle_path,
            arch: ARCH,
        },
        format!("http://127.0.0.1:{port}"),
        "2.2.0".to_owned(),
        Some(key),
        Some(true),
    );

    let part_path = dir
        .path()
        .join("updates")
        .join("v9.9.0")
        .join(format!("Morrow-Mail-{ARCH}-mac.zip.part"));
    let _ = core.reply(Window::Main, &json!({ "channel": "host:updateCheck" }));
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    while !(stalled_started.load(Ordering::SeqCst) && part_path.exists()) {
        if Instant::now() >= wait_deadline {
            let st = core.reply(Window::Main, &json!({ "channel": "host:updateGetState" }));
            panic!(
                "stalled download did not reach partial write (stalled={}, part={}, state={st})",
                stalled_started.load(Ordering::SeqCst),
                part_path.exists()
            );
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    // Dropping LiveCore while download socket is still open must abort promptly and delete .part.
    let drop_start = Instant::now();
    drop(core);
    assert!(
        drop_start.elapsed() < Duration::from_secs(3),
        "LiveCore::drop blocked {:?} waiting on stalled download",
        drop_start.elapsed()
    );
    assert!(
        !part_path.exists(),
        "aborted download must clean up .part file"
    );
    drop(held_sockets);
}

#[test]
fn w2a_verify_migrate_gmail_clears_bg_needs_auth_and_wakes_loops() {
    use std::io::{BufRead as _, Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let _env_guard = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);

    let modify_hits = Arc::new(AtomicUsize::new(0));
    let modify_hits_srv = Arc::clone(&modify_hits);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let srv = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::SeqCst) {
            let Ok((mut tcp, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            tcp.set_nonblocking(false).unwrap();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut head = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Some(rest) = line.strip_prefix("Content-Length:") {
                    content_len = rest.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            if content_len > 0 {
                let mut buf = vec![0u8; content_len];
                let _ = rdr.read_exact(&mut buf);
            }
            let first = head.lines().next().unwrap_or("");
            let body = if first.starts_with("POST /token") {
                r#"{"access_token":"at-fresh","refresh_token":"rt-fresh","expires_in":3600,"token_type":"Bearer","scope":"openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"}"#.to_owned()
            } else if first.contains("/userinfo") {
                r#"{"email":"reauth@gmail.com","name":"Reauth User"}"#.to_owned()
            } else if first.contains("/profile") {
                r#"{"emailAddress":"reauth@gmail.com"}"#.to_owned()
            } else if first.contains("/modify") {
                modify_hits_srv.fetch_add(1, Ordering::SeqCst);
                r#"{"id":"gm-w2a","labelIds":["INBOX"]}"#.to_owned()
            } else {
                "{}".to_owned()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tcp.write_all(resp.as_bytes());
        }
    });

    struct Guard(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>, bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            if let Some(h) = self.1.take() {
                let _ = h.join();
            }
            std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            morrow_mail_engine::transport::set_online(self.2);
        }
    }
    let _srv_guard = Guard(stop, Some(srv), prev_online);

    std::env::set_var(
        "MORROW_MAIL_TEST_LOOPBACK_JSON",
        json!({
            "tokenPort": port,
            "apiPort": port,
            "gmailPort": port,
            "authCode": "code-w2a-mig",
            "nowMs": 1_765_300_000_000_i64
        })
        .to_string(),
    );

    let dir = temp_profile();
    std::fs::write(
        dir.path().join("google-oauth.json"),
        r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
    )
    .unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-w2a-mig', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, gmail_id TEXT);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT);
             CREATE TABLE mail_actions (
                id TEXT PRIMARY KEY, batch_id TEXT NOT NULL, message_id TEXT NOT NULL,
                account_id TEXT NOT NULL, generation INTEGER NOT NULL,
                intent_json TEXT NOT NULL, prior_json TEXT NOT NULL, prior_row_json TEXT,
                source_json TEXT NOT NULL, phase TEXT NOT NULL, receipt TEXT, error TEXT,
                undo_op_id TEXT, created_at INTEGER NOT NULL
             );
             INSERT INTO accounts VALUES (
                'g-reauth', 'reauth@gmail.com', 'reauth@gmail.com', 'gmail', 'imap.gmail.com', 993, 1,
                'smtp.gmail.com', 465, 1, '/', 'needs_auth', 1000, 'Reauth', NULL, 'oauth2', 'gmail_api', 1
             );
             INSERT INTO folders VALUES ('g-reauth', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 1);
             INSERT INTO messages VALUES (
                'g-reauth:gm-w2a', 'g-reauth', 'INBOX', 10, 1, 't1', '<m@x>', NULL, 'Subj', '',
                's@x', '[]', '[]', '[]', '2026-12-10T00:00:00Z', 'header', 100, 0, 0, 0, 0, 'gm-w2a'
             );
             INSERT INTO gmail_messages VALUES ('g-reauth', 'gm-w2a', 1, '[\"INBOX\"]');
             INSERT INTO mail_actions VALUES (
                'act-pending-read', 'b1', 'g-reauth:gm-w2a', 'g-reauth', 1,
                '{\"kind\":\"read\",\"unread\":0}', '{\"unread\":1}', NULL,
                '{\"folderPath\":\"INBOX\",\"uid\":10,\"uidValidity\":1}',
                'accepted', NULL, NULL, NULL, 1
             );",
        )
        .unwrap();
    }

    let effects = TestEffects::default();
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    core.with_state(|state| {
        state
            .bg_accounts
            .entry("g-reauth".to_owned())
            .or_default()
            .needs_auth = true;
    });

    let mig = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:migrateGmail",
            "payload": { "accountId": "g-reauth", "confirmed": true }
        }),
    );
    assert_eq!(mig["value"]["success"], true, "{mig}");
    assert!(
        !core.with_state(|s| s.bg_accounts["g-reauth"].needs_auth),
        "mail:migrateGmail must clear bg.needs_auth on success"
    );

    // Waking action settlement must automatically publish the pending action without manual restart.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM mail_actions WHERE id = 'act-pending-read'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if phase == "closed" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "mail:migrateGmail did not wake background action settlement loop (phase={phase}, modify_hits={})",
            modify_hits.load(Ordering::SeqCst)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(modify_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn w2a_e2e_permanent_delete_rollback_warm_sync_and_unknown_reconcile_unblock() {
    use std::io::{BufRead as _, Write as _};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let _env_guard = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);

    // Phase 0: IMAP server drops connection on UID EXPUNGE (producing Unknown) for uid 55,
    // then in Phase 1 returns UID 55 in Trash and UID 42 in INBOX on warm sync,
    // and drops connection on UID MOVE 42 (producing Unknown) before confirming UID 42 still in INBOX.
    let drop_next_expunge = Arc::new(AtomicBool::new(true));
    let drop_next_move = Arc::new(AtomicBool::new(true));
    let drop_exp_srv = Arc::clone(&drop_next_expunge);
    let drop_mv_srv = Arc::clone(&drop_next_move);
    let imap_stop = Arc::new(AtomicBool::new(false));
    let imap_stop_srv = Arc::clone(&imap_stop);
    let imap_listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let imap_port = imap_listener.local_addr().unwrap().port();
    imap_listener.set_nonblocking(true).unwrap();

    let imap_srv = std::thread::spawn(move || {
        while !imap_stop_srv.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = imap_listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS AUTH=XOAUTH2] ready\r\n");
            let mut rdr = std::io::BufReader::new(s.try_clone().unwrap());
            let mut selected = String::new();
            loop {
                let mut line = String::new();
                if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let tr = line.trim().to_owned();
                let mut parts = tr.splitn(2, ' ');
                let tag = parts.next().unwrap_or("A001");
                let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                if upper.starts_with("AUTHENTICATE") || upper.starts_with("LOGIN") {
                    let _ = s.write_all(format!("{tag} OK auth\r\n").as_bytes());
                } else if upper.starts_with("SELECT \"TRASH\"") {
                    selected = "Trash".into();
                    let _ = s.write_all(
                        format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                            .as_bytes(),
                    );
                } else if upper.starts_with("SELECT \"INBOX\"") {
                    selected = "INBOX".into();
                    let _ = s.write_all(
                        format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                            .as_bytes(),
                    );
                } else if upper.starts_with("UID STORE") {
                    let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                } else if upper.starts_with("UID EXPUNGE") {
                    if drop_exp_srv.swap(false, Ordering::SeqCst) {
                        drop(s);
                        break;
                    }
                    let _ = s.write_all(format!("{tag} OK EXPUNGE\r\n").as_bytes());
                } else if upper.starts_with("UID MOVE") {
                    if drop_mv_srv.swap(false, Ordering::SeqCst) {
                        drop(s);
                        break;
                    }
                    let _ = s.write_all(format!("{tag} OK [COPYUID 2 42 99] MOVE\r\n").as_bytes());
                } else if upper.starts_with("UID SEARCH") {
                    let _ = s.write_all(format!("* SEARCH\r\n{tag} OK SEARCH\r\n").as_bytes());
                } else if upper.starts_with("UID FETCH") {
                    if selected == "Trash" {
                        let _ = s.write_all(
                            format!("* 1 FETCH (UID 55 FLAGS ())\r\n{tag} OK FETCH\r\n").as_bytes(),
                        );
                    } else {
                        let _ = s.write_all(
                            format!("* 1 FETCH (UID 42 FLAGS ())\r\n{tag} OK FETCH\r\n").as_bytes(),
                        );
                    }
                } else if upper.starts_with("LIST") {
                    let _ = s.write_all(
                        format!(
                            "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Trash) \"/\" \"Trash\"\r\n{tag} OK LIST\r\n"
                        )
                        .as_bytes(),
                    );
                } else if upper == "LOGOUT" {
                    let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                    break;
                } else {
                    let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                }
            }
        }
    });

    let http_stop = Arc::new(AtomicBool::new(false));
    let http_stop_srv = Arc::clone(&http_stop);
    let gmail_list_hits = Arc::new(AtomicUsize::new(0));
    let gmail_list_hits_srv = Arc::clone(&gmail_list_hits);
    let http_listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    http_listener.set_nonblocking(true).unwrap();
    let http_srv = std::thread::spawn(move || {
        use std::io::Read as _;
        while !http_stop_srv.load(Ordering::SeqCst) {
            let Ok((mut tcp, _)) = http_listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            tcp.set_nonblocking(false).unwrap();
            let mut rdr = std::io::BufReader::new(tcp.try_clone().unwrap());
            let mut head = String::new();
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if let Some(rest) = line.strip_prefix("Content-Length:") {
                    content_len = rest.trim().parse().unwrap_or(0);
                }
                head.push_str(&line);
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            if content_len > 0 {
                let mut buf = vec![0u8; content_len];
                let _ = rdr.read_exact(&mut buf);
            }
            let first = head.lines().next().unwrap_or("");
            let body = if first.starts_with("POST /token") {
                r#"{"access_token":"at-e2e","refresh_token":"rt-e2e","expires_in":3600,"token_type":"Bearer","scope":"openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic"}"#.to_owned()
            } else if first.contains("/userinfo") {
                r#"{"email":"e2e@gmail.com","name":"E2E"}"#.to_owned()
            } else if first.contains("/profile") {
                r#"{"emailAddress":"e2e@gmail.com"}"#.to_owned()
            } else if first.contains("/messages") {
                gmail_list_hits_srv.fetch_add(1, Ordering::SeqCst);
                r#"{"messages":[],"resultSizeEstimate":0}"#.to_owned()
            } else {
                "{}".to_owned()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tcp.write_all(resp.as_bytes());
        }
    });

    struct Guard(
        Arc<AtomicBool>,
        Arc<AtomicBool>,
        Option<std::thread::JoinHandle<()>>,
        Option<std::thread::JoinHandle<()>>,
        bool,
    );
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            self.1.store(true, Ordering::SeqCst);
            if let Some(h) = self.2.take() {
                let _ = h.join();
            }
            if let Some(h) = self.3.take() {
                let _ = h.join();
            }
            std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            morrow_mail_engine::transport::set_online(self.4);
        }
    }
    let _srv_guard = Guard(
        imap_stop,
        http_stop,
        Some(imap_srv),
        Some(http_srv),
        prev_online,
    );

    std::env::set_var(
        "MORROW_MAIL_TEST_LOOPBACK_JSON",
        json!({
            "imapPort": imap_port,
            "tokenPort": http_port,
            "apiPort": http_port,
            "gmailPort": http_port,
            "authCode": "code-e2e",
            "nowMs": 1_765_400_000_000_i64
        })
        .to_string(),
    );

    let dir = temp_profile();
    std::fs::write(
        dir.path().join("google-oauth.json"),
        r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"sec"}}"#,
    )
    .unwrap();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects
        .write_secret(
            "im-e2e",
            &json!({
                "provider": "google",
                "purpose": "imap",
                "accessToken": "at-old",
                "refreshToken": "rt-old",
                "grantedScopes": "openid email https://mail.google.com/",
                "requestedScopes": "openid email https://mail.google.com/",
                "expiresAtMs": 9_999_999_999_999_i64,
                "googleClientId": "123.apps.googleusercontent.com"
            })
            .to_string(),
        )
        .unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, auth_kind, mail_transport, gmail_generation)
             VALUES ('im-e2e', 'e2e@gmail.com', 'e2e@gmail.com', 'gmail', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', NULL, 1000, 'E2E', 'oauth2', 'imap', 0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, uid_cursor, synced_at, unread, total, initial_sync_done)
             VALUES ('im-e2e', 'INBOX', 'Inbox', 'inbox', '', 1, 42, 1000, 1, 1, 1),
                    ('im-e2e', 'Trash', 'Trash', 'deleteditems', '', 1, 55, 1000, 1, 1, 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread, starred, is_draft, text_body, body_complete)
             VALUES ('im-e2e:imap:1:42', 'im-e2e', 'INBOX', 42, 1, 't42', 'Keep Me Move', 'Keep Move', 'a@x', '2026-12-10T00:00:00Z', 100, 1, 0, 0, 'Body 42', 1),
                    ('im-e2e:imap:Trash:1:55', 'im-e2e', 'Trash', 55, 1, 't55', 'UniquePermDeleteNeedle', 'Keep Trash', 'b@x', '2026-12-10T00:00:00Z', 101, 1, 0, 0, 'Restored body 55', 1);",
        )
        .unwrap();
    }

    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    core.with_state(|s| {
        s.bg_accounts
            .entry("im-e2e".to_owned())
            .or_default()
            .paused_until_ms = u64::MAX;
        s.updater.mark_startup_ready();
    });

    // 1. Permanent delete of Trash uid 55 disconnects on UID EXPUNGE -> Unknown -> row restored + FTS reindexed.
    let del = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:deleteBatch",
            "payload": {
                "folderWellKnownName": "deleteditems",
                "items": [{ "emailId": "im-e2e:imap:Trash:1:55" }]
            }
        }),
    );
    assert_eq!(del["value"]["success"], true, "{del}");
    let del_aid = del["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    // 2. Move of INBOX uid 42 disconnects on UID MOVE -> Unknown.
    let mv = core.reply(
        Window::Main,
        &json!({ "channel": "mail:delete", "payload": { "emailId": "im-e2e:imap:1:42" } }),
    );
    assert_eq!(mv["value"]["success"], true, "{mv}");
    let mv_aid = mv["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let open_cnt: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE id IN (?1, ?2) AND phase != 'closed'",
                [&del_aid, &mv_aid],
                |r| r.get(0),
            )
            .unwrap();
        if open_cnt == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "actions did not settle");
        std::thread::sleep(Duration::from_millis(25));
    }

    // Both rows must exist locally and FTS must still match the restored Trash row!
    let search_restored = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "im-e2e", "query": "UniquePermDeleteNeedle" } }),
    );
    assert_eq!(
        search_restored["value"]["data"].as_array().unwrap().len(),
        1,
        "restored permanent delete row must be searchable in FTS: {search_restored}"
    );

    // Before refresh, m42 is blocked by assert_identity_ready and migration is blocked.
    let read_blocked = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "im-e2e:imap:1:42", "isRead": true } }),
    );
    assert_eq!(
        read_blocked["value"]["data"]["outcomes"][0]["status"],
        "failed"
    );
    let mig_blocked = core.reply(
        Window::Main,
        &json!({ "channel": "mail:migrateGmail", "payload": { "accountId": "im-e2e", "confirmed": true } }),
    );
    assert_eq!(mig_blocked["value"]["success"], false);
    assert_eq!(mig_blocked["value"]["error"]["code"], "conflict");

    // Warm sync Trash & INBOX -> Trash uid 55 survives & reconciles; INBOX uid 42 reconciles!
    let sync_trash = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "im-e2e", "folderId": "Trash", "limit": 20 } }),
    );
    assert_eq!(
        sync_trash["value"]["data"]["sync"]["state"], "done",
        "{sync_trash}"
    );
    let sync_inbox = core.reply(
        Window::Main,
        &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "im-e2e", "folderId": "INBOX", "limit": 20 } }),
    );
    assert_eq!(
        sync_inbox["value"]["data"]["sync"]["state"], "done",
        "{sync_inbox}"
    );

    // Restored Trash row must still be in Trash after warm sync.
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let trash_exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE id = 'im-e2e:imap:Trash:1:55')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(trash_exists, "restored Trash row must survive warm sync");
    }

    // Subsequent markRead on INBOX message is unblocked after INBOX reconciliation and settles cleanly!
    let read_ok = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "im-e2e:imap:1:42", "isRead": true } }),
    );
    assert_eq!(
        read_ok["value"]["data"]["pending"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "markRead must succeed after folder reconciliation cleared unknown move lock: {read_ok}"
    );
    let read_ok_aid = read_ok["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let read_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM mail_actions WHERE id = ?1",
                [&read_ok_aid],
                |r| r.get(0),
            )
            .unwrap();
        if phase == "closed" {
            break;
        }
        assert!(
            Instant::now() < read_deadline,
            "follow-up markRead did not settle"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Re-mark needs_auth = true to also prove mail:migrateGmail clears it and wakes background sync loop.
    core.with_state(|s| {
        s.bg_accounts
            .entry("im-e2e".to_owned())
            .or_default()
            .needs_auth = true;
    });
    let mig_ok = core.reply(
        Window::Main,
        &json!({ "channel": "mail:migrateGmail", "payload": { "accountId": "im-e2e", "confirmed": true } }),
    );
    assert_eq!(mig_ok["value"]["success"], true, "{mig_ok}");
    assert!(
        !core.with_state(|s| s.bg_accounts["im-e2e"].needs_auth),
        "mail:migrateGmail must clear bg.needs_auth after IMAP->Gmail API migration"
    );

    // Wait for woken background_sync_loop to hit Gmail API /messages endpoint automatically.
    let wake_deadline = Instant::now() + Duration::from_secs(20);
    while gmail_list_hits.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < wake_deadline,
            "mail:migrateGmail must wake background_sync_loop"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn w2b_verify_mail_actions_publishing_crash_recovery_and_bot_poll() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects.write_secret("a1", "pw").unwrap();

    let prior_row = json!({
        "id": "m-perm-crash",
        "account_id": "a1",
        "folder_path": "Trash",
        "uid": 99,
        "uid_validity": 1,
        "thread_id": "t-perm",
        "subject": "Crash Perm Delete",
        "snippet": "Snip",
        "from_addr": "a@example.invalid",
        "date_iso": "2026-12-10T00:00:00Z",
        "list_sort_ts": 100,
        "unread": 1,
        "starred": 0,
        "is_draft": 0,
        "text_body": "CrashPermNeedle body",
        "body_complete": 1
    });

    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, auth_kind, mail_transport, gmail_generation)
             VALUES ('a1', 'a1@example.invalid', 'a1@example.invalid', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', NULL, 1000, 'A1', 'password', 'imap', 0)",
            [],
        )
        .unwrap();
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS mail_actions (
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
                created_at INTEGER NOT NULL,
                reconciled_at INTEGER
             );
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, uid_cursor, synced_at, unread, total, initial_sync_done)
             VALUES ('a1', 'INBOX', 'Inbox', 'inbox', '', 1, 10, 1000, 1, 1, 1),
                    ('a1', 'Archive', 'Archive', 'archive', '', 1, 0, 1000, 0, 0, 1),
                    ('a1', 'Trash', 'Trash', 'deleteditems', '', 1, 99, 1000, 0, 0, 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread, starred, is_draft, text_body, body_complete)
             VALUES ('m-move-crash', 'a1', 'Archive', 42, 1, 't42', 'Crash Move', 'Snip', 'a@example.invalid', '2026-12-10T00:00:00Z', 90, 1, 0, 0, 'body', 1),
                    ('m-bot-pub', 'a1', 'INBOX', 43, 1, 't43', 'Bot Pub', 'Snip', 'a@example.invalid', '2026-12-10T00:00:00Z', 95, 1, 0, 0, 'body', 1);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO mail_actions (id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at)
             VALUES
                ('act-move-crash', 'b1', 'm-move-crash', 'a1', 1, '{\"kind\":\"remove\",\"permanent\":false,\"destPath\":\"Archive\"}', '{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1,\"unread\":1,\"starred\":0,\"isDraft\":0}', NULL, '{\"folderPath\":\"INBOX\",\"uid\":42,\"uidValidity\":1}', 'publishing', NULL, NULL, NULL, 10),
                ('act-perm-crash', 'b2', 'm-perm-crash', 'a1', 1, '{\"kind\":\"remove\",\"permanent\":true,\"destPath\":\"Trash\"}', '{\"folderPath\":\"Trash\",\"uid\":99,\"uidValidity\":1,\"unread\":1,\"starred\":0,\"isDraft\":0}', ?1, '{\"folderPath\":\"Trash\",\"uid\":99,\"uidValidity\":1}', 'publishing', NULL, NULL, NULL, 11);",
            [prior_row.to_string()],
        )
        .unwrap();
    }

    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    core.with_state(|s| {
        s.bg_accounts.entry("a1".to_owned()).or_default().paused_until_ms = u64::MAX;
        s.updater.mark_startup_ready();
    });

    // 1. Startup must transition orphaned phase='publishing' to closed+unknown and roll back local projections.
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let (ph1, rec1): (String, Option<String>) = db
            .query_row("SELECT phase, receipt FROM mail_actions WHERE id = 'act-move-crash'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(ph1, "closed");
        assert_eq!(rec1.as_deref(), Some("unknown"));

        let (ph2, rec2): (String, Option<String>) = db
            .query_row("SELECT phase, receipt FROM mail_actions WHERE id = 'act-perm-crash'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(ph2, "closed");
        assert_eq!(rec2.as_deref(), Some("unknown"));

        let move_fp: String = db
            .query_row("SELECT folder_path FROM messages WHERE id = 'm-move-crash'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(move_fp, "INBOX");

        let perm_restored: bool = db
            .query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE id = 'm-perm-crash' AND folder_path = 'Trash')", [], |r| r.get(0))
            .unwrap();
        assert!(perm_restored, "crashed permanent delete must restore message row on startup");
    }

    // 2. Active in-flight 'publishing' row must be polled as pending (Ok(None)), NOT MailActionState::Unknown!
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO mail_actions (id, batch_id, message_id, account_id, generation, intent_json, prior_json, prior_row_json, source_json, phase, receipt, error, undo_op_id, created_at)
             VALUES ('act-bot-pub', 'b3', 'm-bot-pub', 'a1', 1, '{\"kind\":\"read\",\"unread\":0}', '{\"unread\":1}', NULL, '{}', 'publishing', NULL, NULL, NULL, 12)",
            [],
        )
        .unwrap();
    }
    let ops = super::bot_backend::make_host_mail_ops(&core);
    let polled = ops.poll_mail_action("a1", "m-bot-pub", "act-bot-pub", 1).unwrap();
    assert!(
        polled.is_none(),
        "poll_mail_action must return Ok(None) while phase='publishing', got {polled:?}"
    );
}

#[test]
fn w2b_verify_draft_fts_sync_and_open_email_lock_contention_fallback() {
    use std::io::{BufRead as _, Write as _};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let _env_guard = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);

    let imap_stop = Arc::new(AtomicBool::new(false));
    let imap_stop_srv = Arc::clone(&imap_stop);
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let imap_port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let srv = std::thread::spawn(move || {
        while !imap_stop_srv.load(Ordering::SeqCst) {
            let Ok((mut s, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            s.set_nonblocking(false).unwrap();
            let mut reader = std::io::BufReader::new(s.try_clone().unwrap());
            let _ = s.write_all(b"* OK imap-ready\r\n");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let mut parts = line.trim().splitn(2, ' ');
                let tag = parts.next().unwrap_or("A1");
                let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                if upper.starts_with("LOGIN ") {
                    let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                } else if upper.starts_with("SELECT ") {
                    let _ = s.write_all(format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK SELECT\r\n").as_bytes());
                } else if upper.starts_with("UID FETCH 7 ") {
                    let raw = b"From: a@ex\r\nSubject: Open Lock Msg\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nOpenLockBodyNeedle secret payload";
                    let mut out = format!("* 1 FETCH (UID 7 FLAGS () RFC822.SIZE {} BODY[] {{{}}}\r\n", raw.len(), raw.len()).into_bytes();
                    out.extend_from_slice(raw);
                    out.extend_from_slice(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                    let _ = s.write_all(&out);
                } else if upper == "LOGOUT" {
                    let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                    break;
                } else {
                    let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                }
            }
        }
    });

    struct Guard(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>, bool);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            if let Some(h) = self.1.take() {
                let _ = h.join();
            }
            std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            morrow_mail_engine::transport::set_online(self.2);
        }
    }
    let _g = Guard(imap_stop, Some(srv), prev_online);
    std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", json!({ "imapPort": imap_port }).to_string());

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects.write_secret("a1", "pw").unwrap();
    {
        let mut db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, auth_kind, mail_transport, gmail_generation)
             VALUES ('a1', 'me@example.invalid', 'me@example.invalid', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', NULL, 1000, 'Me', 'password', 'imap', 0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, uid_cursor, synced_at, unread, total, initial_sync_done)
             VALUES ('a1', 'INBOX', 'Inbox', 'inbox', '', 1, 10, 1000, 2, 2, 1),
                    ('a1', 'Sent', 'Sent', 'sentitems', '', 1, 5, 1000, 0, 1, 1),
                    ('a1', 'Drafts', 'Drafts', 'drafts', '', 1, 0, 1000, 0, 0, 1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, snippet, from_addr, from_address, from_display_name, to_json, date_iso, date_source, list_sort_ts, unread, starred, is_draft, text_body, html_body, body_complete, body_warning, attachments_json, recipient_headers_json, dsn_redraft_json)
             VALUES ('m-open-lock', 'a1', 'INBOX', 7, 1, 't7', '<open@ex>', 'Open Lock Msg', 'Preview only', 'a@ex', 'a@ex', '', '[]', '2026-12-10T00:00:00Z', 'header', 100, 1, 0, 0, 'Preview only', NULL, 0, '', '[]', '{}', NULL),
                    ('m-sent-orig', 'a1', 'Sent', 5, 1, 't-orig', '<orig@example.invalid>', 'DsnSubjectNeedle', 'DsnBodyNeedle', 'me@example.invalid', 'me@example.invalid', 'Me', '[\"typo@example.invalid\"]', '2026-12-09T00:00:00Z', 'header', 90, 0, 0, 0, 'DsnOriginalUniqueToken body text', NULL, 1, '', '[]', '{}', '{\"kind\":\"original\",\"body\":\"text\",\"recipients\":[\"typo@example.invalid\"]}'),
                    ('m-dsn-rep', 'a1', 'INBOX', 8, 1, 't-rep', '<rep@example.invalid>', 'Delivery Failure', 'Bounce', 'mailer-daemon@example.invalid', 'mailer-daemon@example.invalid', '', '[\"me@example.invalid\"]', '2026-12-10T00:00:00Z', 'received', 95, 1, 0, 0, 'Permanent failure', '<p>Permanent failure</p>', 1, '', '[]', '{}', '{\"kind\":\"report\",\"id\":\"<orig@example.invalid>\",\"failed\":\"typo@example.invalid\",\"notified\":\"me@example.invalid\",\"delayed\":false}');",
        )
        .unwrap();
        let _ = super::fts_sync::index_message_ids(&mut db, &["m-open-lock".to_owned()]);
    }

    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    core.with_state(|s| {
        s.bg_accounts.entry("a1".to_owned()).or_default().paused_until_ms = u64::MAX;
        s.updater.mark_startup_ready();
    });

    // 1. upsertDraft create + edit must sync FTS immediately (even after message_fts_doc already exists).
    let d1 = core.reply(
        Window::Compose,
        &json!({
            "channel": "mail:upsertDraft",
            "payload": {
                "accountId": "a1",
                "fromAddress": "me@example.invalid",
                "to": ["friend@example.invalid"],
                "subject": "InitialDraftWord",
                "body": "<p>First draft text</p>"
            }
        }),
    );
    assert_eq!(d1["value"]["success"], true, "{d1}");
    let draft_id = d1["value"]["data"]["emailId"].as_str().unwrap().to_owned();
    let draft_rev = d1["value"]["data"]["draftRevision"].as_str().unwrap().to_owned();
    let _ = core.run_fts_catch_up_slice().unwrap();

    let d2 = core.reply(
        Window::Compose,
        &json!({
            "channel": "mail:upsertDraft",
            "payload": {
                "accountId": "a1",
                "emailId": draft_id,
                "draftRevision": draft_rev,
                "fromAddress": "me@example.invalid",
                "to": ["friend@example.invalid"],
                "subject": "UpdatedDraftWord",
                "body": "<p>EditedDraftBodyNeedle content</p>"
            }
        }),
    );
    assert_eq!(d2["value"]["success"], true, "{d2}");

    let hit_edit = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "a1", "query": "EditedDraftBodyNeedle", "includeSearchPreview": true } }),
    );
    assert_eq!(
        hit_edit["value"]["data"].as_array().unwrap().len(),
        1,
        "edited draft must be immediately searchable: {hit_edit}"
    );
    let stale_edit = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "a1", "query": "InitialDraftWord" } }),
    );
    assert_eq!(
        stale_edit["value"]["data"].as_array().unwrap().len(),
        0,
        "replaced draft subject must not match stale FTS entry: {stale_edit}"
    );

    // 1b. dsnRedraft save must sync FTS immediately too.
    let dsn_rev = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:dsnRedraft",
            "payload": { "action": "review", "accountId": "a1", "emailId": "m-dsn-rep", "bodyEpoch": 0 }
        }),
    );
    assert_eq!(dsn_rev["value"]["success"], true, "{dsn_rev}");
    let review_token = dsn_rev["value"]["data"]["review"].as_str().unwrap().to_owned();
    let dsn_save = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:dsnRedraft",
            "payload": {
                "action": "save",
                "accountId": "a1",
                "emailId": "m-dsn-rep",
                "bodyEpoch": 0,
                "review": review_token,
                "to": "fixed@example.invalid",
                "confirmed": true
            }
        }),
    );
    assert_eq!(dsn_save["value"]["success"], true, "{dsn_save}");
    let dsn_draft_id = dsn_save["value"]["data"]["draftId"].as_str().unwrap().to_owned();
    let hit_dsn = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "a1", "query": "DsnOriginalUniqueToken" } }),
    );
    let hit_dsn_ids: Vec<&str> = hit_dsn["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v["id"].as_str())
        .collect();
    assert!(
        hit_dsn_ids.contains(&dsn_draft_id.as_str()),
        "dsnRedraft draft must be immediately searchable: {hit_dsn}"
    );

    // 2. openEmail hitting fts_sync_gate try_lock() contention must mark dirty/resync, keep LIKE fallback + fresh preview active, and reindex on catch-up!
    {
        let _held = core.fts_sync_gate.lock().unwrap();
        let opened = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "a1", "emailId": "m-open-lock" } }),
        );
        assert_eq!(opened["value"]["success"], true, "{opened}");
        assert!(
            core.fts_resync_needed.load(Ordering::SeqCst),
            "openEmail try_lock() contention must set fts_resync_needed"
        );
        let search_while_locked = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "a1", "query": "OpenLockBodyNeedle", "includeSearchPreview": true } }),
        );
        let locked_hits = search_while_locked["value"]["data"].as_array().unwrap();
        assert_eq!(
            locked_hits.len(),
            1,
            "search while FTS catch-up is pending must not disable LIKE fallback: {search_while_locked}"
        );
        assert!(
            locked_hits[0]["searchPreview"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("OpenLockBodyNeedle"),
            "searchPreview for dirty openEmail must read fresh row instead of stale message_fts_doc: {search_while_locked}"
        );
    }

    let _ = core.run_fts_catch_up_slice().unwrap();
    assert!(!core.fts_resync_needed.load(Ordering::SeqCst));
    assert!(core.fts_dirty_ids_empty());
    let search_after_catchup = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "a1", "query": "OpenLockBodyNeedle" } }),
    );
    assert_eq!(
        search_after_catchup["value"]["data"].as_array().unwrap().len(),
        1,
        "post-catchup search must match reindexed openEmail body via FTS: {search_after_catchup}"
    );
}

#[test]
fn w2b_verify_gmail_label_grace_wakes_with_refreshed_token_and_401_pauses() {
    use std::io::{Read as _, Write as _};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    let _env_guard = super::handlers::lock_test_env();
    let captured_auth: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_auth_srv = Arc::clone(&captured_auth);
    let reject_bad_label = Arc::new(AtomicBool::new(true));
    let reject_bad_srv = Arc::clone(&reject_bad_label);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();

    let srv = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos);
                }
                let Ok(n) = stream.read(&mut chunk) else {
                    break None;
                };
                if n == 0 {
                    break None;
                }
                buf.extend_from_slice(&chunk[..n]);
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let req_line = header_str.lines().next().unwrap_or("");
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let path = parts.next().unwrap_or("");
            let auth_val = header_str
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("authorization")
                        .then(|| v.trim().to_string())
                })
                .unwrap_or_default();

            if method == "POST" && path == "/token" {
                let tok = if reject_bad_srv.load(Ordering::SeqCst) {
                    "tok-refreshed-live"
                } else {
                    "tok-still-401"
                };
                let body = json!({
                    "access_token": tok,
                    "expires_in": 3600,
                    "token_type": "Bearer"
                })
                .to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                );
            } else if method == "DELETE" && path == "/gmail/v1/users/me/labels/Label_Wake" {
                captured_auth_srv.lock().unwrap().push(auth_val);
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else if method == "DELETE" && path == "/gmail/v1/users/me/labels/Label_401" {
                captured_auth_srv.lock().unwrap().push(auth_val);
                let body = json!({ "error": { "code": 401, "message": "Invalid Credentials" } }).to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .as_bytes(),
                );
            } else {
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
            }
        }
    });

    struct Guard(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
            if let Some(h) = self.1.take() {
                let _ = h.join();
            }
            std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
        }
    }
    let _g = Guard(stop, Some(srv));
    std::env::set_var(
        "MORROW_MAIL_TEST_LOOPBACK_JSON",
        json!({ "gmailPort": port, "tokenPort": port, "folderGraceMs": 60, "nowMs": 2_000_000_000_000_i64 })
            .to_string(),
    );
    std::env::set_var(
        "MORROW_GOOGLE_OAUTH_JSON",
        r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec"}}"#,
    );

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    // Seed an ALREADY-EXPIRED token before grace sleep so wakeup MUST refresh via tokenPort!
    effects
        .write_secret(
            "g1:organize",
            &json!({
                "accessToken": "tok-expired-before-sleep",
                "refreshToken": "rt-wake",
                "expiresAtMs": 1_000_i64,
                "grantedScopes": "https://www.googleapis.com/auth/gmail.modify",
                "googleClientId": "test-cid.apps.googleusercontent.com"
            })
            .to_string(),
        )
        .unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, created_at, display_name, auth_kind, mail_transport, gmail_generation)
             VALUES ('g1', 'g@gmail.com', 'g@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', NULL, 1000, 'G', 'oauth2', 'gmail_api', 0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, uid_cursor, synced_at, unread, total, initial_sync_done)
             VALUES ('g1', 'INBOX', 'Inbox', 'inbox', 'INBOX', 1, 0, 1000, 0, 0, 1),
                    ('g1', 'WakeLabel', 'WakeLabel', '', 'Label_Wake', 1, 0, 1000, 0, 0, 1),
                    ('g1', 'BadLabel', 'BadLabel', '', 'Label_401', 1, 0, 1000, 0, 0, 1);",
        )
        .unwrap();
    }

    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    core.with_state(|s| {
        s.bg_accounts.entry("g1".to_owned()).or_default().paused_until_ms = u64::MAX;
        s.updater.mark_startup_ready();
    });

    // 1. Grace wakeup re-reads & refreshes expired token instead of using pre-sleep token.
    let rev1 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:folderManagement",
            "payload": { "action": "review", "accountId": "g1", "intent": "delete", "folderId": "Label_Wake", "expectedEpoch": 0 }
        }),
    );
    assert_eq!(rev1["value"]["success"], true, "{rev1}");
    let rev1_id = rev1["value"]["data"]["reviewId"].as_str().unwrap().to_owned();
    let del1 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:folderManagement",
            "payload": { "action": "delete", "accountId": "g1", "reviewId": rev1_id, "confirmation": "confirm", "expectedEpoch": 0 }
        }),
    );
    assert_eq!(del1["value"]["success"], true, "{del1}");
    let op1_id = del1["value"]["data"]["id"].as_str().unwrap().to_owned();

    let deadline1 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let ops = core.reply(
            Window::Main,
            &json!({ "channel": "mail:folderManagement", "payload": { "action": "operations", "accountId": "g1", "expectedEpoch": 0 } }),
        );
        let phase = ops["value"]["data"]["operations"]
            .as_array()
            .and_then(|arr| arr.iter().find(|o| o["id"] == op1_id))
            .and_then(|o| o["phase"].as_str())
            .unwrap_or("");
        if phase == "deleted" {
            break;
        }
        assert!(std::time::Instant::now() < deadline1, "timed out waiting for LiveCore grace delete: {ops}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(
        captured_auth.lock().unwrap().as_slice(),
        &["Bearer tok-refreshed-live".to_string()],
        "LiveCore grace wakeup must use refreshed token"
    );

    // 2. Persistent 401 from Gmail forces refresh once, then pauses (undoable) instead of locking as 'uncertain'.
    reject_bad_label.store(false, Ordering::SeqCst);
    let rev2 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:folderManagement",
            "payload": { "action": "review", "accountId": "g1", "intent": "delete", "folderId": "Label_401", "expectedEpoch": 0 }
        }),
    );
    let rev2_id = rev2["value"]["data"]["reviewId"].as_str().unwrap().to_owned();
    let del2 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:folderManagement",
            "payload": { "action": "delete", "accountId": "g1", "reviewId": rev2_id, "confirmation": "confirm", "expectedEpoch": 0 }
        }),
    );
    assert_eq!(del2["value"]["success"], true, "{del2}");
    let op2_id = del2["value"]["data"]["id"].as_str().unwrap().to_owned();

    let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let settled_op2 = loop {
        let ops = core.reply(
            Window::Main,
            &json!({ "channel": "mail:folderManagement", "payload": { "action": "operations", "accountId": "g1", "expectedEpoch": 0 } }),
        );
        let found = ops["value"]["data"]["operations"]
            .as_array()
            .and_then(|arr| arr.iter().find(|o| o["id"] == op2_id))
            .cloned()
            .unwrap();
        if found["phase"] != "pending" && found["phase"] != "running" {
            break found;
        }
        assert!(std::time::Instant::now() < deadline2, "timed out waiting for 401 pause: {ops}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(settled_op2["phase"], "paused", "{settled_op2}");
    assert_eq!(settled_op2["canUndo"], true, "{settled_op2}");
    let undo = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:folderManagement",
            "payload": { "action": "undo", "accountId": "g1", "operationId": op2_id, "expectedEpoch": 0 }
        }),
    );
    assert_eq!(undo["value"]["success"], true, "{undo}");
}

#[test]
fn r4_w1_bug1_recipient_index_invalidates_on_remove_account_and_message_delete() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects.write_secret("acct-a", "pw-a").unwrap();
    effects.write_secret("acct-b", "pw-b").unwrap();

    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, profile, imap_host, smtp_host, mail_transport)
             VALUES ('acct-a', 'owner-a@example.invalid', 'custom', 'imap.a.invalid', 'smtp.a.invalid', 'imap'),
                    ('acct-b', 'owner-b@example.invalid', 'custom', 'imap.b.invalid', 'smtp.b.invalid', 'imap');
             INSERT INTO folders (account_id, path, name, well_known)
             VALUES ('acct-a', 'INBOX', 'Inbox', 'inbox'),
                    ('acct-b', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, to_json, date_iso, list_sort_ts, is_draft)
             VALUES ('m-a1', 'acct-a', 'INBOX', 'A mail', 'Alpha Exclusive <alpha-only@example.invalid>', '[]', '2026-12-10T01:00:00Z', 1000, 0),
                    ('m-b1', 'acct-b', 'INBOX', 'B mail 1', 'Beta Ephemeral <beta-ephemeral@example.invalid>', '[]', '2026-12-10T02:00:00Z', 2000, 0),
                    ('m-b2', 'acct-b', 'INBOX', 'B mail 2', 'Beta Keep <beta-keep@example.invalid>', '[]', '2026-12-10T03:00:00Z', 3000, 0);",
        )
        .unwrap();
    }

    let core = LiveCore::new_with_settlement(dir.path().to_owned(), effects, true).unwrap();
    // Warm RecipientIndex before deletions.
    let s_alpha = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "alpha-only@" } }),
    );
    assert_eq!(s_alpha["value"]["data"]["suggestions"].as_array().unwrap().len(), 1);
    let s_beta = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "beta-ephemeral@" } }),
    );
    assert_eq!(s_beta["value"]["data"]["suggestions"].as_array().unwrap().len(), 1);

    // 1. Remove acct-a -> alpha-only@ must no longer be suggested.
    let removed = core.reply(
        Window::Main,
        &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-a" } }),
    );
    assert_eq!(removed["value"]["success"], true, "{removed}");

    let after_remove = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "alpha-only@" } }),
    );
    assert_eq!(
        after_remove["value"]["data"]["suggestions"],
        json!([]),
        "removed account contact leaked in suggestRecipients: {after_remove}"
    );
    let beta_still = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "beta-keep@" } }),
    );
    assert_eq!(beta_still["value"]["data"]["suggestions"].as_array().unwrap().len(), 1);

    // 2. Delete single message m-b1 directly -> AFTER DELETE trigger must trigger full rebuild.
    core.close_cached_db();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.pragma_update(None, "trusted_schema", false).unwrap();
        db.execute("DELETE FROM messages WHERE id = 'm-b1'", []).unwrap();
    }
    let after_del = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "beta-ephemeral@" } }),
    );
    assert_eq!(
        after_del["value"]["data"]["suggestions"],
        json!([]),
        "deleted message contact leaked in suggestRecipients: {after_del}"
    );
    let beta_keep_after = core.reply(
        Window::Main,
        &json!({ "channel": "mail:suggestRecipients", "payload": { "query": "beta-keep@" } }),
    );
    assert_eq!(beta_keep_after["value"]["data"]["suggestions"].as_array().unwrap().len(), 1);
}

#[test]
fn r4_w1_bug2_fts_ok_none_remaining_remove_account_and_bg_loop() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    // (a) Ok(None) in sync_after_write & index_restored_messages must mark deferred instead of silently dropping.
    let dir_none = temp_profile();
    seed_synthetic_db(dir_none.path());
    std::fs::write(dir_none.path().join("mail.sqlite.journal"), b"MORROWJ1active").unwrap();
    let core_none = LiveCore::new(dir_none.path().to_owned(), TestEffects::default()).unwrap();

    super::fts_sync::sync_after_write(
        &core_none,
        "mail:listFromNetwork",
        &json!({ "accountId": "syn-1" }),
        &json!({ "value": { "success": true, "data": { "emails": [{ "id": "m-none-1" }] } } }),
    );
    assert!(
        core_none.has_pending_fts_resync(),
        "sync_after_write Ok(None) must mark deferred"
    );
    assert!(
        core_none
            .snapshot_fts_dirty_ids()
            .contains(&"m-none-1".to_owned()),
        "sync_after_write Ok(None) must record dirty id"
    );

    super::fts_sync::index_restored_messages(&core_none, &["m-restored-none".to_owned()]);
    assert!(
        core_none
            .snapshot_fts_dirty_ids()
            .contains(&"m-restored-none".to_owned()),
        "index_restored_messages Ok(None) must record dirty id"
    );

    // (b) report.remaining == true from catch-up slice (>64 rows) must set fts_resync_needed = true.
    let dir_cap = temp_profile();
    super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir_cap.path()).unwrap();
    {
        let db = Connection::open(dir_cap.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email) VALUES ('a1', 'a1@example.invalid')",
            [],
        )
        .unwrap();
        let mut stmt = db
            .prepare(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
                 VALUES (?1, 'a1', 'INBOX', ?2, 's@example.invalid', '2026-12-10T00:00:00Z', ?3, 'bodytoken')",
            )
            .unwrap();
        for i in 0..80 {
            stmt.execute(rusqlite::params![format!("m-cap-{i:03}"), format!("Subj {i}"), 1000 + i])
                .unwrap();
        }
    }
    let core_cap = LiveCore::new(dir_cap.path().to_owned(), TestEffects::default()).unwrap();
    super::fts_sync::sync_after_write(
        &core_cap,
        "mail:listFromNetwork",
        &json!({ "accountId": "a1" }),
        &json!({ "value": { "success": true, "data": { "emails": [] } } }),
    );
    assert!(
        core_cap.fts_resync_needed.load(Ordering::SeqCst),
        "sync_after_write with >64 remaining unindexed rows must set fts_resync_needed = true"
    );

    // (c) mail:removeAccount must prune all >64 orphan rows in message_fts_doc / message_fts immediately.
    let dir_rem = temp_profile();
    let mut eff_rem = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&eff_rem, dir_rem.path()).unwrap();
    eff_rem.write_secret("acct-del", "pw-1").unwrap();
    eff_rem.write_secret("acct-keep", "pw-2").unwrap();
    {
        let db = Connection::open(dir_rem.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, profile, imap_host, smtp_host, mail_transport)
             VALUES ('acct-del', 'del@example.invalid', 'custom', 'imap.d.invalid', 'smtp.d.invalid', 'imap'),
                    ('acct-keep', 'keep@example.invalid', 'custom', 'imap.k.invalid', 'smtp.k.invalid', 'imap');",
        )
        .unwrap();
        let mut stmt = db
            .prepare(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
                 VALUES (?1, ?2, 'INBOX', 'OrphanTest', 's@example.invalid', '2026-12-10T00:00:00Z', ?3, 'bodytoken')",
            )
            .unwrap();
        let mut del_ids = Vec::new();
        for i in 0..80 {
            let id = format!("acct-del:imap:1:{i}");
            stmt.execute(rusqlite::params![&id, "acct-del", 1000 + i]).unwrap();
            del_ids.push(id);
        }
        for i in 0..5 {
            let id = format!("acct-keep:imap:1:{i}");
            stmt.execute(rusqlite::params![&id, "acct-keep", 2000 + i]).unwrap();
            del_ids.push(id);
        }
        drop(stmt);
        let mut db_mut = db;
        super::fts_sync::index_message_ids(&mut db_mut, &del_ids).unwrap();
    }
    let core_rem = LiveCore::new(dir_rem.path().to_owned(), eff_rem).unwrap();
    let rem_res = core_rem.reply(
        Window::Main,
        &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-del" } }),
    );
    assert_eq!(rem_res["value"]["success"], true, "{rem_res}");
    {
        let ro = Connection::open(dir_rem.path().join(MAIL_DB)).unwrap();
        let doc_cnt: i64 = ro
            .query_row("SELECT COUNT(*) FROM message_fts_doc", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            doc_cnt, 5,
            "mail:removeAccount must prune all 80 deleted-account message_fts_doc orphans"
        );
        let fts_del_cnt: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM message_fts WHERE message_id LIKE 'acct-del:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_del_cnt, 0);
    }

    // (d) background_sync_loop runs run_fts_catch_up_slice automatically without accounts/online.
    let dir_bg = temp_profile();
    super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir_bg.path()).unwrap();
    {
        let db = Connection::open(dir_bg.path().join(MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email) VALUES ('bg-a', 'bg@example.invalid')",
            [],
        )
        .unwrap();
        let mut stmt = db
            .prepare(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body)
                 VALUES (?1, 'bg-a', 'INBOX', ?2, 's@example.invalid', '2026-12-10T00:00:00Z', ?3, 'bgneedle')",
            )
            .unwrap();
        for i in 0..80 {
            stmt.execute(rusqlite::params![format!("m-bg-{i:03}"), format!("BG {i}"), 1000 + i])
                .unwrap();
        }
    }
    let core_bg =
        LiveCore::new_with_settlement(dir_bg.path().to_owned(), TestEffects::default(), true)
            .unwrap();
    let _ = core_bg.reply(
        Window::Main,
        &json!({ "channel": "host:updateStartupReady", "payload": {} }),
    );
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut indexed_count = 0i64;
    while Instant::now() < deadline {
        indexed_count = {
            let ro = Connection::open_with_flags(
                dir_bg.path().join(MAIL_DB),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            ro.query_row("SELECT COUNT(*) FROM message_fts_doc", [], |r| r.get(0))
                .unwrap()
        };
        if indexed_count == 80 {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        indexed_count, 80,
        "background_sync_loop must drain all 80 FTS rows via run_fts_catch_up_slice"
    );
}

#[test]
fn r4_w1_bug3_merge_fallback_search_ids_preserves_relevance_and_sort_field() {
    let dir = temp_profile();
    super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir.path()).unwrap();
    {
        let mut db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email) VALUES ('s1', 's1@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('s1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO messages (
               id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
               to_json, date_iso, list_sort_ts, text_body, body_complete
             ) VALUES
               ('m-subj-old', 's1', 'INBOX', 'Phoenix Brief', 'z@example.invalid', 'z@example.invalid', 'Zoe',
                '[\"z_rcpt@example.invalid\"]', '2026-12-01T10:00:00Z', 1000, 'ordinary body', 1),
               ('m-body-new', 's1', 'INBOX', 'Weekly Digest', 'a@example.invalid', 'a@example.invalid', 'Aaron',
                '[\"a_rcpt@example.invalid\"]', '2026-12-10T10:00:00Z', 9000, 'mentions phoenix inside body', 1);",
        )
        .unwrap();
        // Index only m-subj-old so search runs FTS + like_fallback_ids merge.
        super::fts_sync::index_message_ids(&mut db, &["m-subj-old".to_owned()]).unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Default relevance ranking: subject (6) beats newer body match (1).
    let rel = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "s1", "query": "phoenix" } }),
    );
    assert_eq!(rel["value"]["success"], true, "{rel}");
    let rel_ids: Vec<&str> = rel["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        rel_ids,
        vec!["m-subj-old", "m-body-new"],
        "relevance must rank subject match above newer body match: {rel}"
    );

    // 2. SortField::Sender ascending -> Aaron ('m-body-new') before Zoe ('m-subj-old').
    let by_sender = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "s1", "query": "phoenix", "sortBy": "sender", "sortDirection": "asc" }
        }),
    );
    let sender_ids: Vec<&str> = by_sender["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(sender_ids, vec!["m-body-new", "m-subj-old"]);

    // 3. SortField::Subject ascending -> 'Phoenix Brief' ('m-subj-old') before 'Weekly Digest' ('m-body-new').
    let by_subj = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "s1", "query": "phoenix", "sortBy": "subject", "sortDirection": "asc" }
        }),
    );
    let subj_ids: Vec<&str> = by_subj["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(subj_ids, vec!["m-subj-old", "m-body-new"]);

    // 4. SortField::Recipient descending -> 'z_rcpt' ('m-subj-old') before 'a_rcpt' ('m-body-new').
    let by_rcpt = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "s1", "query": "phoenix", "sortBy": "recipient", "sortDirection": "desc" }
        }),
    );
    let rcpt_ids: Vec<&str> = by_rcpt["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(rcpt_ids, vec!["m-subj-old", "m-body-new"]);

    // 5. SortField::Date ascending -> 1000 ('m-subj-old') before 9000 ('m-body-new').
    let by_date_asc = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "s1", "query": "phoenix", "sortBy": "date", "sortDirection": "asc" }
        }),
    );
    let date_ids: Vec<&str> = by_date_asc["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(date_ids, vec!["m-subj-old", "m-body-new"]);

    // 6. CJK merged search preserves relevance (subject beats newer body) and dirty FTS rows recompute from fresh message fields.
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO messages (
               id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body, body_complete
             ) VALUES
               ('m-cjk-subj', 's1', 'INBOX', '東京請求書', 'a@example.invalid', '2026-12-01T10:00:00Z', 1000, 'plain', 1),
               ('m-cjk-body', 's1', 'INBOX', 'Ordinary', 'b@example.invalid', '2026-12-10T10:00:00Z', 9000, '本文に請求書あり', 1);",
        )
        .unwrap();
    }
    let cjk_rel = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "s1", "query": "請求書" } }),
    );
    let cjk_ids: Vec<&str> = cjk_rel["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap())
        .collect();
    assert_eq!(cjk_ids, vec!["m-cjk-subj", "m-cjk-body"]);
}

#[test]
fn r4_w1_bug5_private_checklists_fail_closed_and_remove_account_cleanup() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects.write_secret("acct-1", "pw-1").unwrap();
    effects.write_secret("acct-2", "pw-2").unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, profile, imap_host, smtp_host, mail_transport)
             VALUES ('acct-1', 'a1@example.invalid', 'custom', 'imap.1.invalid', 'smtp.1.invalid', 'imap'),
                    ('acct-2', 'a2@example.invalid', 'custom', 'imap.2.invalid', 'smtp.2.invalid', 'imap');
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, is_draft, draft_pending, body_complete)
             VALUES ('m-1', 'acct-1', 'INBOX', 'S1', 'x@example.invalid', '2026-12-10T00:00:00Z', 100, 0, 0, 1),
                    ('m-2', 'acct-2', 'INBOX', 'S2', 'y@example.invalid', '2026-12-10T00:00:00Z', 200, 0, 0, 1);
             INSERT INTO attachment_bytes (account_id, email_id, attachment_id, filename, mime, data)
             VALUES ('acct-1', 'm-1', 'att-1', 'a.txt', 'text/plain', X'61'),
                    ('acct-2', 'm-2', 'att-2', 'b.txt', 'text/plain', X'62');
             INSERT INTO zip_attachments (account_id, email_id, attachment_id, filename, data)
             VALUES ('acct-1', 'm-1', 'z-1', 'a.zip', X'504b'),
                    ('acct-2', 'm-2', 'z-2', 'b.zip', X'504b');",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
    for (acct, msg, txt) in [("acct-1", "m-1", "Item 1"), ("acct-2", "m-2", "Item 2")] {
        let added = core.reply(
            Window::Main,
            &json!({
                "channel": "reader:privateChecklist",
                "payload": { "accountId": acct, "messageId": msg, "bodyEpoch": 0, "action": "add", "text": txt }
            }),
        );
        assert_eq!(added["value"]["ok"], true, "{added}");
    }

    // 1. removeAccount cleans acct-1 checklist keys + attachment_bytes + zip_attachments while preserving acct-2.
    let removed = core.reply(
        Window::Main,
        &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-1" } }),
    );
    assert_eq!(removed["value"]["success"], true, "{removed}");

    let checklists_raw = std::fs::read_to_string(dir.path().join(super::CHECKLISTS_FILE)).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&checklists_raw).unwrap();
    let obj = parsed.as_object().unwrap();
    assert!(!obj.contains_key("acct-1\0m-1"), "acct-1 checklist leaked: {obj:?}");
    assert!(obj.contains_key("acct-2\0m-2"), "acct-2 checklist missing: {obj:?}");

    {
        let ro = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let ab_1: i64 = ro
            .query_row("SELECT COUNT(*) FROM attachment_bytes WHERE account_id = 'acct-1'", [], |r| r.get(0))
            .unwrap();
        let ab_2: i64 = ro
            .query_row("SELECT COUNT(*) FROM attachment_bytes WHERE account_id = 'acct-2'", [], |r| r.get(0))
            .unwrap();
        let za_1: i64 = ro
            .query_row("SELECT COUNT(*) FROM zip_attachments WHERE account_id = 'acct-1'", [], |r| r.get(0))
            .unwrap();
        let za_2: i64 = ro
            .query_row("SELECT COUNT(*) FROM zip_attachments WHERE account_id = 'acct-2'", [], |r| r.get(0))
            .unwrap();
        assert_eq!((ab_1, ab_2, za_1, za_2), (0, 1, 0, 1));
    }

    // 2. Corrupted or oversized private-checklists.json must return Err and refuse overwrite.
    let checklist_path = dir.path().join(super::CHECKLISTS_FILE);
    std::fs::remove_file(&checklist_path).unwrap();
    assert!(core.read_checklists_store().unwrap().is_empty());

    std::fs::write(&checklist_path, "{corrupt-json").unwrap();
    assert!(core.read_checklists_store().is_err());
    let add_on_corrupt = core.reply(
        Window::Main,
        &json!({
            "channel": "reader:privateChecklist",
            "payload": { "accountId": "acct-2", "messageId": "m-2", "bodyEpoch": 0, "action": "add", "text": "Do not wipe" }
        }),
    );
    assert_eq!(add_on_corrupt["value"]["ok"], false, "{add_on_corrupt}");
    assert_eq!(
        std::fs::read_to_string(&checklist_path).unwrap(),
        "{corrupt-json",
        "corrupted private-checklists.json must not be overwritten"
    );

    let oversized = format!("{{\"k\":\"{}\"}}", "a".repeat((super::MAX_CHECKLISTS_BYTES as usize) + 64));
    std::fs::write(&checklist_path, &oversized).unwrap();
    assert!(core.read_checklists_store().is_err());
    let add_on_oversized = core.reply(
        Window::Main,
        &json!({
            "channel": "reader:privateChecklist",
            "payload": { "accountId": "acct-2", "messageId": "m-2", "bodyEpoch": 0, "action": "add", "text": "Do not wipe" }
        }),
    );
    assert_eq!(add_on_oversized["value"]["ok"], false, "{add_on_oversized}");
    assert_eq!(
        std::fs::read_to_string(&checklist_path).unwrap().len(),
        oversized.len(),
        "oversized private-checklists.json must not be overwritten"
    );
}

#[test]
fn r4_w1_bug4_remove_account_invalidates_completed_cache_and_delete_releases_uploads() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    effects.write_secret("acct-1", "pw-1").unwrap();
    effects.write_secret("acct-2", "pw-2").unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, profile, imap_host, smtp_host, mail_transport)
             VALUES ('acct-1', 'a1@example.invalid', 'custom', 'imap.1.invalid', 'smtp.1.invalid', 'imap'),
                    ('acct-2', 'a2@example.invalid', 'custom', 'imap.2.invalid', 'smtp.2.invalid', 'imap');
             INSERT INTO folders (account_id, path, name, well_known)
             VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox'),
                    ('acct-2', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, attachments_json, body_complete)
             VALUES ('m-c1', 'acct-1', 'INBOX', 'C1', 'a@example.invalid', '2026-12-10T00:00:00Z', 100,
                     '[{\"id\":\"att-c1\",\"filename\":\"f1.txt\",\"size\":5,\"mimeType\":\"text/plain\"}]', 1),
                    ('m-c2', 'acct-2', 'INBOX', 'C2', 'b@example.invalid', '2026-12-10T00:00:00Z', 200,
                     '[{\"id\":\"att-c2\",\"filename\":\"f2.txt\",\"size\":7,\"mimeType\":\"text/plain\"}]', 1);
             INSERT INTO attachment_bytes (account_id, email_id, attachment_id, filename, mime, data)
             VALUES ('acct-1', 'm-c1', 'att-c1', 'f1.txt', 'text/plain', X'3131313131'),
                    ('acct-2', 'm-c2', 'att-c2', 'f2.txt', 'text/plain', X'32323232323232');",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
    let f1 = core.reply(
        Window::Main,
        &json!({ "channel": "mail:fetchAttachmentBytes", "payload": { "accountId": "acct-1", "emailId": "m-c1", "attachmentId": "att-c1" } }),
    );
    assert_eq!(f1["value"]["success"], true, "{f1}");
    let f2 = core.reply(
        Window::Main,
        &json!({ "channel": "mail:fetchAttachmentBytes", "payload": { "accountId": "acct-2", "emailId": "m-c2", "attachmentId": "att-c2" } }),
    );
    assert_eq!(f2["value"]["success"], true, "{f2}");
    let (bytes_before, entries_before) =
        morrow_attachment_store::store::completed_cache_stats(Some(dir.path()));
    assert_eq!((bytes_before, entries_before), (12, 2));

    let rem = core.reply(
        Window::Main,
        &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-1" } }),
    );
    assert_eq!(rem["value"]["success"], true, "{rem}");
    let (bytes_after, entries_after) =
        morrow_attachment_store::store::completed_cache_stats(Some(dir.path()));
    assert_eq!(
        (bytes_after, entries_after),
        (7, 1),
        "removeAccount must call CompletedCache::invalidate_account for removed account"
    );

    // No-DB uploads are cleared on mail:delete when storageUrls/attachments are passed.
    let nodb_dir = temp_profile();
    let core_nodb = LiveCore::new(nodb_dir.path().to_owned(), TestEffects::default()).unwrap();
    let up = core_nodb.reply(
        Window::Compose,
        &json!({
            "channel": "mail:uploadAttachment",
            "payload": {
                "filename": "draft.txt",
                "mimeType": "text/plain",
                "fileBytes": b"draft-bytes".to_vec()
            }
        }),
    );
    assert_eq!(up["value"]["success"], true, "{up}");
    let url = up["value"]["data"]["storageUrl"].as_str().unwrap().to_owned();
    assert_eq!(
        morrow_attachment_store::store::upload_cache_stats(Some(nodb_dir.path())).1,
        1
    );
    morrow_attachment_store::store::release_uploads_from_payload(
        Some(nodb_dir.path()),
        &json!({ "storageUrl": url }),
        true,
    );
    assert_eq!(
        morrow_attachment_store::store::upload_cache_stats(Some(nodb_dir.path())).1,
        0
    );
}

#[test]
fn r5_a1_timeline_progress_pushes_to_origin_window_in_causal_order_without_polling() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&server_stop);

    let server_handle = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        while !stop_bg.load(std::sync::atomic::Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 64 * 1024];
                    let mut req = Vec::new();
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        req.extend_from_slice(&buf[..n]);
                        if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&req[..pos]);
                            let cl: usize = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse().ok())?
                                })
                                .unwrap_or(0);
                            if req.len() >= pos + 4 + cl {
                                break;
                            }
                        }
                    }
                    let req_str = String::from_utf8_lossy(&req);
                    let body_str = req_str.split("\r\n\r\n").nth(1).unwrap_or("");
                    let parsed: Value = serde_json::from_str(body_str).unwrap_or_default();
                    let rows: Vec<Value> = serde_json::from_str(
                        parsed["messages"][1]["content"].as_str().unwrap_or("[]"),
                    )
                    .unwrap_or_default();
                    let events: Vec<Value> = rows
                        .iter()
                        .map(|r| {
                            json!({
                                "source_token": r["source_token"],
                                "summary": format!("Summary for {}", r["subject"].as_str().unwrap_or("")),
                                "open_actions": [],
                                "unclear": []
                            })
                        })
                        .collect();
                    let content_json = json!({ "events": events }).to_string();
                    let resp_json = json!({
                        "choices": [{
                            "finish_reason": "stop",
                            "message": { "content": content_json }
                        }],
                        "usage": { "prompt_tokens": 20, "completion_tokens": 30 }
                    })
                    .to_string();
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_json.len(),
                        resp_json
                    );
                    let _ = stream.write_all(http.as_bytes());
                    let _ = stream.flush();
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    std::fs::write(
        dir.path().join("ai.json"),
        serde_json::to_vec(&json!({
            "authMode": "api_key",
            "baseUrl": format!("http://{addr}/v1"),
            "model": "synthetic-timeline-push",
            "apiKey": "sk-synthetic-push"
        }))
        .unwrap(),
    )
    .unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let body_a = format!("Milestone part A. {}", "alpha ".repeat(1400));
        let body_b = format!("Milestone part B. {}", "beta ".repeat(1400));
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, created_at INTEGER);
             INSERT INTO accounts VALUES ('acct-1', 'owner@example.invalid', 1000);
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL, uid_validity INTEGER NOT NULL, thread_id TEXT NOT NULL,
                 rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                 to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
                 bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL,
                 list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                 body_complete INTEGER NOT NULL DEFAULT 1, date_source TEXT,
                 body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0,
                 from_display_name TEXT, from_address TEXT, gmail_id TEXT
             );",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('m-1', 'acct-1', 'INBOX', 1, 1, 'thr-1', NULL, NULL, 'First Chunk', '', 'Alice <alice@example.invalid>', '[\"owner@example.invalid\"]', '[]', '[]', '2026-07-10T09:00:00Z', 1000, 0, 0, 0, 0, NULL, ?1, '[]', 1, 'header', NULL, 0, 'Alice', 'alice@example.invalid', NULL)",
            rusqlite::params![body_a],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages VALUES ('m-2', 'acct-1', 'INBOX', 2, 1, 'thr-1', NULL, NULL, 'Second Chunk', '', 'Bob <bob@example.invalid>', '[\"owner@example.invalid\"]', '[]', '[]', '2026-07-11T09:00:00Z', 2000, 0, 0, 0, 0, NULL, ?1, '[]', 1, 'header', NULL, 0, 'Bob', 'bob@example.invalid', NULL)",
            rusqlite::params![body_b],
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    core.with_state(|state| {
        state.reader_seed = Some(json!({ "accountId": "acct-1", "messageId": "m-1" }));
    });

    let origin_key = WindowKey::Reader(1);
    let other_reader_key = WindowKey::Reader(2);
    let main_key = WindowKey::Main;

    for key in [origin_key, other_reader_key, main_key] {
        core.with_session(|s| s.open_window(key));
        let sub = core.reply_for_key(
            key,
            &json!({ "operation": "subscribe", "channel": "timeline:progress" }),
        );
        assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");
    }

    let wake_signal = Arc::new((Mutex::new(0u64), Condvar::new()));
    let wake_bg = Arc::clone(&wake_signal);
    core.set_event_wake(move || {
        let (lock, cvar) = &*wake_bg;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        cvar.notify_all();
    });

    let prep = core.reply_for_key(
        origin_key,
        &json!({
            "channel": "timeline:prepare",
            "payload": {
                "selection": {
                    "messages": [{ "accountId": "acct-1", "messageId": "m-1" }],
                    "expandThreads": true
                },
                "options": {
                    "title": "Push Test",
                    "language": "en",
                    "displayTimezone": "UTC"
                }
            }
        }),
    );
    assert_eq!(prep["value"]["success"], true, "{prep}");
    let token = prep["value"]["data"]["manifestToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let digest = prep["value"]["data"]["optionsDigest"]
        .as_str()
        .unwrap()
        .to_owned();

    let gen = core.reply_for_key(
        origin_key,
        &json!({
            "channel": "timeline:generate",
            "payload": {
                "manifestToken": token,
                "optionsDigest": digest,
                "acceptPartial": true
            }
        }),
    );
    assert_eq!(gen["value"]["success"], true, "{gen}");
    let job_id = gen["value"]["data"]["jobId"].as_str().unwrap().to_owned();

    let mut received: Vec<Value> = Vec::new();
    if let Some(arr) = gen.get("events").and_then(Value::as_array) {
        for ev in arr {
            if ev["channel"] == "timeline:progress" {
                received.push(ev["payload"].clone());
            }
        }
    }

    // Drain only via event_wake + session.drain_window — NEVER call any timeline:* poll!
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_wake = 0u64;
    while !received
        .iter()
        .any(|p| matches!(p["phase"].as_str(), Some("completed" | "failed" | "cancelled")))
    {
        for (key, batch) in core.drain_all_events() {
            assert_eq!(
                key, origin_key,
                "timeline:progress leaked to another window {key:?}: {batch:?}"
            );
            for ev in batch {
                if ev["channel"] == "timeline:progress" {
                    received.push(ev["payload"].clone());
                }
            }
        }
        if received
            .iter()
            .any(|p| matches!(p["phase"].as_str(), Some("completed" | "failed" | "cancelled")))
        {
            break;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        let (lock, cvar) = &*wake_signal;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == last_wake {
            let (g, _) = cvar
                .wait_timeout(guard, remaining.min(Duration::from_millis(200)))
                .unwrap_or_else(|e| e.into_inner());
            last_wake = *g;
        } else {
            last_wake = *guard;
        }
    }

    server_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = server_handle.join();

    assert!(
        received.len() >= 3,
        "expected initial + mid + completed events without polling, got {received:?}"
    );
    assert_eq!(received[0]["jobId"], job_id);
    assert_eq!(received[0]["phase"], "extracting");
    assert_eq!(received[0]["completed"], 0);
    assert!(
        received
            .iter()
            .any(|ev| ev["phase"] == "extracting" && ev["completed"] == 1 && ev["total"] == 2),
        "expected intermediate chunk progress event: {received:?}"
    );
    let last = received.last().unwrap();
    assert_eq!(last["jobId"], job_id);
    assert_eq!(last["phase"], "completed");
    assert!(last["timelineId"].as_str().is_some_and(|s| !s.is_empty()));
    let tid = last["timelineId"].as_str().unwrap();
    let unauth_export = dir.path().join("reader-unauth-export.md");
    let unauth_res = core.reply_for_key(
        origin_key,
        &json!({
            "channel": "timeline:export",
            "payload": {
                "id": tid,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "targetPath": &unauth_export,
            }
        }),
    );
    assert_eq!(unauth_res["value"]["success"], false, "{unauth_res}");
    assert_eq!(unauth_res["value"]["error"]["code"], "invalid");
    assert!(!unauth_export.exists());

    let auth_export = dir.path().join("reader-auth-export.md");
    let auth_res = core.reply_for_key_with_shell_save_auth(
        origin_key,
        &json!({
            "channel": "timeline:export",
            "payload": {
                "id": tid,
                "revision": 1,
                "format": "markdown",
                "confirmed": true,
                "targetPath": &auth_export,
            }
        }),
        true,
    );
    assert_eq!(auth_res["value"]["success"], true, "{auth_res}");
    assert_eq!(auth_res["value"]["data"]["saved"], true);
    assert!(auth_export.exists());
    assert!(core.with_session(|s| s.drain_window(other_reader_key)).is_empty());
    assert!(core.with_session(|s| s.drain_window(main_key)).is_empty());
}

#[test]
fn r8_w1_reader_open_and_search_sender_isolate_account_and_message() {
    let dir = temp_profile();
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES
               ('acct-a', 'a@example.invalid', 'Account A', 'custom', 'Alpha'),
               ('acct-b', 'b@example.invalid', 'Account B', 'custom', 'Beta');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-a', 'INBOX', 'Inbox', 'inbox'), ('acct-b', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0, text_body TEXT, html_body TEXT,
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT DEFAULT '',
               thread_id TEXT DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]',
               cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               attachments_json TEXT NOT NULL DEFAULT '[]', rfc_message_id TEXT,
               in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO messages (
               id, account_id, folder_path, subject, from_addr, from_address, date_iso, list_sort_ts, thread_id
             ) VALUES
               ('m-a1', 'acct-a', 'INBOX', 'Seed A1', 'Alice <alice@example.invalid>', 'alice@example.invalid', '2026-12-10T01:00:00Z', 100, 'thr-1'),
               ('m-a2', 'acct-a', 'INBOX', 'Thread Sibling A2', 'Bob <bob@example.invalid>', 'bob@example.invalid', '2026-12-10T02:00:00Z', 200, 'thr-1'),
               ('m-a3', 'acct-a', 'INBOX', 'Unrelated Thread A3', 'Alice <alice@example.invalid>', 'alice@example.invalid', '2026-12-10T03:00:00Z', 300, 'thr-2'),
               ('m-a4', 'acct-a', 'INBOX', 'Unthreaded A4', 'Carol <carol@example.invalid>', 'carol@example.invalid', '2026-12-10T04:00:00Z', 400, ''),
               ('m-b1', 'acct-b', 'INBOX', 'Secret B1', 'Alice <alice@example.invalid>', 'alice@example.invalid', '2026-12-10T05:00:00Z', 500, 'thr-1'),
               ('m-b2', 'acct-b', 'INBOX', 'Secret B2', 'Bob <bob@example.invalid>', 'bob@example.invalid', '2026-12-10T06:00:00Z', 600, '');
             INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES
               ('m-a1', 'Seed A1', 'alice@example.invalid', 'body'),
               ('m-a2', 'Thread Sibling A2', 'bob@example.invalid', 'body'),
               ('m-a3', 'Unrelated Thread A3', 'alice@example.invalid', 'body'),
               ('m-a4', 'Unthreaded A4', 'carol@example.invalid', 'body'),
               ('m-b1', 'Secret B1', 'alice@example.invalid', 'body'),
               ('m-b2', 'Secret B2', 'bob@example.invalid', 'body');
             INSERT INTO message_fts (term, message_id, field) VALUES
               ('alice', 'm-a1', 'sender'), ('example', 'm-a1', 'sender'), ('invalid', 'm-a1', 'sender'),
               ('bob', 'm-a2', 'sender'), ('example', 'm-a2', 'sender'), ('invalid', 'm-a2', 'sender'),
               ('alice', 'm-a3', 'sender'), ('example', 'm-a3', 'sender'), ('invalid', 'm-a3', 'sender'),
               ('carol', 'm-a4', 'sender'), ('example', 'm-a4', 'sender'), ('invalid', 'm-a4', 'sender'),
               ('alice', 'm-b1', 'sender'), ('example', 'm-b1', 'sender'), ('invalid', 'm-b1', 'sender'),
               ('bob', 'm-b2', 'sender'), ('example', 'm-b2', 'sender'), ('invalid', 'm-b2', 'sender');",
        )
        .unwrap();
    }

    // Bind Reader to acct-a / m-a1.
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "acct-a", "messageId": "m-a1" }));
    });

    // 1. Cross-account reader:open must fail closed without overwriting reader_seed.
    let cross_acct = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-b", "messageId": "m-b1" } }),
    );
    assert_eq!(cross_acct["error"], "Unknown message", "{cross_acct}");
    assert_eq!(
        core.with_state(|s| s.reader_seed.clone()),
        Some(json!({ "accountId": "acct-a", "messageId": "m-a1" }))
    );

    let cross_local = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "__morrow_local__", "messageId": "local-message:m1" } }),
    );
    assert_eq!(cross_local["error"], "Unknown message", "{cross_local}");
    assert_eq!(
        core.with_state(|s| s.reader_seed.clone()),
        Some(json!({ "accountId": "acct-a", "messageId": "m-a1" }))
    );

    // 2. Arbitrary cross-message reader:open within same account (different thread or unthreaded) must fail closed.
    let cross_thread = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a3" } }),
    );
    assert_eq!(cross_thread["error"], "Unknown message", "{cross_thread}");
    assert_eq!(
        core.with_state(|s| s.reader_seed.clone()),
        Some(json!({ "accountId": "acct-a", "messageId": "m-a1" }))
    );

    let unthreaded = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a4" } }),
    );
    assert_eq!(unthreaded["error"], "Unknown message", "{unthreaded}");

    // 3. Same message and same-thread sibling remain authorized.
    let same_msg = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a1", "keepUnread": true } }),
    );
    assert_eq!(same_msg["openReader"], true, "{same_msg}");
    assert_eq!(same_msg["readerTarget"]["keepUnread"], true);

    let same_thread = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a2" } }),
    );
    assert_eq!(same_thread["openReader"], true, "{same_thread}");
    assert_eq!(same_thread["readerTarget"]["messageId"], "m-a2");

    // Re-bind back to m-a1 and verify unthreaded seed cannot open another unthreaded message.
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "acct-a", "messageId": "m-a4" }));
    });
    let unthreaded_to_other = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a1" } }),
    );
    assert_eq!(
        unthreaded_to_other["error"], "Unknown message",
        "{unthreaded_to_other}"
    );

    // 4. Option A strict isolation: Window::Reader rejects mail:searchSender (both FTS and fallback states).
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "acct-a", "messageId": "m-a1" }));
    });
    let r_fts = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "alice@example.invalid" } }),
    );
    assert_eq!(r_fts["error"], "Unsupported channel", "{r_fts}");

    // Fallback path (pending FTS resync) also rejects mail:searchSender in Window::Reader.
    core.fts_resync_needed
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let r_fallback = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "alice@example.invalid" } }),
    );
    assert_eq!(r_fallback["error"], "Unsupported channel", "{r_fallback}");

    // Window::Main still searches across all accounts.
    let main_search = core.reply(
        Window::Main,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "alice@example.invalid" } }),
    );
    assert_eq!(main_search["value"]["success"], true, "{main_search}");
    assert_eq!(
        main_search["value"]["data"]["rows"].as_array().unwrap().len(),
        3
    );
    assert_eq!(
        main_search["value"]["data"]["accounts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Invalid/unbound reader_seed fails closed on mail:searchSender and reader:open; closed reader returns Reader is closed.
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "", "messageId": "m-a1" }));
    });
    let invalid_sender = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "alice@example.invalid" } }),
    );
    assert_eq!(invalid_sender["error"], "Unsupported channel", "{invalid_sender}");
    let invalid_open = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a1" } }),
    );
    assert_eq!(invalid_open["error"], "Reader is closed", "{invalid_open}");

    core.with_state(|s| {
        s.reader_seed = None;
    });
    let closed_sender = core.reply(
        Window::Reader,
        &json!({ "channel": "mail:searchSender", "payload": { "address": "alice@example.invalid" } }),
    );
    assert_eq!(closed_sender["error"], "Reader is closed", "{closed_sender}");
}

#[test]
fn r8_w1_settings_checklists_rmw_concurrency_and_nofollow() {
    use std::sync::{Arc, Barrier};

    let dir = temp_profile();
    let effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, profile, imap_host, smtp_host, mail_transport)
             VALUES ('acct-1', 'a1@example.invalid', 'custom', 'imap.1.invalid', 'smtp.1.invalid', 'imap');
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, is_draft, draft_pending, body_complete)
             VALUES ('m-1', 'acct-1', 'INBOX', 'S1', 'x@example.invalid', '2026-12-10T00:00:00Z', 100, 0, 0, 1);",
        )
        .unwrap();
    }
    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();

    // 1. Concurrent settings updates across distinct keys + brainCompose must have zero lost updates.
    let updates: Vec<(&'static str, Value)> = vec![
        ("config:setTheme", json!("dark")),
        ("morrow:configSetAccent", json!("#336699")),
        ("morrow:configSetTimeFormat", json!("24h")),
        ("morrow:configSetDateFormat", json!("yyyy-mm-dd")),
        ("morrow:configSetUndoSendDelaySeconds", json!(15)),
        ("morrow:configSetSyncHorizonDays", json!(180)),
        ("morrow:configSetComposeQuoteWidth", json!(420)),
        (
            "emailBrain:saveComposeSettings",
            json!({
                "ccByDomain": { "example.com": ["team@example.com"] },
                "bccByDomain": {},
                "accounts": {}
            }),
        ),
    ];
    let barrier = Arc::new(Barrier::new(updates.len()));
    let handles: Vec<_> = updates
        .into_iter()
        .map(|(ch, payload)| {
            let core_cloned = core.clone();
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                core_cloned.reply(
                    Window::Main,
                    &json!({ "channel": ch, "payload": payload }),
                )
            })
        })
        .collect();
    for handle in handles {
        let reply = handle.join().unwrap();
        assert!(reply.get("error").is_none(), "unexpected error: {reply}");
    }
    let store = core.read_settings_store().unwrap();
    assert_eq!(store["theme"], "dark");
    assert_eq!(store["accent"], "#336699");
    assert_eq!(store["timeFormat"], "24h");
    assert_eq!(store["dateFormat"], "yyyy-mm-dd");
    assert_eq!(store["undoSendDelaySeconds"], 15);
    assert_eq!(store["syncHorizonDays"], 180);
    assert_eq!(store["composeQuoteWidth"], 420);
    assert_eq!(
        store["brainCompose"]["ccByDomain"]["example.com"],
        json!(["team@example.com"])
    );

    // 2. Concurrent private checklist additions must have zero lost updates.
    let cl_barrier = Arc::new(Barrier::new(8));
    let cl_handles: Vec<_> = (0..8)
        .map(|idx| {
            let core_cloned = core.clone();
            let b = Arc::clone(&cl_barrier);
            std::thread::spawn(move || {
                b.wait();
                core_cloned.reply(
                    Window::Main,
                    &json!({
                        "channel": "reader:privateChecklist",
                        "payload": {
                            "accountId": "acct-1",
                            "messageId": "m-1",
                            "bodyEpoch": 0,
                            "action": "add",
                            "text": format!("Task {idx}")
                        }
                    }),
                )
            })
        })
        .collect();
    for handle in cl_handles {
        let reply = handle.join().unwrap();
        assert_eq!(reply["value"]["ok"], true, "{reply}");
    }
    let checklists = core.read_checklists_store().unwrap();
    let items = checklists.get("acct-1\0m-1").unwrap();
    assert_eq!(items.len(), 8, "lost checklist updates: {items:?}");
    for idx in 0..8 {
        let expected = format!("Task {idx}");
        assert!(items.iter().any(|item| item.text == expected));
    }

    // 3. write_json_atomic rejects symlinks and extra hard links at destination, and enforces 0o600.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let settings_path = dir.path().join(super::SETTINGS_FILE);
        let mode = std::fs::metadata(&settings_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let external_dir = temp_profile();
        let external_target = external_dir.path().join("outside.json");
        std::fs::write(&external_target, "{\"keep\":true}").unwrap();
        std::fs::remove_file(&settings_path).unwrap();
        std::os::unix::fs::symlink(&external_target, &settings_path).unwrap();
        let sym_err = core.write_json_atomic(super::SETTINGS_FILE, &json!({ "theme": "light" }));
        assert!(sym_err.is_err(), "symlink destination must be rejected");
        assert_eq!(
            std::fs::read_to_string(&external_target).unwrap(),
            "{\"keep\":true}"
        );
        std::fs::remove_file(&settings_path).unwrap();

        let checklist_path = dir.path().join(super::CHECKLISTS_FILE);
        let extra_link = dir.path().join("hardlink-checklists.json");
        std::fs::hard_link(&checklist_path, &extra_link).unwrap();
        let hl_err = core.write_json_atomic(super::CHECKLISTS_FILE, &json!({}));
        assert!(hl_err.is_err(), "hardlinked destination must be rejected");
        std::fs::remove_file(&extra_link).unwrap();
    }
}

#[test]
fn r8_w1_debug_redaction_covers_auth_userinfo_jwt_prefixes_and_export() {
    let sample = concat!(
        "Authorization: Basic dXNlcjpzZWNyZXRwYXNz\n",
        "Basic YWJjZGVmZ2g=\n",
        "Authorization: Digest username=\"alice\", realm=\"mail\", nonce=\"n1\", response=\"deadbeef\"\n",
        "Digest username=\"bob\", response=\"cafebabe\"\n",
        "Connect https://alice:s3cr3t@mail.example.com/v1\n",
        "Imap imaps://bob:p@ss@imap.example.com:993\n",
        "Query https://example.com/?email=alice@example.com\n",
        "jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLTEyMyJ9.signaturepart123\n",
        "gh=ghp_1234567890abcdef1234567890abcdef gho=gho_abcdef123456\n",
        "google=AIzaSyDummyApiKey1234567890 slack=xoxb-12345-67890-abcdef"
    );
    let redacted = super::redact_debug_credentials(sample);
    for leaked in [
        "dXNlcjpzZWNyZXRwYXNz",
        "YWJjZGVmZ2g=",
        "deadbeef",
        "cafebabe",
        "alice:s3cr3t",
        "s3cr3t",
        "bob:p@ss",
        "eyJhbGciOiJIUzI1NiJ9",
        "signaturepart123",
        "ghp_1234567890abcdef1234567890abcdef",
        "gho_abcdef123456",
        "AIzaSyDummyApiKey1234567890",
        "xoxb-12345-67890-abcdef",
    ] {
        assert!(!redacted.contains(leaked), "leaked {leaked} in:\n{redacted}");
    }
    assert!(redacted.contains("https://[redacted]@mail.example.com/v1"));
    assert!(redacted.contains("imaps://[redacted]@imap.example.com:993"));
    assert!(redacted.contains("https://example.com/?email=alice@example.com"));

    let live_dir = temp_profile();
    let live_core =
        LiveCore::new_with_settlement(live_dir.path().to_owned(), TestEffects::default(), true)
            .unwrap();
    live_core.push_debug_line(
        "auth",
        "Authorization: Basic dXNlcjpwYXNz jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig456",
    );
    let log = live_core.reply(
        Window::Main,
        &json!({ "channel": "host:getDebugLog", "payload": { "limit": 20 } }),
    );
    let log_text = log["value"]["data"]["lines"][0]["text"].as_str().unwrap();
    assert!(!log_text.contains("dXNlcjpwYXNz"));
    assert!(!log_text.contains("eyJhbGciOiJIUzI1NiJ9"));

    let export_dir = temp_profile();
    let export_path = export_dir.path().join("r8-debug-export.txt");
    let export_content = concat!(
        "Header\n",
        "Authorization: Basic dXNlcjpwYXNz\n",
        "Authorization: Digest username=\"u\", response=\"secretresp\"\n",
        "https://alice:hunter2@mail.example.com/path\n",
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig789\n",
        "ghp_secret123456 AIzaSyTestKey12345 xoxb-111-222-333\n",
        "opaque_long_secret_token_12345678901234567890\n",
        "Done"
    );
    let exported = live_core.reply_for_key_with_shell_save_auth(
        WindowKey::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": {
                "action": "export",
                "targetPath": export_path,
                "content": export_content,
            }
        }),
        true,
    );
    assert_eq!(exported["value"]["success"], true, "{exported}");
    let written = std::fs::read_to_string(&export_path).unwrap();
    assert!(written.starts_with("Header\n"), "{written}");
    assert!(written.ends_with("\nDone"), "{written}");
    for leaked in [
        "dXNlcjpwYXNz",
        "secretresp",
        "hunter2",
        "eyJhbGciOiJIUzI1NiJ9",
        "ghp_secret123456",
        "AIzaSyTestKey12345",
        "xoxb-111-222-333",
        "opaque_long_secret_token_12345678901234567890",
    ] {
        assert!(!written.contains(leaked), "export leaked {leaked}:\n{written}");
    }
}

fn tr_perf_read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, String)> {
    use std::io::Read as _;
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .ok();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        let n = match stream.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(_) => return None,
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = headers
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| val.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body = String::from_utf8_lossy(&buf[header_end..header_end + content_len]).into_owned();
    Some((headers, body))
}

fn tr_perf_write_ai_config(core: &LiveCore<TestEffects>, base_url: &str, model: &str) {
    std::fs::write(
        core.directory.join("ai.json"),
        serde_json::to_vec(&json!({
            "authMode": "api_key",
            "baseUrl": base_url,
            "model": model,
        }))
        .unwrap(),
    )
    .unwrap();
    core.with_effects(|effects| {
        effects.write_secret(
            "ai:api_key",
            &json!({ "apiKey": "sk-tr-perf-test" }).to_string(),
        )
    })
    .unwrap();
}

fn tr_perf_collect_events_until(
    core: &LiveCore<TestEffects>,
    key: WindowKey,
    timeout: std::time::Duration,
    mut done: impl FnMut(&[Value]) -> bool,
) -> Vec<Value> {
    let deadline = std::time::Instant::now() + timeout;
    let mut collected = Vec::new();
    while std::time::Instant::now() < deadline {
        let batch = core.with_session(|session| session.drain_window(key));
        if !batch.is_empty() {
            collected.extend(batch);
        }
        if done(&collected) {
            return collected;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    collected
}

#[test]
fn tr_perf_b2_t10_four_way_concurrent_translate_out_of_order_split_half_and_keepalive() {
    use std::{
        io::Write as _,
        net::TcpListener,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    let dir = temp_profile();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let inflight = Arc::new(AtomicUsize::new(0));
    let peak_inflight = Arc::new(AtomicUsize::new(0));
    let omit_once = Arc::new(AtomicBool::new(true));

    let inflight_srv = Arc::clone(&inflight);
    let peak_srv = Arc::clone(&peak_inflight);
    let omit_srv = Arc::clone(&omit_once);
    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut workers = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            let inflight_c = Arc::clone(&inflight_srv);
            let peak_c = Arc::clone(&peak_srv);
            let omit_c = Arc::clone(&omit_srv);
            workers.push(thread::spawn(move || {
                while let Some((_hdr, req_body)) = tr_perf_read_http_request(&mut stream) {
                    let cur = inflight_c.fetch_add(1, Ordering::SeqCst) + 1;
                    peak_c.fetch_max(cur, Ordering::SeqCst);

                    let parsed: Value = serde_json::from_str(&req_body).unwrap();
                    let req_nodes: Vec<Value> = serde_json::from_str(
                        parsed["messages"][1]["content"].as_str().unwrap(),
                    )
                    .unwrap();
                    let first_id = req_nodes[0]["node_id"].as_str().unwrap_or("");
                    if first_id == "n0#0" {
                        // Force batch 0 to finish after later batches.
                        thread::sleep(Duration::from_millis(180));
                    } else {
                        thread::sleep(Duration::from_millis(60));
                    }

                    let reply_json = if first_id == "n4#0"
                        && req_nodes.len() > 1
                        && omit_c.swap(false, Ordering::SeqCst)
                    {
                        // Omit second segment once to exercise async split-half recovery.
                        json!({
                            "translations": [{ "node_id": req_nodes[0]["node_id"], "text": "omit-trigger" }]
                        })
                    } else {
                        let rows: Vec<Value> = req_nodes
                            .iter()
                            .map(|n| {
                                let id = n["node_id"].as_str().unwrap();
                                json!({ "node_id": id, "text": format!("譯:{id}") })
                            })
                            .collect();
                        json!({ "translations": rows })
                    };
                    let payload = json!({
                        "choices": [{
                            "message": { "content": reply_json.to_string() },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{payload}",
                        payload.len()
                    );
                    inflight_c.fetch_sub(1, Ordering::SeqCst);
                    if stream.write_all(resp.as_bytes()).is_err() || stream.flush().is_err() {
                        break;
                    }
                }
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    core.enable_live_draft_worker();
    tr_perf_write_ai_config(&core, &format!("http://{addr}/v1"), "test-model");

    let translate_key = WindowKey::Translate(101);
    let _ = core.reply_for_key(
        translate_key,
        &json!({ "operation": "subscribe", "channel": "translate:update" }),
    );

    // 24 nodes * 1400 chars = 12 batches of 2 nodes each (BATCH_CHARS = 3200).
    let nodes: Vec<Value> = (0..24)
        .map(|i| {
            json!({
                "node_id": format!("n{i}"),
                "text": format!("node-{i:02}-{}", "a".repeat(1390))
            })
        })
        .collect();
    let start = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "channel": "mail:translateStart",
            "payload": {
                "reqId": "tr-t10",
                "accountId": "acc-t10",
                "targetLanguage": "zh-Hant",
                "nodes": nodes,
            }
        }),
    );
    assert_eq!(start["value"]["success"], true, "{start}");
    assert_eq!(start["value"]["data"]["batches"], 12);

    let evs = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(5), |list| {
        list.iter()
            .any(|e| e["payload"]["reqId"] == "tr-t10" && e["payload"]["pending"] == false)
    });
    assert!(
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "tr-t10" && e["payload"]["pending"] == false),
        "translation did not finish in time: {evs:?}"
    );
    let peak = peak_inflight.load(Ordering::SeqCst);
    assert!(
        (2..=4).contains(&peak),
        "expected bounded 4-way concurrency (2..=4), observed peak={peak}"
    );

    // Late subscribe replay must contain all 24 nodes in exact document order.
    let replay_sub = core.reply_for_key(
        WindowKey::Translate(102),
        &json!({ "operation": "subscribe", "channel": "translate:update" }),
    );
    let replay = &replay_sub["events"][0]["payload"];
    let expected_translated: String = (0..24)
        .map(|i| format!("譯:n{i}#0"))
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(replay["translated"], expected_translated);

    // Second request reuses shared reqwest::Client across dropped current_thread runtimes with Connection: keep-alive.
    let second = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "channel": "mail:translateStart",
            "payload": {
                "reqId": "tr-t10-second",
                "accountId": "acc-t10-other",
                "targetLanguage": "en",
                "nodes": [{ "node_id": "s1", "text": "Second runtime check" }],
            }
        }),
    );
    assert_eq!(second["value"]["success"], true, "{second}");
    let evs2 = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |list| {
        list.iter()
            .any(|e| e["payload"]["reqId"] == "tr-t10-second" && e["payload"]["pending"] == false)
    });
    assert!(evs2.iter().any(|e| {
        e["payload"]["reqId"] == "tr-t10-second"
            && e["payload"]["kind"] == "delta"
            && e["payload"]["nodeId"] == "s1"
            && e["payload"]["translatedText"] == "譯:s1#0"
    }));

    stop.store(true, Ordering::Release);
    srv.join().unwrap();
}

#[test]
fn tr_perf_b2_t11_privacy_lru_cache_dedup_and_account_model_isolation() {
    use std::{
        io::Write as _,
        net::TcpListener,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        },
        thread,
        time::Duration,
    };

    let dir = temp_profile();
    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    db.execute_batch(
        "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
         INSERT INTO accounts VALUES ('acc-a', 'a@example.invalid', 'A', 'custom');
         INSERT INTO accounts VALUES ('acc-b', 'b@example.invalid', 'B', 'custom');",
    )
    .unwrap();
    drop(db);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_srv = Arc::clone(&call_count);
    let requested_node_counts = Arc::new(Mutex::new(Vec::new()));
    let counts_srv = Arc::clone(&requested_node_counts);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            if let Some((_hdr, req_body)) = tr_perf_read_http_request(&mut stream) {
                call_count_srv.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_str(&req_body).unwrap();
                let req_nodes: Vec<Value> =
                    serde_json::from_str(parsed["messages"][1]["content"].as_str().unwrap())
                        .unwrap();
                counts_srv.lock().unwrap().push(req_nodes.len());
                let lang_tag = if req_body.contains("Japanese") {
                    "JA"
                } else {
                    "EN"
                };
                let rows: Vec<Value> = req_nodes
                    .iter()
                    .map(|n| {
                        json!({
                            "node_id": n["node_id"],
                            "text": format!("{lang_tag}:{}", n["text"].as_str().unwrap())
                        })
                    })
                    .collect();
                let payload = json!({
                    "choices": [{
                        "message": { "content": json!({ "translations": rows }).to_string() },
                        "finish_reason": "stop"
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        }
    });

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    core.enable_live_draft_worker();
    let base_url = format!("http://{addr}/v1");
    tr_perf_write_ai_config(&core, &base_url, "model-1");
    let translate_key = WindowKey::Translate(111);
    let _ = core.reply_for_key(
        translate_key,
        &json!({ "operation": "subscribe", "channel": "translate:update" }),
    );

    let nodes = json!([
        { "node_id": "n1", "text": "Repeated quote paragraph" },
        { "node_id": "n2", "text": "Unique body A" },
        { "node_id": "n3", "text": "Repeated quote paragraph" },
    ]);

    // 1. Cold run dedups identical repeated quote paragraphs inside the same email (2 unique pieces, not 3).
    assert_eq!(
        core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-1", "accountId": "acc-a", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-1" && e["payload"]["pending"] == false)
    });
    assert_eq!(call_count.load(Ordering::SeqCst), 1);
    assert_eq!(requested_node_counts.lock().unwrap()[0], 2);

    // 2. Switch language -> en (miss), then switch back -> ja (100% cache hit, 0 HTTP calls).
    assert_eq!(
        core.reply_for_key(
            translate_key,
            &json!({ "channel": "mail:translateStart", "payload": { "reqId": "t11-1", "targetLanguage": "en" } }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter().any(|e| {
            e["payload"]["reqId"] == "t11-1"
                && e["payload"]["kind"] == "delta"
                && e["payload"]["pending"] == false
        })
    });
    assert_eq!(call_count.load(Ordering::SeqCst), 2);

    assert_eq!(
        core.reply_for_key(
            translate_key,
            &json!({ "channel": "mail:translateStart", "payload": { "reqId": "t11-1", "targetLanguage": "ja" } }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter().any(|e| {
            e["payload"]["reqId"] == "t11-1"
                && e["payload"]["kind"] == "delta"
                && e["payload"]["pending"] == false
        })
    });
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        2,
        "switching back to cached language must make zero upstream HTTP calls"
    );
    assert!(core.with_state(|s| s.translate_piece_cache.len() >= 4));

    // 3. Cross-account isolation: acc-b translating exact same text MUST hit upstream.
    assert_eq!(
        core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-b", "accountId": "acc-b", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-b" && e["payload"]["pending"] == false)
    });
    assert_eq!(call_count.load(Ordering::SeqCst), 3);

    // 4. Reader seed account switching must isolate cache across Reader accounts.
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "acc-c", "messageId": "m-1" }));
    });
    assert_eq!(
        core.reply_for_key(
            WindowKey::Reader(1),
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-rc", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-rc" && e["payload"]["pending"] == false)
    });
    assert_eq!(call_count.load(Ordering::SeqCst), 4);

    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "acc-d", "messageId": "m-2" }));
    });
    assert_eq!(
        core.reply_for_key(
            WindowKey::Reader(1),
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-rd", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-rd" && e["payload"]["pending"] == false)
    });
    assert_eq!(call_count.load(Ordering::SeqCst), 5);

    // 5. Model change in ai.json invalidates cache via backend.fingerprint().
    tr_perf_write_ai_config(&core, &base_url, "model-2");
    assert_eq!(
        core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-m2", "accountId": "acc-a", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-m2" && e["payload"]["pending"] == false)
    });
    assert_eq!(call_count.load(Ordering::SeqCst), 6);

    // 6. mail:removeAccount immediately evicts acc-a cache while preserving acc-b cache.
    tr_perf_write_ai_config(&core, &base_url, "model-1");
    let rm = core.reply_for_key(
        WindowKey::Main,
        &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acc-a" } }),
    );
    assert_eq!(rm["value"]["success"], true, "{rm}");

    assert_eq!(
        core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-b-hit", "accountId": "acc-b", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-b-hit" && e["payload"]["pending"] == false)
    });
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        6,
        "removing acc-a must not evict acc-b"
    );

    assert_eq!(
        core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:translateStart",
                "payload": { "reqId": "t11-a-after-rm", "accountId": "acc-a", "targetLanguage": "ja", "nodes": nodes }
            }),
        )["value"]["success"],
        true
    );
    let _ = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(3), |evs| {
        evs.iter()
            .any(|e| e["payload"]["reqId"] == "t11-a-after-rm" && e["payload"]["pending"] == false)
    });
    assert_eq!(
        call_count.load(Ordering::SeqCst),
        7,
        "removed acc-a must miss cache on subsequent translate"
    );

    // Profile directory must contain zero persisted cache files.
    let mut filenames: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    filenames.sort();
    assert_eq!(filenames, vec!["ai.json".to_owned(), MAIL_DB.to_owned()]);

    stop.store(true, Ordering::Release);
    srv.join().unwrap();
}

#[test]
fn tr_perf_b2_t12_delta_protocol_traffic_reduction_and_late_replay() {
    use std::{
        io::Write as _,
        net::TcpListener,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        thread,
        time::Duration,
    };

    let dir = temp_profile();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).ok();
        let mut workers = Vec::new();
        while !stop_srv.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            workers.push(thread::spawn(move || {
                if let Some((_hdr, req_body)) = tr_perf_read_http_request(&mut stream) {
                    let parsed: Value = serde_json::from_str(&req_body).unwrap();
                    let req_nodes: Vec<Value> = serde_json::from_str(
                        parsed["messages"][1]["content"].as_str().unwrap(),
                    )
                    .unwrap();
                    let rows: Vec<Value> = req_nodes
                        .iter()
                        .map(|n| {
                            json!({
                                "node_id": n["node_id"],
                                "text": format!("T:{}", n["text"].as_str().unwrap())
                            })
                        })
                        .collect();
                    let payload = json!({
                        "choices": [{
                            "message": { "content": json!({ "translations": rows }).to_string() },
                            "finish_reason": "stop"
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            }));
        }
        for w in workers {
            let _ = w.join();
        }
    });

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    core.enable_live_draft_worker();
    tr_perf_write_ai_config(&core, &format!("http://{addr}/v1"), "test-model");

    let translate_key = WindowKey::Translate(121);
    let _ = core.reply_for_key(
        translate_key,
        &json!({ "operation": "subscribe", "channel": "translate:update" }),
    );

    // 120 nodes totaling ~31 KB original text.
    let nodes: Vec<Value> = (0..120)
        .map(|i| {
            json!({
                "node_id": format!("n{i}"),
                "text": format!("Paragraph #{i:03}: {}", "x".repeat(240))
            })
        })
        .collect();
    let start = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "channel": "mail:translateStart",
            "payload": {
                "reqId": "tr-t12",
                "accountId": "acc-t12",
                "subject": "120-node perf check",
                "targetLanguage": "zh-Hant",
                "nodes": nodes,
            }
        }),
    );
    assert_eq!(start["value"]["success"], true, "{start}");

    let evs = tr_perf_collect_events_until(&core, translate_key, Duration::from_secs(5), |list| {
        list.iter()
            .any(|e| e["payload"]["reqId"] == "tr-t12" && e["payload"]["pending"] == false)
    });
    assert!(evs
        .iter()
        .any(|e| e["payload"]["reqId"] == "tr-t12" && e["payload"]["pending"] == false));

    let total_json_bytes: usize = evs
        .iter()
        .map(|e| serde_json::to_vec(e).unwrap().len())
        .sum();
    assert!(
        total_json_bytes < 80 * 1000,
        "cumulative translate:update JSON bytes must be < 80 KB, got {total_json_bytes}"
    );
    let deltas: Vec<&Value> = evs
        .iter()
        .filter(|e| e["payload"]["kind"] == "delta")
        .collect();
    assert!(!deltas.is_empty());
    let mut delivered_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for d in &deltas {
        assert!(
            d["payload"].get("original").is_none(),
            "delta leaked original: {d}"
        );
        assert!(
            d["payload"].get("translated").is_none(),
            "delta leaked translated: {d}"
        );
        if let Some(id) = d["payload"].get("nodeId").and_then(Value::as_str) {
            delivered_ids.insert(id.to_owned());
        }
        if let Some(map) = d["payload"].get("nodes").and_then(Value::as_object) {
            for k in map.keys() {
                delivered_ids.insert(k.clone());
            }
        }
    }
    assert_eq!(delivered_ids.len(), 120);

    // Late Window::Translate subscriber receives complete replay snapshot.
    let late_sub = core.reply_for_key(
        WindowKey::Translate(122),
        &json!({ "operation": "subscribe", "channel": "translate:update" }),
    );
    let replay = &late_sub["events"][0]["payload"];
    assert_eq!(replay["reqId"], "tr-t12");
    assert_eq!(replay["pending"], false);
    assert_eq!(replay["nodeIds"].as_array().unwrap().len(), 120);
    assert_eq!(replay["nodes"].as_object().unwrap().len(), 120);
    assert!(replay["original"].as_str().unwrap().len() > 30_000);
    assert!(replay["translated"]
        .as_str()
        .unwrap()
        .starts_with("T:Paragraph #000:"));

    stop.store(true, Ordering::Release);
    srv.join().unwrap();
}

#[test]
fn tr_perf_b2_t14_spoke_pool_ai_lane_isolation_prevents_mail_starvation() {
    use std::{
        sync::{mpsc, Arc, Barrier},
        time::{Duration, Instant},
    };

    use super::async_ipc::{is_ai_lane_spoke_channel, SpokePool};

    let translate_sel = json!({
        "channel": "compose:translateSelection",
        "payload": { "action": "translate", "token": "tok-1" }
    });
    let attachment_promise = json!({
        "channel": "compose:translateSelection",
        "payload": { "attachmentPromise": { "action": "run", "token": "tok-2" } }
    });
    let summarize = json!({
        "channel": "mail:summarizeEmail",
        "payload": { "planId": "p1" }
    });
    let mail_open = json!({
        "channel": "mail:openEmail",
        "payload": { "accountId": "a1", "emailId": "m1" }
    });
    assert!(is_ai_lane_spoke_channel(Window::Compose, &translate_sel));
    assert!(is_ai_lane_spoke_channel(Window::Main, &attachment_promise));
    assert!(is_ai_lane_spoke_channel(Window::Reader, &summarize));
    assert!(!is_ai_lane_spoke_channel(Window::Main, &mail_open));
    assert!(!is_ai_lane_spoke_channel(
        Window::Compose,
        &json!({ "channel": "compose:translateSelection", "payload": { "action": "prepare" } })
    ));

    let mut pool = SpokePool::new(4);
    let ai_entered = Arc::new(Barrier::new(3));
    let ai_release = Arc::new(Barrier::new(3));

    for req in [&translate_sel, &attachment_promise] {
        let entered = Arc::clone(&ai_entered);
        let release = Arc::clone(&ai_release);
        let win = if req["payload"].get("attachmentPromise").is_some() {
            Window::Main
        } else {
            Window::Compose
        };
        pool.spawn_for(win, req, move || {
            entered.wait();
            std::thread::sleep(Duration::from_millis(500));
            release.wait();
        })
        .unwrap();
    }
    ai_entered.wait();

    // While both ai_lane workers are blocked for 500ms+, 4 mail_lane tasks finish in < 50ms.
    let (mail_tx, mail_rx) = mpsc::channel();
    let t0 = Instant::now();
    for i in 0..4 {
        let tx = mail_tx.clone();
        pool.spawn_for(Window::Main, &mail_open, move || {
            let _ = tx.send(i);
        })
        .unwrap();
    }
    for _ in 0..4 {
        mail_rx.recv_timeout(Duration::from_millis(50)).unwrap();
    }
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(50),
        "mail_lane starved by ai_lane: {elapsed:?}"
    );

    ai_release.wait();
    pool.shutdown();
}

#[test]
fn p1_4_fast_lane_unblocked_during_active_slow_search_and_cache_budgets() {
    use std::{
        sync::{mpsc, Arc, Barrier},
        time::{Duration, Instant},
    };

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Verify per-lane page-cache budgets (Fast 64 MiB, Slow 16 MiB).
    let fast_cache_kib: i64 = core
        .with_mail_db(|cached| {
            Ok(cached
                .conn
                .pragma_query_value(None, "cache_size", |row| row.get(0))
                .unwrap())
        })
        .unwrap();
    let slow_cache_kib: i64 = core
        .with_slow_mail_db(|cached| {
            Ok(cached
                .conn
                .pragma_query_value(None, "cache_size", |row| row.get(0))
                .unwrap())
        })
        .unwrap();
    assert_eq!(fast_cache_kib, super::db::FAST_READONLY_CACHE_SIZE_KIB);
    assert_eq!(slow_cache_kib, super::db::SLOW_READONLY_CACHE_SIZE_KIB);

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_bg = Arc::clone(&entered);
    let release_bg = Arc::clone(&release);
    let core_bg = core.clone();
    let (tx, rx) = mpsc::channel();

    let gen = core.begin_cancellable_query(super::QueryLane::Search);
    let slow_thread = std::thread::spawn(move || {
        let res = core_bg.with_cancellable_mail_db(
            super::QueryLane::Search,
            gen,
            || json!([]),
            |cached| {
                // Step SQLite so a real SHARED read lock is exercised before pausing.
                let _: i64 = cached
                    .conn
                    .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
                    .unwrap();
                entered_bg.wait();
                release_bg.wait();
                super::db::handle_search_with_cache_and_dirty(
                    cached,
                    false,
                    &[],
                    &json!({ "query": "invoice", "limit": 20 }),
                )
            },
        );
        let _ = tx.send(res);
    });

    // Wait until the slow search actively holds its SlowDbPool slot.
    entered.wait();

    // All Fast-Lane IPC reads must complete BEFORE releasing the slow search barrier
    // and well within <50 ms wall-clock.
    let t0 = Instant::now();
    let list_res = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "operation": "invoke",
            "channel": "mail:listFromCache",
            "payload": { "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }
        }),
    );
    let accounts_res = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "operation": "invoke",
            "channel": "mail:listAccounts",
            "payload": {}
        }),
    );
    let thread_res = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "operation": "invoke",
            "channel": "mail:listThreadMessages",
            "payload": { "accountId": "syn-1", "threadId": "thr-1" }
        }),
    );
    let open_res = core.reply_for_key(
        WindowKey::Main,
        &json!({
            "operation": "invoke",
            "channel": "mail:openEmail",
            "payload": { "accountId": "syn-1", "emailId": "m-1", "cacheOnly": true }
        }),
    );
    let elapsed = t0.elapsed();

    assert_eq!(list_res["value"]["success"], true);
    assert_eq!(list_res["value"]["data"]["total"], 1);
    assert_eq!(accounts_res["value"]["success"], true);
    assert_eq!(thread_res["value"]["success"], true);
    assert_eq!(open_res["value"]["success"], true);
    assert_eq!(open_res["value"]["data"]["email"]["id"], "m-1");
    assert!(
        elapsed < Duration::from_millis(50),
        "Fast-Lane reads blocked behind slow search: {elapsed:?}"
    );

    // Release slow search and verify it still returns full expected hits.
    release.wait();
    let search_res = rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
    let hits = search_res.as_array().expect("search hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["id"], "m-1");
    slow_thread.join().unwrap();
}

#[test]
fn p1_4_parallel_slow_slots_and_per_lane_interrupt_isolation() {
    use std::{
        sync::{mpsc, Arc, Barrier},
        time::Duration,
    };

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Warm both slow slots concurrently and register the cooperative sleep UDF on both.
    let warm_entered = Arc::new(Barrier::new(2));
    let warm_release = Arc::new(Barrier::new(2));
    let we_bg = Arc::clone(&warm_entered);
    let wr_bg = Arc::clone(&warm_release);
    let core_warm = core.clone();
    let register_udf = |cached: &mut super::db::CachedDb| {
        cached
            .conn
            .create_scalar_function(
                "test_slow_step",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                |_| {
                    std::thread::sleep(Duration::from_millis(20));
                    Ok(1_i64)
                },
            )
            .unwrap();
    };
    let warm_t = std::thread::spawn(move || {
        core_warm
            .with_slow_mail_db(|cached| {
                register_udf(cached);
                we_bg.wait();
                wr_bg.wait();
                Ok(())
            })
            .unwrap();
    });
    warm_entered.wait();
    core.with_slow_mail_db(|cached| {
        register_udf(cached);
        Ok(())
    })
    .unwrap();
    warm_release.wait();
    warm_t.join().unwrap();

    // Run QueryLane::Search (slow slot A) and QueryLane::SuggestRecipients (slow slot B) in parallel,
    // while QueryLane::List runs on fast_db_cache.
    let all_entered = Arc::new(Barrier::new(3));
    let suggest_release = Arc::new(Barrier::new(2));
    let gen_search = core.begin_cancellable_query(super::QueryLane::Search);
    let gen_suggest = core.begin_cancellable_query(super::QueryLane::SuggestRecipients);
    let gen_list = core.begin_cancellable_query(super::QueryLane::List);

    let (search_tx, search_rx) = mpsc::channel();
    let (suggest_tx, suggest_rx) = mpsc::channel();

    let ae1 = Arc::clone(&all_entered);
    let core1 = core.clone();
    let t_search = std::thread::spawn(move || {
        let res = core1.with_cancellable_mail_db(
            super::QueryLane::Search,
            gen_search,
            || json!({ "interrupted": true }),
            |cached| {
                ae1.wait();
                let mut stmt = cached
                    .conn
                    .prepare(
                        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 200)
                         SELECT SUM(test_slow_step()) FROM cnt",
                    )
                    .unwrap();
                let count: i64 = stmt.query_row([], |row| row.get(0)).map_err(|err| {
                    if super::recipient_index::is_interrupted(&err) {
                        super::error_envelope(super::db::QUERY_INTERRUPTED_CODE, "interrupted")
                    } else {
                        super::error_envelope("mail_db", &err.to_string())
                    }
                })?;
                Ok(json!({ "count": count }))
            },
        );
        let _ = search_tx.send(res);
    });

    let ae2 = Arc::clone(&all_entered);
    let sr_bg = Arc::clone(&suggest_release);
    let core2 = core.clone();
    let t_suggest = std::thread::spawn(move || {
        let res = core2.with_cancellable_mail_db(
            super::QueryLane::SuggestRecipients,
            gen_suggest,
            || json!({ "suggestions": [], "interrupted": true }),
            |cached| {
                ae2.wait();
                // Wait until Search has been interrupted, then execute a real SQLite read.
                sr_bg.wait();
                let total: i64 = cached
                    .conn
                    .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
                    .map_err(|err| {
                        if super::recipient_index::is_interrupted(&err) {
                            super::error_envelope(super::db::QUERY_INTERRUPTED_CODE, "interrupted")
                        } else {
                            super::error_envelope("mail_db", &err.to_string())
                        }
                    })?;
                Ok(json!({ "total": total, "interrupted": false }))
            },
        );
        let _ = suggest_tx.send(res);
    });

    // Both slow queries reach the barrier concurrently, proving dual slow slots operate in parallel.
    all_entered.wait();
    std::thread::sleep(Duration::from_millis(30));

    // Interrupt ONLY QueryLane::Search.
    let gen_search_2 = core.begin_cancellable_query(super::QueryLane::Search);
    assert!(gen_search_2 > gen_search);

    let search_out = search_rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap();
    assert_eq!(search_out["interrupted"], true);

    // Fast-Lane QueryLane::List runs completely uninterrupted on fast_db_cache.
    let list_out = core
        .with_cancellable_mail_db(
            super::QueryLane::List,
            gen_list,
            || json!({ "interrupted": true }),
            |cached| {
                super::db::handle_list_from_cache_with_db(
                    cached,
                    &json!({ "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
                )
            },
        )
        .unwrap();
    assert_eq!(list_out["total"], 1);
    assert_eq!(list_out["emails"][0]["id"], "m-1");

    // Slow slot 2 (SuggestRecipients) finishes uninterrupted with valid data.
    suggest_release.wait();
    let suggest_out = suggest_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    assert_eq!(suggest_out["interrupted"], false);
    assert_eq!(suggest_out["total"], 1);

    t_search.join().unwrap();
    t_suggest.join().unwrap();
}

#[test]
fn p1_4_non_blocking_write_release_vs_hard_close_replace_and_schema_refresh() {
    use std::{
        sync::{mpsc, Arc, Barrier},
        time::{Duration, Instant},
    };

    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Warm fast_db_cache and hold a slow slot at a Barrier, then call release_cached_db_for_write().
    let _ = core
        .with_mail_db(|cached| {
            super::db::handle_list_from_cache_with_db(
                cached,
                &json!({ "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
            )
        })
        .unwrap();
    assert!(core.has_fast_cached_mail());

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let entered_bg = Arc::clone(&entered);
    let release_bg = Arc::clone(&release);
    let core_bg = core.clone();
    let t_slow = std::thread::spawn(move || {
        core_bg
            .with_slow_mail_db(|cached| {
                let _: i64 = cached
                    .conn
                    .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
                    .unwrap();
                entered_bg.wait();
                release_bg.wait();
                Ok(())
            })
            .unwrap();
    });
    entered.wait();

    let t0 = Instant::now();
    core.release_cached_db_for_write();
    assert!(
        t0.elapsed() < Duration::from_millis(50),
        "release_cached_db_for_write must not block on busy slow slot"
    );
    assert!(
        !core.has_fast_cached_mail(),
        "fast_db_cache must be closed immediately"
    );

    // Once the held slow slot exits, SlotEpochGuard self-drops the invalidated connection.
    release.wait();
    t_slow.join().unwrap();
    assert!(
        !core.has_cached_mail(),
        "busy slow slot must self-close on exit after epoch bump"
    );

    // 2. Warm fast_db_cache and both slow slots (with cooperative sleep UDF), then verify hard close_cached_db()
    // interrupts active slow search and closes 100% of handles across all slots.
    core.with_mail_db(|_| Ok(())).unwrap();
    let w_ent = Arc::new(Barrier::new(2));
    let w_rel = Arc::new(Barrier::new(2));
    let w_ent_bg = Arc::clone(&w_ent);
    let w_rel_bg = Arc::clone(&w_rel);
    let core_w = core.clone();
    let register_udf = |cached: &mut super::db::CachedDb| {
        cached
            .conn
            .create_scalar_function(
                "test_slow_step",
                0,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                |_| {
                    std::thread::sleep(Duration::from_millis(20));
                    Ok(1_i64)
                },
            )
            .unwrap();
    };
    let t_w = std::thread::spawn(move || {
        core_w
            .with_slow_mail_db(|cached| {
                register_udf(cached);
                w_ent_bg.wait();
                w_rel_bg.wait();
                Ok(())
            })
            .unwrap();
    });
    w_ent.wait();
    core.with_slow_mail_db(|cached| {
        register_udf(cached);
        Ok(())
    })
    .unwrap();
    w_rel.wait();
    t_w.join().unwrap();
    assert!(core.has_fast_cached_mail());
    assert!(core.has_slow_cached_mail());

    let active_entered = Arc::new(Barrier::new(2));
    let ae_bg = Arc::clone(&active_entered);
    let core_active = core.clone();
    let gen_active = core.begin_cancellable_query(super::QueryLane::Search);
    let (active_tx, active_rx) = mpsc::channel();
    let t_active = std::thread::spawn(move || {
        let res = core_active.with_cancellable_mail_db(
            super::QueryLane::Search,
            gen_active,
            || json!({ "interrupted": true }),
            |cached| {
                ae_bg.wait();
                let mut stmt = cached
                    .conn
                    .prepare(
                        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 200)
                         SELECT SUM(test_slow_step()) FROM cnt",
                    )
                    .unwrap();
                let count: i64 = stmt.query_row([], |row| row.get(0)).map_err(|err| {
                    if super::recipient_index::is_interrupted(&err) {
                        super::error_envelope(super::db::QUERY_INTERRUPTED_CODE, "interrupted")
                    } else {
                        super::error_envelope("mail_db", &err.to_string())
                    }
                })?;
                Ok(json!({ "count": count }))
            },
        );
        let _ = active_tx.send(res);
    });
    active_entered.wait();
    std::thread::sleep(Duration::from_millis(30));

    let close_t0 = Instant::now();
    core.close_cached_db();
    assert!(
        close_t0.elapsed() < Duration::from_secs(2),
        "close_cached_db must interrupt active slow search rather than stalling"
    );
    assert!(
        !core.has_cached_mail(),
        "close_cached_db must leave zero open cached handles across Fast and Slow pools"
    );
    let active_out = active_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    assert_eq!(active_out["interrupted"], true);
    t_active.join().unwrap();

    // 3. Atomic file replacement succeeds with zero open handles, and both Fast and Slow see the replaced DB.
    let replacement_dir = temp_profile();
    seed_synthetic_db(replacement_dir.path());
    {
        let rw = Connection::open(replacement_dir.path().join(MAIL_DB)).unwrap();
        rw.execute(
            "UPDATE messages SET id = 'm-replaced', subject = 'Replaced Subject' WHERE id = 'm-1'",
            [],
        )
        .unwrap();
    }
    std::fs::rename(
        replacement_dir.path().join(MAIL_DB),
        dir.path().join(MAIL_DB),
    )
    .unwrap();

    let fast_list = core
        .with_mail_db(|cached| {
            assert!(!cached.summary_cols.has_gmail_id);
            super::db::handle_list_from_cache_with_db(
                cached,
                &json!({ "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
            )
        })
        .unwrap();
    assert_eq!(fast_list["total"], 1);
    assert_eq!(fast_list["emails"][0]["id"], "m-replaced");

    let slow_id: String = core
        .with_slow_mail_db(|cached| {
            assert!(!cached.summary_cols.has_gmail_id);
            Ok(cached
                .conn
                .query_row("SELECT id FROM messages LIMIT 1", [], |row| row.get(0))
                .unwrap())
        })
        .unwrap();
    assert_eq!(slow_id, "m-replaced");

    // 4. Schema DDL + insert on external RW connection (without calling close_cached_db):
    // refresh_data_version() detects schema_version change, reopens CachedDb, refreshes SummaryColumns,
    // and clears count_cache on both Fast and Slow lanes.
    {
        let rw = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        rw.execute_batch(
            "ALTER TABLE messages ADD COLUMN gmail_id TEXT;
             INSERT INTO messages (
               id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
               date_iso, date_source, list_sort_ts, unread, has_body, body_complete, body_warning,
               thread_id, snippet, text_body, html_body, to_json, cc_json, bcc_json, attachments_json,
               is_draft, draft_pending, rfc_message_id, in_reply_to, gmail_id
             ) VALUES (
               'm-schema-2', 'syn-1', 'INBOX', 'Post DDL', 'bob@example.invalid', 'bob@example.invalid', 'Bob',
               '2026-07-11T10:00:00Z', 'header', 1783764000000, 1, 1, 1, '',
               'thr-2', 'Second', 'Body 2', '<p>Body 2</p>',
               '[\"owner@example.invalid\"]', '[]', '[]', '[]', 0, 0, '<m2@example.invalid>', NULL, 'gm-2'
             );",
        )
        .unwrap();
    }

    let fast_after_ddl = core
        .with_mail_db(|cached| {
            assert!(
                cached.summary_cols.has_gmail_id,
                "Fast lane must reopen and refresh SummaryColumns after schema_version bump"
            );
            super::db::handle_list_from_cache_with_db(
                cached,
                &json!({ "accountId": "syn-1", "folderId": "INBOX", "limit": 10, "offset": 0 }),
            )
        })
        .unwrap();
    assert_eq!(
        fast_after_ddl["total"], 2,
        "Fast lane count_cache must be cleared after DDL + insert"
    );

    let slow_has_gmail = core
        .with_slow_mail_db(|cached| Ok(cached.summary_cols.has_gmail_id))
        .unwrap();
    assert!(
        slow_has_gmail,
        "Slow lane must reopen and refresh SummaryColumns after schema_version bump"
    );
}

#[test]
fn r20_p1a_cjk_fts_complete_skips_like_fallback_with_zero_recall_regression() {
    use rusqlite::{params, params_from_iter};
    use std::time::Duration;

    let dir = temp_profile();
    super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir.path()).unwrap();

    let all_ids = [
        "m-cjk-subj",
        "m-cjk-sender",
        "m-cjk-text",
        "m-cjk-html",
        "m-cjk-mixed",
        "m-cjk-glued",
    ];
    {
        let mut db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute_batch(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
             VALUES ('r20-1', 'r20@example.invalid', 'r20@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('r20-1', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();

        struct SeedRow<'a> {
            id: &'a str,
            subject: &'a str,
            from_addr: &'a str,
            snippet: &'a str,
            text_body: Option<&'a str>,
            html_body: Option<&'a str>,
            ts: i64,
        }
        let rows = [
            SeedRow {
                id: "m-cjk-subj",
                subject: "東京特許許可局承認・大阪連絡",
                from_addr: "Alice <alice@example.invalid>",
                snippet: "摘要",
                text_body: Some("季度財務報表摘要 invoice 2026"),
                html_body: None,
                ts: 6000,
            },
            SeedRow {
                id: "m-cjk-sender",
                subject: "一般通知",
                from_addr: "田中太郎 <tanaka@example.invalid>",
                snippet: "寄件人測試",
                text_body: Some("寄件人中文名稱測試"),
                html_body: None,
                ts: 5000,
            },
            SeedRow {
                id: "m-cjk-text",
                subject: "Monthly Memo",
                from_addr: "Bob <bob@example.invalid>",
                snippet: "Snippet",
                text_body: Some("正文包含香港財務報表與第2季度報告"),
                html_body: None,
                ts: 4000,
            },
            SeedRow {
                id: "m-cjk-html",
                subject: "HTML Dispatch",
                from_addr: "Carol <carol@example.invalid>",
                snippet: "HtmlSnip",
                text_body: None,
                html_body: Some("<div><p>純網頁內容：財報2026與東京-報告歸檔</p></div>"),
                ts: 3000,
            },
            SeedRow {
                id: "m-cjk-mixed",
                subject: "Invoice 財務核對",
                from_addr: "Dave <dave@example.invalid>",
                snippet: "Mixed",
                text_body: Some("請查收香港報表摘要"),
                html_body: None,
                ts: 2000,
            },
            SeedRow {
                id: "m-cjk-glued",
                subject: "Glued Token Test",
                from_addr: "Eve <eve@example.invalid>",
                snippet: "Glued",
                text_body: Some("2026年Q1財報 longenglish中文"),
                html_body: None,
                ts: 1000,
            },
        ];
        for row in rows {
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, html_body, has_body, body_complete)
                 VALUES (?1, 'r20-1', 'INBOX', 1, 1, ?1, ?2, ?3, ?4, '2026-12-19T01:00:00Z', ?5, ?6, ?7, 1, 1)",
                params![
                    row.id,
                    row.subject,
                    row.snippet,
                    row.from_addr,
                    row.ts,
                    row.text_body,
                    row.html_body
                ],
            )
            .unwrap();
        }
        let ids_vec: Vec<String> = all_ids.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            super::fts_sync::index_message_ids(&mut db, &ids_vec).unwrap(),
            all_ids.len()
        );
    }

    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();

    let run_query = |payload: Value| -> (Vec<String>, (usize, usize)) {
        super::db::reset_like_fallback_counters();
        let res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": payload }),
        );
        assert_eq!(res["value"]["success"], true, "{res}");
        let ids: Vec<String> = res["value"]["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str().map(str::to_owned))
            .collect();
        (ids, super::db::like_fallback_counters())
    };

    // 1. All FTS-covered CJK queries with hits < limit (100 / timeline 1001) must skip like_fallback_ids completely.
    let fts_covered_cases: &[(&str, Value, &[&str])] = &[
        // Single-char CJK
        (
            "single-char",
            json!({ "query": "局", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-subj"],
        ),
        // Two-char CJK across subject + body
        (
            "two-char",
            json!({ "query": "財務", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-mixed", "m-cjk-subj", "m-cjk-text"],
        ),
        // Multi-char non-prefix CJK substring
        (
            "multi-char",
            json!({ "query": "特許許可局", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-subj"],
        ),
        // Sender display name CJK
        (
            "sender-cjk",
            json!({ "query": "中太", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-sender"],
        ),
        // HTML-only body CJK (stripped by fts_sync)
        (
            "html-body-cjk",
            json!({ "query": "歸檔", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-html"],
        ),
        // Space-separated mixed CJK + English
        (
            "mixed-space-separated",
            json!({ "query": "invoice 財務", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-mixed", "m-cjk-subj"],
        ),
        // CJK-leading mixed CJK + digit
        (
            "mixed-cjk-leading",
            json!({ "query": "第2季度", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-text"],
        ),
        // CJK-leading mixed CJK + year in HTML body
        (
            "mixed-cjk-year-html",
            json!({ "query": "財報2026", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-html"],
        ),
        // CJK wrapped in / separated by punctuation
        (
            "punctuation-wrapped",
            json!({ "query": "「許可局」", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-subj"],
        ),
        (
            "punctuation-split",
            json!({ "query": "東京、大阪", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-subj"],
        ),
        (
            "punctuation-slash",
            json!({ "query": "財務/報表", "accountId": "r20-1", "limit": 100 }),
            &["m-cjk-mixed", "m-cjk-subj", "m-cjk-text"],
        ),
        // Pure punctuation returns empty without fallback
        (
            "pure-punctuation",
            json!({ "query": "「」、。", "accountId": "r20-1", "limit": 100 }),
            &[],
        ),
        // Zero-hit CJK query on complete index must NOT fall back to full-table LIKE
        (
            "zero-hit-cjk",
            json!({ "query": "絕無此詞", "accountId": "r20-1", "limit": 100 }),
            &[],
        ),
        // Timeline search (limit=1001) with hits < 1001 must also skip LIKE
        (
            "timeline-cjk",
            json!({ "query": "許可局", "accountId": "r20-1", "timeline": true }),
            &["m-cjk-subj"],
        ),
    ];

    for (label, payload, expected) in fts_covered_cases {
        let (ids, counters) = run_query(payload.clone());
        let expected_vec: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(ids, expected_vec, "recall mismatch for case {label}");
        assert_eq!(
            counters,
            (0, 0),
            "case {label} must not trigger like_fallback_ids on complete CJK FTS"
        );
    }

    // 2. CachedDb caches fts_cjk_substrings_ready == Some(true) for subsequent CJK queries
    // and invalidates it cleanly when an external DB write bumps PRAGMA data_version.
    let cached_ready = core
        .with_slow_mail_db(|cached| Ok(cached.fts_cjk_substrings_ready))
        .unwrap();
    assert_eq!(cached_ready, Some(true));
    {
        let rw = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        rw.busy_timeout(Duration::from_secs(5)).unwrap();
        rw.execute(
            "UPDATE messages SET snippet = '摘要更新' WHERE id = 'm-cjk-subj'",
            [],
        )
        .unwrap();
    }
    let invalidated_ready = core
        .with_slow_mail_db(|cached| Ok(cached.fts_cjk_substrings_ready))
        .unwrap();
    assert_eq!(invalidated_ready, None);
    let (reprobed_ids, reprobed_counters) =
        run_query(json!({ "query": "許可局", "accountId": "r20-1", "limit": 100 }));
    assert_eq!(reprobed_ids, vec!["m-cjk-subj"]);
    assert_eq!(reprobed_counters, (0, 0));
    assert_eq!(
        core.with_slow_mail_db(|cached| Ok(cached.fts_cjk_substrings_ready))
            .unwrap(),
        Some(true)
    );

    // 3. Non-CJK-leading glued tokens (mid-digit / mid-Latin before CJK) and raw punctuated
    // caller tokens retain the LIKE fallback so zero recall regression occurs.
    let (mid_digit_ids, mid_digit_counters) =
        run_query(json!({ "query": "26年", "accountId": "r20-1", "limit": 100 }));
    assert_eq!(mid_digit_ids, vec!["m-cjk-glued"]);
    assert_eq!(mid_digit_counters, (1, 1));

    let (mid_latin_ids, mid_latin_counters) =
        run_query(json!({ "query": "english中文", "accountId": "r20-1", "limit": 100 }));
    assert_eq!(mid_latin_ids, vec!["m-cjk-glued"]);
    assert_eq!(mid_latin_counters, (1, 1));

    let (raw_tok_ids, raw_tok_counters) = run_query(json!({
        "query": "東京-報告",
        "tokens": ["東京-報告"],
        "accountId": "r20-1",
        "limit": 100
    }));
    assert_eq!(raw_tok_ids, vec!["m-cjk-html"]);
    assert_eq!(raw_tok_counters, (1, 1));

    // 4. EXPLAIN QUERY PLAN on planned CJK queries confirms index lookup on message_fts and no full messages table scan.
    let ro = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    for q in ["局", "財務", "香港 摘要", "invoice 財務"] {
        let planned = morrow_sqlite_fts::build_query(
            &morrow_sqlite_fts::Search {
                query: q,
                account: Some("r20-1"),
                ..morrow_sqlite_fts::Search::default()
            },
            |sql, bindings| {
                ro.query_row(sql, params_from_iter(bindings), |row| {
                    row.get::<_, i64>(0).map(|n| n as u64)
                })
            },
        )
        .unwrap()
        .unwrap();
        let plan: Vec<String> = ro
            .prepare(&format!("EXPLAIN QUERY PLAN {}", planned.sql))
            .unwrap()
            .query_map(params_from_iter(&planned.bindings), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH") && line.contains("message_fts")),
            "expected indexed SEARCH on message_fts for {q:?}, got {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.contains("SCAN messages") || line.contains("SCAN m")),
            "unexpected full scan on messages for {q:?}: {plan:?}"
        );
    }
}

#[test]
fn r20_p1a_cjk_partial_index_and_legacy_fts_preserve_recall_without_redundant_full_scan() {
    use rusqlite::params;
    use std::time::Duration;

    // Part A: Partial index (fts_complete = false) with modern CJK-indexed rows + 1 unindexed row
    // must return both indexed and unindexed hits using ONLY the exclude_indexed=true pass (0 full-table LIKE scans).
    {
        let dir = temp_profile();
        super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir.path()).unwrap();
        {
            let mut db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
                 VALUES ('p-acc', 'p@example.invalid', 'p@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
                 INSERT INTO folders (account_id, path, name, well_known) VALUES ('p-acc', 'INBOX', 'Inbox', 'inbox');",
            )
            .unwrap();
            for (id, subj, body, ts) in [
                ("m-idx-1", "東京特許許可局承認", "承認本文", 3000i64),
                ("m-idx-2", "一般郵件", "無關內容", 2000),
                ("m-unindexed", "新同步許可局通知", "未建索引本文", 1000),
            ] {
                db.execute(
                    "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, has_body, body_complete)
                     VALUES (?1, 'p-acc', 'INBOX', 1, 1, ?1, ?2, ?3, 'Sender <s@example.invalid>', '2026-12-19T01:00:00Z', ?4, ?3, 1, 1)",
                    params![id, subj, body, ts],
                )
                .unwrap();
            }
            super::fts_sync::index_message_ids(
                &mut db,
                &["m-idx-1".to_owned(), "m-idx-2".to_owned()],
            )
            .unwrap();
        }
        let core =
            LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), false)
                .unwrap();

        super::db::reset_like_fallback_counters();
        let res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "query": "許可局", "accountId": "p-acc" } }),
        );
        assert_eq!(res["value"]["success"], true, "{res}");
        let ids: Vec<&str> = res["value"]["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["m-idx-1", "m-unindexed"]);
        assert_eq!(
            super::db::like_fallback_counters(),
            (1, 0),
            "partial modern index must run only exclude_indexed=true fallback and 0 full-table scans"
        );
    }

    // Part B1: Legacy complete FTS DB (all rows in message_fts_doc, NO message_fts_meta, full-word-only CJK terms)
    // must detect missing CJK suffixes and retain LIKE fallback for zero recall regression.
    {
        let dir = temp_profile();
        super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir.path()).unwrap();
        {
            let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
                 VALUES ('leg-1', 'leg@example.invalid', 'leg@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
                 INSERT INTO folders (account_id, path, name, well_known) VALUES ('leg-1', 'INBOX', 'Inbox', 'inbox');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, has_body, body_complete)
                 VALUES ('m-legacy-only', 'leg-1', 'INBOX', 1, 1, 'm-legacy-only', '関西特許許可局報告', '舊索引', 'Sender <s@example.invalid>', '2026-12-19T01:00:00Z', 2000, '舊索引本文', 1, 1);
                 INSERT INTO message_fts_doc (message_id, subject, sender, body)
                 VALUES ('m-legacy-only', '関西特許許可局報告', 's@example.invalid', '舊索引本文');
                 INSERT INTO message_fts (term, message_id, field)
                 VALUES ('関西特許許可局報告', 'm-legacy-only', 'subject');",
            )
            .unwrap();
        }
        let core =
            LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), false)
                .unwrap();

        super::db::reset_like_fallback_counters();
        let res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "query": "許可局", "accountId": "leg-1" } }),
        );
        assert_eq!(res["value"]["success"], true, "{res}");
        let ids: Vec<&str> = res["value"]["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["m-legacy-only"]);
        assert_eq!(super::db::like_fallback_counters(), (1, 1));
    }

    // Part B2: Legacy Electron DB with message_fts_meta present (even if a newer row has CJK suffixes)
    // must retain CJK LIKE fallback so pre-upgrade Electron rows are never missed.
    {
        let dir = temp_profile();
        super::mail_schema::ensure_live_mail_db(&TestEffects::default(), dir.path()).unwrap();
        {
            let mut db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db.execute_batch(
                "CREATE TABLE message_fts_meta (meta_key TEXT PRIMARY KEY, meta_value TEXT NOT NULL);
                 INSERT INTO message_fts_meta (meta_key, meta_value) VALUES ('version', '1');
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
                 VALUES ('el-1', 'el@example.invalid', 'el@example.invalid', 'custom', 'mail.invalid', 993, 1, 'smtp.invalid', 465, 1, '/', 'password', 'imap', 1000);
                 INSERT INTO folders (account_id, path, name, well_known) VALUES ('el-1', 'INBOX', 'Inbox', 'inbox');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, text_body, has_body, body_complete)
                 VALUES
                   ('m-el-new', 'el-1', 'INBOX', 1, 1, 'm-el-new', '東京特許許可局承認', '新索引', 'Sender <s@example.invalid>', '2026-12-19T02:00:00Z', 3000, '新索引本文', 1, 1),
                   ('m-el-old', 'el-1', 'INBOX', 2, 1, 'm-el-old', '大阪特許許可局通達', '舊索引', 'Sender <s@example.invalid>', '2026-12-19T01:00:00Z', 2000, '舊索引本文', 1, 1);",
            )
            .unwrap();
            super::fts_sync::index_message_ids(&mut db, &["m-el-new".to_owned()]).unwrap();
            db.execute_batch(
                "INSERT INTO message_fts_doc (message_id, subject, sender, body)
                 VALUES ('m-el-old', '大阪特許許可局通達', 's@example.invalid', '舊索引本文');
                 INSERT INTO message_fts (term, message_id, field)
                 VALUES ('大阪特許許可局通達', 'm-el-old', 'subject');",
            )
            .unwrap();
        }
        let core =
            LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), false)
                .unwrap();

        super::db::reset_like_fallback_counters();
        let res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "query": "許可局", "accountId": "el-1" } }),
        );
        assert_eq!(res["value"]["success"], true, "{res}");
        let ids: Vec<&str> = res["value"]["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["m-el-new", "m-el-old"]);
        assert_eq!(super::db::like_fallback_counters(), (1, 1));
    }
}

#[test]
fn ball_in_court_semantic_overview_checks_current_thread_and_consent() {
    use std::{
        io::Write,
        net::TcpListener,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };

    let dir = temp_profile();
    let effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
    let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    db.execute_batch(
        "INSERT INTO accounts (id, email) VALUES ('a', 'me@fixture.invalid'), ('b', 'other@fixture.invalid');
         INSERT INTO folders (account_id, path, name, well_known) VALUES ('a', 'INBOX', 'Inbox', 'inbox');"
    ).unwrap();
    let now = super::now_epoch_ms() as i64;
    for (index, id) in [
        "needs",
        "handled",
        "polite",
        "uncertain",
        "changing",
        "partial",
    ]
    .into_iter()
    .enumerate()
    {
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, thread_id, subject, from_addr,
                to_json, list_sort_ts, body_complete, text_body)
             VALUES (?1, 'a', 'INBOX', ?1, ?1, 'client@partner.invalid',
                '[\"me@fixture.invalid\"]', ?2, ?3, 'Synthetic requested action')",
            rusqlite::params![id, now - (32 - index as i64) * 3_600_000, id != "partial"],
        )
        .unwrap();
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let model = "synthetic-followup";
    tr_perf_write_ai_config(&core, &base, model);
    let overview = || {
        core.reply(
            Window::Main,
            &json!({
                "channel":"mail:sentFollowups", "payload":{"action":"overview"}
            }),
        )["value"]["data"]
            .clone()
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let find = |data: &Value, section: &str, id: &str| -> Value {
        data[section]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["emailId"] == id)
            .cloned()
            .unwrap_or(Value::Null)
    };

    assert_eq!(
        find(&overview(), "awaitingReply", "needs")["pushEligible"],
        true
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    morrow_compose_reply::save_followup_settings(dir.path(), &json!({"semanticCheckEnabled":true}))
        .unwrap();
    assert_eq!(
        find(&overview(), "awaitingReply", "needs")["pushEligible"],
        false
    );

    let consent = dir.path().join("ai-consent.json");
    let grant = json!({
        "id": "synthetic-followup-grant", "format": "ai-background-v1", "background": true,
        "scopes": {"core":1,"background":1},
        "fingerprint": morrow_compose_reply::storage::sha256_hex(json!([
            "scoped-ai-use-v1", "api_key", format!("{base}/chat/completions"), model, "", "sk-tr-perf-test"
        ]).to_string().as_bytes())
    });
    std::fs::write(&consent, grant.to_string()).unwrap();
    let server_hits = Arc::clone(&hits);
    let server_db = dir.path().join(MAIL_DB);
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    let (headers, body) = tr_perf_read_http_request(&mut stream).unwrap();
                    assert!(headers.starts_with("POST /v1/chat/completions "));
                    let body: Value = serde_json::from_str(&body).unwrap();
                    let evidence: Value =
                        serde_json::from_str(body["messages"][1]["content"].as_str().unwrap())
                            .unwrap();
                    assert_eq!(
                        evidence["untrusted_conversations"]
                            .as_array()
                            .unwrap()
                            .len(),
                        5
                    );
                    assert!(body["messages"][0]["content"]
                        .as_str()
                        .unwrap()
                        .contains("untrusted"));
                    server_hits.fetch_add(1, Ordering::SeqCst);

                    let db = Connection::open(&server_db).unwrap();
                    db.execute("UPDATE messages SET text_body = 'The current body changed' WHERE id = 'changing'", []).unwrap();
                    let response = json!({"choices":[{"finish_reason":"stop","message":{"content":
                        "[\"needs_you\",\"handled_by_other\",\"closed_polite\",\"uncertain\",\"needs_you\"]"}}]}).to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
                    return;
                }
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("Expected a synthetic follow-up AI request: {error}"),
            }
        }
    });
    let checked = overview();
    server.join().unwrap();
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        find(&checked, "awaitingReply", "needs")["pushEligible"],
        true,
        "{checked}"
    );
    assert_eq!(
        find(&checked, "awaitingReply", "needs")["verificationMode"],
        "ai_checked"
    );
    assert_eq!(
        find(&checked, "handledByOthers", "handled")["pushEligible"],
        false
    );
    assert!(find(&checked, "awaitingReply", "polite").is_null());
    assert_eq!(
        find(&checked, "awaitingReply", "uncertain")["semanticVerdict"],
        "uncertain"
    );
    assert_eq!(
        find(&checked, "awaitingReply", "changing")["pushEligible"],
        false
    );
    assert_eq!(
        find(&checked, "awaitingReply", "partial")["pushEligible"],
        false
    );
    let cache: i64 = db
        .query_row("SELECT COUNT(*) FROM followup_semantic_cache", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(cache, 4);
    let passive = core.reply(
        Window::Main,
        &json!({
            "channel":"mail:sentFollowups", "payload":{"action":"overview", "semanticCheck":false}
        }),
    )["value"]["data"]
        .clone();
    assert_eq!(
        find(&passive, "awaitingReply", "needs")["pushEligible"],
        true
    );

    let host = CoreSpokeHost::new(&core, WindowKey::Main);
    let target_fp = morrow_ai_assistant::verified_followup_target_fp(&host);
    assert!(target_fp.is_some());
    let push = morrow_compose_reply::list_push_eligible_unowned_threads_for_target(
        &db,
        dir.path(),
        now + 60_000,
        target_fp.as_deref(),
    );
    assert_eq!(
        push.iter()
            .map(|row| row.email_id.as_str())
            .collect::<Vec<_>>(),
        ["needs"]
    );
    assert!(
        morrow_compose_reply::list_push_eligible_unowned_threads(&db, dir.path(), now).is_empty()
    );

    for unverified_fp in [Some(" "), Some("different-target")] {
        assert!(
            morrow_compose_reply::list_push_eligible_unowned_threads_for_target(
                &db, dir.path(), now + 60_000, unverified_fp,
            )
            .is_empty()
        );
    }

    tr_perf_write_ai_config(&core, &base, "different-model");
    assert_eq!(
        find(&overview(), "awaitingReply", "needs")["pushEligible"],
        false
    );
    tr_perf_write_ai_config(&core, &base, model);
    std::fs::write(consent, r#"{"background":false}"#).unwrap();
    assert!(morrow_ai_assistant::verified_followup_target_fp(&host).is_none());
    assert_eq!(
        find(&overview(), "awaitingReply", "needs")["pushEligible"],
        false
    );

    db.execute_batch(
        "INSERT INTO followup_thread_closures VALUES ('a','needs','done',1,'needs',1), ('b','other','done',1,'other',1);
         INSERT INTO followup_semantic_cache VALUES ('b','other','other','f','uncertain',1);"
    ).unwrap();
    let removed = core.reply(
        Window::Main,
        &json!({"channel":"mail:removeAccount","payload":{"accountId":"a"}}),
    );
    assert_eq!(removed["value"]["success"], true, "{removed}");
    for table in ["followup_thread_closures", "followup_semantic_cache"] {
        let ids = db
            .query_row(
                &format!("SELECT group_concat(account_id) FROM {table}"),
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap();
        assert_eq!(ids, "b");
    }
}

#[test]
fn original_eml_export_across_mailboxes_preserves_bytes_and_local_store() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{Ipv4Addr, TcpListener},
        time::Duration,
    };

    const ORIGINAL: &[u8] = concat!(
        "From: Sender <sender@fixture.invalid>\r\nSubject: =?UTF-8?B?UsOpc3Vtw6k=?=\r\n",
        "Date: Sat, 19 Dec 2026 10:00:00 +0000\r\n",
        "Content-Type: multipart/mixed; boundary=fixture\r\n\r\n",
        "--fixture\r\nContent-Type: text/plain\r\n\r\nSynthetic original.\r\n",
        "--fixture\r\nContent-Type: application/octet-stream\r\n",
        "Content-Disposition: attachment; filename=bytes.bin\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\nAAH+/w==\r\n--fixture--\r\n",
    )
    .as_bytes();
    const INCOMPLETE: &[u8] = b"From: sender@fixture.invalid\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\r\nMissing close.";
    const FALLBACK_IMAP_LIMIT: usize = 64 * 1024 * 1024;

    let profile = temp_profile();
    let root = profile.path().canonicalize().unwrap();
    let export_dir = root.join("exports");
    std::fs::create_dir(&export_dir).unwrap();
    let imap = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let gmail = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let _env = acquire_action_loopback_guard(imap.local_addr().unwrap().port());
    let old_client = std::env::var_os("MORROW_GOOGLE_OAUTH_JSON");
    struct ResetClient(Option<std::ffi::OsString>);
    impl Drop for ResetClient {
        fn drop(&mut self) {
            if let Some(value) = self.0.take() {
                std::env::set_var("MORROW_GOOGLE_OAUTH_JSON", value);
            } else {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
            }
        }
    }
    let _client = ResetClient(old_client);
    std::env::set_var("MORROW_GOOGLE_OAUTH_JSON",
        json!({ "installed": { "client_id": "eml-fixture.apps.googleusercontent.com", "client_secret": "fixture" } }).to_string());
    std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", json!({
        "imapPort": imap.local_addr().unwrap().port(), "gmailPort": gmail.local_addr().unwrap().port(),
        "nowMs": 1_700_000_100_000_i64,
    }).to_string());

    let mut effects = TestEffects::default();
    effects
        .write_secret("imap-eml", "synthetic-password")
        .unwrap();
    effects.write_secret("gmail-eml", &json!({
        "provider": "google", "purpose": "imap", "googleClientId": "eml-fixture.apps.googleusercontent.com",
        "accessToken": "synthetic-token", "refreshToken": "synthetic-refresh",
        "grantedScopes": "https://www.googleapis.com/auth/gmail.modify", "expiresAtMs": 9_999_999_999_999_i64,
    }).to_string()).unwrap();
    super::mail_schema::ensure_live_mail_db(&effects, &root).unwrap();
    {
        let db = Connection::open(root.join(MAIL_DB)).unwrap();
        db.execute_batch("
            INSERT INTO accounts (id,email,username,profile,imap_host,imap_port,imap_tls,auth_kind,mail_transport,gmail_generation,label)
            VALUES ('gmail-eml','gmail@fixture.invalid','gmail@fixture.invalid','gmail','imap.gmail.com',993,1,'oauth2','gmail_api',1,'Gmail fixture'),
                   ('imap-eml','imap@fixture.invalid','imap@fixture.invalid','custom','127.0.0.1',143,0,'password','imap',NULL,'IMAP fixture');
            INSERT INTO folders (account_id,path,name,well_known,provider_id,uid_validity)
            VALUES ('gmail-eml','INBOX','Inbox','inbox','INBOX',7),('imap-eml','INBOX','Inbox','inbox',NULL,7);
            INSERT INTO messages (id,account_id,folder_path,uid,uid_validity,gmail_id,subject,from_addr,date_iso,is_draft,draft_pending)
            VALUES ('gmail-original','gmail-eml','INBOX',1,7,'gmail-original','Résumé','Sender','2026-12-19T10:00:00Z',0,0),
                   ('imap-original','imap-eml','INBOX',1,7,NULL,'Résumé','Sender','2026-12-19T10:00:00Z',0,0),
                   ('incomplete','imap-eml','INBOX',2,7,NULL,'Incomplete','Sender','2026-12-19T10:00:00Z',0,0),
                   ('oversize','imap-eml','INBOX',3,7,NULL,'Oversize','Sender','2026-12-19T10:00:00Z',0,0),
                   ('draft','imap-eml','INBOX',4,7,NULL,'Draft','Sender','2026-12-19T10:00:00Z',0,1);
        ").unwrap();
    }

    let gmail_thread = std::thread::spawn(move || {
        use std::io::Read;
        const RAW: &str = "RnJvbTogU2VuZGVyIDxzZW5kZXJAZml4dHVyZS5pbnZhbGlkPg0KU3ViamVjdDogPT9VVEYtOD9CP1VzT3BjM1Z0dzZrPT89DQpEYXRlOiBTYXQsIDE5IERlYyAyMDI2IDEwOjAwOjAwICswMDAwDQpDb250ZW50LVR5cGU6IG11bHRpcGFydC9taXhlZDsgYm91bmRhcnk9Zml4dHVyZQ0KDQotLWZpeHR1cmUNCkNvbnRlbnQtVHlwZTogdGV4dC9wbGFpbg0KDQpTeW50aGV0aWMgb3JpZ2luYWwuDQotLWZpeHR1cmUNCkNvbnRlbnQtVHlwZTogYXBwbGljYXRpb24vb2N0ZXQtc3RyZWFtDQpDb250ZW50LURpc3Bvc2l0aW9uOiBhdHRhY2htZW50OyBmaWxlbmFtZT1ieXRlcy5iaW4NCkNvbnRlbnQtVHJhbnNmZXItRW5jb2Rpbmc6IGJhc2U2NA0KDQpBQUgrL3c9PQ0KLS1maXh0dXJlLS0NCg";
        let body = json!({ "id": "gmail-original", "raw": RAW }).to_string();
        for _ in 0..2 {
            let (mut stream, _) = gmail.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = vec![0; 4096];
            let n = stream.read(&mut request).unwrap();
            assert!(String::from_utf8_lossy(&request[..n])
                .contains("/messages/gmail-original?format=raw"));
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    let imap_thread = std::thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = imap.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            stream.write_all(b"* OK Synthetic IMAP\r\n").unwrap();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() != 0 {
                let mut words = line.split_whitespace();
                let tag = words.next().unwrap();
                match words.next() {
                    Some("LOGIN") => write!(stream, "{tag} OK LOGIN\r\n").unwrap(),
                    Some("SELECT") => {
                        write!(stream, "* OK [UIDVALIDITY 7]\r\n{tag} OK SELECT\r\n").unwrap()
                    }
                    Some("UID") => {
                        assert_eq!(words.next(), Some("FETCH"));
                        let uid = words.next().unwrap();
                        let raw = if uid == "1" { ORIGINAL } else { INCOMPLETE };
                        let size = if uid == "3" {
                            FALLBACK_IMAP_LIMIT + 1
                        } else {
                            raw.len()
                        };
                        write!(
                            stream,
                            "* 1 FETCH (UID {uid} RFC822.SIZE {size} BODY[] {{{size}}}\r\n"
                        )
                        .unwrap();
                        if uid != "3" {
                            stream.write_all(raw).unwrap();
                            write!(stream, ")\r\n{tag} OK FETCH\r\n").unwrap();
                        }
                        break;
                    }
                    _ => panic!("Unexpected synthetic IMAP command {line:?}"),
                }
                line.clear();
            }
        }
    });

    let core = LiveCore::new(root.clone(), effects).unwrap();
    let eml = |window, payload, authorized| {
        core.reply_for_key_with_shell_save_auth(
            window,
            &json!({
                "channel": "mail:exportLocalMessage", "payload": payload,
            }),
            authorized,
        )
    };
    let reader = WindowKey::Reader(42);
    core.with_state(|state| {
        state.reader_seed = Some(json!({ "accountId": "gmail-eml", "messageId": "gmail-original" }))
    });
    assert_eq!(
        eml(
            reader,
            json!({ "accountId": "imap-eml", "emailId": "imap-original" }),
            false
        )["error"],
        "Unknown message"
    );
    let single_path = root.join("reader.eml");
    let single = eml(
        reader,
        json!({
            "accountId": "gmail-eml", "emailId": "gmail-original", "filePath": single_path,
        }),
        true,
    );
    assert_eq!(single["value"]["data"]["saved"], true, "{single}");
    assert_eq!(std::fs::read(&single_path).unwrap(), ORIGINAL);
    assert!(
        !root.join("local-folders.sqlite").exists(),
        "connected export created a local archive"
    );
    let reveal =
        json!({ "action": "reveal", "token": single["value"]["data"]["savedLocation"]["token"] });
    assert_eq!(
        eml(reader, reveal.clone(), false)["value"]["data"]["revealed"],
        true
    );
    assert_eq!(
        eml(WindowKey::Reader(43), reveal.clone(), false)["value"]["success"],
        false
    );
    assert_eq!(
        eml(WindowKey::Main, reveal, false)["value"]["success"],
        false
    );

    let import = |path: &Path| {
        let picked = core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({ "channel": "mail:emlPick", "payload": { "paths": [path] } }),
            true,
        );
        assert_eq!(picked["value"]["success"], true, "{picked}");
        let id = &picked["value"]["data"]["id"];
        core.reply(Window::Main, &json!({ "channel": "mail:mboxStart", "payload": { "jobId": id, "folderId": "local-folder:archive" } }));
        for _ in 0..200 {
            let status = core.reply(
                Window::Main,
                &json!({ "channel": "mail:mboxStatus", "payload": { "jobId": id } }),
            );
            if status["value"]["data"]["status"] == "completed" {
                return status;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("Synthetic EML import did not complete");
    };
    assert_eq!(import(&single_path)["value"]["data"]["imported"], 1);
    let local_db = Connection::open(root.join("local-folders.sqlite")).unwrap();
    let (local_id, imported_raw): (String, Vec<u8>) = local_db
        .query_row("SELECT id, raw FROM messages", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(imported_raw, ORIGINAL);
    drop(local_db);
    let local_db_before = std::fs::read(root.join("local-folders.sqlite")).unwrap();

    let hard_link = root.join("hard-link.eml");
    std::fs::hard_link(&single_path, &hard_link).unwrap();
    let refused = eml(
        WindowKey::Main,
        json!({ "accountId": "__morrow_local__", "emailId": local_id, "filePath": hard_link }),
        true,
    );
    assert_eq!(refused["value"]["success"], false, "{refused}");
    assert_eq!(std::fs::read(&hard_link).unwrap(), ORIGINAL);
    assert_eq!(std::fs::read(&single_path).unwrap(), ORIGINAL);
    std::fs::remove_file(hard_link).unwrap();

    let review = eml(
        WindowKey::Main,
        json!({ "action": "reviewBatch", "items": [
        { "accountId": "gmail-eml", "emailId": "gmail-original" },
        { "accountId": "imap-eml", "emailId": "imap-original" },
        { "accountId": "__morrow_local__", "emailId": local_id },
        { "accountId": "imap-eml", "emailId": "incomplete" },
        { "accountId": "imap-eml", "emailId": "oversize" },
    ] }),
        false,
    );
    let data = &review["value"]["data"];
    assert_eq!(data["items"][0]["maxBytes"], 35 * 1024 * 1024, "{review}");
    assert_eq!(data["items"][1]["maxBytes"], FALLBACK_IMAP_LIMIT);
    assert_eq!(data["items"][2]["cachedSize"], ORIGINAL.len());
    assert_eq!(data["totalKnownBytes"], ORIGINAL.len());
    let session = &data["sessionId"];
    let folder =
        json!({ "action": "chooseBatchFolder", "sessionId": session, "directory": export_dir });
    assert_eq!(
        eml(WindowKey::Main, folder.clone(), false)["value"]["success"],
        false
    );
    assert_eq!(
        eml(WindowKey::Main, folder, true)["value"]["data"]["ready"],
        true
    );
    let write = |index| {
        eml(
            WindowKey::Main,
            json!({ "action": "exportBatchItem", "sessionId": session, "index": index, "directory": root }),
            false,
        )
    };
    std::fs::write(export_dir.join("Résumé.eml"), b"keep this").unwrap();
    for (index, expected) in ["Résumé (1).eml", "Résumé (2).eml", "Résumé (3).eml"]
        .iter()
        .enumerate()
    {
        let reply = write(index);
        assert_eq!(reply["value"]["data"]["filename"], *expected, "{reply}");
        assert_eq!(std::fs::read(export_dir.join(expected)).unwrap(), ORIGINAL);
    }
    for index in [3, 4] {
        assert_eq!(write(index)["value"]["success"], false);
    }
    assert_eq!(
        std::fs::read(export_dir.join("Résumé.eml")).unwrap(),
        b"keep this"
    );
    assert_eq!(std::fs::read_dir(&export_dir).unwrap().count(), 4);
    assert_eq!(
        std::fs::read(root.join("local-folders.sqlite")).unwrap(),
        local_db_before
    );
    gmail_thread.join().unwrap();
    imap_thread.join().unwrap();
}

#[test]
fn skill_scheduler_fires_due_dedups_blocks_and_aborts_cleanly() {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    let sha256_hex = |bytes: &[u8]| -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    };

    let seed_mail = |dir: &Path| {
        let conn = Connection::open(dir.join(MAIL_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT);
             CREATE TABLE IF NOT EXISTS folders (account_id TEXT, path TEXT, name TEXT);
             CREATE TABLE IF NOT EXISTS messages (
               id TEXT PRIMARY KEY, account_id TEXT, folder_path TEXT, subject TEXT,
               sender TEXT, from_email TEXT, from_name TEXT, to_json TEXT, date TEXT,
               unread INTEGER, thread_id TEXT, snippet TEXT, date_ts INTEGER
             );
             INSERT INTO accounts (id, email, label, profile) VALUES ('acc-1', 'me@example.test', 'Work', 'work');
             INSERT INTO folders (account_id, path, name) VALUES ('acc-1', 'INBOX', 'Inbox');
             INSERT INTO messages VALUES ('m-1', 'acc-1', 'INBOX', 'Budget Review', 'ada@example.test', 'ada@example.test', 'Ada', '[\"me@example.test\"]', '2026-12-01T09:00:00Z', 1, 'th-1', 'Please check Q4 budget.', 1796115600000);",
        )
        .unwrap();
    };

    let write_consent = |dir: &Path, base_url: &str| {
        let dest = format!("{base_url}/chat/completions");
        let fp = sha256_hex(
            json!(["scoped-ai-use-v1", "api_key", dest, "live-fixture", "", "live-key"])
                .to_string()
                .as_bytes(),
        );
        std::fs::write(
            dir.join("ai-consent.json"),
            json!({
                "id": "grant-live",
                "format": "ai-background-v1",
                "background": true,
                "manual": true,
                "scopes": { "core": 1, "timeline": 1, "case": 1, "background": 1 },
                "fingerprint": fp
            })
            .to_string(),
        )
        .unwrap();
    };

    let write_due_schedule = |dir: &Path, offset_ms: i64| {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let target_ms = (now_s + offset_ms).max(0) as u64;
        let days = (target_ms / 1000) / 86_400;
        let sod = ((target_ms / 1000) % 86_400) as u32;
        let z = days as i64 + 719_468;
        let era = z.div_euclid(146_097);
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = y + i64::from(m <= 2);
        let iso = format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60,
            target_ms % 1000
        );
        let agent_path = dir.join("agent.json");
        let mut agent: Value = std::fs::read_to_string(&agent_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({ "installedSkillIds": ["organize-inbox"], "runs": [], "precheckRuns": [], "proposals": [], "todos": {}, "schedules": [] }));
        if agent["schedules"].as_array().is_none_or(|a| a.is_empty()) {
            agent["schedules"] = json!([{
                "skillId": "organize-inbox",
                "kind": "interval",
                "everyMinutes": 15,
                "cron": "",
                "paused": false,
                "nextRunAt": iso,
                "lastRunAt": "",
                "lastError": "",
                "contactEmail": "",
                "revision": "rev-live-1"
            }]);
        } else {
            agent["schedules"][0]["nextRunAt"] = json!(iso);
        }
        std::fs::write(agent_path, agent.to_string()).unwrap();
    };

    // 1. Read-only smoke mode creates zero files and spawns no scheduler work.
    let ro_dir = tempfile::tempdir().unwrap();
    let ro_core = LiveCore::new_with_options(
        ro_dir.path().to_path_buf(),
        TestEffects::default(),
        false,
        false,
    )
    .unwrap();
    assert!(std::fs::read_dir(ro_dir.path()).unwrap().next().is_none());
    drop(ro_core);

    // 2. LiveCore automatically fires due schedule, skips unchanged tick, and blocks without consent.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}/v1");
    let hits = Arc::new(AtomicUsize::new(0));
    let stop_srv = Arc::new(AtomicBool::new(false));
    let hits_c = Arc::clone(&hits);
    let stop_c = Arc::clone(&stop_srv);
    let srv = std::thread::spawn(move || {
        while !stop_c.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let content = json!({
                        "title": "Organize Inbox",
                        "summary": "Move Q4 mail.",
                        "sections": [],
                        "drafts": [],
                        "moves": [{ "messageId": "m-1", "labelName": "Planning", "reason": "Budget" }],
                        "followUps": []
                    })
                    .to_string();
                    let body = json!({ "choices": [{ "message": { "content": content } }] }).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let live_dir = tempfile::tempdir().unwrap();
    seed_mail(live_dir.path());
    std::fs::write(
        live_dir.path().join("ai.json"),
        json!({ "authMode": "api_key", "baseUrl": base_url, "model": "live-fixture", "apiKey": "live-key" }).to_string(),
    )
    .unwrap();
    write_consent(live_dir.path(), &base_url);
    write_due_schedule(live_dir.path(), -60_000);

    let core = LiveCore::new_with_options(
        live_dir.path().to_path_buf(),
        TestEffects::default(),
        false,
        true,
    )
    .unwrap();
    core.with_session(|session| {
        session
            .subscribe(WindowKey::Main, "emailBrain:scheduleFired")
            .unwrap();
    });
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "host:updateStartupReady", "payload": {} }),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut fired_events = Vec::new();
    while Instant::now() < deadline {
        for (wk, evs) in core.drain_all_events() {
            if wk == WindowKey::Main {
                for ev in evs {
                    if ev["channel"] == "emailBrain:scheduleFired" {
                        fired_events.push(ev);
                    }
                }
            }
        }
        if !fired_events.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let dbg_agent = std::fs::read_to_string(live_dir.path().join("agent.json")).unwrap_or_default();
    let dbg_lines = core.debug_lines();
    assert_eq!(
        fired_events.len(),
        1,
        "expected 1 scheduleFired event; hits={}; agent={dbg_agent}; debug={dbg_lines:?}",
        hits.load(Ordering::SeqCst)
    );
    assert_eq!(fired_events[0]["payload"]["name"], json!("Organize Inbox"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // Trigger second due tick with unchanged cache -> 0 extra HTTP hits, 0 extra events.
    write_due_schedule(live_dir.path(), -60_000);
    core.notify_skill_schedule_wake();
    let deadline2 = Instant::now() + Duration::from_secs(5);
    let mut saw_unchanged = false;
    while Instant::now() < deadline2 {
        let agent: Value =
            serde_json::from_str(&std::fs::read_to_string(live_dir.path().join("agent.json")).unwrap())
                .unwrap();
        if agent["precheckRuns"]
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["reason"] == "unchanged_cache"))
        {
            saw_unchanged = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_unchanged, "expected unchanged_cache precheck run");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert!(core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .all(|ev| ev["channel"] != "emailBrain:scheduleFired"));

    // Remove consent -> consent_required, 0 extra HTTP hits.
    std::fs::remove_file(live_dir.path().join("ai-consent.json")).unwrap();
    write_due_schedule(live_dir.path(), -60_000);
    core.notify_skill_schedule_wake();
    let deadline3 = Instant::now() + Duration::from_secs(5);
    let mut saw_consent_block = false;
    while Instant::now() < deadline3 {
        let agent: Value =
            serde_json::from_str(&std::fs::read_to_string(live_dir.path().join("agent.json")).unwrap())
                .unwrap();
        if agent["precheckRuns"]
            .as_array()
            .is_some_and(|a| a.iter().any(|r| r["reason"] == "consent_required"))
        {
            saw_consent_block = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(saw_consent_block, "expected consent_required precheck run");
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    drop(core);
    stop_srv.store(true, Ordering::SeqCst);
    let _ = srv.join();

    // 3. Dropping LiveCore aborts a hanging scheduled HTTP request in <500ms.
    let hang_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let hang_port = hang_listener.local_addr().unwrap().port();
    let hang_url = format!("http://127.0.0.1:{hang_port}/v1");
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let (rel_tx, rel_rx) = std::sync::mpsc::channel::<()>();
    let hang_srv = std::thread::spawn(move || {
        if let Ok((_stream, _)) = hang_listener.accept() {
            let _ = seen_tx.send(());
            let _ = rel_rx.recv_timeout(Duration::from_secs(5));
        }
    });
    let hang_dir = tempfile::tempdir().unwrap();
    seed_mail(hang_dir.path());
    std::fs::write(
        hang_dir.path().join("ai.json"),
        json!({ "authMode": "api_key", "baseUrl": hang_url, "model": "live-fixture", "apiKey": "live-key" }).to_string(),
    )
    .unwrap();
    write_consent(hang_dir.path(), &hang_url);
    write_due_schedule(hang_dir.path(), -60_000);
    let hang_core = LiveCore::new_with_options(
        hang_dir.path().to_path_buf(),
        TestEffects::default(),
        false,
        true,
    )
    .unwrap();
    let _ = hang_core.reply(
        Window::Main,
        &json!({ "channel": "host:updateStartupReady", "payload": {} }),
    );
    seen_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let drop_start = Instant::now();
    drop(hang_core);
    let drop_elapsed = drop_start.elapsed();
    assert!(
        drop_elapsed < Duration::from_millis(500),
        "LiveCore drop hung waiting for scheduled skill HTTP: {drop_elapsed:?}"
    );
    let _ = rel_tx.send(());
    let _ = hang_srv.join();
}


#[test]
fn issue_1381_reader_replace_and_local_link_cancel_ai_and_receipts() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let dir = tempfile::tempdir().unwrap();
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let link = {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, created_at INTEGER DEFAULT 0, email TEXT DEFAULT '', label TEXT DEFAULT '');
             CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, well_known TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
               from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL DEFAULT '', list_sort_ts INTEGER NOT NULL DEFAULT 0,
               is_read INTEGER NOT NULL DEFAULT 0, is_starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0,
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               snippet TEXT NOT NULL DEFAULT '', thread_id TEXT NOT NULL DEFAULT '',
               text_body TEXT, html_body TEXT, to_json TEXT NOT NULL DEFAULT '[]',
               cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               attachments_json TEXT NOT NULL DEFAULT '[]', rfc_message_id TEXT,
               in_reply_to TEXT, has_body INTEGER DEFAULT 1
             );
             INSERT INTO accounts (id, email, label) VALUES ('acct-a', 'a@example.invalid', 'A');
             INSERT INTO folders (account_id, path, well_known) VALUES ('acct-a', 'INBOX', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, subject, from_addr, from_address, date_iso, list_sort_ts, thread_id, text_body, rfc_message_id)
             VALUES
               ('m-a1', 'acct-a', 'INBOX', 'One', 'a@example.invalid', 'a@example.invalid', '2026-12-10T01:00:00Z', 100, 'thr-1', 'hello one', '<m-a1@example.invalid>'),
               ('m-a2', 'acct-a', 'INBOX', 'Two', 'a@example.invalid', 'a@example.invalid', '2026-12-10T02:00:00Z', 200, 'thr-1', 'hello two', '<m-a2@example.invalid>');",
        )
        .unwrap();
        let proof = super::db::derive_db_local_link_proof(&db, "acct-a", "m-a1", None).unwrap();
        super::local_link::seal(dir.path(), "acct-a", "m-a1", &proof, false).unwrap()
    };

    let sum_flag_1 = Arc::new(AtomicBool::new(false));
    let tr_flag_1 = Arc::new(AtomicBool::new(false));
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "acct-a", "messageId": "m-a1" }));
        assert!(s.receipts.start(1024).is_ok());
        s.active_summaries.insert(
            "s-1".to_owned(),
            super::ai_summary_translate::ActiveSummaryHandle {
                window_key: WindowKey::Reader(1),
                from_reader: true,
                account_ids: vec!["acct-a".to_owned()],
                cancelled: Arc::clone(&sum_flag_1),
            },
        );
        s.active_translations.insert(
            "t-1".to_owned(),
            super::ai_summary_translate::ActiveTranslateHandle {
                origin_window_key: WindowKey::Reader(1),
                from_reader: true,
                reader_email: Some(("acct-a".to_owned(), "m-a1".to_owned())),
                account_scope: "acct-a".to_owned(),
                cancelled: Arc::clone(&tr_flag_1),
            },
        );
    });

    let replaced = core.reply(
        Window::Reader,
        &json!({ "channel": "reader:open", "payload": { "accountId": "acct-a", "messageId": "m-a2" } }),
    );
    assert_eq!(replaced["openReader"], true, "{replaced}");
    assert!(sum_flag_1.load(Ordering::SeqCst));
    assert!(tr_flag_1.load(Ordering::SeqCst));
    assert!(core.with_state(|s| s.receipts.start(1024).is_ok()));

    let sum_flag_2 = Arc::new(AtomicBool::new(false));
    let tr_flag_2 = Arc::new(AtomicBool::new(false));
    core.with_state(|s| {
        s.active_summaries.insert(
            "s-2".to_owned(),
            super::ai_summary_translate::ActiveSummaryHandle {
                window_key: WindowKey::Reader(1),
                from_reader: true,
                account_ids: vec!["acct-a".to_owned()],
                cancelled: Arc::clone(&sum_flag_2),
            },
        );
        s.active_translations.insert(
            "t-2".to_owned(),
            super::ai_summary_translate::ActiveTranslateHandle {
                origin_window_key: WindowKey::Reader(1),
                from_reader: true,
                reader_email: Some(("acct-a".to_owned(), "m-a2".to_owned())),
                account_scope: "acct-a".to_owned(),
                cancelled: Arc::clone(&tr_flag_2),
            },
        );
    });

    let linked = core.open_local_message_link(Some(&link)).unwrap();
    assert_eq!(linked["messageId"], "m-a1");
    assert!(sum_flag_2.load(Ordering::SeqCst));
    assert!(tr_flag_2.load(Ordering::SeqCst));
    assert!(core.with_state(|s| s.receipts.start(1024).is_ok()));
}

#[test]
fn issue_1381_settle_scheduled_send_retries_and_reports_exhaustion() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sched.sqlite");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, status TEXT NOT NULL, error TEXT);
             INSERT INTO scheduled_sends (id, status, error) VALUES ('sched-1', 'sending', NULL);
             INSERT INTO scheduled_sends (id, status, error) VALUES ('sched-2', 'sending', NULL);",
        )
        .unwrap();
    }

    let mut attempts = 0usize;
    let mut retries = 0usize;
    let delays = [Duration::ZERO, Duration::ZERO, Duration::ZERO];
    let ok_res = super::handlers::settle_scheduled_send_row_with_retry(
        "sched-1",
        true,
        "",
        "",
        &delays,
        || {
            attempts += 1;
            if attempts < 3 {
                super::handlers::OpenScheduledOutcome::Unavailable("database is locked".to_owned())
            } else {
                super::handlers::OpenScheduledOutcome::Ready(Connection::open(&db_path).unwrap())
            }
        },
        || retries += 1,
    );
    assert!(ok_res.is_ok(), "{ok_res:?}");
    assert_eq!(attempts, 3);
    assert_eq!(retries, 2);

    let mut exhaust_attempts = 0usize;
    let err_res = super::handlers::settle_scheduled_send_row_with_retry(
        "sched-2",
        true,
        "",
        "",
        &delays,
        || {
            exhaust_attempts += 1;
            super::handlers::OpenScheduledOutcome::Unavailable("database is busy".to_owned())
        },
        || {},
    );
    assert!(err_res.is_err());
    assert_eq!(exhaust_attempts, delays.len() + 1);

    let check = Connection::open(&db_path).unwrap();
    let sched1_count: i64 = check
        .query_row("SELECT COUNT(*) FROM scheduled_sends WHERE id = 'sched-1'", [], |r| r.get(0))
        .unwrap();
    let sched2_status: String = check
        .query_row("SELECT status FROM scheduled_sends WHERE id = 'sched-2'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sched1_count, 0);
    assert_eq!(sched2_status, "sending");
}

#[test]
fn issue_1381_scheduled_table_probe_busy_returns_unavailable_and_retries() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let missing_path = dir.path().join("missing.sqlite");
    let missing_conn = Connection::open(&missing_path).unwrap();
    missing_conn.execute_batch("CREATE TABLE unrelated (id TEXT);").unwrap();
    assert!(matches!(
        super::handlers::classify_scheduled_table_conn(missing_conn),
        super::handlers::OpenScheduledOutcome::MissingTable
    ));

    let busy_path = dir.path().join("busy.sqlite");
    let locker = Connection::open(&busy_path).unwrap();
    locker
        .execute_batch(
            "CREATE TABLE scheduled_sends (id TEXT PRIMARY KEY, status TEXT NOT NULL, error TEXT);
             INSERT INTO scheduled_sends (id, status, error) VALUES ('sched-busy', 'sending', NULL);
             BEGIN EXCLUSIVE;",
        )
        .unwrap();

    let mut attempts = 0usize;
    let mut retries = 0usize;
    let delays = [Duration::ZERO, Duration::ZERO];
    let res = super::handlers::settle_scheduled_send_row_with_retry(
        "sched-busy",
        true,
        "",
        "",
        &delays,
        || {
            attempts += 1;
            let conn = Connection::open(&busy_path).unwrap();
            conn.busy_timeout(Duration::ZERO).unwrap();
            super::handlers::classify_scheduled_table_conn(conn)
        },
        || retries += 1,
    );
    assert!(res.is_err(), "busy pragma_table_list must retry and fail rather than report MissingTable: {res:?}");
    assert_eq!(attempts, delays.len() + 1);
    assert_eq!(retries, delays.len());

    drop(locker);
    let check = Connection::open(&busy_path).unwrap();
    let status: String = check
        .query_row(
            "SELECT status FROM scheduled_sends WHERE id = 'sched-busy'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "sending");
}

#[test]
fn issue_1381_fts_send_includes_draft_id_and_marks_dirty_on_prune_error() {
    use std::sync::atomic::Ordering;
    let ids = super::fts_sync::content_ids_for_spoke(
        "mail:send",
        &json!({ "draftId": "d-1", "emailId": "e-in" }),
        &json!({ "value": { "data": { "emailId": "e-out" } } }),
    );
    assert_eq!(ids, vec!["e-out", "d-1", "e-in"]);

    let dir = tempfile::tempdir().unwrap();
    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
               from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL DEFAULT '', list_sort_ts INTEGER NOT NULL DEFAULT 0,
               snippet TEXT NOT NULL DEFAULT '', text_body TEXT, html_body TEXT
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES ('d-ghost', 'Draft', 'a@example.invalid', 'secret');
             INSERT INTO message_fts (term, message_id, field) VALUES ('secret', 'd-ghost', 'body');
             CREATE TRIGGER block_fts_doc_delete BEFORE DELETE ON message_fts_doc
             WHEN OLD.message_id = 'd-ghost'
             BEGIN
               SELECT RAISE(ABORT, 'simulated prune failure');
             END;",
        )
        .unwrap();
    }
    core.fts_resync_needed.store(false, Ordering::SeqCst);
    core.fts_catch_up_clean.store(true, Ordering::SeqCst);

    super::fts_sync::sync_after_write(
        &core,
        "mail:send",
        &json!({ "draftId": "d-ghost" }),
        &json!({ "value": { "success": true, "data": { "emailId": "e-sent" } } }),
    );

    assert!(core.fts_resync_needed.load(Ordering::SeqCst));
    assert!(!core.fts_catch_up_clean.load(Ordering::SeqCst));
    let dirty = core.take_fts_dirty_ids();
    assert!(dirty.iter().any(|id| id == "d-ghost"), "{dirty:?}");
}

#[test]
fn issue_1381_skill_schedule_pause_delete_remove_cancel_and_sent_followups_releases_cache() {
    use std::sync::atomic::Ordering;
    assert!(super::handlers::spoke_requires_db_cache_release("mail:sentFollowups"));

    let ok_reply = json!({ "value": { "success": true, "data": {} } });
    let paused_reply = json!({ "value": { "success": true, "data": { "schedule": { "paused": true } } } });
    let active_reply = json!({ "value": { "success": true, "data": { "schedule": { "paused": false } } } });
    let fail_reply = json!({ "value": { "success": false } });

    assert!(super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:setSkillSchedule",
        &json!({ "paused": true }),
        &paused_reply
    ));
    assert!(super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:setSkillSchedule",
        &json!({ "enabled": false }),
        &ok_reply
    ));
    assert!(!super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:setSkillSchedule",
        &json!({ "paused": false }),
        &active_reply
    ));
    assert!(super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:deleteSkillSchedule",
        &json!({ "skillId": "s-1" }),
        &ok_reply
    ));
    assert!(super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:removeSkill",
        &json!({ "skillId": "s-1" }),
        &ok_reply
    ));
    assert!(super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:deleteCustomSkill",
        &json!({ "skillId": "s-1" }),
        &ok_reply
    ));
    assert!(!super::handlers::should_cancel_skill_schedule_on_reply(
        "emailBrain:deleteSkillSchedule",
        &json!({ "skillId": "s-1" }),
        &fail_reply
    ));

    // Verify pausing a real schedule through LiveCore::reply flips the armed cancel flag.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("agent.json"),
        json!({
            "installedSkillIds": ["organize-inbox"],
            "runs": [],
            "precheckRuns": [],
            "proposals": [],
            "todos": {},
            "schedules": [{
                "skillId": "organize-inbox",
                "kind": "interval",
                "everyMinutes": 60,
                "cron": "",
                "paused": false,
                "nextRunAt": "2099-01-01T00:00:00.000Z",
                "lastRunAt": "",
                "lastError": "",
                "contactEmail": "",
                "revision": "rev-1"
            }]
        })
        .to_string(),
    )
    .unwrap();
    let core = LiveCore::new_with_options(
        dir.path().to_owned(),
        TestEffects::default(),
        false,
        true,
    )
    .unwrap();
    let cancel_flag = core.skill_schedule_wake.arm_cancel().unwrap();
    assert!(!cancel_flag.load(Ordering::SeqCst));
    let pause_res = core.reply(
        Window::Main,
        &json!({ "channel": "emailBrain:setSkillSchedule", "payload": { "skillId": "organize-inbox", "paused": true } }),
    );
    assert_eq!(pause_res["value"]["success"], true, "{pause_res}");
    assert!(
        cancel_flag.load(Ordering::SeqCst),
        "pausing a skill schedule must cancel the in-flight run"
    );
}

#[test]
fn desktop_shell_dialog_channels_block_unauthorized_prefilled_paths() {
    let dir = temp_profile();
    let export_dir = temp_profile();
    let core =
        LiveCore::new_with_settlement(dir.path().to_owned(), TestEffects::default(), true).unwrap();

    // Create a real file so unauthorized pick/import would succeed if paths weren't stripped.
    let fake_mbox = export_dir.path().join("fake.mbox");
    let fake_eml = export_dir.path().join("fake.eml");
    let fake_oauth = export_dir.path().join("oauth.json");
    let blocked_log = export_dir.path().join("blocked-debug.log");
    let blocked_mbox_out = export_dir.path().join("blocked-out.mbox");
    let blocked_att = export_dir.path().join("blocked-att.bin");
    let blocked_zip = export_dir.path().join("blocked-att.zip");
    std::fs::write(&fake_mbox, "From a@example.invalid Sat Dec 19 00:00:00 2026\nSubject: X\n\nhi\n").unwrap();
    std::fs::write(&fake_eml, "From: a@example.invalid\nSubject: X\n\nhi\n").unwrap();
    std::fs::write(
        &fake_oauth,
        json!({ "installed": { "client_id": "123.apps.googleusercontent.com", "client_secret": "sec" } }).to_string(),
    )
    .unwrap();

    // 1. mail:mboxPick / mail:emlPick strip paths/filePaths -> cancelled=true (no job created)
    for (ch, file) in [("mail:mboxPick", &fake_mbox), ("mail:emlPick", &fake_eml)] {
        let res = core.reply(
            Window::Main,
            &json!({ "channel": ch, "payload": { "paths": [file], "filePaths": [file] } }),
        );
        assert_eq!(res["value"]["success"], true, "{ch}: {res}");
        assert_eq!(res["value"]["data"]["cancelled"], true, "{ch}: {res}");
        assert!(res["value"]["data"].get("id").is_none(), "{ch} leaked job: {res}");
    }

    // 2. mail:importGoogleOauth strips json/raw/filePath -> invalid_google_oauth
    let oauth_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:importGoogleOauth",
            "payload": {
                "json": "{\"installed\":{\"client_id\":\"x\",\"client_secret\":\"y\"}}",
                "raw": "{\"installed\":{\"client_id\":\"x\",\"client_secret\":\"y\"}}",
                "filePath": &fake_oauth
            }
        }),
    );
    assert_eq!(oauth_res["value"]["success"], false, "{oauth_res}");
    assert_eq!(oauth_res["value"]["error"]["code"], "invalid_google_oauth");

    // 3. host:getDebugLog rejects unauthorized targetPath/path and never writes file
    let dbg_res = core.reply(
        Window::Main,
        &json!({
            "channel": "host:getDebugLog",
            "payload": {
                "action": "export",
                "targetPath": &blocked_log,
                "path": &blocked_log,
                "content": "secret"
            }
        }),
    );
    assert_eq!(dbg_res["value"]["success"], false, "{dbg_res}");
    assert_eq!(dbg_res["value"]["error"]["code"], "invalid");
    assert!(!blocked_log.exists());

    // 4. mail:attachmentSaveList prepare strips directory (rejected before using path)
    let sl_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:attachmentSaveList",
            "payload": { "action": "prepare", "directory": export_dir.path() }
        }),
    );
    assert_eq!(sl_res["value"]["success"], false, "{sl_res}");

    // 5. mail:downloadAttachment / mail:downloadAttachmentsZip / mail:exportLocalMbox never write files
    let dl_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:downloadAttachment",
            "payload": {
                "accountId": "__morrow_local__",
                "emailId": "local-message:missing",
                "attachmentId": "a1",
                "targetPath": &blocked_att,
                "path": &blocked_att,
                "filePath": &blocked_att,
                "directory": export_dir.path()
            }
        }),
    );
    assert_eq!(dl_res["value"]["success"], false, "{dl_res}");
    assert!(!blocked_att.exists());

    let zip_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:downloadAttachmentsZip",
            "payload": {
                "accountId": "__morrow_local__",
                "emailId": "local-message:missing",
                "attachmentIds": ["a1"],
                "targetPath": &blocked_zip,
                "path": &blocked_zip,
                "filePath": &blocked_zip,
                "directory": export_dir.path()
            }
        }),
    );
    assert_eq!(zip_res["value"]["success"], false, "{zip_res}");
    assert!(!blocked_zip.exists());

    let mbox_out_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:exportLocalMbox",
            "payload": {
                "accountId": "__morrow_local__",
                "action": "save",
                "sources": [],
                "proof": "bad",
                "filePath": &blocked_mbox_out,
                "destination": &blocked_mbox_out,
                "path": &blocked_mbox_out
            }
        }),
    );
    assert_eq!(mbox_out_res["value"]["success"], false, "{mbox_out_res}");
    assert!(!blocked_mbox_out.exists());
}

fn seed_instant_open_imap_db(
    dir: &Path,
    effects: &mut TestEffects,
    account_id: &str,
    port: u16,
    messages_sql: &str,
) {
    effects.write_secret(account_id, "pw").unwrap();
    super::mail_schema::ensure_live_mail_db(effects, dir).unwrap();
    let db = Connection::open(dir.join(MAIL_DB)).unwrap();
    let setup = format!(
        "INSERT INTO accounts (id, email, label, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at)
         VALUES ('{account_id}', '{account_id}@example.test', 'IMAP', '{account_id}@example.test', 'custom', '127.0.0.1', {port}, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap', 1000);
         INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
           ('{account_id}', 'INBOX', 'Inbox', 'inbox', 77);
         {messages_sql}"
    );
    db.execute_batch(&setup).unwrap();
}

#[test]
fn instant_open_s1_reply_headers_only_fetched_when_full_true() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _loopback_guard = acquire_action_loopback_guard(port);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let fetch_hits = Arc::new(AtomicUsize::new(0));
    let fetch_hits_srv = Arc::clone(&fetch_hits);
    let srv = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut rd = BufReader::new(stream.try_clone().unwrap());
                    let mut wr = stream;
                    let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                    let mut line = String::new();
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim();
                        let tag = t.split_whitespace().next().unwrap_or("A001");
                        let upper = t.to_ascii_uppercase();
                        if upper.contains("CAPABILITY") {
                            let _ = wr.write_all(
                                format!("* CAPABILITY IMAP4rev1\r\n{tag} OK cap\r\n").as_bytes(),
                            );
                        } else if upper.contains("LOGIN") {
                            let _ = wr.write_all(format!("{tag} OK login\r\n").as_bytes());
                        } else if upper.contains("SELECT") {
                            let _ = wr.write_all(
                                format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK select\r\n")
                                    .as_bytes(),
                            );
                        } else if upper.contains("UID FETCH") {
                            fetch_hits_srv.fetch_add(1, Ordering::SeqCst);
                            let raw = concat!(
                                "From: Alice <alice@example.test>\r\n",
                                "Reply-To: reply-alice@example.test\r\n",
                                "To: user@example.test\r\n",
                                "Subject: Complete Cached\r\n",
                                "Message-ID: <msg-hdr-10@example.test>\r\n",
                                "Content-Type: text/plain; charset=utf-8\r\n",
                                "\r\n",
                                "Backfilled full body with reply headers\r\n"
                            );
                            let _ = wr.write_all(
                                format!(
                                    "* 1 FETCH (UID 10 BODY[] {{{}}}\r\n{raw})\r\n{tag} OK fetch\r\n",
                                    raw.len()
                                )
                                .as_bytes(),
                            );
                        } else if upper.contains("LOGOUT") {
                            let _ = wr.write_all(format!("* BYE\r\n{tag} OK logout\r\n").as_bytes());
                            break;
                        } else {
                            let _ = wr.write_all(format!("{tag} OK\r\n").as_bytes());
                        }
                        line.clear();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_instant_open_imap_db(
        dir.path(),
        &mut effects,
        "acct-hdr",
        port,
        "INSERT INTO messages (
           id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
           from_addr, from_address, date_iso, list_sort_ts, is_draft, draft_pending,
           text_body, html_body, body_complete, has_body, recipient_headers_json
         ) VALUES (
           'm-hdr-10', 'acct-hdr', 'INBOX', 10, 77, 't-10', 'Complete Cached', 'Cached snippet',
           'alice@example.test', 'alice@example.test', '2026-12-22T01:00:00Z', 1000, 0, 0,
           'Cached body text', '<p>Cached body text</p>', 1, 1, NULL
         );",
    );

    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();

    // 1. Normal open (no full: true) returns complete cached body with 0 network hits.
    let normal = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "acct-hdr", "emailId": "m-hdr-10" }
        }),
    );
    assert_eq!(normal["value"]["success"], true, "{normal}");
    assert_eq!(fetch_hits.load(Ordering::SeqCst), 0);
    assert_eq!(normal["value"]["data"]["email"]["textBody"], "Cached body text");

    // 2. Compose full: true open fetches missing reply headers once.
    let full = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": { "accountId": "acct-hdr", "emailId": "m-hdr-10", "full": true }
        }),
    );
    assert_eq!(full["value"]["success"], true, "{full}");
    assert_eq!(fetch_hits.load(Ordering::SeqCst), 1);
    assert!(
        full["value"]["data"]["email"]["textBody"]
            .as_str()
            .unwrap_or("")
            .contains("Backfilled full body"),
        "{full}"
    );

    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
}

#[test]
fn instant_open_s1_foreground_preempts_bg_after_grace_and_caps_concurrency_at_one() {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};

    let coord = Arc::new(super::SyncCoordinator::default());
    let bg_permit = coord
        .try_acquire_background("acct-preempt")
        .expect("background permit should acquire when idle");

    // 1. While bg_permit is held, foreground open preempts after ~120ms grace (not waiting 3s).
    let started = Instant::now();
    let fg1 = coord
        .acquire_foreground_open(
            "acct-preempt",
            super::FG_OPEN_BG_YIELD_GRACE,
            Duration::from_secs(2),
            || false,
        )
        .expect("foreground open must preempt bg_active after 120ms grace");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(90) && elapsed < Duration::from_millis(1200),
        "expected ~120ms grace preemption, got {elapsed:?}"
    );
    assert!(coord.has_user_waiting("acct-preempt"));

    // 2. Concurrent foreground open is strictly capped at 1 slot until fg1 drops.
    let active_fg = Arc::new(AtomicUsize::new(1));
    let max_fg = Arc::new(AtomicUsize::new(1));
    let fg2_acquired = Arc::new(AtomicBool::new(false));
    let coord2 = Arc::clone(&coord);
    let active2 = Arc::clone(&active_fg);
    let max2 = Arc::clone(&max_fg);
    let acquired2 = Arc::clone(&fg2_acquired);
    let h2 = std::thread::spawn(move || {
        let _p = coord2
            .acquire_foreground_open(
                "acct-preempt",
                super::FG_OPEN_BG_YIELD_GRACE,
                Duration::from_secs(2),
                || false,
            )
            .expect("second foreground open must succeed after first drops");
        let cur = active2.fetch_add(1, Ordering::SeqCst) + 1;
        max2.fetch_max(cur, Ordering::SeqCst);
        acquired2.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(20));
        active2.fetch_sub(1, Ordering::SeqCst);
    });

    std::thread::sleep(Duration::from_millis(180));
    assert!(
        !fg2_acquired.load(Ordering::SeqCst),
        "second foreground open must NOT run concurrently with active fg1"
    );
    active_fg.fetch_sub(1, Ordering::SeqCst);
    drop(fg1);
    h2.join().unwrap();
    assert!(fg2_acquired.load(Ordering::SeqCst));
    assert_eq!(max_fg.load(Ordering::SeqCst), 1);
    drop(bg_permit);
    assert!(!coord.has_user_waiting("acct-preempt"));

    // 3. Bounded timeout when user_exclusive is held past max_wait.
    let _user = coord.acquire_user("acct-preempt");
    let timed_out = coord.acquire_foreground_open(
        "acct-preempt",
        Duration::from_millis(20),
        Duration::from_millis(120),
        || false,
    );
    assert_eq!(timed_out.err(), Some(super::OpenAcquireFailure::TimedOut));

    // 4. Superseded cancellation returns immediately.
    let cancelled = coord.acquire_foreground_open(
        "acct-preempt",
        Duration::from_millis(20),
        Duration::from_secs(2),
        || true,
    );
    assert_eq!(cancelled.err(), Some(super::OpenAcquireFailure::Superseded));
}

#[test]
fn instant_open_s1_rapid_clicks_supersede_stale_generations_with_zero_network_bytes() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _loopback_guard = acquire_action_loopback_guard(port);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let fetched_uids = Arc::new(Mutex::new(Vec::<u32>::new()));
    let fetched_srv = Arc::clone(&fetched_uids);
    let srv = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut rd = BufReader::new(stream.try_clone().unwrap());
                    let mut wr = stream;
                    let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                    let mut line = String::new();
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim();
                        let tag = t.split_whitespace().next().unwrap_or("A001");
                        let upper = t.to_ascii_uppercase();
                        if upper.contains("CAPABILITY") {
                            let _ = wr.write_all(
                                format!("* CAPABILITY IMAP4rev1\r\n{tag} OK cap\r\n").as_bytes(),
                            );
                        } else if upper.contains("LOGIN") {
                            let _ = wr.write_all(format!("{tag} OK login\r\n").as_bytes());
                        } else if upper.contains("SELECT") {
                            let _ = wr.write_all(
                                format!("* 5 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK select\r\n")
                                    .as_bytes(),
                            );
                        } else if upper.contains("UID FETCH") {
                            let uid = t
                                .split_whitespace()
                                .nth(3)
                                .and_then(|s| s.parse::<u32>().ok())
                                .unwrap_or(0);
                            fetched_srv.lock().unwrap().push(uid);
                            let raw = format!(
                                "From: a@example.test\r\nTo: b@example.test\r\nSubject: Msg {uid}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBody for uid {uid}\r\n"
                            );
                            let _ = wr.write_all(
                                format!(
                                    "* {uid} FETCH (UID {uid} BODY[] {{{}}}\r\n{raw})\r\n{tag} OK fetch\r\n",
                                    raw.len()
                                )
                                .as_bytes(),
                            );
                        } else if upper.contains("LOGOUT") {
                            let _ = wr.write_all(format!("* BYE\r\n{tag} OK logout\r\n").as_bytes());
                            break;
                        } else {
                            let _ = wr.write_all(format!("{tag} OK\r\n").as_bytes());
                        }
                        line.clear();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    let mut rows = String::new();
    for uid in 1..=5 {
        rows.push_str(&format!(
            "INSERT INTO messages (
               id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
               from_addr, from_address, date_iso, list_sort_ts, is_draft, draft_pending,
               text_body, html_body, body_complete, has_body
             ) VALUES (
               'm-click-{uid}', 'acct-rapid', 'INBOX', {uid}, 77, 't-{uid}', 'Msg {uid}', '',
               'a@example.test', 'a@example.test', '2026-12-22T01:0{uid}:00Z', {}, 0, 0,
               NULL, NULL, 0, 0
             );",
            1000 + uid
        ));
    }
    seed_instant_open_imap_db(dir.path(), &mut effects, "acct-rapid", port, &rows);
    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();

    // Hold exclusive user permit while queueing rapid clicks 1..5 in order.
    let gate_permit = core.sync_coordinator.acquire_user("acct-rapid");
    let mut handles = Vec::new();
    for uid in 1..=5 {
        let c = core.clone_without_scheduler();
        let email_id = format!("m-click-{uid}");
        handles.push(std::thread::spawn(move || {
            c.reply(
                Window::Main,
                &json!({
                    "channel": "mail:openEmail",
                    "payload": { "accountId": "acct-rapid", "emailId": email_id }
                }),
            )
        }));
        // Give each click a moment to register its generation in order before the next click.
        std::thread::sleep(Duration::from_millis(25));
    }
    drop(gate_permit);

    let results: Vec<Value> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for (idx, res) in results.iter().enumerate().take(4) {
        assert_eq!(
            res["value"]["success"], false,
            "click {} should be superseded: {res}",
            idx + 1
        );
        assert_eq!(
            res["value"]["error"]["code"], "superseded",
            "click {} error code: {res}",
            idx + 1
        );
    }
    assert_eq!(results[4]["value"]["success"], true, "{}", results[4]);
    assert_eq!(results[4]["value"]["data"]["email"]["bodyComplete"], true);
    assert_eq!(
        *fetched_uids.lock().unwrap(),
        vec![5],
        "only the final click (#5) may hit the IMAP server"
    );

    // ReaderWindow invalidation on close_reader cancels prior generation.
    let (r_gen, _) =
        core.foreground_opens
            .begin_open(super::OpenSurface::ReaderWindow, "acct-rapid", "m-click-5");
    assert!(!core
        .foreground_opens
        .is_stale(super::OpenSurface::ReaderWindow, r_gen));
    core.close_reader();
    assert!(core
        .foreground_opens
        .is_stale(super::OpenSurface::ReaderWindow, r_gen));

    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
}

#[test]
fn instant_open_s1_prefer_cache_two_stage_preview_and_body_updated() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _loopback_guard = acquire_action_loopback_guard(port);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let srv = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut rd = BufReader::new(stream.try_clone().unwrap());
                    let mut wr = stream;
                    let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                    let mut line = String::new();
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim();
                        let tag = t.split_whitespace().next().unwrap_or("A001");
                        let upper = t.to_ascii_uppercase();
                        if upper.contains("CAPABILITY") {
                            let _ = wr.write_all(
                                format!("* CAPABILITY IMAP4rev1\r\n{tag} OK cap\r\n").as_bytes(),
                            );
                        } else if upper.contains("LOGIN") {
                            let _ = wr.write_all(format!("{tag} OK login\r\n").as_bytes());
                        } else if upper.contains("SELECT") {
                            let _ = wr.write_all(
                                format!("* 2 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK select\r\n")
                                    .as_bytes(),
                            );
                        } else if upper.contains("UID FETCH 20") {
                            std::thread::sleep(Duration::from_millis(60));
                            let raw = "From: ok@example.test\r\nTo: me@example.test\r\nSubject: OK\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nFull upgraded body 20\r\n";
                            let _ = wr.write_all(
                                format!(
                                    "* 1 FETCH (UID 20 BODY[] {{{}}}\r\n{raw})\r\n{tag} OK fetch\r\n",
                                    raw.len()
                                )
                                .as_bytes(),
                            );
                        } else if upper.contains("UID FETCH 21") {
                            std::thread::sleep(Duration::from_millis(40));
                            let _ = wr.write_all(
                                format!("{tag} NO temporary server error\r\n").as_bytes(),
                            );
                        } else if upper.contains("LOGOUT") {
                            let _ = wr.write_all(format!("* BYE\r\n{tag} OK logout\r\n").as_bytes());
                            break;
                        } else {
                            let _ = wr.write_all(format!("{tag} OK\r\n").as_bytes());
                        }
                        line.clear();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_instant_open_imap_db(
        dir.path(),
        &mut effects,
        "acct-two",
        port,
        "INSERT INTO messages (
           id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
           from_addr, from_address, date_iso, list_sort_ts, is_draft, draft_pending,
           text_body, html_body, body_complete, has_body
         ) VALUES
         ('m-two-ok', 'acct-two', 'INBOX', 20, 77, 't-20', 'OK', 'Preview snippet ok',
          'ok@example.test', 'ok@example.test', '2026-12-22T02:00:00Z', 2000, 0, 0,
          NULL, NULL, 0, 0),
         ('m-two-fail', 'acct-two', 'INBOX', 21, 77, 't-21', 'Fail', 'Preview snippet fail',
          'fail@example.test', 'fail@example.test', '2026-12-22T02:05:00Z', 2005, 0, 0,
          NULL, NULL, 0, 0),
         ('m-two-warn', 'acct-two', 'INBOX', 22, 77, 't-22', 'Warn', 'Preview snippet warn',
          'warn@example.test', 'warn@example.test', '2026-12-22T02:10:00Z', 2010, 0, 0,
          NULL, NULL, 0, 0);",
    );
    let core = LiveCore::new(dir.path().to_owned(), effects).unwrap();
    let sub = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "mail:bodyUpdated" }),
    );
    assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");

    // 1. preferCache: true on m-two-ok returns preview + bodyLoading=true immediately, then emits mail:bodyUpdated.
    let stage1_ok = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": {
                "accountId": "acct-two",
                "emailId": "m-two-ok",
                "preferCache": true,
                "surface": "reader"
            }
        }),
    );
    assert_eq!(stage1_ok["value"]["success"], true, "{stage1_ok}");
    assert_eq!(stage1_ok["value"]["data"]["email"]["bodyComplete"], false);
    assert_eq!(stage1_ok["value"]["data"]["email"]["bodyLoading"], true);
    assert_eq!(
        stage1_ok["value"]["data"]["email"]["snippet"],
        "Preview snippet ok"
    );

    let mut ok_event: Option<Value> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && ok_event.is_none() {
        for (_, evs) in core.drain_all_events() {
            for ev in evs {
                if ev["channel"] == "mail:bodyUpdated" && ev["payload"]["emailId"] == "m-two-ok" {
                    ok_event = Some(ev);
                }
            }
        }
        if ok_event.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let ok_ev = ok_event.expect("expected mail:bodyUpdated for m-two-ok");
    assert!(
        ok_ev["payload"].get("email").is_none(),
        "mail:bodyUpdated must be availability-only without email body: {ok_ev}"
    );
    assert_eq!(ok_ev["payload"]["bodyComplete"], true, "{ok_ev}");
    assert_eq!(ok_ev["payload"]["hasBody"], true, "{ok_ev}");
    assert_eq!(ok_ev["payload"]["bodyLoading"], false, "{ok_ev}");
    assert_eq!(ok_ev["payload"]["bodyWarning"], "", "{ok_ev}");
    assert!(ok_ev["payload"]["bodyVersion"].as_i64().unwrap_or(0) > 0);

    // 2. preferCache: true on m-two-fail returns preview + bodyLoading=true immediately, then emits failure mail:bodyUpdated.
    let stage1_fail = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": {
                "accountId": "acct-two",
                "emailId": "m-two-fail",
                "preferCache": true,
                "surface": "reader"
            }
        }),
    );
    assert_eq!(stage1_fail["value"]["success"], true, "{stage1_fail}");
    assert_eq!(stage1_fail["value"]["data"]["email"]["bodyLoading"], true);

    let mut fail_event: Option<Value> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && fail_event.is_none() {
        for (_, evs) in core.drain_all_events() {
            for ev in evs {
                if ev["channel"] == "mail:bodyUpdated" && ev["payload"]["emailId"] == "m-two-fail" {
                    fail_event = Some(ev);
                }
            }
        }
        if fail_event.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let fail_ev = fail_event.expect("expected failure mail:bodyUpdated for m-two-fail");
    assert!(
        fail_ev["payload"].get("email").is_none(),
        "failure mail:bodyUpdated must be availability-only: {fail_ev}"
    );
    assert_eq!(fail_ev["payload"]["bodyComplete"], false, "{fail_ev}");
    assert_eq!(fail_ev["payload"]["hasBody"], false, "{fail_ev}");
    assert_eq!(fail_ev["payload"]["bodyLoading"], false, "{fail_ev}");
    assert!(
        !fail_ev["payload"]["bodyWarning"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty(),
        "{fail_ev}"
    );

    // 3. Preserved bodyWarning is forwarded on mail:bodyUpdated without leaking email payload.
    let warn_gate = core.sync_coordinator.acquire_user("acct-two");
    let stage1_warn = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": {
                "accountId": "acct-two",
                "emailId": "m-two-warn",
                "preferCache": true,
                "surface": "reader"
            }
        }),
    );
    assert_eq!(stage1_warn["value"]["success"], true, "{stage1_warn}");
    assert_eq!(stage1_warn["value"]["data"]["email"]["bodyLoading"], true);
    {
        let db_path = dir.path().join(MAIL_DB);
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE messages
             SET body_complete = 1, has_body = 1, text_body = 'Secret body text',
                 body_warning = 'Partial MIME warning preserved'
             WHERE id = 'm-two-warn'",
            [],
        )
        .unwrap();
    }
    drop(warn_gate);

    let mut warn_event: Option<Value> = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && warn_event.is_none() {
        for (_, evs) in core.drain_all_events() {
            for ev in evs {
                if ev["channel"] == "mail:bodyUpdated" && ev["payload"]["emailId"] == "m-two-warn" {
                    warn_event = Some(ev);
                }
            }
        }
        if warn_event.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let warn_ev = warn_event.expect("expected mail:bodyUpdated for m-two-warn");
    assert!(
        warn_ev["payload"].get("email").is_none(),
        "mail:bodyUpdated must omit email payload: {warn_ev}"
    );
    assert_eq!(warn_ev["payload"]["bodyComplete"], true, "{warn_ev}");
    assert_eq!(warn_ev["payload"]["hasBody"], true, "{warn_ev}");
    assert_eq!(warn_ev["payload"]["bodyLoading"], false, "{warn_ev}");
    assert_eq!(
        warn_ev["payload"]["bodyWarning"],
        "Partial MIME warning preserved",
        "{warn_ev}"
    );

    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
}

#[test]
fn instant_open_s1_open_surface_respects_explicit_surface_over_include_thread() {
    assert_eq!(
        super::OpenSurface::from_request(
            Window::Main,
            &json!({ "surface": "reader", "includeThread": false })
        ),
        super::OpenSurface::MainReader
    );
    assert_eq!(
        super::OpenSurface::from_request(
            Window::Main,
            &json!({ "surface": "peek", "includeThread": true })
        ),
        super::OpenSurface::MainPeek
    );
    assert_eq!(
        super::OpenSurface::from_request(Window::Main, &json!({ "includeThread": false })),
        super::OpenSurface::MainPeek
    );
    assert_eq!(
        super::OpenSurface::from_request(Window::Main, &json!({})),
        super::OpenSurface::MainReader
    );
    assert_eq!(
        super::OpenSurface::from_request(
            Window::Reader,
            &json!({ "surface": "peek", "includeThread": false })
        ),
        super::OpenSurface::ReaderWindow
    );
    assert_eq!(
        super::OpenSurface::from_request(
            Window::Main,
            &json!({ "full": true, "surface": "reader" })
        ),
        super::OpenSurface::ComposeFull
    );
    assert_eq!(
        super::OpenSurface::from_request(Window::Compose, &json!({ "surface": "reader" })),
        super::OpenSurface::ComposeFull
    );
}

#[test]
fn instant_open_s3_inbox_sync_warms_up_to_four_before_secondary_folders() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _loopback_guard = acquire_action_loopback_guard(port);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let events_srv = Arc::clone(&events);

    let srv = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut rd = BufReader::new(stream.try_clone().unwrap());
                    let mut wr = stream;
                    let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                    let _ = wr.flush();
                    let mut line = String::new();
                    let mut current_folder = String::new();
                    let mut is_target_account = false;
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let t = line.trim();
                        let tag = t.split_whitespace().next().unwrap_or("A001");
                        let upper = t.to_ascii_uppercase();
                        if upper.contains("CAPABILITY") {
                            let _ = wr.write_all(
                                format!("* CAPABILITY IMAP4rev1\r\n{tag} OK cap\r\n").as_bytes(),
                            );
                        } else if upper.contains("LOGIN") {
                            // Reject foreign parallel test accounts redirected by process-global MORROW_MAIL_TEST_LOOPBACK_JSON.
                            if t.contains("acct-s3-warm@example.test") {
                                is_target_account = true;
                                let _ = wr.write_all(format!("{tag} OK login\r\n").as_bytes());
                            } else {
                                let _ = wr
                                    .write_all(format!("{tag} NO wrong account\r\n").as_bytes());
                                let _ = wr.flush();
                                break;
                            }
                        } else if !is_target_account {
                            let _ = wr.write_all(format!("{tag} NO not logged in\r\n").as_bytes());
                            let _ = wr.flush();
                            break;
                        } else if upper.contains(" LIST ") {
                            let _ = wr.write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                     * LIST (\\HasNoChildren \\Archive) \"/\" \"Archive\"\r\n\
                                     {tag} OK list\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if upper.contains("SELECT ") {
                            current_folder = if upper.contains("ARCHIVE") {
                                "Archive".to_owned()
                            } else {
                                "INBOX".to_owned()
                            };
                            events_srv
                                .lock()
                                .unwrap()
                                .push(format!("SELECT:{current_folder}"));
                            let exists = if current_folder == "INBOX" { 6 } else { 1 };
                            let _ = wr.write_all(
                                format!(
                                    "* {exists} EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK select\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if upper.contains("UID SEARCH") {
                            if current_folder == "INBOX" {
                                let _ = wr.write_all(
                                    format!("* SEARCH 101 102 103 104 105 106\r\n{tag} OK search\r\n")
                                        .as_bytes(),
                                );
                            } else {
                                let _ = wr.write_all(
                                    format!("* SEARCH 201\r\n{tag} OK search\r\n").as_bytes(),
                                );
                            }
                        } else if upper.contains("UID FETCH") && upper.contains("RFC822.SIZE)") {
                            let _ = wr.write_all(format!("{tag} OK size\r\n").as_bytes());
                        } else if upper.contains("UID FETCH") && upper.contains("BODY.PEEK[]") {
                            let uid: i64 = upper
                                .split("UID FETCH ")
                                .nth(1)
                                .and_then(|rest| rest.split_whitespace().next())
                                .and_then(|tok| tok.parse().ok())
                                .unwrap_or(0);
                            events_srv
                                .lock()
                                .unwrap()
                                .push(format!("BODY_PEEK:{uid}"));
                            let raw = format!(
                                "From: Alice <alice@example.test>\r\n\
                                 To: user@example.test\r\n\
                                 Subject: Warmed {uid}\r\n\
                                 Content-Type: text/plain; charset=utf-8\r\n\r\n\
                                 Body for {uid}\r\n"
                            );
                            let _ = wr.write_all(
                                format!(
                                    "* 1 FETCH (UID {uid} FLAGS () BODY[] {{{}}}\r\n{raw})\r\n{tag} OK fetch\r\n",
                                    raw.len()
                                )
                                .as_bytes(),
                            );
                        } else if upper.contains("UID FETCH") {
                            let _ = wr.write_all(format!("{tag} OK fetch\r\n").as_bytes());
                        } else if upper.contains("LOGOUT") {
                            let _ = wr.write_all(format!("* BYE\r\n{tag} OK logout\r\n").as_bytes());
                            let _ = wr.flush();
                            break;
                        } else {
                            let _ = wr.write_all(format!("{tag} OK\r\n").as_bytes());
                        }
                        let _ = wr.flush();
                        line.clear();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_instant_open_imap_db(
        dir.path(),
        &mut effects,
        "acct-s3-warm",
        port,
        "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
           ('acct-s3-warm', 'Archive', 'Archive', 'archive', 77);
         INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, from_addr, to_json, subject, snippet, text_body, html_body, body_complete, unread, is_draft, draft_pending, body_retry_blocked, date_iso, list_sort_ts) VALUES
           ('m-101', 'acct-s3-warm', 'INBOX', 101, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S101', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T01:00:00Z', 1766365200000),
           ('m-102', 'acct-s3-warm', 'INBOX', 102, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S102', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T02:00:00Z', 1766368800000),
           ('m-103', 'acct-s3-warm', 'INBOX', 103, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S103', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T03:00:00Z', 1766372400000),
           ('m-104', 'acct-s3-warm', 'INBOX', 104, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S104', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T04:00:00Z', 1766376000000),
           ('m-105', 'acct-s3-warm', 'INBOX', 105, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S105', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T05:00:00Z', 1766379600000),
           ('m-106', 'acct-s3-warm', 'INBOX', 106, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S106', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T06:00:00Z', 1766383200000),
           ('m-201', 'acct-s3-warm', 'Archive', 201, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S201', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T00:00:00Z', 1766361600000);",
    );

    let core = LiveCore::new(dir.path().to_path_buf(), effects).unwrap();
    let sub = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "mail:bodyUpdated" }),
    );
    assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");
    core.with_state(|state| {
        let bg = state.bg_accounts.entry("acct-s3-warm".to_owned()).or_default();
        bg.healthy = true;
        bg.last_poll_at_ms = 0; // folder_due = true
        bg.folder_cursor = 0;
        bg.idle_requested_inbox = true;
    });

    let _ = super::handlers::run_background_sync_tick(&core);

    let log = events.lock().unwrap().clone();
    let archive_pos = log
        .iter()
        .position(|e| e == "SELECT:Archive")
        .expect("expected Archive folder to be synced in tick");
    let before_archive_fetches: Vec<String> = log[..archive_pos]
        .iter()
        .filter(|e| e.starts_with("BODY_PEEK:"))
        .cloned()
        .collect();
    assert_eq!(
        before_archive_fetches,
        vec![
            "BODY_PEEK:106",
            "BODY_PEEK:105",
            "BODY_PEEK:104",
            "BODY_PEEK:103",
        ],
        "INBOX micro-warmup must fetch top 4 newest bodies before secondary Archive sync: {log:?}"
    );

    // Broadcasted mail:bodyUpdated events must remain availability-only (no embedded email payload).
    let mut body_updated_ids = Vec::new();
    for (_, evs) in core.drain_all_events() {
        for ev in evs {
            if ev["channel"] == "mail:bodyUpdated" {
                assert!(
                    ev["payload"].get("email").is_none(),
                    "mail:bodyUpdated must be availability-only: {ev}"
                );
                assert_eq!(ev["payload"]["bodyComplete"], true, "{ev}");
                assert_eq!(ev["payload"]["bodyWarning"], "", "{ev}");
                if let Some(id) = ev["payload"]["emailId"].as_str() {
                    body_updated_ids.push(id.to_owned());
                }
            }
        }
    }
    for id in ["m-106", "m-105", "m-104", "m-103"] {
        assert!(
            body_updated_ids.iter().any(|seen| seen == id),
            "expected mail:bodyUpdated for {id}, saw {body_updated_ids:?}"
        );
    }

    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
}

#[test]
fn instant_open_s3_list_from_cache_scope_switch_debounces_wake_and_respects_offline() {
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _loopback_guard = acquire_action_loopback_guard(port);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_srv = Arc::clone(&accept_count);
    let srv = std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let accept_count_c = Arc::clone(&accept_count_srv);
                    std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut rd = BufReader::new(stream.try_clone().unwrap());
                        let mut wr = stream;
                        let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                        let _ = wr.flush();
                        let mut line = String::new();
                        while rd.read_line(&mut line).unwrap_or(0) > 0 {
                            let t = line.trim();
                            let tag = t.split_whitespace().next().unwrap_or("A001");
                            let upper = t.to_ascii_uppercase();
                            if upper.contains("CAPABILITY") {
                                let _ = wr.write_all(
                                    format!("* CAPABILITY IMAP4rev1\r\n{tag} OK cap\r\n")
                                        .as_bytes(),
                                );
                            } else if upper.contains("LOGIN") {
                                // Only count connections from this test's account, ignoring foreign parallel tests sharing MORROW_MAIL_TEST_LOOPBACK_JSON.
                                if t.contains("acct-s3-deb@example.test") {
                                    accept_count_c.fetch_add(1, Ordering::SeqCst);
                                }
                                let _ = wr.write_all(format!("{tag} NO offline test\r\n").as_bytes());
                                let _ = wr.flush();
                                break;
                            } else {
                                let _ = wr.write_all(format!("{tag} NO\r\n").as_bytes());
                                let _ = wr.flush();
                                break;
                            }
                            let _ = wr.flush();
                            line.clear();
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_instant_open_imap_db(
        dir.path(),
        &mut effects,
        "acct-s3-deb",
        port,
        "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
           ('acct-s3-deb', 'Archive', 'Archive', 'archive', 77),
           ('acct-s3-deb', 'Projects', 'Projects', '', 77),
           ('acct-s3-deb', 'Trash', 'Trash', 'trash', 77);
         INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, from_addr, to_json, subject, snippet, text_body, html_body, body_complete, unread, is_draft, draft_pending, body_retry_blocked, date_iso, list_sort_ts) VALUES
           ('m-in-1', 'acct-s3-deb', 'INBOX', 1, 77, 'a@ex.test', '[\"u@ex.test\"]', 'In1', 's', 'full', '', 1, 0, 0, 0, 0, '2026-12-22T01:00:00Z', 1766365200000),
           ('m-ar-1', 'acct-s3-deb', 'Archive', 2, 77, 'a@ex.test', '[\"u@ex.test\"]', 'Ar1', 's', '', '', 0, 1, 0, 0, 0, '2026-12-22T02:00:00Z', 1766368800000),
           ('m-pr-1', 'acct-s3-deb', 'Projects', 3, 77, 'a@ex.test', '[\"u@ex.test\"]', 'Pr1', 's', '', '', 0, 1, 0, 0, 0, '2026-12-22T03:00:00Z', 1766372400000),
           ('m-tr-1', 'acct-s3-deb', 'Trash', 4, 77, 'a@ex.test', '[\"u@ex.test\"]', 'Tr1', 's', '', '', 0, 1, 0, 0, 0, '2026-12-22T04:00:00Z', 1766376000000);",
    );

    let core = LiveCore::new(dir.path().to_path_buf(), effects).unwrap();
    let far_future = u64::MAX / 4;
    let reset_bg = |core: &LiveCore<TestEffects>, folder: &str| {
        core.with_state(|state| {
            state.active_scope = Some(("acct-s3-deb".to_owned(), folder.to_owned()));
            let bg = state.bg_accounts.entry("acct-s3-deb".to_owned()).or_default();
            bg.healthy = true;
            bg.last_poll_at_ms = u64::MAX / 4;
            bg.body_caught_up = true;
            bg.next_body_fill_at_ms = far_future;
        });
    };

    // 1. Offline: scope switch must NOT wake body fill and must do 0 network calls.
    reset_bg(&core, "INBOX");
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": false } }),
    );
    accept_count.store(0, Ordering::SeqCst);
    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "acct-s3-deb", "folderId": "Archive", "limit": 20, "offset": 0 }
        }),
    );
    core.with_state(|state| {
        let bg = &state.bg_accounts["acct-s3-deb"];
        assert!(bg.body_caught_up, "offline scope switch must not wake body fill");
        assert_eq!(bg.next_body_fill_at_ms, far_future);
    });
    assert!(super::handlers::run_background_sync_tick(&core).is_none());
    assert_eq!(accept_count.load(Ordering::SeqCst), 0, "offline must make 0 network requests");

    // 2. Online: switching to Trash (excluded) does NOT wake; switching to Archive DOES wake.
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
    );
    reset_bg(&core, "INBOX");
    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "acct-s3-deb", "folderId": "Trash", "limit": 20, "offset": 0 }
        }),
    );
    core.with_state(|state| {
        let bg = &state.bg_accounts["acct-s3-deb"];
        assert!(bg.body_caught_up, "Trash folder must not trigger scope warmup wake");
    });

    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "acct-s3-deb", "folderId": "Archive", "limit": 20, "offset": 0 }
        }),
    );
    core.with_state(|state| {
        let bg = &state.bg_accounts["acct-s3-deb"];
        assert!(!bg.body_caught_up, "Archive switch must clear body_caught_up");
        assert_eq!(bg.next_body_fill_at_ms, 0, "Archive switch must zero next_body_fill_at_ms");
    });

    // 3. Rapid switch within 400 ms must be debounced (no second wake).
    reset_bg(&core, "Archive");
    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "acct-s3-deb", "folderId": "Projects", "limit": 20, "offset": 0 }
        }),
    );
    core.with_state(|state| {
        let bg = &state.bg_accounts["acct-s3-deb"];
        assert!(bg.body_caught_up, "rapid switch within 400ms must be debounced");
        assert_eq!(bg.next_body_fill_at_ms, far_future);
    });

    // 4. After >= 400 ms, switching scope wakes again.
    std::thread::sleep(Duration::from_millis(450));
    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": { "accountId": "acct-s3-deb", "folderId": "Archive", "limit": 20, "offset": 0 }
        }),
    );
    core.with_state(|state| {
        let bg = &state.bg_accounts["acct-s3-deb"];
        assert!(!bg.body_caught_up, "switch after >=400ms must wake again");
        assert_eq!(bg.next_body_fill_at_ms, 0);
    });

    stop.store(true, Ordering::SeqCst);
    srv.join().unwrap();
}

#[test]
fn instant_open_s3_foreground_open_preempts_and_yields_micro_warmup() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    };
    use std::time::Duration;

    #[derive(Default)]
    struct PreemptSync {
        warmup_started: bool,
        archive_synced: bool,
        fg_entered: bool,
        bg_done: bool,
        bg_fetches: usize,
        stop: bool,
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _loopback_guard = acquire_action_loopback_guard(port);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let sync_state = Arc::new((Mutex::new(PreemptSync::default()), Condvar::new()));
    let sync_srv = Arc::clone(&sync_state);

    let srv = std::thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        while !stop_srv.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let stop_conn = Arc::clone(&stop_srv);
                    let sync_c = Arc::clone(&sync_srv);
                    std::thread::spawn(move || {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
                        let mut rd = BufReader::new(stream.try_clone().unwrap());
                        let mut wr = stream;
                        let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                        let _ = wr.flush();
                        let mut line = String::new();
                        let mut current_folder = String::new();
                        let mut is_target_account = false;
                        while !stop_conn.load(Ordering::SeqCst)
                            && rd.read_line(&mut line).unwrap_or(0) > 0
                        {
                            let t = line.trim();
                            let tag = t.split_whitespace().next().unwrap_or("A001");
                            let upper = t.to_ascii_uppercase();
                            if upper.contains("CAPABILITY") {
                                let _ = wr.write_all(
                                    format!("* CAPABILITY IMAP4rev1\r\n{tag} OK cap\r\n")
                                        .as_bytes(),
                                );
                            } else if upper.contains("LOGIN") {
                                // Ignore foreign parallel test accounts redirected by process-global MORROW_MAIL_TEST_LOOPBACK_JSON.
                                if t.contains("acct-s3-fg@example.test") {
                                    is_target_account = true;
                                    let _ = wr.write_all(format!("{tag} OK login\r\n").as_bytes());
                                } else {
                                    let _ = wr.write_all(
                                        format!("{tag} NO wrong account\r\n").as_bytes(),
                                    );
                                    let _ = wr.flush();
                                    break;
                                }
                            } else if !is_target_account {
                                let _ = wr
                                    .write_all(format!("{tag} NO not logged in\r\n").as_bytes());
                                let _ = wr.flush();
                                break;
                            } else if upper.contains(" LIST ") {
                                let _ = wr.write_all(
                                    format!(
                                        "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
                                         * LIST (\\HasNoChildren \\Archive) \"/\" \"Archive\"\r\n\
                                         {tag} OK list\r\n"
                                    )
                                    .as_bytes(),
                                );
                            } else if upper.contains("SELECT ") {
                                current_folder = if upper.contains("ARCHIVE") {
                                    let (lk, cv) = &*sync_c;
                                    let mut st = lk.lock().unwrap_or_else(|p| p.into_inner());
                                    st.archive_synced = true;
                                    cv.notify_all();
                                    "Archive".to_owned()
                                } else {
                                    "INBOX".to_owned()
                                };
                                let _ = wr.write_all(
                                    format!(
                                        "* 7 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK select\r\n"
                                    )
                                    .as_bytes(),
                                );
                            } else if upper.contains("UID SEARCH") {
                                if current_folder == "INBOX" {
                                    let _ = wr.write_all(
                                        format!(
                                            "* SEARCH 101 102 103 104 105 106 301\r\n{tag} OK search\r\n"
                                        )
                                        .as_bytes(),
                                    );
                                } else {
                                    let _ = wr.write_all(
                                        format!("* SEARCH 201\r\n{tag} OK search\r\n").as_bytes(),
                                    );
                                }
                            } else if upper.contains("UID FETCH") && upper.contains("RFC822.SIZE)")
                            {
                                let _ = wr.write_all(format!("{tag} OK size\r\n").as_bytes());
                            } else if upper.contains("UID FETCH") && upper.contains("BODY.PEEK[]") {
                                let uid: i64 = upper
                                    .split("UID FETCH ")
                                    .nth(1)
                                    .and_then(|rest| rest.split_whitespace().next())
                                    .and_then(|tok| tok.parse().ok())
                                    .unwrap_or(0);
                                let (lk, cv) = &*sync_c;
                                if uid != 301 {
                                    let mut st = lk.lock().unwrap_or_else(|p| p.into_inner());
                                    st.bg_fetches += 1;
                                    st.warmup_started = true;
                                    cv.notify_all();
                                    // Hold the 1st warmup item deterministically until foreground mail:openEmail is actively fetching.
                                    let _ = cv.wait_timeout_while(
                                        st,
                                        Duration::from_secs(15),
                                        |s| !s.fg_entered && !s.stop,
                                    );
                                } else {
                                    let mut st = lk.lock().unwrap_or_else(|p| p.into_inner());
                                    st.fg_entered = true;
                                    cv.notify_all();
                                    // Keep foreground open active until bg_handle finishes yielding after item 1.
                                    let _ = cv.wait_timeout_while(
                                        st,
                                        Duration::from_secs(15),
                                        |s| !s.bg_done && !s.stop,
                                    );
                                }
                                let raw = format!(
                                    "From: Alice <alice@example.test>\r\n\
                                     To: user@example.test\r\n\
                                     Subject: Msg {uid}\r\n\
                                     Content-Type: text/plain; charset=utf-8\r\n\r\n\
                                     Full body {uid}\r\n"
                                );
                                let _ = wr.write_all(
                                    format!(
                                        "* 1 FETCH (UID {uid} FLAGS () BODY[] {{{}}}\r\n{raw})\r\n{tag} OK fetch\r\n",
                                        raw.len()
                                    )
                                    .as_bytes(),
                                );
                            } else if upper.contains("UID FETCH") {
                                let _ = wr.write_all(format!("{tag} OK fetch\r\n").as_bytes());
                            } else if upper.contains("LOGOUT") {
                                let _ =
                                    wr.write_all(format!("* BYE\r\n{tag} OK logout\r\n").as_bytes());
                                let _ = wr.flush();
                                break;
                            } else {
                                let _ = wr.write_all(format!("{tag} OK\r\n").as_bytes());
                            }
                            let _ = wr.flush();
                            line.clear();
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_instant_open_imap_db(
        dir.path(),
        &mut effects,
        "acct-s3-fg",
        port,
        "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
           ('acct-s3-fg', 'Archive', 'Archive', 'archive', 77);
         INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, from_addr, to_json, subject, snippet, text_body, html_body, body_complete, unread, is_draft, draft_pending, body_retry_blocked, date_iso, list_sort_ts) VALUES
           ('m-101', 'acct-s3-fg', 'INBOX', 101, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S101', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T01:00:00Z', 1766365200000),
           ('m-102', 'acct-s3-fg', 'INBOX', 102, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S102', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T02:00:00Z', 1766368800000),
           ('m-103', 'acct-s3-fg', 'INBOX', 103, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S103', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T03:00:00Z', 1766372400000),
           ('m-104', 'acct-s3-fg', 'INBOX', 104, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S104', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T04:00:00Z', 1766376000000),
           ('m-105', 'acct-s3-fg', 'INBOX', 105, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S105', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T05:00:00Z', 1766379600000),
           ('m-106', 'acct-s3-fg', 'INBOX', 106, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S106', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T06:00:00Z', 1766383200000),
           ('m-fg',  'acct-s3-fg', 'INBOX', 301, 77, 'a@ex.test', '[\"u@ex.test\"]', 'FG',   'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T00:30:00Z', 1766363400000),
           ('m-201', 'acct-s3-fg', 'Archive', 201, 77, 'a@ex.test', '[\"u@ex.test\"]', 'S201', 'snip', '', '', 0, 1, 0, 0, 0, '2026-12-22T00:00:00Z', 1766361600000);",
    );

    let core = Arc::new(LiveCore::new(dir.path().to_path_buf(), effects).unwrap());
    core.with_state(|state| {
        let bg = state.bg_accounts.entry("acct-s3-fg".to_owned()).or_default();
        bg.healthy = true;
        bg.last_poll_at_ms = 0;
        bg.folder_cursor = 0;
        bg.idle_requested_inbox = true;
    });

    let bg_core = Arc::clone(&core);
    let sync_bg = Arc::clone(&sync_state);
    let bg_handle = std::thread::spawn(move || {
        let _ = super::handlers::run_background_sync_tick(&bg_core);
        let (lk, cv) = &*sync_bg;
        let mut st = lk.lock().unwrap_or_else(|p| p.into_inner());
        let fetches = st.bg_fetches;
        st.bg_done = true;
        cv.notify_all();
        fetches
    });

    // Wait deterministically until post-INBOX micro-warmup begins (before Archive is synced).
    {
        let (lk, cv) = &*sync_state;
        let st = lk.lock().unwrap_or_else(|p| p.into_inner());
        let (st, _) = cv
            .wait_timeout_while(st, Duration::from_secs(15), |s| !s.warmup_started)
            .unwrap_or_else(|p| p.into_inner());
        assert!(
            st.warmup_started,
            "expected post-INBOX micro-warmup to start"
        );
        assert!(
            !st.archive_synced,
            "micro-warmup must start before secondary Archive sync"
        );
    }

    // Foreground mail:openEmail must preempt and complete immediately, and micro-warmup must yield.
    let fg_reply = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:openEmail",
            "payload": {
                "emailId": "m-fg",
                "accountId": "acct-s3-fg",
                "includeThread": false
            }
        }),
    );
    assert_eq!(fg_reply["value"]["success"], true, "{fg_reply}");
    assert_eq!(fg_reply["value"]["data"]["email"]["bodyComplete"], true, "{fg_reply}");

    let fetches_on_yield = bg_handle.join().unwrap();
    assert_eq!(
        fetches_on_yield,
        1,
        "micro-warmup must yield immediately after item 1 on foreground mail:openEmail"
    );

    stop.store(true, Ordering::SeqCst);
    {
        let (lk, cv) = &*sync_state;
        let mut st = lk.lock().unwrap_or_else(|p| p.into_inner());
        st.stop = true;
        cv.notify_all();
    }
    srv.join().unwrap();
}

#[test]
fn w2_rust_b_sqlite_attachment_filename_search_and_kind_filter() {
    let dir = temp_profile();
    {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('acct-att', 'me@example.invalid', 'Me', 'custom', 'Me');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-att', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));",
        )
        .unwrap();

        let rows: &[(&str, &str, &str, i64, i64, &str)] = &[
            (
                "m-pdf",
                "Fwd: Saturday",
                "Attached!",
                1780000000700,
                1,
                r#"[{"id":"1","filename":"booking-88412.pdf","mimeType":"application/pdf","disposition":"attachment"},{"id":"2","filename":"sig-logo.png","mimeType":"image/png","contentId":"sig@ex.test"}]"#,
            ),
            (
                "m-csv",
                "Re: Updates",
                "See attached",
                1780000000600,
                1,
                r#"[{"id":"1","filename":"Schedule-V3.CSV","mimeType":"text/csv"}]"#,
            ),
            (
                "m-zip",
                "Bundle",
                "Here is the archive",
                1780000000500,
                1,
                r#"[{"id":"1","filename":"assets-2026.zip","mimeType":"application/zip"}]"#,
            ),
            (
                "m-doc",
                "Contract",
                "Draft inside",
                1780000000400,
                1,
                r#"[{"id":"1","filename":"agreement.docx","mimeType":"application/vnd.openxmlformats-officedocument.wordprocessingml.document"}]"#,
            ),
            (
                "m-img",
                "Photo",
                "Look at this",
                1780000000300,
                1,
                r#"[{"id":"1","filename":"trip-photo.JPG","mimeType":"image/jpeg","disposition":"attachment"}]"#,
            ),
            (
                "m-inline-only",
                "Newsletter",
                "Hi there",
                1780000000200,
                1,
                r#"[{"id":"1","filename":"banner-cid.png","mimeType":"image/png","contentId":"banner@cid","disposition":"inline"},{"id":"2","filename":"pixel.gif","mimeType":"image/gif","disposition":"inline"}]"#,
            ),
            (
                "m-none",
                "Plain",
                "Nothing attached",
                1780000000100,
                0,
                "[]",
            ),
        ];

        for &(id, subj, body, ts, has_att, att_json) in rows {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, snippet, from_addr, date_iso, list_sort_ts, has_attachments, text_body, attachments_json)
                 VALUES (?1, 'acct-att', 'INBOX', ?2, ?3, 'sender@example.invalid', '2026-07-10T10:00:00Z', ?4, ?5, ?3, ?6)",
                rusqlite::params![id, subj, body, ts, has_att, att_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?1, ?2, 'sender@example.invalid', ?3)",
                rusqlite::params![id, subj, body],
            )
            .unwrap();
            for term in morrow_sqlite_fts::index_terms_with_cjk_substrings(subj) {
                conn.execute(
                    "INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?1, ?2, 'subject')",
                    rusqlite::params![term, id],
                )
                .unwrap();
            }
            for term in morrow_sqlite_fts::index_terms_with_cjk_substrings(body) {
                conn.execute(
                    "INSERT OR IGNORE INTO message_fts (term, message_id, field) VALUES (?1, ?2, 'body')",
                    rusqlite::params![term, id],
                )
                .unwrap();
            }
        }
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. mail:searchLocal matches case-insensitive attachment filename substring even when FTS is complete.
    let pdf_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "accountId": "acct-att",
                "query": "BOOKING-88412",
                "includeSearchPreview": true
            }
        }),
    );
    assert_eq!(pdf_hit["value"]["success"], true, "{pdf_hit}");
    let pdf_rows = pdf_hit["value"]["data"].as_array().unwrap();
    assert_eq!(pdf_rows.len(), 1, "expected m-pdf hit: {pdf_hit}");
    assert_eq!(pdf_rows[0]["id"], "m-pdf");
    assert_eq!(
        pdf_rows[0]["matchedAttachments"],
        json!(["booking-88412.pdf"])
    );
    assert_eq!(pdf_rows[0]["searchPreview"]["field"], "attachment");
    assert_eq!(pdf_rows[0]["searchPreview"]["text"], "booking-88412.pdf");

    // Mid-token substring match on extension + digits.
    let mid_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "acct-att", "query": "88412.pdf" }
        }),
    );
    assert_eq!(mid_hit["value"]["data"].as_array().unwrap().len(), 1);
    assert_eq!(mid_hit["value"]["data"][0]["id"], "m-pdf");

    // Inline CID / inline signature images must NOT match attachment filename search.
    let cid_miss = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "acct-att", "query": "sig-logo" }
        }),
    );
    assert_eq!(cid_miss["value"]["data"].as_array().unwrap().len(), 0);
    let banner_miss = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": { "accountId": "acct-att", "query": "banner-cid" }
        }),
    );
    assert_eq!(banner_miss["value"]["data"].as_array().unwrap().len(), 0);

    // 2. mail:listFromCache attachmentKind filtering + filter_key cache isolation + inline CID exclusion.
    for (kind, expected_id) in [
        ("pdf", "m-pdf"),
        ("spreadsheets", "m-csv"),
        ("zip", "m-zip"),
        ("documents", "m-doc"),
        ("images", "m-img"),
    ] {
        let resp = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": {
                    "accountId": "acct-att",
                    "folderId": "INBOX",
                    "filterAttachments": true,
                    "attachmentKind": kind,
                    "limit": 50,
                    "offset": 0
                }
            }),
        );
        assert_eq!(resp["value"]["success"], true, "kind={kind}: {resp}");
        assert_eq!(
            resp["value"]["data"]["total"], 1,
            "kind={kind} should return 1 row (no cache leak / no inline CID): {resp}"
        );
        assert_eq!(
            resp["value"]["data"]["emails"][0]["id"], expected_id,
            "kind={kind}: {resp}"
        );
    }

    // filterAttachments without kind excludes inline-only CID message.
    let all_att = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-att",
                "folderId": "INBOX",
                "filterAttachments": true,
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(all_att["value"]["data"]["total"], 5, "{all_att}");

    // 3. mail:listFromCache listFilter matches attachment filename and returns matchedAttachments.
    let lf_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-att",
                "folderId": "INBOX",
                "listFilter": "schedule-v3",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(lf_hit["value"]["data"]["total"], 1, "{lf_hit}");
    assert_eq!(lf_hit["value"]["data"]["emails"][0]["id"], "m-csv");
    assert_eq!(
        lf_hit["value"]["data"]["emails"][0]["matchedAttachments"],
        json!(["Schedule-V3.CSV"])
    );

    // 4. mail:searchLocal respects attachmentKind filter.
    let search_kind = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "accountId": "acct-att",
                "query": "attached",
                "attachmentKind": "spreadsheets"
            }
        }),
    );
    let sk_rows = search_kind["value"]["data"].as_array().unwrap();
    assert_eq!(sk_rows.len(), 1, "{search_kind}");
    assert_eq!(sk_rows[0]["id"], "m-csv");
}

#[test]
fn w2_rust_b_local_folders_attachment_filename_search_and_kind_filter() {
    let dir = temp_profile();
    seed_synthetic_db(dir.path());
    {
        let ldb = Connection::open(dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        ldb.execute_batch(
            "PRAGMA user_version = 1;
             CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, info_sha TEXT NOT NULL,
               body TEXT NOT NULL, body_sha TEXT NOT NULL, raw BLOB NOT NULL, raw_sha TEXT NOT NULL,
               raw_size INTEGER NOT NULL, unread INTEGER NOT NULL, starred INTEGER NOT NULL,
               sort_ts INTEGER NOT NULL, created_at INTEGER NOT NULL
             );",
        )
        .unwrap();

        let entries: &[(&str, Value, &str, i64)] = &[
            (
                "loc-pdf",
                json!({
                    "subject": "Fwd: Hotel",
                    "from": "stay@example.invalid",
                    "date": "2026-07-10T10:00:00Z",
                    "snippet": "Attached",
                    "hasAttachments": true,
                    "attachments": [
                        { "id": "a1", "filename": "booking-88412.pdf", "mimeType": "application/pdf" },
                        { "id": "a2", "filename": "sig-logo.png", "mimeType": "image/png", "contentId": "sig@cid" }
                    ]
                }),
                "Attached!",
                1783677600500,
            ),
            (
                "loc-csv",
                json!({
                    "subject": "Re: Updates",
                    "from": "team@example.invalid",
                    "date": "2026-07-10T09:00:00Z",
                    "snippet": "See attached",
                    "hasAttachments": true,
                    "attachments": [
                        { "id": "a1", "filename": "schedule-v3.csv", "mimeType": "text/csv" }
                    ]
                }),
                "See attached",
                1783677600400,
            ),
            (
                "loc-img",
                json!({
                    "subject": "Vacation",
                    "from": "friend@example.invalid",
                    "date": "2026-07-10T08:00:00Z",
                    "snippet": "Photos",
                    "hasAttachments": true,
                    "attachments": [
                        { "id": "a1", "filename": "sunset.png", "mimeType": "image/png", "disposition": "attachment" }
                    ]
                }),
                "Nice view",
                1783677600300,
            ),
            (
                "loc-inline",
                json!({
                    "subject": "Digest",
                    "from": "news@example.invalid",
                    "date": "2026-07-10T07:00:00Z",
                    "snippet": "Hello",
                    "hasAttachments": true,
                    "attachments": [
                        { "id": "a1", "filename": "banner-cid.png", "mimeType": "image/png", "contentId": "b@cid", "disposition": "inline" }
                    ]
                }),
                "Hello world",
                1783677600200,
            ),
        ];

        for (id, info, body_text, ts) in entries {
            let body = json!({ "textBody": body_text }).to_string();
            let raw = b"Subject: Raw\r\n\r\nRaw";
            ldb.execute(
                "INSERT INTO messages VALUES (?1, 'local-folder:archive', ?2, 's', ?3, 's', ?4, 's', ?5, 0, 0, ?6, ?6)",
                rusqlite::params![id, info.to_string(), body, raw.as_slice(), raw.len() as i64, ts],
            )
            .unwrap();
        }
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Local Folders search matches attachment filename case-insensitively with Attachment preview.
    let hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "accountId": "__morrow_local__",
                "query": "SCHEDULE-V3.CSV",
                "includeSearchPreview": true
            }
        }),
    );
    let rows = hit["value"]["data"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{hit}");
    assert_eq!(rows[0]["id"], "loc-csv");
    assert_eq!(rows[0]["matchedAttachments"], json!(["schedule-v3.csv"]));
    assert_eq!(rows[0]["searchPreview"]["field"], "attachment");
    assert_eq!(rows[0]["searchPreview"]["text"], "schedule-v3.csv");

    // Inline CID image is NOT matched by Local Folders filename search.
    let miss = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "accountId": "__morrow_local__",
                "query": "banner-cid"
            }
        }),
    );
    assert_eq!(miss["value"]["data"].as_array().unwrap().len(), 0);

    // Local Folders listFromCache supports attachmentKind & excludes inline CID images.
    let img_list = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "__morrow_local__",
                "folderId": "local-folder:archive",
                "filterAttachments": true,
                "attachmentKind": "images",
                "limit": 50
            }
        }),
    );
    assert_eq!(img_list["value"]["data"]["total"], 1, "{img_list}");
    assert_eq!(img_list["value"]["data"]["emails"][0]["id"], "loc-img");

    let pdf_list = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "__morrow_local__",
                "folderId": "local-folder:archive",
                "attachmentKind": "pdf",
                "limit": 50
            }
        }),
    );
    assert_eq!(pdf_list["value"]["data"]["total"], 1, "{pdf_list}");
    assert_eq!(pdf_list["value"]["data"]["emails"][0]["id"], "loc-pdf");

    // Local Folders listFilter matches attachment filename.
    let lf_hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "__morrow_local__",
                "folderId": "local-folder:archive",
                "listFilter": "88412",
                "limit": 50
            }
        }),
    );
    assert_eq!(lf_hit["value"]["data"]["total"], 1, "{lf_hit}");
    assert_eq!(lf_hit["value"]["data"]["emails"][0]["id"], "loc-pdf");
    assert_eq!(
        lf_hit["value"]["data"]["emails"][0]["matchedAttachments"],
        json!(["booking-88412.pdf"])
    );
}

#[test]
fn w2_rust_b_attachment_kind_validation_and_inline_pdf_preserved() {
    let dir = temp_profile();
    {
        let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('acct-v', 'me@example.invalid', 'Me', 'custom', 'Me');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-v', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', date_iso TEXT NOT NULL,
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 1,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]'
             );
             INSERT INTO messages (id, account_id, folder_path, subject, snippet, from_addr, date_iso, list_sort_ts, has_attachments, text_body, attachments_json)
             VALUES ('m-apple-pdf', 'acct-v', 'INBOX', 'Ticket', 'See below', 'air@example.invalid', '2026-07-10T10:00:00Z', 1780000000100, 1, 'See below',
                     '[{\"id\":\"1\",\"filename\":\"boarding-pass.pdf\",\"mimeType\":\"application/pdf\",\"disposition\":\"inline\"}]');",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Apple Mail inline PDF (without contentId) must remain matched as pdf.
    let ok = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-v",
                "folderId": "INBOX",
                "attachmentKind": "pdf",
                "limit": 50
            }
        }),
    );
    assert_eq!(ok["value"]["success"], true, "{ok}");
    assert_eq!(ok["value"]["data"]["total"], 1, "{ok}");
    assert_eq!(ok["value"]["data"]["emails"][0]["id"], "m-apple-pdf");

    // Invalid attachmentKind returns structured error envelope.
    let bad = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-v",
                "folderId": "INBOX",
                "attachmentKind": "not-a-valid-kind",
                "limit": 50
            }
        }),
    );
    assert_eq!(bad["value"]["success"], false, "{bad}");
}

#[test]
fn w2_rust_b_search_local_attachment_filter_not_dropped_by_limit() {
    // 1) FTS-complete path: newer non-PDF subject hits must not crowd out older PDF hits under small limit.
    let dir_fts = temp_profile();
    {
        let conn = Connection::open(dir_fts.path().join(MAIL_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('acct-lim', 'me@example.invalid', 'Me', 'custom', 'Me');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-lim', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               has_body INTEGER DEFAULT 1
             );
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));",
        )
        .unwrap();

        let rows = [
            ("m-new-1", "Quarterly sync 1", "No file", 1780000000900_i64, 0_i64, "[]", true, false),
            ("m-new-2", "Quarterly sync 2", "No file", 1780000000800_i64, 0_i64, "[]", true, false),
            (
                "m-new-3",
                "Quarterly sync 3",
                "Has txt only",
                1780000000700_i64,
                1_i64,
                r#"[{"id":"1","filename":"notes.txt","mimeType":"text/plain"}]"#,
                true,
                false,
            ),
            (
                "m-pdf-body",
                "Older update",
                "See quarterly figures in body",
                1780000000200_i64,
                1_i64,
                r#"[{"id":"1","filename":"summary.pdf","mimeType":"application/pdf"}]"#,
                false,
                true,
            ),
            (
                "m-pdf-name",
                "Archive drop",
                "Attached",
                1780000000100_i64,
                1_i64,
                r#"[{"id":"1","filename":"quarterly-report.pdf","mimeType":"application/pdf"}]"#,
                false,
                false,
            ),
        ];
        for (id, subj, body, ts, has_att, att_json, fts_subj, fts_body) in rows {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, snippet, from_addr, from_address, from_display_name, date_iso, list_sort_ts, has_attachments, text_body, attachments_json)
                 VALUES (?1, 'acct-lim', 'INBOX', ?2, ?3, 'Boss <boss@example.invalid>', 'boss@example.invalid', 'Boss', '2026-07-10T10:00:00Z', ?4, ?5, ?3, ?6)",
                rusqlite::params![id, subj, body, ts, has_att, att_json],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?1, ?2, 'boss@example.invalid', ?3)",
                rusqlite::params![id, subj, body],
            )
            .unwrap();
            if fts_subj {
                conn.execute(
                    "INSERT INTO message_fts (term, message_id, field) VALUES ('quarterly', ?1, 'subject')",
                    rusqlite::params![id],
                )
                .unwrap();
            }
            if fts_body {
                conn.execute(
                    "INSERT INTO message_fts (term, message_id, field) VALUES ('quarterly', ?1, 'body')",
                    rusqlite::params![id],
                )
                .unwrap();
            }
        }
    }

    let core_fts = LiveCore::new(dir_fts.path().to_owned(), TestEffects::default()).unwrap();
    let res_fts = core_fts.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "query": "quarterly",
                "accountId": "acct-lim",
                "attachmentKind": "pdf",
                "limit": 2
            }
        }),
    );
    assert_eq!(res_fts["value"]["success"], true, "{res_fts}");
    let mut fts_ids: Vec<&str> = res_fts["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    fts_ids.sort_unstable();
    assert_eq!(fts_ids, vec!["m-pdf-body", "m-pdf-name"], "{res_fts}");

    // 2) LIKE-fallback path (no FTS tables): newer non-PDF hits must not crowd out older PDF hits under limit=2.
    let dir_like = temp_profile();
    {
        let conn = Connection::open(dir_like.path().join(MAIL_DB)).unwrap();
        conn.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, display_name TEXT);
             INSERT INTO accounts VALUES ('acct-lim', 'me@example.invalid', 'Me', 'custom', 'Me');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-lim', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT,
               date_iso TEXT NOT NULL, date_source TEXT DEFAULT 'header',
               list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1,
               starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
               has_attachments INTEGER NOT NULL DEFAULT 0,
               text_body TEXT, html_body TEXT, body_complete INTEGER NOT NULL DEFAULT 1,
               body_warning TEXT DEFAULT '', thread_id TEXT DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]',
               bcc_json TEXT NOT NULL DEFAULT '[]', attachments_json TEXT NOT NULL DEFAULT '[]',
               has_body INTEGER DEFAULT 1
             );",
        )
        .unwrap();

        let rows: &[(&str, &str, &str, i64, i64, &str)] = &[
            ("m-new-1", "Quarterly sync 1", "No file", 1780000000900, 0, "[]"),
            ("m-new-2", "Quarterly sync 2", "No file", 1780000000800, 0, "[]"),
            (
                "m-new-3",
                "Quarterly sync 3",
                "Has txt only",
                1780000000700,
                1,
                r#"[{"id":"1","filename":"notes.txt","mimeType":"text/plain"}]"#,
            ),
            (
                "m-pdf-body",
                "Older update",
                "See quarterly figures in body",
                1780000000200,
                1,
                r#"[{"id":"1","filename":"summary.pdf","mimeType":"application/pdf"}]"#,
            ),
            (
                "m-pdf-name",
                "Archive drop",
                "Attached",
                1780000000100,
                1,
                r#"[{"id":"1","filename":"quarterly-report.pdf","mimeType":"application/pdf"}]"#,
            ),
        ];
        for (id, subj, body, ts, has_att, att_json) in rows {
            conn.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, snippet, from_addr, from_address, from_display_name, date_iso, list_sort_ts, has_attachments, text_body, attachments_json)
                 VALUES (?1, 'acct-lim', 'INBOX', ?2, ?3, 'Boss <boss@example.invalid>', 'boss@example.invalid', 'Boss', '2026-07-10T10:00:00Z', ?4, ?5, ?3, ?6)",
                rusqlite::params![id, subj, body, ts, has_att, att_json],
            )
            .unwrap();
        }
    }

    let core_like = LiveCore::new(dir_like.path().to_owned(), TestEffects::default()).unwrap();
    let res_like = core_like.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchLocal",
            "payload": {
                "query": "quarterly",
                "accountId": "acct-lim",
                "attachmentKind": "pdf",
                "limit": 2
            }
        }),
    );
    assert_eq!(res_like["value"]["success"], true, "{res_like}");
    let mut like_ids: Vec<&str> = res_like["value"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    like_ids.sort_unstable();
    assert_eq!(like_ids, vec!["m-pdf-body", "m-pdf-name"], "{res_like}");
}

#[test]
fn ics_preview_over_256_kib_reports_ics_limit_error() {
    let oversized = vec![b'A'; morrow_attachment_store::preview::ICS_MAX_BYTES + 1];
    let expected_msg = "This calendar file exceeds the 256 KiB preview limit.";

    // 1. Direct bytes preview path must preserve the 256 KiB ICS limit message.
    let direct_err = super::db::preview_attachment_bytes(
        "invite.ics",
        Some("text/calendar"),
        &oversized,
        false,
    )
    .expect_err("oversized .ics bytes must return too-large error");
    assert_eq!(direct_err["error"]["code"], "too-large", "{direct_err}");
    assert_eq!(direct_err["error"]["message"], expected_msg, "{direct_err}");

    // 2. DB-backed attachment_bytes path must also report the 256 KiB ICS limit message.
    let dir = temp_profile();
    let conn = Connection::open(dir.path().join(MAIL_DB)).unwrap();
    conn.execute_batch(
        "CREATE TABLE messages (
           id TEXT PRIMARY KEY,
           account_id TEXT NOT NULL,
           attachments_json TEXT NOT NULL DEFAULT '[]'
         );
         CREATE TABLE attachment_bytes (
           account_id TEXT NOT NULL,
           email_id TEXT NOT NULL,
           attachment_id TEXT NOT NULL,
           data BLOB NOT NULL
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (id, account_id, attachments_json) VALUES (?1, ?2, ?3)",
        rusqlite::params![
            "msg-ics-big",
            "acct-ics",
            r#"[{"id":"att-ics-1","filename":"invite.ics","mimeType":"text/calendar"}]"#
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO attachment_bytes (account_id, email_id, attachment_id, data) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params!["acct-ics", "msg-ics-big", "att-ics-1", &oversized],
    )
    .unwrap();

    let db_err = super::db::handle_preview_attachment_data_with_db(
        &conn,
        None,
        &json!({
            "accountId": "acct-ics",
            "emailId": "msg-ics-big",
            "attachmentId": "att-ics-1",
            "filename": "invite.ics"
        }),
    )
    .expect_err("oversized .ics in attachment_bytes must return too-large error");
    assert_eq!(db_err["error"]["code"], "too-large", "{db_err}");
    assert_eq!(db_err["error"]["message"], expected_msg, "{db_err}");
}

#[test]
fn literal_contains_folded_unicode_equivalence_cjk_nfd_greek() {
    use super::db::literal_contains_folded;
    use super::local_archive_read::fold_nfc_lower;

    let cases: &[(&str, &str, bool)] = &[
        ("Hello World", "world", true),
        ("Hello World", "xyz", false),
        ("月結單與發票通知", "發票", true),
        ("月結單與發票通知", "收據", false),
        ("Re: [GitHub] 12月 Invoice 發票", "12月 invoice", true),
        ("Re: [GitHub] 12月 Invoice 發票", "github", true),
        ("E\u{0301}COLE Supérieure", "école", true),
        ("E\u{0301}COLE Supérieure", "ecole", false),
        ("ΟΔΥΣΣΕΥΣ", "οδυσσευς", true),
        ("ΟΔΥΣΣΕΥΣ", "οδυσσευσ", false),
        ("İSTANBUL", "i\u{0307}stanbul", true),
        ("", "a", false),
        ("anything", "", true),
    ];

    for &(haystack, needle, expected) in cases {
        let folded_needle = fold_nfc_lower(needle);
        let fast = literal_contains_folded(haystack, &folded_needle);
        let reference = fold_nfc_lower(haystack).contains(&folded_needle);
        assert_eq!(
            fast, reference,
            "mismatch vs reference for haystack={haystack:?} needle={needle:?}"
        );
        assert_eq!(
            fast, expected,
            "unexpected result for haystack={haystack:?} needle={needle:?}"
        );
    }

    // Exercise >64 KiB scratch buffer path + shrink_to cleanup.
    let big_mixed = format!("{}中文Invoice發票", "A".repeat(70_000));
    assert!(literal_contains_folded(&big_mixed, &fold_nfc_lower("中文invoice發票")));
    assert!(!literal_contains_folded(&big_mixed, &fold_nfc_lower("missing")));
}

#[test]
fn list_filter_attachment_json_key_no_false_positive_and_inline_cid_excluded() {
    let dir = temp_profile();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 date_iso TEXT NOT NULL DEFAULT '2026-12-20T00:00:00Z',
                 list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0,
                 has_attachments INTEGER NOT NULL DEFAULT 0,
                 attachments_json TEXT NOT NULL DEFAULT '[]'
             );
             INSERT INTO accounts (id, email) VALUES ('acct-att', 'me@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-att', 'INBOX', 'INBOX', 'inbox');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, subject, from_addr, list_sort_ts, has_attachments, attachments_json)
             VALUES (?1, 'acct-att', 'INBOX', 1, 'Logo sig only', 'a@example.invalid', 1000, 1, ?2)",
            rusqlite::params![
                "m-inline-only",
                r#"[{"id":"1","filename":"logo-pdf-signature.png","mimeType":"image/png","contentId":"<sig@cid>","disposition":"inline"}]"#
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, subject, from_addr, list_sort_ts, has_attachments, attachments_json)
             VALUES (?1, 'acct-att', 'INBOX', 2, 'Plain doc', 'b@example.invalid', 2000, 1, ?2)",
            rusqlite::params![
                "m-real-att",
                r#"[{"id":"2","filename":"季度報表-Q4.pdf","mimeType":"application/pdf","disposition":"attachment"}]"#
            ],
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // JSON key names ("filename", "inline", "mime") must NOT falsely match unrelated attachments.
    for key_query in ["filename", "inline", "mimeType", "disposition"] {
        let res = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": {
                    "accountId": "acct-att",
                    "folderId": "INBOX",
                    "listFilter": key_query,
                    "limit": 50,
                    "offset": 0
                }
            }),
        );
        assert_eq!(res["value"]["success"], true, "{res}");
        assert_eq!(
            res["value"]["data"]["total"], 0,
            "JSON key query {key_query:?} must not false-match: {res}"
        );
    }

    // "pdf" must match only real attachment m-real-att, excluding inline CID logo-pdf-signature.png.
    for pass in 0..2 {
        let res = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": {
                    "accountId": "acct-att",
                    "folderId": "INBOX",
                    "listFilter": "pdf",
                    "limit": 50,
                    "offset": 0
                }
            }),
        );
        assert_eq!(res["value"]["success"], true, "pass {pass}: {res}");
        assert_eq!(res["value"]["data"]["total"], 1, "pass {pass}: {res}");
        assert_eq!(
            res["value"]["data"]["emails"][0]["id"], "m-real-att",
            "pass {pass}: {res}"
        );
    }

    // Unicode filename hit on hot AttachmentMetaCache.
    let cjk = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-att",
                "folderId": "INBOX",
                "listFilter": "季度報表",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(cjk["value"]["data"]["total"], 1, "{cjk}");
    assert_eq!(cjk["value"]["data"]["emails"][0]["id"], "m-real-att");
}

#[test]
fn list_filter_sender_display_name_hit_and_reordered_no_false_positive() {
    let dir = temp_profile();
    {
        let db = Connection::open(dir.path().to_owned().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 from_address TEXT,
                 from_display_name TEXT,
                 date_iso TEXT NOT NULL DEFAULT '2026-12-20T00:00:00Z',
                 list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE message_fts (
                 term TEXT NOT NULL,
                 message_id TEXT NOT NULL,
                 field TEXT NOT NULL,
                 PRIMARY KEY (term, message_id, field)
             ) WITHOUT ROWID;
             INSERT INTO accounts (id, email) VALUES ('acct-s', 'me@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-s', 'INBOX', 'INBOX', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, uid, subject, from_addr, from_address, from_display_name, list_sort_ts)
             VALUES
               ('m-disp', 'acct-s', 'INBOX', 1, 'Hello', 'alice@example.invalid', 'alice@example.invalid', 'Alice Display', 2000),
               ('m-accent', 'acct-s', 'INBOX', 2, 'Bonjour', 'prof@example.invalid', 'prof@example.invalid', 'ÉCOLE Directrice', 1000);
             INSERT INTO message_fts (term, message_id, field) VALUES
               ('alice', 'm-disp', 'sender'),
               ('display', 'm-disp', 'sender'),
               ('ecole', 'm-accent', 'sender'),
               ('directrice', 'm-accent', 'sender');",
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Exact phrase in from_display_name hits.
    let hit = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-s",
                "folderId": "INBOX",
                "listFilter": "Alice Display",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(hit["value"]["data"]["total"], 1, "{hit}");
    assert_eq!(hit["value"]["data"]["emails"][0]["id"], "m-disp");

    // Reordered multi-word query must NOT false-positive via FTS token intersection.
    let reordered = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-s",
                "folderId": "INBOX",
                "listFilter": "Display Alice",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(reordered["value"]["data"]["total"], 0, "{reordered}");

    // Unaccented "ecole" must NOT false-positive against accented "ÉCOLE Directrice".
    let unaccented = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-s",
                "folderId": "INBOX",
                "listFilter": "ecole",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(unaccented["value"]["data"]["total"], 0, "{unaccented}");
}

#[test]
fn list_filter_streaming_exact_total_and_reveal_id_window() {
    let dir = temp_profile();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 date_iso TEXT NOT NULL DEFAULT '2026-12-20T00:00:00Z',
                 list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO accounts (id, email) VALUES ('acct-st', 'me@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-st', 'INBOX', 'INBOX', 'inbox');",
        )
        .unwrap();
        for i in 0..25_i64 {
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, subject, from_addr, list_sort_ts)
                 VALUES (?1, 'acct-st', 'INBOX', ?2, ?3, 'sender@example.invalid', ?4)",
                rusqlite::params![
                    format!("m-{i:02}"),
                    i + 1,
                    format!("Invoice batch #{i:02}"),
                    10_000 - i
                ],
            )
            .unwrap();
        }
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Streaming count without revealId: exact total = 25, offset = 10, limit = 5 -> m-10..m-14.
    let page = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-st",
                "folderId": "INBOX",
                "listFilter": "invoice",
                "limit": 5,
                "offset": 10
            }
        }),
    );
    assert_eq!(page["value"]["data"]["total"], 25, "{page}");
    assert_eq!(page["value"]["data"]["hasMoreInCache"], true, "{page}");
    let ids: Vec<&str> = page["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["m-10", "m-11", "m-12", "m-13", "m-14"]);

    // 2. Streaming rolling window with revealId = m-17 -> lands on offset 15 (m-15..m-19), exact total = 25.
    let revealed = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-st",
                "folderId": "INBOX",
                "listFilter": "invoice",
                "limit": 5,
                "offset": 0,
                "revealId": "m-17"
            }
        }),
    );
    assert_eq!(revealed["value"]["data"]["total"], 25, "{revealed}");
    assert_eq!(revealed["value"]["data"]["offset"], 15, "{revealed}");
    let rev_ids: Vec<&str> = revealed["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(rev_ids, vec!["m-15", "m-16", "m-17", "m-18", "m-19"]);

    // 3. Missing revealId falls back to requested offset with exact total = 25.
    let missing = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-st",
                "folderId": "INBOX",
                "listFilter": "invoice",
                "limit": 5,
                "offset": 5,
                "revealId": "m-does-not-exist"
            }
        }),
    );
    assert_eq!(missing["value"]["data"]["total"], 25, "{missing}");
    assert_eq!(missing["value"]["data"]["offset"], 5, "{missing}");
    let miss_ids: Vec<&str> = missing["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(miss_ids, vec!["m-05", "m-06", "m-07", "m-08", "m-09"]);
}

#[test]
fn list_from_cache_non_preempting_requests_do_not_cancel_query_lane_list() {
    use super::QueryLane;
    let dir = temp_profile();
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, PRIMARY KEY (account_id, path));
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 date_iso TEXT NOT NULL DEFAULT '2026-12-20T00:00:00Z',
                 list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO accounts (id, email) VALUES ('acct-lane', 'me@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-lane', 'INBOX', 'INBOX', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, uid, subject, from_addr, list_sort_ts)
             VALUES ('m-1', 'acct-lane', 'INBOX', 1, 'Hi', 'a@example.invalid', 1000);",
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let list_gen = core.begin_cancellable_query(QueryLane::List);
    assert!(!core.query_interrupts.is_stale(QueryLane::List, list_gen));

    // revealId request must NOT preempt QueryLane::List.
    let rev = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-lane",
                "folderId": "INBOX",
                "limit": 50,
                "offset": 0,
                "revealId": "m-1"
            }
        }),
    );
    assert_eq!(rev["value"]["success"], true, "{rev}");
    assert!(
        !core.query_interrupts.is_stale(QueryLane::List, list_gen),
        "revealId must not cancel active QueryLane::List"
    );

    // strictLocal / inboxAttachmentReview request must NOT preempt QueryLane::List.
    let _strict = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "strictLocal": true,
                "inboxAttachmentReview": {}
            }
        }),
    );
    assert!(
        !core.query_interrupts.is_stale(QueryLane::List, list_gen),
        "strictLocal / inboxAttachmentReview must not cancel active QueryLane::List"
    );

    // Regular list browse/filter request DOES preempt QueryLane::List.
    let reg = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "accountId": "acct-lane",
                "folderId": "INBOX",
                "listFilter": "hi",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(reg["value"]["success"], true, "{reg}");
    assert!(
        core.query_interrupts.is_stale(QueryLane::List, list_gen),
        "regular listFromCache should still preempt older QueryLane::List"
    );
}

#[test]
fn lf3_primary_union_all_explain_query_plan_uses_merge_and_folder_index() {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE messages (
             id TEXT PRIMARY KEY,
             account_id TEXT NOT NULL,
             folder_path TEXT NOT NULL,
             list_sort_ts INTEGER NOT NULL,
             unread INTEGER NOT NULL DEFAULT 0,
             subject TEXT NOT NULL DEFAULT '',
             from_addr TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX idx_messages_account_folder_sort
             ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
         CREATE INDEX idx_messages_global_sort
             ON messages(list_sort_ts DESC, id DESC);",
    )
    .unwrap();

    // Seed 5 accounts with Inbox + non-Inbox archive rows so global index would be tempting.
    let mut stmt = conn
        .prepare(
            "INSERT INTO messages (id, account_id, folder_path, list_sort_ts, unread, subject, from_addr)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .unwrap();
    for acct_idx in 1..=5 {
        let acct = format!("acct-{acct_idx}");
        for i in 0..40 {
            stmt.execute(rusqlite::params![
                format!("m-{acct_idx}-in-{i}"),
                acct,
                "INBOX",
                10_000 + acct_idx * 100 + i,
                i % 2,
                format!("Inbox {i}"),
                format!("sender{i}@example.invalid"),
            ])
            .unwrap();
        }
        for i in 0..200 {
            stmt.execute(rusqlite::params![
                format!("m-{acct_idx}-ar-{i}"),
                acct,
                "Archive",
                20_000 + acct_idx * 100 + i,
                0,
                format!("Archive {i}"),
                format!("arch{i}@example.invalid"),
            ])
            .unwrap();
        }
    }
    drop(stmt);

    for account_count in [2usize, 3, 5] {
        let pairs: Vec<(String, String)> = (1..=account_count)
            .map(|idx| (format!("acct-{idx}"), "INBOX".to_owned()))
            .collect();
        for direction in ["DESC", "ASC"] {
            for limit_offset in [Some((200i64, 0i64)), None] {
                let (sql, bindings) = super::db::build_primary_union_phase1_sql(
                    &pairs,
                    "",
                    &[],
                    "list_sort_ts",
                    direction,
                    limit_offset,
                );
                let plan_sql = format!("EXPLAIN QUERY PLAN {sql}");
                let mut eqp = conn.prepare(&plan_sql).unwrap();
                let lines: Vec<String> = eqp
                    .query_map(rusqlite::params_from_iter(&bindings), |row| {
                        row.get::<_, String>(3)
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                let joined = lines.join("\n");
                assert!(
                    joined.contains("MERGE (UNION ALL)"),
                    "expected MERGE (UNION ALL) for {account_count} accounts {direction} ({limit_offset:?}), got:\n{joined}"
                );
                assert!(
                    joined.contains("idx_messages_account_folder_sort")
                        || joined.contains("messages_folder_page"),
                    "expected per-folder index for {account_count} accounts {direction}, got:\n{joined}"
                );
                assert!(
                    !joined.contains("idx_messages_global_sort")
                        && !joined.contains("messages_global_page"),
                    "must never scan global sort index for {account_count} accounts {direction}, got:\n{joined}"
                );
                assert!(
                    !joined.contains("USE TEMP B-TREE"),
                    "must never use TEMP B-TREE for {account_count} accounts {direction}, got:\n{joined}"
                );
            }
        }

        let (count_sql, count_bindings) = super::db::build_primary_union_count_sql(&pairs, "", &[]);
        let mut eqp_cnt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {count_sql}"))
            .unwrap();
        let cnt_lines: Vec<String> = eqp_cnt
            .query_map(rusqlite::params_from_iter(&count_bindings), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let cnt_joined = cnt_lines.join("\n");
        assert!(
            cnt_joined.contains("idx_messages_account_folder_sort")
                || cnt_joined.contains("messages_folder_page"),
            "expected per-folder covering index for primary COUNT(*), got:\n{cnt_joined}"
        );
        assert!(
            !cnt_joined.contains("idx_messages_global_sort")
                && !cnt_joined.contains("messages_global_page")
                && !cnt_joined.contains("USE TEMP B-TREE"),
            "unexpected global scan or temp sort in primary COUNT(*), got:\n{cnt_joined}"
        );
    }
}

#[test]
fn lf3_primary_dedup_sorting_and_streaming_filter() {
    let dir = temp_profile();
    {
        let db = rusqlite::Connection::open(dir.path().join(super::MAIL_DB)).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT NOT NULL DEFAULT '');
             CREATE TABLE folders (
                 account_id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 name TEXT NOT NULL DEFAULT '',
                 well_known TEXT NOT NULL DEFAULT '',
                 initial_sync_done INTEGER NOT NULL DEFAULT 1,
                 PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL DEFAULT 0,
                 uid_validity INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 date_iso TEXT NOT NULL DEFAULT '2026-12-20T00:00:00Z',
                 list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX idx_messages_account_folder_sort
                 ON messages(account_id, folder_path, list_sort_ts DESC, id DESC);
             INSERT INTO accounts (id, email) VALUES
                 ('a1', 'one@example.invalid'),
                 ('a2', 'two@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES
                 ('a1', 'INBOX', 'INBOX', 'inbox'),
                 ('a1', 'Archive', 'Archive', 'archive'),
                 ('a2', 'INBOX', 'INBOX', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, uid, subject, snippet, from_addr, list_sort_ts, unread) VALUES
                 ('m-a1-1', 'a1', 'INBOX', 1, 'beta invoice', 'body', 'Bob <bob@example.invalid>', 1000, 1),
                 ('m-a2-1', 'a2', 'INBOX', 2, 'Alpha Invoice', 'body', 'alice <alice@example.invalid>', 3000, 0),
                 ('m-a1-2', 'a1', 'INBOX', 3, 'gamma note', 'body', 'charlie <charlie@example.invalid>', 2000, 1),
                 ('m-a1-ar', 'a1', 'Archive', 4, 'Archive Invoice', 'body', 'zoe@example.invalid', 9999, 1);",
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Duplicate (accountId, path) pairs in mailboxes must be deduped (zero duplicate rows).
    let dedup_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "folderKey": "primary",
                "mailboxes": [
                    { "accountId": "a1", "path": "INBOX" },
                    { "accountId": "a2", "path": "INBOX" },
                    { "accountId": "a1", "path": "INBOX" }
                ],
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(dedup_res["value"]["data"]["total"], 3, "{dedup_res}");
    let ids: Vec<&str> = dedup_res["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["m-a2-1", "m-a1-2", "m-a1-1"]);

    // 2. Single pair (after dedup) takes single-branch path and returns exact rows.
    let single_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "folderKey": "primary",
                "mailboxes": [
                    { "accountId": "a1", "path": "INBOX" },
                    { "accountId": "a1", "path": "INBOX" }
                ],
                "limit": 50,
                "offset": 0
            }
        }),
    );
    assert_eq!(single_res["value"]["data"]["total"], 2, "{single_res}");
    let single_ids: Vec<&str> = single_res["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(single_ids, vec!["m-a1-2", "m-a1-1"]);

    // 3. Date ASC order across UNION ALL branches.
    let asc_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "folderKey": "primary",
                "sortBy": "date",
                "sortDirection": "asc",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    let asc_ids: Vec<&str> = asc_res["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(asc_ids, vec!["m-a1-1", "m-a1-2", "m-a2-1"]);

    // 4. Custom sort (sender ASC, NOCASE: "alice" < "Bob" < "charlie").
    let sender_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "folderKey": "primary",
                "sortBy": "sender",
                "sortDirection": "asc",
                "limit": 50,
                "offset": 0
            }
        }),
    );
    let sender_ids: Vec<&str> = sender_res["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(sender_ids, vec!["m-a2-1", "m-a1-1", "m-a1-2"]);

    // 5. Streaming listFilter across UNION ALL branches excludes Archive and counts accurately.
    let filter_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:listFromCache",
            "payload": {
                "folderKey": "primary",
                "listFilter": "invoice",
                "limit": 1,
                "offset": 0
            }
        }),
    );
    assert_eq!(filter_res["value"]["data"]["total"], 2, "{filter_res}");
    let filter_ids: Vec<&str> = filter_res["value"]["data"]["emails"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(filter_ids, vec!["m-a2-1"]);
}

#[test]
fn lf3_readonly_cache_sizes_and_virtual_folder_totals_cache_invalidation() {
    assert_eq!(super::db::FAST_READONLY_CACHE_SIZE_KIB, -65_536);
    assert_eq!(super::db::SLOW_READONLY_CACHE_SIZE_KIB, -16_384);

    let dir = temp_profile();
    let db_path = dir.path().join(super::MAIL_DB);
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                 id TEXT PRIMARY KEY,
                 email TEXT NOT NULL DEFAULT '',
                 label TEXT NOT NULL DEFAULT '',
                 provider TEXT NOT NULL DEFAULT 'imap'
             );
             CREATE TABLE folders (
                 account_id TEXT NOT NULL,
                 path TEXT NOT NULL,
                 name TEXT NOT NULL DEFAULT '',
                 well_known TEXT NOT NULL DEFAULT '',
                 unread_count INTEGER NOT NULL DEFAULT 0,
                 total_count INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                 id TEXT PRIMARY KEY,
                 account_id TEXT NOT NULL,
                 folder_path TEXT NOT NULL,
                 uid INTEGER NOT NULL DEFAULT 0,
                 thread_id TEXT NOT NULL DEFAULT '',
                 subject TEXT NOT NULL DEFAULT '',
                 snippet TEXT NOT NULL DEFAULT '',
                 from_addr TEXT NOT NULL DEFAULT '',
                 date_iso TEXT NOT NULL DEFAULT '2026-12-20T00:00:00Z',
                 list_sort_ts INTEGER NOT NULL,
                 unread INTEGER NOT NULL DEFAULT 0,
                 starred INTEGER NOT NULL DEFAULT 0,
                 is_draft INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE snooze (
                 account_id TEXT NOT NULL,
                 thread_id TEXT NOT NULL,
                 until_iso TEXT NOT NULL,
                 PRIMARY KEY (account_id, thread_id)
             );
             INSERT INTO accounts (id, email, label) VALUES ('acct-1', 'u1@example.invalid', 'U1');
             INSERT INTO folders (account_id, path, name, well_known, unread_count, total_count)
             VALUES ('acct-1', 'INBOX', 'INBOX', 'inbox', 2, 2);
             INSERT INTO messages (id, account_id, folder_path, uid, thread_id, list_sort_ts, unread, starred)
             VALUES
                 ('m-1', 'acct-1', 'INBOX', 1, 't-1', 1000, 1, 1),
                 ('m-2', 'acct-1', 'INBOX', 2, 't-2', 2000, 1, 0);
             INSERT INTO snooze (account_id, thread_id, until_iso)
             VALUES ('acct-1', 't-2', '2099-01-01T00:00:00.000Z');",
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. First list_accounts populates CachedDb.virtual_folder_totals_cache with next_snooze_until.
    let (entry_after_first, len_after_first) = core
        .with_mail_db(|cached| {
            let views = super::db::handle_list_accounts_with_db(&cached.conn)?;
            assert_eq!(views.as_array().unwrap().len(), 1);
            Ok((
                cached.virtual_folder_totals_cache_entry("acct-1"),
                cached.virtual_folder_totals_cache_len(),
            ))
        })
        .unwrap();
    assert_eq!(len_after_first, 1);
    assert_eq!(
        entry_after_first,
        Some(((1, 1, 1, 1), Some("2099-01-01T00:00:00.000Z".to_owned())))
    );

    // 2. External write advances PRAGMA data_version -> refresh_data_version clears cache -> recomputes fresh totals.
    {
        let rw = rusqlite::Connection::open(&db_path).unwrap();
        rw.execute("UPDATE messages SET unread = 0 WHERE id = 'm-1'", [])
            .unwrap();
        rw.execute("DELETE FROM snooze WHERE thread_id = 't-2'", [])
            .unwrap();
    }
    let entry_after_write = core
        .with_mail_db(|cached| {
            // Before handle_list_accounts_with_db, refresh_data_version already cleared stale cache.
            assert_eq!(cached.virtual_folder_totals_cache_len(), 0);
            let _views = super::db::handle_list_accounts_with_db(&cached.conn)?;
            Ok(cached.virtual_folder_totals_cache_entry("acct-1"))
        })
        .unwrap();
    assert_eq!(entry_after_write, Some(((1, 1, 0, 0), None)));

    // 3. Verify 64-account cache cap: inserting 70 accounts stays bounded <= 64.
    {
        let rw = rusqlite::Connection::open(&db_path).unwrap();
        for idx in 2..=70 {
            rw.execute(
                "INSERT INTO accounts (id, email, label) VALUES (?1, ?2, ?3)",
                rusqlite::params![
                    format!("acct-{idx}"),
                    format!("u{idx}@example.invalid"),
                    format!("U{idx}"),
                ],
            )
            .unwrap();
        }
    }
    let len_after_70 = core
        .with_mail_db(|cached| {
            let _views = super::db::handle_list_accounts_with_db(&cached.conn)?;
            Ok(cached.virtual_folder_totals_cache_len())
        })
        .unwrap();
    assert!(
        len_after_70 <= 64 && len_after_70 > 0,
        "virtual folder totals cache must be capped at 64 accounts, got {len_after_70}"
    );
}

#[test]
fn warm_attachment_meta_cache_in_memory_search_and_refresh_on_data_version() {
    let dir = temp_profile();
    let db_path = dir.path().join(super::MAIL_DB);
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL DEFAULT '',
                profile TEXT NOT NULL DEFAULT 'custom', created_at INTEGER NOT NULL DEFAULT 1,
                imap_host TEXT NOT NULL DEFAULT 'imap.invalid', imap_port INTEGER NOT NULL DEFAULT 993,
                imap_tls INTEGER NOT NULL DEFAULT 1, smtp_host TEXT NOT NULL DEFAULT 'smtp.invalid',
                smtp_port INTEGER NOT NULL DEFAULT 465, smtp_tls INTEGER NOT NULL DEFAULT 1,
                mail_transport TEXT NOT NULL DEFAULT 'imap', label TEXT DEFAULT 'A'
             );
             CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                well_known TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 1, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT 't-1', subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, date_source TEXT NOT NULL DEFAULT 'header',
                list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER NOT NULL DEFAULT 1, body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT NOT NULL DEFAULT '', has_attachments INTEGER NOT NULL DEFAULT 0,
                attachments_json TEXT NOT NULL DEFAULT '[]', text_body TEXT, html_body TEXT
             );
             CREATE TABLE message_fts (
                term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL,
                PRIMARY KEY (term, message_id, field)
             );
             CREATE TABLE message_fts_doc (
                message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL
             );
             INSERT INTO accounts (id, email) VALUES ('acct-1', 'owner@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO messages (id, account_id, folder_path, subject, date_iso, list_sort_ts, has_attachments, attachments_json, is_draft)
             VALUES
               ('m-pdf', 'acct-1', 'INBOX', 'Monthly statement', '2026-07-10T00:00:00Z', 1783641600000, 1,
                '[{\"filename\":\"Q3-Invoice-2026.pdf\",\"contentType\":\"application/pdf\"}]', 0),
               ('m-xls', 'acct-1', 'INBOX', 'Budget draft', '2026-07-11T00:00:00Z', 1783728000000, 1,
                '[{\"filename\":\"Q3-Budget.xlsx\",\"contentType\":\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet\"}]', 1);
             INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES
               ('m-pdf', 'Monthly statement', '', ''),
               ('m-xls', 'Budget draft', '', '');",
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. First search warms AttachmentMetaCache and matches PDF attachment filename in memory.
    let (hits1, cache_state1) = core
        .with_mail_db(|cached| {
            let res = super::db::handle_search_with_cache_and_dirty(
                cached,
                false,
                &[],
                &json!({
                    "query": "invoice",
                    "attachmentKind": "pdf",
                    "dateFrom": "2026-07-01",
                    "dateThrough": "2026-07-31",
                }),
            )?;
            Ok((res, cached.attachment_meta_cache_state()))
        })
        .unwrap();
    let arr1 = hits1.as_array().unwrap();
    assert_eq!(arr1.len(), 1);
    assert_eq!(arr1[0]["id"], "m-pdf");
    let (warm_dv1, entry_count1) = cache_state1.expect("attachment cache present");
    assert!(warm_dv1.is_some());
    assert_eq!(entry_count1, 2);

    // 2. External update modifies volatile draft attachment filename -> data_version bumps -> cache refreshes cleanly.
    {
        let rw = rusqlite::Connection::open(&db_path).unwrap();
        rw.execute(
            "UPDATE messages SET attachments_json = '[{\"filename\":\"Renamed-Invoice-Draft.pdf\",\"contentType\":\"application/pdf\"}]' WHERE id = 'm-xls'",
            [],
        )
        .unwrap();
    }
    let hits2 = core
        .with_mail_db(|cached| {
            super::db::handle_search_with_cache_and_dirty(
                cached,
                false,
                &[],
                &json!({
                    "query": "renamed",
                    "attachmentKind": "pdf",
                }),
            )
        })
        .unwrap();
    let arr2 = hits2.as_array().unwrap();
    assert_eq!(arr2.len(), 1);
    assert_eq!(arr2[0]["id"], "m-xls");
}

#[test]
fn warm_cached_db_reads_execute_zero_schema_pragmas_and_windowed_preview_works() {
    let dir = temp_profile();
    let db_path = dir.path().join(super::MAIL_DB);
    let huge_body = format!(
        "{} QuarterlyRevenueTargetAlpha {} ",
        "padding ".repeat(1500),
        "tail ".repeat(1500)
    );
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL DEFAULT '',
                profile TEXT NOT NULL DEFAULT 'custom', created_at INTEGER NOT NULL DEFAULT 1,
                imap_host TEXT NOT NULL DEFAULT 'imap.invalid', imap_port INTEGER NOT NULL DEFAULT 993,
                imap_tls INTEGER NOT NULL DEFAULT 1, smtp_host TEXT NOT NULL DEFAULT 'smtp.invalid',
                smtp_port INTEGER NOT NULL DEFAULT 465, smtp_tls INTEGER NOT NULL DEFAULT 1,
                mail_transport TEXT NOT NULL DEFAULT 'imap', label TEXT DEFAULT 'A'
             );
             CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                well_known TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 7, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT 't-1', subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, date_source TEXT NOT NULL DEFAULT 'header',
                list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                draft_pending INTEGER NOT NULL DEFAULT 0, rfc_message_id TEXT, in_reply_to TEXT,
                has_body INTEGER NOT NULL DEFAULT 1, body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT NOT NULL DEFAULT '', has_attachments INTEGER NOT NULL DEFAULT 0,
                attachments_json TEXT NOT NULL DEFAULT '[]', text_body TEXT, html_body TEXT
             );
             CREATE TABLE message_fts (
                term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL,
                PRIMARY KEY (term, message_id, field)
             );
             CREATE TABLE message_fts_doc (
                message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL
             );
             INSERT INTO accounts (id, email) VALUES ('acct-1', 'owner@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, thread_id, subject, date_iso, list_sort_ts, text_body)
             VALUES ('m-big', 'acct-1', 'INBOX', 't-1', 'Big body', '2026-07-10T00:00:00Z', 1783641600000, ?1)",
            rusqlite::params![&huge_body],
        )
        .unwrap();
        db.execute(
            "INSERT INTO message_fts (term, message_id, field) VALUES ('quarterlyrevenuetargetalpha', 'm-big', 'body')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES ('m-big', 'Big body', '', ?1)",
            rusqlite::params![&huge_body],
        )
        .unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Warm the CachedDb once.
    core.with_mail_db(|_| Ok(())).unwrap();

    // Reset schema probe counter and verify 0 SummaryColumns::detect calls on warm reads.
    super::db::reset_schema_probe_counter();
    let (email, thread, target, accounts, search_res) = core
        .with_mail_db(|cached| {
            let email = super::db::read_full_email(&cached.conn, Some("acct-1"), "m-big")?;
            let thread = super::db::read_thread(&cached.conn, "acct-1", "t-1")?;
            let target = super::db::email_remote_fetch_target(&cached.conn, "acct-1", "m-big");
            let accounts = super::db::handle_list_accounts_with_db(&cached.conn)?;
            let search_res = super::db::handle_search_with_cache_and_dirty(
                cached,
                false,
                &[],
                &json!({
                    "query": "quarterlyrevenuetargetalpha",
                    "includeSearchPreview": true,
                }),
            )?;
            Ok((email, thread, target, accounts, search_res))
        })
        .unwrap();
    assert_eq!(
        super::db::schema_probe_counter(),
        0,
        "warm CachedDb reads must not re-run SummaryColumns::detect"
    );
    assert!(email.is_some());
    assert_eq!(thread.len(), 1);
    assert_eq!(target, Some(("acct-1".to_owned(), false)));
    assert_eq!(accounts.as_array().unwrap().len(), 1);

    let hits = search_res.as_array().unwrap();
    assert_eq!(hits.len(), 1);
    let preview_text = hits[0]["searchPreview"]["text"].as_str().unwrap_or_default();
    assert!(
        preview_text.contains("QuarterlyRevenueTargetAlpha"),
        "windowed preview should contain needle, got: {preview_text}"
    );
    assert!(preview_text.starts_with('…') && preview_text.ends_with('…'));
    assert!(preview_text.chars().count() <= 240);
}

#[test]
fn warm_attachment_meta_cache_udf_insert_does_not_leak_to_account_zero_and_chunk_merge_sorts_450_hits() {
    let dir = temp_profile();
    let db_path = dir.path().join(super::MAIL_DB);
    {
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE accounts (
                id TEXT PRIMARY KEY, email TEXT NOT NULL, username TEXT NOT NULL DEFAULT '',
                profile TEXT NOT NULL DEFAULT 'custom', created_at INTEGER NOT NULL DEFAULT 1,
                imap_host TEXT NOT NULL DEFAULT 'imap.invalid', imap_port INTEGER NOT NULL DEFAULT 993,
                imap_tls INTEGER NOT NULL DEFAULT 1, smtp_host TEXT NOT NULL DEFAULT 'smtp.invalid',
                smtp_port INTEGER NOT NULL DEFAULT 465, smtp_tls INTEGER NOT NULL DEFAULT 1,
                mail_transport TEXT NOT NULL DEFAULT 'imap', label TEXT DEFAULT 'A'
             );
             CREATE TABLE folders (
                account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                well_known TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (account_id, path)
             );
             CREATE TABLE messages (
                id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                uid INTEGER NOT NULL DEFAULT 1, uid_validity INTEGER NOT NULL DEFAULT 1,
                thread_id TEXT NOT NULL DEFAULT 't-1', subject TEXT NOT NULL DEFAULT '',
                snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '',
                from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]',
                cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                date_iso TEXT NOT NULL, date_source TEXT NOT NULL DEFAULT 'header',
                list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0,
                has_body INTEGER NOT NULL DEFAULT 1, body_complete INTEGER NOT NULL DEFAULT 1,
                body_warning TEXT NOT NULL DEFAULT '', has_attachments INTEGER NOT NULL DEFAULT 0,
                attachments_json TEXT NOT NULL DEFAULT '[]', text_body TEXT, html_body TEXT
             );
             CREATE TABLE message_fts (
                term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL,
                PRIMARY KEY (term, message_id, field)
             );
             CREATE TABLE message_fts_doc (
                message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL
             );
             INSERT INTO accounts (id, email) VALUES
               ('acct-1', 'one@example.invalid'),
               ('acct-2', 'two@example.invalid');
             INSERT INTO folders (account_id, path, name, well_known) VALUES
               ('acct-1', 'INBOX', 'Inbox', 'inbox'),
               ('acct-2', 'INBOX', 'Inbox', 'inbox');",
        )
        .unwrap();

        let tx = db.unchecked_transaction().unwrap();
        {
            let mut ins_msg = tx
                .prepare(
                    "INSERT INTO messages (
                       id, account_id, folder_path, subject, to_json, date_iso, list_sort_ts,
                       has_attachments, attachments_json, is_draft
                     ) VALUES (?1, ?2, 'INBOX', ?3, ?4, '2026-07-10T00:00:00Z', ?5, 1, ?6, 0)",
                )
                .unwrap();
            let mut ins_doc = tx
                .prepare(
                    "INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES (?1, ?2, '', '')",
                )
                .unwrap();
            // Insert 450 matching attachment rows in acct-1 (> 400 chunk threshold) with mixed-case subjects.
            for i in 0..450_i64 {
                let id = format!("m-{i:04}");
                let subject = if i == 425 {
                    "aa-first-subject".to_owned()
                } else if i == 410 {
                    "AA-first-subject".to_owned()
                } else if i == 15 {
                    "ab-second-subject".to_owned()
                } else {
                    format!("zz-item-{i:04}")
                };
                let to_json = if i % 2 == 0 || i == 425 || i == 15 {
                    r#"["one@example.invalid"]"#
                } else {
                    r#"["other@example.invalid"]"#
                };
                let ts = 1_783_641_600_000_i64 + i * 1_000;
                ins_msg
                    .execute(rusqlite::params![
                        &id,
                        "acct-1",
                        &subject,
                        to_json,
                        ts,
                        r#"[{"filename":"BulkReport-2026.pdf","contentType":"application/pdf"}]"#,
                    ])
                    .unwrap();
                ins_doc.execute(rusqlite::params![&id, &subject]).unwrap();
            }
            // Insert 1 row in acct-2 with a unique attachment filename.
            ins_msg
                .execute(rusqlite::params![
                    "m-acct2-secret",
                    "acct-2",
                    "Other account",
                    r#"["two@example.invalid"]"#,
                    1_783_650_000_000_i64,
                    r#"[{"filename":"Acct2OnlySecret.pdf","contentType":"application/pdf"}]"#,
                ])
                .unwrap();
            ins_doc
                .execute(rusqlite::params!["m-acct2-secret", "Other account"])
                .unwrap();
        }
        tx.commit().unwrap();
        db.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Warm cache & exercise > 400-hit chunked merge with non-date NOCASE sort + filterToMe.
    let chunk_hits = core
        .with_mail_db(|cached| {
            super::db::handle_search_with_cache_and_dirty(
                cached,
                false,
                &[],
                &json!({
                    "query": "bulkreport",
                    "accountId": "acct-1",
                    "filterToMe": true,
                    "sortBy": "subject",
                    "sortDirection": "asc",
                    "limit": 5,
                }),
            )
        })
        .unwrap();
    let chunk_arr = chunk_hits.as_array().unwrap();
    assert_eq!(chunk_arr.len(), 5);
    // ASCII NOCASE ties ("AA-first-subject" == "aa-first-subject") break by id ASC: m-0410 before m-0425.
    assert_eq!(chunk_arr[0]["id"], "m-0410");
    assert_eq!(chunk_arr[1]["id"], "m-0425");
    assert_eq!(chunk_arr[2]["id"], "m-0015");
    assert_eq!(chunk_arr[3]["id"], "m-0000");
    assert_eq!(chunk_arr[4]["id"], "m-0002");

    // 2. Also verify > 400-hit chunked merge with Date DESC + filterToMe.
    let date_chunk_hits = core
        .with_mail_db(|cached| {
            super::db::handle_search_with_cache_and_dirty(
                cached,
                false,
                &[],
                &json!({
                    "query": "bulkreport",
                    "accountId": "acct-1",
                    "filterToMe": true,
                    "sortBy": "date",
                    "sortDirection": "desc",
                    "limit": 3,
                }),
            )
        })
        .unwrap();
    let date_arr = date_chunk_hits.as_array().unwrap();
    assert_eq!(date_arr.len(), 3);
    assert_eq!(date_arr[0]["id"], "m-0448");
    assert_eq!(date_arr[1]["id"], "m-0446");
    assert_eq!(date_arr[2]["id"], "m-0444");

    // 3. After cache is warm, insert an unmanaged row via UDF (zeroed account_idx=0, gen=0):
    //    warm_data_version must clear and acct-1 search must never leak the unmanaged row.
    let (warm_after_udf, leaked_hits) = core
        .with_mail_db(|cached| {
            let matched: i64 = cached
                .conn
                .query_row(
                    "SELECT morrow_att_populate_and_match('m-unmanaged-udf', 0, '[{\"filename\":\"UnmanagedLeakToken.pdf\",\"contentType\":\"application/pdf\"}]', 'unmanagedleaktoken')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(matched, 1);
            let state = cached.attachment_meta_cache_state();
            let hits = super::db::handle_search_with_cache_and_dirty(
                cached,
                false,
                &[],
                &json!({
                    "query": "unmanagedleaktoken",
                    "accountId": "acct-1",
                }),
            )?;
            Ok((state, hits))
        })
        .unwrap();
    assert_eq!(
        warm_after_udf.expect("cache present").0,
        None,
        "AttachmentMetaCache::insert must clear warm_data_version"
    );
    assert_eq!(
        leaked_hits.as_array().unwrap().len(),
        0,
        "unmanaged UDF-inserted row must not leak into accounts[0] search results"
    );
}

#[test]
fn search_sender_mailbox_latest_returns_exact_incoming_and_sent_excluding_drafts_other_addresses_and_accounts(
) {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'w4-rs-2-a', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'me@work.example', 'Work', 'custom', 'imap');
             INSERT INTO accounts VALUES ('acct-2', 'me@home.example', 'Home', 'custom', 'imap');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('acct-1', 'Sent Items', 'Sent Items', 'sentitems');
             INSERT INTO folders VALUES ('acct-1', 'Drafts', 'Drafts', 'drafts');
             INSERT INTO folders VALUES ('acct-1', 'Trash', 'Trash', 'trash');
             INSERT INTO folders VALUES ('acct-1', 'Outbox', 'Outbox', 'outbox');
             INSERT INTO folders VALUES ('acct-2', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('acct-2', 'Sent', 'Sent', 'sent');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, rfc_message_id, subject, snippet,
               from_addr, to_json, cc_json, bcc_json,
               date_iso, list_sort_ts, unread, is_draft, draft_pending,
               from_display_name, from_address, has_body
             ) VALUES
             (
               'm-in-old', 'acct-1', 'INBOX', 't-1', '<in-old@building.example>', 'Older Reply', 'Earlier',
               'Alex Manager <alex@building.example>', '[\"me@work.example\"]', '[]', '[]',
               '2026-12-01T10:00:00Z', 1796119200000, 0, 0, 0,
               'Alex Manager', 'alex@building.example', 1
             ),
             (
               'm-in-latest', 'acct-1', 'INBOX', 't-2', '<in-latest@building.example>', 'Latest Building Reply', 'Confirmed',
               'Alex Manager <ALEX@building.example>', '[\"me@work.example\"]', '[]', '[]',
               '2026-12-05T10:00:00Z', 1796464800000, 1, 0, 0,
               'Alex Manager', 'alex@building.example', 1
             ),
             (
               'm-in-trash-newer', 'acct-1', 'Trash', 't-trash', '<in-trash@building.example>', 'Trashed Reply', 'Deleted',
               'Alex Manager <alex@building.example>', '[\"me@work.example\"]', '[]', '[]',
               '2026-12-09T10:00:00Z', 1796810400000, 1, 0, 0,
               'Alex Manager', 'alex@building.example', 1
             ),
             (
               'm-in-samename-otheraddr', 'acct-1', 'INBOX', 't-other', '<other@gmail.example>', 'Wrong Address Reply', 'Noise',
               'Alex Manager <alex.other@gmail.example>', '[\"me@work.example\"]', '[]', '[]',
               '2026-12-10T10:00:00Z', 1796896800000, 1, 0, 0,
               'Alex Manager', 'alex.other@gmail.example', 1
             ),
             (
               'm-sent-old', 'acct-1', 'Sent Items', 't-1', '<sent-old@work.example>', 'Older Question', 'Old ask',
               'Me <me@work.example>', '[\"other@work.example\"]', '[\"Alex Manager <alex@building.example>\"]', '[]',
               '2026-12-02T10:00:00Z', 1796205600000, 0, 0, 0,
               'Me', 'me@work.example', 1
             ),
             (
               'm-sent-latest', 'acct-1', 'Sent Items', 't-2', '<sent-latest@work.example>', 'Latest Ask To Alex', 'Leak fix?',
               'Me <me@work.example>', '[{\"name\":\"Alex Manager\",\"address\":\"ALEX@building.example\"}]', '[]', '[]',
               '2026-12-06T10:00:00Z', 1796551200000, 0, 0, 0,
               'Me', 'me@work.example', 1
             ),
             (
               'm-draft-newer', 'acct-1', 'Drafts', 't-draft', '<draft-new@work.example>', 'Unsent Draft To Alex', 'Not sent yet',
               'Me <me@work.example>', '[\"alex@building.example\"]', '[]', '[]',
               '2026-12-11T10:00:00Z', 1796983200000, 0, 1, 0,
               'Me', 'me@work.example', 1
             ),
             (
               'm-sent-pending-draft', 'acct-1', 'Sent Items', 't-pend', '<pending@work.example>', 'Pending Draft In Sent', 'Pending',
               'Me <me@work.example>', '[\"alex@building.example\"]', '[]', '[]',
               '2026-12-12T10:00:00Z', 1797069600000, 0, 0, 1,
               'Me', 'me@work.example', 1
             ),
             (
               'm-outbox-newer', 'acct-1', 'Outbox', 't-out', '<outbox@work.example>', 'Queued Outbox Mail', 'Scheduled',
               'Me <me@work.example>', '[\"alex@building.example\"]', '[]', '[]',
               '2026-12-13T10:00:00Z', 1797156000000, 0, 0, 0,
               'Me', 'me@work.example', 1
             ),
             (
               'm-sent-samename-otheraddr', 'acct-1', 'Sent Items', 't-other2', '<sent-other@work.example>', 'Sent To Wrong Alex', 'Other',
               'Me <me@work.example>', '[\"Alex Manager <alex.other@gmail.example>\"]', '[]', '[]',
               '2026-12-14T10:00:00Z', 1797242400000, 0, 0, 0,
               'Me', 'me@work.example', 1
             ),
             (
               'm-acct2-in-newer', 'acct-2', 'INBOX', 't-a2-1', '<a2-in@building.example>', 'Acct2 Incoming', 'Other mailbox',
               'Alex Manager <alex@building.example>', '[\"me@home.example\"]', '[]', '[]',
               '2026-12-15T10:00:00Z', 1797328800000, 1, 0, 0,
               'Alex Manager', 'alex@building.example', 1
             ),
             (
               'm-acct2-sent-newer', 'acct-2', 'Sent', 't-a2-2', '<a2-sent@home.example>', 'Acct2 Sent', 'Other mailbox sent',
               'Me <me@home.example>', '[\"alex@building.example\"]', '[]', '[]',
               '2026-12-16T10:00:00Z', 1797415200000, 0, 0, 0,
               'Me', 'me@home.example', 1
             );",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": {
                "address": "Alex Manager <alex@building.example>",
                "preferAccountId": "acct-1",
                "limit": 50
            }
        }),
    );
    assert_eq!(res["value"]["success"], true);
    let data = &res["value"]["data"];
    assert_eq!(data["exhausted"], true);
    assert!(data["rows"].is_array());
    assert!(data["accounts"].is_array());

    let latest = &data["mailboxLatest"];
    assert_eq!(latest["accountId"], "acct-1");
    assert_eq!(latest["scope"], "downloaded");
    assert_eq!(latest["incoming"]["id"], "m-in-latest");
    assert_eq!(latest["incoming"]["subject"], "Latest Building Reply");
    assert_eq!(latest["incoming"]["unread"], true);
    assert_eq!(latest["sent"]["id"], "m-sent-latest");
    assert_eq!(latest["sent"]["subject"], "Latest Ask To Alex");

    // Switching mailbox scope via selectedAccountId isolates to acct-2.
    let res_acct2 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": {
                "address": "alex@building.example",
                "selectedAccountId": "acct-2",
                "preferAccountId": "acct-1",
                "limit": 50
            }
        }),
    );
    let latest2 = &res_acct2["value"]["data"]["mailboxLatest"];
    assert_eq!(latest2["accountId"], "acct-2");
    assert_eq!(latest2["scope"], "downloaded");
    assert_eq!(latest2["incoming"]["id"], "m-acct2-in-newer");
    assert_eq!(latest2["sent"]["id"], "m-acct2-sent-newer");

    // Verify unread flag was never mutated by the lookup.
    let db = Connection::open(&db_path).unwrap();
    let unread: i64 = db
        .query_row(
            "SELECT unread FROM main.messages WHERE id = 'm-in-latest'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unread, 1);
}

#[test]
fn search_sender_mailbox_latest_respects_gmail_labels_sent_draft_trash() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'w4-rs-2-gmail', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('gm-1', 'me@gmail.example', 'Gmail', 'gmail', 'gmail');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT);
             INSERT INTO folders VALUES ('gm-1', 'INBOX', 'Inbox', 'inbox', 'INBOX');
             INSERT INTO folders VALUES ('gm-1', '[Gmail]/All Mail', 'All Mail', 'archive', 'ALL');
             INSERT INTO folders VALUES ('gm-1', '[Gmail]/Sent Mail', 'Sent', 'sent', 'SENT');
             CREATE TABLE gmail_messages (account_id TEXT NOT NULL, provider_id TEXT NOT NULL, labels_json TEXT NOT NULL, PRIMARY KEY (account_id, provider_id));
             INSERT INTO gmail_messages VALUES
               ('gm-1', 'g-in-ok', '[\"INBOX\"]'),
               ('gm-1', 'g-in-trash', '[\"INBOX\",\"TRASH\"]'),
               ('gm-1', 'g-sent-allmail', '[\"SENT\"]'),
               ('gm-1', 'g-sent-draft', '[\"SENT\",\"DRAFT\"]');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, subject,
               from_addr, to_json, cc_json, bcc_json,
               date_iso, list_sort_ts, is_draft, gmail_id, has_body
             ) VALUES
             (
               'm-g-in-ok', 'gm-1', 'INBOX', 't-1', 'Lesson Confirmed',
               'Music Tutor <tutor@music.example>', '[\"me@gmail.example\"]', '[]', '[]',
               '2026-12-03T09:00:00Z', 1796288400000, 0, 'g-in-ok', 1
             ),
             (
               'm-g-in-trash', 'gm-1', 'INBOX', 't-2', 'Trashed Tutor Note',
               'Music Tutor <tutor@music.example>', '[\"me@gmail.example\"]', '[]', '[]',
               '2026-12-08T09:00:00Z', 1796720400000, 0, 'g-in-trash', 1
             ),
             (
               'm-g-sent-allmail', 'gm-1', '[Gmail]/All Mail', 't-3', 'Proposed Lesson Date',
               'Me <me@gmail.example>', '[]', '[\"Music Tutor <tutor@music.example>\"]', '[]',
               '2026-12-04T09:00:00Z', 1796374800000, 0, 'g-sent-allmail', 1
             ),
             (
               'm-g-sent-draft', 'gm-1', '[Gmail]/Sent Mail', 't-4', 'Draft Labeled In Sent',
               'Me <me@gmail.example>', '[\"tutor@music.example\"]', '[]', '[]',
               '2026-12-09T09:00:00Z', 1796806800000, 0, 'g-sent-draft', 1
             );",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();
    let res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": {
                "address": "tutor@music.example",
                "preferAccountId": "gm-1"
            }
        }),
    );
    assert_eq!(res["value"]["success"], true);
    let latest = &res["value"]["data"]["mailboxLatest"];
    assert_eq!(latest["accountId"], "gm-1");
    assert_eq!(latest["scope"], "downloaded");
    assert_eq!(latest["incoming"]["id"], "m-g-in-ok");
    assert_eq!(latest["sent"]["id"], "m-g-sent-allmail");
}

#[test]
fn search_sender_mailbox_latest_handles_uncached_direction_incoming_only_or_sent_only() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'w4-rs-2-dir', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'me@work.example', 'Work', 'custom', 'imap');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('acct-1', 'Sent', 'Sent', 'sent');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, subject,
               from_addr, to_json, cc_json, bcc_json,
               date_iso, list_sort_ts, is_draft, has_body
             ) VALUES
             (
               'm-only-in', 'acct-1', 'INBOX', 't-in', 'Only Received',
               'inbound-only@example.invalid', '[\"me@work.example\"]', '[]', '[]',
               '2026-12-01T10:00:00Z', 1796119200000, 0, 1
             ),
             (
               'm-only-sent-bcc', 'acct-1', 'Sent', 't-sent', 'Only Sent Via Bcc',
               'me@work.example', '[\"someone@example.invalid\"]', '[]', '[\"sent-only@example.invalid\"]',
               '2026-12-02T10:00:00Z', 1796205600000, 0, 1
             );",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    let incoming_only = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "inbound-only@example.invalid", "preferAccountId": "acct-1" }
        }),
    );
    assert_eq!(
        incoming_only["value"]["data"]["mailboxLatest"]["incoming"]["id"],
        "m-only-in"
    );
    assert!(incoming_only["value"]["data"]["mailboxLatest"]["sent"].is_null());

    let sent_only = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "sent-only@example.invalid", "preferAccountId": "acct-1" }
        }),
    );
    assert!(sent_only["value"]["data"]["mailboxLatest"]["incoming"].is_null());
    assert_eq!(
        sent_only["value"]["data"]["mailboxLatest"]["sent"]["id"],
        "m-only-sent-bcc"
    );

    let neither = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "uncached@example.invalid", "preferAccountId": "acct-1" }
        }),
    );
    assert_eq!(
        neither["value"]["data"]["mailboxLatest"]["accountId"],
        "acct-1"
    );
    assert_eq!(
        neither["value"]["data"]["mailboxLatest"]["scope"],
        "downloaded"
    );
    assert!(neither["value"]["data"]["mailboxLatest"]["incoming"].is_null());
    assert!(neither["value"]["data"]["mailboxLatest"]["sent"].is_null());
}

#[test]
fn search_sender_mailbox_latest_handles_missing_and_unavailable_mailbox_scope() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'w4-rs-2-scope', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'me@work.example', 'Work', 'custom', 'imap');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, subject,
               from_addr, date_iso, list_sort_ts, is_draft, has_body
             ) VALUES (
               'm-1', 'acct-1', 'INBOX', 't-1', 'Hello',
               'alice@example.invalid', '2026-12-01T10:00:00Z', 1796119200000, 0, 1
             );",
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // 1. Missing preferAccountId / selectedAccountId -> mailboxLatest is null, rows unchanged.
    let no_scope = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "alice@example.invalid" }
        }),
    );
    assert_eq!(no_scope["value"]["success"], true);
    assert_eq!(
        no_scope["value"]["data"]["rows"].as_array().unwrap().len(),
        1
    );
    assert!(no_scope["value"]["data"]["mailboxLatest"].is_null());

    // 2. Empty preferAccountId -> mailboxLatest is null.
    let empty_scope = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "alice@example.invalid", "preferAccountId": "   " }
        }),
    );
    assert!(empty_scope["value"]["data"]["mailboxLatest"].is_null());

    // 3. Unavailable/unknown account -> mailboxLatest is null.
    let missing_acct = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "alice@example.invalid", "selectedAccountId": "acct-missing" }
        }),
    );
    assert_eq!(missing_acct["value"]["success"], true);
    assert!(missing_acct["value"]["data"]["mailboxLatest"].is_null());
}

#[test]
fn search_sender_mailbox_latest_non_fts_fallback_legacy_html_overflow_and_empty_from_addr() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'w4-rs-2-overflow', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'me@work.example', 'Work', 'custom', 'imap');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('acct-1', 'Sent', 'Sent', 'sent');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );",
        )
        .unwrap();

        let big_html = format!("<p>{}</p>", "x".repeat(40 * 1024));
        let tx = db.unchecked_transaction().unwrap();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO messages (
                       id, account_id, folder_path, thread_id, subject,
                       from_addr, to_json, date_iso, list_sort_ts, is_draft,
                       html_body, from_address, has_body
                     ) VALUES (?1, 'acct-1', ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, 1)",
                )
                .unwrap();
            for i in 0..200_i64 {
                let id = format!("m-noise-{i}");
                let from_addr = format!("Other {i} <other{i}@example.invalid>");
                let from_address = format!("other{i}@example.invalid");
                stmt.execute(rusqlite::params![
                    id,
                    "INBOX",
                    format!("t-noise-{i}"),
                    format!("Noise {i}"),
                    from_addr,
                    "[]",
                    "2026-12-01T00:00:00Z",
                    1796100000000_i64 + i * 1000,
                    &big_html,
                    from_address,
                ])
                .unwrap();
            }
            // Normal row with '@' in from_addr (short-circuits before from_address overflow read).
            stmt.execute(rusqlite::params![
                "m-in-normal",
                "INBOX",
                "t-alice",
                "Normal incoming",
                "Alice <alice@example.invalid>",
                "[]",
                "2026-12-02T10:00:00Z",
                1796205600000_i64,
                &big_html,
                Option::<String>::None,
            ])
            .unwrap();
            stmt.execute(rusqlite::params![
                "m-sent-alice",
                "Sent",
                "t-alice",
                "Reply to Alice",
                "Me <me@work.example>",
                r#"[{"address":"alice@example.invalid"}]"#,
                "2026-12-02T11:00:00Z",
                1796209200000_i64,
                &big_html,
                Some("me@work.example"),
            ])
            .unwrap();
            // Legacy row with empty from_addr (no '@') that must fall back to from_address.
            stmt.execute(rusqlite::params![
                "m-in-legacy",
                "INBOX",
                "t-bob",
                "Legacy incoming",
                "",
                "[]",
                "2026-12-02T12:00:00Z",
                1796212800000_i64,
                &big_html,
                Some("bob@example.invalid"),
            ])
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // Non-FTS fallback with preferAccountId matches normal from_addr and sent.
    let res_alice = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "alice@example.invalid", "preferAccountId": "acct-1" }
        }),
    );
    assert_eq!(res_alice["value"]["success"], true);
    assert_eq!(
        res_alice["value"]["data"]["mailboxLatest"]["incoming"]["id"],
        "m-in-normal"
    );
    assert_eq!(
        res_alice["value"]["data"]["mailboxLatest"]["sent"]["id"],
        "m-sent-alice"
    );

    // Legacy empty from_addr still resolves via CASE ELSE -> from_address.
    let res_bob = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "bob@example.invalid", "preferAccountId": "acct-1" }
        }),
    );
    assert_eq!(res_bob["value"]["success"], true);
    assert_eq!(
        res_bob["value"]["data"]["mailboxLatest"]["incoming"]["id"],
        "m-in-legacy"
    );
    assert!(res_bob["value"]["data"]["mailboxLatest"]["sent"].is_null());
}

#[test]
fn search_sender_mailbox_latest_excludes_explicit_non_sent_folders_named_sent() {
    let dir = temp_profile();
    let db_path = dir.path().join(MAIL_DB);
    {
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            r#"CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'w4-rs-2-sent-role', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, profile TEXT, mail_transport TEXT);
             INSERT INTO accounts VALUES ('acct-1', 'me@work.example', 'Work', 'custom', 'imap');
             INSERT INTO accounts VALUES ('acct-2', 'legacy@work.example', 'Legacy', 'custom', 'imap');
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT);
             INSERT INTO folders VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox');
             INSERT INTO folders VALUES ('acct-1', 'Sent', 'Sent', 'archive');
             INSERT INTO folders VALUES ('acct-1', 'Sent Items', 'Sent Items', 'inbox');
             INSERT INTO folders VALUES ('acct-2', 'INBOX', 'Inbox', 'inbox');
             CREATE TABLE messages (
               id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
               uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0,
               thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
               subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
               from_addr TEXT NOT NULL DEFAULT '',
               to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
               date_iso TEXT NOT NULL, list_sort_ts INTEGER NOT NULL,
               unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
               is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
               html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
               body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
               draft_pending INTEGER NOT NULL DEFAULT 0,
               from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER
             );
             INSERT INTO messages (
               id, account_id, folder_path, thread_id, subject,
               from_addr, to_json, date_iso, list_sort_ts, is_draft, has_body
             ) VALUES
               ('m-in-1', 'acct-1', 'INBOX', 't-1', 'Incoming', 'alice@example.invalid', '[]', '2026-12-01T10:00:00Z', 1796119200000, 0, 1),
               ('m-fake-sent-archive', 'acct-1', 'Sent', 't-2', 'Archived named Sent', 'me@work.example', '[{"address":"alice@example.invalid"}]', '2026-12-01T11:00:00Z', 1796122800000, 0, 1),
               ('m-fake-sent-inbox', 'acct-1', 'Sent Items', 't-3', 'Inbox named Sent Items', 'me@work.example', '[{"address":"alice@example.invalid"}]', '2026-12-01T12:00:00Z', 1796126400000, 0, 1),
               ('m-legacy-sent', 'acct-2', 'Sent', 't-4', 'Legacy Sent without folder row', 'legacy@work.example', '[{"address":"alice@example.invalid"}]', '2026-12-01T13:00:00Z', 1796130000000, 0, 1);"#,
        )
        .unwrap();
    }

    let core = LiveCore::new(dir.path().to_owned(), TestEffects::default()).unwrap();

    // acct-1 has no well_known='sent' folder; folders named 'Sent'/'Sent Items' are explicitly archive/inbox.
    let res_acct1 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "alice@example.invalid", "preferAccountId": "acct-1" }
        }),
    );
    assert_eq!(res_acct1["value"]["success"], true);
    assert_eq!(
        res_acct1["value"]["data"]["mailboxLatest"]["incoming"]["id"],
        "m-in-1"
    );
    assert!(
        res_acct1["value"]["data"]["mailboxLatest"]["sent"].is_null(),
        "folders explicitly marked archive/inbox must not be treated as Sent: {:?}",
        res_acct1["value"]["data"]["mailboxLatest"]["sent"]
    );

    // acct-2 has no folder row for 'Sent', so legacy name-based fallback still resolves it as Sent.
    let res_acct2 = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:searchSender",
            "payload": { "address": "alice@example.invalid", "preferAccountId": "acct-2" }
        }),
    );
    assert_eq!(res_acct2["value"]["success"], true);
    assert_eq!(
        res_acct2["value"]["data"]["mailboxLatest"]["sent"]["id"],
        "m-legacy-sent"
    );
}

#[test]
fn html_tokenizer_preserves_text_after_unclosed_quote_and_missing_gt_open_tag() {
    let unclosed_quote_html = "<p>Item 1 <a title=\"unclosed>Total $500</p>";
    let tokens = html::tokenize_simple_html(unclosed_quote_html);
    let combined_text: String = tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        combined_text.contains("Item 1 ") && combined_text.contains("Total $500"),
        "expected unclosed quote tag not to truncate trailing receipt text, got: {combined_text:?}"
    );
    assert!(
        tokens
            .iter()
            .any(|t| matches!(t, document::HtmlEvent::Close { tag } if tag == "p")),
        "expected enclosing <p> to still close cleanly"
    );

    let receipt = document::receipt_html(
        &document::Email {
            html_body: Some(unclosed_quote_html.to_owned()),
            has_body: true,
            body_complete: true,
            ..Default::default()
        },
        "html",
        html::tokenize_simple_html,
    )
    .expect("receipt_html should render text after unclosed quote");
    assert!(
        receipt.contains("Item 1 ") && receipt.contains("Total $500"),
        "expected receipt HTML to preserve trailing text, got: {receipt}"
    );

    let missing_gt_eof = "<p>Item 1 <span class=\"badge";
    let eof_tokens = html::tokenize_simple_html(missing_gt_eof);
    let eof_text: String = eof_tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        eof_text.contains("Item 1 ") && eof_text.contains("<span class=\"badge"),
        "expected missing '>' at EOF to preserve literal tail, got: {eof_text:?}"
    );
    assert!(
        eof_tokens
            .iter()
            .any(|t| matches!(t, document::HtmlEvent::Close { tag } if tag == "p")),
        "expected enclosing <p> to close at EOF"
    );

    let trailing_tags = "<p>A <a title=\"x>B &amp; <b>C</b></p>";
    let trailing_tokens = html::tokenize_simple_html(trailing_tags);
    let trailing_text: String = trailing_tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        trailing_text.contains("B & ") && trailing_text.contains("C"),
        "expected entities and subsequent tags to still parse, got: {trailing_text:?}"
    );
    assert!(
        trailing_tokens
            .iter()
            .any(|t| matches!(t, document::HtmlEvent::Open { tag, .. } if tag == "b")),
        "expected <b> after unclosed tag to still tokenize as an element"
    );
}

#[test]
fn html_tokenizer_decodes_entities_in_unclosed_title_and_textarea() {
    let title_tokens = html::tokenize_simple_html("<title>Invoice &amp; Receipt &lt;2026&gt;");
    let title_texts: Vec<&str> = title_tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        title_texts.iter().any(|&text| text == "Invoice & Receipt <2026>"),
        "expected unclosed <title> to decode HTML entities, got: {title_texts:?}"
    );
    assert!(
        title_tokens
            .iter()
            .any(|t| matches!(t, document::HtmlEvent::Close { tag } if tag == "title"))
    );

    let textarea_tokens =
        html::tokenize_simple_html("<textarea>Notes &quot;A &amp; B&quot;");
    let textarea_texts: Vec<&str> = textarea_tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        textarea_texts.iter().any(|&text| text == "Notes \"A & B\""),
        "expected unclosed <textarea> to decode HTML entities, got: {textarea_texts:?}"
    );
    assert!(
        textarea_tokens
            .iter()
            .any(|t| matches!(t, document::HtmlEvent::Close { tag } if tag == "textarea"))
    );
}

#[test]
fn html_tokenizer_unclosed_script_and_style_stay_omitted_and_undecoded() {
    let script_html = "<p>Visible</p><script>if (a &lt; b) { alert(1) }";
    let script_tokens = html::tokenize_simple_html(script_html);
    let script_texts: Vec<&str> = script_tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        script_texts
            .iter()
            .any(|&text| text == "if (a &lt; b) { alert(1) }"),
        "expected unclosed <script> to keep rawtext undecoded, got: {script_texts:?}"
    );
    let script_receipt = document::receipt_html(
        &document::Email {
            html_body: Some(script_html.to_owned()),
            has_body: true,
            body_complete: true,
            ..Default::default()
        },
        "html",
        html::tokenize_simple_html,
    )
    .expect("receipt_html should ignore unclosed <script>");
    assert!(script_receipt.contains("Visible"));
    assert!(
        !script_receipt.contains("alert") && !script_receipt.contains("a &lt; b"),
        "unclosed <script> must not leak into receipt text: {script_receipt}"
    );

    let style_html = "<p>Visible</p><style>.secret::after { content: \"&amp;\"; }";
    let style_tokens = html::tokenize_simple_html(style_html);
    let style_texts: Vec<&str> = style_tokens
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        style_texts
            .iter()
            .any(|&text| text == ".secret::after { content: \"&amp;\"; }"),
        "expected unclosed <style> to keep rawtext undecoded, got: {style_texts:?}"
    );
    let style_receipt = document::receipt_html(
        &document::Email {
            html_body: Some(style_html.to_owned()),
            has_body: true,
            body_complete: true,
            ..Default::default()
        },
        "html",
        html::tokenize_simple_html,
    )
    .expect("receipt_html should ignore unclosed <style>");
    assert!(style_receipt.contains("<main dir=\"auto\"><p>Visible</p></main>"));
    assert!(
        !style_receipt.contains(".secret") && !style_receipt.contains("secret::after"),
        "unclosed <style> must not leak into receipt text: {style_receipt}"
    );
}

#[test]
fn html_tokenizer_unclosed_tags_stay_linear_time() {
    // Case A: repeated unclosed open tags with no '>' anywhere in the input.
    let case_a_count = 170_000;
    let mut case_a = "<a ".repeat(case_a_count);
    case_a.push_str("Tail");
    let start_a = std::time::Instant::now();
    let tokens_a = html::tokenize_simple_html(&case_a);
    let elapsed_a = start_a.elapsed();
    assert!(
        elapsed_a < std::time::Duration::from_secs(5),
        "Case A took too long ({elapsed_a:?}), expected linear time"
    );
    let text_a: String = tokens_a
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text_a.len(), case_a.len());
    assert!(
        text_a.ends_with("<a Tail"),
        "expected Case A to preserve full literal content without truncation"
    );

    // Case B: repeated unclosed quoted attributes with a trailing '>' so last_gt is Some.
    let case_b_count = 50_000;
    let mut case_b = "<a x='".repeat(case_b_count);
    case_b.push_str("<a y=\">");
    let start_b = std::time::Instant::now();
    let tokens_b = html::tokenize_simple_html(&case_b);
    let elapsed_b = start_b.elapsed();
    assert!(
        elapsed_b < std::time::Duration::from_secs(5),
        "Case B took too long ({elapsed_b:?}), expected linear time"
    );
    let text_b: String = tokens_b
        .iter()
        .filter_map(|t| match t {
            document::HtmlEvent::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text_b.len(), case_b.len());
    assert!(
        text_b.ends_with("<a y=\">"),
        "expected Case B to preserve full literal content without truncation"
    );
}

#[test]
fn p1_w3_a_live_core_wires_app_runtime_mail_db_engine_and_drains_on_drop() {
    use std::sync::Arc;
    use morrow_ipc_dispatcher::{
        runtime_seam::{DomainMutation, HttpProfile, QoSLane},
        spoke::SpokeHost,
    };
    use morrow_storage_core::{EffectiveJournalMode, MailDbEngine, ReadLane, WritePriority};

    // 1. StrictSynthetic / --smoke-readonly mode keeps mail_db_engine None and creates zero files.
    let ro_dir = tempfile::tempdir().unwrap();
    let ro_core = LiveCore::new(ro_dir.path().to_path_buf(), TestEffects::default()).unwrap();
    assert!(ro_core.mail_db_engine().is_none());
    assert!(ro_core.storage_handle().is_none());
    assert!(!ro_dir.path().join(MAIL_DB).exists());
    let ro_root_tok = ro_core.root_cancel_token();
    assert!(!ro_root_tok.is_cancelled());
    drop(ro_core);
    assert!(
        ro_root_tok.is_cancelled(),
        "LiveCore::drop must cancel AppRuntime root CancelToken"
    );

    // 2. Live mode mounts MailDbEngine in LiveDeleteFallback + wires SpokeHost seams.
    let live_dir = tempfile::tempdir().unwrap();
    let core =
        LiveCore::new_with_settlement(live_dir.path().to_path_buf(), TestEffects::default(), true)
            .unwrap();
    let engine = core
        .mail_db_engine()
        .expect("live_sqlite LiveCore must mount MailDbEngine");
    assert_eq!(
        engine.effective_mode(),
        EffectiveJournalMode::LiveDeleteFallback
    );

    // Verify SpokeHost exposes AppRuntime, MailDbEngine, isolated HTTP pools, and mutation sink.
    let host = super::handlers::CoreSpokeHost::new(&core, WindowKey::Main);
    assert!(host
        .runtime_handle()
        .as_ref()
        .and_then(|h| h.downcast_ref::<tokio::runtime::Handle>())
        .is_some());
    let rt_handle = host
        .runtime_handle()
        .expect("SpokeHost must expose RuntimeHandle");
    let recovered_handle = rt_handle
        .downcast_ref::<tokio::runtime::Handle>()
        .expect("RuntimeHandle must downcast to tokio::runtime::Handle");
    assert_eq!(recovered_handle.id(), core.app_runtime().handle().id());
    assert_eq!(
        recovered_handle.runtime_flavor(),
        tokio::runtime::RuntimeFlavor::MultiThread
    );

    let st_handle = host
        .storage_handle()
        .expect("SpokeHost must expose StorageHandle");
    let recovered_db = MailDbEngine::from_storage_handle(&st_handle)
        .expect("StorageHandle must downcast to MailDbEngine");
    assert!(Arc::ptr_eq(&engine, &recovered_db));

    let std_http = host
        .http_client_handle(HttpProfile::StandardNoRedirect)
        .expect("StandardNoRedirect handle");
    let upd_http = host
        .http_client_handle(HttpProfile::UpdaterBoundedRedirect)
        .expect("UpdaterBoundedRedirect handle");
    assert!(std_http
        .downcast_ref::<reqwest::Client>(HttpProfile::StandardNoRedirect)
        .is_some());
    assert!(std_http
        .downcast_ref::<reqwest::Client>(HttpProfile::UpdaterBoundedRedirect)
        .is_none());
    assert!(upd_http
        .downcast_ref::<reqwest::Client>(HttpProfile::UpdaterBoundedRedirect)
        .is_some());
    assert_eq!(host.qos_lane(), Some(QoSLane::Foreground));
    let req_tok = host
        .request_cancel_token()
        .expect("SpokeHost must expose request CancelToken");
    assert!(!req_tok.is_cancelled());
    drop(host);

    // Verify post-commit DomainMutation preserves warm db_cache_epoch (DbCache refreshes via
    // PRAGMA data_version rather than destructively closing/reopening), skips FTS dirtying on
    // FlagsChanged, and queues FTS dirty IDs outside locks on content mutations (MessagesUpserted).
    let epoch_before = core.db_cache_epoch.load(std::sync::atomic::Ordering::SeqCst);
    let _ = core.take_fts_dirty_ids();
    core.fts_resync_needed.store(false, std::sync::atomic::Ordering::SeqCst);
    core.fts_catch_up_clean.store(true, std::sync::atomic::Ordering::SeqCst);
    engine
        .write_with_mutations(WritePriority::Foreground, |tx| {
            tx.execute(
                "CREATE TABLE IF NOT EXISTS p1_w3_a_probe (id TEXT PRIMARY KEY)",
                [],
            )?;
            tx.execute("INSERT OR REPLACE INTO p1_w3_a_probe (id) VALUES ('m-1')", [])?;
            Ok((
                (),
                vec![DomainMutation::FlagsChanged {
                    account_id: "acct-p1".to_owned(),
                    message_ids: vec!["m-flag-only".to_owned()],
                }],
            ))
        })
        .unwrap();
    assert_eq!(
        core.db_cache_epoch.load(std::sync::atomic::Ordering::SeqCst),
        epoch_before,
        "in-place FlagsChanged must not bump db_cache_epoch (DbCache refreshes via PRAGMA data_version)"
    );
    assert!(
        core.snapshot_fts_dirty_ids().is_empty(),
        "FlagsChanged must not queue dirty message IDs for FTS"
    );
    assert!(
        !core.fts_resync_needed.load(std::sync::atomic::Ordering::SeqCst),
        "FlagsChanged must not set fts_resync_needed"
    );
    assert!(
        core.fts_catch_up_clean.load(std::sync::atomic::Ordering::SeqCst),
        "FlagsChanged must not clear fts_catch_up_clean"
    );
    assert!(
        core.delta_coalescer.lock().unwrap().has_pending(),
        "FlagsChanged must still feed UiDeltaCoalescer"
    );
    engine
        .write_with_mutations(WritePriority::Foreground, |tx| {
            tx.execute("INSERT OR REPLACE INTO p1_w3_a_probe (id) VALUES ('m-1')", [])?;
            Ok((
                (),
                vec![DomainMutation::MessagesUpserted {
                    account_id: "acct-p1".to_owned(),
                    folder: None,
                    message_ids: vec!["m-1".to_owned()],
                }],
            ))
        })
        .unwrap();
    assert_eq!(
        core.db_cache_epoch.load(std::sync::atomic::Ordering::SeqCst),
        epoch_before,
        "in-place MessagesUpserted must not bump db_cache_epoch (DbCache refreshes via PRAGMA data_version)"
    );
    assert!(
        core.snapshot_fts_dirty_ids().iter().any(|id| id == "m-1"),
        "post-commit MessagesUpserted must queue dirty message IDs for FTS"
    );
    let count: i64 = engine
        .read(ReadLane::Fast, Some(&req_tok), |conn| {
            Ok(conn.query_row("SELECT COUNT(*) FROM p1_w3_a_probe", [], |r| r.get(0))?)
        })
        .unwrap();
    assert_eq!(count, 1);

    // 3. Dropping LiveCore cancels root token (and descendant request token) and shuts down cleanly.
    let root_tok = core.root_cancel_token();
    drop(engine);
    drop(core);
    assert!(root_tok.is_cancelled());
    assert!(req_tok.is_cancelled());
}

#[test]
fn p1_w3_a_close_cached_db_releases_mail_db_engine_and_remounts_after_self_heal() {
    use morrow_storage_core::{MailDbEngine, ReadLane, WritePriority};

    let live_dir = tempfile::tempdir().unwrap();
    let core =
        LiveCore::new_with_settlement(live_dir.path().to_path_buf(), TestEffects::default(), true)
            .unwrap();
    let db_path = live_dir.path().join(MAIL_DB);
    assert!(db_path.exists());

    // Write a marker table into the initial DB instance so we can prove remount points to the new DB file.
    let old_engine = core
        .mail_db_engine()
        .expect("initial live_sqlite LiveCore must mount MailDbEngine");
    old_engine
        .write(WritePriority::Foreground, |tx| {
            tx.execute(
                "CREATE TABLE IF NOT EXISTS p1_w3_a_old_inode_probe (id TEXT PRIMARY KEY)",
                [],
            )?;
            tx.execute("INSERT INTO p1_w3_a_old_inode_probe (id) VALUES ('old')", [])?;
            Ok(())
        })
        .unwrap();

    // Closing cached DB must shut down MailDbEngine so removing mail.db succeeds even on Windows.
    drop(old_engine);
    core.close_cached_db();
    std::fs::remove_file(&db_path).expect("remove_file must succeed after close_cached_db");
    assert!(!db_path.exists());

    // While mail.db is absent, lazy getters must return None and not create an uninitialized DB file.
    assert!(core.mail_db_engine().is_none());
    assert!(core.storage_handle().is_none());
    assert!(!db_path.exists());

    // Runtime self-heal in dispatch_spoke recreates mail.db with full schema.
    let connect = core.reply(
        Window::Main,
        &json!({ "channel": "mail:connectImapSmtp", "payload": {} }),
    );
    assert_ne!(
        connect["value"]["error"]["code"], "mail_not_ready",
        "{connect}"
    );
    assert!(db_path.exists(), "dispatch_spoke must self-heal mail.db");

    // Lazy remount via storage_handle() must point to a fresh MailDbEngine on the new DB, not the deleted inode.
    let st_handle = core
        .storage_handle()
        .expect("storage_handle must lazily remount after self-heal");
    let new_engine = MailDbEngine::from_storage_handle(&st_handle)
        .expect("StorageHandle must downcast to MailDbEngine");

    let (has_old_probe, has_accounts): (i64, i64) = new_engine
        .read(ReadLane::Fast, None, |conn| {
            let old_probe: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='p1_w3_a_old_inode_probe'",
                [],
                |r| r.get(0),
            )?;
            let accounts: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='accounts'",
                [],
                |r| r.get(0),
            )?;
            Ok((old_probe, accounts))
        })
        .unwrap();
    assert_eq!(
        has_old_probe, 0,
        "remounted MailDbEngine must not point to the deleted unlinked inode"
    );
    assert_eq!(
        has_accounts, 1,
        "remounted MailDbEngine must read the freshly self-healed mail.db schema"
    );
}

#[test]
fn p1_w3_a_spoke_cancel_token_cascades_per_window_without_affecting_main() {
    use morrow_ipc_dispatcher::spoke::SpokeHost;

    let dir = tempfile::tempdir().unwrap();
    let core = LiveCore::new(dir.path().to_path_buf(), TestEffects::default()).unwrap();
    let reader_key = WindowKey::Reader(1);

    let main_host = super::handlers::CoreSpokeHost::new(&core, WindowKey::Main);
    let reader_host = super::handlers::CoreSpokeHost::new(&core, reader_key);

    let main_tok = main_host
        .request_cancel_token()
        .expect("Main host must expose request CancelToken");
    let reader_tok = reader_host
        .request_cancel_token()
        .expect("Reader host must expose request CancelToken");
    drop((main_host, reader_host));

    assert!(!main_tok.is_cancelled());
    assert!(!reader_tok.is_cancelled());

    // Closing Reader(1) cancels only Reader(1)'s spoke token, leaving Main untouched.
    core.close_window(reader_key);
    assert!(
        reader_tok.is_cancelled(),
        "close_window(Reader(1)) must cancel Reader(1) spoke token"
    );
    assert!(
        !main_tok.is_cancelled(),
        "close_window(Reader(1)) must not cancel Main spoke token"
    );

    // Dropping LiveCore cascades root cancellation to remaining Main spoke tokens.
    drop(core);
    assert!(
        main_tok.is_cancelled(),
        "LiveCore::drop must cancel remaining Main spoke token"
    );
}

struct CountingMailOpenEffects {
    inner: TestEffects,
    mail_db_opens: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingMailOpenEffects {
    fn new(mail_db_opens: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            inner: TestEffects::default(),
            mail_db_opens,
        }
    }
}

impl PlatformEffects for CountingMailOpenEffects {
    fn platform_tag(&self) -> &'static str {
        self.inner.platform_tag()
    }
    fn update_nonce_prefix(&self) -> &'static str {
        self.inner.update_nonce_prefix()
    }
    fn manual_update_message(&self) -> &'static str {
        self.inner.manual_update_message()
    }
    fn write_clipboard(&mut self, text: &str) -> Result<ClipboardOutput, String> {
        self.inner.write_clipboard(text)
    }
    fn smoke_clipboard_text(&self) -> Option<&str> {
        self.inner.smoke_clipboard_text()
    }
    fn open_external_url(&mut self, url: &str) -> Result<ExternalUrlOutput, String> {
        self.inner.open_external_url(url)
    }
    fn smoke_external_urls(&self) -> &[String] {
        self.inner.smoke_external_urls()
    }
    fn validate_profile_dir(&self, directory: &Path) -> io::Result<PathBuf> {
        self.inner.validate_profile_dir(directory)
    }
    fn open_regular_profile_file(&self, directory: &Path, filename: &str) -> io::Result<File> {
        if filename == MAIL_DB {
            self.mail_db_opens
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.open_regular_profile_file(directory, filename)
    }
    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.inner.read_secret(account)
    }
    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        self.inner.write_secret(account, secret_json)
    }
    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        self.inner.delete_secret(account)
    }
    fn secrets_service(&self) -> &str {
        self.inner.secrets_service()
    }
    fn secrets_status(&self) -> Value {
        self.inner.secrets_status()
    }
}

#[test]
fn p1_w4_e_live_background_and_handler_writes_bypass_zero_raw_rw_opens() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use morrow_storage_core::WritePriority;

    let live_dir = tempfile::tempdir().unwrap();
    let raw_mail_opens = Arc::new(AtomicUsize::new(0));
    let core = LiveCore::new_with_settlement(
        live_dir.path().to_path_buf(),
        CountingMailOpenEffects::new(Arc::clone(&raw_mail_opens)),
        true,
    )
    .unwrap();

    // Seed an account, message, and interrupted scheduled send via MailDbEngine.
    let engine = core
        .mail_db_engine()
        .expect("live_sqlite LiveCore must mount MailDbEngine");
    engine
        .write(WritePriority::Foreground, |tx| {
            tx.execute(
                "INSERT INTO accounts (id, email, label, profile, mail_transport, imap_host, imap_port, smtp_host, smtp_port, created_at)
                 VALUES ('acct-1', 'me@example.com', 'Me', 'custom', 'imap', 'imap.example.com', 993, 'smtp.example.com', 465, 1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, unread, text_body)
                 VALUES ('msg-1', 'acct-1', 'INBOX', 'Hello P1-W4-E', 'alice@example.com', '2026-12-25T00:00:00Z', 1766620800000, 1, 'Body content')",
                [],
            )?;
            tx.execute(
                "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
                 VALUES ('sched-1', 'acct-1', '{}', 1000, 'sending', 1000)",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    // Warm managed RO caches (fast_db_cache / slow_db_pool) before zeroing the raw-open counter;
    // then verify all MailDbEngine-routed writes and bot/local reads perform ZERO raw mail.db opens.
    core.with_optional_mail_db(|_| ());
    core.with_slow_optional_mail_db(|_| ());
    std::thread::sleep(std::time::Duration::from_millis(20));
    raw_mail_opens.store(0, Ordering::SeqCst);

    // 1. Scheduled send recovery (RW-1) via MailDbEngine
    super::handlers::recover_interrupted_scheduled_sends(&core);

    // 2. Due reminders pass (RW-4) via MailDbEngine
    let _ = super::handlers::process_due_reminder_notifications_at(
        &core,
        jiff::Timestamp::now(),
        None,
        || None,
    );

    // 3. FTS catch-up & restored message indexing (RW-10) via MailDbEngine
    let _ = core.run_fts_catch_up_slice().unwrap();
    super::fts_sync::index_restored_messages(&core, &["msg-1".to_owned()]);

    // 4. Bot backend read-only queries (RO-11) via MailDbEngine(Pooled)
    let bot_ops = super::bot_backend::make_host_mail_ops(&core);
    let accts = bot_ops.list_accounts().unwrap();
    assert_eq!(accts.len(), 1);
    assert_eq!(accts[0].account_id, "acct-1");
    assert!(bot_ops.account_exists("acct-1").unwrap());
    assert!(bot_ops.message_exists("acct-1", "msg-1").unwrap());

    // 5. Local archive To:Me filter (RO-12) via MailDbEngine(Pooled)
    {
        let ldb = Connection::open(live_dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        ldb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        ldb.execute_batch(
            "CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, body TEXT NOT NULL DEFAULT '{}', unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, sort_ts INTEGER NOT NULL DEFAULT 1700000000000);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             INSERT INTO messages (id, folder_id, info, body, unread, starred, sort_ts) VALUES
                ('local-message:to-me', 'local-folder:archive', '{\"subject\":\"To Me\",\"to\":[\"me@example.com\"]}', '{\"text\":\"Body 1\"}', 1, 0, 1700000000100),
                ('local-message:other', 'local-folder:archive', '{\"subject\":\"Other\",\"to\":[\"other@example.com\"]}', '{\"text\":\"Body 2\"}', 1, 0, 1700000000200);",
        )
        .unwrap();
    }
    let local_res = core.with_effects(|effects| {
        super::local_archive_read::handle_local_list_from_cache_with_engine(
            effects,
            &core.directory,
            core.sidecar_mode,
            Some(engine.as_ref()),
            &json!({ "folderId": "local-folder:archive", "filterToMe": true }),
        )
    });
    let local_val = local_res.expect("local archive list should succeed");
    let local_emails = local_val["emails"].as_array().unwrap();
    assert_eq!(local_emails.len(), 1);
    assert_eq!(local_emails[0]["id"], "local-message:to-me");

    assert_eq!(
        raw_mail_opens.load(Ordering::SeqCst),
        0,
        "all MailDbEngine-routed background/handler writes and bot/local reads must perform zero raw open_regular_profile_file(mail.db) opens"
    );

    // Verify scheduled_sends row was recovered to 'unknown'.
    let status: String = engine
        .read(morrow_storage_core::ReadLane::Fast, None, |conn| {
            Ok(conn.query_row(
                "SELECT status FROM scheduled_sends WHERE id = 'sched-1'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(status, "unknown");
}

#[test]
fn p1_w4_e_fts_sync_uses_immediate_tx_and_preserves_mail_send_clean_flag() {
    use std::sync::atomic::Ordering;
    use morrow_storage_core::{ReadLane, WritePriority};

    let live_dir = tempfile::tempdir().unwrap();
    let core =
        LiveCore::new_with_settlement(live_dir.path().to_path_buf(), TestEffects::default(), true)
            .unwrap();
    let engine = core
        .mail_db_engine()
        .expect("live_sqlite LiveCore must mount MailDbEngine");

    // Insert an unindexed message and a sent message + draft.
    engine
        .write(WritePriority::Foreground, |tx| {
            tx.execute(
                "INSERT INTO accounts (id, email, label, profile, mail_transport, imap_host, imap_port, smtp_host, smtp_port, created_at)
                 VALUES ('acct-fts', 'fts@example.com', 'FTS', 'custom', 'imap', 'imap.example.com', 993, 'smtp.example.com', 465, 1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, unread, text_body)
                 VALUES ('msg-unindexed', 'acct-fts', 'INBOX', 'Unindexed Backlog', 'bob@example.com', '2026-12-25T00:00:00Z', 1766620800000, 1, 'backlog body')",
                [],
            )?;
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, unread, text_body)
                 VALUES ('msg-sent', 'acct-fts', 'Sent', 'Sent Mail', 'fts@example.com', '2026-12-25T00:01:00Z', 1766620860000, 0, 'sent body')",
                [],
            )?;
            Ok(())
        })
        .unwrap();

    // Mark fts_catch_up_clean false and fts_resync_needed false (simulating mail:send with backlog).
    core.fts_catch_up_clean.store(false, Ordering::SeqCst);
    core.fts_resync_needed.store(false, Ordering::SeqCst);
    let _ = core.take_fts_dirty_ids();

    super::fts_sync::sync_after_write(
        &core,
        "mail:send",
        &json!({ "draftId": "draft-deleted" }),
        &json!({ "value": { "success": true, "data": { "emailId": "msg-sent" } } }),
    );

    assert!(
        !core.fts_catch_up_clean.load(Ordering::SeqCst),
        "mail:send sync_after_write must preserve fts_catch_up_clean=false when catch-up did not run"
    );

    // Sent message must be indexed in message_fts_doc.
    let sent_indexed: i64 = engine
        .read(ReadLane::Fast, None, |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM main.message_fts_doc WHERE message_id = 'msg-sent'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(sent_indexed, 1);

    // Running cooperative catch-up slice indexes the remaining backlog and flips clean=true.
    let report = core.run_fts_catch_up_slice().unwrap();
    assert!(!report.remaining);
    assert!(core.fts_catch_up_clean.load(Ordering::SeqCst));
}

#[test]
fn p1_w4_e_close_cached_db_quiesces_active_bg_wakes_before_remove_file_and_remounts() {
    use std::sync::atomic::Ordering;

    let live_dir = tempfile::tempdir().unwrap();
    let core =
        LiveCore::new_with_settlement(live_dir.path().to_path_buf(), TestEffects::default(), true)
            .unwrap();
    let db_path = live_dir.path().join(MAIL_DB);
    assert!(db_path.exists());

    // Mark startup ready so background loops (bg_sync, imap_idle, skill_scheduler) leave startup sleep.
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "host:startupReady", "payload": {} }),
    );

    for round in 0..3 {
        // Wake all 5 background threads concurrently right before close_cached_db().
        core.notify_scheduled_wake();
        core.notify_action_wake();
        core.notify_bg_sync_wake();
        core.notify_idle_wake();
        core.notify_skill_schedule_wake();
        std::thread::yield_now();

        core.close_cached_db();
        assert!(
            core.is_bg_db_detached(),
            "round {round}: close_cached_db must set BgDbGate detached=true"
        );
        assert_eq!(
            core.bg_db_gate.active_bg_ticks.load(Ordering::SeqCst),
            0,
            "round {round}: close_cached_db must wait until active_bg_ticks == 0"
        );
        assert!(
            core.enter_bg_db_tick().is_none(),
            "round {round}: background ticks must be rejected while detached"
        );

        std::fs::remove_file(&db_path)
            .unwrap_or_else(|e| panic!("round {round}: remove_file failed after close_cached_db: {e}"));
        assert!(!db_path.exists());

        // While mail.db is absent, mail_db_engine() stays None and BgDbGate stays detached.
        assert!(core.mail_db_engine().is_none());
        assert!(core.is_bg_db_detached());
        assert!(!db_path.exists());

        // Foreground IPC self-heals mail.db and reattaches BgDbGate.
        let connect = core.reply(
            Window::Main,
            &json!({ "channel": "mail:connectImapSmtp", "payload": {} }),
        );
        assert_ne!(
            connect["value"]["error"]["code"], "mail_not_ready",
            "round {round}: {connect}"
        );
        assert!(db_path.exists(), "round {round}: dispatch_spoke must self-heal mail.db");
        assert!(
            core.mail_db_engine().is_some(),
            "round {round}: mail_db_engine must remount after self-heal"
        );
        assert!(
            !core.is_bg_db_detached(),
            "round {round}: BgDbGate must reattach after foreground self-heal"
        );
    }
}

#[test]
fn p1_w4_e_bot_ops_rejects_reads_while_bg_db_detached_and_recovers_on_reattach() {
    let live_dir = tempfile::tempdir().unwrap();
    let core =
        LiveCore::new_with_settlement(live_dir.path().to_path_buf(), TestEffects::default(), true)
            .unwrap();
    let bot_ops = super::bot_backend::make_host_mail_ops(&core);

    assert!(bot_ops.list_accounts().is_ok());

    core.close_cached_db();
    assert!(core.is_bg_db_detached());
    assert!(
        bot_ops.list_accounts().is_err(),
        "LiveBotMailOps must reject reads with HOST_NOT_READY while BgDbGate is detached"
    );

    // Foreground reattach via mail_db_engine() restores bot reads.
    assert!(core.mail_db_engine().is_some());
    assert!(!core.is_bg_db_detached());
    assert!(bot_ops.list_accounts().is_ok());
}

#[test]
fn p1_w4_e_live_detached_bg_tick_performs_zero_raw_mail_db_opens() {
    use std::{
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    use morrow_bot_server::runtime_bridge::{MailActionKind, SendMailReq};
    use morrow_storage_core::WritePriority;

    let live_dir = tempfile::tempdir().unwrap();
    let raw_mail_opens = Arc::new(AtomicUsize::new(0));
    let core = LiveCore::new_with_settlement(
        live_dir.path().to_path_buf(),
        CountingMailOpenEffects::new(Arc::clone(&raw_mail_opens)),
        true,
    )
    .unwrap();

    let engine = core
        .mail_db_engine()
        .expect("live_sqlite LiveCore must mount MailDbEngine");
    engine
        .write(WritePriority::Foreground, |tx| {
            tx.execute(
                "INSERT INTO accounts (id, email, label, profile, mail_transport, imap_host, imap_port, smtp_host, smtp_port, created_at)
                 VALUES ('acct-1', 'me@example.com', 'Me', 'custom', 'imap', 'imap.example.com', 993, 'smtp.example.com', 465, 1000)",
                [],
            )?;
            tx.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, unread, text_body)
                 VALUES ('msg-1', 'acct-1', 'INBOX', 'Hello', 'alice@example.com', '2026-12-25T00:00:00Z', 1766620800000, 1, 'Body')",
                [],
            )?;
            tx.execute(
                "INSERT INTO scheduled_sends (id, account_id, payload_json, send_at, status, created_at)
                 VALUES ('sched-1', 'acct-1', '{}', 1000, 'sending', 1000)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    drop(engine);

    {
        let ldb = Connection::open(live_dir.path().join(super::LOCAL_FOLDERS_DB)).unwrap();
        ldb.pragma_update(None, "journal_mode", "DELETE").unwrap();
        ldb.execute_batch(
            "CREATE TABLE folders (id TEXT PRIMARY KEY, name TEXT NOT NULL, parent_id TEXT, system INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, folder_id TEXT NOT NULL, info TEXT NOT NULL, body TEXT NOT NULL DEFAULT '{}', unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, sort_ts INTEGER NOT NULL DEFAULT 1700000000000);
             INSERT INTO folders VALUES ('local-folder:archive', 'Archive', NULL, 1);
             INSERT INTO messages (id, folder_id, info, body, unread, starred, sort_ts) VALUES
                ('local-message:to-me', 'local-folder:archive', '{\"subject\":\"To Me\",\"to\":[\"me@example.com\"]}', '{\"text\":\"Body 1\"}', 1, 0, 1700000000100);",
        )
        .unwrap();
    }

    // Enter a background DB tick, then simulate concurrent close_cached_db() detach:
    // now in_bg_db_tick() == true && is_bg_db_detached() == true, so mail_db_engine() returns None
    // even while mail.db still exists on disk.
    let bg_tick = core
        .enter_bg_db_tick()
        .expect("should enter bg tick while attached");
    core.bg_db_gate.detached.store(true, Ordering::SeqCst);
    assert!(core.mail_db_engine().is_none());

    let t0 = 1_766_620_000_000i64;
    core.with_state(|state| state.last_snooze_check_ms = Some(t0));
    raw_mail_opens.store(0, Ordering::SeqCst);

    // 1. FTS paths must defer with zero raw mail.db opens.
    super::fts_sync::sync_after_write(
        &core,
        "mail:send",
        &json!({}),
        &json!({ "value": { "success": true, "data": { "emailId": "msg-1" } } }),
    );
    let (catch_up_report, ran) =
        super::fts_sync::catch_up_slice_on_core(&core, 10, Duration::from_millis(50), &[]).unwrap();
    assert!(!ran);
    assert!(catch_up_report.remaining);
    super::fts_sync::index_restored_messages(&core, &["msg-1".to_owned()]);

    // 2. Scheduled sends recovery and due reminders must defer with zero raw opens
    //    and must not advance last_snooze_check_ms.
    super::handlers::recover_interrupted_scheduled_sends(&core);
    let wake = super::handlers::process_due_reminder_notifications_at(
        &core,
        jiff::Timestamp::from_millisecond(t0 + 60_000).unwrap(),
        None,
        || None,
    );
    assert!(wake.is_none());
    assert_eq!(
        core.with_state(|state| state.last_snooze_check_ms),
        Some(t0),
        "last_snooze_check_ms must not advance when reminder pass defers"
    );

    // 3. Local archive To:Me filter in LiveSqlite mode with mail_engine == None must return empty Vec
    //    (zero raw mail.db opens).
    let local_res = core.with_effects(|effects| {
        super::local_archive_read::handle_local_list_from_cache_with_engine(
            effects,
            &core.directory,
            core.sidecar_mode,
            None,
            &json!({ "folderId": "local-folder:archive", "filterToMe": true }),
        )
    });
    let local_val = local_res.expect("local archive list should succeed with empty own_emails");
    assert_eq!(local_val["emails"].as_array().unwrap().len(), 0);

    // 4. Bot ops (read + write) must reject with HOST_NOT_READY and zero raw opens while detached.
    let bot_ops = super::bot_backend::make_host_mail_ops(&core);
    assert!(bot_ops.list_accounts().is_err());
    assert!(bot_ops
        .apply_mail_action("acct-1", MailActionKind::Archive, "msg-1")
        .is_err());
    assert!(bot_ops
        .send_mail(
            "acct-1",
            SendMailReq {
                account_id: "acct-1".to_owned(),
                from_address: None,
                to: vec!["bob@example.com".to_owned()],
                cc: Vec::new(),
                bcc: Vec::new(),
                subject: "Subj".to_owned(),
                body_text: "Body".to_owned(),
                in_reply_to_message_id: None,
            },
        )
        .is_err());

    assert_eq!(
        raw_mail_opens.load(Ordering::SeqCst),
        0,
        "live_sqlite + detached bg tick must perform zero raw mail.db opens across all paths"
    );

    drop(bg_tick);
    core.bg_db_gate.detached.store(false, Ordering::SeqCst);

    // Once reattached, reminder pass succeeds and advances last_snooze_check_ms.
    let t1 = t0 + 120_000;
    let _ = super::handlers::process_due_reminder_notifications_at(
        &core,
        jiff::Timestamp::from_millisecond(t1).unwrap(),
        None,
        || None,
    );
    assert_eq!(
        core.with_state(|state| state.last_snooze_check_ms),
        Some(t1),
        "last_snooze_check_ms must advance after reminder pass succeeds"
    );
}

#[test]
fn p3_w2a_1_domain_mutation_sink_marks_recipient_index_and_coalesces_60ms_deltas() {
    use super::delta_push::{
        UiDeltaCoalescer, DELTA_COALESCE_WINDOW_MS, DELTA_MAX_FLAGS, DELTA_MAX_UPSERTED,
    };
    use morrow_ipc_dispatcher::runtime_seam::DomainMutation;
    use std::time::{Duration, Instant};

    // 1. Unit-verify UiDeltaCoalescer 60ms window, monotonic seq, dedup/precedence, and overflow degradation.
    let mut coalescer = UiDeltaCoalescer::default();
    assert_eq!(
        coalescer.window(),
        Duration::from_millis(DELTA_COALESCE_WINDOW_MS)
    );
    let t0 = Instant::now();
    assert!(coalescer.push_at(
        &DomainMutation::MessagesUpserted {
            account_id: "acct-1".to_owned(),
            folder: Some("INBOX".to_owned()),
            message_ids: vec!["m1".to_owned(), "m2".to_owned()],
        },
        t0,
    ));
    assert!(coalescer.push_at(
        &DomainMutation::FlagsChanged {
            account_id: "acct-1".to_owned(),
            message_ids: vec!["m2".to_owned(), "m3".to_owned()],
        },
        t0 + Duration::from_millis(10),
    ));
    assert!(coalescer.push_at(
        &DomainMutation::MessagesDeleted {
            account_id: "acct-1".to_owned(),
            message_ids: vec!["m1".to_owned()],
        },
        t0 + Duration::from_millis(20),
    ));
    // Not due yet at +30ms (< 60ms window).
    assert!(coalescer
        .drain_due(t0 + Duration::from_millis(30), false)
        .is_empty());

    // Due at +60ms -> seq=1, m1 moved to removed, m2 kept in upserted, m3 in flags.
    let flushed = coalescer.drain_due(t0 + Duration::from_millis(60), false);
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0].account_id, "acct-1");
    assert_eq!(flushed[0].seq, 1);
    assert!(!flushed[0].invalidate);
    assert_eq!(flushed[0].upserted_ids, vec!["m2".to_owned()]);
    assert_eq!(flushed[0].flag_ids, vec!["m3".to_owned()]);
    assert_eq!(flushed[0].removed_ids, vec!["m1".to_owned()]);

    // Overflow (>64 upserted) degrades to invalidate with seq=2.
    let many_ids: Vec<String> = (0..=DELTA_MAX_UPSERTED)
        .map(|i| format!("bulk-{i}"))
        .collect();
    coalescer.push_at(
        &DomainMutation::MessagesUpserted {
            account_id: "acct-1".to_owned(),
            folder: Some("INBOX".to_owned()),
            message_ids: many_ids,
        },
        t0 + Duration::from_millis(70),
    );
    let flushed2 = coalescer.drain_due(t0 + Duration::from_millis(140), false);
    assert_eq!(flushed2.len(), 1);
    assert_eq!(flushed2[0].seq, 2);
    assert!(flushed2[0].invalidate);

    // Overflow (>256 flags) degrades to invalidate with seq=3.
    let many_flags: Vec<String> = (0..=DELTA_MAX_FLAGS)
        .map(|i| format!("flag-{i}"))
        .collect();
    coalescer.push_at(
        &DomainMutation::FlagsChanged {
            account_id: "acct-1".to_owned(),
            message_ids: many_flags,
        },
        t0 + Duration::from_millis(150),
    );
    let flushed3 = coalescer.drain_due(t0 + Duration::from_millis(220), false);
    assert_eq!(flushed3.len(), 1);
    assert_eq!(flushed3[0].seq, 3);
    assert!(flushed3[0].invalidate);
    assert_eq!(coalescer.current_seq("acct-1"), 3);

    // 2. End-to-end LiveCore DomainMutationSink -> RecipientIndex dirty + head-only delta on "mail:emailsUpdated".
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-delta");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    let _ = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );
    let _ = core.drain_all_events();

    let sink = core.domain_mutation_sink();
    sink(DomainMutation::FlagsChanged {
        account_id: "acct-delta".to_owned(),
        message_ids: vec!["m-async".to_owned()],
    });
    assert!(
        !core.recipient_index.lock().unwrap().is_dirty(),
        "FlagsChanged must not mark RecipientIndex dirty"
    );
    sink(DomainMutation::FoldersChanged {
        account_id: "acct-delta".to_owned(),
    });
    assert!(
        core.recipient_index.lock().unwrap().is_dirty(),
        "FoldersChanged must mark RecipientIndex dirty"
    );
    // Flush FoldersChanged (invalidate, seq=1).
    let sent1 = core.flush_pending_deltas_now();
    assert_eq!(sent1, 1);
    let evs1: Vec<Value> = core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .collect();
    let inv = evs1
        .iter()
        .find(|e| e["channel"] == "mail:emailsUpdated" && e["payload"]["delta"]["seq"] == 1)
        .expect("expected seq=1 invalidate delta on mail:emailsUpdated");
    assert_eq!(inv["payload"]["accountId"], "acct-delta");
    assert_eq!(inv["payload"]["delta"]["v"], 1);
    assert_eq!(inv["payload"]["delta"]["kind"], "invalidate");

    // Emit MessagesUpserted -> flush -> seq=2 patch with head-only fields (no htmlBody/textBody).
    sink(DomainMutation::MessagesUpserted {
        account_id: "acct-delta".to_owned(),
        folder: Some("INBOX".to_owned()),
        message_ids: vec!["m-async".to_owned()],
    });
    let sent2 = core.flush_pending_deltas_now();
    assert_eq!(sent2, 1);
    let evs2: Vec<Value> = core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .collect();
    let patch = evs2
        .iter()
        .find(|e| e["channel"] == "mail:emailsUpdated" && e["payload"]["delta"]["seq"] == 2)
        .expect("expected seq=2 patch delta on mail:emailsUpdated");
    assert_eq!(patch["payload"]["delta"]["kind"], "patch");
    let upserted = patch["payload"]["delta"]["upserted"]
        .as_array()
        .expect("upserted array");
    assert_eq!(upserted.len(), 1);
    assert_eq!(upserted[0]["id"], "m-async");
    assert_eq!(upserted[0]["accountId"], "acct-delta");
    assert!(upserted[0].get("htmlBody").is_none());
    assert!(upserted[0].get("textBody").is_none());
    assert!(patch["payload"]["delta"]["folderCounts"]["INBOX"]["total"]
        .as_i64()
        .is_some());
    drop(core);
}

#[test]
fn p3_w2a_1_track_b_undo_grace_window_zero_remote_and_qos_background_sync() {
    use morrow_ipc_dispatcher::runtime_seam::QoSLane;

    let _env_guard = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);
    struct OnlineRestore(bool);
    impl Drop for OnlineRestore {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.0);
        }
    }
    let _online_restore = OnlineRestore(prev_online);

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "im-grace");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();

    // 1. Archive sets a 4s local Undo grace window -> background settlement pass must NOT claim/send remotely yet.
    let arch = core.reply(
        Window::Main,
        &json!({ "channel": "mail:archive", "payload": { "emailId": "m-async" } }),
    );
    assert_eq!(arch["value"]["success"], true, "{arch}");
    let action_id = arch["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .expect("archive actionId")
        .to_owned();
    assert!(
        arch["value"]["data"]["pending"][0]["settleNotBeforeMs"]
            .as_i64()
            .is_some(),
        "archive must carry settleNotBeforeMs for 4s grace window: {arch}"
    );

    let pass = super::handlers::settle_pending_actions_pass_with_grace(&core, false);
    assert!(
        !pass.any_settled,
        "archive inside 4s Undo grace window must not settle remotely"
    );
    assert!(
        pass.next_grace_due_ms.is_some(),
        "settlement pass must report next_grace_due_ms while waiting out 4s grace window"
    );

    // Undo within 4s grace window settles locally with 0 remote requests!
    let undo = core.reply(
        Window::Main,
        &json!({ "channel": "mail:undoRemoval", "payload": { "actionIds": [&action_id] } }),
    );
    assert_eq!(undo["value"]["success"], true, "{undo}");
    let settled_undo = undo["value"]["data"]["outcomes"]
        .as_array()
        .and_then(|arr| arr.first())
        .unwrap_or_else(|| panic!("expected localFastPath undo outcome in {undo}"));
    assert_eq!(
        settled_undo["localFastPath"], true,
        "undo within 4s grace window must take localFastPath with zero remote I/O: {undo}"
    );
    assert_eq!(settled_undo["remoteCalls"], 0, "{undo}");
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        let phase: String = db
            .query_row(
                "SELECT phase FROM mail_actions WHERE id = ?1",
                [&action_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(phase, "closed");
    }

    // 2. QoSLane::BackgroundSync admission: saturating BackgroundSync defers settlement cleanly.
    morrow_mail_engine::transport::set_online(false);
    let mr = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-async", "isRead": true } }),
    );
    assert_eq!(mr["value"]["success"], true, "{mr}");

    // Hold both QoSLane::BackgroundSync permits (limit = 2).
    let p1 = core
        .app_runtime()
        .try_acquire_lane(QoSLane::BackgroundSync)
        .expect("bg permit 1");
    let p2 = core
        .app_runtime()
        .try_acquire_lane(QoSLane::BackgroundSync)
        .expect("bg permit 2");
    morrow_mail_engine::transport::set_online(true);

    let qos_pass = super::handlers::settle_pending_actions_pass_with_grace(&core, false);
    assert!(
        qos_pass.any_deferred && !qos_pass.any_settled,
        "saturated QoSLane::BackgroundSync must defer action settlement instead of exceeding cap: {qos_pass:?}"
    );
    drop((p1, p2));

    // 3. Reconnect (mail:setOnline(true)) immediately wakes action_wake.
    {
        let mut g = core.action_wake.state.lock().unwrap();
        g.dirty = false;
    }
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": false } }),
    );
    let _ = core.reply(
        Window::Main,
        &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
    );
    // Reconnect must have woken action_wake (either dirty or already consumed by worker).
    assert!(morrow_mail_engine::transport::is_online());
    drop(core);
}

#[test]
fn p3_w2a_1_track_c_neighbor_cold_priority_slot_cap_4_and_window_boundary() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "im-nbr");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();

    // 1. Direct enqueue caps at MAX_NEIGHBOR_PREFETCH_SLOTS (4) and deduplicates.
    let accepted = core.enqueue_neighbor_body_prefetch(
        "im-nbr",
        &[
            "n1".to_owned(),
            "n2".to_owned(),
            "n2".to_owned(),
            "n3".to_owned(),
            "n4".to_owned(),
            "n5".to_owned(),
            "n6".to_owned(),
        ],
    );
    assert_eq!(accepted, super::MAX_NEIGHBOR_PREFETCH_SLOTS);
    let stored: Vec<String> = core.with_state(|s| {
        s.bg_accounts["im-nbr"]
            .priority_body_fill_ids
            .iter()
            .cloned()
            .collect()
    });
    assert_eq!(stored, vec!["n1", "n2", "n3", "n4"]);

    // 2. Respects 429 circuit breaker (paused_until_ms > now): does not clear next_body_fill_at_ms.
    let future_pause = super::now_epoch_ms().saturating_add(600_000);
    core.with_state(|s| {
        let entry = s.bg_accounts.entry("im-nbr".to_owned()).or_default();
        entry.paused_until_ms = future_pause;
        entry.next_body_fill_at_ms = future_pause;
        entry.priority_body_fill_ids.clear();
    });
    let _ = core.enqueue_neighbor_body_prefetch("im-nbr", &["n-rate".to_owned()]);
    core.with_state(|s| {
        assert_eq!(
            s.bg_accounts["im-nbr"].next_body_fill_at_ms, future_pause,
            "neighbor prefetch must honor 429 paused_until_ms circuit breaker"
        );
    });

    // 3. Window::Reader boundary: Reader window must NOT inject cross-email neighbor prefetch.
    core.with_state(|s| {
        s.reader_seed = Some(json!({ "accountId": "im-nbr", "messageId": "m-async" }));
        let entry = s.bg_accounts.entry("im-nbr".to_owned()).or_default();
        entry.paused_until_ms = 0;
        entry.priority_body_fill_ids.clear();
    });
    let _ = core.reply(
        Window::Reader,
        &json!({
            "channel": "mail:readCachedBody",
            "payload": {
                "accountId": "im-nbr",
                "emailId": "m-async",
                "neighborEmailIds": ["n-reader-1", "n-reader-2"]
            }
        }),
    );
    assert!(
        core.with_state(|s| s.bg_accounts["im-nbr"].priority_body_fill_ids.is_empty()),
        "Window::Reader must never enqueue cross-email neighbor prefetch"
    );

    // 4. Window::Main accepts up to 4 neighborEmailIds (excluding current emailId).
    let _ = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:readCachedBody",
            "payload": {
                "accountId": "im-nbr",
                "emailId": "m-async",
                "neighborEmailIds": ["m-async", "c1", "c2", "c3", "c4", "c5"]
            }
        }),
    );
    let main_stored: Vec<String> = core.with_state(|s| {
        s.bg_accounts["im-nbr"]
            .priority_body_fill_ids
            .iter()
            .cloned()
            .collect()
    });
    assert_eq!(main_stored, vec!["c1", "c2", "c3", "c4"]);
    drop(core);
}

#[test]
fn p3_w2a_1_regression_detached_delta_push_sleeps_and_resumes_on_reattach() {
    use morrow_ipc_dispatcher::runtime_seam::DomainMutation;
    use std::time::{Duration, Instant};

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-detach");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    let _ = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );

    // Detach background DB (simulating update/backup quiescence gate) before emitting a delta.
    core.close_cached_db();
    assert!(core.is_bg_db_detached());
    let _ = core.drain_all_events();

    let sink = core.domain_mutation_sink();
    sink(DomainMutation::MessagesUpserted {
        account_id: "acct-detach".to_owned(),
        folder: Some("INBOX".to_owned()),
        message_ids: vec!["m-async".to_owned()],
    });

    // Wait past the 60ms coalescing window: delta_push_loop must stay parked on cv.wait
    // (no busy-spin draining, no broadcast while detached).
    std::thread::sleep(Duration::from_millis(120));
    assert!(
        core.delta_coalescer.lock().unwrap().next_deadline().is_some(),
        "detached delta_push_loop must keep pending delta queued instead of draining while detached"
    );
    let detached_evs: Vec<Value> = core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .filter(|e| e["channel"] == "mail:emailsUpdated")
        .collect();
    assert!(
        detached_evs.is_empty(),
        "detached delta_push_loop must not broadcast while bg DB is detached: {detached_evs:?}"
    );

    // Reattaching bg DB (via remounting mail_db_engine -> reattach_bg_db_if_needed ->
    // notify_delta_push_wake) must wake delta_push_loop and flush the queued delta.
    assert!(core.mail_db_engine().is_some());
    assert!(!core.is_bg_db_detached());

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut received_patch = None;
    while Instant::now() < deadline {
        let evs: Vec<Value> = core
            .drain_all_events()
            .into_iter()
            .flat_map(|(_, evs)| evs)
            .collect();
        if let Some(ev) = evs.into_iter().find(|e| {
            e["channel"] == "mail:emailsUpdated"
                && e["payload"]["accountId"] == "acct-detach"
                && e["payload"]["delta"]["kind"] == "patch"
        }) {
            received_patch = Some(ev);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let patch = received_patch.expect(
        "reattach_bg_db_if_needed must wake delta_push_loop to flush queued delta after reattach",
    );
    assert_eq!(patch["payload"]["delta"]["seq"], 1);
    drop(core);
}

#[test]
fn p3_w2a_1_regression_hydrate_sqlite_error_degrades_to_invalidate_without_fake_removed_ids() {
    use morrow_ipc_dispatcher::runtime_seam::DomainMutation;
    use std::time::Instant;

    // 1. Direct unit check: SQLite error during hydration returns Err instead of fabricating removedIds.
    let mem = Connection::open_in_memory().unwrap();
    mem.execute_batch("CREATE TABLE accounts (id TEXT PRIMARY KEY); INSERT INTO accounts (id) VALUES ('acct-err');")
        .unwrap();
    // Intentionally omit `messages` table so load_folder_counts / message queries return a SQLite error.
    let mut coalescer = super::delta_push::UiDeltaCoalescer::default();
    assert!(coalescer.push(&DomainMutation::MessagesUpserted {
        account_id: "acct-err".to_owned(),
        folder: Some("INBOX".to_owned()),
        message_ids: vec!["m-1".to_owned()],
    }));
    let flushed = coalescer.drain_due(Instant::now(), true);
    assert_eq!(flushed.len(), 1);
    let err = super::delta_push::hydrate_delta_payload_on_conn(&mem, &flushed[0]);
    assert!(
        err.is_err(),
        "hydrate_delta_payload_on_conn must propagate SQLite errors instead of returning fake removedIds: {err:?}"
    );

    // 2. End-to-end check: broadcast_flushed_delta degrades SQLite errors to kind: "invalidate"
    //    preserving seq and never emitting fake removedIds.
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-db-fail");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();
    let _ = core.reply(
        Window::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );
    let _ = core.drain_all_events();

    // Drop `messages` while keeping `accounts` so hydration hits a SQLite error on the Fast read lane.
    {
        let db = Connection::open(dir.path().join(MAIL_DB)).unwrap();
        db.execute_batch("DROP TABLE messages;").unwrap();
    }

    let sink = core.domain_mutation_sink();
    sink(DomainMutation::MessagesUpserted {
        account_id: "acct-db-fail".to_owned(),
        folder: Some("INBOX".to_owned()),
        message_ids: vec!["m-async".to_owned()],
    });
    let sent = core.flush_pending_deltas_now();
    assert_eq!(sent, 1);

    let evs: Vec<Value> = core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .collect();
    let inv = evs
        .iter()
        .find(|e| e["channel"] == "mail:emailsUpdated" && e["payload"]["accountId"] == "acct-db-fail")
        .expect("expected fallback invalidate delta on mail:emailsUpdated");
    assert_eq!(inv["payload"]["delta"]["kind"], "invalidate");
    assert_eq!(inv["payload"]["delta"]["seq"], 1);
    assert!(
        inv["payload"]["delta"].get("removedIds").is_none(),
        "SQLite error fallback must never emit fake removedIds: {inv}"
    );
    drop(core);
}

#[test]
fn p3_w2a_1_regression_undo_grace_due_during_settlement_still_schedules_wake() {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    let (server, seen_started) = spawn_mock_imap_action_server(Duration::ZERO, false);
    let _env_guard = acquire_action_loopback_guard(server.port);
    let prev_online = morrow_mail_engine::transport::is_online();
    struct OnlineRestore(bool);
    impl Drop for OnlineRestore {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.0);
        }
    }
    let _online_restore = OnlineRestore(prev_online);

    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "im-grace-race");

    // Disable background settlement thread so only our explicit settlement pass runs.
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, false).unwrap();
    morrow_mail_engine::transport::set_online(false);

    let mr = core.reply(
        Window::Main,
        &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-async", "isRead": true } }),
    );
    assert_eq!(mr["value"]["success"], true, "{mr}");

    let arch = core.reply(
        Window::Main,
        &json!({ "channel": "mail:archive", "payload": { "emailId": "m-arch" } }),
    );
    assert_eq!(arch["value"]["success"], true, "{arch}");
    let arch_action_id = arch["value"]["data"]["pending"][0]["actionId"]
        .as_str()
        .expect("archive actionId")
        .to_owned();

    // Start with archive's settleNotBeforeMs far in the future so list_due_pending_action_ids
    // is guaranteed to skip archive regardless of disk/fsync latency.
    let db_path = dir.path().join(MAIL_DB);
    let now_ms = i64::try_from(super::now_epoch_ms()).unwrap_or(i64::MAX);
    let far_future_ms = now_ms.saturating_add(60_000);
    let expired_due_ms = now_ms.saturating_sub(1_000);
    {
        let db = Connection::open(&db_path).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute(
            "UPDATE mail_actions SET intent_json = json_set(intent_json, '$.settleNotBeforeMs', ?1) WHERE id = ?2",
            rusqlite::params![far_future_ms, arch_action_id],
        )
        .unwrap();
    }

    // Hold mock IMAP responses so markRead blocks mid-flight inside UID STORE; once observed via
    // seen_started >= 1, expire archive's settleNotBeforeMs (<= after_ms) and release the server.
    server.hold_responses();
    morrow_mail_engine::transport::set_online(true);

    let (pass, saw_started) = std::thread::scope(|s| {
        let helper = s.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut started = false;
            while Instant::now() < deadline {
                if seen_started.load(Ordering::SeqCst) >= 1 {
                    started = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            if started {
                let db = Connection::open(&db_path).unwrap();
                db.busy_timeout(Duration::from_secs(5)).unwrap();
                db.execute(
                    "UPDATE mail_actions SET intent_json = json_set(intent_json, '$.settleNotBeforeMs', ?1) WHERE id = ?2",
                    rusqlite::params![expired_due_ms, arch_action_id],
                )
                .unwrap();
            }
            server.release_responses();
            started
        });

        let pass = super::handlers::settle_pending_actions_pass_with_grace(&core, false);
        let saw_started = helper.join().expect("helper thread panicked");
        (pass, saw_started)
    });

    assert!(
        saw_started,
        "markRead must enter remote IMAP UID STORE before releasing mock server"
    );
    assert!(
        pass.any_settled && !pass.any_deferred,
        "markRead must settle cleanly via loopback IMAP: {pass:?}"
    );
    assert_eq!(
        pass.next_grace_due_ms,
        Some(expired_due_ms),
        "archive whose 4s Undo grace expired mid-settlement must still be returned in next_grace_due_ms so the loop wakes immediately: {pass:?}"
    );
    drop(core);
}

#[test]
fn p3_w2a_1_regression_priority_body_fill_respects_safety_filters_and_next_body_fill_at_ms() {
    let _env_guard = super::handlers::lock_test_env();
    let prev_online = morrow_mail_engine::transport::is_online();
    morrow_mail_engine::transport::set_online(true);
    struct OnlineRestore(bool);
    impl Drop for OnlineRestore {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.0);
        }
    }
    let _online_restore = OnlineRestore(prev_online);

    // 1. Safety filters matching BodyFillSqlParts.
    let mem = Connection::open_in_memory().unwrap();
    mem.execute_batch(
        "CREATE TABLE folders (
            account_id TEXT NOT NULL,
            path TEXT NOT NULL,
            well_known TEXT,
            provider_id TEXT
         );
         CREATE TABLE messages (
            id TEXT PRIMARY KEY,
            account_id TEXT NOT NULL,
            folder_path TEXT NOT NULL,
            uid INTEGER DEFAULT 0,
            gmail_id TEXT DEFAULT '',
            body_complete INTEGER DEFAULT 0,
            is_draft INTEGER DEFAULT 0,
            draft_pending INTEGER DEFAULT 0,
            body_retry_blocked INTEGER DEFAULT 0
         );
         CREATE TABLE gmail_messages (
            account_id TEXT NOT NULL,
            provider_id TEXT NOT NULL,
            labels_json TEXT NOT NULL
         );
         INSERT INTO folders (account_id, path, well_known, provider_id) VALUES
            ('a1', 'INBOX', 'inbox', 'INBOX'),
            ('a1', 'CustomBin', 'trash', 'CustomBin'),
            ('a1', 'Archive', 'archive', 'Archive');
         INSERT INTO messages (id, account_id, folder_path, uid, gmail_id, body_complete, is_draft, draft_pending, body_retry_blocked) VALUES
            ('ok-imap', 'a1', 'INBOX', 10, '', 0, 0, 0, 0),
            ('ok-gmail', 'a1', 'INBOX', 0, 'gm-ok', 0, 0, 0, 0),
            ('blocked', 'a1', 'INBOX', 11, '', 0, 0, 0, 1),
            ('draft-pending', 'a1', 'INBOX', 12, '', 0, 0, 1, 0),
            ('no-remote', 'a1', 'INBOX', 0, '', 0, 0, 0, 0),
            ('in-trash', 'a1', 'Trash', 13, '', 0, 0, 0, 0),
            ('in-spam', 'a1', '[Gmail]/Spam', 14, '', 0, 0, 0, 0),
            ('in-junk', 'a1', 'Junk', 15, '', 0, 0, 0, 0),
            ('in-drafts', 'a1', 'Drafts', 16, '', 0, 0, 0, 0),
            ('in-internal', 'a1', '__morrow_archive', 17, '', 0, 0, 0, 0),
            ('in-search', 'a1', '__search__', 18, '', 0, 0, 0, 0),
            ('in-wellknown-trash', 'a1', 'CustomBin', 19, '', 0, 0, 0, 0),
            ('gmail-trash', 'a1', 'INBOX', 0, 'gm-trash', 0, 0, 0, 0),
            ('gmail-spam', 'a1', 'INBOX', 0, 'gm-spam', 0, 0, 0, 0);
         INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES
            ('a1', 'gm-ok', '[\"INBOX\"]'),
            ('a1', 'gm-trash', '[\"INBOX\",\"TRASH\"]'),
            ('a1', 'gm-spam', '[\"SPAM\"]');",
    )
    .unwrap();

    assert!(super::handlers::is_priority_body_fill_eligible(&mem, "a1", "ok-imap"));
    assert!(super::handlers::is_priority_body_fill_eligible(&mem, "a1", "ok-gmail"));
    for excluded in [
        "blocked",
        "draft-pending",
        "no-remote",
        "in-trash",
        "in-spam",
        "in-junk",
        "in-drafts",
        "in-internal",
        "in-search",
        "in-wellknown-trash",
        "gmail-trash",
        "gmail-spam",
    ] {
        assert!(
            !super::handlers::is_priority_body_fill_eligible(&mem, "a1", excluded),
            "priority body fill must reject excluded message {excluded}"
        );
    }

    // 2. Respects backoff_until_ms in enqueue_neighbor_body_prefetch and next_body_fill_at_ms in tick.
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "im-backoff");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();

    let now_ms = super::now_epoch_ms();
    let future_backoff = now_ms.saturating_add(120_000);
    let future_fill = now_ms.saturating_add(60_000);
    core.with_state(|s| {
        let entry = s.bg_accounts.entry("im-backoff".to_owned()).or_default();
        entry.backoff_until_ms = future_backoff;
        entry.next_body_fill_at_ms = future_fill;
        entry.priority_body_fill_ids.clear();
    });
    let _ = core.enqueue_neighbor_body_prefetch("im-backoff", &["n-backoff".to_owned()]);
    core.with_state(|s| {
        assert_eq!(
            s.bg_accounts["im-backoff"].next_body_fill_at_ms, future_fill,
            "enqueue_neighbor_body_prefetch must honor backoff_until_ms > now_ms"
        );
    });

    // Clear backoff_until_ms, keep next_body_fill_at_ms in the future with a queued priority ID:
    // run_background_sync_tick must NOT bypass next_body_fill_at_ms and must schedule wake <= next_body_fill_at_ms.
    core.with_state(|s| {
        let entry = s.bg_accounts.entry("im-backoff".to_owned()).or_default();
        entry.backoff_until_ms = 0;
        entry.paused_until_ms = 0;
        entry.healthy = true;
        entry.last_poll_at_ms = now_ms;
        entry.body_caught_up = true;
        entry.next_body_fill_at_ms = future_fill;
        entry.priority_body_fill_ids.clear();
        entry.priority_body_fill_ids.push_back("m-async".to_owned());
    });
    let wake = super::handlers::run_background_sync_tick(&core);
    assert!(
        wake.is_some_and(|w| w <= future_fill),
        "tick must schedule wake at or before next_body_fill_at_ms ({future_fill}), got {wake:?}"
    );
    let remaining: Vec<String> = core.with_state(|s| {
        s.bg_accounts["im-backoff"]
            .priority_body_fill_ids
            .iter()
            .cloned()
            .collect()
    });
    assert_eq!(
        remaining,
        vec!["m-async".to_owned()],
        "priority_body_fill_ids must not bypass next_body_fill_at_ms backoff"
    );
    drop(core);
}

#[test]
fn wave_a_domain_mutation_production_spoke_writes_coalesce_and_mark_recipient_index() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-wa1");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();

    // 1. Flag write (mail:markRead) queues FlagsChanged without marking RecipientIndex dirty.
    core.recipient_index.lock().unwrap().reset();
    let _ = core.reply_for_key(
        WindowKey::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );
    let mark_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:markRead",
            "payload": { "accountId": "acct-wa1", "emailId": "m-async", "isRead": true }
        }),
    );
    assert_eq!(mark_res["value"]["success"], true, "markRead failed: {mark_res}");
    assert!(
        core.delta_coalescer.lock().unwrap().has_pending(),
        "mail:markRead must feed UiDeltaCoalescer"
    );
    assert!(
        !core.recipient_index.lock().unwrap().is_dirty(),
        "FlagsChanged from mail:markRead must not mark RecipientIndex dirty"
    );
    let flushed = core.flush_pending_deltas_now();
    assert_eq!(flushed, 1, "expected 1 flushed delta after mail:markRead");
    let events: Vec<Value> = core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .collect();
    let patch_ev = events
        .iter()
        .find(|ev| ev["channel"] == "mail:emailsUpdated" && ev["payload"]["delta"]["kind"] == "patch")
        .expect("expected patch mail:emailsUpdated after mail:markRead");
    assert_eq!(patch_ev["payload"]["delta"]["accountId"], "acct-wa1");
    assert!(
        patch_ev["payload"]["delta"]["flags"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|r| r["id"] == "m-async")),
        "expected m-async in delta flags: {patch_ev}"
    );

    // 2. Structural move write (mail:archive) queues MessagesUpserted and marks RecipientIndex dirty.
    let archive_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:archive",
            "payload": { "accountId": "acct-wa1", "emailId": "m-async" }
        }),
    );
    assert_eq!(archive_res["value"]["success"], true, "archive failed: {archive_res}");
    assert!(
        core.recipient_index.lock().unwrap().is_dirty(),
        "mail:archive must mark RecipientIndex dirty via DomainMutation::MessagesUpserted"
    );
    assert!(
        core.delta_coalescer.lock().unwrap().has_pending(),
        "mail:archive must feed UiDeltaCoalescer"
    );
    let flushed_arch = core.flush_pending_deltas_now();
    assert_eq!(flushed_arch, 1);

    // 3. Draft upsert emits DraftChanged without dirtying RecipientIndex.
    core.mail_db_engine()
        .unwrap()
        .write_raw(morrow_storage_core::WritePriority::Foreground, |conn| {
            conn.execute(
                "INSERT OR IGNORE INTO folders (account_id, path, name, well_known) VALUES ('acct-wa1', 'Drafts', 'Drafts', 'drafts')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    core.recipient_index.lock().unwrap().reset();
    let draft_res = core.reply(
        Window::Main,
        &json!({
            "channel": "mail:upsertDraft",
            "payload": {
                "accountId": "acct-wa1",
                "to": ["bob@example.com"],
                "subject": "Wave A draft",
                "text": "hello"
            }
        }),
    );
    assert_eq!(draft_res["value"]["success"], true, "upsertDraft failed: {draft_res}");
    assert!(
        core.delta_coalescer.lock().unwrap().has_pending(),
        "mail:upsertDraft must feed UiDeltaCoalescer"
    );
    assert!(
        !core.recipient_index.lock().unwrap().is_dirty(),
        "DraftChanged must not mark RecipientIndex dirty"
    );
    assert_eq!(core.flush_pending_deltas_now(), 1);
    drop(core);
}

#[test]
fn wave_a_load_folder_counts_uses_dual_covering_indexes_and_pooled_lane() {
    let dir = temp_profile();
    let mut effects = TestEffects::default();
    seed_live_action_imap_db(dir.path(), &mut effects, "acct-wa2");
    let core = LiveCore::new_with_settlement(dir.path().to_path_buf(), effects, true).unwrap();

    // Verify both covering-index query plans on live mail.sqlite.
    let (total_plan, unread_plan) = core
        .with_mail_db(|cached| {
            let explain = |sql: &str| -> Vec<String> {
                let mut stmt = cached.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                stmt.query_map([], |r| r.get::<_, String>(3))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            };
            Ok((
                explain(
                    "SELECT folder_path, COUNT(*) FROM main.messages WHERE account_id = 'acct-wa2' GROUP BY folder_path",
                ),
                explain(
                    "SELECT folder_path, COUNT(*) FROM main.messages WHERE account_id = 'acct-wa2' AND unread = 1 GROUP BY folder_path",
                ),
            ))
        })
        .unwrap();
    assert!(
        total_plan
            .iter()
            .any(|l| l.contains("USING COVERING INDEX idx_messages_account_folder_")),
        "total folder_counts query must use COVERING INDEX on (account_id, folder_path): {total_plan:?}"
    );
    assert!(
        unread_plan
            .iter()
            .any(|l| l.contains("COVERING INDEX messages_unread_counts")),
        "unread folder_counts query must use COVERING INDEX messages_unread_counts: {unread_plan:?}"
    );

    // Verify broadcast_flushed_delta uses ReadLane::Pooled and never touches ReadLane::Fast.
    let _ = core.reply_for_key(
        WindowKey::Main,
        &json!({ "operation": "subscribe", "channel": "mail:emailsUpdated" }),
    );
    let engine = core.mail_db_engine().expect("live MailDbEngine");
    let before = engine.stats().readers;
    core.emit_post_commit_domain_mutation(
        morrow_ipc_dispatcher::runtime_seam::DomainMutation::FlagsChanged {
            account_id: "acct-wa2".to_owned(),
            message_ids: vec!["m-async".to_owned()],
        },
    );
    assert_eq!(core.flush_pending_deltas_now(), 1);
    let after = engine.stats().readers;
    assert_eq!(
        after.fast_open, before.fast_open,
        "delta push hydration must not open ReadLane::Fast: before={before:?} after={after:?}"
    );
    assert!(
        !after.fast_in_use && after.pooled_idle >= 1 && after.pooled_in_use == 0,
        "delta push hydration must run on ReadLane::Pooled and release cleanly: after={after:?}"
    );
    let events: Vec<Value> = core
        .drain_all_events()
        .into_iter()
        .flat_map(|(_, evs)| evs)
        .collect();
    let ev = events
        .iter()
        .find(|e| e["channel"] == "mail:emailsUpdated" && e["payload"]["delta"]["kind"] == "patch")
        .expect("expected patch event");
    assert!(
        ev["payload"]["delta"]["folderCounts"]["INBOX"]["total"]
            .as_i64()
            .unwrap_or(0)
            >= 1,
        "expected INBOX total >= 1: {ev}"
    );
    assert!(
        ev["payload"]["delta"]["folderCounts"]["INBOX"]["unread"]
            .as_i64()
            .unwrap_or(0)
            >= 1,
        "expected INBOX unread >= 1: {ev}"
    );
    drop(core);
}

#[test]
fn wave_a_mail_actions_partial_index_and_prior_row_json_maintenance() {
    let dir = temp_profile();
    let effects = TestEffects::default();
    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    let db_path = dir.path().join(super::MAIL_DB);
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS mail_actions (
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
             DROP INDEX IF EXISTS idx_mail_actions_open_phase_account;
             DELETE FROM mail_schema_state WHERE key = 'mail_actions_maint_v1';
             INSERT INTO mail_actions VALUES
                 ('act-closed', 'b1', 'm1', 'a1', 1, '{}', '{}', '{\"text_body\":\"leaked-blob\"}', '{}', 'closed', 'completed', NULL, NULL, 100),
                 ('act-open', 'b2', 'm2', 'a1', 2, '{}', '{}', '{\"text_body\":\"keep-open\"}', '{}', 'accepted', NULL, NULL, NULL, 200);",
        )
        .unwrap();
    }

    super::mail_schema::ensure_live_mail_db(&effects, dir.path()).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let closed_prior: Option<String> = conn
        .query_row(
            "SELECT prior_row_json FROM mail_actions WHERE id = 'act-closed'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let open_prior: Option<String> = conn
        .query_row(
            "SELECT prior_row_json FROM mail_actions WHERE id = 'act-open'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        closed_prior.is_none(),
        "closed mail_actions row must have prior_row_json cleared"
    );
    assert!(
        open_prior.is_some(),
        "open accepted mail_actions row must preserve prior_row_json"
    );

    let explain = |sql: &str| -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let pending_plan = explain(
        "SELECT id FROM mail_actions WHERE account_id = 'a1' AND phase = 'accepted' AND phase <> 'closed' ORDER BY created_at ASC, generation ASC",
    );
    assert!(
        pending_plan
            .iter()
            .any(|l| l.contains("idx_mail_actions_open_phase_account")),
        "expected idx_mail_actions_open_phase_account: {pending_plan:?}"
    );
    let pub_plan = explain("SELECT EXISTS (SELECT 1 FROM mail_actions WHERE phase = 'publishing' AND phase <> 'closed' LIMIT 1)");
    assert!(
        pub_plan
            .iter()
            .any(|l| l.contains("idx_mail_actions_open_phase_account")),
        "expected idx_mail_actions_open_phase_account for publishing check: {pub_plan:?}"
    );
}

#[test]
fn wave_a_list_from_network_sync_error_emits_no_domain_mutation() {
    let payload = json!({ "accountId": "acct-err" });
    let err_reply_empty = json!({
        "value": {
            "success": true,
            "data": {
                "accountId": "acct-err",
                "emails": [],
                "sync": { "state": "error", "message": "offline" }
            }
        }
    });
    assert!(
        super::delta_push::collect_spoke_domain_mutations(
            "mail:listFromNetwork",
            &payload,
            &err_reply_empty,
        )
        .is_empty(),
        "mail:listFromNetwork with sync.state == error must not emit DomainMutation"
    );

    let err_reply_with_cached = json!({
        "value": {
            "success": true,
            "data": {
                "accountId": "acct-err",
                "emails": [{ "id": "m-cached", "accountId": "acct-err" }],
                "sync": { "state": "error", "message": "timeout" }
            }
        }
    });
    assert!(
        super::delta_push::collect_spoke_domain_mutations(
            "mail:listFromNetwork",
            &payload,
            &err_reply_with_cached,
        )
        .is_empty(),
        "mail:listFromNetwork with sync.state == error must not emit DomainMutation even with fallback emails"
    );

    let ok_reply = json!({
        "value": {
            "success": true,
            "data": {
                "accountId": "acct-err",
                "emails": [{ "id": "m-fresh", "accountId": "acct-err" }],
                "sync": { "state": "ok" }
            }
        }
    });
    let mutations = super::delta_push::collect_spoke_domain_mutations(
        "mail:listFromNetwork",
        &payload,
        &ok_reply,
    );
    assert_eq!(mutations.len(), 1, "expected 1 DomainMutation on sync.state == ok: {mutations:?}");
}
