use crate::dev_profile::{self, LaunchMode, MailView};
#[path = "cached_mail.rs"]
mod cached_mail;
#[path = "isolated_mail.rs"]
mod isolated_mail;
#[path = "local_folders.rs"]
mod local_folders;
#[path = "template_snapshot.rs"]
mod template_snapshot;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const ROWS: &str = r#"[
  {"id":"alpha","name":"alpha","subject":"多語 🌱","htmlBody":"<p><strong>Two &amp; 三</strong></p>"},
  {"id":"zulu","name":"Zulu","subject":"Plain","htmlBody":"<p>One</p>"}
]"#;
const ACCOUNT_ID: &str = "populated";
const BRIDGE_REQUEST_BYTES: usize = 4096;
const INBOX_ID: &str = "fixture-inbox";
const ARCHIVE_ID: &str = "fixture-archive";
const MESSAGE_ID: &str = "fixture-message";

fn summary() -> Value {
    json!({
        "id": MESSAGE_ID, "accountId": ACCOUNT_ID, "folderId": ARCHIVE_ID,
        "subject": "Native fixture message", "from": "sender@example.test",
        "date": "2026-01-01T12:00:00Z", "unread": false, "hasBody": true
    })
}

pub struct Desktop {
    templates: PathBuf,
    dev_profile: Option<PathBuf>,
    isolated_mail: Option<isolated_mail::IsolatedMail>,
    theme: Option<&'static str>,
    snooze: Option<bool>,
    conversation_view: Option<bool>,
    compact_message_list: Option<bool>,
    show_folder_chips: Option<bool>,
    date_format: Option<&'static str>,
    time_format: Option<&'static str>,
    mail_view: Option<MailView>,
    mail_hidden_columns: Option<Vec<&'static str>>,
    reader_seed: Option<Value>,
    fixture_reads: usize,
    rust_reads: usize,
}

#[derive(Deserialize)]
struct Request {
    channel: String,
    payload: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TemplateMailbox {
    account_id: String,
}

impl Desktop {
    pub fn new(templates: PathBuf, root: &Path, mode: LaunchMode) -> io::Result<Self> {
        let mut dev_profile = None;
        let mut isolated_mail = None;
        let mut snooze = None;
        let mut conversation_view = None;
        let mut compact_message_list = None;
        let mut show_folder_chips = None;
        let mut date_format = None;
        let mut time_format = None;
        let mut mail_view = None;
        let mut mail_hidden_columns = None;
        let theme = match mode {
            LaunchMode::Default => None,
            LaunchMode::IsolatedMail(path) => {
                isolated_mail = Some(isolated_mail::IsolatedMail::new(path));
                None
            }
            LaunchMode::WriterSnapshot { .. } => {
                isolated_mail = Some(isolated_mail::IsolatedMail::from_writer(
                    io::stdin().lock(),
                    io::stdout().lock(),
                )?);
                None
            }
            LaunchMode::Smoke => {
                let settings = fs::read(root.join("rust/desktop-fixture/profile/settings.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                Some(
                    match settings.as_ref().and_then(|value| value["theme"].as_str()) {
                        Some(theme) if theme.trim().eq_ignore_ascii_case("dark") => "dark",
                        _ => "light",
                    },
                )
            }
            LaunchMode::DevProfile(path) => {
                let settings = dev_profile::read_settings(&path)?;
                snooze = Some(settings.snooze);
                conversation_view = Some(settings.conversation_view);
                compact_message_list = Some(settings.compact_message_list);
                show_folder_chips = Some(settings.show_folder_chips);
                date_format = Some(settings.date_format);
                time_format = Some(settings.time_format);
                mail_view = Some(settings.mail_view);
                mail_hidden_columns = Some(settings.mail_hidden_columns);
                dev_profile = Some(path);
                Some(settings.theme)
            }
        };
        Ok(Self {
            templates,
            dev_profile,
            isolated_mail,
            theme,
            snooze,
            conversation_view,
            compact_message_list,
            show_folder_chips,
            date_format,
            time_format,
            mail_view,
            mail_hidden_columns,
            reader_seed: None,
            fixture_reads: 0,
            rust_reads: 0,
        })
    }

    pub fn reply(&mut self, request: &str) -> Value {
        self.reply_from(request, false)
    }

    pub fn reply_reader(&mut self, request: &str) -> Value {
        self.reply_from(request, true)
    }

    fn reply_from(&mut self, request: &str, reader: bool) -> Value {
        if request.len() > BRIDGE_REQUEST_BYTES {
            return json!({ "error": "Invalid bridge request" });
        }
        match serde_json::from_str::<Request>(request) {
            Ok(request) => {
                if reader {
                    return match self.reader_reply(request) {
                        Ok(value) => json!({ "value": value }),
                        Err(error) => json!({ "error": error }),
                    };
                }
                if request.channel == "reader:open" {
                    let payload = request.payload.unwrap_or(Value::Null);
                    if let Err(error) =
                        self.message(&payload["accountId"], &payload["messageId"], false)
                    {
                        return json!({ "error": error });
                    }
                    if self.reader_seed.is_some() {
                        return json!({ "error": "Fixture Reader is already open" });
                    }
                    self.reader_seed = Some(json!({
                        "accountId": payload["accountId"], "messageId": payload["messageId"],
                        "keepUnread": payload["keepUnread"].as_bool().unwrap_or(false),
                    }));
                    return json!({ "value": { "ok": true }, "openReader": true });
                }
                let sync_status_read = request.channel == "mail:getSyncStatus";
                match self.invoke(request) {
                    // A read triggers one host notification without a timer or a live sync.
                    Ok(value) if sync_status_read && self.isolated_mail.is_none() => json!({
                        "value": value,
                        "syncStatus": { "accountId": "populated", "state": "done", "message": "Fixture folder checked" }
                    }),
                    Ok(value) => json!({ "value": value }),
                    Err(error) => json!({ "error": error }),
                }
            }
            Err(_) => json!({ "error": "Invalid bridge request" }),
        }
    }

    pub fn close_reader(&mut self) {
        self.reader_seed = None;
    }

    fn reader_reply(&mut self, request: Request) -> Result<Value, &'static str> {
        let seed = self.reader_seed.as_ref().ok_or("Reader is closed")?;
        let payload = request.payload.as_ref().unwrap_or(&Value::Null);
        match request.channel.as_str() {
            "reader:pullSeed" => Ok(seed.clone()),
            "morrow:configGetConversationViewEnabled" => Ok(Value::Null),
            "morrow:configGetSnoozeEffective" => Ok(Value::Null),
            // Account-wide reads stay in the main window, even with --dev-profile.
            "mail:localFolders" | "mail:listSnoozed" => {
                Ok(json!({ "success": true, "data": null }))
            }
            "mail:openEmail"
                if payload["accountId"] != seed["accountId"]
                    || payload["emailId"] != seed["messageId"] =>
            {
                Err("Unknown fixture message")
            }
            "mail:openEmail" => self.open_email(payload, true),
            "mail:readCachedBody"
                if self
                    .isolated_mail
                    .as_ref()
                    .is_some_and(isolated_mail::IsolatedMail::is_checkpoint) =>
            {
                if payload["accountId"] != seed["accountId"]
                    || payload["emailId"] != seed["messageId"]
                {
                    return Err("Unknown fixture message");
                }
                self.invoke(request)
            }
            "mail:previewAttachmentData" if self.dev_profile.is_some() => {
                let result = self.preview_attachment(seed, payload);
                Ok(match result {
                    Ok(data) => json!({ "success": true, "data": data }),
                    Err((code, message)) => json!({
                        "success": false, "error": { "code": code, "message": message, "status": 0, "retryable": false }
                    }),
                })
            }
            channel if Self::window_boot_read(channel) => self.invoke(request),
            _ => Err("Unsupported channel"),
        }
    }

    pub fn reply_compose(&mut self, body: &str) -> Value {
        let result = if body.len() > BRIDGE_REQUEST_BYTES {
            Err("Invalid bridge request")
        } else {
            match serde_json::from_str::<Request>(body) {
                Ok(request)
                    if Self::window_boot_read(&request.channel)
                        || request.channel == "mail:suggestRecipients" =>
                {
                    self.invoke(request)
                }
                _ => Err("Unsupported channel"),
            }
        };
        match result {
            Ok(value) => json!({ "value": value }),
            Err(error) => json!({ "error": error }),
        }
    }

    fn window_boot_read(channel: &str) -> bool {
        matches!(
            channel,
            "mail:listAccounts"
                | "config:getTheme"
                | "morrow:configGetAccent"
                | "morrow:configGetAiWriteAutoOpenOnReply"
                | "morrow:configGetAutoLoadRemoteImages"
                | "morrow:configGetCompactMessageList"
                | "morrow:configGetComposeQuoteWidth"
                | "morrow:configGetDateFormat"
                | "morrow:configGetDefaultScheduleDelayMinutes"
                | "morrow:configGetLayoutPanes"
                | "morrow:configGetMailNotificationPreview"
                | "morrow:configGetMailNotificationsEnabled"
                | "morrow:configGetMarkReadCompletesAgentTodos"
                | "morrow:configGetShowFolderChips"
                | "morrow:configGetSidebarAccountFoldersExpanded"
                | "morrow:configGetSidebarCollapsedFolders"
                | "morrow:configGetSidebarGmailFoldersExpanded"
                | "morrow:configGetSidebarOutlookFoldersExpanded"
                | "morrow:configGetSyncHorizonDays"
                | "morrow:configGetTimeFormat"
                | "morrow:configGetTranslateTargetLanguage"
                | "morrow:configGetUndoSendDelaySeconds"
        )
    }

    pub fn counts(&self) -> (usize, usize) {
        (self.fixture_reads, self.rust_reads)
    }

    fn list_templates(&mut self, mailbox: Option<TemplateMailbox>) -> Option<Value> {
        let mailbox = mailbox.as_ref().map(|mailbox| mailbox.account_id.as_str());
        let mut command = Command::new(&self.templates);
        let input = if let Some(profile) = &self.dev_profile {
            match template_snapshot::read(profile, mailbox).ok()? {
                Some(snapshot) => {
                    command.arg("--dev-snapshot-stdin");
                    snapshot
                }
                None => serde_json::to_vec(&json!({ "ready": false, "rows": null })).ok()?,
            }
        } else {
            let rows = match mailbox {
                Some("populated") => serde_json::from_str(ROWS).ok()?,
                Some("empty") => json!([]),
                _ => Value::Null,
            };
            serde_json::to_vec(&json!({ "ready": true, "rows": rows })).ok()?
        };
        // shortcut: bounded development input, use async dispatch and a deadline for live data.
        command.env_clear();
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .ok()?;
        let sent = child
            .stdin
            .take()
            .expect("piped Templates stdin")
            .write_all(&input);
        let output = child.wait_with_output().ok()?;
        sent.ok()?;
        if !output.status.success() {
            return None;
        }
        let reply = serde_json::from_slice(&output.stdout).ok()?;
        self.rust_reads += 1;
        Some(reply)
    }

    fn invoke(&mut self, request: Request) -> Result<Value, &'static str> {
        let success = |data| json!({ "success": true, "data": data });
        let payload = request.payload.as_ref().unwrap_or(&Value::Null);
        if let Some(mail) = &self.isolated_mail {
            match request.channel.as_str() {
                "mail:listAccounts" | "mail:listFromCache" | "mail:search" | "mail:searchLocal" => {
                    return mail.invoke(&request.channel, payload).map(success);
                }
                "mail:readCachedBody" | "mail:searchSender" | "mail:suggestRecipients"
                    if mail.is_checkpoint() =>
                {
                    return mail.invoke(&request.channel, payload);
                }
                "mail:listThreadMessages" if mail.is_checkpoint() => {
                    return mail.invoke(&request.channel, payload).map(success);
                }
                "mail:listTemplates" | "mail:listThreadMessages" => return Ok(success(json!([]))),
                _ => {}
            }
        }
        let fixture = match request.channel.as_str() {
            "mail:listTemplates" => {
                let mailbox = serde_json::from_value(request.payload.unwrap_or(Value::Null)).ok();
                return self
                    .list_templates(mailbox)
                    .ok_or("Templates helper failed");
            }
            "mail:listAccounts" => {
                let mut folders = [
                    json!({ "id": INBOX_ID, "name": "Fixture Inbox", "wellKnownName": "inbox" }),
                    json!({ "id": ARCHIVE_ID, "name": "Fixture Archive", "wellKnownName": "archive" }),
                ];
                if self.dev_profile.is_some() {
                    for folder in &mut folders {
                        folder["chip"] = json!(true);
                    }
                }
                success(json!([{
                    "id": ACCOUNT_ID, "email": "populated@example.test", "profile": "custom",
                    "folders": { "primary": folders }
                }]))
            }
            "mail:listFromCache" => {
                let emails = match (payload["accountId"].as_str(), payload["folderId"].as_str()) {
                    (Some(ACCOUNT_ID), Some(INBOX_ID)) => vec![],
                    (Some(ACCOUNT_ID), Some(ARCHIVE_ID)) => vec![summary()],
                    _ => return Err("Unknown fixture folder"),
                };
                if let Some(profile) = &self.dev_profile {
                    let snapshot = dev_profile::read_sqlite_snapshot(profile, "cached-mail.sqlite")
                        .map_err(|_| "Invalid cached mail snapshot")?;
                    if let Some(snapshot) = snapshot {
                        return cached_mail::page(&snapshot, payload).map(success);
                    }
                }
                success(json!({ "emails": emails, "total": emails.len(), "initialSyncDone": true }))
            }
            "mail:openEmail" => return self.open_email(payload, false),
            "mail:listThreadMessages" => self.thread(Self::thread_request(payload)?)?,
            "mail:listSnoozed" => {
                if let Some(profile) = &self.dev_profile {
                    let mut records = vec![];
                    if payload["accountId"].as_str() == Some(ACCOUNT_ID) {
                        let snapshot =
                            dev_profile::read_sqlite_snapshot(profile, "cached-mail.sqlite")
                                .map_err(|_| "Invalid cached mail snapshot")?;
                        if let Some(snapshot) = snapshot {
                            records = cached_mail::active_snoozes(&snapshot, ACCOUNT_ID)
                                .map_err(|_| "Invalid cached mail snapshot")?;
                        }
                    }
                    success(json!({ "records": records }))
                } else {
                    success(Value::Null)
                }
            }
            "mail:listImapSmtpPresets" => success(
                serde_json::from_str(include_str!("../../shared/imap-smtp-preset-cards.json"))
                    .map_err(|_| "Invalid IMAP/SMTP preset catalog")?,
            ),
            "mail:localFolders" if self.dev_profile.is_some() => {
                let profile = self
                    .dev_profile
                    .as_deref()
                    .expect("development profile present");
                let helper = self.templates.with_file_name(if cfg!(windows) {
                    "morrow-local-folder-list.exe"
                } else {
                    "morrow-local-folder-list"
                });
                return Ok(local_folders::list(
                    |filename| dev_profile::open_profile_file(profile, filename),
                    &helper,
                    request.payload,
                ));
            }
            "mail:getBodySyncStatus"
            | "mail:getSyncStatus"
            | "mail:oauthStatus"
            | "mail:localFolders"
            | "mail:takeNotificationTarget"
            | "mail:listScheduled" => success(Value::Null),
            "morrow:configGetOnboarding" => json!({ "status": "existing" }),
            "morrow:configGetChangelogSeen" | "app:getVersion" => json!("1.0.0"),
            "config:getTheme" => json!(self.theme),
            "morrow:configGetSnoozeEffective" => json!(self.snooze),
            "morrow:configGetConversationViewEnabled" => json!(self.conversation_view),
            "morrow:configGetDateFormat" => json!(self.date_format),
            "morrow:configGetTimeFormat" => json!(self.time_format),
            "morrow:configGetMailView" => json!(self.mail_view),
            "morrow:configGetMailHiddenColumns" => json!(self.mail_hidden_columns),
            "morrow:configGetCompactMessageList" => json!(self.compact_message_list),
            "morrow:configGetShowFolderChips" => json!(self.show_folder_chips),
            "host:updateGetState"
            | "morrow:configGetAccent"
            | "morrow:configGetAiWriteAutoOpenOnReply"
            | "morrow:configGetAutoLoadRemoteImages"
            | "morrow:configGetComposeQuoteWidth"
            | "morrow:configGetDefaultScheduleDelayMinutes"
            | "morrow:configGetLayoutPanes"
            | "morrow:configGetMailColumnOrder"
            | "morrow:configGetMailColumnWidths"
            | "morrow:configGetMailNotificationPreview"
            | "morrow:configGetMailNotificationsEnabled"
            | "morrow:configGetMarkReadCompletesAgentTodos"
            | "morrow:configGetSidebarAccountFoldersExpanded"
            | "morrow:configGetSidebarCollapsedFolders"
            | "morrow:configGetSidebarGmailFoldersExpanded"
            | "morrow:configGetSidebarOutlookFoldersExpanded"
            | "morrow:configGetSyncHorizonDays"
            | "morrow:configGetTranslateTargetLanguage"
            | "morrow:configGetUndoSendDelaySeconds" => Value::Null,
            _ => return Err("Unsupported channel"),
        };
        self.fixture_reads += 1;
        Ok(fixture)
    }

    fn open_email(&mut self, payload: &Value, reader: bool) -> Result<Value, &'static str> {
        let data = if let Some(mail) = self
            .isolated_mail
            .as_ref()
            .filter(|mail| mail.is_checkpoint())
        {
            mail.invoke("mail:openEmail", payload)?
        } else {
            let email = self.message(&payload["accountId"], &payload["emailId"], reader)?;
            json!({ "email": email, "isThread": false, "threadMessages": [] })
        };
        self.fixture_reads += 1;
        Ok(json!({ "success": true, "data": data }))
    }

    fn preview_attachment(
        &self,
        seed: &Value,
        payload: &Value,
    ) -> Result<Value, (&'static str, &'static str)> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        struct Preview<'a> {
            account_id: &'a str,
            email_id: &'a str,
            message_id: Option<&'a str>,
            attachment_id: &'a str,
            filename: Option<&'a str>,
            #[serde(rename = "requestId")]
            _request_id: Option<&'a str>,
        }

        const INVALID: (&str, &str) = ("invalid", "Select a ZIP attachment in the message reader.");
        const MISSING: (&str, &str) = ("not-found", "That attachment is no longer available.");
        let query = Preview::deserialize(payload).map_err(|_| INVALID)?;
        if seed["accountId"] != query.account_id
            || seed["messageId"] != query.email_id
            || query.message_id.is_some_and(|id| id != query.email_id)
            || query.attachment_id.is_empty()
        {
            return Err(MISSING);
        }
        let profile = self.dev_profile.as_deref().ok_or(MISSING)?;
        let snapshot = dev_profile::read_sqlite_snapshot(profile, "cached-mail.sqlite")
            .map_err(|_| ("invalid-data-preview", "Invalid cached mail snapshot"))?
            .ok_or(MISSING)?;
        cached_mail::preview_zip(
            &snapshot,
            query.account_id,
            query.email_id,
            query.attachment_id,
            query.filename,
        )
    }

    fn message(&self, account: &Value, id: &Value, reader: bool) -> Result<Value, &'static str> {
        if let Some(mail) = &self.isolated_mail {
            let mut data = mail.invoke(
                "mail:openEmail",
                &json!({ "accountId": account, "emailId": id, "includeThread": false }),
            )?;
            return Ok(if mail.is_checkpoint() {
                data["email"].take()
            } else {
                data
            });
        }
        const UNKNOWN: &str = "Unknown fixture message";
        let id = id.as_str().filter(|id| !id.is_empty()).ok_or(UNKNOWN)?;
        if account.as_str() != Some(ACCOUNT_ID) {
            return Err(UNKNOWN);
        }
        if let Some(profile) = &self.dev_profile {
            let snapshot = dev_profile::read_sqlite_snapshot(profile, "cached-mail.sqlite")
                .map_err(|_| "Invalid cached mail snapshot")?;
            if let Some(snapshot) = snapshot {
                return cached_mail::body(&snapshot, ACCOUNT_ID, id, reader, false)
                    .map_err(|_| "Invalid cached mail snapshot")?
                    .ok_or(UNKNOWN);
            }
        }
        if id != MESSAGE_ID {
            return Err(UNKNOWN);
        }
        let mut email = summary();
        email["textBody"] = json!("Synthetic Reader body — 多語 🌱");
        email["bodyComplete"] = json!(true);
        Ok(email)
    }

    fn thread_request(payload: &Value) -> Result<cached_mail::Thread, &'static str> {
        if payload.is_null() {
            return Ok(cached_mail::Thread::default());
        }
        cached_mail::Thread::deserialize(payload)
            .map_err(|_| "Unsupported cached mail conversation")
    }

    fn thread(&self, query: cached_mail::Thread) -> Result<Value, &'static str> {
        let mut members = vec![];
        if query.account_id == ACCOUNT_ID && !query.thread_id.is_empty() {
            if let Some(profile) = &self.dev_profile {
                let snapshot = dev_profile::read_sqlite_snapshot(profile, "cached-mail.sqlite")
                    .map_err(|_| "Invalid cached mail snapshot")?;
                if let Some(snapshot) = snapshot {
                    let db = cached_mail::open_snapshot(&snapshot)
                        .map_err(|_| "Invalid cached mail snapshot")?;
                    members = cached_mail::thread(&db, &query, cached_mail::MessageScope::Fixture)
                        .map_err(|_| "Invalid cached mail snapshot")?;
                }
            }
        }
        Ok(json!({ "success": true, "data": members }))
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
#[ignore = "run via scripts/check-native-mail-search.cjs with a disposable Electron checkpoint"]
fn native_mail_search_smoke() -> io::Result<()> {
    use std::io::BufReader;

    let root = PathBuf::from(std::env::var_os("MORROW_NATIVE_SEARCH_ROOT").unwrap());
    let profile = PathBuf::from(std::env::var_os("MORROW_NATIVE_SEARCH_PROFILE").unwrap());
    let mut desktop = Desktop::new(PathBuf::new(), &root, LaunchMode::IsolatedMail(profile))?;
    let mut stock = Desktop::new(PathBuf::new(), &root, LaunchMode::Default)?;
    let suggestions = r#"{"channel":"mail:suggestRecipients","payload":{"query":"copy-lookup"}}"#;
    let sender =
        r#"{"channel":"mail:searchSender","payload":{"address":"history@example.invalid"}}"#;
    let unsupported = json!({ "error": "Unsupported channel" });
    assert_eq!(stock.reply(sender), unsupported);
    assert_eq!(stock.reply(suggestions), unsupported);
    assert_eq!(stock.reply_compose(suggestions), unsupported);
    assert_eq!(desktop.reply_compose(sender), unsupported);
    assert_eq!(
        desktop.reply_compose(suggestions),
        desktop.reply(suggestions)
    );

    let mut adapter = Command::new(concat!(env!("OUT_DIR"), "/morrow-webview"))
        .arg(root)
        .arg("--smoke")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let requests = BufReader::new(adapter.stdout.take().unwrap());
    let replies = adapter.stdin.take().unwrap();
    let served = crate::serve(&mut desktop, requests, replies);
    if served.is_err() {
        let _ = adapter.kill();
    }
    assert!(
        adapter.wait()?.success(),
        "WKWebView search comparison failed"
    );
    served
}
