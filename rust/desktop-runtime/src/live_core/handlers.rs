use std::{
    collections::{HashMap, HashSet},
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    slice,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use jiff::{
    civil::{Date, Time},
    tz::{AmbiguousOffset, TimeZone},
    Timestamp,
};
use morrow_attachment_store::{
    body_progress::{Account as BodyAccount, Identity as BodyIdentity, SnapshotInput},
    fs_nofollow,
};
use morrow_calendar_dates::dates::local_timezone;

use morrow_compose_assist::translate::language;
use morrow_ipc_dispatcher::{
    cancel::{CancelSurface, CancelToken},
    domain,
    event_bus::DocumentId,
    normalize_error,
    runtime_seam::{
        DomainMutation, DomainMutationSink, HttpClientHandle, HttpProfile, QoSLane, RuntimeHandle,
        StorageHandle,
    },
    session::{IpcSession, WindowKey},
    spoke::{validate_external_url, AsyncEventSink, HttpsProbeTransport, SpokeHost},
    Window,
};
use morrow_mail_engine::transport::{
    ensure_attachment_bytes_cached_cancellable,
    fetch_full_email_bodies_batch, fetch_raw_message_for_unsubscribe, grant_rules, is_online,
    sync_saved_draft_remote, BodyBatchStatus, BodyFetchOptions, TestLoopbackEndpoints,
};
use morrow_mail_protocol_parse::unsubscribe::{SourceRecord, StoredMetadata, UnsubscribeError};
use morrow_receipt_pdf::local_link;
use morrow_storage_core::{ReadLane, WritePriority};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};

use crate::{mail_list_table, private_checklist, settings};

use super::{
    ai_summary_translate,
    async_ipc::ActiveSpokeGuard,
    db, error_envelope, fts_sync,
    local_archive_read::{self, LOCAL_ACCOUNT_ID},
    now_epoch_ms, redact_debug_log_text, resolve_local_link_for_dir, ClipboardOutput, LiveCore,
    MailNotificationRequest, NotificationDelivery, NotificationStatusState, NotificationTarget,
    PlatformEffects, QueryLane, StoreUpdateError, LOCAL_LINK_UNAVAILABLE,
};

const OFFICIAL_RELEASES_URL: &str = "https://github.com/Coke1120/Morrow-Mail/releases/latest";
const MAX_DEBUG_EXPORT_BYTES: usize = 256 * 1024;
static DEBUG_EXPORT_SEQ: AtomicU64 = AtomicU64::new(1);
static CANCEL_REQUEST_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) struct CoreSpokeHost<'a, E: PlatformEffects> {
    pub(super) core: &'a LiveCore<E>,
    pub(super) window_key: WindowKey,
    pub(super) reader_seed: Option<Value>,
    pub(super) timeline_export_shell_authorized: bool,
    pub(super) cancellation: Option<Arc<AtomicBool>>,
    pub(super) cancel_token: Option<CancelToken>,
}

impl<'a, E: PlatformEffects> CoreSpokeHost<'a, E> {
    pub(super) fn new(core: &'a LiveCore<E>, window_key: WindowKey) -> Self {
        let reader_seed = core.with_state(|state| state.reader_seed.clone());
        Self {
            core,
            window_key,
            reader_seed,
            timeline_export_shell_authorized: false,
            cancellation: None,
            cancel_token: LiveCore::<E>::current_request_cancel_token(),
        }
    }
}

fn publish_window_event(
    session: &Mutex<IpcSession>,
    event_wake: &Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    window_key: WindowKey,
    channel: &str,
    payload: Value,
) {
    let published = {
        let mut guard = match session.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.document_for(window_key).is_none() {
            false
        } else {
            guard.publish_to_window(window_key, channel, payload).is_ok()
        }
    };
    if published {
        let wake = match event_wake.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(cb) = wake {
            cb();
        }
    }
}

impl<E: PlatformEffects> SpokeHost for CoreSpokeHost<'_, E> {
    fn profile_dir(&self) -> Option<&Path> {
        Some(&self.core.directory)
    }

    fn window(&self) -> Window {
        self.window_key.window()
    }

    fn reader_seed(&self) -> Option<&Value> {
        self.reader_seed.as_ref()
    }

    fn timeline_export_shell_authorized(&self) -> bool {
        self.timeline_export_shell_authorized
    }

    fn emit_event(&mut self, channel: &str, payload: Value) {
        if channel == "timeline:progress" {
            publish_window_event(
                &self.core.session,
                &self.core.event_wake,
                self.window_key,
                channel,
                payload,
            );
            return;
        }
        self.core.with_session(|session| {
            let _ = session.broadcast(channel, payload);
        });
        self.core.notify_event_wake();
    }

    fn async_event_sink(&self) -> Option<AsyncEventSink> {
        let session = Arc::clone(&self.core.session);
        let event_wake = Arc::clone(&self.core.event_wake);
        let window_key = self.window_key;
        Some(Arc::new(move |channel, payload| {
            publish_window_event(&session, &event_wake, window_key, channel, payload);
        }))
    }

    fn read_secret(&self, account: &str) -> Result<Option<String>, String> {
        self.core
            .with_effects(|effects| effects.read_secret(account))
    }

    fn write_secret(&mut self, account: &str, secret_json: &str) -> Result<(), String> {
        self.core
            .with_effects(|effects| effects.write_secret(account, secret_json))
    }

    fn delete_secret(&mut self, account: &str) -> Result<bool, String> {
        self.core
            .with_effects(|effects| effects.delete_secret(account))
    }

    fn diagnostics_note(&mut self, stage: &str, message: &str) {
        self.core.push_debug_line(stage, message);
    }

    fn list_accounts(&self) -> Result<Value, String> {
        self.core
            .with_slow_mail_db(|cached| {
                db::list_spoke_accounts_with_db(&cached.conn)
                    .map_err(|msg| super::error_envelope("mail_db", &msg))
            })
            .map_err(|envelope| {
                let code = envelope["error"]["code"].as_str().unwrap_or("mail_db");
                let msg = envelope["error"]["message"]
                    .as_str()
                    .unwrap_or("Synthetic database is unavailable.");
                format!("{code}: {msg}")
            })
    }

    fn open_external_url(&mut self, url: &str) -> Result<(), String> {
        let validated = validate_external_url(url)?;
        self.core.open_external_url(validated).map(|_| ())
    }

    fn probe_https_get(
        &mut self,
        endpoint: &str,
        timeout_ms: u64,
        max_bytes: usize,
    ) -> HttpsProbeTransport {
        probe_https_get_impl(&self.core.app_runtime, endpoint, timeout_ms, max_bytes)
    }

    fn active_request_cancellation(&self) -> Option<Arc<AtomicBool>> {
        self.cancellation
            .clone()
            .or_else(|| self.cancel_token.as_ref().map(CancelToken::cancelled_flag))
    }

    fn request_cancel_token(&self) -> Option<CancelToken> {
        self.cancel_token.clone().or_else(|| {
            Some(
                self.core
                    .app_runtime
                    .cancel_tree()
                    .window("*", self.window_key)
                    .child(),
            )
        })
    }

    fn qos_lane(&self) -> Option<QoSLane> {
        Some(QoSLane::Foreground)
    }

    fn runtime_handle(&self) -> Option<RuntimeHandle> {
        Some(self.core.app_runtime.as_runtime_handle())
    }

    fn storage_handle(&self) -> Option<StorageHandle> {
        self.core.storage_handle()
    }

    fn http_client_handle(&self, profile: HttpProfile) -> Option<HttpClientHandle> {
        Some(self.core.app_runtime.http_client_handle(profile))
    }

    fn domain_mutation_sink(&self) -> Option<DomainMutationSink> {
        Some(self.core.domain_mutation_sink())
    }

    fn load_local_archive_message(
        &self,
        email_id: &str,
    ) -> Result<Option<Value>, (String, String)> {
        self.core
            .with_effects(|effects| {
                local_archive_read::load_local_save_list_message(
                    effects,
                    &self.core.directory,
                    email_id,
                )
            })
            .map_err(|env| {
                (
                    env["error"]["code"]
                        .as_str()
                        .unwrap_or("local_archive")
                        .to_owned(),
                    env["error"]["message"]
                        .as_str()
                        .unwrap_or("Local archive unavailable.")
                        .to_owned(),
                )
            })
    }

    fn read_local_archive_attachment(
        &self,
        email_id: &str,
        attachment_id: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, (String, String)> {
        self.core
            .with_effects(|effects| {
                local_archive_read::read_local_attachment_blob_for_save_list(
                    effects,
                    &self.core.directory,
                    email_id,
                    attachment_id,
                    max_bytes,
                )
            })
            .map_err(|env| {
                (
                    env["error"]["code"]
                        .as_str()
                        .unwrap_or("local_archive")
                        .to_owned(),
                    env["error"]["message"]
                        .as_str()
                        .unwrap_or("Could not read local attachment.")
                        .to_owned(),
                )
            })
    }
}

struct LiveCoreTransferTransport<'a, E: PlatformEffects> {
    core: &'a LiveCore<E>,
    window_key: WindowKey,
}

impl<E: PlatformEffects> morrow_mbox_archive::ipc::TransferTransport
    for LiveCoreTransferTransport<'_, E>
{
    fn export_document(&self) -> Option<DocumentId> {
        self.core
            .with_session(|session| session.document_for(self.window_key))
    }

    fn verify_regular_dir(&self, dir: &Path) -> Result<(), String> {
        fs_nofollow::inspect_regular_dir(dir)
            .map(|_| ())
            .map_err(|err| err.message.to_owned())
    }

    fn verify_regular_single_link(
        &self,
        path: &Path,
        expected_size: Option<u64>,
    ) -> Result<(), String> {
        let identity = fs_nofollow::stat_regular_nofollow(path).map_err(|err| err.message)?;
        if expected_size.is_some_and(|size| size != identity.size) {
            return Err("The saved message file changed.".to_owned());
        }
        Ok(())
    }

    fn fetch_raw(
        &mut self,
        req: &morrow_mbox_archive::ipc::TransferFetchRequest,
    ) -> Result<Vec<u8>, morrow_mbox_archive::ipc::TransferFetchError> {
        let mut transport_host = CoreSpokeHost::new(self.core, self.window_key);
        let engine_req = morrow_mail_engine::transfer_io::TransferFetchRequest {
            account_id: req.account_id.clone(),
            folder_path: req.folder_path.clone(),
            uid: req.uid,
            uid_validity: req.uid_validity,
            gmail_id: req.gmail_id.clone(),
            max_bytes: req.max_bytes,
        };
        morrow_mail_engine::transfer_io::fetch_source_raw(&mut transport_host, &engine_req).map_err(
            |err| match err {
                morrow_mail_engine::transfer_io::TransferFetchError::Offline => {
                    morrow_mbox_archive::ipc::TransferFetchError::Offline
                }
                morrow_mail_engine::transfer_io::TransferFetchError::Failed { code, message } => {
                    morrow_mbox_archive::ipc::TransferFetchError::Failed { code, message }
                }
            },
        )
    }

    fn remove_source(
        &mut self,
        req: &morrow_mbox_archive::ipc::TransferRemoveRequest,
    ) -> morrow_mbox_archive::ipc::TransferRemoveOutcome {
        let mut transport_host = CoreSpokeHost::new(self.core, self.window_key);
        let engine_req = morrow_mail_engine::transfer_io::TransferRemoveRequest {
            account_id: req.account_id.clone(),
            email_id: req.email_id.clone(),
            folder_path: req.folder_path.clone(),
            uid: req.uid,
            uid_validity: req.uid_validity,
            gmail_id: req.gmail_id.clone(),
            rfc_message_id: req.rfc_message_id.clone(),
            source_key: req.source_key.clone(),
        };
        match morrow_mail_engine::transfer_io::remove_transfer_source(
            &mut transport_host,
            &engine_req,
        ) {
            morrow_mail_engine::transfer_io::TransferRemoveOutcome::Removed {
                cache_refresh_pending,
                detail,
            } => morrow_mbox_archive::ipc::TransferRemoveOutcome::Removed {
                cache_refresh_pending,
                detail,
            },
            morrow_mail_engine::transfer_io::TransferRemoveOutcome::NotRemoved { detail } => {
                morrow_mbox_archive::ipc::TransferRemoveOutcome::NotRemoved { detail }
            }
            morrow_mail_engine::transfer_io::TransferRemoveOutcome::Unknown { detail } => {
                morrow_mbox_archive::ipc::TransferRemoveOutcome::Unknown { detail }
            }
        }
    }
}

struct LiveCoreCrossMailboxTransport<'a, E: PlatformEffects> {
    core: &'a LiveCore<E>,
    window_key: WindowKey,
}

impl<E: PlatformEffects> morrow_mailbox_transfer::ipc::CrossMailboxImapTransport
    for LiveCoreCrossMailboxTransport<'_, E>
{
    fn connect_imap(
        &mut self,
        req: &morrow_mailbox_transfer::ipc::ImapConnectRequest,
    ) -> Result<
        morrow_mailbox_transfer::ipc::ImapStreamSession,
        morrow_mailbox_transfer::ipc::OpError,
    > {
        let mut transport_host = CoreSpokeHost::new(self.core, self.window_key);
        let engine_req = morrow_mail_engine::transfer_io::CrossMailboxImapRequest {
            account_id: req.account_id.clone(),
            username: req.username.clone(),
            imap_host: req.imap_host.clone(),
            imap_port: req.imap_port,
            imap_tls: req.imap_tls,
            auth_kind: req.auth_kind.clone(),
            is_dest: req.is_dest,
            force_oauth_refresh: req.force_oauth_refresh,
        };
        morrow_mail_engine::transfer_io::connect_cross_mailbox_imap(
            &mut transport_host,
            &engine_req,
        )
        .map(|sess| morrow_mailbox_transfer::ipc::ImapStreamSession {
            stream: Box::new(sess.stream),
            credential: sess.credential,
            can_retry_oauth: sess.can_retry_oauth,
        })
        .map_err(|err| morrow_mailbox_transfer::ipc::OpError::new(err.code, err.message))
    }
}

pub(super) fn probe_https_get_impl(
    app_runtime: &super::app_runtime::AppRuntime,
    endpoint: &str,
    timeout_ms: u64,
    max_bytes: usize,
) -> HttpsProbeTransport {
    if !endpoint.starts_with("https://") || validate_external_url(endpoint).is_err() {
        return HttpsProbeTransport::Failed {
            reason: "unreachable",
        };
    }
    let url = endpoint.to_owned();
    let timeout = Duration::from_millis(timeout_ms.clamp(1, 30_000));
    let client = Arc::clone(app_runtime.standard_http());
    app_runtime.block_on(async move {
        let work = async {
            let mut resp = match client
                .get(&url)
                .timeout(timeout)
                .header(reqwest::header::USER_AGENT, "MorrowBotProbe")
                .header(reqwest::header::ACCEPT, "application/json, text/html;q=0.1")
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    return HttpsProbeTransport::Failed {
                        reason: classify_reqwest_error(&err),
                    };
                }
            };
            let status_code = resp.status().as_u16();
            let mut body = Vec::with_capacity(max_bytes.min(8192));
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        if body.len().saturating_add(chunk.len()) > max_bytes {
                            return HttpsProbeTransport::Failed {
                                reason: "unreachable",
                            };
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(err) => {
                        return HttpsProbeTransport::Failed {
                            reason: classify_reqwest_error(&err),
                        };
                    }
                }
            }
            HttpsProbeTransport::Response {
                status_code,
                body: String::from_utf8_lossy(&body).into_owned(),
            }
        };
        match tokio::time::timeout(timeout, work).await {
            Ok(result) => result,
            Err(_) => HttpsProbeTransport::Failed { reason: "timeout" },
        }
    })
}

fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        return "timeout";
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(current) = source {
        let msg = current.to_string().to_ascii_lowercase();
        if msg.contains("timed out") || msg.contains("deadline has elapsed") {
            return "timeout";
        }
        if msg.contains("certificate")
            || msg.contains("rustls")
            || msg.contains("tls")
            || msg.contains("ssl")
            || msg.contains("handshake")
            || msg.contains("webpki")
            || msg.contains("invalid peer")
            || msg.contains("unknown issuer")
            || msg.contains("corrupt message")
        {
            return "tls";
        }
        source = current.source();
    }
    "unreachable"
}

pub fn reply_with_key<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    body: &Value,
) -> Value {
    reply_with_key_with_shell_save_auth(core, window_key, body, false)
}

const MAX_CANCEL_SURFACE_LEN: usize = 32;
const MAX_CANCEL_REQUEST_ID_LEN: usize = 64;

struct ParsedCancelMeta {
    surface: CancelSurface,
    epoch: u64,
    request_id: String,
}

fn parse_cancel_surface(raw: &str) -> Option<CancelSurface> {
    if raw.is_empty()
        || raw.len() > MAX_CANCEL_SURFACE_LEN
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(match raw {
        "list" | "mailList" => CancelSurface::MailList,
        "message_body" | "openEmail" => CancelSurface::OpenEmail,
        "search" => CancelSurface::Search,
        "compose" => CancelSurface::Compose,
        "ai_translate" | "translate" => CancelSurface::Translate,
        "timeline" => CancelSurface::Timeline,
        "ai_summary" | "aiAssistant" => CancelSurface::AiAssistant,
        "backgroundSync" => CancelSurface::BackgroundSync,
        other => CancelSurface::from(other),
    })
}

fn strip_and_parse_cancel_meta(
    payload: &Value,
) -> Result<(Option<ParsedCancelMeta>, Option<Value>), Value> {
    let Some(obj) = payload.as_object() else {
        return Ok((None, None));
    };
    let Some(cancel_val) = obj.get("cancel") else {
        return Ok((None, None));
    };
    let Some(cancel_obj) = cancel_val.as_object() else {
        return Err(error_envelope(
            "invalid_cancel",
            "Cancel metadata must be a JSON object.",
        ));
    };
    for key in cancel_obj.keys() {
        if !matches!(key.as_str(), "surface" | "epoch" | "requestId") {
            return Err(error_envelope(
                "invalid_cancel",
                "Cancel metadata contains an unsupported field.",
            ));
        }
    }
    let surface = cancel_obj
        .get("surface")
        .and_then(Value::as_str)
        .and_then(parse_cancel_surface)
        .ok_or_else(|| {
            error_envelope(
                "invalid_cancel",
                "Cancel metadata requires a valid ASCII surface (<= 32 chars).",
            )
        })?;
    let epoch = cancel_obj
        .get("epoch")
        .and_then(Value::as_u64)
        .filter(|&e| e >= 1)
        .ok_or_else(|| {
            error_envelope(
                "invalid_cancel",
                "Cancel metadata requires an integer epoch >= 1.",
            )
        })?;
    let request_id = cancel_obj
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= MAX_CANCEL_REQUEST_ID_LEN
                && s.is_ascii()
                && !s.bytes().any(|b| b.is_ascii_control())
        })
        .map(str::to_owned)
        .ok_or_else(|| {
            error_envelope(
                "invalid_cancel",
                "Cancel metadata requires a valid ASCII requestId (<= 64 chars).",
            )
        })?;
    let mut stripped = obj.clone();
    stripped.remove("cancel");
    Ok((
        Some(ParsedCancelMeta {
            surface,
            epoch,
            request_id,
        }),
        Some(Value::Object(stripped)),
    ))
}

fn wrap_search_rows(rows: Value, include_interrupt_meta: bool) -> Value {
    if include_interrupt_meta {
        json!({ "emails": rows, "interrupted": false })
    } else {
        rows
    }
}

fn search_interrupted_result(include_interrupt_meta: bool) -> Value {
    if include_interrupt_meta {
        json!({ "emails": [], "interrupted": true })
    } else {
        json!([])
    }
}

fn register_ingress_cancel_token<E: PlatformEffects>(
    core: &LiveCore<E>,
    cancel_account: &str,
    window_key: WindowKey,
    meta: ParsedCancelMeta,
) -> CancelToken {
    core.app_runtime.cancel_tree().cancel_surface_before_epoch(
        None,
        window_key,
        &meta.surface,
        meta.epoch,
    );
    let seq = CANCEL_REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let scoped_request_id = format!("{window_key:?}:{seq}:{}", meta.request_id);
    core.app_runtime.cancel_tree().request(
        cancel_account,
        window_key,
        meta.surface,
        meta.epoch,
        scoped_request_id,
    )
}

pub fn reply_with_key_with_shell_save_auth<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    body: &Value,
    shell_save_authorized: bool,
) -> Value {
    core.with_session(|session| session.ensure_window(window_key));
    if window_key.window() != Window::Translate
        && body.get("operation").and_then(Value::as_str) == Some("subscribe")
        && body.get("channel").and_then(Value::as_str) == Some("translate:update")
    {
        return json!({ "error": "Unsupported channel" });
    }
    if let Some(mut control_reply) =
        core.with_session(|session| session.handle_subscription_control(window_key, body))
    {
        ai_summary_translate::maybe_attach_translate_replay_events(
            core,
            window_key,
            body,
            &mut control_reply,
        );
        return control_reply;
    }
    let window = window_key.window();
    let Some(channel) = body["channel"].as_str() else {
        return json!({ "error": "Unsupported channel" });
    };
    let raw_payload = body.get("payload").unwrap_or(&Value::Null);
    let (parsed_cancel, stripped_payload) = match strip_and_parse_cancel_meta(raw_payload) {
        Ok(res) => res,
        Err(envelope) => {
            let mut reply = core.wrap_result(Err(envelope));
            if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
                reply["value"] = json!(normalize_error(&reply["value"]["error"]));
            }
            return reply;
        }
    };
    let payload = stripped_payload.as_ref().unwrap_or(raw_payload);
    let cancel_account = payload
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("*");
    let request_token = if let Some(meta) = parsed_cancel {
        register_ingress_cancel_token(core, cancel_account, window_key, meta)
    } else {
        core.app_runtime
            .cancel_tree()
            .window(cancel_account, window_key)
            .child()
    };
    let _cancel_scope = super::RequestCancelScope::enter(Some(request_token));
    let mut reply = match window {
        Window::Main => reply_main(core, channel, payload, shell_save_authorized),
        Window::Reader => reply_reader(core, window_key, channel, payload, shell_save_authorized),
        Window::Compose => reply_compose(core, window_key, channel, payload),
        Window::Translate => reply_translate_boot(core, window_key, channel, payload),
        Window::AiSetup => reply_ai_setup(core, channel, payload),
        Window::ReceiptPdf => core.reply_receipt_pdf(channel),
    };

    if reply["value"]["success"] == false && reply["value"]["error"].is_object() {
        reply["value"] = json!(normalize_error(&reply["value"]["error"]));
    }

    let events = core.with_session(|session| {
        for (ev_channel, reply_key) in [
            ("mail:syncStatus", "syncStatus"),
            ("mail:translate:event", "mailTranslateEvent"),
            ("aiDraftWrite:event", "aiDraftWriteEvent"),
            ("host:updatePrepareForInstall", "updatePrepareForInstall"),
            ("host:updateResume", "updateResume"),
            ("host:updateState", "updateState"),
        ] {
            if let Some(ev_payload) = reply.get(reply_key).cloned() {
                if matches!(ev_channel, "mail:translate:event" | "aiDraftWrite:event") {
                    let _ = session.publish_to_window(window_key, ev_channel, ev_payload);
                } else {
                    let _ = session.broadcast(ev_channel, ev_payload);
                }
            }
        }
        session.drain_window(window_key)
    });
    if !events.is_empty() {
        reply["events"] = json!(events);
    }
    reply
}

fn reply_translate_boot<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    channel: &str,
    payload: &Value,
) -> Value {
    if matches!(
        channel,
        "config:getTheme" | "morrow:configGetAccent" | "morrow:configGetTranslateTargetLanguage"
    ) {
        return reply_setting_get(core, channel);
    }
    if channel == "mail:translateStart" {
        return ai_summary_translate::handle_translate_start(core, window_key, payload, false);
    }
    if channel == "mail:translateCancel" {
        return ai_summary_translate::handle_translate_cancel(core, window_key, payload);
    }
    json!({ "error": "Unsupported channel" })
}

fn reply_ai_setup<E: PlatformEffects>(core: &LiveCore<E>, channel: &str, payload: &Value) -> Value {
    if let Some(val) = dispatch_spoke(core, WindowKey::AiSetup, channel, payload) {
        return val;
    }
    json!({ "error": "Unsupported channel" })
}

fn reply_compose<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    channel: &str,
    payload: &Value,
) -> Value {
    if window_boot_read(channel) {
        return reply_setting_or_boot(core, channel);
    }
    match channel {
        "mail:suggestRecipients" => {
            let gen = core.begin_cancellable_query(QueryLane::SuggestRecipients);
            let res = core.with_cancellable_mail_db(
                QueryLane::SuggestRecipients,
                gen,
                || json!({ "suggestions": [], "interrupted": true }),
                |cached| {
                    let db_identity = cached.db_identity.clone();
                    let data_version = cached.data_version;
                    core.with_recipient_index(|index| {
                        db::handle_suggest_recipients_with_index(
                            &cached.conn,
                            db_identity,
                            data_version,
                            index,
                            payload,
                        )
                    })
                },
            );
            core.wrap_result(res)
        }
        "emailBrain:getComposeSettings" => handle_get_compose_settings(core),
        "compose:translateSelection" => {
            ai_summary_translate::handle_compose_translate_selection(core, window_key, payload)
        }
        "mail:listFromCache" => {
            if payload.get("strictLocal").and_then(Value::as_bool) != Some(true)
                || payload
                    .get("inboxAttachmentReview")
                    .and_then(Value::as_object)
                    .is_none()
            {
                return core.wrap_result(Err(super::error_envelope(
                    "inbox_attachment",
                    "The Inbox attachment review is invalid. Open it again from the draft.",
                )));
            }
            core.wrap_result(
                core.with_mail_db(|cached| db::handle_list_from_cache_with_db(cached, payload)),
            )
        }
        "aiDraftWrite:start" => handle_draft_write_start(core, window_key, payload),
        "aiDraftWrite:cancel" => handle_draft_write_cancel(core, window_key, payload),
        "mail:listThreadMessages" => {
            let res = core.with_mail_db(|cached| {
                db::handle_list_thread_messages_with_db(&cached.conn, payload)
            });
            core.wrap_result(res)
        }
        "reader:open" => {
            if payload.get("link").is_some() {
                return json!({ "error": "Unsupported channel" });
            }
            if payload["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID) {
                return json!({ "error": "Unknown message" });
            }
            handle_reader_open_with_mode(core, payload, true, None)
        }
        "mail:readCachedBody" => handle_read_cached_body_live(core, window_key, payload),
        "mail:openEmail" => handle_open_email_live(core, window_key, payload, true),
        "mail:previewAttachmentData" => {
            handle_preview_attachment_data_live(core, window_key, None, payload)
        }
        _ => dispatch_spoke(core, window_key, channel, payload)
            .unwrap_or_else(|| json!({ "error": "Unsupported channel" })),
    }
}

fn matches_reader_email(seed: &Value, payload: &Value, id_key: &str) -> bool {
    payload
        .get("accountId")
        .is_some_and(|v| v == &seed["accountId"])
        && payload.get(id_key).is_some_and(|v| v == &seed["messageId"])
}

fn reply_reader<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    channel: &str,
    payload: &Value,
    shell_save_authorized: bool,
) -> Value {
    let Some(seed) = core.with_state(|state| state.reader_seed.clone()) else {
        return json!({ "error": "Reader is closed" });
    };
    if window_boot_read(channel) {
        return reply_setting_or_boot(core, channel);
    }
    match channel {
        "reader:pullSeed" => {
            core.with_state(|state| state.live_reads += 1);
            json!({ "value": seed })
        }
        "reader:arrangePair" => {
            core.with_state(|state| state.live_reads += 1);
            let arranged = core.with_effects(|effects| effects.arrange_reader_pair());
            json!({ "value": arranged })
        }
        "reader:privateChecklist" => handle_private_checklist(core, Some(&seed), payload),
        "mail:localFolders" | "mail:listSnoozed" => {
            spoke_or(core, window_key, channel, payload, |core| {
                core.with_state(|state| state.live_reads += 1);
                json!({ "value": { "success": true, "data": null } })
            })
        }
        "mail:openEmail" => {
            if !matches_reader_email(&seed, payload, "emailId") {
                return json!({ "error": "Unknown message" });
            }
            let allow_thread = payload.get("includeThread").and_then(Value::as_bool) == Some(true);
            handle_open_email_live(core, window_key, payload, allow_thread)
        }
        "mail:readCachedBody" => {
            if !matches_reader_email(&seed, payload, "emailId") {
                return json!({ "error": "Unknown message" });
            }
            handle_read_cached_body_live(core, window_key, payload)
        }
        "mail:previewAttachmentData" => {
            handle_preview_attachment_data_live(core, window_key, Some(&seed), payload)
        }
        "mail:searchSender" => json!({ "error": "Unsupported channel" }),
        "reader:open" => {
            if payload.get("link").is_some() {
                return json!({ "error": "Unsupported channel" });
            }
            handle_reader_open_for_reader(core, &seed, payload)
        }
        "mail:grantRules" => handle_reader_grant_rules(core, window_key, &seed, payload),
        "mail:prepareSummary" => {
            if !matches_reader_email(&seed, payload, "emailId") {
                return json!({ "error": "Unknown message" });
            }
            ai_summary_translate::handle_prepare_summary(core, window_key, payload, true)
        }
        "mail:summarizeEmail" => {
            if !matches_reader_email(&seed, payload, "emailId") {
                return json!({ "error": "Unknown message" });
            }
            ai_summary_translate::handle_summarize_email(core, window_key, payload, true)
        }
        "mail:cancelSummary" => {
            ai_summary_translate::handle_cancel_summary(core, window_key, payload, true)
        }
        "mail:translateStart" | "mail:translateCancel" => {
            if let Err(err) =
                ai_summary_translate::validate_reader_translate_scope(Some(&seed), payload)
            {
                return err;
            }
            if channel == "mail:translateStart" {
                ai_summary_translate::handle_translate_start(core, window_key, payload, true)
            } else {
                ai_summary_translate::handle_translate_cancel(core, window_key, payload)
            }
        }
        "reader:copyLocalMessageLink" => {
            if payload.get("link").is_some() || !matches_reader_email(&seed, payload, "messageId") {
                return json!({ "error": "Unknown message" });
            }
            handle_copy_local_link(core, payload)
        }
        "reader:clearLocalMessageLink" => {
            core.with_state(|state| state.live_reads += 1);
            json!({ "value": null })
        }
        _ => dispatch_spoke_with_shell_save_auth(
            core,
            window_key,
            channel,
            payload,
            shell_save_authorized,
        )
        .unwrap_or_else(|| json!({ "error": "Unsupported channel" })),
    }
}

fn reply_main<E: PlatformEffects>(
    core: &LiveCore<E>,
    channel: &str,
    payload: &Value,
    shell_save_authorized: bool,
) -> Value {
    if channel == "reader:open" {
        return handle_reader_open_with_mode(core, payload, false, None);
    }
    if channel == "reader:arrangePair" {
        core.with_state(|state| state.live_reads += 1);
        let arranged = core.with_effects(|effects| effects.arrange_reader_pair());
        return json!({ "value": arranged });
    }
    if channel == "emailBrain:getComposeSettings" {
        return handle_get_compose_settings(core);
    }
    if channel == "emailBrain:saveComposeSettings" {
        if let Err(err) = core.admit_unless_quiescent() {
            return json!({ "error": err.to_string() });
        }
        return handle_save_compose_settings(core, payload);
    }
    if let Some(key) = domain::setting_get_key(channel) {
        return reply_setting_key(core, key);
    }
    if let Some(key) = domain::setting_set_key(channel) {
        if let Err(err) = core.admit_unless_quiescent() {
            return json!({ "error": err.to_string() });
        }
        return handle_setting_set(core, key, payload);
    }

    match channel {
        "app:getVersion" => {
            core.with_state(|state| state.live_reads += 1);
            json!({ "value": super::app_package_version() })
        }
        "host:getDebugLog" => handle_get_debug_log(core, payload, shell_save_authorized),
        "mail:getNotificationSettings" => handle_notification_settings(core),
        "mail:listImapSmtpPresets" => {
            core.with_state(|state| state.live_reads += 1);
            match serde_json::from_str::<Value>(include_str!(
                "../../../../shared/imap-smtp-preset-cards.json"
            )) {
                Ok(cards) => json!({ "value": { "success": true, "data": cards } }),
                Err(_) => json!({ "error": "Invalid IMAP/SMTP preset catalog" }),
            }
        }
        "mail:listAccounts" => {
            let res = core.with_mail_db(|cached| db::handle_list_accounts_with_db(&cached.conn));
            core.wrap_result(res)
        }
        "mail:listTemplates" => {
            if core.live_sqlite {
                dispatch_spoke(core, WindowKey::Main, channel, payload)
                    .unwrap_or_else(|| json!({ "error": "Unsupported channel" }))
            } else {
                let res = core.with_templates_db(|cached| {
                    db::handle_list_templates_with_db(&cached.conn, payload)
                });
                core.wrap_result(res)
            }
        }
        "mail:listFromCache" => {
            let is_non_preempting = payload.get("inboxAttachmentReview").is_some()
                || payload.get("strictLocal").is_some()
                || payload
                    .get("revealId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
            let list_gen = if is_non_preempting {
                None
            } else {
                Some(core.begin_cancellable_query(QueryLane::List))
            };
            if payload["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID) {
                let res = if list_gen
                    .is_some_and(|gen| core.query_interrupts.is_stale(QueryLane::List, gen))
                    || core.is_active_request_cancelled()
                {
                    Ok(json!({
                        "emails": [],
                        "total": 0,
                        "initialSyncDone": true,
                        "hasMoreInCache": false,
                        "interrupted": true,
                    }))
                } else {
                    let mail_engine = core.mail_db_engine();
                    core.with_effects(|effects| {
                        local_archive_read::handle_local_list_from_cache_with_engine(
                            effects,
                            &core.directory,
                            core.sidecar_mode,
                            mail_engine.as_deref(),
                            payload,
                        )
                    })
                };
                return core.wrap_result(res);
            }
            let account_id = payload["accountId"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_owned();
            let folder_id = payload["folderId"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("INBOX")
                .to_owned();
            let mut scope_changed = false;
            if !account_id.is_empty() && account_id != "*" {
                core.with_state(|state| {
                    let next_scope = Some((account_id.clone(), folder_id.clone()));
                    if state.active_scope != next_scope {
                        scope_changed = true;
                        state.active_scope = next_scope;
                    }
                });
            }
            let mut db_sync_snapshot: Option<Value> = None;
            let mut has_recent_incomplete = false;
            let dirty_fts_ids = core.snapshot_fts_dirty_ids();
            let run_list_query = |cached: &mut db::CachedDb| -> Result<Value, Value> {
                let data = db::handle_list_from_cache_with_db_and_dirty(
                    cached,
                    payload,
                    &dirty_fts_ids,
                )?;
                if !account_id.is_empty() && data.get("interrupted") != Some(&json!(true)) {
                    if scope_changed && morrow_mail_engine::transport::is_online() {
                        has_recent_incomplete = db::has_recent_incomplete_in_folder(
                            &cached.conn,
                            &account_id,
                            &folder_id,
                            BG_SCOPE_WARMUP_LOOKAHEAD,
                        );
                    }
                    if let Some((acct_lbl, fld_lbl, synced_at)) =
                        db::read_sync_scope_labels_and_synced_at(
                            &cached.conn,
                            &account_id,
                            &folder_id,
                        )
                    {
                        let now = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
                        db_sync_snapshot = Some(json!({
                            "accountId": account_id,
                            "accountLabel": acct_lbl,
                            "folderId": folder_id,
                            "folderLabel": fld_lbl,
                            "state": "done",
                            "lastSuccessAt": synced_at,
                            "updatedAt": synced_at.unwrap_or(now),
                        }));
                    }
                }
                Ok(data)
            };
            let res = if let Some(gen) = list_gen {
                core.with_cancellable_mail_db(
                    QueryLane::List,
                    gen,
                    || {
                        json!({
                            "emails": [],
                            "total": 0,
                            "initialSyncDone": true,
                            "hasMoreInCache": false,
                            "interrupted": true,
                        })
                    },
                    run_list_query,
                )
            } else {
                match core.with_mail_db(run_list_query) {
                    Err(err) if db::is_query_interrupted_envelope(&err) => Ok(json!({
                        "emails": [],
                        "total": 0,
                        "initialSyncDone": true,
                        "hasMoreInCache": false,
                        "interrupted": true,
                    })),
                    other => other,
                }
            };
            if scope_changed
                && has_recent_incomplete
                && morrow_mail_engine::transport::is_online()
                && res
                    .as_ref()
                    .is_ok_and(|data| data.get("interrupted") != Some(&json!(true)))
            {
                let now_ms = now_epoch_ms();
                let eligible = core.with_state(|state| {
                    state
                        .bg_accounts
                        .get(&account_id)
                        .is_none_or(|entry| !entry.needs_auth && entry.paused_until_ms <= now_ms)
                });
                if eligible && claim_scope_warmup_debounce(core, &account_id, now_ms) {
                    let should_wake = core.with_state(|state| {
                        let entry = state.bg_accounts.entry(account_id.clone()).or_default();
                        if entry.needs_auth || entry.paused_until_ms > now_ms {
                            return false;
                        }
                        entry.body_caught_up = false;
                        entry.next_body_fill_at_ms = 0;
                        true
                    });
                    if should_wake {
                        core.notify_bg_sync_wake();
                    }
                }
            }
            let res = res.map(|mut data| {
                if !account_id.is_empty() && data.get("interrupted") != Some(&json!(true)) {
                    let scope_key = sync_scope_key(&account_id, &folder_id);
                    let mem_sync =
                        core.with_state(|state| state.sync_states.get(&scope_key).cloned());
                    if let Some(sync_val) = mem_sync.or(db_sync_snapshot) {
                        if let Some(obj) = data.as_object_mut() {
                            obj.insert("sync".into(), sync_val);
                        }
                    }
                }
                data
            });
            core.wrap_result(res)
        }
        "mail:listFromNetwork" => handle_list_from_network(core, payload),
        "mail:setOnline" => {
            let reply = dispatch_spoke_with_shell_save_auth(
                core,
                WindowKey::Main,
                channel,
                payload,
                shell_save_authorized,
            )
            .unwrap_or_else(|| json!({ "error": "Unsupported channel" }));
            let online = morrow_mail_engine::transport::is_online();
            if online {
                core.with_state(|state| {
                    for bg in state.bg_accounts.values_mut() {
                        bg.body_caught_up = false;
                        bg.next_body_fill_at_ms = 0;
                    }
                });
                core.notify_bg_sync_wake();
                core.notify_action_wake();
            }
            core.notify_idle_wake();
            let body_snap = build_body_progress_snapshot(core);
            core.with_session(|session| {
                let _ = session.broadcast("mail:bodySyncStatus", body_snap);
            });
            core.notify_event_wake();
            reply
        }
        "mail:searchLocal" | "mail:search" => {
            let include_interrupt_meta = payload
                .get("includeInterruptMeta")
                .and_then(Value::as_bool)
                == Some(true);
            let _fg_guard = core.enter_foreground_mail_activity();
            let gen = core.begin_cancellable_query(QueryLane::Search);
            if payload["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID) {
                let res = if core.query_interrupts.is_stale(QueryLane::Search, gen)
                    || core.is_active_request_cancelled()
                {
                    Ok(search_interrupted_result(include_interrupt_meta))
                } else {
                    let mail_engine = core.mail_db_engine();
                    core.with_effects(|effects| {
                        local_archive_read::handle_local_search_with_engine(
                            effects,
                            &core.directory,
                            core.sidecar_mode,
                            mail_engine.as_deref(),
                            payload,
                        )
                    })
                    .map(|rows| wrap_search_rows(rows, include_interrupt_meta))
                };
                return core.wrap_result(res);
            }
            let res = core.with_cancellable_mail_db(
                QueryLane::Search,
                gen,
                || search_interrupted_result(include_interrupt_meta),
                |cached| {
                    let pending_fts = core.has_pending_fts_resync();
                    let dirty_fts_ids = core.snapshot_fts_dirty_ids();
                    let fts_clean = core.live_sqlite
                        && core.active_spokes.load(Ordering::SeqCst) == 0
                        && core.fts_catch_up_clean.load(Ordering::SeqCst)
                        && !pending_fts
                        && dirty_fts_ids.is_empty();
                    if fts_clean && cached.has_fts_doc {
                        cached.fts_doc_complete = Some(true);
                    }
                    db::handle_search_with_cache_and_dirty(
                        cached,
                        pending_fts,
                        &dirty_fts_ids,
                        payload,
                    )
                    .map(|rows| wrap_search_rows(rows, include_interrupt_meta))
                },
            );
            core.wrap_result(res)
        }
        "mail:openEmail" => handle_open_email_live(core, WindowKey::Main, payload, true),
        "mail:readCachedBody" => handle_read_cached_body_live(core, WindowKey::Main, payload),
        "mail:previewAttachmentData" => {
            handle_preview_attachment_data_live(core, WindowKey::Main, None, payload)
        }
        "mail:listThreadMessages" => {
            let res = core.with_mail_db(|cached| {
                db::handle_list_thread_messages_with_db(&cached.conn, payload)
            });
            core.wrap_result(res)
        }
        "mail:searchSender" => handle_search_sender_live(core, payload),
        "mail:suggestRecipients" => {
            let gen = core.begin_cancellable_query(QueryLane::SuggestRecipients);
            let res = core.with_cancellable_mail_db(
                QueryLane::SuggestRecipients,
                gen,
                || json!({ "suggestions": [], "interrupted": true }),
                |cached| {
                    let db_identity = cached.db_identity.clone();
                    let data_version = cached.data_version;
                    core.with_recipient_index(|index| {
                        db::handle_suggest_recipients_with_index(
                            &cached.conn,
                            db_identity,
                            data_version,
                            index,
                            payload,
                        )
                    })
                },
            );
            core.wrap_result(res)
        }
        "mail:listSnoozed" => spoke_or(core, WindowKey::Main, channel, payload, |core| {
            let res = core
                .with_slow_mail_db(|cached| db::handle_list_snoozed_with_db(&cached.conn, payload));
            core.wrap_result(res)
        }),
        "mail-list:copyAsTable" => handle_mail_list_copy_as_table(core, payload),
        "reader:privateChecklist" => handle_private_checklist(core, None, payload),
        "mail:localFolders" => spoke_or(core, WindowKey::Main, channel, payload, |core| {
            let res = core.with_effects(|effects| {
                local_archive_read::handle_local_folders(effects, &core.directory, payload)
            });
            core.wrap_result(res)
        }),
        "mail:getSyncStatus" => spoke_or(core, WindowKey::Main, channel, payload, |core| {
            core.with_state(|state| state.live_reads += 1);
            let req_acct = payload["accountId"].as_str().unwrap_or("").trim();
            let req_folder = payload["folderId"].as_str().unwrap_or("").trim();
            let mem_status = core.with_state(|state| {
                if !req_acct.is_empty() {
                    let key = sync_scope_key(req_acct, req_folder);
                    state.sync_states.get(&key).cloned()
                } else {
                    state
                        .last_sync_key
                        .as_ref()
                        .and_then(|key| state.sync_states.get(key))
                        .cloned()
                }
            });
            let data = mem_status.or_else(|| {
                core.with_slow_optional_mail_db(|cached_opt| {
                    cached_opt.and_then(|c| db::read_sync_boot_fallback(&c.conn))
                })
            });
            json!({ "value": { "success": true, "data": data } })
        }),
        "mail:getBodySyncStatus" => spoke_or(core, WindowKey::Main, channel, payload, |core| {
            core.with_state(|state| state.live_reads += 1);
            let snap = build_body_progress_snapshot(core);
            json!({ "value": { "success": true, "data": snap } })
        }),
        "mail:getIncompleteBodyTarget" => handle_get_incomplete_body_target_live(core, payload),
        "mail:takeNotificationTarget" => spoke_or(core, WindowKey::Main, channel, payload, |core| {
            let target = core.with_state(|state| {
                state.live_reads += 1;
                state.pending_notification_target.take()
            });
            let data = target.map(|t| {
                json!({
                    "accountId": t.account_id,
                    "folderId": t.folder_id,
                    "messageId": t.message_id,
                })
            });
            json!({ "value": { "success": true, "data": data } })
        }),
        "bot:getAccess" => spoke_or(core, WindowKey::Main, channel, payload, |core| {
            core.with_state(|state| state.live_reads += 1);
            core.with_slow_optional_mail_db(|cached_opt| {
                db::handle_bot_get_access_with_db(cached_opt.map(|c| &c.conn))
            })
        }),
        "compose:translateSelection" => {
            ai_summary_translate::handle_compose_translate_selection(core, WindowKey::Main, payload)
        }
        "mail:prepareSummary" => {
            ai_summary_translate::handle_prepare_summary(core, WindowKey::Main, payload, false)
        }
        "mail:summarizeEmail" => {
            ai_summary_translate::handle_summarize_email(core, WindowKey::Main, payload, false)
        }
        "mail:cancelSummary" => {
            ai_summary_translate::handle_cancel_summary(core, WindowKey::Main, payload, false)
        }
        "mail:translateStart" => {
            ai_summary_translate::handle_translate_start(core, WindowKey::Main, payload, false)
        }
        "mail:translateCancel" => {
            ai_summary_translate::handle_translate_cancel(core, WindowKey::Main, payload)
        }
        "aiDraftWrite:start" => handle_draft_write_start(core, WindowKey::Main, payload),
        "aiDraftWrite:cancel" => handle_draft_write_cancel(core, WindowKey::Main, payload),
        "reader:copyLocalMessageLink" => handle_copy_local_link(core, payload),
        "reader:clearLocalMessageLink" => {
            core.with_state(|state| state.live_reads += 1);
            json!({ "value": null })
        }
        "host:updateGetState" => {
            let _ = core.reconcile_update_gate();
            core.with_state(|state| {
                state.live_reads += 1;
                json!({ "value": state.updater.snapshot() })
            })
        }
        "host:updateCheck" => {
            let _ = core.reconcile_update_gate();
            let (reply, should_wake) = core.with_state(|state| {
                state.live_reads += 1;
                state.updater.begin_check()
            });
            if should_wake {
                core.notify_updater_check();
            }
            reply
        }
        "host:updateInstall" => {
            let _ = core.reconcile_update_gate();
            core.close_cached_db();
            let reply = core.with_state(|state| {
                state.live_reads += 1;
                state.updater.install()
            });
            if reply.get("error").is_none() {
                core.updater_wake.notify_check_abort();
                core.close_cached_db();
                core.stop_bot_controller();
            }
            reply
        }
        "host:updateManual" => {
            let _ = core.reconcile_update_gate();
            if core.live_sqlite {
                let staged_zip = core.with_state(|state| {
                    state
                        .updater
                        .is_enabled()
                        .then(|| state.updater.verified_cached_artifact_path())
                        .flatten()
                });
                let open_result = {
                    #[cfg(all(target_os = "macos", not(test)))]
                    if let Some(zip_path) = staged_zip {
                        std::process::Command::new("/usr/bin/open")
                            .arg("-R")
                            .arg(&zip_path)
                            .status()
                            .map_err(|_| "Could not reveal downloaded update in Finder.".to_owned())
                            .and_then(|status| {
                                if status.success() {
                                    Ok(())
                                } else {
                                    Err("Could not reveal downloaded update in Finder.".to_owned())
                                }
                            })
                    } else {
                        validate_external_url(OFFICIAL_RELEASES_URL)
                            .and_then(|url| core.open_external_url(url).map(|_| ()))
                    }
                    #[cfg(not(all(target_os = "macos", not(test))))]
                    {
                        let _ = staged_zip;
                        validate_external_url(OFFICIAL_RELEASES_URL)
                            .and_then(|url| core.open_external_url(url).map(|_| ()))
                    }
                };
                core.with_state(|state| {
                    state.live_reads += 1;
                    state.updater.manual_live(open_result)
                })
            } else {
                core.with_state(|state| {
                    state.live_reads += 1;
                    state.updater.manual()
                })
            }
        }
        "host:updatePrepared" => {
            let _ = core.reconcile_update_gate();
            core.close_cached_db();
            let active = core.active_spokes_count();
            let step = core.with_state(|state| {
                state.live_reads += 1;
                state.updater.begin_prepare_commit(payload, active)
            });
            let reply = match step {
                super::updater::PrepareStep::Immediate(val) => val,
                super::updater::PrepareStep::RunPreflight(plan) => {
                    let nonce = plan.nonce.clone();
                    let outcome = super::updater::execute_preflight(&plan);
                    core.with_state(|state| state.updater.finish_preflight(&nonce, outcome))
                }
            };
            if !core.is_update_gate_closed() {
                core.reattach_bg_db_if_needed();
                core.notify_scheduled_wake();
                core.notify_action_wake();
                core.notify_bg_sync_wake();
                core.notify_idle_wake();
                core.notify_skill_schedule_wake();
                core.sync_bot_controller();
            } else {
                core.cancel_in_flight_skill_schedule();
                core.notify_updater_gate_watch();
            }
            reply
        }
        "host:updateStartupReady" => {
            core.with_state(|state| {
                state.live_reads += 1;
                state.updater.mark_startup_ready();
            });
            core.notify_bg_sync_wake();
            core.notify_idle_wake();
            core.notify_skill_schedule_wake();
            json!({ "value": Value::Null })
        }
        _ => {
            let payload_remove_id = if channel == "mail:removeAccount" {
                payload["accountId"]
                    .as_str()
                    .or_else(|| payload["id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            } else {
                None
            };
            let _bg_removal_guard = payload_remove_id
                .as_deref()
                .map(|id| begin_bg_account_removal(core, id));
            let reply = dispatch_spoke_with_shell_save_auth(
                core,
                WindowKey::Main,
                channel,
                payload,
                shell_save_authorized,
            )
            .unwrap_or_else(|| json!({ "error": "Unsupported channel" }));
            if matches!(
                channel,
                "mail:addAccount"
                    | "mail:connectImapSmtp"
                    | "mail:removeAccount"
                    | "mail:setAccountLabel"
                    | "mail:migrateGmail"
                    | "mail:importGoogleOauth"
                    | "mail:clearGoogleOauth"
            ) && reply["value"]["success"] == true
            {
                let acct_id_opt = payload["accountId"]
                    .as_str()
                    .or_else(|| {
                        (channel == "mail:removeAccount")
                            .then(|| payload["id"].as_str())
                            .flatten()
                    })
                    .or_else(|| reply["value"]["data"]["account"]["id"].as_str())
                    .or_else(|| reply["value"]["data"]["id"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if channel == "mail:removeAccount" {
                    if let Some(ref removed_id) = acct_id_opt {
                        bump_bg_account_cancellation(core, removed_id);
                        cleanup_removed_account_notification_and_sync_state(core, removed_id);
                    }
                } else if channel == "mail:setAccountLabel" {
                    if let Some(ref id) = acct_id_opt {
                        let updated_label = [
                            reply["value"]["data"]["label"].as_str(),
                            reply["value"]["data"]["name"].as_str(),
                            reply["value"]["data"]["email"].as_str(),
                        ]
                        .into_iter()
                        .flatten()
                        .map(str::trim)
                        .find(|s| !s.is_empty())
                        .map(str::to_owned);
                        core.with_state(|state| {
                            update_account_sync_state_label(state, id, updated_label.as_deref());
                        });
                    }
                } else if matches!(
                    channel,
                    "mail:addAccount"
                        | "mail:connectImapSmtp"
                        | "mail:migrateGmail"
                        | "mail:importGoogleOauth"
                ) {
                    let now = now_epoch_ms();
                    core.with_state(|state| {
                        state.notification_gate_since_ms =
                            state.notification_gate_since_ms.max(now);
                        if let Some(ref id) = acct_id_opt {
                            let bg = state.bg_accounts.entry(id.clone()).or_default();
                            bg.needs_auth = false;
                            bg.consecutive_failures = 0;
                            bg.backoff_until_ms = 0;
                            bg.paused_until_ms = 0;
                            bg.last_poll_at_ms = 0;
                            bg.idle_requested_inbox = true;
                            bg.body_caught_up = false;
                            bg.next_body_fill_at_ms = 0;
                            bg.transient_body_failures.clear();
                            clear_account_error_sync_states(state, id);
                        } else if channel == "mail:migrateGmail" {
                            for bg in state.bg_accounts.values_mut() {
                                bg.body_caught_up = false;
                                bg.next_body_fill_at_ms = 0;
                                bg.transient_body_failures.clear();
                            }
                        }
                    });
                }
                let body_snap = build_body_progress_snapshot(core);
                core.with_session(|session| {
                    let _ = session.broadcast("mail:bodySyncStatus", body_snap);
                });
                core.notify_event_wake();
                core.notify_action_wake();
                core.notify_bg_sync_wake();
                core.notify_idle_wake();
            }
            reply
        }
    }
}

fn sync_scope_key(account_id: &str, folder_id: &str) -> (String, String) {
    let acct = account_id.trim().to_owned();
    let folder = folder_id.trim();
    let folder = if folder.is_empty() {
        "INBOX".to_owned()
    } else {
        folder.to_owned()
    };
    (acct, folder)
}

fn redact_sync_message(raw: &str) -> String {
    let cleaned: String = raw
        .split_whitespace()
        .map(|tok| {
            let lower = tok.to_ascii_lowercase();
            if lower.starts_with("ya29.")
                || lower.starts_with("sk-")
                || lower.starts_with("eyj")
                || lower.contains("access_token=")
                || lower.contains("refresh_token=")
                || lower.contains("password=")
                || (tok.len() > 48 && !tok.contains('/'))
            {
                "[redacted]"
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let out: String = cleaned.trim().chars().take(400).collect();
    if out.is_empty() {
        "Mail sync failed.".to_owned()
    } else {
        out
    }
}

fn sync_scope_labels_and_prev<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    folder_id: &str,
) -> (String, String, Option<i64>) {
    let key = sync_scope_key(account_id, folder_id);
    let existing = core.with_state(|state| state.sync_states.get(&key).cloned());
    let prev_success = existing
        .as_ref()
        .and_then(|v| v["lastSuccessAt"].as_i64())
        .filter(|&ts| ts > 0);
    let existing_acct = existing
        .as_ref()
        .and_then(|v| v["accountLabel"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let existing_folder = existing
        .as_ref()
        .and_then(|v| v["folderLabel"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let db_meta = if existing_acct.is_none() || existing_folder.is_none() || prev_success.is_none()
    {
        core.with_slow_optional_mail_db(|cached_opt| {
            cached_opt.and_then(|c| {
                db::read_sync_scope_labels_and_synced_at(&c.conn, account_id, folder_id)
            })
        })
    } else {
        None
    };
    let account_label = existing_acct
        .or_else(|| db_meta.as_ref().map(|m| m.0.clone()))
        .unwrap_or_else(|| account_id.to_owned());
    let folder_label = existing_folder
        .or_else(|| db_meta.as_ref().map(|m| m.1.clone()))
        .unwrap_or_else(|| folder_id.to_owned());
    let last_success = prev_success.or_else(|| db_meta.and_then(|m| m.2));
    (account_label, folder_label, last_success)
}

fn mail_account_exists<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) -> bool {
    !account_id.is_empty()
        && core.with_slow_optional_mail_db(|cached_opt| {
            cached_opt.is_some_and(|c| {
                morrow_mail_engine::storage::account_by_id(&c.conn, account_id).is_some()
            })
        })
}

fn purge_removed_account_sync_state(state: &mut super::LiveState, account_id: &str) {
    state.sync_states.retain(|(acct, _), _| acct != account_id);
    if state
        .last_sync_key
        .as_ref()
        .is_some_and(|(acct, _)| acct == account_id)
    {
        state.last_sync_key = None;
    }
    if state
        .active_scope
        .as_ref()
        .is_some_and(|(acct, _)| acct == account_id)
    {
        state.active_scope = None;
    }
    state.bg_accounts.remove(account_id);
}

fn clear_account_error_sync_states(state: &mut super::LiveState, account_id: &str) {
    state.sync_states.retain(|(acct, _), val| {
        acct != account_id || !matches!(val["state"].as_str(), Some("error" | "paused"))
    });
    if state
        .last_sync_key
        .as_ref()
        .is_some_and(|key| key.0 == account_id && !state.sync_states.contains_key(key))
    {
        state.last_sync_key = None;
    }
}

fn update_account_sync_state_label(
    state: &mut super::LiveState,
    account_id: &str,
    updated_label: Option<&str>,
) {
    for ((acct, _), val) in state.sync_states.iter_mut() {
        if acct == account_id {
            if let Some(obj) = val.as_object_mut() {
                match updated_label {
                    Some(label) => {
                        obj.insert("accountLabel".into(), json!(label));
                    }
                    None => {
                        obj.remove("accountLabel");
                    }
                }
            }
        }
    }
}

fn purge_removed_account_sync_memory<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) {
    if account_id.is_empty() || account_id == "*" {
        return;
    }
    clear_scope_warmup_debounce(core, account_id);
    core.with_state(|state| purge_removed_account_sync_state(state, account_id));
}

fn store_and_broadcast_sync_status_checked<E: PlatformEffects>(
    core: &LiveCore<E>,
    status: &Value,
    account_id: &str,
    sync_gen: Option<u64>,
) -> bool {
    let is_cancelled = || sync_gen.is_some_and(|gen| is_bg_account_cancelled(core, account_id, gen));
    if is_cancelled() {
        purge_removed_account_sync_memory(core, account_id);
        return false;
    }
    let status_account_id = status["accountId"].as_str().unwrap_or("").trim();
    let folder_id = status["folderId"].as_str().unwrap_or("").trim();
    if !status_account_id.is_empty() {
        let key = sync_scope_key(status_account_id, folder_id);
        let stored = core.with_state(|state| {
            if is_cancelled() {
                purge_removed_account_sync_state(state, account_id);
                return false;
            }
            state.sync_states.insert(key.clone(), status.clone());
            state.last_sync_key = Some(key);
            true
        });
        if !stored {
            return false;
        }
    }
    if is_cancelled() {
        purge_removed_account_sync_memory(core, account_id);
        return false;
    }
    core.with_session(|session| {
        if !is_cancelled() {
            let _ = session.broadcast("mail:syncStatus", status.clone());
        }
    });
    core.notify_event_wake();
    true
}

fn handle_get_incomplete_body_target_live<E: PlatformEffects>(
    core: &LiveCore<E>,
    payload: &Value,
) -> Value {
    let Some(acct_id) = payload["accountId"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 512)
        .map(str::to_owned)
    else {
        core.with_state(|state| state.live_reads += 1);
        return json!({ "value": { "success": true, "data": Value::Null } });
    };
    let horizon_days = core
        .read_settings_store()
        .ok()
        .and_then(|store| store["syncHorizonDays"].as_u64())
        .unwrap_or(0);
    let horizon_now_ms = TestLoopbackEndpoints::from_env()
        .now_ms
        .unwrap_or_else(|| i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX));
    let target = core.with_slow_optional_mail_db(|cached_opt| {
        let tracked = core.with_state(|state| {
            state.live_reads += 1;
            state
                .body_progress
                .incomplete_target(&acct_id, 0, |a, _, id| {
                    cached_opt
                        .as_ref()
                        .is_some_and(|c| db::validate_incomplete_body_identity(&c.conn, a, id))
                })
        });
        if let Some(found) = tracked {
            return Some(json!({
                "accountId": found.account_id,
                "messageId": found.message_id,
            }));
        }
        cached_opt.and_then(|c| {
            db::newest_incomplete_body_target(&c.conn, &acct_id, horizon_days, horizon_now_ms).map(
                |msg_id| {
                    json!({
                        "accountId": acct_id,
                        "messageId": msg_id,
                    })
                },
            )
        })
    });
    json!({ "value": { "success": true, "data": target } })
}

fn build_body_progress_snapshot<E: PlatformEffects>(core: &LiveCore<E>) -> Value {
    let horizon_days = core
        .read_settings_store()
        .ok()
        .and_then(|store| store["syncHorizonDays"].as_u64())
        .unwrap_or(0);
    let online = morrow_mail_engine::transport::is_online();
    let night = Timestamp::now().to_zoned(local_timezone()).hour() < 7;
    core.with_slow_optional_mail_db(|cached_opt| {
        let db_accounts = cached_opt
            .as_ref()
            .map(|c| db::read_body_progress_accounts(&c.conn))
            .unwrap_or_default();
        core.with_state(|state| {
            let busy_accounts: HashSet<&str> = state
                .sync_states
                .iter()
                .filter_map(|((acct, _), val)| {
                    (val["state"].as_str() == Some("syncing")).then_some(acct.as_str())
                })
                .collect();
            let accounts: Vec<BodyAccount> = db_accounts
                .iter()
                .map(|(id, needs_connection)| {
                    let bg_opt = state.bg_accounts.get(id);
                    let paused_until = bg_opt.map_or(0, |bg| {
                        i64::try_from(bg.paused_until_ms).unwrap_or(i64::MAX)
                    });
                    BodyAccount {
                        id: id.clone(),
                        generation: 0,
                        needs_connection: *needs_connection
                            || bg_opt.is_some_and(|bg| bg.needs_auth),
                        paused_until,
                        busy: busy_accounts.contains(id.as_str()),
                    }
                })
                .collect();
            let input = SnapshotInput {
                accounts,
                queued: Vec::new(),
                online: Some(online),
                sleeping: false,
                night,
                horizon_days,
            };
            let snap = state.body_progress.snapshot(
                &input,
                || i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX),
                |acct_id, _, identity| {
                    cached_opt.as_ref().is_some_and(|c| {
                        db::validate_incomplete_body_identity(&c.conn, acct_id, identity)
                    })
                },
            );
            serde_json::to_value(snap).unwrap_or(Value::Null)
        })
    })
}

fn is_rate_limit_sync_error(code: &str, msg: &str) -> bool {
    if matches!(code, "rate_limited" | "rate-limit") {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("http 429")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
}

fn is_auth_sync_error(code: &str) -> bool {
    matches!(
        code,
        "needs_auth" | "auth" | "scope_missing" | "google_client_changed"
    )
}

fn handle_list_from_network<E: PlatformEffects>(core: &LiveCore<E>, payload: &Value) -> Value {
    let _fg_guard = core.enter_foreground_mail_activity();
    let account_id = payload["accountId"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_owned();
    let folder_id = payload["folderId"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("INBOX")
        .to_owned();
    if !account_id.is_empty() && account_id != "*" {
        core.with_state(|state| {
            state.active_scope = Some((account_id.clone(), folder_id.clone()));
        });
    }
    let _user_permit =
        (!account_id.is_empty()).then(|| core.sync_coordinator.acquire_user(&account_id));
    execute_sync_scope(core, &account_id, &folder_id, payload, false)
}

fn execute_sync_scope<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    folder_id: &str,
    payload: &Value,
    is_background: bool,
) -> Value {
    let is_single_account = !account_id.is_empty() && account_id != "*";
    let sync_gen = is_single_account.then(|| bg_account_generation(core, account_id));
    let is_removed = || {
        sync_gen.is_some_and(|gen| is_bg_account_cancelled(core, account_id, gen))
    };
    let removed_reply = || {
        purge_removed_account_sync_memory(core, account_id);
        morrow_mail_engine::storage::fail(
            "not-found",
            "Choose a connected account before syncing.",
        )
    };
    if is_single_account && (is_removed() || !mail_account_exists(core, account_id)) {
        return removed_reply();
    }
    let (account_label, folder_label, prev_success) = if !account_id.is_empty() {
        sync_scope_labels_and_prev(core, account_id, folder_id)
    } else {
        (String::new(), folder_id.to_owned(), None)
    };
    if !account_id.is_empty() {
        if is_removed() {
            return removed_reply();
        }
        let now = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
        let syncing = json!({
            "accountId": account_id,
            "accountLabel": account_label,
            "folderId": folder_id,
            "folderLabel": folder_label,
            "state": "syncing",
            "phase": "fetching",
            "lastSuccessAt": prev_success,
            "updatedAt": now,
        });
        if !store_and_broadcast_sync_status_checked(core, &syncing, account_id, sync_gen) {
            return removed_reply();
        }
    }

    let mut reply = dispatch_spoke(core, WindowKey::Main, "mail:listFromNetwork", payload)
        .unwrap_or_else(|| json!({ "error": "Unsupported channel" }));

    if is_single_account && (is_removed() || !mail_account_exists(core, account_id)) {
        return removed_reply();
    }

    let arrivals: Vec<morrow_mail_engine::transport::InboxArrival> = reply["value"]["data"]
        .as_object_mut()
        .and_then(|obj| obj.remove("newInboxArrivals"))
        .and_then(|val| serde_json::from_value(val).ok())
        .unwrap_or_default();

    let now_u64 = now_epoch_ms();
    let now = i64::try_from(now_u64).unwrap_or(i64::MAX);
    if reply["value"]["success"] == true {
        if !account_id.is_empty() {
            let sync_in = reply["value"]["data"]["sync"].clone();
            let sync_obj = if sync_in["state"].as_str() == Some("error") {
                let err_code = sync_in["code"].as_str().unwrap_or("sync");
                let err_msg = redact_sync_message(
                    sync_in["lastError"]
                        .as_str()
                        .or_else(|| sync_in["message"].as_str())
                        .unwrap_or("Mail sync failed."),
                );
                let rate_limited = is_rate_limit_sync_error(err_code, &err_msg);
                let auth_error = is_auth_sync_error(err_code);
                let retry_at = if rate_limited {
                    let until =
                        now_u64.saturating_add(morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS);
                    core.with_state(|state| {
                        if !is_removed() {
                            let bg = state.bg_accounts.entry(account_id.to_owned()).or_default();
                            bg.healthy = false;
                            bg.paused_until_ms = until;
                        }
                    });
                    Some(i64::try_from(until).unwrap_or(i64::MAX))
                } else {
                    core.with_state(|state| {
                        if !is_removed() {
                            let bg = state.bg_accounts.entry(account_id.to_owned()).or_default();
                            bg.healthy = false;
                            if auth_error {
                                bg.needs_auth = true;
                            } else {
                                bg.consecutive_failures = bg.consecutive_failures.saturating_add(1);
                                bg.backoff_until_ms = now_u64.saturating_add(
                                    morrow_mail_engine::idle::transient_backoff_ms(
                                        bg.consecutive_failures,
                                    ),
                                );
                            }
                        }
                    });
                    None
                };
                if rate_limited {
                    json!({
                        "accountId": account_id,
                        "accountLabel": account_label,
                        "folderId": folder_id,
                        "folderLabel": folder_label,
                        "state": "paused",
                        "lastError": err_msg,
                        "message": err_msg,
                        "retryAt": retry_at,
                        "lastSuccessAt": prev_success,
                        "updatedAt": sync_in["updatedAt"].as_i64().unwrap_or(now),
                    })
                } else {
                    json!({
                        "accountId": account_id,
                        "accountLabel": account_label,
                        "folderId": folder_id,
                        "folderLabel": folder_label,
                        "state": "error",
                        "lastError": err_msg,
                        "message": err_msg,
                        "retrying": !is_background && !auth_error,
                        "lastSuccessAt": prev_success,
                        "updatedAt": sync_in["updatedAt"].as_i64().unwrap_or(now),
                    })
                }
            } else {
                let success_at = sync_in["lastSuccessAt"]
                    .as_i64()
                    .filter(|&ts| ts > 0)
                    .or(prev_success)
                    .or_else(|| morrow_mail_engine::transport::is_online().then_some(now));
                let was_needs_auth = core.with_state(|state| {
                    if is_removed() {
                        return false;
                    }
                    let bg = state.bg_accounts.entry(account_id.to_owned()).or_default();
                    let prev = bg.needs_auth;
                    bg.healthy = true;
                    bg.needs_auth = false;
                    bg.consecutive_failures = 0;
                    bg.backoff_until_ms = 0;
                    bg.paused_until_ms = 0;
                    bg.body_caught_up = false;
                    bg.next_body_fill_at_ms = 0;
                    prev
                });
                if was_needs_auth && !is_removed() {
                    core.notify_action_wake();
                }
                json!({
                    "accountId": account_id,
                    "accountLabel": account_label,
                    "folderId": folder_id,
                    "folderLabel": folder_label,
                    "state": "done",
                    "lastSuccessAt": success_at,
                    "updatedAt": sync_in["updatedAt"].as_i64().unwrap_or(now),
                })
            };
            if is_removed() {
                return removed_reply();
            }
            if let Some(data_obj) = reply["value"]["data"].as_object_mut() {
                data_obj.insert("sync".into(), sync_obj.clone());
            }
            if !store_and_broadcast_sync_status_checked(core, &sync_obj, account_id, sync_gen) {
                return removed_reply();
            }
        }

        if is_removed() {
            return removed_reply();
        }
        if !arrivals.is_empty() {
            process_inbox_arrival_notifications(core, &arrivals);
        }

        if is_removed() {
            return removed_reply();
        }
        // dispatch_spoke has dropped mail-engine's RW db, closed DbCache, and completed fts_sync.
        if let Ok(accounts) =
            core.with_slow_mail_db(|cached| db::handle_list_accounts_with_db(&cached.conn))
        {
            if is_removed() {
                return removed_reply();
            }
            core.with_session(|session| {
                if !is_removed() {
                    let _ = session.broadcast(
                        "mail:accountsUpdated",
                        json!({ "source": "server", "accounts": accounts }),
                    );
                }
            });
        }
        if !account_id.is_empty() && !is_removed() {
            core.with_session(|session| {
                if !is_removed() {
                    let _ = session.broadcast(
                        "mail:emailsUpdated",
                        json!({ "accountId": account_id, "folderId": folder_id }),
                    );
                }
            });
        }
        if is_removed() {
            return removed_reply();
        }
        let body_snap = build_body_progress_snapshot(core);
        if is_removed() {
            return removed_reply();
        }
        core.with_session(|session| {
            let _ = session.broadcast("mail:bodySyncStatus", body_snap);
        });
        if account_id == "*" {
            core.with_state(|state| {
                for bg in state.bg_accounts.values_mut() {
                    bg.body_caught_up = false;
                    bg.next_body_fill_at_ms = 0;
                }
            });
        }
        if !is_background {
            core.notify_bg_sync_wake();
        }
        core.notify_event_wake();
    } else if !account_id.is_empty() {
        let err_code = reply["value"]["error"]["code"].as_str().unwrap_or("sync");
        let raw_msg = reply["value"]["error"]["message"]
            .as_str()
            .or_else(|| reply["error"].as_str())
            .unwrap_or("Mail sync failed.");
        let err_msg = redact_sync_message(raw_msg);
        let rate_limited = is_rate_limit_sync_error(err_code, &err_msg);
        let auth_error = is_auth_sync_error(err_code);
        let err_status = if rate_limited {
            let until = now_u64.saturating_add(morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS);
            core.with_state(|state| {
                if !is_removed() {
                    let bg = state.bg_accounts.entry(account_id.to_owned()).or_default();
                    bg.healthy = false;
                    bg.paused_until_ms = until;
                }
            });
            json!({
                "accountId": account_id,
                "accountLabel": account_label,
                "folderId": folder_id,
                "folderLabel": folder_label,
                "state": "paused",
                "lastError": err_msg,
                "message": err_msg,
                "retryAt": i64::try_from(until).unwrap_or(i64::MAX),
                "lastSuccessAt": prev_success,
                "updatedAt": now,
            })
        } else {
            core.with_state(|state| {
                if !is_removed() {
                    let bg = state.bg_accounts.entry(account_id.to_owned()).or_default();
                    bg.healthy = false;
                    if auth_error {
                        bg.needs_auth = true;
                    } else {
                        bg.consecutive_failures = bg.consecutive_failures.saturating_add(1);
                        bg.backoff_until_ms = now_u64.saturating_add(
                            morrow_mail_engine::idle::transient_backoff_ms(bg.consecutive_failures),
                        );
                    }
                }
            });
            json!({
                "accountId": account_id,
                "accountLabel": account_label,
                "folderId": folder_id,
                "folderLabel": folder_label,
                "state": "error",
                "lastError": err_msg,
                "message": err_msg,
                "lastSuccessAt": prev_success,
                "updatedAt": now,
            })
        };
        if !store_and_broadcast_sync_status_checked(core, &err_status, account_id, sync_gen) {
            return removed_reply();
        }
        if is_removed() {
            return removed_reply();
        }
        if auth_error {
            if let Ok(accounts) =
                core.with_slow_mail_db(|cached| db::handle_list_accounts_with_db(&cached.conn))
            {
                if is_removed() {
                    return removed_reply();
                }
                core.with_session(|session| {
                    if !is_removed() {
                        let _ = session.broadcast(
                            "mail:accountsUpdated",
                            json!({ "source": "server", "accounts": accounts }),
                        );
                    }
                });
            }
        }
        let body_snap = build_body_progress_snapshot(core);
        if is_removed() {
            return removed_reply();
        }
        core.with_session(|session| {
            let _ = session.broadcast("mail:bodySyncStatus", body_snap);
        });
        if account_id == "*" {
            core.with_state(|state| {
                for bg in state.bg_accounts.values_mut() {
                    bg.body_caught_up = false;
                    bg.next_body_fill_at_ms = 0;
                }
            });
        }
        if !is_background {
            core.notify_bg_sync_wake();
        }
        core.notify_event_wake();
    }

    reply
}

fn record_rate_limit_pause_for_account<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) {
    let paused_until = now_epoch_ms().saturating_add(morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS);
    core.with_state(|state| {
        let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
        if paused_until > entry.paused_until_ms {
            entry.paused_until_ms = paused_until;
        }
    });
}

struct AsyncForegroundOpenTask {
    window_key: WindowKey,
    payload: Value,
    allow_thread: bool,
    surface: super::OpenSurface,
    gen: u64,
    target_acct: String,
    email_id: String,
    initial_has_body: bool,
}

fn run_async_foreground_open_upgrade<E: PlatformEffects>(
    core: LiveCore<E>,
    task: AsyncForegroundOpenTask,
) {
    let AsyncForegroundOpenTask {
        window_key,
        payload,
        allow_thread,
        surface,
        gen,
        target_acct,
        email_id,
        initial_has_body,
    } = task;
    const ON_DEMAND_MAX_BODY_BYTES: usize = 3 * 1024 * 1024;
    let _fg_guard = core.enter_foreground_mail_activity();
    let _slot_guard = core.foreground_opens.slot_guard(surface, gen);

    if core.foreground_opens.is_stale(surface, gen) {
        return;
    }

    let _fg_permit = match core.sync_coordinator.acquire_foreground_open(
        &target_acct,
        super::FG_OPEN_BG_YIELD_GRACE,
        super::FG_OPEN_MAX_WAIT,
        || core.foreground_opens.is_stale(surface, gen),
    ) {
        Ok(permit) => permit,
        Err(super::OpenAcquireFailure::Superseded) => return,
        Err(super::OpenAcquireFailure::TimedOut) => {
            if !core.foreground_opens.is_stale(surface, gen) {
                let now_i64 = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
                core.with_session(|session| {
                    let _ = session.broadcast(
                        "mail:bodyUpdated",
                        json!({
                            "emailId": email_id,
                            "accountId": target_acct,
                            "bodyComplete": false,
                            "hasBody": initial_has_body,
                            "bodyLoading": false,
                            "bodyWarning": "Message download timed out. Use Retry download to try again.",
                            "bodyVersion": now_i64,
                        }),
                    );
                });
                core.notify_event_wake();
            }
            return;
        }
    };

    if core.foreground_opens.is_stale(surface, gen) {
        return;
    }

    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    core.release_cached_db_for_in_place_write();
    if let Ok(fresh_resp) = core.with_slow_mail_db(|cached| {
        db::handle_open_email_with_db(&cached.conn, &payload, allow_thread)
    }) {
        let fresh_body_complete = fresh_resp["email"]["bodyComplete"].as_bool() != Some(false);
        if fresh_body_complete {
            let now_i64 = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
            let updated_email = &fresh_resp["email"];
            core.with_session(|session| {
                let _ = session.broadcast(
                    "mail:bodyUpdated",
                    json!({
                        "emailId": email_id,
                        "accountId": target_acct,
                        "bodyComplete": updated_email["bodyComplete"],
                        "hasBody": updated_email["hasBody"],
                        "bodyLoading": false,
                        "bodyWarning": updated_email["bodyWarning"].as_str().unwrap_or(""),
                        "bodyVersion": now_i64,
                    }),
                );
            });
            core.notify_event_wake();
            return;
        }
    }

    if core.foreground_opens.is_stale(surface, gen) {
        return;
    }

    let token = core.with_state(|state| state.body_progress.queue(target_acct.clone(), "open", 0));
    core.with_state(|state| state.body_progress.start(token));
    let start_snap = build_body_progress_snapshot(&core);
    core.with_session(|session| {
        let _ = session.broadcast("mail:bodySyncStatus", start_snap);
    });

    core.release_cached_db_for_in_place_write();
    let mut host = CoreSpokeHost::new(&core, window_key);
    let fetch_res = morrow_mail_engine::transport::fetch_full_email_body(
        &mut host,
        &target_acct,
        &email_id,
        ON_DEMAND_MAX_BODY_BYTES,
    );

    let finish_tag = match &fetch_res {
        Ok(()) => "done",
        Err(err) => {
            let code = err["value"]["error"]["code"].as_str().unwrap_or("");
            let err_msg = err["value"]["error"]["message"].as_str().unwrap_or("");
            if is_rate_limit_sync_error(code, err_msg) {
                record_rate_limit_pause_for_account(&core, &target_acct);
                "rate-limit"
            } else {
                match code {
                    "source-limit" => "source-limit",
                    "message_changed" | "email-gone" => "message-changed",
                    _ => "download-failed",
                }
            }
        }
    };
    let now_i64 = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
    core.with_state(|state| {
        state
            .body_progress
            .finish(token, finish_tag, None, now_i64, |_, _, _| false);
    });
    let done_snap = build_body_progress_snapshot(&core);
    core.with_session(|session| {
        let _ = session.broadcast("mail:bodySyncStatus", done_snap);
    });

    match fetch_res {
        Ok(()) => {
            core.release_cached_db_for_in_place_write();
            let ids = vec![email_id.clone()];
            index_completed_bodies_fts(&core, &ids);
            if let Ok(resp) = core.with_slow_mail_db(|cached| {
                db::handle_open_email_with_db(&cached.conn, &payload, allow_thread)
            }) {
                let updated_email = &resp["email"];
                core.with_session(|session| {
                    let _ = session.broadcast(
                        "mail:bodyUpdated",
                        json!({
                            "emailId": email_id,
                            "accountId": target_acct,
                            "bodyComplete": updated_email["bodyComplete"],
                            "hasBody": updated_email["hasBody"],
                            "bodyLoading": false,
                            "bodyWarning": updated_email["bodyWarning"].as_str().unwrap_or(""),
                            "bodyVersion": now_i64,
                        }),
                    );
                });
            }
            core.notify_event_wake();
        }
        Err(err) => {
            if !core.foreground_opens.is_stale(surface, gen) {
                let err_msg = err["value"]["error"]["message"]
                    .as_str()
                    .unwrap_or("Full message download failed.")
                    .to_owned();
                core.release_cached_db_for_in_place_write();
                let has_body = core
                    .with_slow_mail_db(|cached| {
                        db::handle_open_email_with_db(&cached.conn, &payload, allow_thread)
                    })
                    .ok()
                    .and_then(|resp| resp["email"]["hasBody"].as_bool())
                    .unwrap_or(initial_has_body);
                core.with_session(|session| {
                    let _ = session.broadcast(
                        "mail:bodyUpdated",
                        json!({
                            "emailId": email_id,
                            "accountId": target_acct,
                            "bodyComplete": false,
                            "hasBody": has_body,
                            "bodyLoading": false,
                            "bodyWarning": err_msg,
                            "bodyVersion": now_i64,
                        }),
                    );
                });
            }
            core.notify_event_wake();
        }
    }
}

fn extract_neighbor_email_ids(payload: &Value, exclude_email_id: &str) -> Vec<String> {
    let Some(arr) = payload.get("neighborEmailIds").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(super::MAX_NEIGHBOR_PREFETCH_SLOTS);
    for item in arr {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed == exclude_email_id
            || out.iter().any(|existing| existing == trimmed)
        {
            continue;
        }
        out.push(trimmed.to_owned());
        if out.len() >= super::MAX_NEIGHBOR_PREFETCH_SLOTS {
            break;
        }
    }
    out
}

fn handle_open_email_live<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
    allow_thread: bool,
) -> Value {
    let window = window_key.window();
    let is_local = if window == Window::Reader {
        core.with_state(|state| {
            state
                .reader_seed
                .as_ref()
                .and_then(|seed| seed["accountId"].as_str())
                == Some(LOCAL_ACCOUNT_ID)
        })
    } else {
        payload["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID)
    };
    if is_local {
        let res = core.with_effects(|effects| {
            local_archive_read::handle_local_open_email(effects, &core.directory, payload)
        });
        return core.wrap_result(res);
    }

    let cache_only = payload["cacheOnly"].as_bool() == Some(true);
    let retry = payload["retry"].as_bool() == Some(true);
    let full = payload["full"].as_bool() == Some(true);
    let prefer_cache = payload["preferCache"].as_bool() == Some(true);
    let surface = super::OpenSurface::from_request(window, payload);
    let _fg_guard = (!cache_only).then(|| core.enter_foreground_mail_activity());

    let initial_res = if window != Window::Compose {
        core.with_mail_db(|cached| db::handle_open_email_with_db(&cached.conn, payload, allow_thread))
    } else {
        core.with_slow_mail_db(|cached| {
            db::handle_open_email_with_db(&cached.conn, payload, allow_thread)
        })
    };
    let Ok(mut cached_resp) = initial_res else {
        return core.wrap_result(initial_res);
    };

    let body_complete = cached_resp["email"]["bodyComplete"].as_bool() != Some(false);
    let draft_pending = cached_resp["email"]["draftPending"].as_bool() == Some(true);
    let is_draft = cached_resp["email"]["isDraft"].as_bool() == Some(true);
    let email_id = cached_resp["email"]["id"].as_str().unwrap_or("").to_owned();
    let acct_id = cached_resp["email"]["accountId"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    if window == Window::Main && !acct_id.is_empty() {
        let neighbor_ids = extract_neighbor_email_ids(payload, &email_id);
        if !neighbor_ids.is_empty() {
            let _ = core.enqueue_neighbor_body_prefetch(&acct_id, &neighbor_ids);
        }
    }
    let want_reply_headers = full;
    let needs_reply_headers =
        if want_reply_headers && !cache_only && body_complete && !retry && !draft_pending {
            let check = |cached: &mut db::CachedDb| {
                Ok(!db::email_has_reply_headers(
                    &cached.conn,
                    &acct_id,
                    &email_id,
                ))
            };
            if window != Window::Compose {
                core.with_mail_db(check)
            } else {
                core.with_slow_mail_db(check)
            }
            .unwrap_or(false)
        } else {
            false
        };
    if cache_only || (body_complete && !retry && !needs_reply_headers) {
        if core
            .foreground_opens
            .supersede_if_different(surface, &acct_id, &email_id)
        {
            core.sync_coordinator.notify_account(&acct_id);
        }
        return core.wrap_result(Ok(cached_resp));
    }
    let fetch_target = {
        let probe = |cached: &mut db::CachedDb| {
            Ok(db::email_remote_fetch_target(
                &cached.conn,
                &acct_id,
                &email_id,
            ))
        };
        if window != Window::Compose {
            core.with_mail_db(probe)
        } else {
            core.with_slow_mail_db(probe)
        }
    }
    .ok()
    .flatten();
    let Some((target_acct, _is_gmail)) = fetch_target else {
        return core.wrap_result(Ok(cached_resp));
    };

    let has_text_or_html = !cached_resp["email"]["textBody"]
        .as_str()
        .unwrap_or("")
        .trim()
        .is_empty()
        || !cached_resp["email"]["htmlBody"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty();

    if !morrow_mail_engine::transport::is_online() {
        if has_text_or_html {
            if cached_resp["email"]["bodyWarning"]
                .as_str()
                .unwrap_or("")
                .is_empty()
            {
                cached_resp["email"]["bodyWarning"] =
                    json!("Offline: showing downloaded preview only.");
            }
            return core.wrap_result(Ok(cached_resp));
        }
        return core.wrap_result(Err(super::error_envelope(
            "offline",
            "Connect to the internet to download the complete message.",
        )));
    }

    let has_snippet = !cached_resp["email"]["snippet"]
        .as_str()
        .unwrap_or("")
        .trim()
        .is_empty();
    let has_preview = has_text_or_html || (!is_draft && has_snippet);
    let can_stage_two = prefer_cache
        && !cache_only
        && !retry
        && !full
        && !body_complete
        && !is_draft
        && !draft_pending
        && has_preview;
    if can_stage_two {
        let (gen, coalesced) = core
            .foreground_opens
            .begin_open(surface, &target_acct, &email_id);
        core.sync_coordinator.notify_account(&target_acct);
        cached_resp["email"]["bodyLoading"] = json!(true);
        if !coalesced {
            let initial_has_body = cached_resp["email"]["hasBody"].as_bool().unwrap_or(false);
            let bg_core = core.clone_without_scheduler();
            let payload_owned = payload.clone();
            let target_acct_owned = target_acct.clone();
            let email_id_owned = email_id.clone();
            let _ = std::thread::Builder::new()
                .name("morrow-fg-open".to_owned())
                .spawn(move || {
                    run_async_foreground_open_upgrade(
                        bg_core,
                        AsyncForegroundOpenTask {
                            window_key,
                            payload: payload_owned,
                            allow_thread,
                            surface,
                            gen,
                            target_acct: target_acct_owned,
                            email_id: email_id_owned,
                            initial_has_body,
                        },
                    );
                });
        }
        return core.wrap_result(Ok(cached_resp));
    }

    const ON_DEMAND_MAX_BODY_BYTES: usize = 3 * 1024 * 1024;
    let (gen, _coalesced) = core
        .foreground_opens
        .begin_open(surface, &target_acct, &email_id);
    let _slot_guard = core.foreground_opens.slot_guard(surface, gen);
    core.sync_coordinator.notify_account(&target_acct);

    if core.foreground_opens.is_stale(surface, gen) {
        return core.wrap_result(Err(super::error_envelope(
            "superseded",
            "Message open was superseded.",
        )));
    }

    let _fg_permit = match core.sync_coordinator.acquire_foreground_open(
        &target_acct,
        super::FG_OPEN_BG_YIELD_GRACE,
        super::FG_OPEN_MAX_WAIT,
        || core.foreground_opens.is_stale(surface, gen),
    ) {
        Ok(permit) => permit,
        Err(super::OpenAcquireFailure::Superseded) => {
            return core.wrap_result(Err(super::error_envelope(
                "superseded",
                "Message open was superseded.",
            )));
        }
        Err(super::OpenAcquireFailure::TimedOut) => {
            if has_text_or_html && !retry {
                if cached_resp["email"]["bodyWarning"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .is_empty()
                {
                    cached_resp["email"]["bodyWarning"] =
                        json!("Message download timed out. Use Retry download to try again.");
                }
                return core.wrap_result(Ok(cached_resp));
            }
            return core.wrap_result(Err(super::error_envelope(
                "timeout",
                "Message download timed out. Please try again.",
            )));
        }
    };

    if core.foreground_opens.is_stale(surface, gen) {
        return core.wrap_result(Err(super::error_envelope(
            "superseded",
            "Message open was superseded.",
        )));
    }

    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    core.release_cached_db_for_in_place_write();
    let recheck_res = core.with_slow_mail_db(|cached| {
        db::handle_open_email_with_db(&cached.conn, payload, allow_thread)
    });
    let Ok(fresh_resp) = recheck_res else {
        return core.wrap_result(recheck_res);
    };
    cached_resp = fresh_resp;
    let fresh_body_complete = cached_resp["email"]["bodyComplete"].as_bool() != Some(false);
    let fresh_draft_pending = cached_resp["email"]["draftPending"].as_bool() == Some(true);
    let fresh_acct_id = cached_resp["email"]["accountId"]
        .as_str()
        .unwrap_or(&acct_id);
    let fresh_needs_reply_headers =
        if want_reply_headers && !cache_only && fresh_body_complete && !retry && !fresh_draft_pending
        {
            core.with_slow_mail_db(|cached| {
                Ok(!db::email_has_reply_headers(
                    &cached.conn,
                    fresh_acct_id,
                    &email_id,
                ))
            })
            .unwrap_or(false)
        } else {
            false
        };
    if fresh_body_complete && !retry && !fresh_needs_reply_headers {
        return core.wrap_result(Ok(cached_resp));
    }

    if core.foreground_opens.is_stale(surface, gen) {
        return core.wrap_result(Err(super::error_envelope(
            "superseded",
            "Message open was superseded.",
        )));
    }

    let token = core.with_state(|state| state.body_progress.queue(target_acct.clone(), "open", 0));
    core.with_state(|state| state.body_progress.start(token));
    let start_snap = build_body_progress_snapshot(core);
    core.with_session(|session| {
        let _ = session.broadcast("mail:bodySyncStatus", start_snap);
    });

    core.release_cached_db_for_in_place_write();
    let mut host = CoreSpokeHost::new(core, window_key);
    let fetch_res = morrow_mail_engine::transport::fetch_full_email_body(
        &mut host,
        &target_acct,
        &email_id,
        ON_DEMAND_MAX_BODY_BYTES,
    );

    let finish_tag = match &fetch_res {
        Ok(()) => "done",
        Err(err) => {
            let code = err["value"]["error"]["code"].as_str().unwrap_or("");
            let err_msg = err["value"]["error"]["message"].as_str().unwrap_or("");
            if is_rate_limit_sync_error(code, err_msg) {
                record_rate_limit_pause_for_account(core, &target_acct);
                "rate-limit"
            } else {
                match code {
                    "source-limit" => "source-limit",
                    "message_changed" | "email-gone" => "message-changed",
                    _ => "download-failed",
                }
            }
        }
    };
    let now_i64 = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
    core.with_state(|state| {
        state
            .body_progress
            .finish(token, finish_tag, None, now_i64, |_, _, _| false);
    });
    let done_snap = build_body_progress_snapshot(core);
    core.with_session(|session| {
        let _ = session.broadcast("mail:bodySyncStatus", done_snap);
    });

    match fetch_res {
        Ok(()) => {
            core.release_cached_db_for_in_place_write();
            let ids = vec![email_id.clone()];
            index_completed_bodies_fts(core, &ids);
            let updated_res = core.with_slow_mail_db(|cached| {
                db::handle_open_email_with_db(&cached.conn, payload, allow_thread)
            });
            if let Ok(ref resp) = updated_res {
                let updated_email = &resp["email"];
                core.with_session(|session| {
                    let _ = session.broadcast(
                        "mail:bodyUpdated",
                        json!({
                            "emailId": email_id,
                            "accountId": target_acct,
                            "bodyComplete": updated_email["bodyComplete"],
                            "hasBody": updated_email["hasBody"],
                            "bodyLoading": false,
                            "bodyWarning": updated_email["bodyWarning"].as_str().unwrap_or(""),
                            "bodyVersion": now_i64,
                        }),
                    );
                });
            }
            core.notify_event_wake();
            core.wrap_result(updated_res)
        }
        Err(err) => {
            core.notify_event_wake();
            let err_msg = err["value"]["error"]["message"]
                .as_str()
                .unwrap_or("Full message download failed.")
                .to_owned();
            let err_code = err["value"]["error"]["code"].as_str().unwrap_or("");
            if err_code != "email-gone" && !retry {
                core.release_cached_db_for_in_place_write();
                if let Ok(fresh_resp) = core.with_slow_mail_db(|cached| {
                    db::handle_open_email_with_db(&cached.conn, payload, allow_thread)
                }) {
                    cached_resp = fresh_resp;
                }
            }
            let has_preview = !cached_resp["email"]["textBody"]
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty()
                || !cached_resp["email"]["htmlBody"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .is_empty();
            if has_preview && err_code != "email-gone" && !retry {
                if cached_resp["email"]["bodyWarning"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .is_empty()
                {
                    cached_resp["email"]["bodyWarning"] = json!(err_msg);
                }
                return core.wrap_result(Ok(cached_resp));
            }
            core.with_state(|state| state.live_reads += 1);
            err
        }
    }
}

fn index_completed_bodies_fts<E: PlatformEffects>(core: &LiveCore<E>, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    if let Ok(gate) = core.fts_sync_gate.try_lock() {
        let mut indexed_ok = false;
        let mut needs_bg_wake = false;
        if let Some(engine) = core.mail_db_engine() {
            let core_bg = core.clone_without_scheduler();
            let ids_owned = ids.to_vec();
            if let Ok((ok, wake)) = engine.write_raw(WritePriority::Background, move |rw_db| {
                if db::has_table(rw_db, "message_fts") && db::has_table(rw_db, "message_fts_doc") {
                    let ok = fts_sync::index_message_ids(rw_db, &ids_owned).is_ok();
                    let wake = fts_sync::drain_resync_flag(&core_bg, rw_db);
                    Ok((ok, wake))
                } else {
                    Ok((true, false))
                }
            }) {
                indexed_ok = ok;
                needs_bg_wake = wake;
            }
        } else if !core.live_sqlite {
            if let Ok(mut rw_db) =
                morrow_mail_engine::storage::open_mail_db(Some(&core.directory))
            {
                if db::has_table(&rw_db, "message_fts") && db::has_table(&rw_db, "message_fts_doc")
                {
                    indexed_ok = fts_sync::index_message_ids(&mut rw_db, ids).is_ok();
                    needs_bg_wake = fts_sync::drain_resync_flag(core, &mut rw_db);
                } else {
                    indexed_ok = true;
                }
            }
        }
        drop(gate);
        if needs_bg_wake {
            core.fts_resync_needed.store(true, Ordering::SeqCst);
            core.fts_catch_up_clean.store(false, Ordering::SeqCst);
            core.notify_bg_sync_wake();
        }
        if !indexed_ok {
            core.mark_fts_dirty_ids(ids);
        }
    } else {
        core.mark_fts_dirty_ids(ids);
    }
}

pub(super) fn spoke_or<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    channel: &str,
    payload: &Value,
    fallback: impl FnOnce(&LiveCore<E>) -> Value,
) -> Value {
    dispatch_spoke(core, window_key, channel, payload).unwrap_or_else(|| fallback(core))
}

pub(super) fn should_cancel_skill_schedule_on_reply(
    channel: &str,
    payload: &Value,
    reply_val: &Value,
) -> bool {
    reply_val["value"]["success"] == true
        && (matches!(
            channel,
            "emailBrain:deleteSkillSchedule"
                | "emailBrain:removeSkill"
                | "emailBrain:deleteCustomSkill"
        ) || (matches!(
            channel,
            "emailBrain:setSkillSchedule" | "emailBrain:setSkillTrigger"
        ) && (reply_val["value"]["data"]["schedule"]["paused"] == true
            || payload["paused"] == true
            || payload["enabled"] == false)))
}

pub(super) type SpokeDispatch = fn(&mut dyn SpokeHost, &str, &Value) -> Option<Value>;

pub(super) fn spoke_is_in_place_sqlite_write(channel: &str) -> bool {
    spoke_requires_db_cache_release(channel)
        && !matches!(
            channel,
            "mail:addAccount"
                | "mail:connectImapSmtp"
                | "mail:removeAccount"
                | "mail:migrateGmail"
                | "mail:mboxDiscard"
        )
}

pub(super) fn spoke_requires_db_cache_release(channel: &str) -> bool {
    matches!(
        channel,
        // mailbox_state (all write mail.sqlite)
        "mail:markRead"
            | "mail:markReadBatch"
            | "mail:toggleStar"
            | "mail:toggleStarBatch"
            | "mail:archive"
            | "mail:archiveBatch"
            | "mail:threadArchive"
            | "mail:delete"
            | "mail:deleteBatch"
            | "mail:threadTrash"
            | "mail:moveToFolder"
            | "mail:undoRemoval"
            | "mail:snoozeThread"
            | "mail:unsnoozeThread"
            // mail_engine writes
            | "mail:addAccount"
            | "mail:connectImapSmtp"
            | "mail:removeAccount"
            | "mail:setAccountLabel"
            | "mail:listFromNetwork"
            | "mail:send"
            | "mail:migrateGmail"
            | "mail:importGoogleOauth"
            | "mail:clearGoogleOauth"
            | "mail:grantOrganize"
            | "mail:grantRules"
            | "mail:grantVacation"
            // compose_reply writes
            | "mail:upsertDraft"
            | "mail:scheduleSend"
            | "mail:cancelScheduled"
            | "mail:editScheduled"
            | "mail:restoreScheduled"
            | "mail:dsnRedraft"
            | "mail:saveTemplate"
            | "mail:deleteTemplate"
            | "mail:upsertSignature"
            | "mail:deleteSignature"
            | "mail:stageForwardOriginals"
            | "mail:reviewForwardOriginals"
            | "mail:prepareDraft"
            | "mail:prepareForward"
            | "mail:sentFollowups"
            // mailbox_transfer writes
            | "mail:createProviderFolder"
            | "mail:renameProviderFolder"
            | "mail:deleteProviderFolder"
            | "mail:moveProviderFolder"
            | "mail:moveFolder"
            | "mail:moveProviderMessage"
            | "mail:modifyMessageLabels"
            | "mail:crossMailboxCopy"
            | "mail:crossMailboxMove"
            | "mail:folderManagement"
            // mbox_archive writes
            | "mail:mboxStart"
            | "mail:mboxCancel"
            | "mail:mboxDiscard"
            | "mail:manageLocalFolder"
            | "mail:moveLocalMessage"
            | "mail:transferToLocal"
            // attachment_store writes
            | "mail:uploadAttachment"
            | "mail:downloadAttachment"
            | "mail:fetchAttachmentBytes"
            | "mail:downloadAttachmentsZip"
            // mail_rules writes
            | "mail:saveInboxRule"
            | "mail:deleteInboxRule"
            // mail_protocol_parse
            | "mail:unsubscribe"
            // timeline_ai_core writes
            | "timeline:generate"
            | "timeline:delete"
            | "timeline:download"
    )
}

fn should_route_folder_management_to_mail_engine<E: PlatformEffects>(
    core: &LiveCore<E>,
    payload: &Value,
) -> bool {
    let action = payload["action"].as_str().unwrap_or("");
    let is_imap_action = action == "create"
        || action == "cancelReview"
        || (action == "review" && payload["intent"].as_str() == Some("create"));
    if !is_imap_action {
        return false;
    }
    let account_id = payload["accountId"].as_str().unwrap_or("").trim();
    if account_id.is_empty() {
        return false;
    }
    core.with_slow_mail_db(|cached| {
        Ok(
            morrow_mail_engine::storage::account_by_id(&cached.conn, account_id).is_some_and(
                |acc| {
                    acc.mail_transport != "gmail_api"
                        && !(acc.profile.eq_ignore_ascii_case("gmail") && acc.auth_kind == "oauth2")
                },
            ),
        )
    })
    .unwrap_or(false)
}

fn review_followup_overview<E: PlatformEffects>(
    host: &CoreSpokeHost<'_, E>,
    payload: &Value,
    data: &mut Value,
) {
    use morrow_ai_assistant::followup_semantic::{
        authorize_followup_target, classify_followup_candidates,
    };
    use morrow_compose_reply::{
        cache_followup_verdicts, collect_followup_semantic_threads, followup_settings_snapshot,
        storage, update_followup_ownership, with_current_followup_settings,
    };

    static ACTIVE_REVIEW: Mutex<()> = Mutex::new(());
    let profile = &host.core.directory;
    let settings = followup_settings_snapshot(profile);
    if !settings.0.proactive_enabled
        || !settings.0.semantic_check_enabled
        || !data["awaitingReply"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["ownershipReason"] == "direct_to"))
    {
        return;
    }
    let Some(target) = authorize_followup_target(host) else {
        return;
    };
    let _review = ACTIVE_REVIEW.try_lock().ok();
    let authorized = || {
        morrow_ai_assistant::verified_followup_target_fp(host).as_deref()
            == Some(target.fingerprint())
    };
    let plan = if _review.is_some()
        && payload["semanticCheck"] != false
        && authorized()
        && with_current_followup_settings(profile, &settings, || ()).is_some()
    {
        storage::with_mail_read_if_present(host, |conn| {
            let read = conn.unchecked_transaction().map_err(|_| Value::Null)?;
            Ok(collect_followup_semantic_threads(
                &read,
                profile,
                &settings.0,
                now_epoch_ms() as i64,
                target.fingerprint(),
            ))
        })
        .ok()
        .flatten()
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    let checked: Vec<_> = if !plan.is_empty()
        && with_current_followup_settings(profile, &settings, || ()).is_some()
    {
        let messages: Vec<_> = plan
            .iter()
            .map(|thread| thread.messages.as_slice())
            .collect();
        let verdicts = classify_followup_candidates(&target, &messages).unwrap_or_default();
        plan.into_iter()
            .zip(verdicts)
            .map(|(thread, verdict)| (thread, verdict.as_str().to_owned()))
            .collect()
    } else {
        Vec::new()
    };

    let verified = authorized();
    let mut checked_slot = (!checked.is_empty()).then_some(checked);
    let applied = with_current_followup_settings(profile, &settings, || {
        let target_fp = verified.then(|| target.fingerprint());
        if let (Some(target_fp), Some(checked_owned)) = (target_fp, checked_slot.take()) {
            let profile_owned = profile.to_path_buf();
            let settings_owned = settings.0.clone();
            let now_ms = now_epoch_ms() as i64;
            let target_owned = target_fp.to_owned();
            let _ = storage::with_mail_write(host, WritePriority::Foreground, move |conn| {
                let _ = cache_followup_verdicts(
                    conn,
                    &profile_owned,
                    &settings_owned,
                    now_ms,
                    &target_owned,
                    &checked_owned,
                );
                Ok(())
            });
        }
        let _ = storage::with_mail_read_if_present(host, |conn| {
            update_followup_ownership(
                conn,
                profile,
                &settings.0,
                now_epoch_ms() as i64,
                target_fp,
                data,
            );
            Ok(())
        });
    });
    if applied.is_none() {
        let current = followup_settings_snapshot(profile);
        let _ = storage::with_mail_read_if_present(host, |conn| {
            update_followup_ownership(
                conn,
                profile,
                &current.0,
                now_epoch_ms() as i64,
                None,
                data,
            );
            Ok(())
        });
    }
}

fn dispatch_spoke<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    dispatch_spoke_with_shell_save_auth(core, window_key, channel, payload, false)
}

fn untrusted_dialog_path_keys(channel: &str, payload: &Value) -> &'static [&'static str] {
    let action = payload.get("action").and_then(Value::as_str);
    match channel {
        "mail:mboxPick" | "mail:emlPick" => &["paths", "filePaths"],
        "mail:importGoogleOauth" => &["json", "raw", "filePath"],
        "mail:attachmentSaveList" if action == Some("prepare") => &["directory"],
        "mail:downloadAttachment" | "mail:downloadAttachmentsZip" => {
            &["targetPath", "path", "filePath", "directory"]
        }
        "mail:exportLocalMbox" if action == Some("save") => &["filePath", "destination", "path"],
        "mail:exportLocalMessage" => &["filePath", "destination", "path", "directory"],
        _ => &[],
    }
}

fn dispatch_spoke_with_shell_save_auth<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    channel: &str,
    payload: &Value,
    shell_save_authorized: bool,
) -> Option<Value> {
    let sanitized_payload_owned;
    let payload = if !shell_save_authorized {
        let strip_keys = untrusted_dialog_path_keys(channel, payload);
        if !strip_keys.is_empty() && payload.is_object() {
            let mut fields = payload.as_object().unwrap().clone();
            let mut removed = false;
            for key in strip_keys {
                if fields.remove(*key).is_some() {
                    removed = true;
                }
            }
            if removed {
                sanitized_payload_owned = Value::Object(fields);
                &sanitized_payload_owned
            } else {
                payload
            }
        } else {
            payload
        }
    } else {
        payload
    };
    let window = window_key.window();
    let is_ui_send = channel == "mail:send" && matches!(window, Window::Main | Window::Compose);
    let _fg_guard = is_ui_send.then(|| core.enter_foreground_mail_activity());
    let send_acct = is_ui_send
        .then(|| payload["accountId"].as_str().unwrap_or("").trim())
        .filter(|s| !s.is_empty());
    let _send_user_permit = send_acct.map(|acct| core.sync_coordinator.acquire_user(acct));
    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    if core.live_sqlite && !core.directory.join(super::MAIL_DB).exists() {
        core.close_cached_db();
        let outcome = core.with_effects(|effects| {
            super::mail_schema::ensure_live_mail_db(effects, &core.directory)
        });
        match outcome {
            Ok(notes) => {
                for note in notes {
                    core.push_debug_line("storage.normalize", &note);
                }
                core.reattach_bg_db_if_needed();
            }
            Err(err) => core.push_debug_line("storage.normalize", &err),
        }
    }
    let route_folder_mgmt_to_engine = window == Window::Main
        && channel == "mail:folderManagement"
        && should_route_folder_management_to_mail_engine(core, payload);
    let release_cache = spoke_requires_db_cache_release(channel);
    let in_place_write = spoke_is_in_place_sqlite_write(channel);
    if release_cache {
        if matches!(channel, "mail:removeAccount" | "mail:mboxDiscard") {
            core.close_cached_db();
        } else if in_place_write {
            core.release_cached_db_for_in_place_write();
        } else {
            core.release_cached_db_for_write();
        }
    }
    if fts_sync::spoke_may_mutate_fts_content(channel, payload) {
        core.fts_catch_up_clean.store(false, Ordering::SeqCst);
    }
    let mut host = CoreSpokeHost::new(core, window_key);
    host.timeline_export_shell_authorized =
        shell_save_authorized && window == Window::Reader && channel == "timeline:export";
    let _preflight_guard = if matches!(
        channel,
        "mail:fetchAttachmentBytes"
            | "mail:downloadAttachment"
            | "mail:downloadAttachmentsZip"
            | "mail:openAttachmentExternally"
            | "mail:previewAttachedMessage"
            | "mail:prepareForward"
            | "mail:prepareDraft"
            | "mail:attachmentSaveList"
    ) {
        match morrow_attachment_store::store::begin_preflight_request(&host, payload) {
            Ok(Some(pre)) => {
                host.cancellation = Some(pre.cancelled_flag());
                Some(pre)
            }
            Ok(None) => None,
            Err(err) => {
                return Some(
                    host.core
                        .wrap_result(Err(error_envelope(err.code, err.message))),
                );
            }
        }
    } else {
        None
    };
    let reply = if matches!(window, Window::Main | Window::Reader)
        && channel == "mail:exportLocalMessage"
    {
        let mut transport = LiveCoreTransferTransport { core, window_key };
        morrow_mbox_archive::ipc::dispatch_export_eml_with_transport(
            &mut host,
            payload,
            &mut transport,
        )
    } else if window == Window::Main && channel == "mail:transferToLocal" {
        let mut transport = LiveCoreTransferTransport { core, window_key };
        let res = morrow_mbox_archive::ipc::dispatch_transfer_to_local_with_transport(
            &mut host,
            payload,
            &mut transport,
        );
        if res.is_some() {
            host.core.with_state(|state| state.live_reads += 1);
        }
        res
    } else if window == Window::Main
        && matches!(channel, "mail:crossMailboxCopy" | "mail:crossMailboxMove")
    {
        let mut transport = LiveCoreCrossMailboxTransport { core, window_key };
        let res = morrow_mailbox_transfer::ipc::dispatch_cross_mailbox_with_transport(
            &mut host,
            channel,
            payload,
            &mut transport,
        );
        if res.is_some() {
            host.core.with_state(|state| state.live_reads += 1);
        }
        res
    } else if window == Window::Main && channel == "mail:listFromNetwork" {
        if let Some(account_id) = payload
            .get("accountId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            flush_pending_mail_actions_for_account(&mut host, account_id);
        }
        let res = morrow_mail_engine::transport::list_from_network_with_imap_rule_planner(
            &mut host,
            payload,
            Some(plan_imap_rules_json),
        );
        host.core.with_state(|state| state.live_reads += 1);
        Some(res)
    } else if (matches!(window, Window::Main | Window::Reader)
        && matches!(
            channel,
            "mail:listProviderFolders" | "mail:modifyMessageLabels" | "mail:moveProviderMessage"
        ))
        || (window == Window::Main
            && matches!(
                channel,
                "mail:createProviderFolder"
                    | "mail:renameProviderFolder"
                    | "mail:moveProviderFolder"
            ))
    {
        dispatch_mailbox_transfer_live(&mut host, window, channel, payload)
    } else if matches!(window, Window::Main | Window::Reader)
        && matches!(
            channel,
            "mail:markRead"
                | "mail:markReadBatch"
                | "mail:toggleStar"
                | "mail:toggleStarBatch"
                | "mail:archive"
                | "mail:archiveBatch"
                | "mail:threadArchive"
                | "mail:delete"
                | "mail:deleteBatch"
                | "mail:threadTrash"
                | "mail:moveToFolder"
                | "mail:undoRemoval"
                | "mail:snoozeThread"
                | "mail:unsnoozeThread"
        )
    {
        if matches!(
            channel,
            "mail:markRead" | "mail:markReadBatch" | "mail:toggleStar" | "mail:toggleStarBatch"
        ) && payload_targets_local_archive(window, host.reader_seed(), payload)
        {
            dispatch_local_state_live(&mut host, channel, payload)
        } else {
            dispatch_mailbox_state_live(&mut host, channel, payload)
        }
    } else if window == Window::Main
        && (channel == "mail:moveFolder" || route_folder_mgmt_to_engine)
    {
        let res = morrow_mail_engine::ipc::dispatch(&mut host, channel, payload);
        if res.is_some() {
            host.core.with_state(|state| state.live_reads += 1);
        }
        res
    } else if window == Window::Main && channel == "mail:folderManagement" {
        dispatch_folder_management_live(&mut host, payload)
    } else if matches!(window, Window::Main | Window::Reader) && channel == "mail:unsubscribe" {
        dispatch_unsubscribe_live(core, window_key, payload)
    } else if matches!(
        channel,
        "mail:fetchAttachmentBytes"
            | "mail:downloadAttachment"
            | "mail:downloadAttachmentsZip"
            | "mail:openAttachmentExternally"
            | "mail:previewAttachedMessage"
    ) && payload_targets_local_archive(window, host.reader_seed(), payload)
    {
        dispatch_local_attachment_spoke(&mut host, channel, payload)
    } else if window == Window::Main && channel.starts_with("bot:") && core.live_sqlite {
        let gate_closed = core.is_update_gate_closed();
        let res = if !gate_closed {
            if let Some(ref ctrl) = core.bot_controller {
                let ops = super::bot_backend::make_host_mail_ops(core);
                morrow_bot_server::ipc::dispatch_with_controller(&mut host, channel, payload, ctrl, ops)
            } else {
                morrow_bot_server::ipc::dispatch(&mut host, channel, payload)
            }
        } else {
            morrow_bot_server::ipc::dispatch(&mut host, channel, payload)
        };
        if res.is_some() {
            host.core.with_state(|state| state.live_reads += 1);
        }
        res
    } else {
        prefetch_remote_attachments_if_needed(&mut host, channel, payload);
        if host
            .cancellation
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
        {
            return Some(
                host.core
                    .wrap_result(Err(error_envelope("cancelled", "cancelled"))),
            );
        }
        let agent_policy_dispatch: SpokeDispatch = if core.live_sqlite {
            morrow_agent_policy::ipc::dispatch
        } else {
            morrow_agent_policy::ipc::dispatch_without_migration
        };
        let dispatches: [SpokeDispatch; 13] = [
            morrow_mbox_archive::ipc::dispatch,
            morrow_attachment_store::ipc::dispatch,
            morrow_compose_reply::ipc::dispatch,
            morrow_timeline_ai_core::ipc::dispatch,
            agent_policy_dispatch,
            morrow_ai_assistant::ipc::dispatch,
            morrow_mailbox_state::ipc::dispatch,
            morrow_mailbox_transfer::ipc::dispatch,
            morrow_mail_protocol_parse::ipc::dispatch,
            morrow_mail_engine::ipc::dispatch,
            morrow_mail_rules::ipc::dispatch,
            morrow_calendar_dates::ipc::dispatch,
            morrow_bot_server::ipc::dispatch,
        ];
        let mut res = dispatch_spoke_with(&mut host, &dispatches, channel, payload);
        if window == Window::Main
            && channel == "mail:sentFollowups"
            && payload["action"] == "overview"
        {
            if let Some(reply) = res
                .as_mut()
                .filter(|reply| reply["value"]["success"] == true)
            {
                review_followup_overview(&host, payload, &mut reply["value"]["data"]);
            }
        }
        if channel == "mail:upsertDraft" && matches!(window, Window::Main | Window::Compose) {
            if let Some(ref mut reply) = res {
                maybe_sync_saved_draft_remote(&mut host, payload, reply);
            }
        }
        res
    };
    if release_cache {
        if matches!(channel, "mail:removeAccount" | "mail:mboxDiscard") {
            core.close_cached_db();
        } else if in_place_write {
            core.release_cached_db_for_in_place_write();
        } else {
            core.release_cached_db_for_write();
        }
    }
    if fts_sync::spoke_may_mutate_fts_content(channel, payload) {
        core.fts_catch_up_clean.store(false, Ordering::SeqCst);
    }
    if let Some(ref reply_val) = reply {
        fts_sync::sync_after_write(core, channel, payload, reply_val);
        super::delta_push::emit_spoke_domain_mutations(core, channel, payload, reply_val);
        if reply_val["value"]["success"] == true {
            if matches!(channel, "mail:snoozeThread" | "mail:unsnoozeThread")
                || (channel == "mail:sentFollowups"
                    && matches!(
                        payload["action"].as_str(),
                        Some("save" | "dismiss" | "savePersonal" | "completePersonal" | "closeThread" | "saveSettings")
                    ))
            {
                core.notify_bg_sync_wake();
            }
            if matches!(
                channel,
                "mail:send" | "mail:delete" | "mail:deleteBatch" | "mail:threadTrash"
            ) {
                morrow_attachment_store::store::release_uploads_from_payload(
                    Some(&core.directory),
                    payload,
                    true,
                );
            } else if channel == "mail:upsertDraft" {
                morrow_attachment_store::store::release_uploads_from_payload(
                    Some(&core.directory),
                    payload,
                    false,
                );
            }
        }
        if matches!(
            channel,
            "mail:scheduleSend"
                | "mail:restoreScheduled"
                | "mail:cancelScheduled"
                | "mail:editScheduled"
        ) && reply_val["value"]["success"] == true
        {
            core.notify_scheduled_wake();
        }
        if core.live_sqlite
            && reply_val["value"]["success"] == true
            && reply_val["value"]["data"]["pending"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty())
        {
            core.notify_action_wake();
        }
        if core.live_sqlite {
            if should_cancel_skill_schedule_on_reply(channel, payload, reply_val) {
                core.cancel_in_flight_skill_schedule();
            } else if (matches!(
                channel,
                "emailBrain:setSkillSchedule"
                    | "emailBrain:setSkillTrigger"
                    | "emailBrain:installSkill"
                    | "emailBrain:saveCustomSkill"
            ) && reply_val["value"]["success"] == true)
                || (channel == "host:aiConsentGrant" && reply_val.get("error").is_none())
            {
                core.notify_skill_schedule_wake();
            } else if matches!(
                channel,
                "host:aiConsentRevoke"
                    | "host:aiSaveConfig"
                    | "host:chatgptSignOut"
                    | "host:chatgptSelect"
                    | "host:chatgptPreferences"
            ) && reply_val.get("error").is_none()
            {
                core.cancel_in_flight_skill_schedule();
            }
        }
    }
    reply
}

pub(super) fn dispatch_spoke_with<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    dispatches: &[SpokeDispatch],
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    for handler in dispatches {
        if let Some(reply) = handler(host, channel, payload) {
            host.core.with_state(|state| state.live_reads += 1);
            return Some(reply);
        }
    }
    None
}

fn plan_imap_rules_json(rules: &Value, messages: &Value) -> Value {
    serde_json::to_value(morrow_mail_rules::imap::plan_imap(rules, messages))
        .unwrap_or_else(|_| Value::Array(Vec::new()))
}

fn handle_read_cached_body_live<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
) -> Value {
    if window_key.window() == Window::Main {
        if let Some(acct_id) = payload["accountId"].as_str() {
            let exclude_id = payload["emailId"].as_str().unwrap_or("");
            let neighbor_ids = extract_neighbor_email_ids(payload, exclude_id);
            if !neighbor_ids.is_empty() {
                let _ = core.enqueue_neighbor_body_prefetch(acct_id, &neighbor_ids);
            }
        }
    }
    let res = if payload["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID) {
        core.with_effects(|effects| {
            local_archive_read::handle_local_read_cached_body(effects, &core.directory, payload)
        })
    } else if let Some(engine) = core.mail_db_engine() {
        if window_key.window() == Window::Compose {
            db::handle_read_cached_body_with_engine_lane(
                &engine,
                ReadLane::Pooled,
                None,
                payload,
            )
        } else {
            db::handle_read_cached_body_with_engine(&engine, None, payload)
        }
    } else if window_key.window() == Window::Compose {
        core.with_slow_mail_db(|cached| db::handle_read_cached_body_with_db(&cached.conn, payload))
    } else {
        core.with_mail_db(|cached| db::handle_read_cached_body_with_db(&cached.conn, payload))
    };
    core.wrap_result(res)
}

fn handle_preview_attachment_data_live<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    seed: Option<&Value>,
    payload: &Value,
) -> Value {
    let window = window_key.window();
    let is_local = if window == Window::Reader {
        seed.is_some_and(|s| s["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID))
    } else {
        payload["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID)
    };
    if is_local {
        let res = core.with_effects(|effects| {
            local_archive_read::handle_local_preview_attachment_data(
                effects,
                &core.directory,
                seed,
                payload,
            )
        });
        return core.wrap_result(res);
    }
    let res = core.with_slow_mail_db(|cached| {
        db::handle_preview_attachment_data_with_db(&cached.conn, seed, payload)
    });
    if let Err(ref err) = res {
        if err["error"]["code"].as_str() == Some("not-found") && core.live_sqlite && is_online() {
            if let Ok(query) = domain::parse_preview_attachment_request(seed, payload) {
                let _fg_guard = core.enter_foreground_mail_activity();
                let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
                let mut host = CoreSpokeHost::new(core, window_key);
                let _preflight_guard = match morrow_attachment_store::store::begin_preflight_request(
                    &host, payload,
                ) {
                    Ok(Some(pre)) => {
                        host.cancellation = Some(pre.cancelled_flag());
                        Some(pre)
                    }
                    Ok(None) => None,
                    Err(err) => {
                        return core.wrap_result(Err(error_envelope(err.code, err.message)));
                    }
                };
                core.release_cached_db_for_in_place_write();
                let att_id = query.attachment_id.to_owned();
                let cancel_flag = host.cancellation.clone();
                let fetch_res = ensure_attachment_bytes_cached_cancellable(
                    &mut host,
                    query.account_id,
                    query.email_id,
                    Some(slice::from_ref(&att_id)),
                    cancel_flag.as_ref(),
                );
                if cancel_flag
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::SeqCst))
                {
                    return core.wrap_result(Err(error_envelope("cancelled", "cancelled")));
                }
                if let Err(fetch_err) = fetch_res {
                    if fetch_err["error"]["code"].as_str() == Some("cancelled") {
                        return core.wrap_result(Err(fetch_err));
                    }
                }
                let retry = core.with_slow_mail_db(|cached| {
                    db::handle_preview_attachment_data_with_db(&cached.conn, seed, payload)
                });
                return core.wrap_result(retry);
            }
        }
    }
    core.wrap_result(res)
}

fn handle_search_sender_live<E: PlatformEffects>(core: &LiveCore<E>, payload: &Value) -> Value {
    let gen = core.begin_cancellable_query(QueryLane::SearchSender);
    let res = core.with_cancellable_mail_db(
        QueryLane::SearchSender,
        gen,
        || json!({ "rows": [], "accounts": [], "resume": Value::Null, "interrupted": true }),
        |cached| {
            let pending_fts = core.has_pending_fts_resync();
            let fts_clean = core.live_sqlite
                && core.active_spokes.load(Ordering::SeqCst) == 0
                && core.fts_catch_up_clean.load(Ordering::SeqCst)
                && !pending_fts
                && core.fts_dirty_ids_empty();
            if fts_clean && cached.has_fts_doc {
                cached.fts_doc_complete = Some(true);
            }
            db::handle_search_sender_with_cache_and_dirty(cached, pending_fts, payload)
        },
    );
    core.wrap_result(res)
}

fn handle_reader_grant_rules<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    seed: &Value,
    payload: &Value,
) -> Value {
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let req_acc = payload.get("accountId").and_then(Value::as_str);
    let req_id = payload.get("id").and_then(Value::as_str);
    let valid = !seed_acc.is_empty()
        && (req_acc.is_some() || req_id.is_some())
        && req_acc.is_none_or(|a| !a.is_empty() && a == seed_acc)
        && req_id.is_none_or(|id| !id.is_empty() && id == seed_acc);
    if !valid {
        return domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Action does not belong to this reader.",
        )));
    }
    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    core.release_cached_db_for_write();
    let mut host = CoreSpokeHost::new(core, window_key);
    let reply = grant_rules(&mut host, payload);
    core.with_state(|state| state.live_reads += 1);
    reply
}

fn payload_targets_local_archive(window: Window, seed: Option<&Value>, payload: &Value) -> bool {
    if payload.get("accountId").and_then(Value::as_str) == Some(LOCAL_ACCOUNT_ID) {
        return true;
    }
    if window == Window::Reader
        && seed.is_some_and(|s| s["accountId"].as_str() == Some(LOCAL_ACCOUNT_ID))
    {
        return true;
    }
    payload
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            !items.is_empty()
                && items.iter().all(|item| {
                    item.get("accountId")
                        .or_else(|| payload.get("accountId"))
                        .and_then(Value::as_str)
                        == Some(LOCAL_ACCOUNT_ID)
                })
        })
}

fn check_reader_batch_or_single_scope(host: &dyn SpokeHost, payload: &Value) -> Option<Value> {
    let Some(seed) = host.reader_seed() else {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Reader window is not bound.",
        ))));
    };
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
    if seed_acc.is_empty() || seed_msg.is_empty() {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Reader window is not bound.",
        ))));
    }
    let scope_err = || {
        Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Action does not belong to this reader.",
        ))))
    };
    if let Some(req_acc) = payload.get("accountId").filter(|v| !v.is_null()) {
        if req_acc.as_str() != Some(seed_acc) {
            return scope_err();
        }
    }
    let has_valid_top_email = match payload.get("emailId").filter(|v| !v.is_null()) {
        Some(req_msg) => {
            if req_msg.as_str() != Some(seed_msg) {
                return scope_err();
            }
            true
        }
        None => false,
    };
    if let Some(items_val) = payload.get("items").filter(|v| !v.is_null()) {
        let Some(items) = items_val.as_array() else {
            return scope_err();
        };
        for item in items {
            let item_msg = item
                .get("emailId")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let item_acc = item.get("accountId").filter(|v| !v.is_null());
            if item_msg != seed_msg || item_acc.is_some_and(|v| v.as_str() != Some(seed_acc)) {
                return scope_err();
            }
        }
        if items.is_empty() && !has_valid_top_email {
            return scope_err();
        }
        return None;
    }
    if !has_valid_top_email {
        return scope_err();
    }
    None
}

fn dispatch_local_state_live<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    if host.window() == Window::Reader {
        if let Some(err) = check_reader_batch_or_single_scope(host, payload) {
            return Some(err);
        }
    }
    if !host.core.live_sqlite {
        return Some(host.core.wrap_result(Err(super::error_envelope(
            "local_archive",
            "Local archive writes require live mode.",
        ))));
    }
    let res = host.core.with_effects(|effects| match channel {
        "mail:markRead" | "mail:markReadBatch" => local_archive_read::handle_local_mark_read(
            effects,
            &host.core.directory,
            channel,
            payload,
        ),
        _ => local_archive_read::handle_local_toggle_star(
            effects,
            &host.core.directory,
            channel,
            payload,
        ),
    });
    match res {
        Ok((val, touched_folders)) => {
            if let Ok(account) = host.core.with_effects(|effects| {
                local_archive_read::handle_local_folders(effects, &host.core.directory, &json!({}))
            }) {
                host.emit_event("mail:localFoldersUpdated", json!({ "account": account }));
            }
            for folder_id in touched_folders {
                host.emit_event(
                    "mail:emailsUpdated",
                    json!({ "accountId": LOCAL_ACCOUNT_ID, "folderId": folder_id }),
                );
            }
            host.core.with_state(|state| state.live_reads += 1);
            Some(host.core.wrap_result(Ok(val)))
        }
        Err(err) => {
            host.core.with_state(|state| state.live_reads += 1);
            Some(host.core.wrap_result(Err(err)))
        }
    }
}

fn check_reader_attachment_scope(host: &dyn SpokeHost, payload: &Value) -> Option<Value> {
    let Some(seed) = host.reader_seed() else {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "not-found",
            "Reader is closed.",
        ))));
    };
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
    let req_acc = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let req_msg = payload
        .get("emailId")
        .or_else(|| payload.get("messageId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if seed_acc.is_empty() || seed_msg.is_empty() || req_acc != seed_acc || req_msg != seed_msg {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "That attachment does not belong to this reader.",
        ))));
    }
    None
}

fn dispatch_local_attachment_spoke<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    if !matches!(
        host.window(),
        Window::Main | Window::Reader | Window::Compose
    ) {
        return None;
    }
    if host.window() == Window::Reader {
        if let Some(err) = check_reader_attachment_scope(host, payload) {
            return Some(err);
        }
    }
    if !matches!(
        channel,
        "mail:fetchAttachmentBytes"
            | "mail:downloadAttachment"
            | "mail:downloadAttachmentsZip"
            | "mail:openAttachmentExternally"
            | "mail:previewAttachedMessage"
    ) {
        return None;
    }
    let conn_opt = match host.core.with_effects(|effects| {
        local_archive_read::open_local_archive_readonly(effects, &host.core.directory)
    }) {
        Ok(c) => c,
        Err(e) => return Some(host.core.wrap_result(Err(e))),
    };
    let res = local_archive_read::dispatch_local_attachment_with_host(
        host,
        conn_opt.as_ref(),
        channel,
        payload,
    );
    host.core.with_state(|state| state.live_reads += 1);
    Some(host.core.wrap_result(res))
}

fn prefetch_remote_attachments_if_needed<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    channel: &str,
    payload: &Value,
) {
    if payload.get("cancelled").and_then(Value::as_bool) == Some(true)
        || payload.get("canceled").and_then(Value::as_bool) == Some(true)
    {
        return;
    }
    let should_prefetch = matches!(
        channel,
        "mail:fetchAttachmentBytes"
            | "mail:downloadAttachment"
            | "mail:downloadAttachmentsZip"
            | "mail:openAttachmentExternally"
            | "mail:previewAttachedMessage"
            | "mail:prepareForward"
    ) || (channel == "mail:prepareDraft"
        && payload.get("inboxAttachmentReview").is_none()
        && payload.get("strictLocal").is_none())
        || (channel == "mail:attachmentSaveList"
            && payload.get("action").and_then(Value::as_str) == Some("add"));
    if !should_prefetch
        || !host.core.live_sqlite
        || !is_online()
        || payload_targets_local_archive(host.window(), host.reader_seed(), payload)
    {
        return;
    }
    let email_id = payload
        .get("emailId")
        .or_else(|| payload.get("messageId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_acct_id = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let looked_up_acct = if raw_acct_id.is_empty()
        && !email_id.is_empty()
        && !email_id.starts_with("local-message:")
        && matches!(channel, "mail:prepareForward" | "mail:prepareDraft")
    {
        host.core
            .with_slow_mail_db(|cached| {
                if !db::has_table(&cached.conn, "messages") {
                    return Ok(None);
                }
                Ok(cached
                    .conn
                    .query_row(
                        "SELECT account_id FROM messages WHERE id COLLATE BINARY = ?1 LIMIT 1",
                        [email_id],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .unwrap_or(None))
            })
            .ok()
            .flatten()
    } else {
        None
    };
    let acct_id = if !raw_acct_id.is_empty() {
        raw_acct_id
    } else {
        looked_up_acct.as_deref().unwrap_or("")
    };
    if acct_id.is_empty() || acct_id == LOCAL_ACCOUNT_ID || email_id.is_empty() {
        return;
    }
    if host.window() == Window::Reader {
        let Some(seed) = host.reader_seed() else {
            return;
        };
        if seed.get("accountId").and_then(Value::as_str) != Some(acct_id)
            || seed.get("messageId").and_then(Value::as_str) != Some(email_id)
        {
            return;
        }
    }
    let att_ids: Option<Vec<String>> = payload
        .get("attachmentIds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .or_else(|| {
            payload
                .get("attachmentId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| vec![s.to_owned()])
        });
    let _fg_guard = host.core.enter_foreground_mail_activity();
    host.core.release_cached_db_for_in_place_write();
    let cancel_flag = host.cancellation.clone();
    let _ = ensure_attachment_bytes_cached_cancellable(
        host,
        acct_id,
        email_id,
        att_ids.as_deref(),
        cancel_flag.as_ref(),
    );
}

fn dispatch_unsubscribe_live<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
) -> Option<Value> {
    let overrides = TestLoopbackEndpoints::from_env();
    let dkim_verify_endpoint = overrides
        .dkim_verify_port
        .map(|port| format!("http://127.0.0.1:{port}/verify"));
    let allow_loopback_url = dkim_verify_endpoint.is_some();
    let now_epoch_secs = overrides
        .now_ms
        .map(|ms| u64::try_from((ms / 1000).max(0)).unwrap_or(0));

    let mut host = CoreSpokeHost::new(core, window_key);
    let mut load_fallback = |account_id: &str,
                             email_id: &str|
     -> Result<SourceRecord, UnsubscribeError> {
        let unavailable =
            || UnsubscribeError::Unavailable("This message has no supported unsubscribe option.");
        let row = core
            .with_slow_mail_db(|cached| {
                if !db::has_table(&cached.conn, "messages")
                    || !db::has_table(&cached.conn, "accounts")
                    || !db::has_column(&cached.conn, "messages", "list_unsubscribe_json")
                {
                    return Ok(None);
                }
                let draft_expr = if db::has_column(&cached.conn, "messages", "is_draft") {
                    "COALESCE(m.is_draft, 0)"
                } else {
                    "0"
                };
                let sql = format!(
                    "SELECT m.account_id, m.id, a.email, m.from_addr, m.list_unsubscribe_json, {draft_expr}
                     FROM main.messages m
                     JOIN main.accounts a ON a.id COLLATE BINARY = m.account_id
                     WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2
                     LIMIT 1"
                );
                let found = cached
                    .conn
                    .prepare_cached(&sql)
                    .map_err(|_| Value::Null)?
                    .query_row(params![account_id, email_id], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    })
                    .optional()
                    .map_err(|_| Value::Null)?;
                Ok(found)
            })
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;

        let (acct_id, msg_id, acct_email, from_addr, unsub_raw, is_draft) = row;
        if is_draft != 0 {
            return Err(unavailable());
        }
        let unsub_str = unsub_raw.as_deref().ok_or_else(unavailable)?;
        let parsed: Value = serde_json::from_str(unsub_str).map_err(|_| unavailable())?;
        let urls: Vec<String> = parsed
            .get("urls")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if urls.is_empty() {
            return Err(unavailable());
        }
        let one_click = parsed.get("oneClick").and_then(Value::as_bool) == Some(true);
        Ok(SourceRecord {
            account_id: acct_id,
            email_id: msg_id,
            account_email: acct_email.clone(),
            sender: from_addr,
            identity: acct_email,
            raw_message: None,
            raw_path: None,
            dkim_verify_endpoint: dkim_verify_endpoint.clone(),
            now_epoch_secs,
            metadata: Some(StoredMetadata {
                version: 1,
                urls,
                one_click,
            }),
        })
    };

    let mut fetch_raw_fallback = |record: &SourceRecord| -> Option<Vec<u8>> {
        if record.dkim_verify_endpoint.is_none() || !core.live_sqlite || !is_online() {
            return None;
        }
        core.release_cached_db_for_write();
        let mut raw_host = CoreSpokeHost::new(core, window_key);
        fetch_raw_message_for_unsubscribe(&mut raw_host, &record.account_id, &record.email_id).ok()
    };

    let res = morrow_mail_protocol_parse::ipc::dispatch_with_live(
        &mut host,
        "mail:unsubscribe",
        payload,
        allow_loopback_url,
        &mut load_fallback,
        &mut fetch_raw_fallback,
    );
    if res.is_some() {
        core.with_state(|state| state.live_reads += 1);
    }
    res
}

fn maybe_sync_saved_draft_remote<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    payload: &Value,
    reply: &mut Value,
) {
    if reply["value"]["success"] != true || !host.core.live_sqlite || !is_online() {
        return;
    }
    let Some(account_id) = payload
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != LOCAL_ACCOUNT_ID)
    else {
        return;
    };
    let Some(email_id) = reply["value"]["data"]["emailId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return;
    };
    host.core.release_cached_db_for_in_place_write();
    if sync_saved_draft_remote(host, account_id, &email_id).is_ok() {
        if let Some(data_obj) = reply
            .get_mut("value")
            .and_then(|v| v.get_mut("data"))
            .and_then(Value::as_object_mut)
        {
            data_obj.insert("remoteSaved".to_owned(), json!(true));
        }
    }
}

fn check_reader_account_scope(host: &dyn SpokeHost, payload: &Value) -> Option<Value> {
    let Some(seed) = host.reader_seed() else {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Reader window is not bound.",
        ))));
    };
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let req_acc = payload
        .get("accountId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if seed_acc.is_empty() || req_acc != seed_acc {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Action does not belong to this reader.",
        ))));
    }
    None
}

fn check_reader_email_scope(host: &dyn SpokeHost, payload: &Value) -> Option<Value> {
    let Some(seed) = host.reader_seed() else {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Reader window is not bound.",
        ))));
    };
    let seed_acc = seed.get("accountId").and_then(Value::as_str).unwrap_or("");
    let seed_msg = seed.get("messageId").and_then(Value::as_str).unwrap_or("");
    let req_msg = payload.get("emailId").and_then(Value::as_str).unwrap_or("");
    if seed_acc.is_empty() || seed_msg.is_empty() || req_msg != seed_msg {
        return Some(domain::wrap_live_result(Err(domain::error_envelope(
            "invalid",
            "Action does not belong to this reader.",
        ))));
    }
    if let Some(req_acc) = payload.get("accountId").and_then(Value::as_str) {
        if req_acc != seed_acc {
            return Some(domain::wrap_live_result(Err(domain::error_envelope(
                "invalid",
                "Action does not belong to this reader.",
            ))));
        }
    }
    None
}

fn dispatch_mailbox_transfer_live<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    window: Window,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    if window == Window::Reader {
        let scope_err = if channel == "mail:listProviderFolders" {
            check_reader_account_scope(host, payload)
        } else {
            check_reader_email_scope(host, payload)
        };
        if let Some(err) = scope_err {
            return Some(err);
        }
    }
    match morrow_mail_engine::transport::prepare_organize_secret(host, payload) {
        Err(err_reply) => {
            host.core.with_state(|state| state.live_reads += 1);
            Some(err_reply)
        }
        Ok(Some(verified_secret_json)) => {
            let profile_dir = host.core.directory.clone();
            let mut emitted = Vec::<(String, Value)>::new();
            let result = morrow_mailbox_transfer::ops::with_host_context(host, || {
                let read_secret = |key: &str| -> Result<Option<String>, String> {
                    if key.ends_with(":organize") || key.ends_with(":bundle") {
                        Ok(Some(verified_secret_json.clone()))
                    } else {
                        host.read_secret(key)
                    }
                };
                let mut emit = |ev_ch: &str, ev_pl: Value| {
                    emitted.push((ev_ch.to_string(), ev_pl));
                };
                match channel {
                    "mail:listProviderFolders" => Some(
                        morrow_mailbox_transfer::ops::handle_list_provider_folders(
                            &profile_dir,
                            payload,
                            &read_secret,
                        ),
                    ),
                    "mail:createProviderFolder" => Some(
                        morrow_mailbox_transfer::ops::handle_create_provider_folder(
                            &profile_dir,
                            payload,
                            &read_secret,
                            &mut emit,
                        ),
                    ),
                    "mail:renameProviderFolder" => Some(
                        morrow_mailbox_transfer::ops::handle_rename_provider_folder(
                            &profile_dir,
                            payload,
                            &read_secret,
                            &mut emit,
                        ),
                    ),
                    "mail:moveProviderFolder" => Some(
                        morrow_mailbox_transfer::ops::handle_move_provider_folder(
                            &profile_dir,
                            payload,
                            &read_secret,
                            &mut emit,
                        ),
                    ),
                    "mail:modifyMessageLabels" => Some(
                        morrow_mailbox_transfer::ops::handle_modify_message_labels(
                            &profile_dir,
                            payload,
                            &read_secret,
                            &mut emit,
                        ),
                    ),
                    "mail:moveProviderMessage" => Some(
                        morrow_mailbox_transfer::ops::handle_move_provider_message(
                            &profile_dir,
                            payload,
                            &read_secret,
                            &mut emit,
                        ),
                    ),
                    _ => None,
                }
            });
            let Some(result) = result else {
                return morrow_mailbox_transfer::ipc::dispatch(host, channel, payload);
            };
            for (ev_ch, ev_pl) in emitted {
                host.emit_event(&ev_ch, ev_pl);
            }
            host.core.with_state(|state| state.live_reads += 1);
            Some(domain::wrap_live_result(result.map_err(
                |morrow_mailbox_transfer::ops::OpError { code, message }| {
                    domain::error_envelope(code, &message)
                },
            )))
        }
        Ok(None) => {
            let res = morrow_mailbox_transfer::ipc::dispatch(host, channel, payload);
            if res.is_some() {
                host.core.with_state(|state| state.live_reads += 1);
            }
            res
        }
    }
}

fn to_remote_mail_action(
    act: &morrow_mailbox_state::actions::PendingMailAction,
) -> morrow_mail_engine::transport::RemoteMailAction {
    morrow_mail_engine::transport::RemoteMailAction {
        action_id: act.action_id.clone(),
        account_id: act.account_id.clone(),
        mail_transport: act.mail_transport.clone(),
        kind: act.kind.clone(),
        unread: act.unread,
        starred: act.starred,
        permanent: act.permanent,
        well: act.well.clone(),
        dest_well: act.dest_well.clone(),
        src_folder: act.src_folder.clone(),
        dest_folder: act.dest_folder.clone(),
        uid: act.uid,
        uid_validity: act.uid_validity,
        gmail_id: act.gmail_id.clone(),
        src_label_id: act.src_label_id.clone(),
        dest_label_id: act.dest_label_id.clone(),
        src_well: act.src_well.clone(),
    }
}

struct SettlePendingActionsResult {
    retry_deferred_ids: Vec<String>,
    all_deferred_ids: Vec<String>,
    settled_outcomes: Vec<Value>,
    settled_op_ids: Vec<Value>,
}

fn settle_pending_action_ids<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    action_ids: &[String],
) -> SettlePendingActionsResult {
    use morrow_mail_engine::actions::{after_publish, before_publish, Receipt};
    use morrow_mail_engine::transport::{publish_remote_mail_actions, RemoteActionOutcome};
    use morrow_mailbox_state::actions::{
        claim_pending_action_with_engine, inspect_post_publish_state_with_engine,
        release_claimed_action_with_engine, settle_claimed_action_with_engine, ClaimActionOutcome,
        MailActionSettlementKind, PendingMailAction,
    };

    let profile_dir = host.core.directory.clone();
    let mut retry_deferred_ids = Vec::new();
    let mut all_deferred_ids = Vec::new();
    let mut settled_outcomes = Vec::new();
    let mut settled_op_ids = Vec::new();

    if before_publish(false, false, false).is_some() {
        return SettlePendingActionsResult {
            retry_deferred_ids: action_ids.to_vec(),
            all_deferred_ids: action_ids.to_vec(),
            settled_outcomes,
            settled_op_ids,
        };
    }

    let mut claimed_by_account: Vec<(String, Vec<PendingMailAction>)> = Vec::new();
    for action_id in action_ids {
        let mut emitted = Vec::<(String, Value)>::new();
        let engine = host.core.mail_db_engine();
        if host.core.live_sqlite && engine.is_none() {
            retry_deferred_ids.push(action_id.clone());
            all_deferred_ids.push(action_id.clone());
            continue;
        }
        let claim_res = claim_pending_action_with_engine(
            &profile_dir,
            engine.as_deref(),
            action_id,
            &mut |ev_ch, ev_pl| {
                emitted.push((ev_ch.to_owned(), ev_pl));
            },
        );
        for (ev_ch, ev_pl) in emitted {
            host.emit_event(&ev_ch, ev_pl);
        }
        match claim_res {
            Ok(ClaimActionOutcome::Claimed(act)) => {
                if let Some((_, list)) = claimed_by_account
                    .iter_mut()
                    .find(|(acc, _)| acc == &act.account_id)
                {
                    list.push(*act);
                } else {
                    claimed_by_account.push((act.account_id.clone(), vec![*act]));
                }
            }
            Ok(ClaimActionOutcome::Superseded(outcome_val)) => {
                settled_outcomes.push(outcome_val);
            }
            Ok(ClaimActionOutcome::NotFound | ClaimActionOutcome::NotAccepted) => {}
            Err(_) => {
                retry_deferred_ids.push(action_id.clone());
                all_deferred_ids.push(action_id.clone());
            }
        }
    }

    for (account_id, acts) in claimed_by_account {
        let remote_reqs: Vec<_> = acts.iter().map(to_remote_mail_action).collect();
        let mut published_by_id: HashMap<String, RemoteActionOutcome> =
            publish_remote_mail_actions(host, &account_id, &remote_reqs)
                .into_iter()
                .collect();
        let engine = host.core.mail_db_engine();
        if host.core.live_sqlite && engine.is_none() {
            for act in acts {
                retry_deferred_ids.push(act.action_id.clone());
                all_deferred_ids.push(act.action_id);
            }
            continue;
        }
        for act in acts {
            let Some(out) = published_by_id.remove(&act.action_id) else {
                let _ = release_claimed_action_with_engine(
                    &profile_dir,
                    engine.as_deref(),
                    &act.action_id,
                );
                retry_deferred_ids.push(act.action_id.clone());
                all_deferred_ids.push(act.action_id);
                continue;
            };
            match out {
                RemoteActionOutcome::Deferred { code, .. } => {
                    let _ = release_claimed_action_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                    );
                    if code == "needs_auth" {
                        host.core.with_state(|state| {
                            let bg = state.bg_accounts.entry(act.account_id.clone()).or_default();
                            bg.needs_auth = true;
                        });
                    } else {
                        retry_deferred_ids.push(act.action_id.clone());
                    }
                    all_deferred_ids.push(act.action_id);
                }
                RemoteActionOutcome::Completed {
                    new_uid,
                    new_uid_validity,
                    gmail_labels,
                } => {
                    let (exists, newer) = inspect_post_publish_state_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                        &act.message_id,
                        act.generation,
                        &act.kind,
                    )
                    .unwrap_or((true, false));
                    let settlement = match after_publish(exists, newer, true, false) {
                        None => continue,
                        Some(Receipt::Superseded) => MailActionSettlementKind::Superseded,
                        Some(_) => MailActionSettlementKind::Completed {
                            new_uid,
                            new_uid_validity,
                            gmail_labels,
                        },
                    };
                    let mut emitted = Vec::<(String, Value)>::new();
                    let settled = settle_claimed_action_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                        settlement,
                        &mut |ev_ch, ev_pl| emitted.push((ev_ch.to_owned(), ev_pl)),
                    );
                    for (ev_ch, ev_pl) in emitted {
                        host.emit_event(&ev_ch, ev_pl);
                    }
                    if let Ok(Some(outcome_val)) = settled {
                        if outcome_val["status"] == "completed" {
                            if let Some(op_id) = outcome_val.get("opId").and_then(Value::as_str) {
                                settled_op_ids.push(json!(op_id));
                            }
                        }
                        settled_outcomes.push(outcome_val);
                    }
                }
                RemoteActionOutcome::Failed { message, .. } => {
                    let (exists, newer) = inspect_post_publish_state_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                        &act.message_id,
                        act.generation,
                        &act.kind,
                    )
                    .unwrap_or((true, false));
                    let settlement = match after_publish(exists, newer, false, true) {
                        None => continue,
                        Some(Receipt::Superseded) => MailActionSettlementKind::Superseded,
                        Some(_) => MailActionSettlementKind::Failed { error: message },
                    };
                    let mut emitted = Vec::<(String, Value)>::new();
                    let settled = settle_claimed_action_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                        settlement,
                        &mut |ev_ch, ev_pl| emitted.push((ev_ch.to_owned(), ev_pl)),
                    );
                    for (ev_ch, ev_pl) in emitted {
                        host.emit_event(&ev_ch, ev_pl);
                    }
                    if let Ok(Some(outcome_val)) = settled {
                        settled_outcomes.push(outcome_val);
                    }
                }
                RemoteActionOutcome::Unknown { message } => {
                    let (exists, newer) = inspect_post_publish_state_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                        &act.message_id,
                        act.generation,
                        &act.kind,
                    )
                    .unwrap_or((true, false));
                    let settlement = match after_publish(exists, newer, true, true) {
                        None => continue,
                        Some(Receipt::Superseded) => MailActionSettlementKind::Superseded,
                        Some(_) => MailActionSettlementKind::Unknown { error: message },
                    };
                    let mut emitted = Vec::<(String, Value)>::new();
                    let settled = settle_claimed_action_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &act.action_id,
                        settlement,
                        &mut |ev_ch, ev_pl| emitted.push((ev_ch.to_owned(), ev_pl)),
                    );
                    for (ev_ch, ev_pl) in emitted {
                        host.emit_event(&ev_ch, ev_pl);
                    }
                    if let Ok(Some(outcome_val)) = settled {
                        settled_outcomes.push(outcome_val);
                    }
                }
            }
        }
    }

    SettlePendingActionsResult {
        retry_deferred_ids,
        all_deferred_ids,
        settled_outcomes,
        settled_op_ids,
    }
}

const ACTION_RETRY_MAX_MS: u64 = 60_000;

pub(crate) fn list_pending_action_accounts_with_conn(
    conn: &rusqlite::Connection,
) -> Result<Vec<String>, ()> {
    let has_actions_table: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_list('mail_actions') WHERE schema = 'main' AND type = 'table')",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ())?;
    if !has_actions_table {
        return Ok(Vec::new());
    }
    let has_accounts_auth_error: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('accounts', 'main') WHERE name = 'auth_error' COLLATE NOCASE)",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ())?;
    let sql = if has_accounts_auth_error {
        "SELECT m.account_id
         FROM main.mail_actions m
         LEFT JOIN main.accounts a ON a.id = m.account_id
         WHERE m.phase = 'accepted' AND m.phase <> 'closed'
           AND (a.id IS NULL OR COALESCE(a.auth_error, '') = '')
         GROUP BY m.account_id
         ORDER BY MIN(m.created_at) ASC, MIN(m.generation) ASC"
    } else {
        "SELECT account_id
         FROM main.mail_actions
         WHERE phase = 'accepted' AND phase <> 'closed'
         GROUP BY account_id
         ORDER BY MIN(created_at) ASC, MIN(generation) ASC"
    };
    let mut stmt = conn.prepare(sql).map_err(|_| ())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|_| ())?;
    rows.collect::<Result<Vec<String>, _>>().map_err(|_| ())
}

pub(crate) fn list_pending_action_accounts<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> Result<Vec<String>, ()> {
    match core.with_effects(|effects| {
        effects.open_regular_profile_file(&core.directory, super::MAIL_DB)
    }) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    }
    core.with_slow_optional_mail_db(|cached_opt| {
        let Some(cached) = cached_opt else {
            return Err(());
        };
        list_pending_action_accounts_with_conn(&cached.conn)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActionSettlementPassResult {
    pub(crate) any_deferred: bool,
    pub(crate) any_settled: bool,
    pub(crate) next_grace_due_ms: Option<i64>,
}

#[cfg(test)]
pub(crate) fn settle_pending_actions_pass<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> (bool, bool) {
    let res = settle_pending_actions_pass_with_grace(core, false);
    (res.any_deferred, res.any_settled)
}

pub(crate) fn settle_pending_actions_pass_with_grace<E: PlatformEffects>(
    core: &LiveCore<E>,
    ignore_grace: bool,
) -> ActionSettlementPassResult {
    let empty = ActionSettlementPassResult {
        any_deferred: false,
        any_settled: false,
        next_grace_due_ms: None,
    };
    if !morrow_mail_engine::transport::is_online() {
        return empty;
    }
    if core.admit_unless_quiescent().is_err() {
        return empty;
    }
    let Ok(pending_accounts) = list_pending_action_accounts(core) else {
        return ActionSettlementPassResult {
            any_deferred: true,
            any_settled: false,
            next_grace_due_ms: None,
        };
    };
    if pending_accounts.is_empty() {
        return empty;
    }
    let mut any_deferred = false;
    let mut any_settled = false;
    let mut next_grace_due_ms: Option<i64> = None;
    for account_id in pending_accounts {
        let stopped = core
            .action_wake
            .state
            .lock()
            .map(|g| g.stop)
            .unwrap_or(true);
        if stopped
            || !morrow_mail_engine::transport::is_online()
            || core.admit_unless_quiescent().is_err()
        {
            break;
        }
        let needs_auth = core.with_state(|state| {
            state
                .bg_accounts
                .get(&account_id)
                .is_some_and(|bg| bg.needs_auth)
        });
        if needs_auth {
            continue;
        }
        let _acct_gate = core.action_publish.lock_account(&account_id);
        let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
        let profile_dir = core.directory.clone();
        let engine = core.mail_db_engine();
        if core.live_sqlite && engine.is_none() {
            any_deferred = true;
            continue;
        }
        let now_ms = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
        let Ok(pending_ids) =
            morrow_mailbox_state::actions::list_due_pending_action_ids_for_account_with_engine(
                &profile_dir,
                engine.as_deref(),
                &account_id,
                now_ms,
                ignore_grace,
            )
        else {
            any_deferred = true;
            continue;
        };
        if pending_ids.is_empty() {
            if !ignore_grace {
                if let Ok(Some(due_ms)) =
                    morrow_mailbox_state::actions::next_pending_action_due_ms_with_engine(
                        &profile_dir,
                        engine.as_deref(),
                        &account_id,
                    )
                {
                    next_grace_due_ms = Some(match next_grace_due_ms {
                        Some(prev) => prev.min(due_ms),
                        None => due_ms,
                    });
                }
            }
            continue;
        }
        if !ignore_grace && core.foreground_mail_activity.load(Ordering::SeqCst) > 0 {
            any_deferred = true;
            continue;
        }
        let Ok(_qos_permit) = core.app_runtime.try_acquire_lane(QoSLane::BackgroundSync) else {
            any_deferred = true;
            continue;
        };
        core.release_cached_db_for_in_place_write();
        let mut host = CoreSpokeHost::new(core, WindowKey::Main);
        let outcome = settle_pending_action_ids(&mut host, &pending_ids);
        core.release_cached_db_for_in_place_write();
        drop(_qos_permit);
        if !outcome.settled_outcomes.is_empty() {
            let restored_ids: Vec<String> = outcome
                .settled_outcomes
                .iter()
                .filter(|o| {
                    o["kind"].as_str() == Some("remove")
                        && matches!(o["status"].as_str(), Some("failed" | "unknown"))
                })
                .filter_map(|o| o["id"].as_str().map(str::to_owned))
                .collect();
            if !restored_ids.is_empty() {
                fts_sync::index_restored_messages(core, &restored_ids);
            }
            let mut flag_ids: Vec<String> = Vec::new();
            let mut upserted_ids: Vec<String> = Vec::new();
            for item in &outcome.settled_outcomes {
                let Some(id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    continue;
                };
                match item["kind"].as_str() {
                    Some("read" | "star") => {
                        if !flag_ids.iter().any(|s| s == id) {
                            flag_ids.push(id.to_owned());
                        }
                    }
                    _ => {
                        if !upserted_ids.iter().any(|s| s == id) {
                            upserted_ids.push(id.to_owned());
                        }
                    }
                }
            }
            if !flag_ids.is_empty() {
                core.emit_post_commit_domain_mutation(DomainMutation::FlagsChanged {
                    account_id: account_id.clone(),
                    message_ids: flag_ids,
                });
            }
            if !upserted_ids.is_empty() {
                core.emit_post_commit_domain_mutation(DomainMutation::MessagesUpserted {
                    account_id: account_id.clone(),
                    folder: None,
                    message_ids: upserted_ids,
                });
            }
            any_settled = true;
            core.with_session(|session| {
                let _ = session.broadcast(
                    "mail:emailsUpdated",
                    json!({ "accountId": account_id }),
                );
            });
            core.notify_event_wake();
        }
        if !outcome.retry_deferred_ids.is_empty() {
            any_deferred = true;
        }
        if !ignore_grace {
            if let Ok(Some(due_ms)) =
                morrow_mailbox_state::actions::next_pending_action_due_ms_with_engine(
                    &profile_dir,
                    engine.as_deref(),
                    &account_id,
                )
            {
                let include_due = if outcome.retry_deferred_ids.is_empty() {
                    true
                } else {
                    let after_ms = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
                    due_ms > after_ms
                };
                if include_due {
                    next_grace_due_ms = Some(match next_grace_due_ms {
                        Some(prev) => prev.min(due_ms),
                        None => due_ms,
                    });
                }
            }
        }
    }
    ActionSettlementPassResult {
        any_deferred,
        any_settled,
        next_grace_due_ms,
    }
}

pub(crate) fn background_action_settlement_loop<E: PlatformEffects>(core: LiveCore<E>) {
    let mut backoff_failures: u32 = 0;
    loop {
        let woken = {
            let mut guard = match core.action_wake.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.stop {
                break;
            }
            std::mem::replace(&mut guard.dirty, false)
        };
        if woken {
            backoff_failures = 0;
        }

        let pass = if let Some(_bg_tick) = core.enter_bg_db_tick() {
            settle_pending_actions_pass_with_grace(&core, false)
        } else {
            ActionSettlementPassResult {
                any_deferred: false,
                any_settled: false,
                next_grace_due_ms: None,
            }
        };
        let any_deferred = pass.any_deferred;
        let any_settled = pass.any_settled;
        if any_settled && !any_deferred {
            backoff_failures = 0;
        }

        let mut guard = match core.action_wake.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            break;
        }
        if guard.dirty && !core.is_bg_db_detached() {
            continue;
        }
        let gate_closed = core.admit_unless_quiescent().is_err() || core.is_bg_db_detached();
        if gate_closed || !morrow_mail_engine::transport::is_online() {
            backoff_failures = 0;
            guard = match core.action_wake.cv.wait(guard) {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let _ = guard.stop;
        } else if !any_deferred {
            backoff_failures = 0;
            if let Some(due_ms) = pass.next_grace_due_ms {
                let now_ms = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
                let wait_ms = due_ms
                    .saturating_sub(now_ms)
                    .clamp(1, morrow_mailbox_state::actions::LOCAL_UNDO_GRACE_MS)
                    as u64;
                let (next_guard, _) = match core
                    .action_wake
                    .cv
                    .wait_timeout(guard, Duration::from_millis(wait_ms))
                {
                    Ok(res) => res,
                    Err(p) => p.into_inner(),
                };
                let _ = next_guard.stop;
            } else {
                guard = match core.action_wake.cv.wait(guard) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let _ = guard.stop;
            }
        } else {
            if any_settled {
                backoff_failures = 1;
            } else {
                backoff_failures = backoff_failures.saturating_add(1).min(8);
            }
            let mut wait_ms = morrow_mail_engine::idle::transient_backoff_ms(backoff_failures)
                .min(ACTION_RETRY_MAX_MS);
            if let Some(due_ms) = pass.next_grace_due_ms {
                let now_ms = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
                let grace_wait_ms = due_ms.saturating_sub(now_ms).max(1) as u64;
                wait_ms = wait_ms.min(grace_wait_ms);
            }
            let (next_guard, _) = match core
                .action_wake
                .cv
                .wait_timeout(guard, Duration::from_millis(wait_ms))
            {
                Ok(res) => res,
                Err(p) => p.into_inner(),
            };
            let _ = next_guard.stop;
        }
    }
}

fn flush_pending_mail_actions_for_account<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    account_id: &str,
) {
    let _acct_gate = host.core.action_publish.lock_account(account_id);
    let profile_dir = host.core.directory.clone();
    let engine = host.core.mail_db_engine();
    if host.core.live_sqlite && engine.is_none() {
        return;
    }
    let now_ms = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
    let Ok(pending_ids) =
        morrow_mailbox_state::actions::list_due_pending_action_ids_for_account_with_engine(
            &profile_dir,
            engine.as_deref(),
            account_id,
            now_ms,
            true,
        )
    else {
        return;
    };
    if pending_ids.is_empty() {
        return;
    }
    let _ = settle_pending_action_ids(host, &pending_ids);
}

fn dispatch_mailbox_state_live<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    channel: &str,
    payload: &Value,
) -> Option<Value> {
    let _fg_guard = host.core.enter_foreground_mail_activity();
    let mut reply = morrow_mailbox_state::ipc::dispatch(host, channel, payload)?;
    host.core.with_state(|state| state.live_reads += 1);
    if reply["value"]["success"] != true {
        return Some(reply);
    }
    let pending = reply["value"]["data"]["pending"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if pending.is_empty() || host.core.live_sqlite {
        return Some(reply);
    }

    let action_ids: Vec<String> = pending
        .iter()
        .filter_map(|item| {
            item.get("actionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
        .collect();
    if action_ids.is_empty() {
        return Some(reply);
    }

    let outcome = settle_pending_action_ids(host, &action_ids);
    let deferred_set: std::collections::HashSet<&str> = outcome
        .all_deferred_ids
        .iter()
        .map(String::as_str)
        .collect();
    let remaining_pending: Vec<Value> = pending
        .into_iter()
        .filter(|item| {
            item.get("actionId")
                .and_then(Value::as_str)
                .is_some_and(|id| deferred_set.contains(id))
        })
        .collect();

    let mut outcomes = reply["value"]["data"]["outcomes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    outcomes.extend(outcome.settled_outcomes);
    let mut op_ids: Vec<Value> = reply["value"]["data"]["opIds"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    op_ids.extend(outcome.settled_op_ids);

    if let Some(data_obj) = reply["value"]["data"].as_object_mut() {
        data_obj.insert("pending".to_owned(), Value::Array(remaining_pending));
        data_obj.insert("outcomes".to_owned(), Value::Array(outcomes));
        data_obj.insert("opIds".to_owned(), Value::Array(op_ids));
    }
    Some(reply)
}

fn handle_reader_open_for_reader<E: PlatformEffects>(
    core: &LiveCore<E>,
    seed: &Value,
    payload: &Value,
) -> Value {
    if let Err(err) = core.admit_unless_quiescent() {
        return json!({ "error": err.to_string() });
    }
    let Some(seed_acc) = seed
        .get("accountId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "error": "Reader is closed" });
    };
    let Some(seed_msg) = seed
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "error": "Reader is closed" });
    };
    let Some(req_acc) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
        return json!({ "error": "Unknown message" });
    };
    let Some(req_msg) = payload["messageId"].as_str().filter(|s| !s.is_empty()) else {
        return json!({ "error": "Unknown message" });
    };
    if req_acc != seed_acc {
        return json!({ "error": "Unknown message" });
    }
    if req_msg != seed_msg {
        if seed_acc == LOCAL_ACCOUNT_ID {
            return json!({ "error": "Unknown message" });
        }
        let same_thread = core.with_mail_db(|cached| {
            if !db::has_column(&cached.conn, "messages", "thread_id") {
                return Ok(false);
            }
            let ok: bool = cached
                .conn
                .prepare_cached(
                    "SELECT EXISTS (
                        SELECT 1
                        FROM main.messages s
                        JOIN main.messages t
                          ON t.account_id COLLATE BINARY = s.account_id
                        WHERE s.account_id COLLATE BINARY = ?1
                          AND s.id COLLATE BINARY = ?2
                          AND t.id COLLATE BINARY = ?3
                          AND COALESCE(s.thread_id, '') != ''
                          AND s.thread_id COLLATE BINARY = t.thread_id
                    )",
                )
                .map_err(|_| Value::Null)?
                .query_row(params![seed_acc, seed_msg, req_msg], |row| row.get(0))
                .unwrap_or(false);
            Ok(ok)
        });
        match same_thread {
            Ok(true) => {}
            Ok(false) => return json!({ "error": "Unknown message" }),
            Err(_) => return json!({ "error": "Mailbox unavailable" }),
        }
    }
    handle_reader_open_with_mode(core, payload, true, Some((seed_acc, seed_msg)))
}

fn handle_reader_open_with_mode<E: PlatformEffects>(
    core: &LiveCore<E>,
    payload: &Value,
    replace_existing: bool,
    expected_reader_seed: Option<(&str, &str)>,
) -> Value {
    if let Err(err) = core.admit_unless_quiescent() {
        return json!({ "error": err.to_string() });
    }
    let (from_link, account_id, message_id) = if let Some(link_value) = payload.get("link") {
        if payload.get("accountId").is_some_and(|v| !v.is_null())
            || payload.get("messageId").is_some_and(|v| !v.is_null())
        {
            return json!({ "error": LOCAL_LINK_UNAVAILABLE });
        }
        let Some(link) = link_value.as_str() else {
            return json!({ "error": LOCAL_LINK_UNAVAILABLE });
        };
        match core.resolve_local_link(link) {
            Ok(target) => (true, target.account_id, target.message_id),
            Err(local_link::LinkError::Storage) => {
                return json!({ "error": local_link::LinkError::Storage.to_string() });
            }
            Err(_) => {
                return json!({ "error": LOCAL_LINK_UNAVAILABLE });
            }
        }
    } else {
        let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
            return json!({ "error": "Unknown message" });
        };
        let Some(message_id) = payload["messageId"].as_str().filter(|s| !s.is_empty()) else {
            return json!({ "error": "Unknown message" });
        };
        (false, account_id.to_owned(), message_id.to_owned())
    };
    let exists = if account_id == LOCAL_ACCOUNT_ID {
        core.with_effects(|effects| {
            local_archive_read::local_message_exists(effects, &core.directory, &message_id)
        })
    } else {
        core.with_mail_db(|cached| {
            let exists: bool = cached
                .conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM main.messages WHERE account_id COLLATE BINARY = ?1 AND id COLLATE BINARY = ?2)",
                )
                .map_err(|_| Value::Null)?
                .query_row(params![account_id, message_id], |row| row.get(0))
                .unwrap_or(false);
            Ok(exists)
        })
    };
    let Ok(exists) = exists else {
        return json!({
            "error": if from_link { LOCAL_LINK_UNAVAILABLE } else { "Mailbox unavailable" }
        });
    };
    if !exists {
        return json!({
            "error": if from_link { LOCAL_LINK_UNAVAILABLE } else { "Unknown message" }
        });
    }
    let keep_unread = payload["keepUnread"].as_bool().unwrap_or(from_link);
    let seed = json!({
        "accountId": account_id,
        "messageId": message_id,
        "keepUnread": keep_unread,
    });
    let mut replaced_existing = false;
    let rejected = core.with_state(|state| {
        if let Some((exp_acc, exp_msg)) = expected_reader_seed {
            let matches_current = state.reader_seed.as_ref().is_some_and(|cur| {
                cur.get("accountId").and_then(Value::as_str) == Some(exp_acc)
                    && cur.get("messageId").and_then(Value::as_str) == Some(exp_msg)
            });
            if !matches_current {
                return Some("Reader is closed");
            }
        }
        if state.reader_seed.is_some() && !replace_existing {
            return Some("Reader is already open");
        }
        if state.reader_seed.is_some() {
            replaced_existing = true;
            state.receipts.cancel();
        }
        state.reader_seed = Some(seed.clone());
        state.live_reads += 1;
        None
    });
    if let Some(err) = rejected {
        return json!({ "error": err });
    }
    if replaced_existing {
        ai_summary_translate::cancel_reader_tasks(core);
        core.invalidate_reader_opens();
    }
    core.with_effects(|effects| effects.on_reader_open(&seed));
    json!({
        "value": { "ok": true },
        "openReader": true,
        "readerTarget": seed,
    })
}

fn reply_setting_or_boot<E: PlatformEffects>(core: &LiveCore<E>, channel: &str) -> Value {
    if channel == "mail:listAccounts" {
        let res = core.with_mail_db(|cached| db::handle_list_accounts_with_db(&cached.conn));
        return core.wrap_result(res);
    }
    reply_setting_get(core, channel)
}

fn reply_setting_get<E: PlatformEffects>(core: &LiveCore<E>, channel: &str) -> Value {
    match domain::setting_get_key(channel) {
        Some(key) => reply_setting_key(core, key),
        None => json!({ "error": "Unsupported channel" }),
    }
}

fn reply_setting_key<E: PlatformEffects>(core: &LiveCore<E>, key: &str) -> Value {
    match core.read_settings_store() {
        Ok(store) => {
            core.with_state(|state| state.live_reads += 1);
            json!({ "value": store[key] })
        }
        Err(err) => json!({ "error": err.to_string() }),
    }
}

fn handle_notification_settings<E: PlatformEffects>(core: &LiveCore<E>) -> Value {
    match core.read_settings_store() {
        Ok(store) => {
            let enabled = store["mailNotificationsEnabled"].as_bool() == Some(true);
            let supported = core.with_effects(|effects| effects.mail_notifications_supported());
            let last_status = core.with_state(|state| {
                state.live_reads += 1;
                state.last_notification_status
            });
            let state_str = if !enabled {
                "disabled"
            } else if last_status == Some(NotificationStatusState::StorageError) {
                "storage-error"
            } else if !supported || last_status == Some(NotificationStatusState::Unsupported) {
                "unsupported"
            } else if last_status == Some(NotificationStatusState::Failed) {
                "failed"
            } else {
                "ready"
            };
            json!({
                "value": {
                    "success": true,
                    "data": {
                        "state": state_str,
                        "enabled": store["mailNotificationsEnabled"],
                        "preview": store["mailNotificationPreview"],
                        "enhanced_notifications_enabled": false,
                    }
                }
            })
        }
        Err(err) => json!({ "value": super::error_envelope("settings", &err.to_string()) }),
    }
}

fn handle_setting_set<E: PlatformEffects>(core: &LiveCore<E>, key: &str, payload: &Value) -> Value {
    let normalized = match core.update_settings_store(|store| {
        let validated = validate_setting_value(key, payload, &store[key])?;
        store[key] = validated;
        let normalized = settings::recover(Some(&store.to_string()));
        Ok::<_, &'static str>((normalized.clone(), normalized))
    }) {
        Ok(normalized) => normalized,
        Err(StoreUpdateError::Io(err)) => return json!({ "error": err.to_string() }),
        Err(StoreUpdateError::Rejected(msg)) => return json!({ "error": msg }),
    };
    let now = now_epoch_ms();
    core.with_state(|state| {
        state.live_reads += 1;
        if matches!(key, "mailNotificationsEnabled" | "mailNotificationPreview") {
            state.notification_gate_since_ms = state.notification_gate_since_ms.max(now);
            if normalized["mailNotificationsEnabled"].as_bool() != Some(true) {
                state.pending_notification_target = None;
                state.notification_targets.clear();
            }
            if state.last_notification_status == Some(NotificationStatusState::Failed) {
                state.last_notification_status = None;
            }
        }
        if key == "syncHorizonDays" {
            for bg in state.bg_accounts.values_mut() {
                bg.body_caught_up = false;
                bg.next_body_fill_at_ms = 0;
            }
        }
    });
    if key == "syncHorizonDays" {
        let body_snap = build_body_progress_snapshot(core);
        core.with_session(|session| {
            let _ = session.broadcast("mail:bodySyncStatus", body_snap);
        });
        core.notify_event_wake();
        core.notify_bg_sync_wake();
    }
    if key == "mailNotificationsEnabled" {
        core.notify_bg_sync_wake();
    }
    json!({ "value": normalized[key] })
}

pub(crate) fn apply_nofollow_flags(opts: &mut OpenOptions) {
    super::updater::apply_nofollow_to_open_options(opts);
}

fn apply_debug_export_nofollow_flags(opts: &mut OpenOptions) {
    apply_nofollow_flags(opts);
}

fn check_debug_export_single_link(meta: &fs::Metadata) -> Result<(), Value> {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(error_envelope(
            "invalid",
            "Refusing to write to a symlink or non-regular file.",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(error_envelope(
                "invalid",
                "Refusing to write to a file with extra hard links.",
            ));
        }
    }
    Ok(())
}

fn path_within_dir(candidate: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        if candidate == root || candidate.starts_with(root) {
            return true;
        }
        let cand_stripped = super::updater::strip_windows_verbatim(candidate.to_path_buf());
        let root_stripped = super::updater::strip_windows_verbatim(root.to_path_buf());
        if cand_stripped == root_stripped || cand_stripped.starts_with(&root_stripped) {
            return true;
        }
        let cand_lower = PathBuf::from(cand_stripped.to_string_lossy().to_lowercase());
        let root_lower = PathBuf::from(root_stripped.to_string_lossy().to_lowercase());
        cand_lower == root_lower || cand_lower.starts_with(&root_lower)
    }
    #[cfg(not(windows))]
    {
        candidate == root || candidate.starts_with(root)
    }
}

fn write_debug_export_atomic(
    profile_dir: &Path,
    target_str: &str,
    content: &str,
) -> Result<PathBuf, Value> {
    if target_str.contains('\0') {
        return Err(error_envelope(
            "invalid",
            "Invalid export destination path.",
        ));
    }
    let target_path = Path::new(target_str);
    fs_nofollow::ensure_clean_absolute_path(target_path)
        .map_err(|err| error_envelope(err.code, err.message))?;
    let parent = target_path.parent().ok_or_else(|| {
        error_envelope(
            "invalid",
            "Choose an export destination with a parent folder.",
        )
    })?;
    let leaf = target_path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .ok_or_else(|| error_envelope("invalid", "Invalid export filename."))?;
    let (real_parent, _) = fs_nofollow::inspect_regular_dir(parent)
        .map_err(|err| error_envelope(err.code, err.message))?;
    let real_parent = super::updater::strip_windows_verbatim(real_parent);
    let canon_profile = super::updater::strip_windows_verbatim(
        fs::canonicalize(profile_dir)
            .map_err(|_| error_envelope("invalid", "Profile directory is unavailable."))?,
    );
    if path_within_dir(&real_parent, &canon_profile) || path_within_dir(parent, profile_dir) {
        return Err(error_envelope(
            "invalid",
            "Debug log export cannot write inside the Morrow Mail profile folder.",
        ));
    }
    let real_target = real_parent.join(leaf);
    match fs::symlink_metadata(&real_target) {
        Ok(_) => {
            fs_nofollow::stat_regular_nofollow(&real_target)
                .map_err(|err| error_envelope(err.code, err.message))?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(error_envelope(
                "invalid",
                "Export destination could not be inspected.",
            ));
        }
    }

    let seq = DEBUG_EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = real_parent.join(format!(
        ".morrow-debug-log.{}.{seq}.tmp",
        std::process::id()
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    apply_debug_export_nofollow_flags(&mut opts);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(&tmp_path)
        .map_err(|_| error_envelope("write-failed", "Could not create debug log export file."))?;
    let write_res = (|| -> Result<(), Value> {
        let meta = file.metadata().map_err(|_| {
            error_envelope("write-failed", "Could not inspect temporary export file.")
        })?;
        check_debug_export_single_link(&meta)?;
        file.write_all(content.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|_| error_envelope("write-failed", "Could not write debug log export."))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| {
                    error_envelope("write-failed", "Could not lock export permissions.")
                })?;
        }
        Ok(())
    })();
    drop(file);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if fs::symlink_metadata(&real_target).is_ok() {
        if let Err(err) = fs_nofollow::stat_regular_nofollow(&real_target) {
            let _ = fs::remove_file(&tmp_path);
            return Err(error_envelope(err.code, err.message));
        }
    }
    if fs::rename(&tmp_path, &real_target).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return Err(error_envelope(
            "write-failed",
            "Could not finalize debug log export file.",
        ));
    }
    Ok(real_target)
}

fn handle_get_debug_log<E: PlatformEffects>(
    core: &LiveCore<E>,
    payload: &Value,
    shell_save_authorized: bool,
) -> Value {
    core.with_state(|state| state.live_reads += 1);
    if payload.get("action").and_then(Value::as_str) == Some("export") {
        let cancelled = payload.get("cancelled").and_then(Value::as_bool) == Some(true)
            || payload.get("canceled").and_then(Value::as_bool) == Some(true);
        let has_renderer_path = payload.get("targetPath").is_some_and(|v| !v.is_null())
            || payload.get("path").is_some_and(|v| !v.is_null());
        if !core.live_sqlite && !cancelled && has_renderer_path {
            return core.wrap_result(Err(error_envelope(
                "sandbox",
                "Debug log export is disabled in read-only mode.",
            )));
        }
        if !shell_save_authorized && has_renderer_path {
            return core.wrap_result(Err(error_envelope(
                "invalid",
                "Debug log export path requires a shell save dialog.",
            )));
        }
        let target_opt = payload
            .get("targetPath")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if cancelled || target_opt.is_none() {
            return core.wrap_result(Ok(json!({ "saved": false, "cancelled": true })));
        }
        if !core.live_sqlite {
            return core.wrap_result(Err(error_envelope(
                "sandbox",
                "Debug log export is disabled in read-only mode.",
            )));
        }
        let Some(raw_content) = payload.get("content").and_then(Value::as_str) else {
            return core.wrap_result(Err(error_envelope(
                "invalid",
                "Debug log content must be text.",
            )));
        };
        if raw_content.len() > MAX_DEBUG_EXPORT_BYTES {
            return core.wrap_result(Err(error_envelope(
                "too-large",
                "Debug log export exceeds the 256 KiB limit.",
            )));
        }
        let redacted = redact_debug_log_text(raw_content);
        if redacted.len() > MAX_DEBUG_EXPORT_BYTES {
            return core.wrap_result(Err(error_envelope(
                "too-large",
                "Debug log export exceeds the 256 KiB limit.",
            )));
        }
        let res =
            write_debug_export_atomic(core.directory(), target_opt.unwrap_or_default(), &redacted)
                .map(|written_path| {
                    json!({
                        "saved": true,
                        "path": written_path.to_string_lossy(),
                    })
                });
        return core.wrap_result(res);
    }

    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(200)
        .clamp(1, 200) as usize;
    let lines = match core.debug_lines.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let filtered: Vec<Value> = lines
        .iter()
        .filter_map(|row| {
            let source_raw = row
                .get("source")
                .or_else(|| row.get("stage"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let text_raw = row
                .get("text")
                .or_else(|| row.get("line"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let text_clean = redact_debug_log_text(text_raw);
            let text = text_clean.trim();
            if text.is_empty() {
                return None;
            }
            let source_clean = redact_debug_log_text(source_raw);
            let source_trimmed = source_clean.trim();
            let source = if source_trimmed.is_empty() {
                "host"
            } else {
                source_trimmed
            };
            Some(json!({
                "at": row.get("at").cloned().unwrap_or(Value::Null),
                "source": source,
                "text": text,
                "stage": source_trimmed,
                "line": text,
            }))
        })
        .collect();
    let start = filtered.len().saturating_sub(limit);
    json!({
        "value": {
            "success": true,
            "data": {
                "lines": &filtered[start..],
            }
        }
    })
}

fn handle_mail_list_copy_as_table<E: PlatformEffects>(
    core: &LiveCore<E>,
    payload: &Value,
) -> Value {
    core.with_state(|state| state.live_reads += 1);
    if core.admit_unless_quiescent().is_err() {
        return json!({ "value": { "ok": false, "message": "Close any active update confirmation and try again." } });
    }
    let dir = core.directory.clone();
    let (result, tsv) = core.with_optional_mail_db(|cached_opt| {
        mail_list_table::copy_mail_list_table(payload, |target| {
            let Some(ref cached) = cached_opt else {
                return String::new();
            };
            let Some(account_id) = target["accountId"].as_str().filter(|s| !s.is_empty()) else {
                return String::new();
            };
            let Some(message_id) = target["messageId"].as_str().filter(|s| !s.is_empty()) else {
                return String::new();
            };
            let body_epoch = target.get("bodyEpoch").and_then(Value::as_i64);
            let Some(proof) =
                db::derive_db_local_link_proof(&cached.conn, account_id, message_id, body_epoch)
            else {
                return String::new();
            };
            local_link::seal(&dir, account_id, message_id, &proof, false).unwrap_or_default()
        })
    });
    if let Some(tsv_text) = tsv {
        match core.with_effects(|effects| effects.write_clipboard(&tsv_text)) {
            Ok(ClipboardOutput::NativePasteboard(text)) => {
                return json!({ "value": result, "clipboardText": text });
            }
            Ok(ClipboardOutput::InMemory) => {}
            Err(_) => {
                return json!({ "value": { "ok": false, "message": "Could not copy the selected messages." } });
            }
        }
    }
    json!({ "value": result })
}

fn handle_private_checklist<E: PlatformEffects>(
    core: &LiveCore<E>,
    seed: Option<&Value>,
    payload: &Value,
) -> Value {
    core.with_state(|state| state.live_reads += 1);
    let unavailable =
        || json!({ "value": { "ok": false, "message": private_checklist::UNAVAILABLE } });
    if core.admit_unless_quiescent().is_err() {
        return unavailable();
    }
    let account_id = payload["accountId"]
        .as_str()
        .or_else(|| seed.and_then(|s| s["accountId"].as_str()))
        .unwrap_or_default();
    let message_id = payload["messageId"]
        .as_str()
        .or_else(|| seed.and_then(|s| s["messageId"].as_str()))
        .unwrap_or_default();
    if account_id.is_empty() || message_id.is_empty() {
        return unavailable();
    }
    if let Some(seed) = seed {
        if seed["accountId"].as_str() != Some(account_id)
            || seed["messageId"].as_str() != Some(message_id)
        {
            return unavailable();
        }
    }
    let Ok(row) = core.with_mail_db(|cached| {
        let mut stmt = cached
            .conn
            .prepare_cached(
                "SELECT account_id, is_draft, draft_pending, body_complete,
                        EXISTS(SELECT 1 FROM main.accounts a WHERE a.id COLLATE BINARY = m.account_id)
                 FROM main.messages m
                 WHERE m.account_id COLLATE BINARY = ?1 AND m.id COLLATE BINARY = ?2",
            )
            .map_err(|_| Value::Null)?;
        Ok(stmt
            .query_row(params![account_id, message_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)? != 0,
                    row.get::<_, i64>(2)? != 0,
                    row.get::<_, i64>(3)? != 0,
                    row.get::<_, bool>(4)?,
                ))
            })
            .ok())
    }) else {
        return unavailable();
    };
    let Some((row_acct, is_draft, draft_pending, body_complete, account_exists)) = row else {
        return unavailable();
    };
    let body_epoch = payload.get("bodyEpoch").and_then(Value::as_i64).or(Some(0));
    let eligible = private_checklist::source_eligible(
        &private_checklist::ChecklistSource {
            account_id,
            message_id,
            body_epoch,
            current_epoch: 0,
        },
        &private_checklist::ChecklistTarget {
            row_account_id: Some(row_acct.as_str()),
            account_exists,
            is_draft,
            draft_pending,
            body_complete,
        },
    );
    if !eligible {
        return unavailable();
    }
    let action = match private_checklist::parse_action(payload) {
        Ok(action) => action,
        Err(msg) => return json!({ "value": { "ok": false, "message": msg } }),
    };

    let is_list = matches!(action, private_checklist::ChecklistAction::List);
    let key = format!("{account_id}\0{message_id}");
    let updated = match core.update_checklists_store(|all| {
        let current = all.get(&key).cloned().unwrap_or_default();
        let updated = private_checklist::apply_action(current, action, new_uuid_v4)?;
        if !is_list {
            if updated.is_empty() {
                all.remove(&key);
            } else {
                all.insert(key.clone(), updated.clone());
            }
        }
        Ok::<_, &'static str>((!is_list, updated))
    }) {
        Ok(items) => items,
        Err(StoreUpdateError::Rejected(msg)) => {
            return json!({ "value": { "ok": false, "message": msg } });
        }
        Err(StoreUpdateError::Io(_)) => {
            return json!({
                "value": {
                    "ok": false,
                    "message": "The private checklist could not be read or saved. Remove an item if the checklist is full."
                }
            });
        }
    };
    json!({ "value": { "ok": true, "items": updated } })
}

fn handle_draft_write_start<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
) -> Value {
    super::ai_draft_write::handle_start(core, window_key, payload)
}

fn handle_draft_write_cancel<E: PlatformEffects>(
    core: &LiveCore<E>,
    window_key: WindowKey,
    payload: &Value,
) -> Value {
    super::ai_draft_write::handle_cancel(core, window_key, payload)
}

fn normalize_brain_compose(value: &Value) -> Value {
    morrow_compose_reply::identity::normalize_settings(value)
        .unwrap_or_else(|_| json!({ "ccByDomain": {}, "bccByDomain": {}, "accounts": {} }))
}

fn handle_get_compose_settings<E: PlatformEffects>(core: &LiveCore<E>) -> Value {
    match core.read_settings_store() {
        Ok(store) => {
            core.with_state(|state| state.live_reads += 1);
            let data = normalize_brain_compose(&store["brainCompose"]);
            json!({ "value": { "success": true, "data": data } })
        }
        Err(err) => json!({ "value": super::error_envelope("settings", &err.to_string()) }),
    }
}

fn handle_save_compose_settings<E: PlatformEffects>(core: &LiveCore<E>, payload: &Value) -> Value {
    let validated = match morrow_compose_reply::identity::normalize_settings(payload) {
        Ok(val) => val,
        Err(msg) => {
            return json!({ "value": super::error_envelope("compose-settings", &msg) });
        }
    };
    let normalized = match core.update_settings_store(|store| {
        store["brainCompose"] = validated;
        let normalized = settings::recover(Some(&store.to_string()));
        Ok::<_, String>((normalized.clone(), normalized))
    }) {
        Ok(normalized) => normalized,
        Err(StoreUpdateError::Io(err)) => {
            return json!({ "value": super::error_envelope("settings", &err.to_string()) });
        }
        Err(StoreUpdateError::Rejected(msg)) => {
            return json!({ "value": super::error_envelope("compose-settings", &msg) });
        }
    };
    core.with_state(|state| state.live_reads += 1);
    let data = normalize_brain_compose(&normalized["brainCompose"]);
    json!({ "value": { "success": true, "data": data } })
}

fn handle_copy_local_link<E: PlatformEffects>(core: &LiveCore<E>, payload: &Value) -> Value {
    core.with_state(|state| state.live_reads += 1);
    let unavailable = || json!({ "value": { "ok": false, "message": LOCAL_LINK_UNAVAILABLE } });
    if core.admit_unless_quiescent().is_err() {
        return unavailable();
    }
    if payload.get("link").is_some() || payload.get("proof").is_some_and(|v| !v.is_null()) {
        return unavailable();
    }
    let Some(account_id) = payload["accountId"].as_str().filter(|s| !s.is_empty()) else {
        return unavailable();
    };
    let Some(message_id) = payload["messageId"].as_str().filter(|s| !s.is_empty()) else {
        return unavailable();
    };
    let body_epoch = match payload.get("bodyEpoch") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(epoch) => Some(epoch),
            None => return unavailable(),
        },
    };
    let directory = &core.directory;
    let link_res = core.with_mail_db(|cached| {
        let Some(host_proof) =
            db::derive_db_local_link_proof(&cached.conn, account_id, message_id, body_epoch)
        else {
            return Err(unavailable());
        };
        let link = match local_link::seal(directory, account_id, message_id, &host_proof, false) {
            Ok(link) => link,
            Err(local_link::LinkError::Storage) => {
                return Err(json!({
                    "value": {
                        "ok": false,
                        "message": local_link::LinkError::Storage.to_string(),
                    }
                }));
            }
            Err(_) => return Err(unavailable()),
        };
        if resolve_local_link_for_dir(directory, &cached.conn, &link).is_err() {
            return Err(unavailable());
        }
        Ok(link)
    });
    let link = match link_res {
        Ok(link) => link,
        Err(reply) => return reply,
    };
    if let Err(message) = core.with_effects(|effects| effects.ensure_protocol_registered()) {
        return json!({ "value": { "ok": false, "message": message } });
    }
    match core.with_effects(|effects| effects.write_clipboard(&link)) {
        Ok(ClipboardOutput::NativePasteboard(text)) => json!({
            "value": { "ok": true },
            "clipboardText": text,
        }),
        Ok(ClipboardOutput::InMemory) => json!({
            "value": { "ok": true },
        }),
        Err(_) => unavailable(),
    }
}

pub(crate) fn window_boot_read(channel: &str) -> bool {
    matches!(
        channel,
        "mail:listAccounts"
            | "config:getTheme"
            | "morrow:configGetAccent"
            | "morrow:configGetAiWriteAutoOpenOnReply"
            | "morrow:configGetAutoLoadRemoteImages"
            | "morrow:configGetCompactMessageList"
            | "morrow:configGetComposeQuoteWidth"
            | "morrow:configGetConversationViewEnabled"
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
            | "morrow:configGetSnoozeEffective"
            | "morrow:configGetSyncHorizonDays"
            | "morrow:configGetTimeFormat"
            | "morrow:configGetTranslateTargetLanguage"
            | "morrow:configGetUndoSendDelaySeconds"
    )
}

fn validate_setting_value(
    key: &str,
    payload: &Value,
    current: &Value,
) -> Result<Value, &'static str> {
    let int_in = |v: &Value, min: i64, max: i64| {
        v.as_i64()
            .filter(|&n| v.as_f64().is_some_and(|f| f.fract() == 0.0) && (min..=max).contains(&n))
    };
    match key {
        "theme" => {
            let text = payload.as_str().map(|s| s.trim().to_ascii_lowercase());
            match text.as_deref() {
                Some("light") => Ok(json!("light")),
                Some("dark") => Ok(json!("dark")),
                _ => Err("Theme must be light or dark"),
            }
        }
        "accent" => {
            let text = payload.as_str().map(str::trim).unwrap_or_default();
            if text.len() == 7
                && text.starts_with('#')
                && text.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            {
                Ok(json!(text.to_ascii_uppercase()))
            } else {
                Err("Accent must be a #RRGGBB color")
            }
        }
        "timeFormat" => match payload.as_str().map(str::trim) {
            Some(v @ ("system" | "12h" | "24h")) => Ok(json!(v)),
            _ => Err("Time format must be system, 12h, or 24h"),
        },
        "dateFormat" => match payload.as_str().map(str::trim) {
            Some(
                v @ ("system"
                | "dd/mm/yyyy"
                | "dd/mmmm/yyyy"
                | "mm/dd/yyyy"
                | "yyyy-mm-dd"
                | "d mmm yyyy"),
            ) => Ok(json!(v)),
            _ => Err(
                "Date format must be system, dd/mm/yyyy, dd/mmmm/yyyy, mm/dd/yyyy, yyyy-mm-dd, or d mmm yyyy",
            ),
        },
        "translateTargetLanguage" => {
            language(payload.as_str(), false).map(|lang| json!(lang.code()))
        }
        "undoSendDelaySeconds" => int_in(payload, 0, 30)
            .map(|n| json!(n))
            .ok_or("Undo send delay must be 0 to 30 seconds"),
        "composeQuoteWidth" => int_in(payload, 220, 720)
            .map(|n| json!(n))
            .ok_or("Quote pane width must be 220 to 720"),
        "syncHorizonDays" => match payload.as_i64() {
            Some(n @ (0 | 180 | 365)) => Ok(json!(n)),
            _ => Err("Sync history must be 180 days, 365 days, or All"),
        },
        "defaultScheduleDelayMinutes" => int_in(payload, 0, 10080)
            .map(|n| json!(n))
            .ok_or("Default schedule delay must be 0 to 10080 minutes"),
        "layoutPanes" => {
            let obj = payload
                .as_object()
                .ok_or("Layout panes must be folder, list, and reading widths")?;
            let folders = obj.get("folders").and_then(|v| int_in(v, 140, 1600));
            let list = obj.get("list").and_then(|v| int_in(v, 200, 2000));
            let reading = obj.get("reading").and_then(|v| int_in(v, 0, 4000));
            match (folders, list, reading) {
                (Some(f), Some(l), Some(r)) => {
                    Ok(json!({ "folders": f, "list": l, "reading": r }))
                }
                _ => Err("Layout panes must be folder, list, and reading widths"),
            }
        }
        "mailView" => {
            let obj = payload.as_object().ok_or(
                "Mail view must use right, bottom, or window and a list height from 200 to 1600",
            )?;
            let layout = obj
                .get("layout")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "right" | "bottom" | "window"));
            let list_height = obj.get("listHeight").and_then(|v| int_in(v, 200, 1600));
            match (layout, list_height) {
                (Some(l), Some(h)) => Ok(json!({ "layout": l, "listHeight": h })),
                _ => Err(
                    "Mail view must use right, bottom, or window and a list height from 200 to 1600",
                ),
            }
        }
        "mailNotificationPreview" => match payload.as_str() {
            Some(v @ ("hidden" | "sender" | "message")) => Ok(json!(v)),
            _ => Err("Notification preview must be hidden, sender, or message"),
        },
        "changelogSeen" => {
            let text = payload.as_str().map(str::trim).unwrap_or_default();
            if updater_is_changelog_semver(text) {
                Ok(json!(text))
            } else {
                Err("Changelog version must look like 1.2.3")
            }
        }
        "onboarding" => {
            if payload.is_null() {
                return Ok(Value::Null);
            }
            let obj = payload.as_object().ok_or("Invalid setup guide progress")?;
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "active" | "later" | "done" | "existing"));
            let step = obj.get("step").and_then(|v| int_in(v, 0, 5));
            match (status, step) {
                (Some(s), Some(st)) => {
                    let account_id = obj
                        .get("accountId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let units: Vec<u16> = account_id.encode_utf16().take(256).collect();
                    Ok(json!({
                        "status": s,
                        "step": st,
                        "accountId": String::from_utf16_lossy(&units),
                    }))
                }
                _ => Err("Invalid setup guide progress"),
            }
        }
        "brainRefreshCadence" => match payload.as_str() {
            Some(v @ ("manual" | "daily" | "weekly")) => Ok(json!(v)),
            _ => Err("Expected on or off"),
        },
        "sidebarAccountFoldersExpanded" => {
            let mut merged = current.as_object().cloned().unwrap_or_default();
            if let Some(obj) = payload.as_object() {
                if let (Some(account_id), Some(expanded)) = (
                    obj.get("accountId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    obj.get("expanded").and_then(Value::as_bool),
                ) {
                    merged.insert(account_id.to_owned(), json!(expanded));
                    return Ok(Value::Object(merged));
                }
                for (k, v) in obj {
                    if let Some(b) = v.as_bool() {
                        merged.insert(k.trim().to_owned(), json!(b));
                    }
                }
                return Ok(Value::Object(merged));
            }
            Err("Expected on or off")
        }
        "sidebarCollapsedFolders" | "brainCompose" | "mailColumnWidths" => {
            if payload.is_object() {
                Ok(payload.clone())
            } else {
                Err("Expected on or off")
            }
        }
        "mailColumnOrder" | "mailHiddenColumns" => {
            if payload.is_array() {
                Ok(payload.clone())
            } else {
                Err("Expected on or off")
            }
        }
        _ => payload.as_bool().map(|b| json!(b)).ok_or("Expected on or off"),
    }
}

fn updater_is_changelog_semver(text: &str) -> bool {
    if text.is_empty() || text.len() > 32 {
        return false;
    }
    let (core, suffix) = match text.find(['-', '+']) {
        Some(idx) => (&text[..idx], Some(&text[idx + 1..])),
        None => (text, None),
    };
    if let Some(suffix) = suffix {
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            return false;
        }
    }
    let mut parts = core.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), Some(patch), None)
            if !major.is_empty()
                && !minor.is_empty()
                && !patch.is_empty()
                && [major, minor, patch]
                    .iter()
                    .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    )
}

pub(crate) fn new_uuid_v4() -> String {
    let h = morrow_mail_engine::storage::random_hex(16);
    let variant_nibble = match h.as_bytes().get(16).copied() {
        Some(c) if c.is_ascii_hexdigit() => {
            let v = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => 0,
            };
            char::from_digit(u32::from((v & 0x3) | 0x8), 16).unwrap_or('8')
        }
        _ => '8',
    };
    format!(
        "{}-{}-4{}-{}{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        variant_nibble,
        &h[17..20],
        &h[20..32]
    )
}

const SCHEDULED_INTERRUPTED_MSG: &str = "Delivery was interrupted and may have reached the recipient. Check Sent before recovering a copy; it will not resend automatically.";

struct ClaimedScheduled {
    id: String,
    account_id: String,
    payload_json: String,
}

const SCHEDULED_SETTLE_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
];

pub(super) enum OpenScheduledOutcome {
    Ready(rusqlite::Connection),
    MissingTable,
    Unavailable(String),
}

pub(super) fn classify_scheduled_table_conn(conn: rusqlite::Connection) -> OpenScheduledOutcome {
    match conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_list('scheduled_sends') WHERE schema = 'main' AND type = 'table')",
        [],
        |row| row.get::<_, bool>(0),
    ) {
        Ok(true) => OpenScheduledOutcome::Ready(conn),
        Ok(false) => OpenScheduledOutcome::MissingTable,
        Err(err) => OpenScheduledOutcome::Unavailable(err.to_string()),
    }
}

fn open_mail_rw_for_scheduled_outcome<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> OpenScheduledOutcome {
    let open_file = |dir: &Path, name: &str| {
        core.with_effects(|effects| effects.open_regular_profile_file(dir, name))
    };
    match db::open_mail_db_rw_with_mode_and_opener(
        &open_file,
        &core.directory,
        core.sidecar_mode,
        true,
        false,
    ) {
        Ok(Some(conn)) => classify_scheduled_table_conn(conn),
        Ok(None) => OpenScheduledOutcome::Unavailable("database unavailable or busy".to_owned()),
        Err(_) => OpenScheduledOutcome::Unavailable("failed to open database".to_owned()),
    }
}

fn open_mail_rw_for_scheduled<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> Option<rusqlite::Connection> {
    match open_mail_rw_for_scheduled_outcome(core) {
        OpenScheduledOutcome::Ready(conn) => Some(conn),
        OpenScheduledOutcome::MissingTable | OpenScheduledOutcome::Unavailable(_) => None,
    }
}

pub(super) fn settle_scheduled_send_row_with_retry<O, R>(
    id: &str,
    success: bool,
    delivery: &str,
    err_msg: &str,
    retry_delays: &[Duration],
    mut open_conn: O,
    mut before_retry: R,
) -> Result<(), String>
where
    O: FnMut() -> OpenScheduledOutcome,
    R: FnMut(),
{
    let mut last_err = String::new();
    for attempt in 0..=retry_delays.len() {
        match open_conn() {
            OpenScheduledOutcome::MissingTable => return Ok(()),
            OpenScheduledOutcome::Ready(mut conn) => {
                let res = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .and_then(|tx| {
                        if success {
                            tx.execute(
                                "DELETE FROM scheduled_sends WHERE id = ?1 AND status = 'sending'",
                                [id],
                            )?;
                        } else if delivery == "unknown" {
                            tx.execute(
                                "UPDATE scheduled_sends SET status = 'unknown', error = ?1 WHERE id = ?2 AND status = 'sending'",
                                params![err_msg, id],
                            )?;
                        } else {
                            tx.execute(
                                "UPDATE scheduled_sends SET status = 'failed', error = ?1 WHERE id = ?2 AND status = 'sending'",
                                params![err_msg, id],
                            )?;
                        }
                        tx.commit()
                    });
                match res {
                    Ok(()) => return Ok(()),
                    Err(err) => {
                        last_err = err.to_string();
                    }
                }
            }
            OpenScheduledOutcome::Unavailable(reason) => {
                last_err = reason;
            }
        }
        if let Some(delay) = retry_delays.get(attempt) {
            before_retry();
            if !delay.is_zero() {
                std::thread::sleep(*delay);
            }
        }
    }
    Err(redact_sync_message(&last_err))
}

struct LiveCoreFolderSecretProvider<E: PlatformEffects> {
    core: LiveCore<E>,
}

fn prepare_organize_err_to_op(err_val: &Value) -> morrow_mailbox_transfer::ops::OpError {
    let code = match err_val["error"]["code"].as_str().unwrap_or("") {
        "oauth_not_ready" => "oauth_not_ready",
        "needs_auth" => "needs_auth",
        "oauth_missing" => "oauth_missing",
        "unsupported" => "unsupported",
        "conflict" => "conflict",
        "PROVIDER_ERROR" => "PROVIDER_ERROR",
        _ => "oauth_missing",
    };
    let message = err_val["error"]["message"]
        .as_str()
        .unwrap_or("Reconnect this account to authorize provider folder and label operations.");
    morrow_mailbox_transfer::ops::OpError::new(code, message)
}

fn account_incarnation<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
) -> Option<(i64, String, String, Vec<String>)> {
    core.with_slow_mail_db(|cached| {
        Ok(
            morrow_mail_engine::storage::account_by_id(&cached.conn, account_id).map(|acc| {
                let candidates = morrow_mail_engine::oauth_google::secret_candidates(&acc, "organize");
                (acc.created_at, acc.auth_kind, acc.mail_transport, candidates)
            }),
        )
    })
    .ok()
    .flatten()
}

fn select_writable_google_secret_key(
    read_secret: &dyn Fn(&str) -> Result<Option<String>, String>,
    account_id: &str,
    candidates: &[String],
) -> Option<(String, String)> {
    for key in candidates {
        if let Ok(Some(raw)) = read_secret(key) {
            if serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| {
                    v.get("refreshToken")
                        .and_then(Value::as_str)
                        .map(|rt| !rt.trim().is_empty())
                })
                .unwrap_or(false)
            {
                return Some((key.clone(), raw));
            }
        }
    }
    morrow_mailbox_transfer::ops::read_google_secret_json(read_secret, account_id).ok()
}

impl<E: PlatformEffects> morrow_mailbox_transfer::ops::FolderSecretProvider
    for LiveCoreFolderSecretProvider<E>
{
    fn resolve_google_secret_json(
        &self,
        account_id: &str,
        force_refresh: bool,
        failed_token: Option<&str>,
    ) -> Result<String, morrow_mailbox_transfer::ops::OpError> {
        let mut host = CoreSpokeHost::new(&self.core, WindowKey::Main);
        let payload = json!({ "accountId": account_id });
        let prepared = morrow_mail_engine::transport::prepare_organize_secret(&mut host, &payload)
            .map_err(|err_val| prepare_organize_err_to_op(&err_val))?;

        let read_host_secret = |key: &str| host.read_secret(key);
        let raw_opt = match prepared {
            Some(raw) => Some(raw),
            None => morrow_mailbox_transfer::ops::read_google_secret_json(
                &read_host_secret,
                account_id,
            )
            .ok()
            .map(|(_k, raw)| raw),
        };
        let Some(raw) = raw_opt else {
            return Err(morrow_mailbox_transfer::ops::OpError::new(
                "oauth_missing",
                "Reconnect this account to authorize provider folder and label operations.",
            ));
        };

        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let current_tok = parsed
            .get("accessToken")
            .and_then(Value::as_str)
            .unwrap_or("");
        let changed_since_fail =
            failed_token.is_some_and(|ft| !current_tok.is_empty() && current_tok != ft);
        if !force_refresh || changed_since_fail {
            return Ok(raw);
        }

        let has_refresh = parsed
            .get("refreshToken")
            .and_then(Value::as_str)
            .is_some_and(|rt| !rt.trim().is_empty());
        if !has_refresh {
            return Ok(raw);
        }

        let inc_before = account_incarnation(&self.core, account_id);
        let candidates = inc_before
            .as_ref()
            .map(|(_, _, _, c)| c.clone())
            .unwrap_or_else(|| {
                vec![
                    format!("{account_id}:organize"),
                    format!("{account_id}:bundle"),
                    account_id.to_string(),
                ]
            });
        let (secret_key, latest_raw) =
            select_writable_google_secret_key(&read_host_secret, account_id, &candidates)
                .unwrap_or_else(|| (format!("{account_id}:organize"), raw.clone()));
        let client = morrow_mail_engine::oauth_google::load_google_client(Some(&self.core.directory))
            .map(|cfg| (cfg.client_id, cfg.client_secret));
        let refreshed_raw = morrow_mailbox_transfer::ops::with_host_context(&host, || {
            morrow_mailbox_transfer::ops::refresh_google_secret_with_client(
                &self.core.directory,
                client,
                &latest_raw,
            )
        })?;

        self.core.release_cached_db_for_write();
        if let Some((created_before, auth_before, tx_before, _)) = inc_before {
            if let Some((created_after, auth_after, tx_after, _)) =
                account_incarnation(&self.core, account_id)
            {
                if created_after == created_before
                    && auth_after == auth_before
                    && tx_after == tx_before
                    && auth_after == "oauth2"
                {
                    let _ = host.write_secret(&secret_key, &refreshed_raw);
                }
            }
        }
        Ok(refreshed_raw)
    }
}

fn dispatch_folder_management_live<E: PlatformEffects>(
    host: &mut CoreSpokeHost<'_, E>,
    payload: &Value,
) -> Option<Value> {
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let prepared_secret = if action == "create" {
        match morrow_mail_engine::transport::prepare_organize_secret(host, payload) {
            Err(err_reply) => {
                host.core.with_state(|state| state.live_reads += 1);
                return Some(err_reply);
            }
            Ok(secret_opt) => secret_opt,
        }
    } else {
        None
    };

    let profile_dir = host.core.directory.clone();
    let provider: Arc<dyn morrow_mailbox_transfer::ops::FolderSecretProvider> = Arc::new(
        LiveCoreFolderSecretProvider {
            core: host.core.clone_without_scheduler(),
        },
    );
    let mut emitted = Vec::<(String, Value)>::new();
    let result = morrow_mailbox_transfer::ops::with_host_context(host, || {
        let read_secret = |key: &str| -> Result<Option<String>, String> {
            if let Some(ref verified) = prepared_secret {
                if key.ends_with(":organize") || key.ends_with(":bundle") {
                    return Ok(Some(verified.clone()));
                }
            }
            host.read_secret(key)
        };
        let mut emit = |ev_ch: &str, ev_pl: Value| {
            emitted.push((ev_ch.to_string(), ev_pl));
        };
        morrow_mailbox_transfer::ops::handle_folder_management_with_secret_provider(
            &profile_dir,
            payload,
            &read_secret,
            Some(provider),
            &mut emit,
        )
    });
    for (ev_ch, ev_pl) in emitted {
        host.emit_event(&ev_ch, ev_pl);
    }
    host.core.with_state(|state| state.live_reads += 1);
    Some(domain::wrap_live_result(result.map_err(
        |morrow_mailbox_transfer::ops::OpError { code, message }| {
            domain::error_envelope(code, &message)
        },
    )))
}

pub(super) fn recover_interrupted_mail_actions<E: PlatformEffects>(core: &LiveCore<E>) {
    let has_publishing = core.with_optional_mail_db(|cached_opt| {
        let Some(cached) = cached_opt else {
            return false;
        };
        if !db::has_table(&cached.conn, "mail_actions") {
            return false;
        }
        cached
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM main.mail_actions WHERE phase = 'publishing' AND phase <> 'closed' LIMIT 1)",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    });
    if !has_publishing {
        return;
    }
    core.release_cached_db_for_write();
    let engine = core.mail_db_engine();
    if core.live_sqlite && engine.is_none() {
        return;
    }
    match morrow_mailbox_state::actions::recover_interrupted_actions_with_engine(
        &core.directory,
        engine.as_deref(),
    ) {
        Ok(restored_remove_ids) => {
            if !restored_remove_ids.is_empty() {
                fts_sync::index_restored_messages(core, &restored_remove_ids);
            }
            core.release_cached_db_for_write();
        }
        Err(err) => {
            core.push_debug_line("actions.recover", &err.message);
        }
    }
}

pub(super) fn recover_interrupted_scheduled_sends<E: PlatformEffects>(core: &LiveCore<E>) {
    let has_sending = core.with_optional_mail_db(|cached_opt| {
        let Some(cached) = cached_opt else {
            return false;
        };
        if !db::has_table(&cached.conn, "scheduled_sends") {
            return false;
        }
        cached
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM main.scheduled_sends WHERE status = 'sending' LIMIT 1)",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    });
    if !has_sending {
        return;
    }
    if let Some(engine) = core.mail_db_engine() {
        let _ = engine.write_raw(WritePriority::Background, |conn| {
            if !db::has_table(conn, "scheduled_sends") {
                return Ok(());
            }
            if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
                let _ = tx.execute(
                    "UPDATE scheduled_sends SET status = 'unknown', error = ?1 WHERE status = 'sending'",
                    [SCHEDULED_INTERRUPTED_MSG],
                );
                let _ = tx.commit();
            }
            Ok(())
        });
        return;
    }
    if core.live_sqlite {
        return;
    }
    let Some(mut conn) = open_mail_rw_for_scheduled(core) else {
        return;
    };
    if let Ok(tx) = conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        let _ = tx.execute(
            "UPDATE scheduled_sends SET status = 'unknown', error = ?1 WHERE status = 'sending'",
            [SCHEDULED_INTERRUPTED_MSG],
        );
        let _ = tx.commit();
    };
}

fn next_pending_send_at<E: PlatformEffects>(core: &LiveCore<E>) -> Option<i64> {
    core.with_slow_optional_mail_db(|cached_opt| {
        let cached = cached_opt?;
        if !db::has_table(&cached.conn, "scheduled_sends") {
            return None;
        }
        cached
            .conn
            .query_row(
                "SELECT MIN(send_at) FROM main.scheduled_sends WHERE status = 'pending'",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
    })
}

fn claim_next_due_scheduled_on_conn(
    conn: &mut rusqlite::Connection,
    now_ms: i64,
) -> Option<ClaimedScheduled> {
    if !db::has_table(conn, "scheduled_sends") {
        return None;
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .ok()?;
    let row: Option<ClaimedScheduled> = tx
        .query_row(
            "SELECT id, account_id, payload_json
             FROM scheduled_sends
             WHERE status = 'pending' AND send_at <= ?1
             ORDER BY send_at ASC, created_at ASC, id ASC
             LIMIT 1",
            [now_ms],
            |r| {
                Ok(ClaimedScheduled {
                    id: r.get(0)?,
                    account_id: r.get(1)?,
                    payload_json: r.get(2)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten();
    let claimed = row?;
    let changed = tx
        .execute(
            "UPDATE scheduled_sends SET status = 'sending', error = NULL WHERE id = ?1 AND status = 'pending'",
            [&claimed.id],
        )
        .unwrap_or(0);
    if changed != 1 || tx.commit().is_err() {
        return None;
    }
    Some(claimed)
}

fn claim_next_due_scheduled<E: PlatformEffects>(
    core: &LiveCore<E>,
    now_ms: i64,
) -> Option<ClaimedScheduled> {
    if let Some(engine) = core.mail_db_engine() {
        return engine
            .write_raw(WritePriority::Foreground, move |conn| {
                Ok(claim_next_due_scheduled_on_conn(conn, now_ms))
            })
            .ok()
            .flatten();
    }
    if core.live_sqlite {
        return None;
    }
    let mut conn = open_mail_rw_for_scheduled(core)?;
    claim_next_due_scheduled_on_conn(&mut conn, now_ms)
}

fn settle_scheduled_send<E: PlatformEffects>(
    core: &LiveCore<E>,
    claimed: &ClaimedScheduled,
    send_payload: &Value,
    send_reply: &Value,
) {
    let success = send_reply["value"]["success"] == true;
    let delivery = send_reply["value"]["error"]["delivery"]
        .as_str()
        .unwrap_or("");
    let raw_err = send_reply["value"]["error"]["message"]
        .as_str()
        .or_else(|| send_reply["error"].as_str())
        .unwrap_or("Scheduled send failed.");
    let err_msg = redact_sync_message(raw_err);

    let settle_res = if let Some(engine) = core.mail_db_engine() {
        let id_owned = claimed.id.clone();
        let delivery_owned = delivery.to_owned();
        let err_msg_owned = err_msg.clone();
        engine
            .write_raw(WritePriority::Foreground, move |conn| {
                if !db::has_table(conn, "scheduled_sends") {
                    return Ok(());
                }
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                if success {
                    tx.execute(
                        "DELETE FROM scheduled_sends WHERE id = ?1 AND status = 'sending'",
                        [&id_owned],
                    )?;
                } else if delivery_owned == "unknown" {
                    tx.execute(
                        "UPDATE scheduled_sends SET status = 'unknown', error = ?1 WHERE id = ?2 AND status = 'sending'",
                        params![err_msg_owned, id_owned],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE scheduled_sends SET status = 'failed', error = ?1 WHERE id = ?2 AND status = 'sending'",
                        params![err_msg_owned, id_owned],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .map_err(|err| redact_sync_message(&err.message))
    } else if core.live_sqlite {
        Err("Mail DB engine unavailable.".to_owned())
    } else {
        settle_scheduled_send_row_with_retry(
            &claimed.id,
            success,
            delivery,
            &err_msg,
            &SCHEDULED_SETTLE_RETRY_DELAYS,
            || open_mail_rw_for_scheduled_outcome(core),
            || core.release_cached_db_for_write(),
        )
    };
    if let Err(err) = settle_res {
        let outcome = if success {
            "sent-delete"
        } else if delivery == "unknown" {
            "unknown-update"
        } else {
            "failed-update"
        };
        eprintln!(
            "morrow: failed to settle scheduled send {} ({outcome}) after {} retries: {}",
            claimed.id,
            SCHEDULED_SETTLE_RETRY_DELAYS.len(),
            err
        );
    }

    if success {
        fts_sync::sync_after_write(core, "mail:send", send_payload, send_reply);
        super::delta_push::emit_spoke_domain_mutations(core, "mail:send", send_payload, send_reply);
    }

    core.with_session(|session| {
        let _ = session.broadcast(
            "mail:emailsUpdated",
            json!({ "scheduledUpdated": true, "accountId": claimed.account_id }),
        );
        let acct_payload = if !success && delivery == "unknown" {
            json!({
                "scheduledUpdated": true,
                "outboxReceipt": {
                    "uncertain": true,
                    "message": err_msg,
                }
            })
        } else if !success {
            let message = if err_msg.is_empty() {
                "Message was not sent. The failed message is saved in Scheduled mail for recovery.".to_owned()
            } else {
                format!("Message was not sent. The failed message is saved in Scheduled mail for recovery. {err_msg}")
            };
            json!({
                "scheduledUpdated": true,
                "outboxRestore": {
                    "message": message,
                }
            })
        } else {
            json!({ "scheduledUpdated": true })
        };
        let _ = session.broadcast("mail:accountsUpdated", acct_payload);
    });
    core.notify_event_wake();
}

pub(super) fn process_due_scheduled_sends<E: PlatformEffects>(core: &LiveCore<E>) {
    let _exec_guard = match core.scheduled_send_gate.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    loop {
        let stopped = core
            .scheduled_wake
            .state
            .lock()
            .map(|g| g.stop)
            .unwrap_or(true);
        if stopped
            || core.admit_unless_quiescent().is_err()
        {
            break;
        }
        let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
        core.release_cached_db_for_write();
        let now = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
        let Some(claimed) = claim_next_due_scheduled(core, now) else {
            break;
        };

        let mut send_payload =
            serde_json::from_str::<Value>(&claimed.payload_json).unwrap_or_else(|_| json!({}));
        if !send_payload.is_object() {
            send_payload = json!({});
        }
        let is_outbox = send_payload.get("outbox").and_then(Value::as_bool) == Some(true);
        if let Some(obj) = send_payload.as_object_mut() {
            obj.insert("accountId".to_owned(), json!(claimed.account_id));
            obj.insert(
                "requestId".to_owned(),
                json!(format!("sched:{}", claimed.id)),
            );
        }

        if is_outbox {
            core.with_session(|session| {
                let _ =
                    session.broadcast("mail:accountsUpdated", json!({ "scheduledUpdated": true }));
                let _ = session.broadcast(
                    "mail:emailsUpdated",
                    json!({ "scheduledUpdated": true, "accountId": claimed.account_id }),
                );
            });
            core.notify_event_wake();
        }

        let mut host = CoreSpokeHost::new(core, WindowKey::Main);
        let send_reply = morrow_mail_engine::transport::send_mail(&mut host, &send_payload);
        core.release_cached_db_for_write();
        settle_scheduled_send(core, &claimed, &send_payload, &send_reply);
    }
}

pub(super) fn scheduled_executor_loop<E: PlatformEffects>(core: LiveCore<E>) {
    loop {
        {
            let mut guard = match core.scheduled_wake.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.stop {
                break;
            }
            guard.dirty = false;
        }

        let gate_closed = core.admit_unless_quiescent().is_err();
        let next_ts = if gate_closed {
            None
        } else if let Some(_bg_tick) = core.enter_bg_db_tick() {
            process_due_scheduled_sends(&core);
            next_pending_send_at(&core)
        } else {
            None
        };

        let mut guard = match core.scheduled_wake.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            break;
        }
        if guard.dirty && !core.is_bg_db_detached() {
            continue;
        }
        match next_ts {
            None => {
                guard = match core.scheduled_wake.cv.wait(guard) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let _ = guard.stop;
            }
            Some(ts) => {
                let now = i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX);
                if ts <= now {
                    continue;
                }
                let wait_ms = (ts - now).clamp(1, 3_600_000) as u64;
                let (next_guard, _) = match core
                    .scheduled_wake
                    .cv
                    .wait_timeout(guard, Duration::from_millis(wait_ms))
                {
                    Ok(res) => res,
                    Err(p) => p.into_inner(),
                };
                let _ = next_guard.stop;
            }
        }
    }
}

const MAX_NOTIF_STATE_ROWS_PER_ACCOUNT: usize = 2_000;
const NOTIF_FRESH_WINDOW_MS: u64 = 5 * 60 * 1000;
const NOTIF_COOLDOWN_MS: u64 = 15 * 1000;
const MAX_RETAINED_NOTIF_TARGETS: usize = 8;

fn cleanup_removed_account_notification_and_sync_state<E: PlatformEffects>(
    core: &LiveCore<E>,
    removed_id: &str,
) {
    let now = now_epoch_ms();
    core.with_state(|state| {
        state.sync_states.retain(|(acct, _), _| acct != removed_id);
        if state
            .last_sync_key
            .as_ref()
            .is_some_and(|(acct, _)| acct == removed_id)
        {
            state.last_sync_key = None;
        }
        if state
            .active_scope
            .as_ref()
            .is_some_and(|(acct, _)| acct == removed_id)
        {
            state.active_scope = None;
        }
        state.bg_accounts.remove(removed_id);
        state
            .notification_targets
            .retain(|(_, target)| target.account_id != removed_id);
        if state
            .pending_notification_target
            .as_ref()
            .is_some_and(|t| t.account_id == removed_id)
        {
            state.pending_notification_target = None;
        }
        state.notification_gate_since_ms = state.notification_gate_since_ms.max(now);
    });
    core.with_recipient_index(|index| index.reset());
    morrow_attachment_store::store::invalidate_account(Some(&core.directory), removed_id);
    let checklist_prefix = format!("{removed_id}\0");
    let _ = core.update_checklists_store::<_, (), ()>(|all| {
        let before = all.len();
        all.retain(|k, _| !k.starts_with(&checklist_prefix));
        Ok((all.len() != before, ()))
    });
    if let Some(engine) = core.mail_db_engine() {
        let removed_owned = removed_id.to_owned();
        let no_accounts_left = engine
            .write(WritePriority::Foreground, move |tx| {
                for table in [
                    "mail_notification_state",
                    "mail_notification_floors",
                    "reminder_notification_state",
                    "attachment_bytes",
                    "zip_attachments",
                ] {
                    if db::has_table(tx, table) {
                        let _ = tx.execute(
                            &format!("DELETE FROM {table} WHERE account_id = ?1"),
                            [&removed_owned],
                        );
                    }
                }
                let no_left = if db::has_table(tx, "accounts") {
                    tx.query_row(
                        "SELECT NOT EXISTS (SELECT 1 FROM accounts LIMIT 1)",
                        [],
                        |row| row.get::<_, bool>(0),
                    )
                    .unwrap_or(false)
                } else {
                    false
                };
                Ok(no_left)
            })
            .unwrap_or(false);
        if no_accounts_left {
            morrow_attachment_store::store::clear_uploads(Some(&core.directory));
        }
        core.close_cached_db();
        return;
    }
    core.close_cached_db();
    if core.live_sqlite {
        return;
    }
    let mut no_accounts_left = false;
    if let Ok(Some(conn)) = core.with_effects(|effects| {
        db::open_mail_db_rw_with_mode(effects, &core.directory, core.sidecar_mode, true, false)
    }) {
        for table in [
            "mail_notification_state",
            "mail_notification_floors",
            "reminder_notification_state",
            "attachment_bytes",
            "zip_attachments",
        ] {
            if db::has_table(&conn, table) {
                let _ = conn.execute(
                    &format!("DELETE FROM {table} WHERE account_id = ?1"),
                    [removed_id],
                );
            }
        }
        if db::has_table(&conn, "accounts") {
            no_accounts_left = conn
                .query_row(
                    "SELECT NOT EXISTS (SELECT 1 FROM accounts LIMIT 1)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .unwrap_or(false);
        }
    }
    if no_accounts_left {
        morrow_attachment_store::store::clear_uploads(Some(&core.directory));
    }
}

fn is_forbidden_bidi_or_control(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
        )
}

pub(crate) fn sanitize_notification_text(raw: &str, max_chars: usize) -> String {
    let stripped: String = raw
        .chars()
        .map(|c| {
            if is_forbidden_bidi_or_control(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let redacted = redact_sync_message(&stripped);
    if redacted == "Mail sync failed." && stripped.trim().is_empty() {
        return String::new();
    }
    redacted
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn format_notification_content(
    preview: &str,
    eligible_count: usize,
    sender: &str,
    subject: &str,
    snippet: &str,
) -> (String, String) {
    if eligible_count > 1 || preview == "hidden" {
        let body = if eligible_count > 1 {
            format!("{eligible_count} new messages in Inbox")
        } else {
            "New mail in Inbox".to_owned()
        };
        return ("Morrow Mail".to_owned(), body);
    }
    let clean_sender = sanitize_notification_text(sender, 80);
    if preview == "sender" {
        let title = if clean_sender.is_empty() {
            "New mail".to_owned()
        } else {
            format!("New mail from {clean_sender}")
        };
        return (title, "New message in Inbox".to_owned());
    }
    // "message" (or "subject" alias)
    let clean_subject = sanitize_notification_text(subject, 120);
    let clean_snippet = sanitize_notification_text(snippet, 120);
    let title = if clean_sender.is_empty() {
        "Morrow Mail".to_owned()
    } else {
        clean_sender
    };
    let body = match (clean_subject.is_empty(), clean_snippet.is_empty()) {
        (false, false) => format!("{clean_subject} — {clean_snippet}")
            .chars()
            .take(180)
            .collect(),
        (false, true) => clean_subject,
        (true, false) => clean_snippet,
        (true, true) => "New message in Inbox".to_owned(),
    };
    (title, body)
}

fn ensure_notification_tables(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS mail_notification_state (
            account_id TEXT NOT NULL,
            dedup_key TEXT NOT NULL,
            received_ms INTEGER NOT NULL,
            PRIMARY KEY (account_id, dedup_key)
         );
         CREATE TABLE IF NOT EXISTS mail_notification_floors (
            account_id TEXT PRIMARY KEY,
            floor_ms INTEGER NOT NULL
         );",
    )
}

fn reserve_notification_arrivals(
    conn: &mut rusqlite::Connection,
    arrivals: &[morrow_mail_engine::transport::InboxArrival],
    gate_since_ms: u64,
    now_ms: u64,
) -> Result<Vec<morrow_mail_engine::transport::InboxArrival>, String> {
    let min_fresh = now_ms
        .saturating_sub(NOTIF_FRESH_WINDOW_MS)
        .max(gate_since_ms);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| err.to_string())?;
    ensure_notification_tables(&tx).map_err(|err| err.to_string())?;

    let mut eligible = Vec::new();
    let mut touched_accounts = HashSet::new();

    for item in arrivals {
        if !item.folder_id.eq_ignore_ascii_case("INBOX") {
            continue;
        }
        let recv_u64 = u64::try_from(item.provider_received_ms).unwrap_or(0);
        if recv_u64 < min_fresh {
            continue;
        }
        let floor_ms: i64 = tx
            .query_row(
                "SELECT floor_ms FROM mail_notification_floors WHERE account_id = ?1",
                [&item.account_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|err| err.to_string())?
            .unwrap_or(0);
        if item.provider_received_ms <= floor_ms {
            continue;
        }
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO mail_notification_state (account_id, dedup_key, received_ms)
                 VALUES (?1, ?2, ?3)",
                params![item.account_id, item.dedup_key, item.provider_received_ms],
            )
            .map_err(|err| err.to_string())?;
        if inserted == 0 {
            continue;
        }
        touched_accounts.insert(item.account_id.clone());

        let still_unread_inbox: bool = tx
            .query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM messages
                    WHERE id = ?1 AND account_id = ?2 AND folder_path = ?3
                      AND COALESCE(unread, 0) != 0
                      AND COALESCE(is_draft, 0) = 0
                      AND COALESCE(draft_pending, 0) = 0
                )",
                params![item.message_id, item.account_id, item.folder_id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if still_unread_inbox {
            eligible.push(item.clone());
        }
    }

    for acct in touched_accounts {
        let count: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM mail_notification_state WHERE account_id = ?1",
                [&acct],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if count as usize > MAX_NOTIF_STATE_ROWS_PER_ACCOUNT {
            let excess = (count as usize) - MAX_NOTIF_STATE_ROWS_PER_ACCOUNT;
            let mut max_evicted = 0i64;
            {
                let mut stmt = tx
                    .prepare(
                        "SELECT dedup_key, received_ms FROM mail_notification_state
                         WHERE account_id = ?1
                         ORDER BY received_ms ASC, dedup_key ASC
                         LIMIT ?2",
                    )
                    .map_err(|err| err.to_string())?;
                let rows: Vec<(String, i64)> = stmt
                    .query_map(params![acct, i64::try_from(excess).unwrap_or(0)], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .map_err(|err| err.to_string())?
                    .filter_map(Result::ok)
                    .collect();
                for (key, ts) in rows {
                    max_evicted = max_evicted.max(ts);
                    let _ = tx.execute(
                        "DELETE FROM mail_notification_state WHERE account_id = ?1 AND dedup_key = ?2",
                        params![acct, key],
                    );
                }
            }
            if max_evicted > 0 {
                let _ = tx.execute(
                    "INSERT INTO mail_notification_floors (account_id, floor_ms)
                     VALUES (?1, ?2)
                     ON CONFLICT(account_id) DO UPDATE SET floor_ms = MAX(floor_ms, excluded.floor_ms)",
                    params![acct, max_evicted],
                );
            }
        }
    }

    tx.commit().map_err(|err| err.to_string())?;
    Ok(eligible)
}

pub(crate) fn process_inbox_arrival_notifications<E: PlatformEffects>(
    core: &LiveCore<E>,
    arrivals: &[morrow_mail_engine::transport::InboxArrival],
) {
    if arrivals.is_empty() {
        return;
    }
    let Ok(store) = core.read_settings_store() else {
        return;
    };
    if store["mailNotificationsEnabled"].as_bool() != Some(true) {
        return;
    }
    let (gate_since_ms, last_shown_ms, last_status) = core.with_state(|state| {
        (
            state.notification_gate_since_ms,
            state.last_notification_shown_ms,
            state.last_notification_status,
        )
    });
    if last_status == Some(NotificationStatusState::StorageError) {
        return;
    }

    let now_ms = now_epoch_ms();
    core.release_cached_db_for_write();
    let eligible = if let Some(engine) = core.mail_db_engine() {
        let arrivals_owned = arrivals.to_vec();
        match engine.write_raw(WritePriority::Background, move |conn| {
            Ok(reserve_notification_arrivals(
                conn,
                &arrivals_owned,
                gate_since_ms,
                now_ms,
            ))
        }) {
            Ok(Ok(list)) => list,
            Ok(Err(_)) | Err(_) => {
                core.with_state(|state| {
                    state.last_notification_status = Some(NotificationStatusState::StorageError);
                });
                return;
            }
        }
    } else if core.live_sqlite {
        return;
    } else {
        let Ok(Some(mut conn)) = core.with_effects(|effects| {
            db::open_mail_db_rw_with_mode(effects, &core.directory, core.sidecar_mode, true, false)
        }) else {
            core.with_state(|state| {
                state.last_notification_status = Some(NotificationStatusState::StorageError);
            });
            return;
        };
        match reserve_notification_arrivals(&mut conn, arrivals, gate_since_ms, now_ms) {
            Ok(list) => list,
            Err(_) => {
                core.with_state(|state| {
                    state.last_notification_status = Some(NotificationStatusState::StorageError);
                });
                return;
            }
        }
    };

    if eligible.is_empty() {
        return;
    }
    if last_shown_ms > 0 && now_ms.saturating_sub(last_shown_ms) < NOTIF_COOLDOWN_MS {
        return;
    }

    let newest = eligible
        .iter()
        .max_by_key(|a| a.provider_received_ms)
        .expect("non-empty eligible");
    let preview = store["mailNotificationPreview"]
        .as_str()
        .unwrap_or("hidden");
    let (title, body) = format_notification_content(
        preview,
        eligible.len(),
        &newest.from_display,
        &newest.subject,
        &newest.snippet,
    );
    let target = NotificationTarget {
        account_id: newest.account_id.clone(),
        folder_id: newest.folder_id.clone(),
        message_id: Some(newest.message_id.clone()),
    };
    show_mail_notification(core, target, title, body, Some(now_ms));
}

fn show_mail_notification<E: PlatformEffects>(
    core: &LiveCore<E>,
    target: NotificationTarget,
    title: String,
    body: String,
    inbox_shown_ms: Option<u64>,
) {
    let notif_id = format!("notif-{}", morrow_mail_engine::storage::random_hex(8));
    core.with_state(|state| {
        while state.notification_targets.len() >= MAX_RETAINED_NOTIF_TARGETS {
            state.notification_targets.pop_front();
        }
        state
            .notification_targets
            .push_back((notif_id.clone(), target));
    });

    let req = MailNotificationRequest { id: notif_id, title, body };
    let delivery = core.with_effects(|effects| effects.show_mail_notification(&req));
    core.with_state(|state| {
        if state.last_notification_status == Some(NotificationStatusState::StorageError) {
            return;
        }
        match delivery {
            Ok(NotificationDelivery::Recorded | NotificationDelivery::Dispatched) => {
                if let Some(now_ms) = inbox_shown_ms {
                    state.last_notification_shown_ms = now_ms;
                }
                if state.last_notification_status == Some(NotificationStatusState::Failed) {
                    state.last_notification_status = Some(NotificationStatusState::Ready);
                }
            }
            Ok(NotificationDelivery::Unsupported) => {
                state.last_notification_status = Some(NotificationStatusState::Unsupported);
            }
            Err(_) => state.last_notification_status = Some(NotificationStatusState::Failed),
        }
    });
}

const REMINDER_DAY_MS: i64 = 86_400_000;
const REMINDER_BUDGET_KEY: &str = "reminder_notification_budget_v1";

struct DueReminder {
    kind: &'static str,
    key: String,
    due_ms: i64,
    target: NotificationTarget,
    participant: String,
    subject: String,
}

impl DueReminder {
    fn cooldown_ms(&self) -> i64 {
        if self.kind == "unowned_thread" {
            7 * REMINDER_DAY_MS
        } else {
            REMINDER_DAY_MS
        }
    }
}

fn format_reminder_notification(preview: &str, lead: &DueReminder, count: usize) -> (String, String) {
    let more = count - 1;
    let (short, label) = match lead.kind {
        "snooze" => ("Snooze", "Snoozed conversation awake"),
        "unowned_thread" => ("Awaiting your reply", "Conversation awaiting your reply"),
        _ => ("Follow-up", "Follow-up reminder due"),
    };
    let participant = sanitize_notification_text(&lead.participant, 80);
    let participant = if participant.is_empty() { "Morrow Mail" } else { &participant };
    let subject = sanitize_notification_text(&lead.subject, 120);
    match (preview, more) {
        ("sender", 0) => (format!("Follow-up · {participant}"), label.to_owned()),
        ("sender", _) => (
            format!("Follow-up · {participant} (+{more} more)"),
            format!("{count} reminders and follow-ups need attention"),
        ),
        ("message", 0) => (format!("{short} · {participant}"), subject),
        ("message", _) => (
            format!("{count} follow-ups due (+{more} more)"),
            format!("{subject} (+{more} more)"),
        ),
        (_, 0) => ("Morrow Mail".to_owned(), "1 follow-up or snoozed conversation is due".to_owned()),
        _ => ("Morrow Mail".to_owned(), format!("{count} reminders and follow-ups due (+{more} more)")),
    }
}

fn device_date(conn: &Connection, now: Timestamp, zone: Option<&TimeZone>) -> Option<Date> {
    if let Some(zone) = zone {
        return Some(zone.to_datetime(now).date());
    }
    conn.query_row("SELECT date(?1, 'unixepoch', 'localtime')", [now.as_second()], |r| {
        r.get::<_, String>(0)
    }).ok()?.parse().ok()
}

fn local_reminder_boundary(
    conn: &Connection,
    zone: Option<&TimeZone>,
    date: Date,
    time: Time,
    latest: bool,
) -> Option<i64> {
    let civil = date.to_datetime(time);
    if let Some(zone) = zone {
        let at = zone.to_ambiguous_timestamp(civil);
        let timestamp = if matches!(at.offset(), AmbiguousOffset::Gap { .. }) {
            // A skipped wall time ends at the transition, when the clock first passes it.
            let before = at.earlier().ok()?;
            let after = at.later().ok()?;
            let transition = zone.following(before).next()?.timestamp();
            (transition <= after).then_some(transition)?
        } else if latest {
            at.later().ok()?
        } else {
            at.earlier().ok()?
        };
        return Some(timestamp.as_millisecond());
    }
    // On Windows SQLite uses the system local clock. Find both occurrences of a folded wall time.
    let nominal = TimeZone::UTC.to_timestamp(civil).ok()?.as_second();
    conn.query_row(
        "WITH RECURSIVE minutes(utc) AS (
             VALUES (?1 - 93600) UNION ALL SELECT utc + 60 FROM minutes WHERE utc < ?1 + 93600
         ), wall AS (
             SELECT utc, strftime('%Y-%m-%dT%H:%M:%S', utc, 'unixepoch', 'localtime') AS stamp
             FROM minutes
         )
         SELECT utc * 1000 FROM wall WHERE stamp >= ?2
         ORDER BY stamp, CASE WHEN ?3 THEN -utc ELSE utc END LIMIT 1",
        params![nominal, civil.strftime("%Y-%m-%dT%H:%M:%S").to_string(), latest],
        |row| row.get(0),
    ).ok()
}

fn quiet_hours_end(
    conn: &Connection,
    zone: Option<&TimeZone>,
    today: Date,
    now_ms: i64,
    settings: &morrow_compose_reply::ProactiveNotificationSettings,
) -> Option<Option<i64>> {
    if !settings.quiet_hours_enabled {
        return Some(None);
    }
    let start = settings.quiet_hours_start.parse::<Time>().ok()?;
    let end = settings.quiet_hours_end.parse::<Time>().ok()?;
    if start == end {
        return None;
    }
    let overnight = start > end;
    let yesterday = overnight.then(|| today.yesterday().ok()).flatten();
    for date in yesterday.into_iter().chain([today]) {
        let end_date = if overnight { date.tomorrow().ok()? } else { date };
        let start_ms = local_reminder_boundary(conn, zone, date, start, false)?;
        let end_ms = local_reminder_boundary(conn, zone, end_date, end, true)?;
        if (start_ms..end_ms).contains(&now_ms) {
            return Some(Some(end_ms));
        }
    }
    Some(None)
}

fn reminder_budget_count(conn: &Connection, today: Date, now_ms: i64) -> rusqlite::Result<Option<u8>> {
    if !db::has_table(conn, "mail_schema_state") {
        return Ok(Some(0));
    }
    let budget: Option<String> = conn.query_row(
        "SELECT value FROM main.mail_schema_state WHERE key = ?1",
        [REMINDER_BUDGET_KEY],
        |row| row.get(0),
    ).optional()?;
    let Some(budget) = budget else {
        return Ok(Some(0));
    };
    let value: Value = serde_json::from_str(&budget).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let valid = (|| {
        let date = value["localDate"].as_str()?.parse::<Date>().ok()?;
        let count = value["count"].as_u64().filter(|n| (1..=5).contains(n))? as u8;
        let last = value["lastNotifiedMs"].as_i64().filter(|n| *n > 0)?;
        Some(if date > today || last > now_ms {
            None
        } else if date < today {
            Some(0)
        } else {
            Some(count)
        })
    })();
    valid.ok_or(rusqlite::Error::InvalidQuery)
}

fn recent_snooze_reminders(conn: &Connection, now_ms: i64) -> rusqlite::Result<Vec<(DueReminder, bool)>> {
    if !db::has_table(conn, "snooze") {
        return Ok(Vec::new());
    }
    let floor_iso = Timestamp::from_millisecond(now_ms.saturating_sub(REMINDER_DAY_MS))
        .map_err(|_| rusqlite::Error::InvalidQuery)?.to_string();
    let mut stmt = conn.prepare(
        "SELECT s.thread_id, s.until_iso, a.id, m.id, m.folder_path, m.from_addr, m.subject,
                COALESCE(a.auth_error, '') = ''
         FROM main.snooze s JOIN main.accounts a ON a.id = s.account_id
         JOIN main.messages m ON m.id = (
             SELECT live.id FROM main.messages live LEFT JOIN main.folders f
             ON f.account_id = live.account_id AND f.path = live.folder_path
             WHERE live.account_id = s.account_id
               AND (live.thread_id = s.thread_id OR (live.thread_id = '' AND live.id = s.thread_id))
               AND live.is_draft = 0 AND live.draft_pending = 0
               AND LOWER(COALESCE(NULLIF(f.well_known, ''), live.folder_path)) NOT IN
                   ('draft', 'drafts', 'deleteditems', 'deleted items', 'trash', 'junkemail',
                    'junk', 'junk e-mail', 'spam', '[gmail]/drafts', '[gmail]/trash', '[gmail]/spam')
             ORDER BY live.list_sort_ts DESC, live.id DESC LIMIT 1
         )
         WHERE s.until_iso >= ?1",
    )?;
    let mut rows = stmt.query([&floor_iso[..10]])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let Ok(due) = row.get::<_, String>(1)?.parse::<Timestamp>() else { continue };
        let due_ms = due.as_millisecond();
        if due_ms >= now_ms.saturating_sub(REMINDER_DAY_MS) {
            result.push((DueReminder {
                kind: "snooze",
                key: row.get(0)?,
                due_ms,
                target: NotificationTarget {
                    account_id: row.get(2)?,
                    message_id: Some(row.get(3)?),
                    folder_id: row.get(4)?,
                },
                participant: row.get(5)?,
                subject: row.get(6)?,
            }, row.get(7)?));
        }
    }
    Ok(result)
}

fn next_unowned_deadline(
    conn: &Connection,
    now_ms: i64,
    delay_ms: i64,
) -> rusqlite::Result<Option<i64>> {
    let received: Option<i64> = conn.query_row(
        "SELECT MIN(m.list_sort_ts) FROM main.messages m
         JOIN main.accounts a ON a.id = m.account_id
         LEFT JOIN main.folders f ON f.account_id = m.account_id AND f.path = m.folder_path
         WHERE m.list_sort_ts > ?1 AND m.list_sort_ts <= ?2 AND m.is_draft = 0
           AND COALESCE(a.auth_error, '') = ''
           AND LOWER(COALESCE(NULLIF(f.well_known, ''), m.folder_path)) = 'inbox'",
        params![now_ms.saturating_sub(delay_ms), now_ms],
        |row| row.get(0),
    )?;
    Ok(received.map(|ms| ms.saturating_add(delay_ms)))
}

fn reserve_due_reminders(
    tx: &rusqlite::Transaction<'_>,
    now_ms: i64,
    today: Date,
    count: u8,
    candidates: Vec<DueReminder>,
) -> rusqlite::Result<(Vec<DueReminder>, Option<i64>)> {
    let mut eligible = Vec::new();
    let mut next = None;
    let mut accounts = HashSet::new();
    for item in candidates {
        let account = &item.target.account_id;
        let stored: Option<(i64, i64)> = tx.query_row(
            "SELECT due_ms, notified_ms FROM main.reminder_notification_state
             WHERE account_id = ?1 AND kind = ?2 AND item_key = ?3",
            params![account, item.kind, item.key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((due, notified)) = stored {
            if notified <= 0 || notified > now_ms || due > notified {
                return Err(rusqlite::Error::InvalidQuery);
            }
            if due == item.due_ms {
                if item.kind == "snooze" {
                    continue;
                }
                let again = notified.saturating_add(item.cooldown_ms());
                if again > now_ms {
                    next = [next, Some(again)].into_iter().flatten().min();
                    continue;
                }
            }
        }
        tx.execute(
            "INSERT INTO main.reminder_notification_state (account_id, kind, item_key, due_ms, notified_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (account_id, kind, item_key) DO UPDATE
             SET due_ms = excluded.due_ms, notified_ms = excluded.notified_ms",
            params![account, item.kind, item.key, item.due_ms, now_ms],
        )?;
        accounts.insert(account.clone());
        eligible.push(item);
    }
    if !eligible.is_empty() {
        for account in accounts {
            tx.execute(
                "DELETE FROM main.reminder_notification_state WHERE rowid IN (
                     SELECT rowid FROM main.reminder_notification_state WHERE account_id = ?1
                     ORDER BY notified_ms DESC, kind DESC, item_key DESC LIMIT -1 OFFSET ?2
                 ) AND CASE kind
                     WHEN 'snooze' THEN due_ms < ?3 - 86400000
                     WHEN 'unowned_thread' THEN notified_ms <= ?3 - 604800000
                     ELSE notified_ms <= ?3 - 86400000 END",
                params![account, MAX_NOTIF_STATE_ROWS_PER_ACCOUNT as i64, now_ms],
            )?;
            // Rolling back is safer than forgetting a cycle that can still notify.
            if tx.query_row(
                "SELECT EXISTS (
                     SELECT 1 FROM main.reminder_notification_state WHERE account_id = ?1
                     LIMIT 1 OFFSET ?2
                 )",
                params![account, MAX_NOTIF_STATE_ROWS_PER_ACCOUNT as i64],
                |row| row.get::<_, bool>(0),
            )? {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        tx.execute(
            "INSERT INTO main.mail_schema_state (key, value) VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            params![REMINDER_BUDGET_KEY, json!({
                "localDate": today.to_string(),
                "count": count + 1,
                "lastNotifiedMs": now_ms,
            }).to_string()],
        )?;
    }
    Ok((eligible, next))
}

struct ReminderPassDbOutcome {
    woke_accounts: Vec<String>,
    eligible: Vec<DueReminder>,
    next_wake: Option<i64>,
}

fn run_due_reminder_pass_on_conn(
    profile: &Path,
    conn: &mut Connection,
    now: Timestamp,
    zone: Option<&TimeZone>,
    since: Option<i64>,
    notifications_enabled_preflight: bool,
    verified_target_fp: Option<&str>,
) -> rusqlite::Result<ReminderPassDbOutcome> {
    use morrow_compose_reply::{
        followup_settings_snapshot, list_push_eligible_unowned_threads_for_target,
        try_list_due_manual_followups, with_current_followup_settings,
    };

    let now_ms = now.as_millisecond();
    let data_version = |conn: &Connection| {
        conn.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))
    };
    let version = data_version(conn)?;
    let snoozes = recent_snooze_reminders(conn, now_ms)?;
    let woke_accounts: Vec<String> = snoozes
        .iter()
        .filter(|(item, _)| item.due_ms <= now_ms && since.is_none_or(|ms| item.due_ms > ms))
        .map(|(item, _)| item.target.account_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let next_snooze = snoozes
        .iter()
        .map(|(item, _)| item.due_ms)
        .filter(|due| *due > now_ms)
        .min();
    let next = |wake| [next_snooze, wake].into_iter().flatten().min();
    if !notifications_enabled_preflight {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next_snooze,
        });
    }
    let safety_poll = now_ms + morrow_mail_engine::idle::SAFETY_POLL_MS as i64;
    let snapshot = followup_settings_snapshot(profile);
    let settings = &snapshot.0;
    let notice = &settings.proactive_notifications;
    let cap = notice.daily_cap;
    let unowned_enabled = notice.unowned_threads_enabled && settings.proactive_enabled;
    if cap == 0 || !(notice.due_reminders_enabled || unowned_enabled) {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next_snooze,
        });
    }
    let retry = now_ms + 1_000;
    let Some(today) = device_date(conn, now, zone) else {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next(Some(safety_poll)),
        });
    };
    let Some(quiet) = quiet_hours_end(conn, zone, today, now_ms, notice) else {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next(Some(safety_poll)),
        });
    };
    if quiet.is_some() {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next(quiet),
        });
    }
    let midnight = |conn: &Connection| {
        today
            .tomorrow()
            .ok()
            .and_then(|tomorrow| local_reminder_boundary(conn, zone, tomorrow, Time::midnight(), false))
            .filter(|time| *time > now_ms)
            .unwrap_or(safety_poll)
    };
    if reminder_budget_count(conn, today, now_ms)?.is_none_or(|count| count >= cap) {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next(Some(midnight(conn))),
        });
    }

    let verified = (unowned_enabled && settings.semantic_check_enabled).then_some(verified_target_fp).flatten();
    let unowned = if unowned_enabled {
        list_push_eligible_unowned_threads_for_target(conn, profile, now_ms, verified)
    } else {
        Vec::new()
    };
    let Some(result) = with_current_followup_settings(profile, &snapshot, || -> rusqlite::Result<_> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if data_version(&tx)? != version {
            return Ok((Vec::new(), Some(retry)));
        }
        let Some(count) = reminder_budget_count(&tx, today, now_ms)?.filter(|count| *count < cap) else {
            return Ok((Vec::new(), Some(midnight(&tx))));
        };
        super::mail_schema::ensure_reminder_notification_tables(&tx)?;
        let mut candidates: Vec<_> = unowned
            .into_iter()
            .map(|row| DueReminder {
                kind: "unowned_thread",
                key: row.thread_key,
                due_ms: row
                    .received_at
                    .saturating_add(i64::from(settings.awaiting_reply_hours) * 3_600_000),
                target: NotificationTarget {
                    account_id: row.account_id,
                    folder_id: row.folder_id,
                    message_id: Some(row.email_id),
                },
                participant: row.participant,
                subject: row.subject,
            })
            .collect();
        let mut next_manual = None;
        if notice.due_reminders_enabled {
            let (manual, deadline) = try_list_due_manual_followups(&tx, now_ms)?;
            next_manual = deadline;
            candidates.extend(manual.into_iter().map(|row| DueReminder {
                kind: if row.sent {
                    "sent_followup"
                } else {
                    "personal_followup"
                },
                key: row.item_key,
                due_ms: row.due_ms,
                target: NotificationTarget {
                    account_id: row.account_id,
                    folder_id: row.folder_id,
                    message_id: Some(row.email_id),
                },
                participant: row.participant,
                subject: row.subject,
            }));
            candidates.extend(snoozes.into_iter().filter_map(|(item, connected)| {
                (connected && item.due_ms <= now_ms).then_some(item)
            }));
        }
        let (eligible, cooldown) = reserve_due_reminders(&tx, now_ms, today, count, candidates)?;
        let next_due = if !eligible.is_empty() && count + 1 == cap {
            Some(midnight(&tx))
        } else {
            let next_unowned = if unowned_enabled {
                let await_ms = i64::from(settings.awaiting_reply_hours) * 3_600_000;
                Some(next_unowned_deadline(&tx, now_ms, await_ms)?.unwrap_or(safety_poll))
            } else {
                None
            };
            [next_manual, cooldown, next_unowned]
                .into_iter()
                .flatten()
                .min()
        };
        tx.commit()?;
        Ok((eligible, next_due))
    }) else {
        return Ok(ReminderPassDbOutcome {
            woke_accounts,
            eligible: Vec::new(),
            next_wake: next(Some(retry)),
        });
    };
    let (eligible, next_due) = result?;
    Ok(ReminderPassDbOutcome {
        woke_accounts,
        eligible,
        next_wake: next(next_due),
    })
}

fn dispatch_reminder_pass_side_effects<E: PlatformEffects>(
    core: &LiveCore<E>,
    outcome: ReminderPassDbOutcome,
) -> Option<i64> {
    if !outcome.woke_accounts.is_empty() {
        for account in &outcome.woke_accounts {
            core.emit_post_commit_domain_mutation(DomainMutation::FoldersChanged {
                account_id: account.clone(),
            });
        }
        core.with_session(|session| {
            let _ = session.broadcast("mail:accountsUpdated", json!({ "source": "local" }));
            for account in &outcome.woke_accounts {
                let _ = session.broadcast("mail:emailsUpdated", json!({ "accountId": account }));
            }
        });
        core.notify_event_wake();
    }
    if let Some(lead) = outcome.eligible.iter().min_by_key(|item| {
        (
            item.kind == "unowned_thread",
            item.due_ms,
            item.kind,
            &item.target.account_id,
            &item.key,
        )
    }) {
        if let Ok(store) = core.read_settings_store() {
            if store["mailNotificationsEnabled"] == true {
                let (title, body) = format_reminder_notification(
                    store["mailNotificationPreview"]
                        .as_str()
                        .unwrap_or("hidden"),
                    lead,
                    outcome.eligible.len(),
                );
                show_mail_notification(core, lead.target.clone(), title, body, None);
            }
        }
    }
    outcome.next_wake
}

fn process_due_reminder_notifications<E: PlatformEffects>(core: &LiveCore<E>) -> Option<u64> {
    // The calendar helper uses the system zoneinfo on Unix. Windows supplies its clock via SQLite.
    let zone = (!cfg!(windows)).then(local_timezone);
    process_due_reminder_notifications_at(core, Timestamp::now(), zone.as_ref(), || {
        morrow_ai_assistant::verified_followup_target_fp(&CoreSpokeHost::new(core, WindowKey::Main))
    })
}

pub(super) fn process_due_reminder_notifications_at<E: PlatformEffects>(
    core: &LiveCore<E>,
    now: Timestamp,
    zone: Option<&TimeZone>,
    verify_target: impl Fn() -> Option<String>,
) -> Option<u64> {
    core.admit_unless_quiescent().ok()?;
    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    let now_ms = now.as_millisecond();
    let notifications_enabled_preflight = core
        .read_settings_store()
        .ok()
        .is_some_and(|store| store["mailNotificationsEnabled"] == true)
        && core.with_state(|state| {
            state.last_notification_status != Some(NotificationStatusState::StorageError)
        })
        && core.with_effects(|effects| effects.mail_notifications_supported());
    let verified_target_fp = if notifications_enabled_preflight {
        let snapshot = morrow_compose_reply::followup_settings_snapshot(&core.directory);
        let notice = &snapshot.0.proactive_notifications;
        let unowned_enabled = notice.unowned_threads_enabled && snapshot.0.proactive_enabled;
        if notice.daily_cap > 0 && unowned_enabled && snapshot.0.semantic_check_enabled {
            verify_target()
        } else {
            None
        }
    } else {
        None
    };

    if let Some(engine) = core.mail_db_engine() {
        let since = core.with_state(|state| state.last_snooze_check_ms);
        let profile_owned = core.directory.clone();
        let zone_owned = zone.cloned();
        let verified_owned = verified_target_fp.clone();
        let res = engine.write_raw(WritePriority::Background, move |conn| {
            Ok(run_due_reminder_pass_on_conn(
                &profile_owned,
                conn,
                now,
                zone_owned.as_ref(),
                since,
                notifications_enabled_preflight,
                verified_owned.as_deref(),
            ))
        });
        return match res {
            Ok(Ok(outcome)) => {
                core.with_state(|state| state.last_snooze_check_ms = Some(now_ms));
                let wake = dispatch_reminder_pass_side_effects(core, outcome);
                wake.and_then(|ms| u64::try_from(ms).ok())
            }
            Ok(Err(rusqlite::Error::SqliteFailure(error, _)))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                u64::try_from(now.as_millisecond().saturating_add(1_000)).ok()
            }
            Err(err) if err.code == "storage_busy" => {
                u64::try_from(now.as_millisecond().saturating_add(1_000)).ok()
            }
            Ok(Err(_)) | Err(_) => {
                core.with_state(|state| {
                    state.last_notification_status = Some(NotificationStatusState::StorageError)
                });
                None
            }
        };
    }
    if core.live_sqlite {
        return None;
    }

    let open_file = |dir: &Path, name: &str| {
        core.with_effects(|effects| effects.open_regular_profile_file(dir, name))
    };
    let result = match db::open_mail_db_rw_with_mode_and_opener(
        &open_file,
        &core.directory,
        core.sidecar_mode,
        true,
        true,
    ) {
        Ok(None) if !core.directory.join(super::MAIL_DB).exists() => return None,
        Ok(Some(mut conn)) => {
            let since = core.with_state(|state| state.last_snooze_check_ms);
            core.release_cached_db_for_write();
            run_due_reminder_pass_on_conn(
                &core.directory,
                &mut conn,
                now,
                zone,
                since,
                notifications_enabled_preflight,
                verified_target_fp.as_deref(),
            )
        }
        _ => Err(rusqlite::Error::InvalidQuery),
    };
    match result {
        Ok(outcome) => {
            core.with_state(|state| state.last_snooze_check_ms = Some(now_ms));
            let wake = dispatch_reminder_pass_side_effects(core, outcome);
            wake.and_then(|ms| u64::try_from(ms).ok())
        }
        Err(rusqlite::Error::SqliteFailure(error, _))
            if matches!(
                error.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            u64::try_from(now.as_millisecond().saturating_add(1_000)).ok()
        }
        Err(_) => {
            core.with_state(|state| {
                state.last_notification_status = Some(NotificationStatusState::StorageError)
            });
            None
        }
    }
}

pub(crate) fn record_notification_delivery_result<E: PlatformEffects>(
    core: &LiveCore<E>,
    ok: bool,
    unsupported: bool,
) {
    core.with_state(|state| {
        if state.last_notification_status != Some(NotificationStatusState::StorageError) {
            state.last_notification_status = Some(if ok {
                NotificationStatusState::Ready
            } else if unsupported {
                NotificationStatusState::Unsupported
            } else {
                NotificationStatusState::Failed
            });
        }
    });
}

pub(crate) fn activate_notification_by_id<E: PlatformEffects>(
    core: &LiveCore<E>,
    notification_id: &str,
) -> bool {
    let retained = core.with_state(|state| {
        state
            .notification_targets
            .iter()
            .find(|(id, _)| id == notification_id)
            .map(|(_, target)| target.clone())
    });
    let Some(mut target) = retained else {
        return false;
    };
    let validated = core.with_optional_mail_db(|cached_opt| {
        let cached = cached_opt?;
        let acct_exists: bool = cached
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM accounts WHERE id = ?1)",
                [&target.account_id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !acct_exists {
            return None;
        }
        if let Some(ref msg_id) = target.message_id {
            let current_folder: Option<String> = cached
                .conn
                .query_row(
                    "SELECT folder_path FROM messages
                     WHERE id = ?1 AND account_id = ?2
                       AND COALESCE(is_draft, 0) = 0
                       AND COALESCE(draft_pending, 0) = 0
                     LIMIT 1",
                    params![msg_id, target.account_id],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            match current_folder {
                Some(folder) => {
                    let lower = folder.to_ascii_lowercase();
                    if lower.contains("trash") || lower.contains("deleted") {
                        target.message_id = None;
                    } else {
                        target.folder_id = folder;
                    }
                }
                None => {
                    target.message_id = None;
                }
            }
        }
        Some(target)
    });
    let Some(validated_target) = validated else {
        return false;
    };
    core.with_state(|state| {
        state.pending_notification_target = Some(validated_target);
    });
    core.with_session(|session| {
        let _ = session.broadcast("mail:notificationClicked", json!({}));
    });
    core.notify_event_wake();
    true
}

struct SyncableAccountInfo {
    id: String,
    imap_host: String,
    mail_transport: String,
    needs_auth: bool,
    folders: Vec<String>,
}

fn read_syncable_accounts_and_folders<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> Vec<SyncableAccountInfo> {
    read_syncable_accounts_and_folders_checked(core).unwrap_or_default()
}

fn read_syncable_accounts_and_folders_checked<E: PlatformEffects>(
    core: &LiveCore<E>,
) -> Option<Vec<SyncableAccountInfo>> {
    let raw_accounts = core.with_optional_mail_db(|cached_opt| {
            let Some(cached) = cached_opt else {
                if core.live_sqlite && core.directory.join(super::MAIL_DB).exists() {
                    return None;
                }
                return Some(Vec::new());
            };
            if !db::has_table(&cached.conn, "accounts") {
                return Some(Vec::new());
            }
            let accts = morrow_mail_engine::storage::list_accounts(&cached.conn);
            Some(
                accts
                    .into_iter()
                    .map(|acct| {
                        let needs_auth = acct.auth_error.as_deref().is_some_and(|s| !s.is_empty());
                        let mut folders: Vec<String> =
                            morrow_mail_engine::storage::folders_for(&cached.conn, &acct.id)
                                .into_iter()
                                .map(|f| f.path)
                                .filter(|p| !p.starts_with("__morrow_"))
                                .collect();
                        if folders.is_empty() {
                            folders.push("INBOX".to_owned());
                        }
                        (
                            acct.id,
                            acct.imap_host,
                            acct.mail_transport,
                            needs_auth,
                            folders,
                        )
                    })
                    .map(|(id, host, tr, na, folders)| (id, host, tr, na, folders.join("\n")))
                    .collect(),
            )
        });
    let raw_accounts = raw_accounts?;
    let overrides = morrow_mail_engine::transport::TestLoopbackEndpoints::from_env();
    Some(
        raw_accounts
            .into_iter()
            .filter_map(
                |(id, imap_host, mail_transport, needs_auth, folders_joined)| {
                    let has_creds = if mail_transport == "gmail_api" {
                        core.with_effects(|effects| {
                            effects
                                .read_secret(&format!("oauth:imap:{id}"))
                                .ok()
                                .flatten()
                                .is_some()
                                || effects.read_secret(&id).ok().flatten().is_some()
                        })
                    } else {
                        let has_host = !imap_host.trim().is_empty() || overrides.imap_port.is_some();
                        let has_secret = core.with_effects(|effects| {
                            effects.read_secret(&id).ok().flatten().is_some()
                                || effects
                                    .read_secret(&format!("oauth:imap:{id}"))
                                    .ok()
                                    .flatten()
                                    .is_some()
                        });
                        has_host && has_secret
                    };
                    if !has_creds {
                        return None;
                    }
                    let folders: Vec<String> = folders_joined
                        .split('\n')
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    Some(SyncableAccountInfo {
                        id,
                        imap_host,
                        mail_transport,
                        needs_auth,
                        folders,
                    })
                },
            )
            .collect(),
    )
}

const BG_BODY_BATCH_MAX: usize = 8;
const BG_FIRST_SCREEN_WARMUP_BATCH_MAX: usize = 4;
const BG_SCOPE_WARMUP_DEBOUNCE_MS: u64 = 400;
const BG_SCOPE_WARMUP_LOOKAHEAD: usize = 20;
const BG_BODY_BATCH_DELAY_MS: u64 = 2_500;
const BG_BODY_BATCH_DELAY_LOOPBACK_MS: u64 = 25;
const BG_BODY_TRANSIENT_COOLDOWN_MS: u64 = 60_000;
const BG_BODY_FAILURE_CACHE_CAP: usize = 512;

type ScopeWarmupKey = (usize, std::path::PathBuf, String);

static BG_SCOPE_WARMUP_MS: std::sync::LazyLock<std::sync::Mutex<HashMap<ScopeWarmupKey, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn scope_warmup_key<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) -> ScopeWarmupKey {
    (
        std::sync::Arc::as_ptr(&core.state) as usize,
        core.directory.clone(),
        account_id.to_owned(),
    )
}

fn claim_scope_warmup_debounce<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    now_ms: u64,
) -> bool {
    let key = scope_warmup_key(core, account_id);
    let mut map = BG_SCOPE_WARMUP_MS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if let Some(&last_ms) = map.get(&key) {
        if now_ms.saturating_sub(last_ms) < BG_SCOPE_WARMUP_DEBOUNCE_MS {
            return false;
        }
    }
    map.insert(key, now_ms);
    true
}

fn clear_scope_warmup_debounce<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) {
    let key = scope_warmup_key(core, account_id);
    let mut map = BG_SCOPE_WARMUP_MS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.remove(&key);
}

#[derive(Default)]
struct BgAccountCancelState {
    generation: u64,
    removing: usize,
}

static BG_ACCOUNT_CANCELS: std::sync::LazyLock<
    std::sync::Mutex<HashMap<(usize, String), BgAccountCancelState>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

struct BgAccountRemovalGuard {
    key: (usize, String),
}

impl Drop for BgAccountRemovalGuard {
    fn drop(&mut self) {
        let mut map = BG_ACCOUNT_CANCELS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = map.get_mut(&self.key) {
            entry.removing = entry.removing.saturating_sub(1);
        }
    }
}

fn bg_account_cancel_key<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
) -> (usize, String) {
    (
        std::sync::Arc::as_ptr(&core.state) as usize,
        account_id.to_owned(),
    )
}

fn begin_bg_account_removal<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
) -> BgAccountRemovalGuard {
    let key = bg_account_cancel_key(core, account_id);
    {
        let mut map = BG_ACCOUNT_CANCELS
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let entry = map.entry(key.clone()).or_default();
        entry.generation = entry.generation.saturating_add(1);
        entry.removing = entry.removing.saturating_add(1);
    }
    BgAccountRemovalGuard { key }
}

fn bump_bg_account_cancellation<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) {
    let key = bg_account_cancel_key(core, account_id);
    let mut map = BG_ACCOUNT_CANCELS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let entry = map.entry(key).or_default();
    entry.generation = entry.generation.saturating_add(1);
}

fn bg_account_generation<E: PlatformEffects>(core: &LiveCore<E>, account_id: &str) -> u64 {
    let key = bg_account_cancel_key(core, account_id);
    let map = BG_ACCOUNT_CANCELS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.get(&key).map_or(0, |entry| entry.generation)
}

fn is_bg_account_cancelled<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    started_gen: u64,
) -> bool {
    let key = bg_account_cancel_key(core, account_id);
    let map = BG_ACCOUNT_CANCELS
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.get(&key)
        .is_some_and(|entry| entry.removing > 0 || entry.generation != started_gen)
}

fn prune_and_insert_transient_body_failure(
    map: &mut HashMap<String, u64>,
    email_id: String,
    until_ms: u64,
    now_ms: u64,
) {
    map.retain(|_, ts| *ts > now_ms);
    while map.len() >= BG_BODY_FAILURE_CACHE_CAP && !map.contains_key(&email_id) {
        let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, ts)| **ts)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.remove(&oldest_key);
    }
    map.insert(email_id, until_ms);
}

fn earliest_active_body_cooldown_ms(map: &HashMap<String, u64>, now_ms: u64) -> Option<u64> {
    map.values().copied().filter(|&ts| ts > now_ms).min()
}

fn priority_body_sql_exclude_folder_segments(col_expr: &str) -> String {
    const NAMES: &[&str] = &[
        "trash",
        "deleted items",
        "deleted messages",
        "spam",
        "junk",
        "junk email",
        "junk e-mail",
        "draft",
        "drafts",
    ];
    let mut parts = Vec::with_capacity(NAMES.len());
    for name in NAMES {
        parts.push(format!(
            "(lower(trim({col_expr})) != '{name}' \
              AND lower(trim({col_expr})) NOT LIKE '%/{name}' \
              AND lower(trim({col_expr})) NOT LIKE '%.{name}' \
              AND lower(trim({col_expr})) NOT LIKE '%\\{name}')"
        ));
    }
    parts.join(" AND ")
}

pub(crate) fn is_priority_body_fill_eligible(
    conn: &rusqlite::Connection,
    account_id: &str,
    message_id: &str,
) -> bool {
    let table_exists = |name: &str| -> bool {
        conn.query_row(
            "SELECT 1 FROM main.sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
            [name],
            |_| Ok(()),
        )
        .is_ok()
    };
    let table_cols = |table: &str| -> std::collections::HashSet<String> {
        let mut set = std::collections::HashSet::new();
        if let Ok(mut stmt) = conn.prepare(&format!("PRAGMA main.table_info({table})")) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
                for col in rows.flatten() {
                    set.insert(col);
                }
            }
        }
        set
    };
    if !table_exists("messages") {
        return false;
    }
    let msg_cols = table_cols("messages");
    if !msg_cols.contains("body_complete") {
        return false;
    }
    let has_folder_path = msg_cols.contains("folder_path");
    let has_is_draft = msg_cols.contains("is_draft");
    let has_draft_pending = msg_cols.contains("draft_pending");
    let has_retry_blocked = msg_cols.contains("body_retry_blocked");
    let has_uid = msg_cols.contains("uid");
    let has_gmail_id = msg_cols.contains("gmail_id");

    let has_folders = has_folder_path && table_exists("folders");
    let folder_cols = if has_folders {
        table_cols("folders")
    } else {
        std::collections::HashSet::new()
    };
    let has_folder_well_known = has_folders && folder_cols.contains("well_known");
    let has_folder_provider_id = has_folders && folder_cols.contains("provider_id");
    let has_gmail_messages = has_gmail_id && table_exists("gmail_messages");

    let mut conds = vec![
        "m.account_id = ?1".to_owned(),
        "m.id = ?2".to_owned(),
        "COALESCE(m.body_complete, 0) = 0".to_owned(),
    ];
    if has_is_draft {
        conds.push("COALESCE(m.is_draft, 0) = 0".to_owned());
    }
    if has_draft_pending {
        conds.push("COALESCE(m.draft_pending, 0) = 0".to_owned());
    }
    if has_retry_blocked {
        conds.push("COALESCE(m.body_retry_blocked, 0) = 0".to_owned());
    }
    match (has_uid, has_gmail_id) {
        (true, true) => conds.push(
            "(COALESCE(m.uid, 0) > 0 OR COALESCE(trim(m.gmail_id), '') != '')".to_owned(),
        ),
        (true, false) => conds.push("COALESCE(m.uid, 0) > 0".to_owned()),
        (false, true) => conds.push("COALESCE(trim(m.gmail_id), '') != ''".to_owned()),
        (false, false) => return false,
    }
    if has_folder_path {
        conds.push("m.folder_path NOT LIKE '__morrow_%'".to_owned());
        conds.push("m.folder_path COLLATE BINARY != '__search__'".to_owned());
        conds.push(priority_body_sql_exclude_folder_segments("m.folder_path"));
    }
    if has_folder_well_known {
        conds.push(
            "lower(replace(replace(replace(COALESCE(f.well_known, ''), '-', ''), '_', ''), ' ', '')) \
             NOT IN ('trash', 'deleteditems', 'junk', 'junkemail', 'spam', 'draft', 'drafts')"
                .to_owned(),
        );
    }
    if has_folder_provider_id {
        conds.push(priority_body_sql_exclude_folder_segments(
            "COALESCE(f.provider_id, '')",
        ));
    }
    if has_gmail_messages {
        conds.push(
            "(CASE WHEN m.gmail_id IS NOT NULL AND m.gmail_id != '' THEN NOT EXISTS (\
                SELECT 1 FROM main.gmail_messages gm \
                WHERE gm.account_id COLLATE BINARY = m.account_id \
                  AND gm.provider_id COLLATE BINARY = m.gmail_id \
                  AND json_valid(gm.labels_json) \
                  AND json_type(gm.labels_json) = 'array' \
                  AND ((instr(gm.labels_json, 'TRASH') > 0 \
                     OR instr(gm.labels_json, 'SPAM') > 0 \
                     OR instr(gm.labels_json, char(92)) > 0) \
                    AND EXISTS (SELECT 1 FROM json_each(gm.labels_json) jl WHERE jl.value IN ('TRASH', 'SPAM')))\
             ) ELSE 1 END)"
                .to_owned(),
        );
    }
    let join_sql = if has_folders {
        "LEFT JOIN main.folders f ON f.account_id COLLATE BINARY = m.account_id AND f.path COLLATE BINARY = m.folder_path"
    } else {
        ""
    };
    let sql = format!(
        "SELECT 1 FROM main.messages m {join_sql} WHERE {} LIMIT 1",
        conds.join(" AND ")
    );
    conn.query_row(&sql, [account_id, message_id], |_| Ok(()))
        .is_ok()
}

fn run_background_body_fill_batch<E: PlatformEffects, F: Fn() -> bool>(
    core: &LiveCore<E>,
    account_id: &str,
    open_folder: Option<&str>,
    should_yield: &F,
    started_gen: u64,
    max_batch: usize,
) {
    let now_body_ms = now_epoch_ms();
    let is_cancelled = || is_bg_account_cancelled(core, account_id, started_gen);
    let effective_yield = || should_yield() || is_cancelled();
    if is_cancelled() {
        return;
    }
    let overrides = TestLoopbackEndpoints::from_env();
    let is_loopback_gmail = overrides
        .gmail_port
        .or(overrides.api_port)
        .or(overrides.token_port)
        .is_some();
    let is_loopback_imap = overrides.imap_port.is_some();
    let batch_delay_ms = if is_loopback_gmail || is_loopback_imap {
        BG_BODY_BATCH_DELAY_LOOPBACK_MS
    } else {
        BG_BODY_BATCH_DELAY_MS
    };
    let horizon_days = core
        .read_settings_store()
        .ok()
        .and_then(|store| store["syncHorizonDays"].as_u64())
        .unwrap_or(0);
    let horizon_now_ms = overrides
        .now_ms
        .unwrap_or_else(|| i64::try_from(now_body_ms).unwrap_or(i64::MAX));

    let (cooldown_map, priority_candidates) = core.with_state(|state| {
        let Some(entry) = state.bg_accounts.get_mut(account_id) else {
            return (HashMap::new(), Vec::new());
        };
        entry
            .transient_body_failures
            .retain(|_, ts| *ts > now_body_ms);
        let priority: Vec<String> = entry
            .priority_body_fill_ids
            .iter()
            .take(super::MAX_NEIGHBOR_PREFETCH_SLOTS)
            .cloned()
            .collect();
        (entry.transient_body_failures.clone(), priority)
    });

    let (account_exists, mut selection, stale_priority_ids, matched_priority_ids) =
        core.with_slow_optional_mail_db(|cached_opt| {
            cached_opt.map_or_else(
                || {
                    (
                        false,
                        db::BackgroundBodyCandidateSelection {
                            candidates: Vec::new(),
                            has_more_eligible: false,
                            earliest_cooldown_until_ms: None,
                        },
                        Vec::new(),
                        Vec::new(),
                    )
                },
                |c| {
                    let exists =
                        morrow_mail_engine::storage::account_by_id(&c.conn, account_id).is_some();
                    if !exists {
                        return (
                            false,
                            db::BackgroundBodyCandidateSelection {
                                candidates: Vec::new(),
                                has_more_eligible: false,
                                earliest_cooldown_until_ms: None,
                            },
                            Vec::new(),
                            Vec::new(),
                        );
                    }
                    let mut validated_priority =
                        Vec::with_capacity(super::MAX_NEIGHBOR_PREFETCH_SLOTS);
                    let mut stale_priority = Vec::new();
                    for id in &priority_candidates {
                        if cooldown_map.get(id).is_some_and(|&ts| ts > now_body_ms) {
                            continue;
                        }
                        let eligible = is_priority_body_fill_eligible(&c.conn, account_id, id);
                        if eligible {
                            if !validated_priority.contains(id)
                                && validated_priority.len() < super::MAX_NEIGHBOR_PREFETCH_SLOTS
                            {
                                validated_priority.push(id.clone());
                            }
                        } else {
                            stale_priority.push(id.clone());
                        }
                    }
                    let mut sel = db::select_background_body_candidates(
                        &c.conn,
                        &db::BackgroundBodyCandidateQuery {
                            account_id,
                            open_folder,
                            horizon_days,
                            horizon_now_ms,
                            cooldown_now_ms: now_body_ms,
                            cooldown_map: &cooldown_map,
                            max_batch,
                        },
                    );
                    if !validated_priority.is_empty() {
                        let effective_cap = max_batch.max(validated_priority.len());
                        let mut merged = Vec::with_capacity(effective_cap);
                        for id in &validated_priority {
                            merged.push(id.clone());
                        }
                        for id in sel.candidates {
                            if merged.len() >= effective_cap {
                                sel.has_more_eligible = true;
                                break;
                            }
                            if !merged.contains(&id) {
                                merged.push(id);
                            }
                        }
                        sel.candidates = merged;
                    }
                    (true, sel, stale_priority, validated_priority)
                },
            )
        });

    if !stale_priority_ids.is_empty() {
        core.with_state(|state| {
            if let Some(entry) = state.bg_accounts.get_mut(account_id) {
                entry
                    .priority_body_fill_ids
                    .retain(|id| !stale_priority_ids.contains(id));
            }
        });
    }

    if !account_exists || is_cancelled() {
        return;
    }

    if selection.candidates.is_empty() {
        core.with_state(|state| {
            if is_cancelled() {
                state.bg_accounts.remove(account_id);
                return;
            }
            let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
            let cd = selection.earliest_cooldown_until_ms.or_else(|| {
                earliest_active_body_cooldown_ms(&entry.transient_body_failures, now_body_ms)
            });
            if let Some(wake_ts) = cd {
                entry.body_caught_up = false;
                entry.next_body_fill_at_ms = wake_ts;
            } else {
                entry.body_caught_up = true;
                entry.next_body_fill_at_ms = 0;
            }
        });
        return;
    }

    if effective_yield() {
        core.with_state(|state| {
            if is_cancelled() {
                state.bg_accounts.remove(account_id);
                return;
            }
            let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
            entry.body_caught_up = false;
            entry.next_body_fill_at_ms = now_body_ms.saturating_add(batch_delay_ms);
        });
        return;
    }

    let Ok(_qos_permit) = core.app_runtime.try_acquire_lane(QoSLane::BackgroundSync) else {
        core.with_state(|state| {
            if is_cancelled() {
                state.bg_accounts.remove(account_id);
                return;
            }
            let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
            entry.body_caught_up = false;
            entry.next_body_fill_at_ms = now_body_ms.saturating_add(batch_delay_ms);
        });
        return;
    };

    if !matched_priority_ids.is_empty() {
        core.with_state(|state| {
            if let Some(entry) = state.bg_accounts.get_mut(account_id) {
                entry
                    .priority_body_fill_ids
                    .retain(|id| !matched_priority_ids.contains(id));
            }
        });
    }
    let _ = &mut selection;

    let token = core.with_state(|state| {
        state
            .body_progress
            .queue(account_id.to_owned(), "overnight", 0)
    });
    core.with_state(|state| state.body_progress.start(token));
    let start_snap = build_body_progress_snapshot(core);
    core.with_session(|session| {
        if !is_cancelled() {
            let _ = session.broadcast("mail:bodySyncStatus", start_snap);
        }
    });
    core.notify_event_wake();
    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    core.release_cached_db_for_write();

    let opts = BodyFetchOptions {
        max_bytes: 3 * 1024 * 1024,
        cache_ordinary_attachments: false,
        gmail_read_spacing_ms: if is_loopback_gmail { 0 } else { 200 },
        imap_item_spacing_ms: if is_loopback_imap { 0 } else { 100 },
        explicit_retry: false,
    };
    let mut host = CoreSpokeHost::new(core, WindowKey::Main);
    let batch_res =
        fetch_full_email_bodies_batch(&mut host, account_id, &selection.candidates, opts, || {
            effective_yield()
        });
    core.release_cached_db_for_write();

    let finished_ms = now_epoch_ms();
    let now_i64 = i64::try_from(finished_ms).unwrap_or(i64::MAX);
    let account_still_active = !is_cancelled()
        && core.with_slow_optional_mail_db(|cached_opt| {
            cached_opt.is_some_and(|c| {
                morrow_mail_engine::storage::account_by_id(&c.conn, account_id).is_some()
            })
        });
    if !account_still_active {
        core.with_state(|state| {
            state
                .body_progress
                .finish(token, "", None, now_i64, |_, _, _| false);
            state.bg_accounts.remove(account_id);
        });
        let done_snap = build_body_progress_snapshot(core);
        core.with_session(|session| {
            let _ = session.broadcast("mail:bodySyncStatus", done_snap);
        });
        core.notify_event_wake();
        return;
    }

    let mut broadcast_accounts_updated = false;
    match batch_res {
        Ok(outcomes) => {
            let mut completed_ids = Vec::new();
            let mut transient_ids = Vec::new();
            let mut gone_or_changed_ids = Vec::new();
            let mut hit_rate_limit = false;
            let mut hit_needs_auth = false;
            let mut had_source_limit = false;
            let mut last_incomplete: Option<BodyIdentity> = None;
            let outcome_count = outcomes.len();

            for item in outcomes {
                match item.status {
                    BodyBatchStatus::Completed => completed_ids.push(item.email_id),
                    BodyBatchStatus::SourceLimited => had_source_limit = true,
                    BodyBatchStatus::MalformedIncomplete => {
                        last_incomplete = Some(BodyIdentity {
                            id: item.email_id,
                            folder_path: item.folder_path,
                            uid: item.uid,
                            uid_validity: item.uid_validity,
                            gmail_id: item.gmail_id,
                        });
                    }
                    BodyBatchStatus::RateLimited => hit_rate_limit = true,
                    BodyBatchStatus::NeedsAuth => hit_needs_auth = true,
                    BodyBatchStatus::GoneOrChanged => gone_or_changed_ids.push(item.email_id),
                    BodyBatchStatus::TransientError(_) => transient_ids.push(item.email_id),
                }
            }

            if hit_needs_auth {
                broadcast_accounts_updated = true;
            }

            if !completed_ids.is_empty() && !is_cancelled() {
                index_completed_bodies_fts(core, &completed_ids);
                core.emit_post_commit_domain_mutation(DomainMutation::MessagesUpserted {
                    account_id: account_id.to_owned(),
                    folder: None,
                    message_ids: completed_ids.clone(),
                });
                core.with_session(|session| {
                    if is_cancelled() {
                        return;
                    }
                    for email_id in &completed_ids {
                        let _ = session.broadcast(
                            "mail:bodyUpdated",
                            json!({
                                "emailId": email_id,
                                "accountId": account_id,
                                "bodyComplete": true,
                                "hasBody": true,
                                "bodyWarning": "",
                                "bodyVersion": now_i64,
                            }),
                        );
                    }
                });
            }

            let incomplete_valid = !is_cancelled()
                && last_incomplete.as_ref().is_some_and(|identity| {
                    core.with_slow_optional_mail_db(|cached_opt| {
                        cached_opt.is_some_and(|c| {
                            db::validate_incomplete_body_identity(&c.conn, account_id, identity)
                        })
                    })
                });
            let (finish_tag, finish_identity): (&str, Option<BodyIdentity>) = if hit_rate_limit {
                ("rate-limit", None)
            } else if hit_needs_auth {
                ("", None)
            } else if let Some(id) = last_incomplete {
                ("incomplete", incomplete_valid.then_some(id))
            } else if had_source_limit && completed_ids.is_empty() && transient_ids.is_empty() {
                ("source-limit", None)
            } else if !transient_ids.is_empty() && completed_ids.is_empty() {
                ("download-failed", None)
            } else if !completed_ids.is_empty() || had_source_limit {
                if had_source_limit {
                    ("source-limit", None)
                } else {
                    ("done", None)
                }
            } else {
                ("", None)
            };

            let preempted_or_stopped_early = outcome_count < selection.candidates.len();
            let yielded_after = effective_yield();
            core.with_state(|state| {
                if is_cancelled() {
                    state
                        .body_progress
                        .finish(token, "", None, now_i64, |_, _, _| false);
                    state.bg_accounts.remove(account_id);
                    return;
                }
                let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
                for id in transient_ids.into_iter().chain(gone_or_changed_ids) {
                    prune_and_insert_transient_body_failure(
                        &mut entry.transient_body_failures,
                        id,
                        finished_ms.saturating_add(BG_BODY_TRANSIENT_COOLDOWN_MS),
                        finished_ms,
                    );
                }
                if hit_rate_limit {
                    entry.healthy = false;
                    entry.paused_until_ms =
                        finished_ms.saturating_add(morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS);
                    entry.body_caught_up = false;
                    entry.next_body_fill_at_ms = entry.paused_until_ms;
                } else if hit_needs_auth {
                    entry.healthy = false;
                    entry.needs_auth = true;
                    entry.body_caught_up = false;
                } else if selection.has_more_eligible || preempted_or_stopped_early || yielded_after
                {
                    entry.body_caught_up = false;
                    entry.next_body_fill_at_ms = finished_ms.saturating_add(batch_delay_ms);
                } else if let Some(cd_wake) = selection.earliest_cooldown_until_ms.or_else(|| {
                    earliest_active_body_cooldown_ms(&entry.transient_body_failures, finished_ms)
                }) {
                    entry.body_caught_up = false;
                    entry.next_body_fill_at_ms = cd_wake;
                } else {
                    entry.body_caught_up = true;
                    entry.next_body_fill_at_ms = 0;
                }
                state.body_progress.finish(
                    token,
                    finish_tag,
                    finish_identity,
                    now_i64,
                    |_, _, _| incomplete_valid,
                );
            });
        }
        Err(err) => {
            let err_code = err["value"]["error"]["code"].as_str().unwrap_or("");
            let err_msg = err["value"]["error"]["message"].as_str().unwrap_or("");
            let rate_limited = is_rate_limit_sync_error(err_code, err_msg);
            let needs_auth = matches!(
                err_code,
                "needs_auth" | "auth" | "scope_missing" | "google_client_changed"
            );
            if needs_auth {
                broadcast_accounts_updated = true;
            }
            let offline = err_code == "offline";
            let finish_tag = if rate_limited {
                "rate-limit"
            } else if offline || needs_auth {
                ""
            } else {
                "download-failed"
            };
            core.with_state(|state| {
                if is_cancelled() {
                    state
                        .body_progress
                        .finish(token, "", None, now_i64, |_, _, _| false);
                    state.bg_accounts.remove(account_id);
                    return;
                }
                let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
                if rate_limited {
                    entry.healthy = false;
                    entry.paused_until_ms =
                        finished_ms.saturating_add(morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS);
                    entry.body_caught_up = false;
                    entry.next_body_fill_at_ms = entry.paused_until_ms;
                } else if needs_auth {
                    entry.healthy = false;
                    entry.needs_auth = true;
                    entry.body_caught_up = false;
                } else if offline {
                    entry.body_caught_up = false;
                    entry.next_body_fill_at_ms = 0;
                } else {
                    entry.body_caught_up = false;
                    entry.next_body_fill_at_ms =
                        finished_ms.saturating_add(BG_BODY_TRANSIENT_COOLDOWN_MS);
                }
                state
                    .body_progress
                    .finish(token, finish_tag, None, now_i64, |_, _, _| false);
            });
        }
    }

    if broadcast_accounts_updated && !is_cancelled() {
        if let Ok(accounts) =
            core.with_slow_mail_db(|cached| db::handle_list_accounts_with_db(&cached.conn))
        {
            core.with_session(|session| {
                if !is_cancelled() {
                    let _ = session.broadcast(
                        "mail:accountsUpdated",
                        json!({ "source": "server", "accounts": accounts }),
                    );
                }
            });
        }
    }

    let done_snap = build_body_progress_snapshot(core);
    core.with_session(|session| {
        let _ = session.broadcast("mail:bodySyncStatus", done_snap);
    });
    core.notify_event_wake();
}

const BG_SYNC_DB_RETRY_MS: u64 = 500;

fn bg_sync_stopped<E: PlatformEffects>(core: &LiveCore<E>) -> bool {
    core.bg_sync_wake
        .state
        .lock()
        .map(|g| g.stop)
        .unwrap_or(true)
}

fn bg_should_yield_global<E: PlatformEffects>(core: &LiveCore<E>) -> bool {
    bg_sync_stopped(core)
        || !morrow_mail_engine::transport::is_online()
        || core.admit_unless_quiescent().is_err()
        || core.foreground_mail_activity.load(Ordering::SeqCst) > 0
        || core.sync_coordinator.has_user_waiting("*")
}

fn bg_should_yield_for_account<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    bg_gen: u64,
) -> bool {
    bg_should_yield_global(core)
        || core.sync_coordinator.has_user_waiting(account_id)
        || is_bg_account_cancelled(core, account_id, bg_gen)
}

fn persist_bg_folder_poll_progress<E: PlatformEffects>(
    core: &LiveCore<E>,
    acct: &SyncableAccountInfo,
    bg_gen: u64,
    initial_cursor: usize,
    order_len: usize,
    visited: usize,
) {
    let after_folder_ms = now_epoch_ms();
    let next_cursor = if acct.folders.is_empty() {
        0
    } else if visited >= order_len {
        (initial_cursor + 1) % acct.folders.len()
    } else {
        (initial_cursor + visited) % acct.folders.len()
    };
    let still_exists =
        !is_bg_account_cancelled(core, &acct.id, bg_gen) && mail_account_exists(core, &acct.id);
    core.with_state(|state| {
        if !still_exists || is_bg_account_cancelled(core, &acct.id, bg_gen) {
            purge_removed_account_sync_state(state, &acct.id);
            return;
        }
        let entry = state.bg_accounts.entry(acct.id.clone()).or_default();
        entry.last_poll_at_ms = after_folder_ms;
        entry.folder_cursor = next_cursor;
    });
}

fn compute_bg_account_next_wake<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    bg_gen: u64,
    folder_due: bool,
    had_error: bool,
) -> Option<u64> {
    let still_exists_after =
        !is_bg_account_cancelled(core, account_id, bg_gen) && mail_account_exists(core, account_id);
    let finished_ms = now_epoch_ms();
    core.with_state(|state| {
        if !still_exists_after || is_bg_account_cancelled(core, account_id, bg_gen) {
            purge_removed_account_sync_state(state, account_id);
            return None;
        }
        let entry = state.bg_accounts.entry(account_id.to_owned()).or_default();
        if entry.needs_auth {
            None
        } else if entry.paused_until_ms > finished_ms {
            Some(entry.paused_until_ms)
        } else if folder_due && had_error && entry.backoff_until_ms > finished_ms {
            Some(entry.backoff_until_ms)
        } else {
            let mut wake = entry
                .last_poll_at_ms
                .saturating_add(morrow_mail_engine::idle::SAFETY_POLL_MS);
            if !entry.body_caught_up {
                wake = wake.min(entry.next_body_fill_at_ms.max(finished_ms));
            }
            Some(wake)
        }
    })
}

fn prepare_bg_folder_order<E: PlatformEffects>(
    core: &LiveCore<E>,
    acct: &SyncableAccountInfo,
    bg: &super::BgAccountSyncState,
    bg_gen: u64,
    open_folder: Option<&str>,
    prioritize_inbox_when_no_open: bool,
) -> Vec<String> {
    let mut order = morrow_mail_engine::idle::select_background_folder_order(
        &acct.folders,
        bg.folder_cursor,
        open_folder,
    );
    if bg.idle_requested_inbox || (prioritize_inbox_when_no_open && open_folder.is_none()) {
        if let Some(pos) = order.iter().position(|f| f.eq_ignore_ascii_case("INBOX")) {
            if pos > 0 {
                let inbox = order.remove(pos);
                order.insert(0, inbox);
            }
        }
    }
    if bg.idle_requested_inbox {
        core.with_state(|state| {
            if !is_bg_account_cancelled(core, &acct.id, bg_gen) {
                if let Some(entry) = state.bg_accounts.get_mut(&acct.id) {
                    entry.idle_requested_inbox = false;
                }
            }
        });
    }
    order
}

fn run_bg_primary_folder_and_warmup<E: PlatformEffects>(
    core: &LiveCore<E>,
    acct: &SyncableAccountInfo,
    bg_gen: u64,
    open_folder: Option<&str>,
    folder: &str,
    tick_budget: Duration,
    tick_start: std::time::Instant,
) -> (bool, bool) {
    let should_yield = || bg_should_yield_for_account(core, &acct.id, bg_gen);
    if should_yield() || !mail_account_exists(core, &acct.id) {
        return (false, false);
    }
    let elapsed = tick_start.elapsed();
    let remaining_ms = tick_budget.saturating_sub(elapsed).as_millis().max(1) as u64;
    let payload = json!({
        "accountId": acct.id,
        "folderId": folder,
        "limit": 100,
        "offset": 0,
        "background": true,
        "syncDeadlineMs": remaining_ms,
    });
    let reply = execute_sync_scope(core, &acct.id, folder, &payload, true);
    let failed = reply["value"]["success"] != true
        || reply["value"]["data"]["sync"]["state"].as_str() == Some("error")
        || reply["value"]["data"]["sync"]["state"].as_str() == Some("paused");
    if failed {
        return (true, true);
    }
    let is_primary_folder =
        folder.eq_ignore_ascii_case("INBOX") || open_folder.is_some_and(|of| of == folder);
    if is_primary_folder && !should_yield() {
        let warmup_folder = open_folder.or(Some(folder));
        let warmup_now_ms = now_epoch_ms();
        let can_warmup = !is_bg_account_cancelled(core, &acct.id, bg_gen)
            && mail_account_exists(core, &acct.id)
            && core.with_state(|state| {
                let entry = state.bg_accounts.entry(acct.id.clone()).or_default();
                !entry.needs_auth
                    && entry.paused_until_ms <= warmup_now_ms
                    && entry.backoff_until_ms <= warmup_now_ms
                    && !entry.body_caught_up
                    && warmup_now_ms >= entry.next_body_fill_at_ms
            });
        if can_warmup && !should_yield() {
            run_background_body_fill_batch(
                core,
                &acct.id,
                warmup_folder,
                &should_yield,
                bg_gen,
                BG_FIRST_SCREEN_WARMUP_BATCH_MAX,
            );
            let after_warmup_ms = now_epoch_ms();
            let stop_after_warmup = is_bg_account_cancelled(core, &acct.id, bg_gen)
                || !mail_account_exists(core, &acct.id)
                || core.with_state(|state| {
                    state.bg_accounts.get(&acct.id).is_some_and(|entry| {
                        entry.needs_auth
                            || entry.paused_until_ms > after_warmup_ms
                            || entry.backoff_until_ms > after_warmup_ms
                    })
                });
            if stop_after_warmup {
                return (true, true);
            }
        }
    }
    (true, false)
}

fn run_bg_secondary_folders<E: PlatformEffects>(
    core: &LiveCore<E>,
    acct: &SyncableAccountInfo,
    bg_gen: u64,
    folders: &[String],
    tick_budget: Duration,
    tick_start: std::time::Instant,
    visited: &mut usize,
) -> bool {
    let should_yield = || bg_should_yield_for_account(core, &acct.id, bg_gen);
    for folder in folders {
        if should_yield() || !mail_account_exists(core, &acct.id) {
            break;
        }
        let elapsed = tick_start.elapsed();
        if *visited > 0 && elapsed >= tick_budget {
            break;
        }
        let remaining_ms = tick_budget.saturating_sub(elapsed).as_millis().max(1) as u64;
        let payload = json!({
            "accountId": acct.id,
            "folderId": folder,
            "limit": 100,
            "offset": 0,
            "background": true,
            "syncDeadlineMs": remaining_ms,
        });
        let reply = execute_sync_scope(core, &acct.id, folder, &payload, true);
        *visited += 1;
        let failed = reply["value"]["success"] != true
            || reply["value"]["data"]["sync"]["state"].as_str() == Some("error")
            || reply["value"]["data"]["sync"]["state"].as_str() == Some("paused");
        if failed {
            return true;
        }
    }
    false
}

fn run_bg_body_fill_if_due<E: PlatformEffects>(
    core: &LiveCore<E>,
    acct: &SyncableAccountInfo,
    bg_gen: u64,
    open_folder: Option<&str>,
) {
    let should_yield = || bg_should_yield_for_account(core, &acct.id, bg_gen);
    let body_check_ms = now_epoch_ms();
    let can_run_body_fill = core.with_state(|state| {
        if is_bg_account_cancelled(core, &acct.id, bg_gen) {
            state.bg_accounts.remove(&acct.id);
            return false;
        }
        let entry = state.bg_accounts.entry(acct.id.clone()).or_default();
        !entry.needs_auth
            && entry.paused_until_ms <= body_check_ms
            && entry.backoff_until_ms <= body_check_ms
            && body_check_ms >= entry.next_body_fill_at_ms
            && (!entry.priority_body_fill_ids.is_empty() || !entry.body_caught_up)
    });
    if can_run_body_fill && !should_yield() {
        run_background_body_fill_batch(
            core,
            &acct.id,
            open_folder,
            &should_yield,
            bg_gen,
            BG_BODY_BATCH_MAX,
        );
    }
}

struct DueBgAccountPlan {
    acct: SyncableAccountInfo,
    bg_gen: u64,
    bg: super::BgAccountSyncState,
    folder_due: bool,
    order: Vec<String>,
    phase1_done: bool,
    phase1_elapsed: Duration,
    visited: usize,
    had_error: bool,
    removed: bool,
    deferred: bool,
}

pub(crate) fn run_background_sync_tick<E: PlatformEffects>(core: &LiveCore<E>) -> Option<u64> {
    if !morrow_mail_engine::transport::is_online() {
        return None;
    }
    if core.admit_unless_quiescent().is_err() {
        return None;
    }
    let Some(accounts) = read_syncable_accounts_and_folders_checked(core) else {
        return Some(now_epoch_ms().saturating_add(BG_SYNC_DB_RETRY_MS));
    };
    if accounts.is_empty() {
        return None;
    }
    let now_ms = now_epoch_ms();
    let overrides = TestLoopbackEndpoints::from_env();
    let batch_delay_ms = if overrides
        .gmail_port
        .or(overrides.api_port)
        .or(overrides.token_port)
        .or(overrides.imap_port)
        .is_some()
    {
        BG_BODY_BATCH_DELAY_LOOPBACK_MS
    } else {
        BG_BODY_BATCH_DELAY_MS
    };
    let active_scope = core.with_state(|state| state.active_scope.clone());
    let mut next_wake_ms: Option<u64> = None;
    let tick_budget = Duration::from_millis(morrow_mail_engine::idle::TICK_BUDGET_MS);

    let mut due_plans = Vec::new();
    for acct in accounts {
        let bg_gen = bg_account_generation(core, &acct.id);
        if bg_sync_stopped(core) || !morrow_mail_engine::transport::is_online() {
            break;
        }
        if is_bg_account_cancelled(core, &acct.id, bg_gen) || !mail_account_exists(core, &acct.id) {
            purge_removed_account_sync_memory(core, &acct.id);
            continue;
        }
        let bg = core
            .with_state(|state| state.bg_accounts.get(&acct.id).cloned())
            .unwrap_or_default();
        if acct.needs_auth || bg.needs_auth {
            continue;
        }
        if bg.paused_until_ms > now_ms {
            next_wake_ms =
                Some(next_wake_ms.map_or(bg.paused_until_ms, |cur| cur.min(bg.paused_until_ms)));
            continue;
        }
        if bg.backoff_until_ms > now_ms {
            next_wake_ms =
                Some(next_wake_ms.map_or(bg.backoff_until_ms, |cur| cur.min(bg.backoff_until_ms)));
            continue;
        }
        let folder_due = bg.idle_requested_inbox
            || morrow_mail_engine::idle::background_poll_due(
                bg.healthy,
                bg.last_poll_at_ms,
                now_ms,
                morrow_mail_engine::idle::SAFETY_POLL_MS,
            );
        let body_due = now_ms >= bg.next_body_fill_at_ms
            && (!bg.priority_body_fill_ids.is_empty() || !bg.body_caught_up);
        if !folder_due && !body_due {
            let poll_at = bg
                .last_poll_at_ms
                .saturating_add(morrow_mail_engine::idle::SAFETY_POLL_MS);
            let wake_at = if !bg.body_caught_up || !bg.priority_body_fill_ids.is_empty() {
                poll_at.min(bg.next_body_fill_at_ms)
            } else {
                poll_at
            };
            next_wake_ms = Some(next_wake_ms.map_or(wake_at, |cur| cur.min(wake_at)));
            continue;
        }
        if !folder_due && bg_should_yield_for_account(core, &acct.id, bg_gen) {
            let soon = now_ms.saturating_add(batch_delay_ms);
            next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
            continue;
        }
        due_plans.push(DueBgAccountPlan {
            acct,
            bg_gen,
            bg,
            folder_due,
            order: Vec::new(),
            phase1_done: false,
            phase1_elapsed: Duration::ZERO,
            visited: 0,
            had_error: false,
            removed: false,
            deferred: false,
        });
    }

    let folder_due_count = due_plans.iter().filter(|plan| plan.folder_due).count();
    if folder_due_count >= 2 {
        // Phase 1: prioritize each due account's primary folder (open_folder / INBOX)
        // plus first-screen warmup before spending remaining tick budget on secondary
        // folders of the first account.
        for plan in &mut due_plans {
            if !plan.folder_due {
                continue;
            }
            if bg_sync_stopped(core) || !morrow_mail_engine::transport::is_online() {
                break;
            }
            if bg_should_yield_global(core) {
                let soon = now_epoch_ms().saturating_add(batch_delay_ms);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                break;
            }
            if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
                || !mail_account_exists(core, &plan.acct.id)
            {
                purge_removed_account_sync_memory(core, &plan.acct.id);
                plan.removed = true;
                continue;
            }
            if core.sync_coordinator.has_user_waiting(&plan.acct.id) {
                let soon = now_epoch_ms().saturating_add(batch_delay_ms);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                plan.deferred = true;
                continue;
            }
            let Some(_permit) = core.sync_coordinator.try_acquire_background(&plan.acct.id) else {
                let soon = now_epoch_ms().saturating_add(5_000);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                plan.deferred = true;
                continue;
            };
            if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
                || !mail_account_exists(core, &plan.acct.id)
            {
                purge_removed_account_sync_memory(core, &plan.acct.id);
                plan.removed = true;
                continue;
            }
            let open_folder = active_scope
                .as_ref()
                .filter(|(aid, _)| aid == &plan.acct.id)
                .map(|(_, fid)| fid.as_str());
            plan.order = prepare_bg_folder_order(
                core,
                &plan.acct,
                &plan.bg,
                plan.bg_gen,
                open_folder,
                true,
            );
            let phase1_start = std::time::Instant::now();
            if let Some(primary_folder) = plan.order.first() {
                let (ran, failed) = run_bg_primary_folder_and_warmup(
                    core,
                    &plan.acct,
                    plan.bg_gen,
                    open_folder,
                    primary_folder,
                    tick_budget,
                    phase1_start,
                );
                if ran {
                    plan.visited = 1;
                }
                plan.had_error = failed;
            }
            plan.phase1_elapsed = phase1_start.elapsed();
            if plan.visited > 0 {
                plan.phase1_done = true;
                persist_bg_folder_poll_progress(
                    core,
                    &plan.acct,
                    plan.bg_gen,
                    plan.bg.folder_cursor,
                    plan.order.len(),
                    plan.visited,
                );
            } else if plan.order.is_empty() {
                plan.phase1_done = true;
            } else {
                let soon = now_epoch_ms().saturating_add(batch_delay_ms);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                plan.deferred = true;
            }
        }

        // Phase 2: walk remaining secondary folders within each account's own remaining
        // tick budget, run remaining body fill, and compute next wake timestamps.
        for plan in &mut due_plans {
            if bg_sync_stopped(core) || !morrow_mail_engine::transport::is_online() {
                break;
            }
            if plan.removed || plan.deferred || (plan.folder_due && !plan.phase1_done) {
                continue;
            }
            if bg_should_yield_global(core) {
                let soon = now_epoch_ms().saturating_add(batch_delay_ms);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                break;
            }
            if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
                || !mail_account_exists(core, &plan.acct.id)
            {
                purge_removed_account_sync_memory(core, &plan.acct.id);
                continue;
            }
            if core.sync_coordinator.has_user_waiting(&plan.acct.id) {
                let soon = now_epoch_ms().saturating_add(batch_delay_ms);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                continue;
            }
            let Some(_permit) = core.sync_coordinator.try_acquire_background(&plan.acct.id) else {
                let soon = now_epoch_ms().saturating_add(5_000);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                continue;
            };
            if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
                || !mail_account_exists(core, &plan.acct.id)
            {
                purge_removed_account_sync_memory(core, &plan.acct.id);
                continue;
            }
            let open_folder = active_scope
                .as_ref()
                .filter(|(aid, _)| aid == &plan.acct.id)
                .map(|(_, fid)| fid.as_str());
            if plan.folder_due && !plan.had_error && plan.order.len() > 1 {
                let secondary_budget = tick_budget.saturating_sub(plan.phase1_elapsed);
                let secondary_start = std::time::Instant::now();
                let prev_visited = plan.visited;
                let failed = run_bg_secondary_folders(
                    core,
                    &plan.acct,
                    plan.bg_gen,
                    &plan.order[1..],
                    secondary_budget,
                    secondary_start,
                    &mut plan.visited,
                );
                if failed {
                    plan.had_error = true;
                }
                if plan.visited != prev_visited {
                    persist_bg_folder_poll_progress(
                        core,
                        &plan.acct,
                        plan.bg_gen,
                        plan.bg.folder_cursor,
                        plan.order.len(),
                        plan.visited,
                    );
                }
            }
            if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
                || !mail_account_exists(core, &plan.acct.id)
            {
                purge_removed_account_sync_memory(core, &plan.acct.id);
                continue;
            }
            if !plan.had_error {
                run_bg_body_fill_if_due(core, &plan.acct, plan.bg_gen, open_folder);
            }
            if let Some(ts) = compute_bg_account_next_wake(
                core,
                &plan.acct.id,
                plan.bg_gen,
                plan.folder_due,
                plan.had_error,
            ) {
                next_wake_ms = Some(next_wake_ms.map_or(ts, |cur| cur.min(ts)));
            }
        }
        return next_wake_ms;
    }

    for plan in due_plans {
        if bg_sync_stopped(core) || !morrow_mail_engine::transport::is_online() {
            break;
        }
        let Some(_permit) = core.sync_coordinator.try_acquire_background(&plan.acct.id) else {
            let soon = now_ms.saturating_add(5_000);
            next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
            continue;
        };
        if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
            || !mail_account_exists(core, &plan.acct.id)
        {
            purge_removed_account_sync_memory(core, &plan.acct.id);
            continue;
        }

        let open_folder = active_scope
            .as_ref()
            .filter(|(aid, _)| aid == &plan.acct.id)
            .map(|(_, fid)| fid.as_str());
        let mut had_error = false;
        if plan.folder_due {
            let order = prepare_bg_folder_order(
                core,
                &plan.acct,
                &plan.bg,
                plan.bg_gen,
                open_folder,
                false,
            );
            let tick_start = std::time::Instant::now();
            let mut visited = 0usize;
            if let Some(primary_folder) = order.first() {
                let (ran, failed) = run_bg_primary_folder_and_warmup(
                    core,
                    &plan.acct,
                    plan.bg_gen,
                    open_folder,
                    primary_folder,
                    tick_budget,
                    tick_start,
                );
                if ran {
                    visited = 1;
                }
                had_error = failed;
            }
            if visited > 0 && !had_error && order.len() > 1 {
                had_error = run_bg_secondary_folders(
                    core,
                    &plan.acct,
                    plan.bg_gen,
                    &order[1..],
                    tick_budget,
                    tick_start,
                    &mut visited,
                );
            }
            if visited > 0 {
                persist_bg_folder_poll_progress(
                    core,
                    &plan.acct,
                    plan.bg_gen,
                    plan.bg.folder_cursor,
                    order.len(),
                    visited,
                );
            } else if !order.is_empty() {
                let soon = now_epoch_ms().saturating_add(batch_delay_ms);
                next_wake_ms = Some(next_wake_ms.map_or(soon, |cur| cur.min(soon)));
                continue;
            }
        }

        if is_bg_account_cancelled(core, &plan.acct.id, plan.bg_gen)
            || !mail_account_exists(core, &plan.acct.id)
        {
            purge_removed_account_sync_memory(core, &plan.acct.id);
            continue;
        }

        if !had_error {
            run_bg_body_fill_if_due(core, &plan.acct, plan.bg_gen, open_folder);
        }

        if let Some(ts) = compute_bg_account_next_wake(
            core,
            &plan.acct.id,
            plan.bg_gen,
            plan.folder_due,
            had_error,
        ) {
            next_wake_ms = Some(next_wake_ms.map_or(ts, |cur| cur.min(ts)));
        }
    }

    next_wake_ms
}

fn wait_for_startup_ready_or_timeout<E: PlatformEffects>(core: &LiveCore<E>) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if core.with_state(|state| state.updater.startup_ready()) {
            return true;
        }
        let mut guard = match core.bg_sync_wake.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            return false;
        }
        if guard.dirty {
            guard.dirty = false;
            drop(guard);
            continue;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        let _ = core.bg_sync_wake.cv.wait_timeout(guard, deadline - now);
    }
}

fn run_deferred_mail_schema_maintenance<E: PlatformEffects>(core: &LiveCore<E>) {
    if !core.live_sqlite {
        return;
    }
    if core.admit_unless_quiescent().is_err() {
        return;
    }
    let _active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
    let needs = core.with_slow_optional_mail_db(|cached_opt| {
        cached_opt.is_some_and(|cached| {
            super::mail_schema::needs_deferred_mail_schema_maintenance(&cached.conn)
        })
    });
    if !needs {
        return;
    }
    let maintenance_res = if let Some(engine) = core.mail_db_engine() {
        match engine.write_raw(WritePriority::Background, |conn| {
            Ok(super::mail_schema::apply_deferred_mail_schema_maintenance(
                conn,
            ))
        }) {
            Ok(res) => res,
            Err(err) => Err(err.message),
        }
    } else if core.live_sqlite {
        return;
    } else {
        let open_file = |dir: &Path, name: &str| {
            core.with_effects(|effects| effects.open_regular_profile_file(dir, name))
        };
        let Ok(Some(mut conn)) = db::open_mail_db_rw_with_mode_and_opener(
            &open_file,
            &core.directory,
            core.sidecar_mode,
            false,
            true,
        ) else {
            return;
        };
        let res = super::mail_schema::apply_deferred_mail_schema_maintenance(&mut conn);
        drop(conn);
        res
    };
    match maintenance_res {
        Ok(true) => {
            core.release_cached_db_for_write();
            core.push_debug_line(
                "storage.normalize",
                "Completed deferred legacy message heal and partial indexes.",
            );
        }
        Ok(false) => {}
        Err(err) => core.push_debug_line("storage.normalize", &err),
    }
}

fn run_background_fts_catch_up<E: PlatformEffects>(core: &LiveCore<E>) -> Option<u64> {
    if core.admit_unless_quiescent().is_err() {
        return None;
    }
    let needs = !core.fts_catch_up_clean.load(Ordering::SeqCst) || core.has_pending_fts_resync();
    if !needs {
        return None;
    }
    if core.has_foreground_mail_activity() {
        return Some(now_epoch_ms().saturating_add(50));
    }
    match core.run_fts_catch_up_slice() {
        Ok(report) if report.remaining || core.has_pending_fts_resync() => {
            let delay_ms = if report.indexed == 0 && report.pruned == 0 {
                250
            } else {
                25
            };
            Some(now_epoch_ms().saturating_add(delay_ms))
        }
        Ok(_) => None,
        Err(_) => Some(now_epoch_ms().saturating_add(500)),
    }
}

const SLOW_DB_POOL_RECLAIM_BACKOFF_MS: u64 = 5_000;

fn reclaim_idle_slow_db_pool_and_next_wake<E: PlatformEffects>(
    core: &LiveCore<E>,
    now_ms: u64,
) -> Option<u64> {
    if core.active_spokes.load(Ordering::SeqCst) == 0 {
        core.slow_db_pool
            .try_close_idle_older_than_at(now_ms, super::SLOW_DB_POOL_IDLE_TTL_MS);
    }
    core.slow_db_pool
        .next_idle_reclaim_at(super::SLOW_DB_POOL_IDLE_TTL_MS)
        .map(|ts| {
            if ts <= now_ms {
                now_ms.saturating_add(SLOW_DB_POOL_RECLAIM_BACKOFF_MS)
            } else {
                ts
            }
        })
}

pub(crate) fn background_sync_loop<E: PlatformEffects>(core: LiveCore<E>) {
    if !wait_for_startup_ready_or_timeout(&core) {
        return;
    }
    let mut deferred_schema_done = false;
    if let Some(_bg_tick) = core.enter_bg_db_tick() {
        run_deferred_mail_schema_maintenance(&core);
        deferred_schema_done = true;
    }
    let mut reminders_next_ts = Some(0);
    loop {
        let dirty = {
            let mut guard = match core.bg_sync_wake.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if guard.stop {
                break;
            }
            std::mem::take(&mut guard.dirty)
        };

        let next_ts = if let Some(_bg_tick) = core.enter_bg_db_tick() {
            if !deferred_schema_done {
                run_deferred_mail_schema_maintenance(&core);
                deferred_schema_done = true;
            }
            let fts_next_ts = run_background_fts_catch_up(&core);
            let now_ms = now_epoch_ms();
            if dirty || reminders_next_ts.is_some_and(|deadline| deadline <= now_ms) {
                let poll = now_ms.saturating_add(morrow_mail_engine::idle::SAFETY_POLL_MS);
                reminders_next_ts =
                    process_due_reminder_notifications(&core).map(|deadline| deadline.min(poll));
            }
            let sync_next_ts = run_background_sync_tick(&core);
            let slow_pool_reclaim_ts =
                reclaim_idle_slow_db_pool_and_next_wake(&core, now_epoch_ms());
            [
                fts_next_ts,
                reminders_next_ts,
                sync_next_ts,
                slow_pool_reclaim_ts,
            ]
            .into_iter()
            .flatten()
            .min()
        } else {
            None
        };

        let mut guard = match core.bg_sync_wake.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.stop {
            break;
        }
        if guard.dirty && !core.is_bg_db_detached() {
            continue;
        }
        match next_ts {
            None => {
                guard = match core.bg_sync_wake.cv.wait(guard) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let _ = guard.stop;
            }
            Some(ts) => {
                let now = now_epoch_ms();
                if ts <= now {
                    continue;
                }
                let wait_ms = (ts - now).clamp(1, morrow_mail_engine::idle::SAFETY_POLL_MS);
                let (next_guard, _) = match core
                    .bg_sync_wake
                    .cv
                    .wait_timeout(guard, Duration::from_millis(wait_ms))
                {
                    Ok(res) => res,
                    Err(p) => p.into_inner(),
                };
                let _ = next_guard.stop;
            }
        }
    }
}

fn mark_imap_idle_needs_auth_and_broadcast<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    idle_gen: u64,
    persist_auth_error: Option<&str>,
) {
    let is_removed = || is_bg_account_cancelled(core, account_id, idle_gen);
    if is_removed() {
        return;
    }
    core.with_state(|state| {
        if !is_removed() {
            let bg = state.bg_accounts.entry(account_id.to_owned()).or_default();
            bg.needs_auth = true;
            bg.healthy = false;
        }
    });
    if is_removed() {
        return;
    }
    let _bg_tick = if core.live_sqlite {
        let Some(tick) = core.enter_bg_db_tick() else {
            return;
        };
        Some(tick)
    } else {
        None
    };
    if let Some(msg) = persist_auth_error {
        if let Some(engine) = core.mail_db_engine() {
            let acct_owned = account_id.to_owned();
            let msg_owned = msg.to_owned();
            let _ = engine.write_raw(WritePriority::Foreground, move |rw_db| {
                if let Some(acct) = morrow_mail_engine::storage::account_by_id(rw_db, &acct_owned) {
                    let has_existing_err = acct
                        .auth_error
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty());
                    if !has_existing_err {
                        morrow_mail_engine::storage::set_auth_error(
                            rw_db,
                            &acct_owned,
                            Some(&msg_owned),
                        );
                    }
                }
                Ok(())
            });
        } else if !core.live_sqlite {
            if let Ok(rw_db) = morrow_mail_engine::storage::open_mail_db(Some(&core.directory)) {
                if !is_removed() {
                    if let Some(acct) = morrow_mail_engine::storage::account_by_id(&rw_db, account_id)
                    {
                        let has_existing_err = acct
                            .auth_error
                            .as_deref()
                            .is_some_and(|s| !s.trim().is_empty());
                        if !has_existing_err {
                            morrow_mail_engine::storage::set_auth_error(
                                &rw_db,
                                account_id,
                                Some(msg),
                            );
                        }
                    }
                }
            }
        }
    }
    if is_removed() {
        return;
    }
    if let Ok(accounts) =
        core.with_slow_mail_db(|cached| db::handle_list_accounts_with_db(&cached.conn))
    {
        if is_removed() {
            return;
        }
        core.with_session(|session| {
            if !is_removed() {
                let _ = session.broadcast(
                    "mail:accountsUpdated",
                    json!({ "source": "server", "accounts": accounts }),
                );
            }
        });
    }
}

enum IdleBlockingOutcome<T> {
    Completed(T),
    Cancelled,
    Panicked,
}

async fn run_idle_blocking_cancellable<T, F>(
    task_cancel: &morrow_mail_engine::transport::ImapIdleCancelHandle,
    idle_cancel: &morrow_mail_engine::transport::ImapIdleCancelHandle,
    work: F,
) -> IdleBlockingOutcome<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if task_cancel.is_cancelled() || idle_cancel.is_cancelled() {
        return IdleBlockingOutcome::Cancelled;
    }
    let join = tokio::task::spawn_blocking(work);
    tokio::select! {
        biased;
        _ = task_cancel.cancelled() => IdleBlockingOutcome::Cancelled,
        _ = idle_cancel.cancelled() => IdleBlockingOutcome::Cancelled,
        res = join => match res {
            Ok(val) => IdleBlockingOutcome::Completed(val),
            Err(_) => IdleBlockingOutcome::Panicked,
        },
    }
}

async fn mark_imap_idle_needs_auth_and_broadcast_async<E: PlatformEffects>(
    core: &LiveCore<E>,
    account_id: &str,
    idle_gen: u64,
    persist_auth_error: Option<String>,
) {
    let bg_core = core.clone_without_scheduler();
    let bg_account_id = account_id.to_owned();
    let _ = tokio::task::spawn_blocking(move || {
        mark_imap_idle_needs_auth_and_broadcast(
            &bg_core,
            &bg_account_id,
            idle_gen,
            persist_auth_error.as_deref(),
        );
    })
    .await;
}

async fn run_account_idle_task<E: PlatformEffects>(
    core: LiveCore<E>,
    account_id: String,
    task_cancel: morrow_mail_engine::transport::ImapIdleCancelHandle,
) {
    run_account_idle_task_with_retry_delay_ms(core, account_id, task_cancel, 5_000).await;
}

async fn run_account_idle_task_with_retry_delay_ms<E: PlatformEffects>(
    core: LiveCore<E>,
    account_id: String,
    task_cancel: morrow_mail_engine::transport::ImapIdleCancelHandle,
    auth_retry_delay_ms: u64,
) {
    use morrow_mail_engine::idle::{Next, Session, RENEW_MS, UNSUPPORTED_RECHECK_MS};
    use morrow_mail_engine::transport::{
        prepare_imap_idle_target, run_imap_inbox_idle_once, ImapIdleStopReason,
    };

    let idle_gen = bg_account_generation(&core, &account_id);
    let mut session = Session::default();
    let mut failures: u32 = 0;
    let mut pause_until_ms: u64 = 0;
    let mut oauth_auth_retried = false;

    while !task_cancel.is_cancelled()
        && !core.idle_cancel.is_cancelled()
        && !is_bg_account_cancelled(&core, &account_id, idle_gen)
    {
        if !morrow_mail_engine::transport::is_online()
            || core.admit_unless_quiescent().is_err()
            || core.is_bg_db_detached()
        {
            break;
        }
        let now = now_epoch_ms();
        let suspended = core.with_state(|state| {
            state
                .bg_accounts
                .get(&account_id)
                .is_some_and(|bg| bg.needs_auth)
        });
        let acct_paused = core.with_state(|state| {
            state
                .bg_accounts
                .get(&account_id)
                .map_or(0, |bg| bg.paused_until_ms)
        });
        let effective_pause = pause_until_ms.max(acct_paused);
        match session.next(true, suspended, effective_pause, now) {
            Next::Stop => break,
            Next::Hold(ms) | Next::Wait(ms) => {
                let sleep_ms = ms.min(UNSUPPORTED_RECHECK_MS);
                tokio::select! {
                    biased;
                    _ = task_cancel.cancelled() => break,
                    _ = core.idle_cancel.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
                }
            }
            Next::Connect => {
                let prep_core = core.clone_without_scheduler();
                let prep_account_id = account_id.clone();
                let target = match run_idle_blocking_cancellable(
                    &task_cancel,
                    &core.idle_cancel,
                    move || {
                        let Some(_bg_tick) = prep_core.enter_bg_db_tick() else {
                            return Err((
                                "transient".to_owned(),
                                "Background DB detached.".to_owned(),
                            ));
                        };
                        let mut host = CoreSpokeHost::new(&prep_core, WindowKey::Main);
                        prepare_imap_idle_target(&mut host, &prep_account_id, None)
                    },
                )
                .await
                {
                    IdleBlockingOutcome::Cancelled => break,
                    IdleBlockingOutcome::Panicked => {
                        failures = failures.saturating_add(1);
                        let backoff = morrow_mail_engine::idle::transient_backoff_ms(failures);
                        pause_until_ms = now_epoch_ms().saturating_add(backoff);
                        continue;
                    }
                    IdleBlockingOutcome::Completed(Ok(target)) => target,
                    IdleBlockingOutcome::Completed(Err((code, msg))) => {
                        if is_auth_sync_error(&code) {
                            let err_msg = if msg.trim().is_empty() {
                                "Sign in again to reconnect this mailbox.".to_owned()
                            } else {
                                msg.trim().to_owned()
                            };
                            mark_imap_idle_needs_auth_and_broadcast_async(
                                &core,
                                &account_id,
                                idle_gen,
                                Some(err_msg),
                            )
                            .await;
                            break;
                        }
                        if matches!(code.as_str(), "not_found" | "ineligible") {
                            break;
                        }
                        failures = failures.saturating_add(1);
                        let backoff = morrow_mail_engine::idle::transient_backoff_ms(failures);
                        pause_until_ms = now_epoch_ms().saturating_add(backoff);
                        continue;
                    }
                };
                let started_ms = now_epoch_ms();
                match run_imap_inbox_idle_once(&target, RENEW_MS, &task_cancel).await {
                    ImapIdleStopReason::Cancelled => break,
                    ImapIdleStopReason::MailArrived => {
                        failures = 0;
                        pause_until_ms = 0;
                        oauth_auth_retried = false;
                        session.resumed();
                        core.with_state(|state| {
                            if !is_bg_account_cancelled(&core, &account_id, idle_gen) {
                                let bg = state.bg_accounts.entry(account_id.clone()).or_default();
                                bg.healthy = true;
                                bg.idle_requested_inbox = true;
                            }
                        });
                        if !is_bg_account_cancelled(&core, &account_id, idle_gen) {
                            core.notify_bg_sync_wake();
                        }
                    }
                    ImapIdleStopReason::RenewTimeout => {
                        failures = 0;
                        pause_until_ms = 0;
                        oauth_auth_retried = false;
                        session.request_renewal();
                        let _ = session.idle_finished(false, started_ms, now_epoch_ms());
                        core.with_state(|state| {
                            if !is_bg_account_cancelled(&core, &account_id, idle_gen) {
                                let bg = state.bg_accounts.entry(account_id.clone()).or_default();
                                bg.healthy = true;
                            }
                        });
                    }
                    ImapIdleStopReason::Unsupported => {
                        failures = 0;
                        session.unsupported(now_epoch_ms());
                    }
                    ImapIdleStopReason::AuthFailed(auth_msg) => {
                        let retry_target = if target.is_oauth2 && !oauth_auth_retried {
                            let retry_core = core.clone_without_scheduler();
                            let retry_account_id = account_id.clone();
                            let failed_token = target.used_oauth_token.clone();
                            match run_idle_blocking_cancellable(
                                &task_cancel,
                                &core.idle_cancel,
                                move || {
                                    let Some(_bg_tick) = retry_core.enter_bg_db_tick() else {
                                        return None;
                                    };
                                    let mut retry_host =
                                        CoreSpokeHost::new(&retry_core, WindowKey::Main);
                                    prepare_imap_idle_target(
                                        &mut retry_host,
                                        &retry_account_id,
                                        failed_token.as_deref(),
                                    )
                                    .ok()
                                },
                            )
                            .await
                            {
                                IdleBlockingOutcome::Cancelled => break,
                                IdleBlockingOutcome::Panicked => None,
                                IdleBlockingOutcome::Completed(opt) => opt,
                            }
                        } else {
                            None
                        };
                        if retry_target.is_some() {
                            oauth_auth_retried = true;
                            failures = failures.saturating_add(1);
                            pause_until_ms = now_epoch_ms().saturating_add(auth_retry_delay_ms);
                        } else {
                            let err_msg = if target.is_oauth2 {
                                "Sign in again to reconnect this mailbox.".to_owned()
                            } else {
                                let trimmed = auth_msg.trim();
                                if trimmed.is_empty() {
                                    "IMAP authentication rejected.".to_owned()
                                } else {
                                    trimmed.to_owned()
                                }
                            };
                            mark_imap_idle_needs_auth_and_broadcast_async(
                                &core,
                                &account_id,
                                idle_gen,
                                Some(err_msg),
                            )
                            .await;
                            break;
                        }
                    }
                    ImapIdleStopReason::RateLimited(_) => {
                        let until = now_epoch_ms()
                            .saturating_add(morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS);
                        pause_until_ms = until;
                        core.with_state(|state| {
                            if !is_bg_account_cancelled(&core, &account_id, idle_gen) {
                                let bg = state.bg_accounts.entry(account_id.clone()).or_default();
                                bg.paused_until_ms = until;
                                bg.healthy = false;
                            }
                        });
                    }
                    ImapIdleStopReason::TransientError(_) => {
                        failures = failures.saturating_add(1);
                        let backoff = morrow_mail_engine::idle::transient_backoff_ms(failures);
                        pause_until_ms = now_epoch_ms().saturating_add(backoff);
                        core.with_state(|state| {
                            if !is_bg_account_cancelled(&core, &account_id, idle_gen) {
                                let bg = state.bg_accounts.entry(account_id.clone()).or_default();
                                bg.healthy = false;
                            }
                        });
                    }
                }
            }
        }
    }
}

pub(crate) fn imap_idle_loop<E: PlatformEffects>(core: LiveCore<E>) {
    let app_rt = Arc::clone(&core.app_runtime);
    app_rt.block_on(async move {
        if !core.with_state(|state| state.updater.startup_ready()) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                if core.idle_cancel.is_cancelled() {
                    return;
                }
                if core.with_state(|state| state.updater.startup_ready()) {
                    break;
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = core.idle_cancel.cancelled() => return,
                    _ = tokio::time::sleep_until(deadline) => break,
                    _ = core.idle_signal.notified() => {}
                }
            }
        }

        let mut active_tasks: HashMap<
            String,
            (
                morrow_mail_engine::transport::ImapIdleCancelHandle,
                tokio::task::JoinHandle<()>,
            ),
        > = HashMap::new();

        loop {
            if core.idle_cancel.is_cancelled() {
                for (_, (handle, join)) in active_tasks.drain() {
                    handle.cancel();
                    let _ = join.await;
                }
                break;
            }

            let gate_closed = core.admit_unless_quiescent().is_err() || core.is_bg_db_detached();
            let online = morrow_mail_engine::transport::is_online();
            let eligible_ids: HashSet<String> = if !online || gate_closed {
                HashSet::new()
            } else {
                let now = now_epoch_ms();
                let poll_core = core.clone_without_scheduler();
                let poll_task_cancel =
                    morrow_mail_engine::transport::ImapIdleCancelHandle::default();
                let accounts = match run_idle_blocking_cancellable(
                    &poll_task_cancel,
                    &core.idle_cancel,
                    move || {
                        if let Some(_bg_tick) = poll_core.enter_bg_db_tick() {
                            read_syncable_accounts_and_folders(&poll_core)
                        } else {
                            Vec::new()
                        }
                    },
                )
                .await
                {
                    IdleBlockingOutcome::Completed(accounts) => accounts,
                    IdleBlockingOutcome::Cancelled => continue,
                    IdleBlockingOutcome::Panicked => Vec::new(),
                };
                core.with_state(|state| {
                    accounts
                        .into_iter()
                        .filter(|acct| {
                            !acct.needs_auth
                                && morrow_mail_engine::idle::wants_idle(
                                    &acct.id,
                                    &acct.imap_host,
                                    &acct.mail_transport,
                                    "imap",
                                )
                                && !state
                                    .bg_accounts
                                    .get(&acct.id)
                                    .is_some_and(|bg| bg.needs_auth || bg.paused_until_ms > now)
                        })
                        .map(|acct| acct.id)
                        .collect()
                })
            };

            let finished_or_dropped: Vec<String> = active_tasks
                .iter()
                .filter_map(|(id, (_, join))| {
                    (!eligible_ids.contains(id) || join.is_finished()).then_some(id.clone())
                })
                .collect();
            for id in finished_or_dropped {
                if let Some((handle, join)) = active_tasks.remove(&id) {
                    handle.cancel();
                    let _ = join.await;
                }
            }

            for id in eligible_ids {
                active_tasks.entry(id.clone()).or_insert_with(|| {
                    let task_cancel =
                        morrow_mail_engine::transport::ImapIdleCancelHandle::default();
                    let child_core = core.clone_without_scheduler();
                    let child_cancel = task_cancel.clone();
                    let join = tokio::spawn(run_account_idle_task(child_core, id, child_cancel));
                    (task_cancel, join)
                });
            }

            tokio::select! {
                biased;
                _ = core.idle_cancel.cancelled() => {},
                _ = tokio::time::timeout(Duration::from_secs(60), core.idle_signal.notified()) => {},
            }
        }
    });
}

#[cfg(test)]
pub(crate) fn lock_test_env() -> std::sync::MutexGuard<'static, ()> {
    transfer_to_local_tests::ENV_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

#[cfg(test)]
mod transfer_to_local_tests {
    use super::*;
    use morrow_secrets_store::SecretStore as _;
    use rusqlite::Connection;
    use std::io::{BufRead as _, BufReader as StdBufReader, Read as _};
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TestEffects {
        secrets: super::super::MemorySandboxSecrets,
    }

    impl TestEffects {
        fn new() -> Self {
            Self {
                secrets: super::super::MemorySandboxSecrets::default(),
            }
        }
    }

    impl PlatformEffects for TestEffects {
        fn platform_tag(&self) -> &'static str {
            "darwin"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "test"
        }
        fn manual_update_message(&self) -> &'static str {
            "manual"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(
            &mut self,
            _url: &str,
        ) -> Result<super::super::ExternalUrlOutput, String> {
            Ok(super::super::ExternalUrlOutput::Recorded)
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> std::io::Result<PathBuf> {
            Ok(directory.to_path_buf())
        }
        fn open_regular_profile_file(
            &self,
            directory: &Path,
            filename: &str,
        ) -> std::io::Result<std::fs::File> {
            std::fs::OpenOptions::new()
                .read(true)
                .open(directory.join(filename))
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
            json!({ "mode": "memory" })
        }
        fn arrange_reader_pair(&mut self) -> Value {
            json!({ "arranged": true })
        }
    }

    pub(super) static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn live_core_transfer_to_local_blocks_reader_window_and_supports_main_window_gmail_unlabel() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-live-transfer-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-live-transfer', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE message_fts (term TEXT, message_id TEXT, field TEXT);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT, sender TEXT, body TEXT);
             INSERT INTO accounts VALUES ('g1','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',NULL,1700000000,'U',NULL,'oauth2','gmail_api',1);
             INSERT INTO folders VALUES ('g1','INBOX','Inbox','inbox','INBOX',1,1),('g1','Work','Work',NULL,'Label_Work',1,1);
             INSERT INTO gmail_messages VALUES ('g1','gm-1',10,'[\"INBOX\",\"Label_Work\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, date_iso, date_source, list_sort_ts, unread, gmail_id) VALUES ('m1','g1','INBOX',10,1,'t1','<m1@example.invalid>','Reader Move','2026-12-01T00:00:00Z','header',1000,1,'gm-1');
             INSERT INTO message_fts_doc (message_id, subject, sender, body) VALUES ('m1', 'Reader Move', 'alice@example.invalid', 'Hello Reader');
             INSERT INTO message_fts (term, message_id, field) VALUES ('reader', 'm1', 'subject');",
        )
        .unwrap();
        drop(db);

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-live.apps.googleusercontent.com", "client_secret": "sec-live" } }).to_string(),
        );
        let mut effects = TestEffects::new();
        effects
            .write_secret(
                "g1",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-live.apps.googleusercontent.com",
                    "accessToken": "tok-live",
                    "refreshToken": "rt-live",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();

        let raw_eml = b"From: Alice <alice@example.invalid>\r\nSubject: Reader Move\r\nMessage-ID: <m1@example.invalid>\r\n\r\nHello Reader\r\n";
        let raw_b64 = base64_url_encode(raw_eml);
        let unlabelled = Arc::new(AtomicBool::new(false));
        let unlabelled_srv = Arc::clone(&unlabelled);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let resp_json = if target == "/gmail/v1/users/me/messages/gm-1?format=raw" {
                    json!({ "id": "gm-1", "raw": raw_b64 }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1/modify" {
                    unlabelled_srv.store(true, Ordering::SeqCst);
                    json!({ "id": "gm-1", "labelIds": ["Label_Work"] }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1?format=metadata" {
                    let labels = if unlabelled_srv.load(Ordering::SeqCst) {
                        json!(["Label_Work"])
                    } else {
                        json!(["INBOX", "Label_Work"])
                    };
                    json!({ "id": "gm-1", "labelIds": labels }).to_string()
                } else {
                    "{}".to_owned()
                };
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": port, "nowMs": 60_000 }).to_string(),
        );

        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let opened = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "g1", "messageId": "m1" } }),
        );
        assert_eq!(opened["value"]["ok"], true, "{opened}");

        // Window::Reader must remain blocked (Window::Main-only security boundary).
        let reader_blocked = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:transferToLocal",
                "payload": {
                    "mode": "move",
                    "accountId": "g1",
                    "emailId": "m1",
                    "folderId": "local-folder:archive"
                }
            }),
        );
        assert_eq!(
            reader_blocked["error"], "Unsupported channel",
            "{reader_blocked}"
        );

        // Copy mode keeps source row, folder counts, and FTS intact.
        let copied = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:transferToLocal",
                "payload": {
                    "mode": "copy",
                    "accountId": "g1",
                    "emailId": "m1",
                    "folderId": "local-folder:archive"
                }
            }),
        );
        assert_eq!(copied["value"]["success"], true, "{copied}");
        assert_eq!(copied["value"]["data"]["status"], "copied", "{copied}");
        {
            let db = Connection::open(dir.join("mail.sqlite")).unwrap();
            let fts_kept: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM message_fts_doc WHERE message_id = 'm1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(fts_kept, 1);
        }

        // Window::Main performs online raw fetch, verified Local Folders write, and Gmail single-label removal.
        let moved = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:transferToLocal",
                "payload": {
                    "mode": "move",
                    "accountId": "g1",
                    "emailId": "m1",
                    "folderId": "local-folder:archive"
                }
            }),
        );
        assert_eq!(moved["value"]["success"], true, "{moved}");
        assert_eq!(moved["value"]["data"]["status"], "moved", "{moved}");

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let inbox_left: i64 = db
            .query_row("SELECT COUNT(*) FROM messages WHERE id = 'm1'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let labels_after: String = db
            .query_row(
                "SELECT labels_json FROM gmail_messages WHERE account_id = 'g1' AND provider_id = 'gm-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (inbox_total, inbox_unread): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g1' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let fts_doc_left: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM message_fts_doc WHERE message_id = 'm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let fts_terms_left: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM message_fts WHERE message_id = 'm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_left, 0);
        assert_eq!(labels_after, "[\"Label_Work\"]");
        assert_eq!((inbox_total, inbox_unread), (0, 0));
        assert_eq!(fts_doc_left, 0);
        assert_eq!(fts_terms_left, 0);

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_core_imap_sync_shrink_create_and_move_folder_with_delete_blocked() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-live-imap-lf3-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-live-imap', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             INSERT INTO accounts VALUES ('imap1','u@example.test','u@example.test','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'U',NULL,'password','imap',0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total)
             VALUES
                ('imap1','INBOX','Inbox','inbox',NULL,0,0,0),
                ('imap1','Projects','Projects',NULL,NULL,1,0,0),
                ('imap1','Archive','Archive','archive',NULL,1,0,0);",
        )
        .unwrap();
        drop(db);

        let mut effects = TestEffects::new();
        effects.write_secret("imap1", "pw-secret").unwrap();

        let shrunk = Arc::new(AtomicBool::new(false));
        let shrunk_srv = Arc::clone(&shrunk);
        let mailboxes = Arc::new(Mutex::new(vec![
            "INBOX".to_owned(),
            "Projects".to_owned(),
            "Archive".to_owned(),
        ]));
        let mb_srv = Arc::clone(&mailboxes);
        let saw_delete = Arc::new(AtomicBool::new(false));
        let del_srv = Arc::clone(&saw_delete);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            let m1_hdr = b"From: Alice <alice@example.test>\r\nSubject: Msg One\r\nDate: Mon, 08 Dec 2026 09:00:00 +0000\r\nMessage-ID: <1@example.test>\r\n\r\n";
            let m1_body = b"Body one";
            let m2_hdr = b"From: Bob <bob@example.test>\r\nSubject: Msg Two\r\nDate: Mon, 08 Dec 2026 10:00:00 +0000\r\nMessage-ID: <2@example.test>\r\n\r\n";
            let m2_body = b"Body two";
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK live IMAP\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let tag = cmd.split_whitespace().next().unwrap_or("");
                    if cmd.starts_with("A001 LOGIN ") {
                        let _ = s.write_all(b"A001 OK LOGIN\r\n");
                    } else if cmd.starts_with("A002 SELECT ") {
                        let exists = if shrunk_srv.load(Ordering::SeqCst) {
                            1
                        } else {
                            2
                        };
                        let _ = s.write_all(
                            format!("* {exists} EXISTS\r\n* OK [UIDVALIDITY 55] ok\r\nA002 OK SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if cmd.contains("UID SEARCH ") {
                        let start = cmd
                            .split("UID SEARCH UID ")
                            .nth(1)
                            .and_then(|r| r.split(':').next())
                            .and_then(|n| n.trim().parse::<i64>().ok())
                            .unwrap_or(1);
                        let mut uids = if shrunk_srv.load(Ordering::SeqCst) {
                            vec![2]
                        } else {
                            vec![1, 2]
                        };
                        uids.retain(|&u| u >= start);
                        let joined = uids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let search_line = if joined.is_empty() {
                            "* SEARCH\r\n".to_owned()
                        } else {
                            format!("* SEARCH {joined}\r\n")
                        };
                        let _ = s.write_all(format!("{search_line}{tag} OK SEARCH\r\n").as_bytes());
                    } else if cmd.contains("UID FETCH ") {
                        let req_uids: Vec<i64> = cmd
                            .split("UID FETCH ")
                            .nth(1)
                            .and_then(|r| r.split_whitespace().next())
                            .unwrap_or("")
                            .split(',')
                            .filter_map(|p| p.trim().parse::<i64>().ok())
                            .collect();
                        let mut out = Vec::new();
                        if !shrunk_srv.load(Ordering::SeqCst)
                            && (req_uids.is_empty() || req_uids.contains(&1))
                        {
                            out.extend_from_slice(
                                format!(
                                    "* 1 FETCH (UID 1 FLAGS () BODY[HEADER] {{{}}}\r\n",
                                    m1_hdr.len()
                                )
                                .as_bytes(),
                            );
                            out.extend_from_slice(m1_hdr);
                            out.extend_from_slice(
                                format!(" BODY[TEXT]<0> {{{}}}\r\n", m1_body.len()).as_bytes(),
                            );
                            out.extend_from_slice(m1_body);
                            out.extend_from_slice(b")\r\n");
                        }
                        if req_uids.is_empty() || req_uids.contains(&2) {
                            out.extend_from_slice(
                                format!(
                                    "* 2 FETCH (UID 2 FLAGS (\\Seen) BODY[HEADER] {{{}}}\r\n",
                                    m2_hdr.len()
                                )
                                .as_bytes(),
                            );
                            out.extend_from_slice(m2_hdr);
                            out.extend_from_slice(
                                format!(" BODY[TEXT]<0> {{{}}}\r\n", m2_body.len()).as_bytes(),
                            );
                            out.extend_from_slice(m2_body);
                            out.extend_from_slice(b")\r\n");
                        }
                        out.extend_from_slice(format!("{tag} OK FETCH\r\n").as_bytes());
                        let _ = s.write_all(&out);
                    } else if let Some(rest) = cmd.strip_prefix(&format!("{tag} CREATE ")) {
                        let name = rest.trim().trim_matches('"').to_owned();
                        mb_srv.lock().unwrap().push(name);
                        let _ = s.write_all(format!("{tag} OK CREATE\r\n").as_bytes());
                    } else if let Some(rest) = cmd.strip_prefix(&format!("{tag} RENAME ")) {
                        let args: Vec<&str> = rest.split('"').collect();
                        if args.len() >= 4 {
                            let from = args[1].to_owned();
                            let to = args[3].to_owned();
                            let mut guard = mb_srv.lock().unwrap();
                            for item in guard.iter_mut() {
                                if *item == from {
                                    *item = to.clone();
                                }
                            }
                        }
                        let _ = s.write_all(format!("{tag} OK RENAME\r\n").as_bytes());
                    } else if let Some(rest) = cmd.strip_prefix(&format!("{tag} LIST \"\" ")) {
                        let pattern = rest.trim().trim_matches('"');
                        let guard = mb_srv.lock().unwrap();
                        for item in guard.iter() {
                            if pattern == "*" || item == pattern {
                                let _ = s.write_all(
                                    format!("* LIST (\\HasNoChildren) \"/\" \"{item}\"\r\n")
                                        .as_bytes(),
                                );
                            }
                        }
                        let _ = s.write_all(format!("{tag} OK LIST\r\n").as_bytes());
                    } else if cmd.contains(" DELETE ") {
                        del_srv.store(true, Ordering::SeqCst);
                        let _ = s.write_all(format!("{tag} NO blocked\r\n").as_bytes());
                    } else if cmd.ends_with(" LOGOUT") {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": port, "nowMs": 70_000 }).to_string(),
        );

        let core = LiveCore::new(dir.clone(), effects).unwrap();

        // 1. Sync INBOX (2 messages -> total=2, unread=1) then shrink (1 message -> total=1, unread=0)
        let sync1 = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "imap1", "folderId": "INBOX", "limit": 50 } }),
        );
        assert_eq!(sync1["value"]["success"], true, "{sync1}");
        assert_eq!(sync1["value"]["data"]["total"], 2);

        shrunk.store(true, Ordering::SeqCst);
        let sync2 = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "imap1", "folderId": "INBOX", "limit": 50 } }),
        );
        assert_eq!(sync2["value"]["success"], true, "{sync2}");
        assert_eq!(sync2["value"]["data"]["total"], 1);

        // 2. FolderManagement review + create (routed to mail-engine), while delete stays blocked (mailbox-transfer)
        let rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:folderManagement", "payload": { "action": "review", "intent": "create", "accountId": "imap1", "expectedEpoch": 0 } }),
        );
        assert_eq!(rev["value"]["success"], true, "{rev}");
        let rev_id = rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_owned();
        let created = core.reply(
            Window::Main,
            &json!({ "channel": "mail:folderManagement", "payload": { "action": "create", "accountId": "imap1", "reviewId": rev_id, "name": "Ops", "expectedEpoch": 0 } }),
        );
        assert_eq!(created["value"]["success"], true, "{created}");
        assert_eq!(created["value"]["data"]["path"], "Ops");

        let del_blocked = core.reply(
            Window::Main,
            &json!({ "channel": "mail:folderManagement", "payload": { "action": "review", "intent": "delete", "accountId": "imap1", "folderId": "Projects", "expectedEpoch": 0 } }),
        );
        assert_eq!(del_blocked["value"]["success"], false);
        assert_eq!(del_blocked["value"]["error"]["code"], "unsupported");

        // 3. Password IMAP mail:moveFolder succeeds via IMAP RENAME (no oauth_missing)
        let moved = core.reply(
            Window::Main,
            &json!({ "channel": "mail:moveFolder", "payload": { "accountId": "imap1", "folderId": "Projects", "destinationId": "Ops" } }),
        );
        assert_eq!(moved["value"]["success"], true, "{moved}");
        assert_eq!(moved["value"]["data"]["id"], "Ops/Projects");

        // 4. Reader window stays blocked (even with an active reader session)
        let opened = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "imap1", "messageId": "imap1:imap:55:2" } }),
        );
        assert_eq!(opened["value"]["ok"], true, "{opened}");
        let reader_move = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:moveFolder", "payload": { "accountId": "imap1", "folderId": "Ops/Projects", "destinationId": "" } }),
        );
        assert_eq!(reader_move["value"]["success"], false, "{reader_move}");
        assert_eq!(
            reader_move["value"]["error"]["code"], "invalid",
            "{reader_move}"
        );
        let reader_create = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:folderManagement", "payload": { "action": "create", "accountId": "imap1", "name": "Nope", "expectedEpoch": 0 } }),
        );
        assert_eq!(reader_create["value"]["success"], false, "{reader_create}");
        assert_eq!(
            reader_create["value"]["error"]["code"], "invalid",
            "{reader_create}"
        );
        assert!(!saw_delete.load(Ordering::SeqCst));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[allow(clippy::type_complexity)]
    fn spawn_cross_imap_mock(
        caps: &'static str,
        reject_first_xoauth2: bool,
    ) -> (
        u16,
        Arc<AtomicBool>,
        Arc<Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log_c = Arc::clone(&log);
        #[allow(clippy::type_complexity)]
        let stored: Arc<Mutex<Option<(Vec<u8>, String)>>> = Arc::new(Mutex::new(None));
        let stored_c = Arc::clone(&stored);
        let rejected_once = Arc::new(AtomicBool::new(false));

        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ =
                    s.write_all(format!("* OK [CAPABILITY IMAP4rev1 {caps}] Ready\r\n").as_bytes());
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                    log_c.lock().unwrap().push(trimmed.clone());
                    let mut parts = trimmed.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("M001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("AUTHENTICATE XOAUTH2 ") {
                        if reject_first_xoauth2 && !rejected_once.swap(true, Ordering::SeqCst) {
                            let _ = s.write_all(b"+ eyJzdGF0dXMiOiI0MDAifQ==\r\n");
                            let mut ack = String::new();
                            let _ = reader.read_line(&mut ack);
                            let _ = s.write_all(
                                format!("{tag} NO [AUTHENTICATIONFAILED] expired\r\n").as_bytes(),
                            );
                        } else {
                            let _ = s.write_all(format!("{tag} OK AUTH\r\n").as_bytes());
                        }
                    } else if upper == "CAPABILITY" {
                        let _ = s.write_all(
                            format!("* CAPABILITY IMAP4rev1 {caps}\r\n{tag} OK CAPABILITY\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* FLAGS (\\Seen \\Flagged)\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 10 ") {
                        let msg = b"From: src@ext.example\r\nSubject: TLS Cross\r\nMessage-ID: <tls1@ext.example>\r\n\r\nHello TLS\r\n";
                        let _ = s.write_all(
                            format!(
                                "* 1 FETCH (UID 10 RFC822.SIZE {} FLAGS (\\Flagged) BODY[] {{{}}}\r\n",
                                msg.len(),
                                msg.len()
                            )
                            .as_bytes(),
                        );
                        let _ = s.write_all(msg);
                        let _ = s.write_all(format!(")\r\n{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("APPEND ") {
                        let len = trimmed
                            .rsplit_once('{')
                            .and_then(|(_, r)| r.trim_end_matches('}').parse::<usize>().ok())
                            .unwrap_or(0);
                        let flags = trimmed
                            .split('(')
                            .nth(1)
                            .and_then(|v| v.split(')').next())
                            .unwrap_or("")
                            .to_owned();
                        let _ = s.write_all(b"+ Ready\r\n");
                        let mut buf = vec![0u8; len];
                        let _ = reader.read_exact(&mut buf);
                        let mut crlf = String::new();
                        let _ = reader.read_line(&mut crlf);
                        *stored_c.lock().unwrap() = Some((buf, flags));
                        let _ = s.write_all(
                            format!("{tag} OK [APPENDUID 77 701] APPEND\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 701 ") {
                        let (msg, flags) = stored_c.lock().unwrap().clone().unwrap_or_default();
                        let _ = s.write_all(
                            format!(
                                "* 1 FETCH (UID 701 RFC822.SIZE {} FLAGS ({flags}) BODY[] {{{}}}\r\n",
                                msg.len(),
                                msg.len()
                            )
                            .as_bytes(),
                        );
                        let _ = s.write_all(&msg);
                        let _ = s.write_all(format!(")\r\n{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE 10 ") {
                        let _ = s.write_all(
                            format!("{tag} OK [COPYUID 77 10 901] UID MOVE\r\n").as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} BAD unsupported\r\n").as_bytes());
                    }
                }
            }
        });
        (port, stop, log, handle)
    }

    #[test]
    fn live_core_cross_mailbox_tls_imap_and_gmail_copy_move_respects_window_and_oauth() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-live-cross-tls-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-live-cross', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             INSERT INTO accounts VALUES
               ('tls-oa','oa@outlook.com','oa@outlook.com','outlook','outlook.office365.com',993,1,'smtp.office365.com',587,1,'/',NULL,1700000000,'OA',NULL,'oauth2','imap',0),
               ('tls-pw','pw@imap.example.test','pw@imap.example.test','custom','imap.example.test',993,1,'smtp.example.test',465,1,'/',NULL,1700000000,'PW',NULL,'password','imap',0),
               ('tls-bad','bad@imap.example.test','bad@imap.example.test','custom','bad\nhost',993,1,'smtp.example.test',465,1,'/',NULL,1700000000,'BAD',NULL,'password','imap',0),
               ('g1','u@gmail.com','u@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',NULL,1700000000,'G',NULL,'oauth2','gmail_api',1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total) VALUES
               ('tls-oa','INBOX','Inbox','inbox',NULL,77,1,1),
               ('tls-oa','Trash','Trash','deleteditems',NULL,77,0,0),
               ('tls-pw','Archive','Archive','',NULL,77,1,1),
               ('tls-pw','Trash','Trash','deleteditems',NULL,77,0,0),
               ('g1','INBOX','Inbox','inbox','INBOX',1,1,1),
               ('g1','Projects','Projects',NULL,'Label_Projects',1,1,1);
             INSERT INTO gmail_messages VALUES ('g1','gm-1',10,'[\"INBOX\",\"Label_Projects\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, date_iso, date_source, list_sort_ts, unread, starred, gmail_id) VALUES
               ('m-oa','tls-oa','INBOX',10,77,'t1','<tls1@ext.example>','TLS Cross','2026-12-08T00:00:00Z','header',1000,1,1,NULL),
               ('m-pw','tls-pw','Archive',10,77,'t3','<tls1@ext.example>','TLS To Gmail','2026-12-08T00:02:00Z','header',1002,0,1,NULL),
               ('m-g1','g1','Projects',10,1,'t2','<g1@example.invalid>','Gmail To TLS','2026-12-08T00:01:00Z','header',1001,1,0,'gm-1');",
        )
        .unwrap();
        drop(db);

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-live.apps.googleusercontent.com", "client_secret": "sec-live" } }).to_string(),
        );

        let mut effects = TestEffects::new();
        effects
            .write_secret(
                "tls-oa",
                &json!({
                    "provider": "microsoft",
                    "purpose": "imap",
                    "accessToken": "stale-ms-tok",
                    "refreshToken": "rt-ms-1",
                    "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                    "expiresAtMs": 9_999_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        effects.write_secret("tls-pw", "pw-secret").unwrap();
        effects
            .write_secret(
                "g1",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-live.apps.googleusercontent.com",
                    "accessToken": "tok-g1",
                    "refreshToken": "rt-g1",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();

        let (src_port, src_stop, src_log, src_srv) =
            spawn_cross_imap_mock("UIDPLUS MOVE AUTH=XOAUTH2", true);
        let (dst_port, dst_stop, dst_log, dst_srv) = spawn_cross_imap_mock("UIDPLUS MOVE", false);

        // OAuth token refresh endpoint for Microsoft IMAP retry.
        let tok_stop = Arc::new(AtomicBool::new(false));
        let tok_stop_srv = Arc::clone(&tok_stop);
        let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let tok_srv = std::thread::spawn(move || {
            while !tok_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                let resp =
                    json!({ "access_token": "fresh-ms-tok", "expires_in": 3600 }).to_string();
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp.len(),
                    resp
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        // Gmail loopback endpoint for Gmail -> TLS IMAP Copy/Move.
        let raw_eml = b"From: g@gmail.com\r\nSubject: Gmail To TLS\r\nMessage-ID: <g1@example.invalid>\r\n\r\nHi from Gmail\r\n";
        let raw_b64 = base64_url_encode(raw_eml);
        let g_stop = Arc::new(AtomicBool::new(false));
        let g_stop_srv = Arc::clone(&g_stop);
        let g_trashes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g_trashes_srv = Arc::clone(&g_trashes);
        let g_unlabeled = Arc::new(AtomicBool::new(false));
        let g_unlabeled_srv = Arc::clone(&g_unlabeled);
        #[allow(clippy::type_complexity)]
        let g_imported: Arc<Mutex<Option<(String, Vec<String>)>>> = Arc::new(Mutex::new(None));
        let g_imported_srv = Arc::clone(&g_imported);
        let g_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let g_port = g_listener.local_addr().unwrap().port();
        g_listener.set_nonblocking(true).unwrap();
        let g_srv = std::thread::spawn(move || {
            while !g_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = g_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let resp_json = if target == "/gmail/v1/users/me/messages/gm-1?format=raw" {
                    json!({ "id": "gm-1", "raw": raw_b64 }).to_string()
                } else if target.starts_with("/gmail/v1/users/me/messages/import") {
                    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let raw_val = v["raw"].as_str().unwrap_or("").to_owned();
                    let labels: Vec<String> = v["labelIds"]
                        .as_array()
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    *g_imported_srv.lock().unwrap() = Some((raw_val, labels));
                    json!({ "id": "gm-imp-1" }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-imp-1?format=raw" {
                    let raw_val = g_imported_srv
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|(r, _)| r.clone())
                        .unwrap_or_default();
                    json!({ "id": "gm-imp-1", "raw": raw_val }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-imp-1?format=metadata" {
                    let labels = g_imported_srv
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|(_, l)| l.clone())
                        .unwrap_or_default();
                    json!({ "id": "gm-imp-1", "labelIds": labels }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1/trash" {
                    g_trashes_srv.fetch_add(1, Ordering::SeqCst);
                    "{}".to_owned()
                } else if target == "/gmail/v1/users/me/messages/gm-1/modify" {
                    g_unlabeled_srv.store(true, Ordering::SeqCst);
                    json!({ "id": "gm-1", "labelIds": ["INBOX"] }).to_string()
                } else if target == "/gmail/v1/users/me/messages/gm-1?format=metadata" {
                    let labels = if g_unlabeled_srv.load(Ordering::SeqCst) {
                        json!(["INBOX"])
                    } else {
                        json!(["INBOX", "Label_Projects"])
                    };
                    json!({ "id": "gm-1", "labelIds": labels }).to_string()
                } else {
                    "{}".to_owned()
                };
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    resp_json.len(),
                    resp_json
                );
                let _ = s.write_all(http.as_bytes());
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({
                "imapPort": src_port,
                "destImapPort": dst_port,
                "gmailPort": g_port,
                "microsoftTokenPort": tok_port,
                "nowMs": 60_000
            })
            .to_string(),
        );

        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let opened = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "tls-oa", "messageId": "m-oa" } }),
        );
        assert_eq!(opened["value"]["ok"], true, "{opened}");

        // 1. Window::Reader must remain blocked for cross-mailbox Copy and Move.
        let reader_copy = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "destinations", "destinationAccountId": "tls-pw" } }),
        );
        assert_eq!(reader_copy["value"]["success"], false, "{reader_copy}");
        assert_eq!(reader_copy["value"]["error"]["code"], "invalid");

        // Non-loopback imap_tls=1 routes through mail-engine TLS transport (never imap_tls_unsupported).
        let bad_host = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "destinations", "items": [{ "emailId": "m-oa", "accountId": "tls-oa" }], "destinationAccountId": "tls-bad" } }),
        );
        assert_eq!(
            bad_host["value"]["data"]["copyEnabled"], false,
            "{bad_host}"
        );
        assert!(bad_host["value"]["data"]["copyReason"]
            .as_str()
            .unwrap()
            .contains("control characters"));

        // 2. External OAuth2 TLS IMAP -> External Password TLS IMAP Copy (with OAuth retry) & Move.
        let dest_check = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "destinations", "items": [{ "emailId": "m-oa", "accountId": "tls-oa" }], "destinationAccountId": "tls-pw" } }),
        );
        assert_eq!(
            dest_check["value"]["data"]["copyEnabled"], true,
            "{dest_check}"
        );

        let c_rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "review", "items": [{ "emailId": "m-oa", "accountId": "tls-oa" }], "destinationAccountId": "tls-pw", "folderId": "Archive" } }),
        );
        let c_rev_id = c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let copied = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "copy", "reviewId": c_rev_id, "emailId": "m-oa", "accountId": "tls-oa" } }),
        );
        assert_eq!(copied["value"]["data"]["status"], "copied", "{copied}");
        assert_eq!(copied["value"]["data"]["destination"]["uid"], 701);

        let m_rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxMove", "payload": { "action": "review", "items": [{ "emailId": "m-oa", "accountId": "tls-oa" }], "destinationAccountId": "tls-pw", "folderId": "Archive" } }),
        );
        let m_rev_id = m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let moved = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxMove", "payload": { "action": "move", "reviewId": m_rev_id, "emailId": "m-oa", "accountId": "tls-oa", "confirmed": true } }),
        );
        assert_eq!(moved["value"]["data"]["status"], "moved", "{moved}");
        assert_eq!(moved["value"]["data"]["sourceRemoved"], true);
        assert_eq!(moved["value"]["data"]["sourceTrashed"], true);

        // 3. Gmail API -> External Password TLS IMAP Copy & Move (removes only Label_Projects, zero /trash).
        let g_c_rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "review", "items": [{ "emailId": "m-g1", "accountId": "g1" }], "destinationAccountId": "tls-pw", "folderId": "Archive" } }),
        );
        let g_c_rev_id = g_c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let g_copied = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "copy", "reviewId": g_c_rev_id, "emailId": "m-g1", "accountId": "g1" } }),
        );
        assert_eq!(g_copied["value"]["data"]["status"], "copied", "{g_copied}");

        let g_m_rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxMove", "payload": { "action": "review", "items": [{ "emailId": "m-g1", "accountId": "g1" }], "destinationAccountId": "tls-pw", "folderId": "Archive" } }),
        );
        let g_m_rev_id = g_m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let g_moved = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxMove", "payload": { "action": "move", "reviewId": g_m_rev_id, "emailId": "m-g1", "accountId": "g1", "confirmed": true } }),
        );
        assert_eq!(g_moved["value"]["data"]["status"], "moved", "{g_moved}");
        assert_eq!(g_moved["value"]["data"]["removedLabelId"], "Label_Projects");
        assert_eq!(g_trashes.load(Ordering::SeqCst), 0);

        // 4. External Password TLS IMAP -> Gmail API Copy & Move (UID MOVE without EXPUNGE).
        let ig_c_rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "review", "items": [{ "emailId": "m-pw", "accountId": "tls-pw" }], "destinationAccountId": "g1", "folderId": "Projects" } }),
        );
        let ig_c_rev_id = ig_c_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let ig_copied = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "copy", "reviewId": ig_c_rev_id, "emailId": "m-pw", "accountId": "tls-pw" } }),
        );
        assert_eq!(
            ig_copied["value"]["data"]["status"], "copied",
            "{ig_copied}"
        );

        let ig_m_rev = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxMove", "payload": { "action": "review", "items": [{ "emailId": "m-pw", "accountId": "tls-pw" }], "destinationAccountId": "g1", "folderId": "Projects" } }),
        );
        let ig_m_rev_id = ig_m_rev["value"]["data"]["reviewId"]
            .as_str()
            .unwrap()
            .to_string();
        let ig_moved = core.reply(
            Window::Main,
            &json!({ "channel": "mail:crossMailboxMove", "payload": { "action": "move", "reviewId": ig_m_rev_id, "emailId": "m-pw", "accountId": "tls-pw", "confirmed": true } }),
        );
        assert_eq!(ig_moved["value"]["data"]["status"], "moved", "{ig_moved}");
        assert_eq!(ig_moved["value"]["data"]["sourceTrashed"], true);

        let src_cmds = src_log.lock().unwrap();
        assert!(src_cmds.iter().any(|c| c.contains("UID MOVE 10 \"Trash\"")));
        assert!(!src_cmds.iter().any(|c| c.contains("EXPUNGE")));
        let dst_cmds = dst_log.lock().unwrap();
        assert!(dst_cmds.iter().any(|c| c.contains("APPEND \"Archive\"")));
        assert!(dst_cmds.iter().any(|c| c.contains("UID FETCH 701")));

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (oa_inbox_tot, oa_inbox_unr): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'tls-oa' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let (oa_trash_tot, oa_trash_unr): (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'tls-oa' AND path = 'Trash'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let oa_src_rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = 'm-oa' AND account_id = 'tls-oa'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let oa_orphan_rows: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'tls-oa' AND (uid = 0 OR uid_validity = 0)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((oa_inbox_tot, oa_inbox_unr), (0, 0));
        assert_eq!((oa_trash_tot, oa_trash_unr), (0, 0));
        assert_eq!(oa_src_rows, 0);
        assert_eq!(oa_orphan_rows, 0);

        src_stop.store(true, Ordering::SeqCst);
        dst_stop.store(true, Ordering::SeqCst);
        tok_stop.store(true, Ordering::SeqCst);
        g_stop.store(true, Ordering::SeqCst);
        src_srv.join().unwrap();
        dst_srv.join().unwrap();
        tok_srv.join().unwrap();
        g_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_core_gmail_mark_spam_refreshes_token_sec07_creates_spam_and_restores_with_fts() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-live-gmail-spam-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-gspam', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO accounts VALUES
               ('g-spam','spam@gmail.com','spam@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',NULL,1700000000,'G',NULL,'oauth2','gmail_api',1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total) VALUES
               ('g-spam','INBOX','Inbox','inbox','INBOX',1,1,1),
               ('g-spam','[Gmail]/All Mail','All Mail','all','__gmail_all__',1,1,1);
             INSERT INTO gmail_messages VALUES ('g-spam','gm-s1',10,'[\"INBOX\",\"UNREAD\"]');
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, snippet, from_addr, from_address, date_iso, list_sort_ts, unread, text_body, gmail_id) VALUES
               ('g-spam:INBOX:gm-s1','g-spam','INBOX',10,1,'t-s1','<s1@example>','Unwanted Offer','Promo snippet','Cold Lead <promo@cold.example>','promo@cold.example','2026-12-08T00:00:00Z',1000,1,'Promo body','gm-s1'),
               ('g-spam:all:gm-s1','g-spam','[Gmail]/All Mail',10,1,'t-s1','<s1@example>','Unwanted Offer','Promo snippet','Cold Lead <promo@cold.example>','promo@cold.example','2026-12-08T00:00:00Z',1000,1,'Promo body','gm-s1');
             INSERT INTO message_fts_doc VALUES ('g-spam:INBOX:gm-s1','Unwanted Offer','Cold Lead <promo@cold.example>','Promo body');
             INSERT INTO message_fts VALUES ('unwanted','g-spam:INBOX:gm-s1','subject');",
        )
        .unwrap();
        drop(db);

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-spam.apps.googleusercontent.com", "client_secret": "sec-spam" } }).to_string(),
        );

        let tok_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tok_calls_srv = Arc::clone(&tok_calls);
        let tok_stop = Arc::new(AtomicBool::new(false));
        let tok_stop_srv = Arc::clone(&tok_stop);
        let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let tok_srv = std::thread::spawn(move || {
            while !tok_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                if clen > 0 {
                    let mut body = vec![0u8; clen];
                    let _ = reader.read_exact(&mut body);
                }
                tok_calls_srv.fetch_add(1, Ordering::SeqCst);
                let resp =
                    json!({ "access_token": "fresh-gspam-tok", "expires_in": 3600 }).to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        let g_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let g_calls_srv = Arc::clone(&g_calls);
        let g_stop = Arc::new(AtomicBool::new(false));
        let g_stop_srv = Arc::clone(&g_stop);
        let g_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let g_port = g_listener.local_addr().unwrap().port();
        g_listener.set_nonblocking(true).unwrap();
        let g_srv = std::thread::spawn(move || {
            let mut in_spam = false;
            while !g_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = g_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                let mut auth_hdr = String::new();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("authorization:") {
                        auth_hdr = h.trim().to_owned();
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                g_calls_srv.fetch_add(1, Ordering::SeqCst);
                if !auth_hdr.contains("Bearer fresh-gspam-tok") {
                    let err_body = json!({ "error": "unauthorized" }).to_string();
                    let _ = s.write_all(
                        format!(
                            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err_body.len(),
                            err_body
                        )
                        .as_bytes(),
                    );
                    continue;
                }
                let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                if v["addLabelIds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x == "SPAM"))
                {
                    in_spam = true;
                } else if v["removeLabelIds"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x == "SPAM"))
                {
                    in_spam = false;
                }
                let resp = json!({
                    "id": "gm-s1",
                    "labelIds": if in_spam { json!(["SPAM", "UNREAD"]) } else { json!(["INBOX", "UNREAD"]) }
                })
                .to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": g_port, "tokenPort": tok_port, "nowMs": 60_000 }).to_string(),
        );

        let mut effects = TestEffects::new();
        // 1. Mismatched googleClientId must fail SEC-07 before calling Gmail API.
        effects
            .write_secret(
                "g-spam",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "wrong-client.apps.googleusercontent.com",
                    "accessToken": "stale-gspam-tok",
                    "refreshToken": "rt-gspam",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 1
                })
                .to_string(),
            )
            .unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let bad_cid = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:modifyMessageLabels",
                "payload": {
                    "accountId": "g-spam",
                    "emailId": "g-spam:INBOX:gm-s1",
                    "addLabelIds": ["SPAM"],
                    "removeLabelIds": ["INBOX"]
                }
            }),
        );
        assert_eq!(bad_cid["value"]["success"], false, "{bad_cid}");
        assert_eq!(bad_cid["value"]["error"]["code"], "google_client_changed");
        assert_eq!(g_calls.load(Ordering::SeqCst), 0);

        // 2. Fix googleClientId with expired token -> auto-refreshes before modifying labels; Reader scope checked.
        core.with_effects(|e| {
            e.write_secret(
                "g-spam",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-spam.apps.googleusercontent.com",
                    "accessToken": "stale-gspam-tok",
                    "refreshToken": "rt-gspam",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 1
                })
                .to_string(),
            )
        })
        .unwrap();

        let opened = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "g-spam", "messageId": "g-spam:INBOX:gm-s1" } }),
        );
        assert_eq!(opened["value"]["ok"], true);
        let reader_wrong = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:modifyMessageLabels",
                "payload": {
                    "accountId": "g-spam",
                    "emailId": "other-msg",
                    "addLabelIds": ["SPAM"],
                    "removeLabelIds": ["INBOX"]
                }
            }),
        );
        assert_eq!(reader_wrong["value"]["success"], false);
        assert_eq!(reader_wrong["value"]["error"]["code"], "invalid");

        let marked_spam = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:modifyMessageLabels",
                "payload": {
                    "accountId": "g-spam",
                    "emailId": "g-spam:INBOX:gm-s1",
                    "addLabelIds": ["SPAM"],
                    "removeLabelIds": ["INBOX"]
                }
            }),
        );
        assert_eq!(marked_spam["value"]["success"], true, "{marked_spam}");
        assert_eq!(tok_calls.load(Ordering::SeqCst), 1);

        let persisted = core
            .with_effects(|e| e.read_secret("g-spam"))
            .unwrap()
            .unwrap();
        assert!(persisted.contains("fresh-gspam-tok"));

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let spam_folder: (String, String, i64, i64) = db
            .query_row(
                "SELECT well_known, provider_id, total, unread FROM folders WHERE account_id = 'g-spam' AND path = 'SPAM'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(spam_folder, ("junkemail".into(), "SPAM".into(), 1, 1));
        let fts_spam: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM message_fts_doc WHERE message_id = 'g-spam:SPAM:gm-s1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let fts_old: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM message_fts_doc WHERE message_id = 'g-spam:INBOX:gm-s1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((fts_spam, fts_old), (1, 0));
        drop(db);

        // 3. Not Spam restores INBOX + All Mail and syncs FTS.
        let not_spam = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:modifyMessageLabels",
                "payload": {
                    "accountId": "g-spam",
                    "emailId": "g-spam:SPAM:gm-s1",
                    "addLabelIds": ["INBOX"],
                    "removeLabelIds": ["SPAM"]
                }
            }),
        );
        assert_eq!(not_spam["value"]["success"], true, "{not_spam}");

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let inbox_counts: (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g-spam' AND path = 'INBOX'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let all_counts: (i64, i64) = db
            .query_row(
                "SELECT total, unread FROM folders WHERE account_id = 'g-spam' AND path = '[Gmail]/All Mail'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(inbox_counts, (1, 1));
        assert_eq!(all_counts, (1, 1));

        tok_stop.store(true, Ordering::SeqCst);
        g_stop.store(true, Ordering::SeqCst);
        tok_srv.join().unwrap();
        g_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_core_imap_and_outlook_xoauth2_move_undo_uidplus_and_missing_junk_guard() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-live-imap-spam-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-imap-spam', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO accounts VALUES
               ('ol-1','oa@outlook.com','oa@outlook.com','outlook','outlook.office365.com',993,1,'smtp.office365.com',587,1,'/',NULL,1700000000,'OL',NULL,'oauth2','imap',0),
               ('im-plus','plus@imap.example','plus@imap.example','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000001,'Plus',NULL,'password','imap',0),
               ('im-nojunk','nj@imap.example','nj@imap.example','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000002,'NJ',NULL,'password','imap',0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total) VALUES
               ('ol-1','INBOX','Inbox','inbox',NULL,77,1,1),
               ('ol-1','Junk Email','Junk Email','junkemail',NULL,88,0,0),
               ('im-plus','INBOX','Inbox','inbox',NULL,55,1,1),
               ('im-plus','Junk','Junk','junkemail',NULL,66,0,0),
               ('im-nojunk','INBOX','Inbox','inbox',NULL,44,1,1),
               ('im-nojunk','Trash','Trash','deleteditems',NULL,44,0,0);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, from_addr, date_iso, list_sort_ts, unread) VALUES
               ('m-ol','ol-1','INBOX',10,77,'t1','Outlook Spam','bad@spam.example','2026-12-08T00:00:00Z',1000,1),
               ('m-plus','im-plus','INBOX',20,55,'t2','UIDPLUS Spam','bad2@spam.example','2026-12-08T00:01:00Z',1001,1),
               ('m-nj','im-nojunk','INBOX',30,44,'t3','No Junk','ok@safe.example','2026-12-08T00:02:00Z',1002,1);",
        )
        .unwrap();
        drop(db);

        let caps_mode = Arc::new(std::sync::atomic::AtomicU8::new(0)); // 0: MOVE, 1: UIDPLUS only, 2: neither
        let caps_mode_srv = Arc::clone(&caps_mode);
        let cmds_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cmds_log_srv = Arc::clone(&cmds_log);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mode = caps_mode_srv.load(Ordering::SeqCst);
                let cap_str = match mode {
                    0 => "IMAP4rev1 AUTH=XOAUTH2 MOVE UIDPLUS",
                    1 => "IMAP4rev1 UIDPLUS",
                    _ => "IMAP4rev1",
                };
                let _ = s.write_all(format!("* OK [CAPABILITY {cap_str}] ready\r\n").as_bytes());
                let mut is_password_session = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        continue;
                    }
                    cmds_log_srv.lock().unwrap().push(trimmed.to_owned());
                    let Some((tag, rest)) = trimmed.split_once(' ') else {
                        break;
                    };
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("AUTHENTICATE XOAUTH2 ") {
                        let _ = s.write_all(format!("{tag} OK AUTH\r\n").as_bytes());
                    } else if upper.starts_with("LOGIN ") {
                        is_password_session = true;
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper == "CAPABILITY" {
                        let _ = s.write_all(
                            format!("* CAPABILITY {cap_str}\r\n{tag} OK CAPABILITY\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("SELECT ") {
                        let selected_uv = if upper.contains("JUNK EMAIL") {
                            88
                        } else if upper.contains("JUNK") {
                            66
                        } else if is_password_session {
                            55
                        } else {
                            77
                        };
                        let _ = s.write_all(
                            format!("* 1 EXISTS\r\n* OK [UIDVALIDITY {selected_uv}] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID MOVE 10 ") {
                        let _ = s.write_all(
                            format!("* OK [COPYUID 88 10 901] moved\r\n{tag} OK UID MOVE\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID MOVE 901 ") {
                        let _ = s.write_all(
                            format!("{tag} OK [COPYUID 77 901 902] UID MOVE\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID COPY 20 ") {
                        let _ = s.write_all(
                            format!("{tag} OK [COPYUID 66 20 501] UID COPY\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID STORE 20 +FLAGS.SILENT (\\DELETED)") {
                        let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                    } else if upper.starts_with("UID EXPUNGE 20") {
                        let _ = s.write_all(format!("{tag} OK UID EXPUNGE\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        let tok_stop = Arc::new(AtomicBool::new(false));
        let tok_stop_srv = Arc::clone(&tok_stop);
        let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let tok_srv = std::thread::spawn(move || {
            while !tok_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    }
                }
                if clen > 0 {
                    let mut body = vec![0u8; clen];
                    let _ = reader.read_exact(&mut body);
                }
                let resp =
                    json!({ "access_token": "fresh-ol-tok", "expires_in": 3600 }).to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": imap_port, "microsoftTokenPort": tok_port, "nowMs": 60_000 })
                .to_string(),
        );

        let mut effects = TestEffects::new();
        effects
            .write_secret(
                "ol-1",
                &json!({
                    "provider": "microsoft",
                    "purpose": "imap",
                    "accessToken": "expired-ol-tok",
                    "refreshToken": "rt-ol",
                    "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                    "expiresAtMs": 1
                })
                .to_string(),
            )
            .unwrap();
        effects.write_secret("im-plus", "pw-plus").unwrap();
        effects.write_secret("im-nojunk", "pw-nj").unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();

        // 1. Outlook XOAUTH2 Mark as Spam via Window::Reader (bound to m-ol): refreshes OAuth, runs UID MOVE, updates uid=901, closes mail_actions, syncs FTS.
        let open_r = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "ol-1", "messageId": "m-ol" } }),
        );
        assert_eq!(open_r["value"]["ok"], true);
        let spam_ol = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:moveToFolder",
                "payload": { "accountId": "ol-1", "emailId": "m-ol", "targetFolderId": "Junk Email" }
            }),
        );
        assert_eq!(spam_ol["value"]["success"], true, "{spam_ol}");
        assert_eq!(
            spam_ol["value"]["data"]["pending"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(
            spam_ol["value"]["data"]["outcomes"][0]["status"],
            "completed"
        );
        let op_id = spam_ol["value"]["data"]["opIds"][0]
            .as_str()
            .unwrap()
            .to_owned();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (fp, uid, uv): (String, i64, i64) = db
            .query_row(
                "SELECT folder_path, uid, uid_validity FROM messages WHERE id = 'm-ol'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((fp.as_str(), uid, uv), ("Junk Email", 901, 88));
        let pending_ol: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE account_id = 'ol-1' AND phase IN ('accepted', 'publishing')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending_ol, 0);
        let query_fts_ol = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM message_fts_doc WHERE message_id = 'm-ol'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let mut fts_ol = query_fts_ol(&db);
        if fts_ol == 0 {
            assert!(
                !core.fts_catch_up_clean.load(Ordering::SeqCst) || core.has_pending_fts_resync(),
                "m-ol missing from message_fts_doc without pending FTS catch-up"
            );
            drop(db);
            for _ in 0..8 {
                let _ = core.run_fts_catch_up_slice();
                let check = Connection::open(dir.join("mail.sqlite")).unwrap();
                fts_ol = query_fts_ol(&check);
                if fts_ol == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        } else {
            drop(db);
        }
        assert_eq!(fts_ol, 1);

        // 2. Reader rejects mail:undoRemoval; Main executes undoRemoval -> UID MOVE 901 "INBOX" -> uid=902.
        let reader_undo = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:undoRemoval", "payload": { "opIds": [op_id] } }),
        );
        assert_eq!(reader_undo["value"]["success"], false);
        assert_eq!(reader_undo["value"]["error"]["code"], "invalid");

        let undo_ol = core.reply(
            Window::Main,
            &json!({ "channel": "mail:undoRemoval", "payload": { "opIds": [op_id] } }),
        );
        assert_eq!(undo_ol["value"]["success"], true, "{undo_ol}");
        assert_eq!(
            undo_ol["value"]["data"]["outcomes"][0]["status"],
            "completed"
        );
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (fp_u, uid_u): (String, i64) = db
            .query_row(
                "SELECT folder_path, uid FROM messages WHERE id = 'm-ol'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((fp_u.as_str(), uid_u), ("INBOX", 902));
        drop(db);

        // 3. IMAP server with UIDPLUS only (no MOVE): runs UID COPY -> UID STORE \Deleted -> UID EXPUNGE 20 (never bare EXPUNGE).
        caps_mode.store(1, Ordering::SeqCst);
        let plus_mv = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:moveToFolder",
                "payload": { "accountId": "im-plus", "emailId": "m-plus", "targetFolderId": "Junk" }
            }),
        );
        assert_eq!(plus_mv["value"]["success"], true, "{plus_mv}");
        assert_eq!(
            plus_mv["value"]["data"]["outcomes"][0]["status"],
            "completed"
        );
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (fp_p, uid_p): (String, i64) = db
            .query_row(
                "SELECT folder_path, uid FROM messages WHERE id = 'm-plus'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((fp_p.as_str(), uid_p), ("Junk", 501));
        drop(db);

        // 4. IMAP server with neither MOVE nor UIDPLUS: refuses, rolls back local projection, closes action, never calls EXPUNGE.
        caps_mode.store(2, Ordering::SeqCst);
        let no_cap = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:moveToFolder",
                "payload": { "accountId": "im-plus", "emailId": "m-plus", "targetFolderId": "INBOX" }
            }),
        );
        assert_eq!(no_cap["value"]["success"], true, "{no_cap}");
        assert_eq!(no_cap["value"]["data"]["outcomes"][0]["status"], "failed");
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let fp_after_fail: String = db
            .query_row(
                "SELECT folder_path FROM messages WHERE id = 'm-plus'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fp_after_fail, "Junk");
        let pending_plus: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE account_id = 'im-plus' AND phase IN ('accepted', 'publishing')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending_plus, 0);
        drop(db);

        // 5. IMAP account with no Junk folder returns exact non-destructive error and keeps original in INBOX.
        let no_junk = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:moveToFolder",
                "payload": { "accountId": "im-nojunk", "emailId": "m-nj", "targetWellKnown": "junkemail" }
            }),
        );
        assert_eq!(no_junk["value"]["success"], false);
        assert_eq!(no_junk["value"]["error"]["code"], "no_junk_folder");
        assert!(no_junk["value"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Create a “Junk” folder"));

        let cmds = cmds_log.lock().unwrap();
        assert!(cmds
            .iter()
            .any(|c| c.contains("UID MOVE 10 \"Junk Email\"")));
        assert!(cmds.iter().any(|c| c.contains("UID MOVE 901 \"INBOX\"")));
        assert!(cmds.iter().any(|c| c.contains("UID COPY 20 \"Junk\"")));
        assert!(cmds.iter().any(|c| c.contains("UID EXPUNGE 20")));
        assert!(!cmds.iter().any(|c| c.ends_with(" EXPUNGE")));

        stop.store(true, Ordering::SeqCst);
        tok_stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        tok_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_core_imap_sync_executes_inbox_rules_and_advances_since_uid() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-live-imap-rules-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-imap-rules', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER, uid_cursor INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE inbox_rules (account_id TEXT NOT NULL, id TEXT NOT NULL, name TEXT NOT NULL DEFAULT '', enabled INTEGER NOT NULL DEFAULT 1, match_json TEXT NOT NULL, actions_json TEXT NOT NULL, since_uid INTEGER NOT NULL DEFAULT 0, position INTEGER NOT NULL DEFAULT 0, updated_at TEXT NOT NULL, PRIMARY KEY (account_id, id));
             INSERT INTO accounts VALUES
               ('im-r','r@imap.example','r@imap.example','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'R',NULL,'password','imap',0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total, uid_cursor) VALUES
               ('im-r','INBOX','Inbox','inbox',NULL,55,0,0,10),
               ('im-r','Junk','Junk','junkemail',NULL,66,0,0,0);
             INSERT INTO inbox_rules (account_id, id, name, enabled, match_json, actions_json, since_uid, position, updated_at) VALUES
               ('im-r','rule-block-1','Blocked sender: spam@noisy.example',1,'{\"from\":\"spam@noisy.example\"}','{\"markRead\":true,\"moveToId\":\"Junk\",\"stopProcessing\":true}',10,1,'2026-12-09T00:00:00Z');",
        )
        .unwrap();
        drop(db);

        // Server state: INBOX starts with UID 10 (<= since_uid), 11 (from spam@noisy.example), 12 (from friend@ok.example).
        let inbox_uids: Arc<Mutex<Vec<i64>>> = Arc::new(Mutex::new(vec![10, 11, 12]));
        let inbox_uids_srv = Arc::clone(&inbox_uids);
        let cmds_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cmds_log_srv = Arc::clone(&cmds_log);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        continue;
                    }
                    cmds_log_srv.lock().unwrap().push(trimmed.to_owned());
                    let Some((tag, rest)) = trimmed.split_once(' ') else {
                        break;
                    };
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let cnt = if upper.contains("JUNK") {
                            1
                        } else {
                            inbox_uids_srv.lock().unwrap().len()
                        };
                        let uv = if upper.contains("JUNK") { 66 } else { 55 };
                        let _ = s.write_all(
                            format!("* {cnt} EXISTS\r\n* OK [UIDVALIDITY {uv}] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "UID SEARCH ALL" {
                        let uids = inbox_uids_srv.lock().unwrap().clone();
                        let joined = uids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let _ = s.write_all(
                            format!("* SEARCH {joined}\r\n{tag} OK UID SEARCH\r\n").as_bytes(),
                        );
                    } else if let Some(after) = upper.strip_prefix("UID SEARCH UID ") {
                        let start = after
                            .split(':')
                            .next()
                            .and_then(|n| n.trim().parse::<i64>().ok())
                            .unwrap_or(1);
                        let uids: Vec<i64> = inbox_uids_srv
                            .lock()
                            .unwrap()
                            .iter()
                            .copied()
                            .filter(|u| *u >= start)
                            .collect();
                        let joined = uids
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" ");
                        let _ = s.write_all(
                            format!("* SEARCH {joined}\r\n{tag} OK UID SEARCH\r\n").as_bytes(),
                        );
                    } else if let Some(after) = upper.strip_prefix("UID FETCH ") {
                        let req_spec = after.split_whitespace().next().unwrap_or("");
                        let req_uids: Vec<i64> = req_spec
                            .split(',')
                            .filter_map(|p| p.trim().parse::<i64>().ok())
                            .collect();
                        let uids: Vec<i64> = inbox_uids_srv
                            .lock()
                            .unwrap()
                            .iter()
                            .copied()
                            .filter(|u| req_uids.is_empty() || req_uids.contains(u))
                            .collect();
                        let flags_only = upper.contains("(UID FLAGS)");
                        for (idx, uid) in uids.iter().enumerate() {
                            if flags_only {
                                let _ = s.write_all(
                                    format!("* {} FETCH (UID {uid} FLAGS ())\r\n", idx + 1)
                                        .as_bytes(),
                                );
                                continue;
                            }
                            let (from, subj) = match uid {
                                10 => ("Old Spam <spam@noisy.example>", "Old Before Rule"),
                                11 | 13 => ("Noisy <spam@noisy.example>", "New Spam"),
                                _ => ("Friend <friend@ok.example>", "Hello"),
                            };
                            let hdr = format!("From: {from}\r\nSubject: {subj}\r\nMessage-ID: <m{uid}@example>\r\n\r\n");
                            let _ = s.write_all(
                                format!(
                                    "* {} FETCH (UID {uid} FLAGS () BODY[HEADER] {{{}}}\r\n{hdr} BODY[TEXT] {{4}}\r\nBody)\r\n",
                                    idx + 1,
                                    hdr.len()
                                )
                                .as_bytes(),
                            );
                        }
                        let _ = s.write_all(format!("{tag} OK UID FETCH\r\n").as_bytes());
                    } else if upper.starts_with("UID STORE 11 +FLAGS.SILENT (\\SEEN)") {
                        let _ = s.write_all(format!("{tag} OK UID STORE\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE 11 \"JUNK\"") {
                        inbox_uids_srv.lock().unwrap().retain(|&u| u != 11);
                        let _ = s.write_all(
                            format!("{tag} OK [COPYUID 66 11 950] UID MOVE\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID MOVE 950 \"INBOX\"") {
                        inbox_uids_srv.lock().unwrap().push(13);
                        let _ = s.write_all(
                            format!("{tag} OK [COPYUID 55 950 13] UID MOVE\r\n").as_bytes(),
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

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": imap_port, "nowMs": 60_000 }).to_string(),
        );
        let mut effects = TestEffects::new();
        effects.write_secret("im-r", "pw-r").unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();

        // 1. Sync INBOX -> rule executes on UID 11 (> since_uid 10), leaves UID 10 & 12 in INBOX, advances since_uid=12.
        let sync1 = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "im-r", "folderId": "INBOX", "limit": 50 } }),
        );
        assert_eq!(sync1["value"]["success"], true, "{sync1}");
        let inbox_emails = sync1["value"]["data"]["emails"].as_array().unwrap();
        assert_eq!(inbox_emails.len(), 2, "{sync1}");

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let (junk_fp, junk_uid, junk_unr): (String, i64, i64) = db
            .query_row(
                "SELECT folder_path, uid, unread FROM messages WHERE account_id = 'im-r' AND subject = 'New Spam'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((junk_fp.as_str(), junk_uid, junk_unr), ("Junk", 950, 0));
        let since_after_sync1: i64 = db
            .query_row(
                "SELECT since_uid FROM inbox_rules WHERE account_id = 'im-r' AND id = 'rule-block-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(since_after_sync1, 12);
        drop(db);

        // 2. User clicks Not Spam -> moves UID 950 from Junk back to INBOX (assigned UID 13); since_uid advances to 13!
        let not_spam = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:moveToFolder",
                "payload": {
                    "accountId": "im-r",
                    "emailId": "im-r:imap:55:11",
                    "targetFolderId": "INBOX"
                }
            }),
        );
        assert_eq!(not_spam["value"]["success"], true, "{not_spam}");

        // 3. Re-sync INBOX -> UID 13 is NOT re-moved to Junk!
        let sync2 = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "im-r", "folderId": "INBOX", "limit": 50 } }),
        );
        assert_eq!(sync2["value"]["success"], true, "{sync2}");
        assert_eq!(
            sync2["value"]["data"]["emails"].as_array().unwrap().len(),
            3
        );

        let cmds = cmds_log.lock().unwrap();
        assert_eq!(
            cmds.iter()
                .filter(|c| c.contains("UID MOVE 11 \"Junk\""))
                .count(),
            1
        );
        assert_eq!(
            cmds.iter()
                .filter(|c| c.contains("UID MOVE 13 \"Junk\""))
                .count(),
            0
        );

        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w1_hf1_list_from_network_orders_accounts_updated_with_virtual_folders_and_preserves_cached_error(
    ) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w1hf1-sync-e2e-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-w1hf1-e2e', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 0, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, synced_at INTEGER);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO accounts VALUES ('imap-hf1','hf1@example.test','hf1@example.test','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'HF1',NULL,'password','imap',0);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total)
             VALUES ('imap-hf1','INBOX','Inbox','inbox',NULL,0,0,0);"
        )
        .unwrap();
        drop(db);

        let mut effects = TestEffects::new();
        effects.write_secret("imap-hf1", "pw-hf1").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let srv = std::thread::spawn(move || {
            let hdr = b"From: Alice <alice@example.test>\r\nSubject: LiveFtsToken\r\nDate: Mon, 08 Dec 2026 09:00:00 +0000\r\nMessage-ID: <hf1@example.test>\r\n\r\n";
            let body = b"Fresh message body";
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK hf1 IMAP\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let tag = cmd.split_whitespace().next().unwrap_or("");
                    if cmd.starts_with("A001 LOGIN ") {
                        let _ = s.write_all(b"A001 OK LOGIN\r\n");
                    } else if cmd.starts_with("A002 SELECT ") {
                        let _ = s.write_all(
                            b"* 1 EXISTS\r\n* OK [UIDVALIDITY 88] ok\r\nA002 OK SELECT\r\n",
                        );
                    } else if cmd.ends_with("UID SEARCH ALL") {
                        let _ =
                            s.write_all(format!("* SEARCH 1\r\n{tag} OK SEARCH\r\n").as_bytes());
                    } else if cmd.contains("UID FETCH ") {
                        let mut out = Vec::new();
                        out.extend_from_slice(
                            format!(
                                "* 1 FETCH (UID 1 FLAGS () BODY[HEADER] {{{}}}\r\n",
                                hdr.len()
                            )
                            .as_bytes(),
                        );
                        out.extend_from_slice(hdr);
                        out.extend_from_slice(
                            format!(" BODY[TEXT]<0> {{{}}}\r\n", body.len()).as_bytes(),
                        );
                        out.extend_from_slice(body);
                        out.extend_from_slice(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                        let _ = s.write_all(&out);
                    } else if cmd.ends_with("LOGOUT") {
                        let _ = s.write_all(format!("{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": port, "nowMs": 80_000 }).to_string(),
        );
        morrow_mail_engine::transport::set_online(true);

        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        for ev_ch in [
            "mail:syncStatus",
            "mail:accountsUpdated",
            "mail:emailsUpdated",
            "mail:bodySyncStatus",
        ] {
            let sub = core.reply(
                Window::Main,
                &json!({ "operation": "subscribe", "channel": ev_ch }),
            );
            assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");
        }
        let ok_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromNetwork",
                "payload": { "accountId": "imap-hf1", "folderId": "INBOX", "limit": 20 }
            }),
        );
        assert_eq!(ok_reply["value"]["success"], true, "{ok_reply}");
        assert_eq!(ok_reply["value"]["data"]["total"], 1);
        assert_eq!(ok_reply["value"]["data"]["sync"]["state"], "done");
        let first_success_at = ok_reply["value"]["data"]["sync"]["lastSuccessAt"]
            .as_i64()
            .expect("lastSuccessAt");
        assert!(first_success_at > 0);

        let events = ok_reply["events"].as_array().expect("sync events");
        let sync_states: Vec<&str> = events
            .iter()
            .filter(|ev| ev["channel"] == "mail:syncStatus")
            .filter_map(|ev| ev["payload"]["state"].as_str())
            .collect();
        assert_eq!(sync_states, vec!["syncing", "done"], "{events:?}");

        let accts_idx = events
            .iter()
            .position(|ev| ev["channel"] == "mail:accountsUpdated")
            .expect("mail:accountsUpdated emitted");
        let done_idx = events
            .iter()
            .position(|ev| ev["channel"] == "mail:syncStatus" && ev["payload"]["state"] == "done")
            .expect("mail:syncStatus done emitted");
        assert!(
            accts_idx > done_idx,
            "mail:accountsUpdated must be emitted after sync completes and FTS finishes: {events:?}"
        );
        let primary_folders = events[accts_idx]["payload"]["accounts"][0]["folders"]["primary"]
            .as_array()
            .expect("primary folders");
        assert!(
            primary_folders
                .iter()
                .any(|f| f["id"] == "__morrow_starred__")
                && primary_folders
                    .iter()
                    .any(|f| f["id"] == "__morrow_unread__"),
            "mail:accountsUpdated must include virtual folders: {primary_folders:?}"
        );
        assert!(
            events.iter().any(|ev| {
                ev["channel"] == "mail:emailsUpdated"
                    && ev["payload"]["accountId"] == "imap-hf1"
                    && ev["payload"]["folderId"] == "INBOX"
            }),
            "expected mail:emailsUpdated: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|ev| ev["channel"] == "mail:bodySyncStatus"),
            "expected mail:bodySyncStatus: {events:?}"
        );

        // Verify FTS already indexed the new message synchronously before accountsUpdated.
        let search_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": { "accountId": "imap-hf1", "query": "LiveFtsToken" }
            }),
        );
        assert_eq!(search_reply["value"]["success"], true);
        assert_eq!(search_reply["value"]["data"].as_array().unwrap().len(), 1);

        // mail:listFromCache includes current data.sync snapshot.
        let cache_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "imap-hf1", "folderId": "INBOX", "limit": 20 }
            }),
        );
        assert_eq!(cache_reply["value"]["data"]["sync"]["state"], "done");

        // Stop IMAP server to force sync error with non-empty cache.
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();

        let err_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromNetwork",
                "payload": { "accountId": "imap-hf1", "folderId": "INBOX", "limit": 20 }
            }),
        );
        assert_eq!(err_reply["value"]["success"], true, "{err_reply}");
        assert_eq!(err_reply["value"]["data"]["total"], 1);
        assert_eq!(err_reply["value"]["data"]["sync"]["state"], "error");
        assert_eq!(
            err_reply["value"]["data"]["sync"]["lastSuccessAt"],
            first_success_at
        );
        assert!(
            err_reply["value"]["data"]["sync"]["lastError"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{err_reply}"
        );

        let status_after = core.reply(Window::Main, &json!({ "channel": "mail:getSyncStatus" }));
        assert_eq!(status_after["value"]["data"]["state"], "error");
        assert_eq!(
            status_after["value"]["data"]["lastSuccessAt"],
            first_success_at
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s1_all_14_mailbox_state_channels_offline_flush_and_ms_graph_refresh() {
        use std::sync::atomic::AtomicUsize;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                morrow_mail_engine::transport::set_online(true);
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w3s1-e2e-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-w3s1', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 1, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, uid_cursor INTEGER DEFAULT 0, synced_at INTEGER DEFAULT 0);
             CREATE TABLE gmail_messages (account_id TEXT, provider_id TEXT, local_uid INTEGER, labels_json TEXT, PRIMARY KEY (account_id, provider_id));
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO accounts VALUES
               ('im-w3','im@example.test','im@example.test','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'IM',NULL,'password','imap',1),
               ('g-w3','g@gmail.com','g@gmail.com','gmail','imap.gmail.com',993,1,'smtp.gmail.com',465,1,'/',NULL,1700000000,'G',NULL,'oauth2','gmail_api',1),
               ('ms-ol','ms@outlook.com','ms@outlook.com','outlook','outlook.office365.com',993,1,'smtp.office365.com',587,1,'/',NULL,1700000000,'MS',NULL,'oauth2','imap',1),
               ('ms-only','msonly@outlook.com','msonly@outlook.com','outlook','outlook.office365.com',993,1,'smtp.office365.com',587,1,'/',NULL,1700000000,'MSOnly',NULL,'oauth2','imap',1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total) VALUES
               ('im-w3','INBOX','Inbox','inbox','',1,5,5),
               ('im-w3','Archive','Archive','archive','',1,0,0),
               ('im-w3','Trash','Trash','deleteditems','',1,0,1),
               ('im-w3','Custom','Custom','','',1,0,0),
               ('g-w3','INBOX','Inbox','inbox','INBOX',1,2,2),
               ('g-w3','[Gmail]/All Mail','All Mail','all','__gmail_all__',1,0,0),
               ('g-w3','Trash','Trash','deleteditems','TRASH',1,0,0),
               ('g-w3','Projects','Projects','','Label_Proj',1,0,0),
               ('ms-ol','INBOX','Inbox','inbox','Folder_Inbox',1,1,1),
               ('ms-ol','Projects','Projects','','Folder_Proj',1,0,0),
               ('ms-only','INBOX','Inbox','inbox','Folder_Inbox',1,0,0);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, snippet, from_addr, from_address, date_iso, list_sort_ts, unread, starred, text_body, gmail_id) VALUES
               ('im-1','im-w3','INBOX',101,1,'t-im-1','<im1@x>','Imap 1','S','a@x','a@x','2026-12-09T00:00:00Z',100,1,0,'B1',NULL),
               ('im-2','im-w3','INBOX',102,1,'t-im-2','<im2@x>','Imap 2','S','a@x','a@x','2026-12-09T00:00:00Z',101,1,0,'B2',NULL),
               ('im-3','im-w3','INBOX',103,1,'t-im-2','<im3@x>','Imap 3','S','a@x','a@x','2026-12-09T00:00:00Z',102,1,0,'B3',NULL),
               ('im-4','im-w3','INBOX',104,1,'t-im-4','<im4@x>','Imap 4','S','a@x','a@x','2026-12-09T00:00:00Z',103,1,0,'B4',NULL),
               ('im-5','im-w3','INBOX',105,1,'t-im-5','<im5@x>','Imap 5','S','a@x','a@x','2026-12-09T00:00:00Z',104,1,0,'B5',NULL),
               ('im-trash','im-w3','Trash',106,1,'t-im-6','<im6@x>','Imap Trash','S','a@x','a@x','2026-12-09T00:00:00Z',105,0,0,'B6',NULL),
               ('g-1','g-w3','INBOX',201,1,'t-g-1','<g1@x>','Gmail 1','S','a@x','a@x','2026-12-09T00:00:00Z',200,1,0,'GB1','gm-w3-1'),
               ('g-2','g-w3','INBOX',202,1,'t-g-2','<g2@x>','Gmail 2','S','a@x','a@x','2026-12-09T00:00:00Z',201,1,0,'GB2','gm-w3-2'),
               ('ms-m1','ms-ol','INBOX',301,1,'t-ms-1','<ms-rfc-1@outlook.com>','MS 1','S','a@x','a@x','2026-12-09T00:00:00Z',300,1,0,'MSB',NULL);
             INSERT INTO gmail_messages VALUES
               ('g-w3','gm-w3-1',1,'[\"INBOX\",\"UNREAD\"]'),
               ('g-w3','gm-w3-2',2,'[\"INBOX\",\"UNREAD\"]');",
        )
        .unwrap();
        drop(db);

        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-w3s1.apps.googleusercontent.com", "client_secret": "sec-w3s1" } }).to_string(),
        );

        let imap_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let imap_cmds_srv = Arc::clone(&imap_cmds);
        let imap_stop = Arc::new(AtomicBool::new(false));
        let imap_stop_srv = Arc::clone(&imap_stop);
        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            let mut next_uid = 800i64;
            let mut inbox_restored_uid: Option<i64> = None;
            let mut restored_seen = false;
            let mut restored_flagged = false;
            while !imap_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 MOVE UIDPLUS] ready\r\n");
                let mut rdr = StdBufReader::new(s.try_clone().unwrap());
                loop {
                    let mut line = String::new();
                    if rdr.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let tr = line.trim().to_owned();
                    imap_cmds_srv.lock().unwrap().push(tr.clone());
                    let mut parts = tr.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("A001");
                    let rest = parts.next().unwrap_or("");
                    let upper = rest.to_ascii_uppercase();
                    if upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT") {
                        let _ = s.write_all(
                            format!("* 1 EXISTS\r\n* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID SEARCH") {
                        let search_list = match inbox_restored_uid {
                            Some(u) => format!("101 {u}"),
                            None => "101".to_owned(),
                        };
                        let _ = s.write_all(
                            format!("* SEARCH {search_list}\r\n{tag} OK SEARCH\r\n").as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH") {
                        let raw = "From: a@x\r\nSubject: Imap 1\r\nDate: Mon, 9 Dec 2026 00:00:00 +0000\r\nMessage-ID: <im1@x>\r\n\r\nB1";
                        let mut out = format!(
                            "* 1 FETCH (UID 101 FLAGS () INTERNALDATE \"09-Dec-2026 00:00:00 +0000\" BODY[HEADER] {{{}}}\r\n{raw})\r\n",
                            raw.len()
                        );
                        if let Some(u) = inbox_restored_uid {
                            let mut fl = Vec::new();
                            if restored_seen {
                                fl.push("\\Seen");
                            }
                            if restored_flagged {
                                fl.push("\\Flagged");
                            }
                            let raw7 = "From: a@x\r\nSubject: T7\r\nDate: Mon, 9 Dec 2026 00:00:00 +0000\r\nMessage-ID: <im7@x>\r\n\r\nB7";
                            out.push_str(&format!(
                                "* 2 FETCH (UID {u} FLAGS ({}) INTERNALDATE \"09-Dec-2026 00:00:00 +0000\" BODY[HEADER] {{{}}}\r\n{raw7})\r\n",
                                fl.join(" "),
                                raw7.len()
                            ));
                        }
                        out.push_str(&format!("{tag} OK FETCH\r\n"));
                        let _ = s.write_all(out.as_bytes());
                    } else if upper.starts_with("UID STORE") || upper.starts_with("UID EXPUNGE") {
                        if let Some(u) = inbox_restored_uid {
                            if upper.contains(&format!("UID STORE {u} ")) {
                                if upper.contains("+FLAGS.SILENT (\\SEEN)") {
                                    restored_seen = true;
                                }
                                if upper.contains("+FLAGS.SILENT (\\FLAGGED)") {
                                    restored_flagged = true;
                                }
                            }
                        }
                        let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                    } else if upper.starts_with("UID MOVE") {
                        next_uid += 1;
                        if upper.contains("\"INBOX\"") {
                            inbox_restored_uid = Some(next_uid);
                        }
                        let uid_tok = rest.split_whitespace().nth(2).unwrap_or("1");
                        let _ = s.write_all(
                            format!("* OK [COPYUID 1 {uid_tok} {next_uid}] moved\r\n{tag} OK UID MOVE\r\n")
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
        let http_calls = Arc::new(Mutex::new(Vec::<(String, String, Value)>::new()));
        let http_calls_srv = Arc::clone(&http_calls);
        let ms_tok_calls = Arc::new(AtomicUsize::new(0));
        let ms_tok_calls_srv = Arc::clone(&ms_tok_calls);
        let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let http_port = http_listener.local_addr().unwrap().port();
        http_listener.set_nonblocking(true).unwrap();
        let http_srv = std::thread::spawn(move || {
            while !http_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = http_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut rdr = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if rdr.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut clen = 0usize;
                let mut auth_hdr = String::new();
                loop {
                    let mut h = String::new();
                    if rdr.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    let lower = h.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        clen = v.trim().parse().unwrap_or(0);
                    } else if lower.starts_with("authorization:") {
                        auth_hdr = h.trim().to_owned();
                    }
                }
                let mut body = vec![0u8; clen];
                if clen > 0 {
                    let _ = rdr.read_exact(&mut body);
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let target = parts.next().unwrap_or("").to_owned();
                let body_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

                let resp = if target == "/ms-token"
                    || (method == "POST"
                        && !target.contains("/gmail/")
                        && !target.contains("/v1.0/"))
                {
                    ms_tok_calls_srv.fetch_add(1, Ordering::SeqCst);
                    json!({
                        "access_token": "ms-graph-fresh",
                        "refresh_token": "ms-bundle-rt-new",
                        "expires_in": 3600
                    })
                    .to_string()
                } else if target.starts_with("/v1.0/me/") {
                    http_calls_srv.lock().unwrap().push((
                        method.clone(),
                        target.clone(),
                        body_val.clone(),
                    ));
                    if !auth_hdr.contains("Bearer ms-graph-fresh") {
                        let err = json!({ "error": "bad_token" }).to_string();
                        let _ = s.write_all(
                            format!("HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", err.len(), err)
                                .as_bytes(),
                        );
                        continue;
                    }
                    if method == "GET" && target == "/v1.0/me/mailFolders" {
                        json!({ "value": [{ "id": "Folder_Inbox", "displayName": "Inbox" }, { "id": "Folder_Proj", "displayName": "Projects" }] }).to_string()
                    } else if method == "POST" && target == "/v1.0/me/mailFolders" {
                        json!({ "id": "Folder_New", "displayName": body_val["displayName"] })
                            .to_string()
                    } else if method == "GET" && target.starts_with("/v1.0/me/messages?") {
                        json!({ "value": [{ "id": "graph-msg-1", "parentFolderId": "Folder_Inbox" }] }).to_string()
                    } else if method == "POST" && target == "/v1.0/me/messages/graph-msg-1/move" {
                        json!({ "id": "graph-msg-1", "parentFolderId": "Folder_Proj" }).to_string()
                    } else {
                        "{}".to_owned()
                    }
                } else {
                    http_calls_srv.lock().unwrap().push((
                        method.clone(),
                        target.clone(),
                        body_val.clone(),
                    ));
                    if target.ends_with("/modify") {
                        json!({ "id": "gm-w3-1", "labelIds": ["INBOX"] }).to_string()
                    } else {
                        "{}".to_owned()
                    }
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp.len(),
                        resp
                    )
                    .as_bytes(),
                );
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({
                "imapPort": imap_port,
                "gmailPort": http_port,
                "microsoftTokenPort": http_port,
                "nowMs": 100_000
            })
            .to_string(),
        );

        let mut effects = TestEffects::new();
        effects.write_secret("im-w3", "pw-w3").unwrap();
        effects
            .write_secret(
                "g-w3",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-w3s1.apps.googleusercontent.com",
                    "accessToken": "g-fresh",
                    "refreshToken": "g-rt",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        effects
            .write_secret(
                "ms-ol",
                &json!({
                    "provider": "microsoft",
                    "purpose": "imap",
                    "accessToken": "ms-imap-only-tok",
                    "refreshToken": "ms-imap-rt",
                    "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        effects
            .write_secret(
                "ms-ol:bundle",
                &json!({
                    "provider": "microsoft",
                    "purpose": "bundle",
                    "accessToken": "ms-graph-expired",
                    "refreshToken": "ms-bundle-rt",
                    "grantedScopes": "Mail.ReadWrite Mail.Send offline_access",
                    "apiBaseUrl": format!("http://127.0.0.1:{http_port}/v1.0/me"),
                    "expiresAtMs": 1
                })
                .to_string(),
            )
            .unwrap();
        effects
            .write_secret(
                "ms-only",
                &json!({
                    "provider": "microsoft",
                    "purpose": "imap",
                    "accessToken": "ms-only-imap-tok",
                    "refreshToken": "ms-only-rt",
                    "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                    "apiBaseUrl": format!("http://127.0.0.1:{http_port}/v1.0/me"),
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();

        // 1. All 14 mailbox-state channels on IMAP settle cleanly with 0 remaining accepted rows.
        for (ch, pl) in [
            (
                "mail:markRead",
                json!({ "emailId": "im-1", "isRead": true }),
            ),
            (
                "mail:markReadBatch",
                json!({ "items": [{ "emailId": "im-2" }], "isRead": true }),
            ),
            (
                "mail:toggleStar",
                json!({ "emailId": "im-1", "isStarred": true }),
            ),
            (
                "mail:toggleStarBatch",
                json!({ "items": [{ "emailId": "im-2" }], "isStarred": true }),
            ),
            ("mail:archive", json!({ "emailId": "im-1" })),
            (
                "mail:archiveBatch",
                json!({ "items": [{ "emailId": "im-4" }] }),
            ),
            (
                "mail:threadArchive",
                json!({ "accountId": "im-w3", "threadId": "t-im-2" }),
            ),
            (
                "mail:moveToFolder",
                json!({ "emailId": "im-5", "targetFolderId": "Custom" }),
            ),
            ("mail:delete", json!({ "emailId": "im-5" })),
            (
                "mail:deleteBatch",
                json!({ "items": [{ "emailId": "im-trash" }], "folderWellKnownName": "deleteditems" }),
            ),
        ] {
            let r = core.reply(Window::Main, &json!({ "channel": ch, "payload": pl }));
            assert_eq!(r["value"]["success"], true, "{ch} failed: {r}");
            assert_eq!(
                r["value"]["data"]["pending"].as_array().unwrap().len(),
                0,
                "{ch} left pending actions: {r}"
            );
        }
        // threadTrash & undoRemoval
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, unread, starred, is_draft)
             VALUES ('im-7','im-w3','INBOX',107,1,'t-im-7','T7','2026-12-09T00:00:00Z',107,1,0,0)",
            [],
        )
        .unwrap();
        drop(db);
        let tt = core.reply(
            Window::Main,
            &json!({ "channel": "mail:threadTrash", "payload": { "accountId": "im-w3", "threadId": "t-im-7" } }),
        );
        assert_eq!(tt["value"]["success"], true, "{tt}");
        let tt_op = tt["value"]["data"]["opIds"][0].as_str().unwrap().to_owned();
        let undo_im = core.reply(
            Window::Main,
            &json!({ "channel": "mail:undoRemoval", "payload": { "opIds": [tt_op] } }),
        );
        assert_eq!(undo_im["value"]["success"], true, "{undo_im}");
        assert_eq!(
            undo_im["value"]["data"]["outcomes"][0]["status"],
            "completed"
        );

        // snoozeThread & unsnoozeThread leave 0 accepted rows
        let future_snooze_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .saturating_add(std::time::Duration::from_secs(3600))
            .as_millis() as i64;
        let future_snooze_iso =
            morrow_mailbox_state::actions::format_iso8601_millis(future_snooze_ms);
        let sn = core.reply(
            Window::Main,
            &json!({ "channel": "mail:snoozeThread", "payload": { "accountId": "im-w3", "threadId": "t-im-7", "snoozedUntil": future_snooze_iso } }),
        );
        assert_eq!(sn["value"]["success"], true, "{sn}");
        let usn = core.reply(
            Window::Main,
            &json!({ "channel": "mail:unsnoozeThread", "payload": { "accountId": "im-w3", "threadId": "t-im-7" } }),
        );
        assert_eq!(usn["value"]["success"], true, "{usn}");

        // 2. Gmail API channels publish via messages.modify, clear mail_actions, and unblock gmail_migration_blockers.
        for (ch, pl) in [
            ("mail:markRead", json!({ "emailId": "g-1", "isRead": true })),
            (
                "mail:toggleStar",
                json!({ "emailId": "g-1", "isStarred": true }),
            ),
            ("mail:archive", json!({ "emailId": "g-1" })),
            (
                "mail:moveToFolder",
                json!({ "emailId": "g-2", "targetFolderId": "Projects" }),
            ),
            ("mail:delete", json!({ "emailId": "g-2" })),
        ] {
            let r = core.reply(Window::Main, &json!({ "channel": ch, "payload": pl }));
            assert_eq!(r["value"]["success"], true, "gmail {ch} failed: {r}");
            assert_eq!(r["value"]["data"]["pending"].as_array().unwrap().len(), 0);
        }
        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let open_actions: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE phase IN ('accepted', 'publishing')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open_actions, 0);
        assert_eq!(
            morrow_mail_engine::storage::gmail_migration_blockers(&db, "g-w3"),
            0
        );
        drop(db);

        // 3. Offline -> Online listFromNetwork flushes accepted actions BEFORE sync_imap_folder!
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": false } }),
        );
        let off_read = core.reply(
            Window::Main,
            &json!({ "channel": "mail:markRead", "payload": { "emailId": "im-7", "isRead": true } }),
        );
        assert_eq!(off_read["value"]["success"], true);
        assert_eq!(
            off_read["value"]["data"]["pending"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let off_star = core.reply(
            Window::Main,
            &json!({ "channel": "mail:toggleStar", "payload": { "emailId": "im-7", "isStarred": true } }),
        );
        assert_eq!(
            off_star["value"]["data"]["pending"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let net_sync = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listFromNetwork", "payload": { "accountId": "im-w3", "folderId": "INBOX", "limit": 20 } }),
        );
        assert_eq!(net_sync["value"]["success"], true, "{net_sync}");

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let remaining_im: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM mail_actions WHERE account_id = 'im-w3' AND phase IN ('accepted', 'publishing')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            remaining_im, 0,
            "listFromNetwork must flush accepted actions"
        );
        let (unread_7, starred_7): (i64, i64) = db
            .query_row(
                "SELECT unread, starred FROM messages WHERE id = 'im-7'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((unread_7, starred_7), (0, 1));
        drop(db);

        // 4. Z1-05: Microsoft Graph :bundle token auto-refreshes before mail:listProviderFolders / createProviderFolder / moveProviderMessage,
        //    while ms-only (IMAP-only token) fails closed with oauth_missing.
        let list_ms = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listProviderFolders", "payload": { "accountId": "ms-ol" } }),
        );
        assert_eq!(list_ms["value"]["success"], true, "{list_ms}");
        assert_eq!(list_ms["value"]["data"]["api"], true, "{list_ms}");
        assert_eq!(ms_tok_calls.load(Ordering::SeqCst), 1);

        let create_ms = core.reply(
            Window::Main,
            &json!({ "channel": "mail:createProviderFolder", "payload": { "accountId": "ms-ol", "name": "Ops" } }),
        );
        assert_eq!(create_ms["value"]["success"], true, "{create_ms}");

        let move_ms = core.reply(
            Window::Main,
            &json!({ "channel": "mail:moveProviderMessage", "payload": { "accountId": "ms-ol", "emailId": "ms-m1", "destinationId": "Folder_Proj" } }),
        );
        assert_eq!(move_ms["value"]["success"], true, "{move_ms}");

        let imap_only_create = core.reply(
            Window::Main,
            &json!({ "channel": "mail:createProviderFolder", "payload": { "accountId": "ms-only", "name": "Blocked" } }),
        );
        assert_eq!(imap_only_create["value"]["success"], false);
        assert_eq!(imap_only_create["value"]["error"]["code"], "oauth_missing");

        let imap_log = imap_cmds.lock().unwrap();
        assert!(imap_log
            .iter()
            .any(|c| c.contains("UID STORE 101 +FLAGS.SILENT (\\Seen)")));
        assert!(imap_log
            .iter()
            .any(|c| c.contains("UID STORE 101 +FLAGS.SILENT (\\Flagged)")));
        assert!(imap_log
            .iter()
            .any(|c| c.contains("UID STORE 106 +FLAGS.SILENT (\\Deleted)")));
        assert!(imap_log.iter().any(|c| c.contains("UID EXPUNGE 106")));
        assert!(imap_log
            .iter()
            .any(|c| c.contains("UID STORE") && c.contains("+FLAGS.SILENT (\\Seen)")));

        let http_log = http_calls.lock().unwrap();
        assert!(http_log
            .iter()
            .any(|(_, p, _)| p == "/gmail/v1/users/me/messages/gm-w3-1/modify"));
        assert!(http_log
            .iter()
            .any(|(_, p, _)| p == "/v1.0/me/messages/graph-msg-1/move"));

        imap_stop.store(true, Ordering::SeqCst);
        http_stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        http_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s1_settle_pending_action_ids_matches_outcomes_by_action_id_in_mixed_batch() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                morrow_mail_engine::transport::set_online(true);
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w3s1-mixed-batch-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE morrow_storage (id INTEGER PRIMARY KEY, generation TEXT, sequence INTEGER);
             INSERT INTO morrow_storage VALUES (1, 'gen-mixed', 1);
             CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, label TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
             CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER NOT NULL DEFAULT 1, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, uid_cursor INTEGER DEFAULT 0, synced_at INTEGER DEFAULT 0);
             CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER);
             CREATE TABLE message_fts_doc (message_id TEXT PRIMARY KEY, subject TEXT NOT NULL, sender TEXT NOT NULL, body TEXT NOT NULL);
             CREATE TABLE message_fts (term TEXT NOT NULL, message_id TEXT NOT NULL, field TEXT NOT NULL, PRIMARY KEY (term, message_id, field));
             INSERT INTO accounts VALUES
               ('im-mix','im@example.test','im@example.test','custom','127.0.0.1',993,0,'127.0.0.1',465,0,'/',NULL,1700000000,'IM',NULL,'password','imap',1);
             INSERT INTO folders (account_id, path, name, well_known, provider_id, uid_validity, unread, total) VALUES
               ('im-mix','INBOX','Inbox','inbox','',1,1,1),
               ('im-mix','INBOX' || char(13) || 'Bad','Bad','','',1,1,1);
             INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, date_iso, list_sort_ts, unread, starred, is_draft) VALUES
               ('m-valid','im-mix','INBOX',101,1,'t-v','Valid','2026-12-09T00:00:00Z',100,1,0,0),
               ('m-invalid','im-mix','INBOX' || char(13) || 'Bad',102,1,'t-i','Invalid','2026-12-09T00:00:00Z',101,1,0,0);",
        )
        .unwrap();
        drop(db);

        let imap_stop = Arc::new(AtomicBool::new(false));
        let imap_stop_srv = Arc::clone(&imap_stop);
        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_srv = std::thread::spawn(move || {
            while !imap_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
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
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT") {
                        let _ = s.write_all(
                            format!("* OK [UIDVALIDITY 1] ok\r\n{tag} OK [READ-WRITE] SELECT\r\n")
                                .as_bytes(),
                        );
                    } else if upper.starts_with("UID STORE") {
                        let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} NO unsupported\r\n").as_bytes());
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": imap_port, "nowMs": 100_000 }).to_string(),
        );

        let mut effects = TestEffects::new();
        effects.write_secret("im-mix", "pw-mix").unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();

        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": false } }),
        );
        let r_valid = core.reply(
            Window::Main,
            &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-valid", "isRead": true } }),
        );
        assert_eq!(r_valid["value"]["success"], true);
        let valid_id = r_valid["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();

        let r_invalid = core.reply(
            Window::Main,
            &json!({ "channel": "mail:markRead", "payload": { "emailId": "m-invalid", "isRead": true } }),
        );
        assert_eq!(r_invalid["value"]["success"], true);
        let invalid_id = r_invalid["value"]["data"]["pending"][0]["actionId"]
            .as_str()
            .unwrap()
            .to_owned();

        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let mut host = super::CoreSpokeHost::new(&core, WindowKey::Main);
        let outcome =
            super::settle_pending_action_ids(&mut host, &[valid_id.clone(), invalid_id.clone()]);
        assert!(outcome.all_deferred_ids.is_empty());
        let outcomes = outcome.settled_outcomes;
        assert_eq!(outcomes.len(), 2);

        let by_id: HashMap<&str, &Value> = outcomes
            .iter()
            .map(|o| (o["actionId"].as_str().unwrap(), o))
            .collect();
        assert_eq!(by_id[valid_id.as_str()]["status"], "completed");
        assert_eq!(by_id[invalid_id.as_str()]["status"], "failed");

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let valid_unread: i64 = db
            .query_row(
                "SELECT unread FROM messages WHERE id = 'm-valid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let invalid_unread: i64 = db
            .query_row(
                "SELECT unread FROM messages WHERE id = 'm-invalid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(valid_unread, 0, "valid action must remain settled");
        assert_eq!(invalid_unread, 1, "invalid action must roll back");

        let valid_receipt: String = db
            .query_row(
                "SELECT receipt FROM mail_actions WHERE id = ?1",
                [&valid_id],
                |r| r.get(0),
            )
            .unwrap();
        let invalid_receipt: String = db
            .query_row(
                "SELECT receipt FROM mail_actions WHERE id = ?1",
                [&invalid_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(valid_receipt, "completed");
        assert_eq!(invalid_receipt, "failed");

        imap_stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn base64_url_encode(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        let mut i = 0;
        while i + 3 <= bytes.len() {
            let n =
                ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8) | (bytes[i + 2] as u32);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push(TABLE[(n & 63) as usize] as char);
            i += 3;
        }
        if i + 1 == bytes.len() {
            let n = (bytes[i] as u32) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
        } else if i + 2 == bytes.len() {
            let n = ((bytes[i] as u32) << 16) | ((bytes[i + 1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        }
        out
    }

    #[test]
    fn w3_s3_open_email_on_demand_body_and_compose_list_from_cache() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w3s3-body-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"test-cid.apps.googleusercontent.com","client_secret":"test-sec","auth_uri":"https://accounts.google.com/o/oauth2/auth","token_uri":"https://oauth2.googleapis.com/token"}}"#,
        )
        .unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, label TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, auth_kind TEXT, provider TEXT, mail_transport TEXT, created_at INTEGER, auth_error TEXT);
                 CREATE TABLE folders (account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL, well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, uid_cursor INTEGER, synced_at INTEGER, initial_sync_done INTEGER DEFAULT 1, PRIMARY KEY (account_id, path));
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1, thread_id TEXT NOT NULL, rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, replied INTEGER, forwarded INTEGER, is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT, draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT, from_address TEXT, gmail_id TEXT, has_body INTEGER, disposition_json TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT);
                 CREATE TABLE blobs (id TEXT PRIMARY KEY, filename TEXT NOT NULL, mime TEXT NOT NULL, data BLOB NOT NULL);
                 INSERT INTO accounts (id, email, label, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, auth_kind, provider, mail_transport, created_at)
                 VALUES ('im-b', 'im@example.test', 'IMAP', 'im@example.test', 'custom', '127.0.0.1', 143, 0, '127.0.0.1', 587, 0, 'password', 'imap', 'imap', 1000),
                        ('g-b', 'g@gmail.test', 'Gmail', 'g@gmail.test', 'gmail', '', 0, 0, '', 0, 0, 'oauth2', 'gmail', 'gmail_api', 1000);
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
                    ('im-b', 'INBOX', 'Inbox', 'inbox', 77),
                    ('im-b', 'Drafts', 'Drafts', 'drafts', 1),
                    ('g-b', 'INBOX', 'Inbox', 'inbox', 1);
                 INSERT INTO blobs (id, filename, mime, data) VALUES ('blob-1', 'quote.txt', 'text/plain', X'68656c6c6f');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, from_address, to_json, date_iso, list_sort_ts, is_draft, has_attachments, attachments_json, text_body, html_body, has_body, body_complete, gmail_id) VALUES
                    ('m-im', 'im-b', 'INBOX', 7, 77, 't-im', 'IMAP Full Needed', 'Preview', 'a@ex', 'a@ex', '[]', '2026-12-09T01:00:00Z', 100, 0, 1, '[{\"id\":\"p1\",\"filename\":\"quote.txt\",\"size\":5,\"storageUrl\":\"local:blob-1\"}]', 'Preview', NULL, 1, 0, NULL),
                    ('m-big', 'im-b', 'INBOX', 8, 77, 't-big', 'Too Big', 'Preview big', 'a@ex', 'a@ex', '[]', '2026-12-09T01:05:00Z', 200, 0, 0, '[]', 'Preview big', NULL, 1, 0, NULL),
                    ('m-gm', 'g-b', 'INBOX', 0, 1, 't-gm', 'Gmail Full Needed', 'Snippet', 'b@ex', 'b@ex', '[]', '2026-12-09T02:00:00Z', 300, 0, 0, '[]', 'Snippet', NULL, 1, 0, 'g-body-1');",
            )
            .unwrap();
        }
        // Create FTS tables via fts_sync so on-demand openEmail indexes full body into FTS automatically.
        {
            let mut rw = Connection::open(&db_path).unwrap();
            let _ = super::fts_sync::index_message_ids(&mut rw, &["m-im".to_owned()]);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_imap = Arc::clone(&stop);
        let imap_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK imap-body\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 2 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 7 ") {
                        let raw = b"From: a@ex\r\nSubject: IMAP Full Needed\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>FullIMAPNeedle hello</p>";
                        let mut out = format!(
                            "* 1 FETCH (UID 7 FLAGS () RFC822.SIZE {} BODY[] {{{}}}\r\n",
                            raw.len(),
                            raw.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(raw);
                        out.extend_from_slice(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                        let _ = s.write_all(&out);
                    } else if upper.starts_with("UID FETCH 8 ") {
                        let _ = s.write_all(format!("* 2 FETCH (UID 8 FLAGS () RFC822.SIZE 4000000)\r\n{tag} OK FETCH\r\n").as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        let stop_gm = Arc::clone(&stop);
        let gm_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        gm_listener.set_nonblocking(true).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        let gm_srv = std::thread::spawn(move || {
            while !stop_gm.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let html_b64 = base64_url_encode(b"<div>FullGmailNeedle</div>");
                let body = json!({
                    "id": "g-body-1",
                    "threadId": "t-gm",
                    "labelIds": ["INBOX"],
                    "payload": {
                        "mimeType": "text/html",
                        "body": { "data": html_b64 },
                        "headers": [{ "name": "Subject", "value": "Gmail Full Needed" }]
                    }
                })
                .to_string();
                let _ = s.write_all(
                    format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                        .as_bytes(),
                );
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": imap_port, "gmailPort": gm_port, "nowMs": 1_765_200_000_000_i64 })
                .to_string(),
        );
        let mut effects = TestEffects::new();
        effects.write_secret("im-b", "pw").unwrap();
        effects
            .write_secret(
                "g-b",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "accessToken": "at-gb",
                    "refreshToken": "rt-gb",
                    "expiresAtMs": 9_999_999_999_999_i64,
                    "googleClientId": "test-cid.apps.googleusercontent.com",
                    "grantedScopes": "https://www.googleapis.com/auth/gmail.modify https://mail.google.com/"
                })
                .to_string(),
            )
            .unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        for ev_ch in ["mail:bodySyncStatus", "mail:bodyUpdated"] {
            let sub = core.reply(
                Window::Main,
                &json!({ "operation": "subscribe", "channel": ev_ch }),
            );
            assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");
        }

        // 1. cacheOnly=true returns preview with bodyWarning without hitting network
        let cached_only = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-b", "emailId": "m-im", "cacheOnly": true } }),
        );
        assert_eq!(cached_only["value"]["data"]["email"]["bodyComplete"], false);
        assert!(!cached_only["value"]["data"]["email"]["bodyWarning"]
            .as_str()
            .unwrap_or("")
            .is_empty());

        // 2. Live IMAP openEmail fetches full body, broadcasts mail:bodyUpdated & mail:bodySyncStatus, updates FTS
        let im_full = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-b", "emailId": "m-im" } }),
        );
        assert_eq!(im_full["value"]["success"], true, "{im_full}");
        assert_eq!(im_full["value"]["data"]["email"]["bodyComplete"], true);
        assert!(im_full["value"]["data"]["email"]["htmlBody"]
            .as_str()
            .unwrap_or("")
            .contains("FullIMAPNeedle"));
        let events = im_full["events"].as_array().expect("body sync events");
        assert!(events.iter().any(|e| e["channel"] == "mail:bodySyncStatus"));
        assert!(events
            .iter()
            .any(|e| e["channel"] == "mail:bodyUpdated" && e["payload"]["emailId"] == "m-im"));
        let search_hit = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "im-b", "query": "FullIMAPNeedle" } }),
        );
        assert_eq!(search_hit["value"]["data"].as_array().unwrap().len(), 1);

        // 3. Live Gmail openEmail fetches ?format=full body and sets bodyComplete=true
        let gm_full = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "g-b", "emailId": "m-gm" } }),
        );
        assert_eq!(gm_full["value"]["success"], true, "{gm_full}");
        assert_eq!(
            gm_full["value"]["data"]["email"]["bodyComplete"], true,
            "{gm_full}"
        );
        assert!(gm_full["value"]["data"]["email"]["htmlBody"]
            .as_str()
            .unwrap_or("")
            .contains("FullGmailNeedle"));

        // 4. Over-3MiB message returns cached preview + size warning without marking complete
        let big_res = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-b", "emailId": "m-big" } }),
        );
        assert_eq!(big_res["value"]["success"], true, "{big_res}");
        assert_eq!(big_res["value"]["data"]["email"]["bodyComplete"], false);
        assert!(big_res["value"]["data"]["email"]["bodyWarning"]
            .as_str()
            .unwrap_or("")
            .contains("3 MiB"));

        // 5. Window::Compose mail:listFromCache rejects missing review/strictLocal and allows valid inboxAttachmentReview
        let bad_compose_list = core.reply(
            Window::Compose,
            &json!({ "channel": "mail:listFromCache", "payload": { "accountId": "im-b", "folderId": "INBOX", "limit": 20, "offset": 0 } }),
        );
        assert_eq!(bad_compose_list["value"]["success"], false);
        assert_eq!(
            bad_compose_list["value"]["error"]["code"],
            "inbox_attachment"
        );

        let draft_saved = core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:upsertDraft",
                "payload": {
                    "accountId": "im-b",
                    "fromAddress": "im@example.test",
                    "to": ["to@example.invalid"],
                    "subject": "Draft",
                    "body": "<p>Hi</p>"
                }
            }),
        );
        assert_eq!(draft_saved["value"]["success"], true, "{draft_saved}");
        let draft_id = draft_saved["value"]["data"]["draftId"]
            .as_str()
            .unwrap()
            .to_owned();
        let draft_rev = draft_saved["value"]["data"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();
        let review = json!({
            "id": "11111111-2222-4333-8444-555555555555",
            "draftId": draft_id,
            "accountId": "im-b",
            "bodyEpoch": 0,
            "draftRevision": draft_rev,
            "recipients": ["to@example.invalid", "", ""],
        });
        let ok_compose_list = core.reply(
            Window::Compose,
            &json!({ "channel": "mail:listFromCache", "payload": { "strictLocal": true, "inboxAttachmentReview": review, "cursor": null } }),
        );
        assert_eq!(
            ok_compose_list["value"]["success"], true,
            "{ok_compose_list}"
        );
        assert_eq!(
            ok_compose_list["value"]["data"]["sources"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        gm_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rf_s3_remote_fetch_target_allows_server_drafts_and_open_email_backfills_missing_headers() {
        use std::sync::atomic::AtomicUsize;

        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-rf-s3-open-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("mail.sqlite");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE accounts (
                   id TEXT PRIMARY KEY, email TEXT, label TEXT, username TEXT, profile TEXT,
                   imap_host TEXT, imap_port INTEGER, imap_tls INTEGER,
                   smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER,
                   auth_kind TEXT, provider TEXT, mail_transport TEXT, created_at INTEGER, auth_error TEXT
                 );
                 CREATE TABLE folders (
                   account_id TEXT NOT NULL, path TEXT NOT NULL, name TEXT NOT NULL,
                   well_known TEXT, provider_id TEXT, unread INTEGER NOT NULL DEFAULT 0,
                   total INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                   uid_cursor INTEGER, synced_at INTEGER, initial_sync_done INTEGER DEFAULT 1,
                   PRIMARY KEY (account_id, path)
                 );
                 CREATE TABLE messages (
                   id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL,
                   uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 1,
                   thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT,
                   subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '',
                   from_addr TEXT NOT NULL DEFAULT '', to_json TEXT NOT NULL DEFAULT '[]',
                   cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]',
                   date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL,
                   unread INTEGER NOT NULL DEFAULT 0, starred INTEGER NOT NULL DEFAULT 0,
                   is_draft INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0,
                   html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]',
                   body_complete INTEGER NOT NULL DEFAULT 1, body_warning TEXT,
                   draft_pending INTEGER NOT NULL DEFAULT 0, from_display_name TEXT,
                   from_address TEXT, gmail_id TEXT, has_body INTEGER DEFAULT 1,
                   disposition_json TEXT, recipient_headers_json TEXT, dsn_redraft_json TEXT
                 );
                 INSERT INTO accounts (id, email, label, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, auth_kind, provider, mail_transport, created_at)
                 VALUES ('im-rf', 'im@example.test', 'IMAP', 'im@example.test', 'custom', '127.0.0.1', 143, 0, '127.0.0.1', 587, 0, 'password', 'imap', 'imap', 1000);
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES
                   ('im-rf', 'INBOX', 'Inbox', 'inbox', 77),
                   ('im-rf', 'Drafts', 'Drafts', 'drafts', 77);
                 INSERT INTO messages (
                   id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet,
                   from_addr, from_address, date_iso, list_sort_ts, is_draft, draft_pending,
                   text_body, html_body, body_complete, recipient_headers_json
                 ) VALUES
                   ('m-no-hdr', 'im-rf', 'INBOX', 10, 77, 't-1', 'Missing headers', 'Old', 'a@ex', 'a@ex', '2026-12-09T01:00:00Z', 100, 0, 0, 'Old', '<p>Old</p>', 1, NULL),
                   ('m-has-hdr', 'im-rf', 'INBOX', 11, 77, 't-2', 'Has headers', 'Cached', 'a@ex', 'a@ex', '2026-12-09T01:05:00Z', 200, 0, 0, 'Cached', '<p>Cached</p>', 1, '{\"replyTo\":[]}'),
                   ('m-srv-draft', 'im-rf', 'Drafts', 12, 77, 't-3', 'Server draft', 'Draft snip', 'im@example.test', 'im@example.test', '2026-12-09T01:10:00Z', 300, 1, 0, 'Draft snip', NULL, 0, NULL),
                   ('m-loc-draft', 'im-rf', 'Drafts', 13, 77, 't-4', 'Local pending draft', 'Local', 'im@example.test', 'im@example.test', '2026-12-09T01:15:00Z', 400, 1, 1, 'Local', '<p>Local</p>', 0, NULL);",
            )
            .unwrap();

            assert!(!db::email_has_reply_headers(&conn, "im-rf", "m-no-hdr"));
            assert!(db::email_has_reply_headers(&conn, "im-rf", "m-has-hdr"));
            assert!(db::email_remote_fetch_target(&conn, "im-rf", "m-srv-draft").is_some());
            assert!(db::email_remote_fetch_target(&conn, "im-rf", "m-loc-draft").is_none());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_imap = Arc::clone(&stop);
        let fetch_10_hits = Arc::new(AtomicUsize::new(0));
        let fetch_11_hits = Arc::new(AtomicUsize::new(0));
        let fetch_12_hits = Arc::new(AtomicUsize::new(0));
        let fetch_13_hits = Arc::new(AtomicUsize::new(0));
        let f10 = Arc::clone(&fetch_10_hits);
        let f11 = Arc::clone(&fetch_11_hits);
        let f12 = Arc::clone(&fetch_12_hits);
        let f13 = Arc::clone(&fetch_13_hits);

        let imap_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK imap-rf-s3\r\n");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 4 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH 10 ") {
                        f10.fetch_add(1, Ordering::SeqCst);
                        let raw = b"From: a@ex\r\nReply-To: r@ex\r\nSubject: Missing headers\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>BackfilledBody10</p>";
                        let mut out = format!(
                            "* 1 FETCH (UID 10 FLAGS () RFC822.SIZE {} BODY[] {{{}}}\r\n",
                            raw.len(),
                            raw.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(raw);
                        out.extend_from_slice(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                        let _ = s.write_all(&out);
                    } else if upper.starts_with("UID FETCH 11 ") {
                        f11.fetch_add(1, Ordering::SeqCst);
                        let _ = s.write_all(format!("{tag} NO unexpected fetch\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH 12 ") {
                        f12.fetch_add(1, Ordering::SeqCst);
                        let raw = b"From: im@example.test\r\nSubject: Server draft\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>ServerDraftHtml</p>";
                        let mut out = format!(
                            "* 3 FETCH (UID 12 FLAGS (\\Draft) RFC822.SIZE {} BODY[] {{{}}}\r\n",
                            raw.len(),
                            raw.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(raw);
                        out.extend_from_slice(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
                        let _ = s.write_all(&out);
                    } else if upper.starts_with("UID FETCH 13 ") {
                        f13.fetch_add(1, Ordering::SeqCst);
                        let _ = s.write_all(
                            format!("{tag} NO unexpected local draft fetch\r\n").as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        break;
                    }
                }
            }
        });

        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "imapPort": imap_port, "nowMs": 1_765_200_000_000_i64 }).to_string(),
        );
        let mut effects = TestEffects::new();
        effects.write_secret("im-rf", "test-pass").unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let sub = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:bodySyncStatus" }),
        );
        assert!(sub["value"]["subscriptionId"].is_u64(), "{sub}");

        let cache_only = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-rf", "emailId": "m-no-hdr", "cacheOnly": true } }),
        );
        assert_eq!(cache_only["value"]["success"], true);
        assert_eq!(fetch_10_hits.load(Ordering::SeqCst), 0);

        let normal_open = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-rf", "emailId": "m-no-hdr" } }),
        );
        assert_eq!(normal_open["value"]["success"], true, "{normal_open}");
        assert_eq!(fetch_10_hits.load(Ordering::SeqCst), 0);
        assert!(normal_open["value"]["data"]["email"]["htmlBody"]
            .as_str()
            .unwrap_or("")
            .contains("Old"));

        let backfilled = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-rf", "emailId": "m-no-hdr", "full": true } }),
        );
        assert_eq!(backfilled["value"]["success"], true, "{backfilled}");
        assert_eq!(fetch_10_hits.load(Ordering::SeqCst), 1);
        assert!(backfilled["value"]["data"]["email"]["htmlBody"]
            .as_str()
            .unwrap_or("")
            .contains("BackfilledBody10"));

        let cached_hit = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-rf", "emailId": "m-has-hdr" } }),
        );
        assert_eq!(cached_hit["value"]["success"], true);
        assert_eq!(fetch_11_hits.load(Ordering::SeqCst), 0);

        // Server draft (is_draft=1, draft_pending=0) is NOT blocked by desktop-runtime
        // (reaches fetch_full_email_body and emits mail:bodySyncStatus).
        let srv_draft = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-rf", "emailId": "m-srv-draft" } }),
        );
        assert_eq!(srv_draft["value"]["success"], true, "{srv_draft}");
        assert!(
            srv_draft["events"]
                .as_array()
                .is_some_and(|evs| evs.iter().any(|e| e["channel"] == "mail:bodySyncStatus")),
            "expected server draft to enter fetch_full_email_body path: {srv_draft}"
        );

        // Local pending draft (is_draft=1, draft_pending=1) is blocked before remote fetch.
        let loc_draft = core.reply(
            Window::Main,
            &json!({ "channel": "mail:openEmail", "payload": { "accountId": "im-rf", "emailId": "m-loc-draft" } }),
        );
        assert_eq!(loc_draft["value"]["success"], true, "{loc_draft}");
        assert_eq!(fetch_13_hits.load(Ordering::SeqCst), 0);
        assert!(
            !loc_draft["events"]
                .as_array()
                .is_some_and(|evs| evs.iter().any(|e| e["channel"] == "mail:bodySyncStatus")),
            "local pending draft must not enter remote fetch path: {loc_draft}"
        );
        let _ = fetch_12_hits.load(Ordering::SeqCst);

        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn b64url_no_pad(bytes: &[u8]) -> String {
        const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
        for chunk in bytes.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TBL[((n >> 18) & 63) as usize] as char);
            out.push(TBL[((n >> 12) & 63) as usize] as char);
            if chunk.len() > 1 {
                out.push(TBL[((n >> 6) & 63) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(TBL[(n & 63) as usize] as char);
            }
        }
        out
    }

    fn read_http_request_raw(s: &mut std::net::TcpStream) -> (String, String) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut hdr_end = None;
        while let Ok(n) = s.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                hdr_end = Some(pos + 4);
                break;
            }
        }
        let end = hdr_end.unwrap_or(buf.len());
        let hdr_str = String::from_utf8_lossy(&buf[..end]).into_owned();
        let content_len = hdr_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < end + content_len {
            let Ok(n) = s.read(&mut tmp) else {
                break;
            };
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let req_line = hdr_str.lines().next().unwrap_or("").to_owned();
        let body =
            String::from_utf8_lossy(&buf[end..buf.len().min(end + content_len)]).into_owned();
        (req_line, body)
    }

    #[test]
    fn w2_2_live_core_c7_on_demand_attachments_csv_zip_preview_and_draft_remote_sync() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
                morrow_mail_engine::transport::set_online(true);
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w22-c7-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let csv_data = b"item,qty\napple,4";
        let zip_data = morrow_attachment_store::zip_pack::pack_parts(
            &[morrow_attachment_store::zip_pack::ZipPart {
                name: "manifest.txt".to_owned(),
                data: b"zip-ok".to_vec(),
            }],
            || false,
            |_, _| {},
        )
        .unwrap();
        let eml_data = b"From: sub@example.test\r\nSubject: Attached EML\r\n\r\nSub body.\r\n";

        let mut effects = TestEffects::new();
        effects
            .secrets
            .set_raw(
                "g-c7",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-test.apps.googleusercontent.com",
                    "accessToken": "tok-c7",
                    "refreshToken": "ref-c7",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        morrow_mail_engine::transport::set_online(false);
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        core.with_state(|state| {
            state
                .bg_accounts
                .entry("g-c7".to_owned())
                .or_default()
                .paused_until_ms = u64::MAX / 2;
        });

        {
            let db = Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at, gmail_generation)
                 VALUES ('g-c7', 'c7@gmail.com', 'c7@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'oauth2', 'gmail_api', 1000, 1);
                 INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                   ('g-c7', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                   ('g-c7', '[Gmail]/Drafts', 'Drafts', 'drafts', 'DRAFT');
                 INSERT INTO gmail_messages (account_id, provider_id, labels_json) VALUES ('g-c7', 'gm-c7', '[\"INBOX\"]');"
            ).unwrap();
            let atts = json!([
                { "id": "p-csv", "attachmentId": "p-csv", "providerAttachmentId": "G-CSV", "filename": "c7.csv", "mimeType": "text/csv", "size": csv_data.len() },
                { "id": "p-zip", "attachmentId": "p-zip", "providerAttachmentId": "G-ZIP", "filename": "c7.zip", "mimeType": "application/zip", "size": zip_data.len() },
                { "id": "p-eml", "attachmentId": "p-eml", "providerAttachmentId": "G-EML", "filename": "inner.eml", "mimeType": "message/rfc822", "size": eml_data.len() }
            ]).to_string();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, gmail_id, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-c7', 'g-c7', 'INBOX', 1, 1, 't-c7', 'Lazy C7', 'Snip', 'a@ex', '2026-12-09T01:00:00Z', 1000, 'gm-c7', 1, 1, 'Body', '<p>Body</p>', ?1, 1)",
                [&atts],
            ).unwrap();
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let csv_b64 = b64url_no_pad(csv_data);
        let zip_b64 = b64url_no_pad(&zip_data);
        let eml_b64 = b64url_no_pad(eml_data);
        let draft_posted = Arc::new(AtomicBool::new(false));
        let draft_posted_srv = Arc::clone(&draft_posted);

        let gm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        gm_listener.set_nonblocking(true).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        let gm_srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, _) = read_http_request_raw(&mut s);
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = if req_line.starts_with("POST ") && target.ends_with("/drafts")
                {
                    draft_posted_srv.store(true, Ordering::SeqCst);
                    (
                        "200 OK",
                        json!({ "id": "gd-1", "message": { "id": "gm-d-1", "threadId": "td-1" } })
                            .to_string(),
                    )
                } else if target.contains("/attachments/G-CSV") {
                    (
                        "200 OK",
                        json!({ "data": csv_b64, "size": csv_data.len() }).to_string(),
                    )
                } else if target.contains("/attachments/G-ZIP") {
                    (
                        "200 OK",
                        json!({ "data": zip_b64, "size": zip_data.len() }).to_string(),
                    )
                } else if target.contains("/attachments/G-EML") {
                    (
                        "200 OK",
                        json!({ "data": eml_b64, "size": eml_data.len() }).to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_owned())
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        morrow_mail_engine::transport::set_online(true);
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": gm_port, "nowMs": 60_000 }).to_string(),
        );
        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-test.apps.googleusercontent.com", "client_secret": "csec-test" } }).to_string(),
        );

        // 1. On-demand CSV & ZIP preview + attachment_bytes cache hit when later offline!
        let p_csv = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:previewAttachmentData",
                "payload": { "accountId": "g-c7", "emailId": "m-c7", "attachmentId": "p-csv" }
            }),
        );
        assert_eq!(p_csv["value"]["data"]["type"], "csv", "{p_csv}");
        assert_eq!(p_csv["value"]["data"]["rows"][1], json!(["apple", "4"]));

        let p_zip = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:previewAttachmentData",
                "payload": { "accountId": "g-c7", "emailId": "m-c7", "attachmentId": "p-zip" }
            }),
        );
        assert_eq!(
            p_zip["value"]["data"]["entries"][0]["name"], "manifest.txt",
            "{p_zip}"
        );

        let dl_dir = std::env::temp_dir().join(format!("morrow-w22-dl-{unique}"));
        std::fs::create_dir_all(&dl_dir).unwrap();
        let dl_zip = core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "mail:downloadAttachmentsZip",
                "payload": { "accountId": "g-c7", "emailId": "m-c7", "directory": dl_dir, "filename": "bundle.zip" }
            }),
            true,
        );
        assert_eq!(dl_zip["value"]["success"], true, "{dl_zip}");
        assert!(dl_dir.join("bundle.zip").exists());

        // Reader EML preview triggers C7 fetch when Reader seed matches, blocks mismatched emailId!
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "g-c7", "messageId": "m-c7" } }),
        );
        let r_eml = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:previewAttachedMessage",
                "payload": { "accountId": "g-c7", "emailId": "m-c7", "attachmentId": "p-eml" }
            }),
        );
        assert_eq!(r_eml["value"]["data"]["subject"], "Attached EML", "{r_eml}");

        // 2. mail:upsertDraft online syncs remotely and returns remoteSaved=true!
        let up = core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:upsertDraft",
                "payload": {
                    "accountId": "g-c7",
                    "to": ["r@example.com"],
                    "subject": "Draft Remote Sync",
                    "textBody": "Hello draft"
                }
            }),
        );
        assert_eq!(up["value"]["success"], true, "{up}");
        assert_eq!(up["value"]["data"]["remoteSaved"], true, "{up}");
        assert!(draft_posted.load(Ordering::SeqCst));

        stop.store(true, Ordering::SeqCst);
        gm_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dl_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w2_2_live_core_unsubscribe_dkim_verify_confirmed_false_downgrade_and_reader_grant_rules() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
                morrow_mail_engine::transport::set_online(true);
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-w22-unsub-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut effects = TestEffects::new();
        effects
            .secrets
            .set_raw(
                "g-u1",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-test.apps.googleusercontent.com",
                    "accessToken": "tok-u1",
                    "refreshToken": "ref-u1",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/gmail.settings.basic",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        morrow_mail_engine::transport::set_online(false);
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        core.with_state(|state| {
            state
                .bg_accounts
                .entry("g-u1".to_owned())
                .or_default()
                .paused_until_ms = u64::MAX / 2;
        });

        let stop = Arc::new(AtomicBool::new(false));
        let stop_dkim = Arc::clone(&stop);
        let dkim_hits = Arc::new(AtomicUsize::new(0));
        let dkim_hits_srv = Arc::clone(&dkim_hits);
        let dkim_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        dkim_listener.set_nonblocking(true).unwrap();
        let dkim_port = dkim_listener.local_addr().unwrap().port();
        let dkim_srv = std::thread::spawn(move || {
            while !stop_dkim.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = dkim_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let _ = read_http_request_raw(&mut s);
                dkim_hits_srv.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"valid":true}"#;
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let stop_unsub = Arc::new(AtomicBool::new(false));
        let stop_unsub_srv = Arc::clone(&stop_unsub);
        let unsub_posts = Arc::new(AtomicUsize::new(0));
        let unsub_posts_srv = Arc::clone(&unsub_posts);
        let unsub_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        unsub_listener.set_nonblocking(true).unwrap();
        let unsub_port = unsub_listener.local_addr().unwrap().port();
        let unsub_srv = std::thread::spawn(move || {
            while !stop_unsub_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = unsub_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, req_body) = read_http_request_raw(&mut s);
                if req_line.starts_with("POST ") && req_body == "List-Unsubscribe=One-Click" {
                    unsub_posts_srv.fetch_add(1, Ordering::SeqCst);
                }
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });

        let unsub_url = format!("http://127.0.0.1:{unsub_port}/unsub?tok=1");
        let raw_body = "Unsub body\r\n";
        let bh_b64 = {
            use sha2::{Digest, Sha256};
            let d = Sha256::digest(raw_body.as_bytes());
            const TBL: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for c in d.chunks(3) {
                let n = (u32::from(c[0]) << 16)
                    | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                    | u32::from(*c.get(2).unwrap_or(&0));
                out.push(TBL[((n >> 18) & 63) as usize] as char);
                out.push(TBL[((n >> 12) & 63) as usize] as char);
                out.push(if c.len() > 1 {
                    TBL[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if c.len() > 2 {
                    TBL[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        };
        let raw_mime = format!(
            "DKIM-Signature: v=1; a=rsa-sha256; c=simple/simple; d=example.com; s=sel1; h=from:list-unsubscribe:list-unsubscribe-post; bh={bh_b64}; b=c2ln\r\n\
             From: News <news@example.com>\r\n\
             List-Unsubscribe: <{unsub_url}>, <mailto:leave@example.com>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\
             \r\n\
             {raw_body}"
        );
        let raw_b64 = b64url_no_pad(raw_mime.as_bytes());

        let stop_gm = Arc::new(AtomicBool::new(false));
        let stop_gm_srv = Arc::clone(&stop_gm);
        let raw_fetches = Arc::new(AtomicUsize::new(0));
        let raw_fetches_srv = Arc::clone(&raw_fetches);
        let gm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        gm_listener.set_nonblocking(true).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        let gm_srv = std::thread::spawn(move || {
            while !stop_gm_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, _) = read_http_request_raw(&mut s);
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = if target.contains("format=raw") {
                    raw_fetches_srv.fetch_add(1, Ordering::SeqCst);
                    (
                        "200 OK",
                        json!({ "id": "gm-u1", "raw": raw_b64 }).to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_owned())
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        {
            let db = Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at, gmail_generation)
                 VALUES ('g-u1', 'me@gmail.com', 'me@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'oauth2', 'gmail_api', 1000, 1);
                 INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES ('g-u1', 'INBOX', 'Inbox', 'inbox', 'INBOX');"
            ).unwrap();
            let lu_one =
                json!({ "urls": [&unsub_url, "mailto:leave@example.com"], "oneClick": true })
                    .to_string();
            let lu_downgrade = json!({ "urls": ["https://8.8.8.8/unsub", "mailto:leave@example.com"], "oneClick": true }).to_string();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, gmail_id, has_body, body_complete, text_body, list_unsubscribe_json)
                 VALUES ('m-u1', 'g-u1', 'INBOX', 1, 1, 't-u1', 'Unsub', 'S', 'News <news@example.com>', '2026-12-09T01:00:00Z', 1000, 'gm-u1', 1, 1, 'B', ?1)",
                [&lu_one],
            ).unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, gmail_id, has_body, body_complete, text_body, list_unsubscribe_json)
                 VALUES ('m-u2', 'g-u1', 'INBOX', 2, 1, 't-u2', 'Downgrade', 'S', 'News <news@example.com>', '2026-12-09T02:00:00Z', 2000, 'gm-u2', 1, 1, 'B', ?1)",
                [&lu_downgrade],
            ).unwrap();
        }

        morrow_mail_engine::transport::set_online(true);
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": gm_port, "dkimVerifyPort": dkim_port, "nowMs": 60_000 })
                .to_string(),
        );
        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-test.apps.googleusercontent.com", "client_secret": "csec-test" } }).to_string(),
        );

        // 1. confirmed: false skips raw MIME fetch & HTTP POST.
        let gate = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:unsubscribe",
                "payload": { "accountId": "g-u1", "emailId": "m-u1", "confirmed": false }
            }),
        );
        assert_eq!(gate["value"]["data"]["status"], "cancelled", "{gate}");
        assert_eq!(raw_fetches.load(Ordering::SeqCst), 0);

        // 2. Reader scope blocks mismatched email, permits bound seed w/ full raw + DKIM + POST.
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "reader:open", "payload": { "accountId": "g-u1", "messageId": "m-u1" } }),
        );
        let reader_bad = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:unsubscribe", "payload": { "accountId": "g-u1", "emailId": "m-u2" } }),
        );
        assert_eq!(
            reader_bad["value"]["error"]["code"], "invalid",
            "{reader_bad}"
        );

        let reader_ok = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:unsubscribe", "payload": { "accountId": "g-u1", "emailId": "m-u1", "confirmed": true } }),
        );
        assert_eq!(
            reader_ok["value"]["data"]["status"], "requested",
            "{reader_ok}"
        );
        assert_eq!(raw_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(dkim_hits.load(Ordering::SeqCst), 1);
        assert_eq!(unsub_posts.load(Ordering::SeqCst), 1);

        // 3. Without dkimVerifyPort, LiveCore fails closed from POST and auto-downgrades safely to mailto draft!
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": gm_port, "nowMs": 60_000 }).to_string(),
        );
        let degraded = core.reply(
            Window::Main,
            &json!({ "channel": "mail:unsubscribe", "payload": { "accountId": "g-u1", "emailId": "m-u2", "confirmed": true } }),
        );
        assert_eq!(degraded["value"]["data"]["status"], "draft", "{degraded}");
        assert!(degraded["value"]["data"]["fallbackReason"].is_string());

        // 4. Window::Reader mail:grantRules checks seed["accountId"] strictly!
        let bad_grant = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:grantRules", "payload": { "accountId": "other-acct" } }),
        );
        assert_eq!(
            bad_grant["value"]["error"]["code"], "invalid",
            "{bad_grant}"
        );
        let bad_dual_grant = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:grantRules", "payload": { "accountId": "g-u1", "id": "other-acct" } }),
        );
        assert_eq!(
            bad_dual_grant["value"]["error"]["code"], "invalid",
            "{bad_dual_grant}"
        );
        let grant_ok = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:grantRules", "payload": { "accountId": "g-u1" } }),
        );
        assert_ne!(
            grant_ok.get("error").and_then(Value::as_str),
            Some("Unsupported channel"),
            "{grant_ok}"
        );

        // 5. ADR lock: transferToLocal & crossMailboxCopy remain blocked on Window::Reader.
        assert_eq!(
            core.reply(
                Window::Reader,
                &json!({ "channel": "mail:transferToLocal", "payload": {} })
            )["error"],
            "Unsupported channel"
        );
        assert_eq!(
            core.reply(Window::Reader, &json!({ "channel": "mail:crossMailboxCopy", "payload": { "action": "destinations" } }))["value"]["error"]["code"],
            "invalid"
        );

        stop.store(true, Ordering::SeqCst);
        stop_unsub.store(true, Ordering::SeqCst);
        stop_gm.store(true, Ordering::SeqCst);
        dkim_srv.join().unwrap();
        unsub_srv.join().unwrap();
        gm_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r10_live_core_prepare_forward_draft_prefetch_and_outbox_restore_contract() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        struct EnvReset;
        impl Drop for EnvReset {
            fn drop(&mut self) {
                std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON");
                std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON");
                morrow_mail_engine::transport::set_online(true);
            }
        }
        let _env = EnvReset;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("morrow-r10-live-{unique}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let fwd_bytes = b"r10-gmail-forward-attachment";
        let draft_bytes = b"r10-gmail-draft-attachment";
        let fwd_b64 = b64url_no_pad(fwd_bytes);
        let draft_b64 = b64url_no_pad(draft_bytes);

        let mut effects = TestEffects::new();
        effects
            .secrets
            .set_raw(
                "g-r10",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-test.apps.googleusercontent.com",
                    "accessToken": "tok-r10",
                    "refreshToken": "ref-r10",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        morrow_mail_engine::transport::set_online(false);
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        core.with_state(|state| {
            state
                .bg_accounts
                .entry("g-r10".to_owned())
                .or_default()
                .paused_until_ms = u64::MAX / 2;
        });

        let fwd_atts = json!([
            { "id": "p-fwd", "attachmentId": "p-fwd", "providerAttachmentId": "G-FWD", "filename": "fwd.pdf", "mimeType": "application/pdf", "size": fwd_bytes.len() }
        ])
        .to_string();
        let dft_atts = json!([
            { "id": "p-dft", "attachmentId": "p-dft", "providerAttachmentId": "G-DFT", "filename": "dft.pdf", "mimeType": "application/pdf", "size": draft_bytes.len() }
        ])
        .to_string();

        {
            let db = Connection::open(dir.join("mail.sqlite")).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at, gmail_generation, display_name, send_as_json)
                 VALUES ('g-r10', 'r10@gmail.com', 'r10@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'oauth2', 'gmail_api', 1000, 1, 'R10', '{\"email\":\"r10@gmail.com\",\"identities\":[{\"email\":\"r10@gmail.com\",\"name\":\"R10\",\"verified\":true}]}');
                 INSERT INTO folders (account_id, path, name, well_known, provider_id) VALUES
                   ('g-r10', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                   ('g-r10', '[Gmail]/Drafts', 'Drafts', 'drafts', 'DRAFT'),
                   ('g-r10', '[Gmail]/Sent Mail', 'Sent', 'sentitems', 'SENT');",
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, gmail_id, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-fwd', 'g-r10', 'INBOX', 1, 1, 't-fwd', 'Forward Remote', 'Snip', 'sender@example.com', '2026-12-14T01:00:00Z', 1000, 'gm-fwd', 1, 1, 'Body', '<p>Body</p>', ?1, 1)",
                [&fwd_atts],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, rfc_message_id, subject, snippet, from_addr, from_address, to_json, date_iso, list_sort_ts, gmail_id, is_draft, draft_pending, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-dft', 'g-r10', '[Gmail]/Drafts', 2, 1, 't-dft', '<dft-r10@gmail.com>', 'Remote Draft', 'Draft body', 'r10@gmail.com', 'r10@gmail.com', '[\"to@example.com\"]', '2026-12-14T02:00:00Z', 2000, 'gm-dft', 1, 0, 1, 1, 'Draft body', '<p>Draft body</p>', ?1, 1)",
                [&dft_atts],
            )
            .unwrap();
        }

        struct ServerGuard {
            stop: Arc<AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for ServerGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::SeqCst);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let gm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        gm_listener.set_nonblocking(true).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        let gm_srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let (req_line, _) = read_http_request_raw(&mut s);
                let target = req_line.split_whitespace().nth(1).unwrap_or("");
                let (status, body) = if target.contains("/attachments/G-FWD") {
                    (
                        "200 OK",
                        json!({ "data": fwd_b64, "size": fwd_bytes.len() }).to_string(),
                    )
                } else if target.contains("/attachments/G-DFT") {
                    (
                        "200 OK",
                        json!({ "data": draft_b64, "size": draft_bytes.len() }).to_string(),
                    )
                } else if target.contains("/messages/send") {
                    (
                        "400 Bad Request",
                        json!({ "error": { "code": 400, "message": "Rejected by test server" } })
                            .to_string(),
                    )
                } else {
                    ("404 Not Found", "{}".to_owned())
                };
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });
        let gm_guard = ServerGuard {
            stop,
            handle: Some(gm_srv),
        };

        morrow_mail_engine::transport::set_online(true);
        std::env::set_var(
            "MORROW_MAIL_TEST_LOOPBACK_JSON",
            json!({ "gmailPort": gm_port, "nowMs": 60_000 }).to_string(),
        );
        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-test.apps.googleusercontent.com", "client_secret": "csec-test" } }).to_string(),
        );

        // 1. P0-1: mail:prepareForward prefetches remote attachment and stages a local blob.
        let prep_fwd = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:prepareForward",
                "payload": { "accountId": "g-r10", "emailId": "m-fwd", "attachmentIds": ["p-fwd"] }
            }),
        );
        assert_eq!(prep_fwd["value"]["success"], true, "{prep_fwd}");
        let fwd_blob = prep_fwd["value"]["data"]["attachments"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            prep_fwd["value"]["data"]["attachments"][0]["storageUrl"],
            format!("local:{fwd_blob}")
        );

        // 2. P1-1: mail:prepareDraft (without accountId in payload, matching renderer/app.js) prefetches remote attachment and stages a local blob.
        let opened_dft = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "g-r10", "emailId": "m-dft", "cacheOnly": true }
            }),
        );
        assert_eq!(opened_dft["value"]["success"], true, "{opened_dft}");
        let dft_rev = opened_dft["value"]["data"]["email"]["draftRevision"]
            .as_str()
            .unwrap()
            .to_owned();
        let prep_dft = core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:prepareDraft",
                "payload": { "emailId": "m-dft", "draftRevision": dft_rev }
            }),
        );
        assert_eq!(prep_dft["value"]["success"], true, "{prep_dft}");
        let dft_blob = prep_dft["value"]["data"]["email"]["attachments"][0]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            prep_dft["value"]["data"]["email"]["attachments"][0]["storageUrl"],
            format!("local:{dft_blob}")
        );

        // 3. P1-2: Outbox failure offline emits outboxRestore, increments reviewCount, and editScheduled reuses source draft.
        let sub_acct = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:accountsUpdated" }),
        );
        assert!(sub_acct["value"]["subscriptionId"].is_u64(), "{sub_acct}");
        morrow_mail_engine::transport::set_online(false);

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let sched = core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:scheduleSend",
                "payload": {
                    "accountId": "g-r10",
                    "fromAddress": "r10@gmail.com",
                    "to": ["rcpt@example.com"],
                    "subject": "Offline Outbox",
                    "body": "<p>Offline retry</p>",
                    "draftId": "m-dft",
                    "emailId": "m-dft",
                    "draftRevision": dft_rev,
                    "outbox": true,
                    "sendAt": now_ms + 80
                }
            }),
        );
        assert_eq!(sched["value"]["success"], true, "{sched}");
        let outbox_id = sched["value"]["data"]["id"].as_str().unwrap().to_owned();

        let mut saw_outbox_restore = false;
        let mut settled_failed = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            for (_, evs) in core.drain_all_events() {
                for ev in evs {
                    if ev["channel"] == "mail:accountsUpdated"
                        && ev["payload"]["outboxRestore"]["message"]
                            .as_str()
                            .is_some_and(|m| !m.is_empty())
                    {
                        saw_outbox_restore = true;
                    }
                }
            }
            let list = core.reply(
                Window::Main,
                &json!({ "channel": "mail:listScheduled", "payload": { "summary": true, "outbox": false, "includeRows": true } }),
            );
            if list["events"].as_array().is_some_and(|evs| {
                evs.iter().any(|ev| {
                    ev["channel"] == "mail:accountsUpdated"
                        && ev["payload"]["outboxRestore"]["message"]
                            .as_str()
                            .is_some_and(|m| !m.is_empty())
                })
            }) {
                saw_outbox_restore = true;
            }
            let rows = list["value"]["data"]["rows"].as_array();
            if rows.is_some_and(|r| {
                r.iter()
                    .any(|item| item["id"] == outbox_id && item["status"] == "failed")
            }) && list["value"]["data"]["reviewCount"] == 1
            {
                settled_failed = true;
                if saw_outbox_restore {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        assert!(
            settled_failed,
            "failed outbox row must remain visible in Scheduled mail with reviewCount=1"
        );
        assert!(
            saw_outbox_restore,
            "failed outbox send must broadcast mail:accountsUpdated outboxRestore message"
        );
        drop(gm_guard);

        let recovered = core.reply(
            Window::Main,
            &json!({ "channel": "mail:cancelScheduled", "payload": { "id": outbox_id, "recoverDraft": true } }),
        );
        assert_eq!(recovered["value"]["success"], true, "{recovered}");
        assert_eq!(recovered["value"]["data"]["emailId"], "m-dft");

        let db = Connection::open(dir.join("mail.sqlite")).unwrap();
        let draft_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE account_id = 'g-r10' AND is_draft = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            draft_count, 1,
            "recovering failed outbox item must reuse source draft m-dft instead of duplicating it"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod w3_s4_tests {
    use super::*;
    use rusqlite::Connection;
    use std::net::{Ipv4Addr, TcpListener};
    use std::path::PathBuf;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    struct NotifTestEffects {
        secrets: super::super::MemorySandboxSecrets,
        supported: bool,
        fail_show: bool,
        shown: Vec<MailNotificationRequest>,
    }

    impl NotifTestEffects {
        fn new(supported: bool) -> Self {
            Self {
                secrets: super::super::MemorySandboxSecrets::default(),
                supported,
                fail_show: false,
                shown: Vec::new(),
            }
        }
    }

    impl PlatformEffects for NotifTestEffects {
        fn platform_tag(&self) -> &'static str {
            "darwin"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "test-upd"
        }
        fn manual_update_message(&self) -> &'static str {
            "manual"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(
            &mut self,
            _url: &str,
        ) -> Result<super::super::ExternalUrlOutput, String> {
            Ok(super::super::ExternalUrlOutput::Recorded)
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> std::io::Result<PathBuf> {
            Ok(directory.to_path_buf())
        }
        fn open_regular_profile_file(
            &self,
            directory: &Path,
            filename: &str,
        ) -> std::io::Result<std::fs::File> {
            std::fs::File::open(directory.join(filename))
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
            "memory"
        }
        fn secrets_status(&self) -> Value {
            json!({ "mode": "memory" })
        }
        fn mail_notifications_supported(&self) -> bool {
            self.supported
        }
        fn show_mail_notification(
            &mut self,
            request: &MailNotificationRequest,
        ) -> Result<NotificationDelivery, String> {
            if !self.supported {
                return Ok(NotificationDelivery::Unsupported);
            }
            if self.fail_show {
                return Err("OS denied".to_owned());
            }
            self.shown.push(request.clone());
            Ok(NotificationDelivery::Recorded)
        }
        fn smoke_mail_notifications(&self) -> &[MailNotificationRequest] {
            &[]
        }
    }

    #[test]
    fn w3_s4_notification_privacy_settings_states_dedup_and_click_target_queue() {
        let dir = std::env::temp_dir().join(format!(
            "morrow-w3s4-notif-{}",
            morrow_mail_engine::storage::random_hex(6)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-1', 'a@example.invalid', 'a@example.invalid', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap');
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, PRIMARY KEY (account_id, path));
                 INSERT INTO folders VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox', NULL, 1, 1, 1);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, account_id TEXT NOT NULL, folder_path TEXT NOT NULL, uid INTEGER NOT NULL DEFAULT 0, uid_validity INTEGER NOT NULL DEFAULT 0, thread_id TEXT NOT NULL DEFAULT '', rfc_message_id TEXT, in_reply_to TEXT, subject TEXT NOT NULL DEFAULT '', snippet TEXT NOT NULL DEFAULT '', from_addr TEXT NOT NULL DEFAULT '', from_address TEXT, from_display_name TEXT, to_json TEXT NOT NULL DEFAULT '[]', cc_json TEXT NOT NULL DEFAULT '[]', bcc_json TEXT NOT NULL DEFAULT '[]', date_iso TEXT NOT NULL, date_source TEXT, list_sort_ts INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 1, starred INTEGER NOT NULL DEFAULT 0, is_draft INTEGER NOT NULL DEFAULT 0, draft_pending INTEGER NOT NULL DEFAULT 0, has_attachments INTEGER NOT NULL DEFAULT 0, html_body TEXT, text_body TEXT, attachments_json TEXT NOT NULL DEFAULT '[]', body_complete INTEGER NOT NULL DEFAULT 0, body_warning TEXT, gmail_id TEXT, has_body INTEGER);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, subject, snippet, from_addr, from_display_name, date_iso, list_sort_ts, unread)
                 VALUES ('msg-1', 'acct-1', 'INBOX', 10, 1, 'Quarterly\x07\u{202E} Report', 'Body snippet ya29.secret_token_12345', 'alice@example.invalid', 'Alice\x1B[31m', '2026-12-09T05:00:00Z', 1796792400000, 1);",
            )
            .unwrap();
        }

        // 1. Privacy & bidi/control/secret sanitization checks.
        assert_eq!(
            format_notification_content("hidden", 1, "Alice", "Secret Subject", "Secret Body"),
            ("Morrow Mail".to_owned(), "New mail in Inbox".to_owned())
        );
        assert_eq!(
            format_notification_content("sender", 1, "Alice\u{202E}\x07", "Secret Subject", "Body"),
            (
                "New mail from Alice".to_owned(),
                "New message in Inbox".to_owned()
            )
        );
        let (msg_title, msg_body) = format_notification_content(
            "message",
            1,
            "Alice",
            "Quarterly\u{202E} Report",
            "Token ya29.abc123def456",
        );
        assert_eq!(msg_title, "Alice");
        assert!(!msg_body.contains('\u{202E}'));
        assert!(!msg_body.contains("ya29.abc123def456"));
        assert!(msg_body.contains("[redacted]"));
        assert_eq!(
            format_notification_content("message", 3, "Alice", "Secret", "Body"),
            (
                "Morrow Mail".to_owned(),
                "3 new messages in Inbox".to_owned()
            )
        );

        // 2. Settings state reporting: unsupported -> ready -> disabled -> failed.
        let core_unsup = LiveCore::new(dir.clone(), NotifTestEffects::new(false)).unwrap();
        let st_unsup = core_unsup.reply(
            Window::Main,
            &json!({ "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(st_unsup["value"]["data"]["state"], "unsupported");

        let core = LiveCore::new(dir.clone(), NotifTestEffects::new(true)).unwrap();
        let st_ready = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(st_ready["value"]["data"]["state"], "ready");

        // 3. Arrival reservation, dedup, click activation, and atomic takeNotificationTarget.
        let now = now_epoch_ms();
        core.with_state(|s| {
            s.notification_gate_since_ms = now.saturating_sub(10_000);
        });
        let arrival = morrow_mail_engine::transport::InboxArrival {
            account_id: "acct-1".to_owned(),
            folder_id: "INBOX".to_owned(),
            message_id: "msg-1".to_owned(),
            dedup_key: "INBOX:1:10".to_owned(),
            provider_received_ms: i64::try_from(now).unwrap(),
            from_display: "Alice".to_owned(),
            subject: "Quarterly Report".to_owned(),
            snippet: "See attached".to_owned(),
        };
        process_inbox_arrival_notifications(&core, std::slice::from_ref(&arrival));
        let shown = core.with_effects(|e| e.shown.clone());
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].title, "Morrow Mail");
        assert_eq!(shown[0].body, "New mail in Inbox");

        // Duplicate arrival must stay silent even if cooldown bypassed.
        core.with_state(|s| s.last_notification_shown_ms = 0);
        process_inbox_arrival_notifications(&core, std::slice::from_ref(&arrival));
        assert_eq!(core.with_effects(|e| e.shown.len()), 1);

        // Click activates target and broadcasts mail:notificationClicked; takeNotificationTarget drains once.
        assert!(core.activate_notification(&shown[0].id));
        let taken = core.reply(
            Window::Main,
            &json!({ "channel": "mail:takeNotificationTarget" }),
        );
        assert_eq!(
            taken["value"]["data"],
            json!({ "accountId": "acct-1", "folderId": "INBOX", "messageId": "msg-1" })
        );
        let taken_again = core.reply(
            Window::Main,
            &json!({ "channel": "mail:takeNotificationTarget" }),
        );
        assert_eq!(taken_again["value"]["data"], Value::Null);
        assert!(core.has_cached_mail());

        // Disabling notifications updates state to "disabled".
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetMailNotificationsEnabled", "payload": false }),
        );
        let st_dis = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(st_dis["value"]["data"]["state"], "disabled");

        // Re-enabling + failed delivery updates state to "failed".
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetMailNotificationsEnabled", "payload": true }),
        );
        core.with_effects(|e| e.fail_show = true);
        core.with_state(|s| {
            s.last_notification_shown_ms = 0;
            s.notification_gate_since_ms = now.saturating_sub(10_000);
        });
        let arrival2 = morrow_mail_engine::transport::InboxArrival {
            account_id: "acct-1".to_owned(),
            folder_id: "INBOX".to_owned(),
            message_id: "msg-1".to_owned(),
            dedup_key: "INBOX:1:11".to_owned(),
            provider_received_ms: i64::try_from(now).unwrap(),
            from_display: "Alice".to_owned(),
            subject: "Second".to_owned(),
            snippet: "Second".to_owned(),
        };
        process_inbox_arrival_notifications(&core, &[arrival2]);
        let st_fail = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(st_fail["value"]["data"]["state"], "failed");

        // Unsupported delivery outcome reports "unsupported" even when platform capability is true.
        record_notification_delivery_result(&core, false, true);
        let st_runtime_unsup = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getNotificationSettings" }),
        );
        assert_eq!(st_runtime_unsup["value"]["data"]["state"], "unsupported");

        // Mixed-case IMAP "Inbox" folder_path arrives, fires notification, and preserves folderId="Inbox".
        core.with_effects(|e| e.fail_show = false);
        record_notification_delivery_result(&core, true, false);
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO folders VALUES ('acct-1', 'Inbox', 'Inbox', 'inbox', NULL, 1, 1, 1);",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, subject, snippet, from_addr, from_display_name, date_iso, list_sort_ts, unread)
                 VALUES ('msg-mixed', 'acct-1', 'Inbox', 12, 1, 'Mixed Inbox', 'Hi', 'bob@example.invalid', 'Bob', '2026-12-09T05:05:00Z', 1796792700000, 1);",
                [],
            )
            .unwrap();
        }
        core.with_state(|s| {
            s.last_notification_shown_ms = 0;
            s.notification_gate_since_ms = now.saturating_sub(10_000);
        });
        let mixed_arrival = morrow_mail_engine::transport::InboxArrival {
            account_id: "acct-1".to_owned(),
            folder_id: "Inbox".to_owned(),
            message_id: "msg-mixed".to_owned(),
            dedup_key: "Inbox:1:12".to_owned(),
            provider_received_ms: i64::try_from(now).unwrap(),
            from_display: "Bob".to_owned(),
            subject: "Mixed Inbox".to_owned(),
            snippet: "Hi".to_owned(),
        };
        process_inbox_arrival_notifications(&core, &[mixed_arrival]);
        let shown_after_mixed = core.with_effects(|e| e.shown.clone());
        assert_eq!(shown_after_mixed.len(), 2);
        assert!(core.activate_notification(&shown_after_mixed[1].id));
        let taken_mixed = core.reply(
            Window::Main,
            &json!({ "channel": "mail:takeNotificationTarget" }),
        );
        assert_eq!(
            taken_mixed["value"]["data"],
            json!({ "accountId": "acct-1", "folderId": "Inbox", "messageId": "msg-mixed" })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s4_sync_scheduler_single_flight_backoff_rate_limit_and_needs_auth() {
        use std::io::{BufRead as _, BufReader as SyncBufReader, Write as _};

        let _env_guard = super::transfer_to_local_tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_env = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
        struct RestoreEnv(Option<String>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match self.0.as_ref() {
                    Some(v) => std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", v),
                    None => std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON"),
                }
            }
        }
        let _restore_env = RestoreEnv(prev_env);

        let dir = std::env::temp_dir().join(format!(
            "morrow-w3s4-sched-{}",
            morrow_mail_engine::storage::random_hex(6)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-im', 'a@example.test', 'a@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap'),
                        ('acct-auth', 'b@example.test', 'b@example.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'oauth2', 'imap');
                 UPDATE accounts SET auth_error = 'Reconnect required' WHERE id = 'acct-auth';
                 CREATE TABLE folders (account_id TEXT, path TEXT, name TEXT, well_known TEXT, provider_id TEXT, uid_validity INTEGER DEFAULT 0, unread INTEGER DEFAULT 0, total INTEGER DEFAULT 0, PRIMARY KEY (account_id, path));
                 INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-im', 'INBOX', 'Inbox', 'inbox');
                 INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-auth', 'INBOX', 'Inbox', 'inbox');",
            )
            .unwrap();
        }

        let mut effects = NotifTestEffects::new(true);
        effects.write_secret("acct-im", "pw").unwrap();
        effects
            .write_secret(
                "oauth:imap:acct-auth",
                r#"{"accessToken":"tok","refreshToken":"ref","expiresAt":0}"#,
            )
            .unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();

        // 1. Single-flight lock: while user permit is held, background try_acquire_background returns None.
        {
            let _user = core.sync_coordinator.acquire_user("acct-im");
            assert!(core.sync_coordinator.has_user_waiting("acct-im"));
            assert!(core
                .sync_coordinator
                .try_acquire_background("acct-im")
                .is_none());
        }
        assert!(!core.sync_coordinator.has_user_waiting("acct-im"));
        assert!(core
            .sync_coordinator
            .try_acquire_background("acct-im")
            .is_some());

        // 2. needs_auth accounts are skipped, and transient failure sets 5s -> 15s -> 45s backoff.
        morrow_mail_engine::transport::set_online(true);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let auth_seen = Arc::new(AtomicBool::new(false));
        let auth_seen_srv = Arc::clone(&auth_seen);
        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop_srv.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut rd = SyncBufReader::new(stream.try_clone().unwrap());
                        let mut wr = stream;
                        let _ = wr.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                        let mut line = String::new();
                        while rd.read_line(&mut line).unwrap_or(0) > 0 {
                            let t = line.trim();
                            let tag = t.split_whitespace().next().unwrap_or("A001");
                            if t.contains("XOAUTH2") {
                                auth_seen_srv.store(true, Ordering::SeqCst);
                            }
                            if t.contains("CAPABILITY") {
                                let _ = wr.write_all(
                                    format!("* CAPABILITY IMAP4rev1\r\n{tag} OK capability\r\n")
                                        .as_bytes(),
                                );
                            } else if t.contains("LOGIN") {
                                let _ = wr.write_all(
                                    format!("{tag} OK logged in\r\n").as_bytes(),
                                );
                            } else if t.contains("SELECT") || t.contains("EXAMINE") {
                                let _ = wr.write_all(
                                    format!("{tag} NO transient failure\r\n").as_bytes(),
                                );
                            } else if t.contains("LOGOUT") {
                                let _ = wr.write_all(format!("{tag} OK bye\r\n").as_bytes());
                                break;
                            }
                            let _ = wr.flush();
                            line.clear();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let cfg = json!({ "imapPort": port }).to_string();
        std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", &cfg);
        let _ = run_background_sync_tick(&core);
        drop(_restore_env);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();

        assert!(
            !auth_seen.load(Ordering::SeqCst),
            "needs_auth account must not be polled by background scheduler"
        );
        core.with_state(|s| {
            let bg = &s.bg_accounts["acct-im"];
            assert_eq!(bg.consecutive_failures, 1);
            assert!(bg.backoff_until_ms >= bg.last_poll_at_ms);
        });

        // 3. 429 rate-limit detection marks paused_until in BodyProgress.
        assert!(is_rate_limit_sync_error(
            "provider_unavailable",
            "Gmail sync failed (HTTP 429)."
        ));
        assert!(is_rate_limit_sync_error("rate_limited", "Too fast"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bg_sync_retries_when_mail_db_unavailable_instead_of_sleeping() {
        let _env_guard = super::transfer_to_local_tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_online = morrow_mail_engine::transport::is_online();
        morrow_mail_engine::transport::set_online(true);
        struct RestoreOnline(bool);
        impl Drop for RestoreOnline {
            fn drop(&mut self) {
                morrow_mail_engine::transport::set_online(self.0);
            }
        }
        let _restore = RestoreOnline(prev_online);

        let dir = std::env::temp_dir().join(format!(
            "morrow-bg-sync-retry-{}",
            morrow_mail_engine::storage::random_hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let effects = NotifTestEffects::new(true);
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();

        // Simulate an unopenable mail.sqlite (non-SQLite bytes) while the file exists.
        std::fs::write(dir.join(super::super::MAIL_DB), b"not-a-sqlite-database").unwrap();
        core.release_cached_db_for_write();

        assert!(read_syncable_accounts_and_folders_checked(&core).is_none());
        let before = now_epoch_ms();
        let retry_at = run_background_sync_tick(&core)
            .expect("transient DB open failure must schedule retry rather than sleep indefinitely");
        assert!(retry_at >= before && retry_at <= before.saturating_add(2_000));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_s4_imap_idle_oauth2_auth_failed_caps_refresh_retry_at_once() {
        use std::io::{BufRead as _, BufReader as StdBufReader, Read as _};
        use std::sync::atomic::AtomicUsize;

        let _env_guard = super::transfer_to_local_tests::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev_env = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
        struct RestoreEnv(Option<String>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                match self.0.as_ref() {
                    Some(v) => std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", v),
                    None => std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON"),
                }
            }
        }
        let _restore_env = RestoreEnv(prev_env);

        let dir = std::env::temp_dir().join(format!(
            "morrow-w3s4-oa-idle-{}",
            morrow_mail_engine::storage::random_hex(6)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "CREATE TABLE accounts (id TEXT PRIMARY KEY, email TEXT, username TEXT, profile TEXT, imap_host TEXT, imap_port INTEGER, imap_tls INTEGER, smtp_host TEXT, smtp_port INTEGER, smtp_tls INTEGER, delimiter TEXT, auth_error TEXT, created_at INTEGER, display_name TEXT, auth_kind TEXT, mail_transport TEXT, gmail_generation INTEGER);
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-oa', 'oa@outlook.com', 'oa@outlook.com', 'outlook', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'oauth2', 'imap');",
            )
            .unwrap();
        }

        let mut effects = NotifTestEffects::new(true);
        effects
            .write_secret(
                "acct-oa",
                &json!({
                    "provider": "microsoft",
                    "purpose": "imap",
                    "accessToken": "stale-tok-1",
                    "refreshToken": "rt-oa-1",
                    "grantedScopes": "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
                    "expiresAtMs": 9_999_999_999_999_i64
                })
                .to_string(),
            )
            .unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();

        let refresh_count = Arc::new(AtomicUsize::new(0));
        let refresh_count_srv = Arc::clone(&refresh_count);
        let tok_stop = Arc::new(AtomicBool::new(false));
        let tok_stop_srv = Arc::clone(&tok_stop);
        let tok_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let tok_port = tok_listener.local_addr().unwrap().port();
        tok_listener.set_nonblocking(true).unwrap();
        let tok_srv = std::thread::spawn(move || {
            while !tok_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = tok_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(val) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = val.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                }
                let n = refresh_count_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let resp = json!({ "access_token": format!("fresh-tok-{n}"), "expires_in": 3600 })
                    .to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                        resp.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let auth_attempts = Arc::new(AtomicUsize::new(0));
        let auth_attempts_srv = Arc::clone(&auth_attempts);
        let im_stop = Arc::new(AtomicBool::new(false));
        let im_stop_srv = Arc::clone(&im_stop);
        let im_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let im_port = im_listener.local_addr().unwrap().port();
        im_listener.set_nonblocking(true).unwrap();
        let im_srv = std::thread::spawn(move || {
            while !im_stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = im_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE AUTH=XOAUTH2] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let t = line.trim();
                    let tag = t.split_whitespace().next().unwrap_or("A001");
                    if t.contains("AUTHENTICATE XOAUTH2") {
                        auth_attempts_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = s.write_all(
                            format!("{tag} NO [AUTHENTICATIONFAILED] IMAP disabled\r\n").as_bytes(),
                        );
                        let _ = s.flush();
                        break;
                    }
                    line.clear();
                }
            }
        });

        morrow_mail_engine::transport::set_online(true);
        let cfg = json!({ "imapPort": im_port, "microsoftTokenPort": tok_port }).to_string();
        std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", &cfg);

        let task_cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
        core.app_runtime
            .block_on(run_account_idle_task_with_retry_delay_ms(
                core.clone_without_scheduler(),
                "acct-oa".to_owned(),
                task_cancel,
                15,
            ));

        drop(_restore_env);
        tok_stop.store(true, Ordering::SeqCst);
        im_stop.store(true, Ordering::SeqCst);
        tok_srv.join().unwrap();
        im_srv.join().unwrap();

        assert_eq!(
            refresh_count.load(Ordering::SeqCst),
            1,
            "persistent OAuth2 AuthFailed must refresh token at most once"
        );
        assert_eq!(
            auth_attempts.load(Ordering::SeqCst),
            2,
            "expected initial auth + 1 retry after refresh"
        );
        let needs_auth = core.with_state(|s| s.bg_accounts["acct-oa"].needs_auth);
        assert!(
            needs_auth,
            "second AuthFailed must mark bg.needs_auth = true"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod bg_body_2_tests {
    use super::*;
    use rusqlite::Connection;
    use std::io::{BufRead as _, BufReader as StdBufReader};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Condvar, Mutex,
    };

    struct BgTestEffects {
        secrets: super::super::MemorySandboxSecrets,
        notifications_supported: bool,
        shown_notifications: Vec<MailNotificationRequest>,
        mail_db_opens: Arc<AtomicUsize>,
    }

    impl BgTestEffects {
        fn new() -> Self {
            Self {
                secrets: super::super::MemorySandboxSecrets::default(),
                notifications_supported: false,
                shown_notifications: Vec::new(),
                mail_db_opens: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn with_notifications() -> Self {
            Self {
                secrets: super::super::MemorySandboxSecrets::default(),
                notifications_supported: true,
                shown_notifications: Vec::new(),
                mail_db_opens: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl PlatformEffects for BgTestEffects {
        fn platform_tag(&self) -> &'static str {
            "darwin"
        }
        fn update_nonce_prefix(&self) -> &'static str {
            "test-upd"
        }
        fn manual_update_message(&self) -> &'static str {
            "manual"
        }
        fn write_clipboard(&mut self, _text: &str) -> Result<ClipboardOutput, String> {
            Ok(ClipboardOutput::InMemory)
        }
        fn smoke_clipboard_text(&self) -> Option<&str> {
            None
        }
        fn open_external_url(
            &mut self,
            _url: &str,
        ) -> Result<super::super::ExternalUrlOutput, String> {
            Ok(super::super::ExternalUrlOutput::Recorded)
        }
        fn smoke_external_urls(&self) -> &[String] {
            &[]
        }
        fn validate_profile_dir(&self, directory: &Path) -> std::io::Result<PathBuf> {
            Ok(directory.to_path_buf())
        }
        fn open_regular_profile_file(
            &self,
            directory: &Path,
            filename: &str,
        ) -> std::io::Result<std::fs::File> {
            if filename == super::super::MAIL_DB {
                self.mail_db_opens.fetch_add(1, Ordering::SeqCst);
            }
            std::fs::File::open(directory.join(filename))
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
            "memory"
        }
        fn secrets_status(&self) -> Value {
            json!({ "mode": "memory" })
        }
        fn mail_notifications_supported(&self) -> bool {
            self.notifications_supported
        }
        fn show_mail_notification(
            &mut self,
            request: &MailNotificationRequest,
        ) -> Result<NotificationDelivery, String> {
            if !self.notifications_supported {
                return Ok(NotificationDelivery::Unsupported);
            }
            self.shown_notifications.push(request.clone());
            Ok(NotificationDelivery::Recorded)
        }
    }

    struct LoopbackGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        prev_env: Option<String>,
        prev_online: bool,
    }

    impl LoopbackGuard {
        fn set(cfg: &Value) -> Self {
            let lock = super::lock_test_env();
            let prev_env = std::env::var("MORROW_MAIL_TEST_LOOPBACK_JSON").ok();
            let prev_online = morrow_mail_engine::transport::is_online();
            morrow_mail_engine::transport::set_online(true);
            std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", cfg.to_string());
            Self {
                _lock: lock,
                prev_env,
                prev_online,
            }
        }
    }

    impl Drop for LoopbackGuard {
        fn drop(&mut self) {
            morrow_mail_engine::transport::set_online(self.prev_online);
            match self.prev_env.as_ref() {
                Some(v) => std::env::set_var("MORROW_MAIL_TEST_LOOPBACK_JSON", v),
                None => std::env::remove_var("MORROW_MAIL_TEST_LOOPBACK_JSON"),
            }
        }
    }

    fn fresh_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}",
            morrow_mail_engine::storage::random_hex(6)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn insert_msg(
        db: &Connection,
        id: &str,
        acct: &str,
        folder: &str,
        uid: i64,
        ts: i64,
        (is_draft, draft_pending, retry_blocked): (i64, i64, i64),
    ) {
        db.execute(
            "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, is_draft, draft_pending, body_complete, body_retry_blocked)
             VALUES (?1, ?2, ?3, ?4, 77, ?1, ?1, 'snip', 'a@ex.test', '[]', '2026-12-15T10:00:00Z', ?5, ?6, ?7, 0, ?8)",
            params![id, acct, folder, uid, ts, is_draft, draft_pending, retry_blocked],
        )
        .unwrap();
    }

    fn send_imap_fetch_response(s: &mut std::net::TcpStream, tag: &str, uid: i64, raw: &[u8]) {
        let mut out = format!(
            "* 1 FETCH (UID {uid} FLAGS () RFC822.SIZE {} BODY[] {{{}}}\r\n",
            raw.len(),
            raw.len()
        )
        .into_bytes();
        out.extend_from_slice(raw);
        out.extend_from_slice(format!(")\r\n{tag} OK FETCH\r\n").as_bytes());
        let _ = s.write_all(&out);
        let _ = s.flush();
    }

    #[test]
    fn compose_reader_open_validates_cached_target_and_replaces_existing_reader() {
        let profile = tempfile::tempdir().unwrap();
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, profile.path()).unwrap();
        Connection::open(profile.path().join(super::super::MAIL_DB))
            .unwrap()
            .execute_batch(
                "INSERT INTO messages (id, account_id, folder_path, thread_id) VALUES
                    ('source', 'a', 'INBOX', 't'), ('newer', 'a', 'INBOX', 't'),
                    ('other', 'b', 'INBOX', 't');",
            )
            .unwrap();
        let core = LiveCore::new(profile.path().to_owned(), effects).unwrap();
        let open = |window, payload| {
            core.reply(
                window,
                &json!({ "channel": "reader:open", "payload": payload }),
            )
        };
        let source = json!({ "accountId": "a", "messageId": "source" });
        let newer = json!({ "accountId": "a", "messageId": "newer" });
        assert_eq!(open(Window::Main, source)["openReader"], true);
        assert_eq!(
            open(Window::Main, newer.clone())["error"],
            "Reader is already open"
        );
        for payload in [
            json!({ "accountId": "a", "messageId": "other" }),
            json!({ "accountId": "", "messageId": "newer" }),
            json!({ "accountId": LOCAL_ACCOUNT_ID, "messageId": "newer" }),
        ] {
            assert_eq!(open(Window::Compose, payload)["error"], "Unknown message");
        }
        assert_eq!(
            open(
                Window::Compose,
                json!({ "accountId": "a", "messageId": "newer", "link": null }),
            )["error"],
            "Unsupported channel"
        );
        for window in [Window::Translate, Window::ReceiptPdf, Window::AiSetup] {
            assert!(open(window, newer.clone())["error"].is_string());
        }
        let seed = || core.reply(Window::Reader, &json!({ "channel": "reader:pullSeed" }));
        assert_eq!(seed()["value"]["messageId"], "source");
        let replaced = open(Window::Compose, newer);
        assert_eq!(replaced["openReader"], true);
        assert_eq!(replaced["readerTarget"]["messageId"], "newer");
        assert_eq!(seed()["value"], replaced["readerTarget"]);
    }

    #[test]
    fn bg_body_2_t1_t2_priority_exclusions_and_attachment_isolation() {
        let dir = fresh_temp_dir("morrow-bg2-t1t2");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-im", "pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-im', 'a@ex.test', 'a@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap')",
                [],
            )
            .unwrap();
            for (path, wk) in [
                ("INBOX", Some("inbox")),
                ("Archive", Some("archive")),
                ("Work", None),
                ("Trash", Some("deleteditems")),
                ("Spam", Some("junkemail")),
                ("Drafts", Some("drafts")),
                ("__morrow_stage", None),
            ] {
                db.execute(
                    "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES ('acct-im', ?1, ?1, ?2, 77)",
                    params![path, wk],
                )
                .unwrap();
            }

            insert_msg(
                &db,
                "m-arch-old",
                "acct-im",
                "Archive",
                1,
                now_ms - 5000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-arch-new",
                "acct-im",
                "Archive",
                2,
                now_ms - 1000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-in-old",
                "acct-im",
                "INBOX",
                3,
                now_ms - 6000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-in-new",
                "acct-im",
                "INBOX",
                4,
                now_ms - 2000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-work",
                "acct-im",
                "Work",
                5,
                now_ms - 3000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-trash",
                "acct-im",
                "Trash",
                6,
                now_ms - 500,
                (0, 0, 0),
            );
            insert_msg(&db, "m-spam", "acct-im", "Spam", 7, now_ms - 400, (0, 0, 0));
            insert_msg(
                &db,
                "m-drafts",
                "acct-im",
                "Drafts",
                8,
                now_ms - 300,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-isdraft",
                "acct-im",
                "INBOX",
                9,
                now_ms - 200,
                (1, 0, 0),
            );
            insert_msg(
                &db,
                "m-pend",
                "acct-im",
                "INBOX",
                10,
                now_ms - 100,
                (0, 1, 0),
            );
            insert_msg(&db, "m-blk", "acct-im", "INBOX", 11, now_ms - 50, (0, 0, 1));
            insert_msg(
                &db,
                "m-int",
                "acct-im",
                "__morrow_stage",
                12,
                now_ms - 40,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-too-old",
                "acct-im",
                "INBOX",
                13,
                now_ms - 190 * 86_400_000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-cid-pdf",
                "acct-im",
                "INBOX",
                14,
                now_ms - 9000,
                (0, 0, 0),
            );

            // Verify SQLite uses partial index messages_incomplete_body_sort.
            let plan: String = db
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT m.id FROM messages m
                     WHERE m.account_id = 'acct-im'
                       AND m.body_complete = 0
                       AND m.is_draft = 0
                       AND m.draft_pending = 0
                       AND m.body_retry_blocked = 0
                       AND m.list_sort_ts >= 1",
                )
                .unwrap()
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .filter_map(Result::ok)
                .collect::<Vec<_>>()
                .join(" | ");
            assert!(
                plan.contains("messages_incomplete_body_sort"),
                "expected partial index in query plan: {plan}"
            );
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let fetched_uids = Arc::new(Mutex::new(Vec::<i64>::new()));
        let fetched_uids_srv = Arc::clone(&fetched_uids);
        let login_count = Arc::new(AtomicUsize::new(0));
        let login_count_srv = Arc::clone(&login_count);

        let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2Z0AAAAASUVORK5CYII=";
        let pdf_b64 = "QUFB".repeat(533_334); // ~1.2 MB ordinary PDF attachment

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        login_count_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 10 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)") {
                        let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                        let uid: i64 = upper
                            .strip_prefix("UID FETCH ")
                            .and_then(|rest| rest.split_whitespace().next())
                            .and_then(|tok| tok.parse().ok())
                            .unwrap_or(0);
                        fetched_uids_srv.lock().unwrap().push(uid);
                        if uid == 14 {
                            let mime = format!(
                                "From: a@ex.test\r\nSubject: With CID and PDF\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>CidPic <img src=\"cid:logo\"></p>\r\n--b1\r\nContent-Type: image/png; name=\"logo.png\"\r\nContent-Transfer-Encoding: base64\r\nContent-ID: <logo>\r\n\r\n{png_b64}\r\n--b1\r\nContent-Type: application/pdf; name=\"ordinary.pdf\"\r\nContent-Disposition: attachment; filename=\"ordinary.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{pdf_b64}\r\n--b1--\r\n"
                            );
                            send_imap_fetch_response(&mut s, tag, uid, mime.as_bytes());
                        } else {
                            let raw = format!(
                                "From: a@ex.test\r\nSubject: Msg {uid}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBody for uid {uid}"
                            );
                            send_imap_fetch_response(&mut s, tag, uid, raw.as_bytes());
                        }
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let h_reply = core.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetSyncHorizonDays", "payload": 180 }),
        );
        assert_eq!(h_reply["value"], 180, "{h_reply}");
        core.with_state(|s| {
            s.active_scope = Some(("acct-im".to_owned(), "Archive".to_owned()));
            let bg = s.bg_accounts.entry("acct-im".to_owned()).or_default();
            bg.healthy = true;
            bg.last_poll_at_ms = now_epoch_ms();
        });

        let wake = run_background_sync_tick(&core);
        assert!(wake.is_some());
        // Within 180 days: 6 eligible messages (2 Archive, 3 INBOX, 1 Work), all fit in <= 8 batch.
        assert_eq!(
            *fetched_uids.lock().unwrap(),
            vec![2, 1, 4, 3, 14, 5],
            "must prioritize open folder (Archive) -> INBOX -> Work newest-first"
        );
        assert_eq!(login_count.load(Ordering::SeqCst), 1);

        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            for excluded in [
                "m-trash",
                "m-spam",
                "m-drafts",
                "m-isdraft",
                "m-pend",
                "m-blk",
                "m-int",
                "m-too-old",
            ] {
                let comp: i64 = db
                    .query_row(
                        "SELECT body_complete FROM messages WHERE id = ?1",
                        [excluded],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(comp, 0, "{excluded} must stay body_complete = 0");
            }
            // T2: cid image inlined, ordinary PDF metadata preserved, attachment_bytes = 0 rows.
            let (html_14, comp_14, atts_14): (Option<String>, i64, String) = db
                .query_row(
                    "SELECT html_body, body_complete, attachments_json FROM messages WHERE id = 'm-cid-pdf'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(comp_14, 1);
            assert!(html_14.unwrap().contains("data:image/png;base64,"));
            assert!(atts_14.contains("ordinary.pdf"));
            let att_rows: i64 = db
                .query_row("SELECT COUNT(*) FROM attachment_bytes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                att_rows, 0,
                "ordinary PDF must not populate attachment_bytes"
            );
        }

        // Changing syncHorizonDays to 0 (All) resets body_caught_up and fills m-too-old.
        let h_all = core.reply(
            Window::Main,
            &json!({ "channel": "morrow:configSetSyncHorizonDays", "payload": 0 }),
        );
        assert_eq!(h_all["value"], 0);
        let _ = run_background_sync_tick(&core);
        assert_eq!(
            *fetched_uids.lock().unwrap(),
            vec![2, 1, 4, 3, 14, 5, 13],
            "setting syncHorizonDays=0 must unlock >180d message"
        );

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bg_body_2_t3_t4_foreground_yield_and_reuse_rate_limit() {
        let dir = fresh_temp_dir("morrow-bg2-t3t4");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-im", "pw").unwrap();
        effects
            .write_secret(
                "gm-acct",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "accessToken": "tok-gm",
                    "refreshToken": "rt-gm",
                    "grantedScopes": "https://www.googleapis.com/auth/gmail.modify",
                    "requestedScopes": "https://www.googleapis.com/auth/gmail.modify",
                    "googleClientId": "cid.apps.googleusercontent.com",
                    "expiresAt": 9_999_999_999_i64,
                    "expiresAtMs": 9_999_999_999_999_i64
                })
                .to_string(),
            )
            .unwrap();
        std::fs::write(
            dir.join("google-oauth.json"),
            r#"{"installed":{"client_id":"cid.apps.googleusercontent.com","client_secret":"sec"}}"#,
        )
        .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, gmail_generation)
                 VALUES ('acct-im', 'a@ex.test', 'a@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap', NULL),
                        ('gm-acct', 'g@gm.test', 'g@gm.test', 'gmail', '', 993, 1, '', 465, 1, '/', 'oauth2', 'gmail_api', 1);
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-im', 'INBOX', 'Inbox', 'inbox', 77),
                        ('gm-acct', 'INBOX', 'Inbox', 'inbox', 1);",
            )
            .unwrap();
            for i in 1..=12_i64 {
                insert_msg(
                    &db,
                    &format!("m-u{i}"),
                    "acct-im",
                    "INBOX",
                    i,
                    now_ms + i * 100,
                    (0, 0, 0),
                );
            }
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, is_draft, draft_pending, body_complete, body_retry_blocked, gmail_id)
                 VALUES ('gm-1', 'gm-acct', 'INBOX', 0, 1, 'tg1', 'Gm1', 'snip', 'g@ex.test', '[]', '2026-12-15T10:00:00Z', ?1, 0, 0, 0, 0, 'gid-429')",
                params![now_ms],
            )
            .unwrap();
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let gate_pair = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_pair_srv = Arc::clone(&gate_pair);
        let pause_uid11 = Arc::new(AtomicBool::new(true));
        let pause_uid11_srv = Arc::clone(&pause_uid11);
        let imap_logins = Arc::new(AtomicUsize::new(0));
        let imap_logins_srv = Arc::clone(&imap_logins);
        let imap_selects = Arc::new(AtomicUsize::new(0));
        let imap_selects_srv = Arc::clone(&imap_selects);
        let imap_fetched = Arc::new(Mutex::new(Vec::<i64>::new()));
        let imap_fetched_srv = Arc::clone(&imap_fetched);

        let imap_srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let gp = Arc::clone(&gate_pair_srv);
                let p11 = Arc::clone(&pause_uid11_srv);
                let logins = Arc::clone(&imap_logins_srv);
                let selects = Arc::clone(&imap_selects_srv);
                let fetched = Arc::clone(&imap_fetched_srv);
                std::thread::spawn(move || {
                    s.set_nonblocking(false).unwrap();
                    let mut reader = StdBufReader::new(s.try_clone().unwrap());
                    let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                    let _ = s.flush();
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        let cmd = line.trim_end_matches(['\r', '\n']);
                        let mut parts = cmd.splitn(2, ' ');
                        let tag = parts.next().unwrap_or("");
                        let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                        if upper.starts_with("LOGIN ") {
                            logins.fetch_add(1, Ordering::SeqCst);
                            let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                        } else if upper.starts_with("SELECT ") {
                            selects.fetch_add(1, Ordering::SeqCst);
                            let _ = s.write_all(
                                format!("* 12 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n")
                                    .as_bytes(),
                            );
                        } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)")
                        {
                            let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                        } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                            let uid: i64 = upper
                                .strip_prefix("UID FETCH ")
                                .and_then(|rest| rest.split_whitespace().next())
                                .and_then(|tok| tok.parse().ok())
                                .unwrap_or(0);
                            if uid == 11 && p11.swap(false, Ordering::SeqCst) {
                                let (lk, cv) = &*gp;
                                let mut g = lk.lock().unwrap();
                                g.0 = true;
                                cv.notify_all();
                                while !g.1 {
                                    g = cv.wait(g).unwrap();
                                }
                            }
                            fetched.lock().unwrap().push(uid);
                            let raw = format!(
                                "From: a@ex.test\r\nSubject: U{uid}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nContent {uid}"
                            );
                            send_imap_fetch_response(&mut s, tag, uid, raw.as_bytes());
                        } else if upper == "LOGOUT" {
                            let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                            let _ = s.flush();
                            break;
                        }
                        let _ = s.flush();
                        line.clear();
                    }
                });
            }
        });

        let gm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        gm_listener.set_nonblocking(true).unwrap();
        let stop_gm = Arc::clone(&stop);
        let gm_hits = Arc::new(AtomicUsize::new(0));
        let gm_hits_srv = Arc::clone(&gm_hits);
        let gm_srv = std::thread::spawn(move || {
            while !stop_gm.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                gm_hits_srv.fetch_add(1, Ordering::SeqCst);
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut req_line = String::new();
                let _ = reader.read_line(&mut req_line);
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                        break;
                    }
                }
                let body = r#"{"error":{"code":429,"message":"Rate Limit Exceeded"}}"#;
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": imap_port, "gmailPort": gm_port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let poll_ts = now_epoch_ms();
        core.with_state(|s| {
            for id in ["acct-im", "gm-acct"] {
                let bg = s.bg_accounts.entry(id.to_owned()).or_default();
                bg.healthy = true;
                bg.last_poll_at_ms = poll_ts;
            }
            // Pause gm-acct briefly during T3 so T3 isolates acct-im preemption first.
            s.bg_accounts.get_mut("gm-acct").unwrap().paused_until_ms = poll_ts + 60_000;
        });

        // T3: Start background tick on acct-im; when uid 11 is in flight, trigger foreground openEmail on m-u1.
        let bg_core = core.clone_without_scheduler();
        let bg_handle = std::thread::spawn(move || run_background_sync_tick(&bg_core));

        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }
        let fg_core = core.clone_without_scheduler();
        let fg_handle = std::thread::spawn(move || {
            fg_core.reply(
                Window::Main,
                &json!({
                    "channel": "mail:openEmail",
                    "payload": { "accountId": "acct-im", "emailId": "m-u1" }
                }),
            )
        });

        // Wait until foreground openEmail has signaled foreground_mail_activity and user_waiting.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while (core.foreground_mail_activity.load(Ordering::SeqCst) == 0
            || !core.sync_coordinator.has_user_waiting("acct-im"))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(core.foreground_mail_activity.load(Ordering::SeqCst) > 0);
        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }

        let _ = bg_handle.join().unwrap();
        let fg_reply = fg_handle.join().unwrap();
        assert_eq!(fg_reply["value"]["success"], true, "{fg_reply}");
        assert_eq!(fg_reply["value"]["data"]["email"]["bodyComplete"], true);
        assert_eq!(core.foreground_mail_activity.load(Ordering::SeqCst), 0);

        let fetched_during_t3 = imap_fetched.lock().unwrap().clone();
        // Background batch saw uid 12, uid 11, then yielded (< 8), plus foreground fetched uid 1.
        let bg_count = fetched_during_t3.iter().filter(|&&u| u != 1).count();
        assert!(
            bg_count < 8,
            "background batch must yield before finishing all 8 items: {fetched_during_t3:?}"
        );
        assert_eq!(
            bg_count, 2,
            "expected uids 12 & 11 before yield: {fetched_during_t3:?}"
        );

        // Next tick completes remaining batch (<=8 items) with 1 LOGIN + 1 SELECT!
        let logins_before = imap_logins.load(Ordering::SeqCst);
        let selects_before = imap_selects.load(Ordering::SeqCst);
        core.with_state(|s| {
            s.bg_accounts
                .get_mut("acct-im")
                .unwrap()
                .next_body_fill_at_ms = 0;
        });
        let _ = run_background_sync_tick(&core);
        assert_eq!(imap_logins.load(Ordering::SeqCst) - logins_before, 1);
        assert_eq!(imap_selects.load(Ordering::SeqCst) - selects_before, 1);

        // Also verify mail:send & mail:searchLocal leave 0 leaked foreground guards.
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:searchLocal", "payload": { "accountId": "acct-im", "query": "Content" } }),
        );
        let _ = core.reply(
            Window::Compose,
            &json!({ "channel": "mail:send", "payload": { "accountId": "acct-im" } }),
        );
        assert_eq!(core.foreground_mail_activity.load(Ordering::SeqCst), 0);

        // T4: Unpause gm-acct and verify HTTP 429 triggers 15m pause + BodyProgress state=paused/reason=rate-limit.
        core.with_state(|s| {
            let gm = s.bg_accounts.get_mut("gm-acct").unwrap();
            gm.paused_until_ms = 0;
            gm.next_body_fill_at_ms = 0;
        });
        let before_429 = now_epoch_ms();
        let _ = run_background_sync_tick(&core);
        let gm_paused_until = core.with_state(|s| s.bg_accounts["gm-acct"].paused_until_ms);
        assert!(
            gm_paused_until >= before_429 + morrow_mail_engine::idle::RATE_LIMIT_PAUSE_MS - 10_000,
            "expected 15m pause on 429, got {gm_paused_until} vs {before_429}"
        );
        let status_reply = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getBodySyncStatus", "payload": {} }),
        );
        let gm_row = status_reply["value"]["data"]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["accountId"] == "gm-acct")
            .cloned()
            .unwrap();
        assert_eq!(gm_row["state"], "paused", "{gm_row}");
        assert_eq!(gm_row["reason"], "rate-limit", "{gm_row}");

        let gm_hits_after = gm_hits.load(Ordering::SeqCst);
        let _ = run_background_sync_tick(&core);
        assert_eq!(
            gm_hits.load(Ordering::SeqCst),
            gm_hits_after,
            "paused Gmail account must not issue HTTP requests"
        );

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        gm_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bg_body_2_t5_t6_retry_block_cooldown_fts_and_incomplete_target() {
        let dir = fresh_temp_dir("morrow-bg2-t5t6");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-im", "pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-im', 'a@ex.test', 'a@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-im', 'INBOX', 'Inbox', 'inbox', 77),
                        ('acct-im', 'Trash', 'Trash', 'deleteditems', 77);",
            )
            .unwrap();
            insert_msg(&db, "m-big", "acct-im", "INBOX", 10, now_ms, (0, 0, 0));
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let fetched_uids = Arc::new(Mutex::new(Vec::<i64>::new()));
        let fetched_uids_srv = Arc::clone(&fetched_uids);
        let size_queries = Arc::new(AtomicUsize::new(0));
        let size_queries_srv = Arc::clone(&size_queries);

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 10 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)") {
                        size_queries_srv.fetch_add(1, Ordering::SeqCst);
                        if upper.contains(" 10 ") {
                            let _ = s.write_all(
                                format!(
                                    "* 1 FETCH (UID 10 RFC822.SIZE 4000000)\r\n{tag} OK SIZE\r\n"
                                )
                                .as_bytes(),
                            );
                        } else {
                            let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                        }
                    } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                        let uid: i64 = upper
                            .strip_prefix("UID FETCH ")
                            .and_then(|rest| rest.split_whitespace().next())
                            .and_then(|tok| tok.parse().ok())
                            .unwrap_or(0);
                        fetched_uids_srv.lock().unwrap().push(uid);
                        match uid {
                            10 => {
                                let _ = s.write_all(
                                    format!(
                                        "* 1 FETCH (UID 10 FLAGS () RFC822.SIZE 4000000)\r\n{tag} OK FETCH\r\n"
                                    )
                                    .as_bytes(),
                                );
                            }
                            11 => {
                                let raw = b"From: a@ex.test\r\nSubject: Malformed\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"m1\"\r\n\r\n--m1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPartial malformed body kept\r\n--m1\r\nContent-Type: multipart/alternative\r\n\r\nmissing nested boundary\r\n--m1--\r\n";
                                send_imap_fetch_response(&mut s, tag, 11, raw);
                            }
                            12 => {
                                let _ = s.write_all(
                                    format!("{tag} NO temporary failure on uid 12\r\n").as_bytes(),
                                );
                            }
                            13 => {
                                let raw = b"From: a@ex.test\r\nSubject: Needle Subject\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello ZebraQuantumBackgroundNeedle world";
                                send_imap_fetch_response(&mut s, tag, 13, raw);
                            }
                            19 => {
                                let _ = s.write_all(format!("{tag} OK FETCH\r\n").as_bytes());
                            }
                            _ => {
                                let raw = format!(
                                    "From: a@ex.test\r\nSubject: Msg {uid}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nNormal body {uid}"
                                );
                                send_imap_fetch_response(&mut s, tag, uid, raw.as_bytes());
                            }
                        }
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:bodyUpdated" }),
        );
        core.with_state(|s| {
            let bg = s.bg_accounts.entry("acct-im".to_owned()).or_default();
            bg.healthy = true;
            bg.last_poll_at_ms = now_epoch_ms();
        });

        // Stage A: >3 MiB source-limit marks body_retry_blocked = 1, BodyProgress = limited/source-limit.
        let _ = run_background_sync_tick(&core);
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            let blocked: i64 = db
                .query_row(
                    "SELECT body_retry_blocked FROM messages WHERE id = 'm-big'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(blocked, 1);
        }
        let st_a = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getBodySyncStatus", "payload": {} }),
        );
        let row_a = &st_a["value"]["data"]["accounts"][0];
        assert_eq!(row_a["state"], "limited", "{row_a}");
        assert_eq!(row_a["reason"], "source-limit", "{row_a}");
        assert_eq!(row_a["canOpenIncomplete"], false);

        // Next background tick issues 0 IMAP size/fetch queries.
        let sz_before = size_queries.load(Ordering::SeqCst);
        let _ = run_background_sync_tick(&core);
        assert_eq!(size_queries.load(Ordering::SeqCst), sz_before);

        // Manual Retry download still hits server even when body_retry_blocked = 1.
        let _ = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "acct-im", "emailId": "m-big", "retry": true }
            }),
        );
        assert!(fetched_uids.lock().unwrap().contains(&10));

        // Stage B: Malformed MIME blocks auto retry and lights up View incomplete message.
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            insert_msg(
                &db,
                "m-mal",
                "acct-im",
                "INBOX",
                11,
                now_ms + 100,
                (0, 0, 0),
            );
        }
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let _ = run_background_sync_tick(&core);
        let st_b = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getBodySyncStatus", "payload": {} }),
        );
        let row_b = &st_b["value"]["data"]["accounts"][0];
        assert_eq!(row_b["state"], "error", "{row_b}");
        assert_eq!(row_b["reason"], "incomplete", "{row_b}");
        assert_eq!(row_b["canOpenIncomplete"], true, "{row_b}");
        let target_b = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getIncompleteBodyTarget", "payload": { "accountId": "acct-im" } }),
        );
        assert_eq!(
            target_b["value"]["data"],
            json!({ "accountId": "acct-im", "messageId": "m-mal" })
        );

        // Stage C: 60s transient cooldown skips head-of-line m-transient, completes m-ok-1/2/3, updates FTS + lightweight mail:bodyUpdated!
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            insert_msg(
                &db,
                "m-transient",
                "acct-im",
                "INBOX",
                12,
                now_ms + 500,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-ok-1",
                "acct-im",
                "INBOX",
                13,
                now_ms + 400,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-ok-2",
                "acct-im",
                "INBOX",
                14,
                now_ms + 300,
                (0, 0, 0),
            );
        }
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let _ = run_background_sync_tick(&core);
        assert!(core.with_state(|s| s.bg_accounts["acct-im"]
            .transient_body_failures
            .get("m-transient")
            .is_some_and(|&until| until > now_epoch_ms())));

        // T6b: mail:bodyUpdated is availability-only (no heavy email payload).
        let drained = core.drain_all_events();
        let body_events: Vec<Value> = drained
            .into_iter()
            .filter(|(wk, _)| *wk == WindowKey::Main)
            .flat_map(|(_, evs)| evs)
            .filter(|ev| ev["channel"] == "mail:bodyUpdated")
            .collect();
        let ev_ok1 = body_events
            .iter()
            .find(|ev| ev["payload"]["emailId"] == "m-ok-1")
            .expect("expected mail:bodyUpdated for m-ok-1");
        assert_eq!(ev_ok1["payload"]["accountId"], "acct-im");
        assert_eq!(ev_ok1["payload"]["bodyComplete"], true);
        assert_eq!(ev_ok1["payload"]["hasBody"], true);
        assert_eq!(ev_ok1["payload"]["bodyWarning"], "");
        assert!(ev_ok1["payload"]["bodyVersion"].is_i64());
        assert!(
            ev_ok1["payload"].get("email").is_none(),
            "background mail:bodyUpdated must omit full email payload: {ev_ok1}"
        );

        // Insert another message and trigger tick: uid 12 must be skipped due to 60s cooldown!
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            insert_msg(
                &db,
                "m-ok-3",
                "acct-im",
                "INBOX",
                15,
                now_ms + 250,
                (0, 0, 0),
            );
        }
        fetched_uids.lock().unwrap().clear();
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let _ = run_background_sync_tick(&core);
        assert_eq!(*fetched_uids.lock().unwrap(), vec![15]);

        // T6a: FTS searchLocal immediately hits ZebraQuantumBackgroundNeedle in m-ok-1!
        let search_res = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": { "accountId": "acct-im", "query": "ZebraQuantumBackgroundNeedle" }
            }),
        );
        let search_rows = search_res["value"]["data"].as_array().unwrap();
        assert_eq!(search_rows.len(), 1, "{search_res}");
        assert_eq!(search_rows[0]["id"], "m-ok-1");

        // T6c: Invalidating m-mal flips canOpenIncomplete=false; fallback excludes Trash & body_retry_blocked.
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "UPDATE messages SET body_complete = 1 WHERE id = 'm-mal'",
                [],
            )
            .unwrap();
            insert_msg(
                &db,
                "m-trash-inc",
                "acct-im",
                "Trash",
                16,
                now_ms + 900,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-blocked-inc",
                "acct-im",
                "INBOX",
                17,
                now_ms + 850,
                (0, 0, 1),
            );
            insert_msg(
                &db,
                "m-eligible-inc",
                "acct-im",
                "INBOX",
                18,
                now_ms + 200,
                (0, 0, 0),
            );
            // Delete m-transient so m-eligible-inc is the newest eligible incomplete message.
            db.execute("DELETE FROM messages WHERE id = 'm-transient'", [])
                .unwrap();
        }
        let st_c = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getBodySyncStatus", "payload": {} }),
        );
        assert_eq!(
            st_c["value"]["data"]["accounts"][0]["canOpenIncomplete"],
            false
        );
        let fallback_target = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getIncompleteBodyTarget", "payload": { "accountId": "acct-im" } }),
        );
        assert_eq!(
            fallback_target["value"]["data"],
            json!({ "accountId": "acct-im", "messageId": "m-eligible-inc" })
        );

        // Stage D: Expunged/gone UID (GoneOrChanged) cools down for 60s without download-failed UI error and skips head-of-line starvation.
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "UPDATE messages SET body_complete = 1, html_body = '<p>ok</p>' WHERE id = 'm-eligible-inc'",
                [],
            )
            .unwrap();
            insert_msg(
                &db,
                "m-gone",
                "acct-im",
                "INBOX",
                19,
                now_ms + 950,
                (0, 0, 0),
            );
        }
        core.with_state(|s| {
            s.bg_accounts
                .entry("acct-im".to_owned())
                .or_default()
                .transient_body_failures
                .remove("m-transient");
        });
        fetched_uids.lock().unwrap().clear();
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let _ = run_background_sync_tick(&core);
        assert_eq!(*fetched_uids.lock().unwrap(), vec![19]);
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            let (bc, brb): (i64, i64) = db
                .query_row(
                    "SELECT body_complete, body_retry_blocked FROM messages WHERE id = 'm-gone'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!((bc, brb), (0, 0));
        }
        let (gone_until, gone_caught_up, gone_next_at) = core.with_state(|s| {
            let bg = &s.bg_accounts["acct-im"];
            (
                bg.transient_body_failures.get("m-gone").copied(),
                bg.body_caught_up,
                bg.next_body_fill_at_ms,
            )
        });
        let gone_until = gone_until.expect("GoneOrChanged must populate transient_body_failures");
        assert!(gone_until > now_epoch_ms());
        assert!(!gone_caught_up);
        assert_eq!(gone_next_at, gone_until);
        let st_d = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getBodySyncStatus", "payload": {} }),
        );
        let row_d = &st_d["value"]["data"]["accounts"][0];
        assert_ne!(row_d["state"], "error", "{row_d}");
        assert_ne!(row_d["reason"], "download-failed", "{row_d}");

        // Re-triggering within cooldown skips m-gone and fetches older m-after-gone without starvation.
        fetched_uids.lock().unwrap().clear();
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let _ = run_background_sync_tick(&core);
        let second_tick_uids = fetched_uids.lock().unwrap().clone();
        assert!(
            second_tick_uids.is_empty(),
            "m-gone must stay cooled down without server retries, got {second_tick_uids:?}"
        );
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            insert_msg(
                &db,
                "m-after-gone",
                "acct-im",
                "INBOX",
                20,
                now_ms + 900,
                (0, 0, 0),
            );
        }
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:setOnline", "payload": { "online": true } }),
        );
        let _ = run_background_sync_tick(&core);
        assert_eq!(*fetched_uids.lock().unwrap(), vec![20]);
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            let after_gone_complete: i64 = db
                .query_row(
                    "SELECT body_complete FROM messages WHERE id = 'm-after-gone'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(after_gone_complete, 1);
        }

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r14_w1b_open_email_skips_duplicate_fetch_when_bg_completed_while_waiting_permit() {
        let dir = fresh_temp_dir("morrow-r14-w1b-bug1");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-im", "pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-im', 'r14-w1b-race@ex.test', 'r14-w1b-race@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-im', 'INBOX', 'Inbox', 'inbox', 77);",
            )
            .unwrap();
            insert_msg(&db, "m-race", "acct-im", "INBOX", 10, now_ms, (0, 0, 0));
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let gate_pair = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gp = Arc::clone(&gate_pair);
        let pause_first = Arc::new(AtomicBool::new(true));
        let pf = Arc::clone(&pause_first);
        let body_fetch_count = Arc::new(AtomicUsize::new(0));
        let bfc = Arc::clone(&body_fetch_count);

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                let mut is_target_account = false;
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        // Reject foreign parallel test accounts redirected by process-global MORROW_MAIL_TEST_LOOPBACK_JSON.
                        if cmd.contains("r14-w1b-race@ex.test") {
                            is_target_account = true;
                            let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                        } else {
                            let _ = s.write_all(format!("{tag} NO wrong account\r\n").as_bytes());
                            let _ = s.flush();
                            break;
                        }
                    } else if !is_target_account {
                        let _ = s.write_all(format!("{tag} NO not logged in\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)") {
                        let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                        bfc.fetch_add(1, Ordering::SeqCst);
                        if pf.swap(false, Ordering::SeqCst) {
                            let (lk, cv) = &*gp;
                            let mut g = lk.lock().unwrap();
                            g.0 = true;
                            cv.notify_all();
                            while !g.1 {
                                g = cv.wait(g).unwrap();
                            }
                        }
                        let raw = b"From: a@ex.test\r\nSubject: Race\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nRace body 10";
                        send_imap_fetch_response(&mut s, tag, 10, raw);
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        core.with_state(|s| {
            let bg = s.bg_accounts.entry("acct-im".to_owned()).or_default();
            bg.healthy = true;
            bg.last_poll_at_ms = now_epoch_ms();
        });

        let bg_core = core.clone_without_scheduler();
        let bg_handle = std::thread::spawn(move || run_background_sync_tick(&bg_core));
        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        let fg_core = core.clone_without_scheduler();
        let fg_handle = std::thread::spawn(move || {
            fg_core.reply(
                Window::Main,
                &json!({
                    "channel": "mail:openEmail",
                    "payload": { "accountId": "acct-im", "emailId": "m-race" }
                }),
            )
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !core.sync_coordinator.has_user_waiting("acct-im")
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(core.sync_coordinator.has_user_waiting("acct-im"));

        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        let _ = bg_handle.join().unwrap();
        let fg_reply = fg_handle.join().unwrap();

        assert_eq!(fg_reply["value"]["success"], true, "{fg_reply}");
        assert_eq!(fg_reply["value"]["data"]["email"]["bodyComplete"], true);
        assert!(
            fg_reply["value"]["data"]["email"]["textBody"]
                .as_str()
                .unwrap_or("")
                .contains("Race body 10"),
            "{fg_reply}"
        );
        assert_eq!(
            body_fetch_count.load(Ordering::SeqCst),
            1,
            "foreground openEmail must reuse SQLite body completed by background without duplicate fetch"
        );

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r14_w1b_open_email_malformed_no_preview_returns_persisted_partial_body() {
        let dir = fresh_temp_dir("morrow-r14-w1b-bug2");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-im", "pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-im', 'a@ex.test', 'a@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-im', 'INBOX', 'Inbox', 'inbox', 77);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, text_body, html_body, is_draft, draft_pending, body_complete, body_retry_blocked)
                 VALUES ('m-mal-noprev', 'acct-im', 'INBOX', 11, 77, 't11', 'Malformed No Preview', '', 'a@ex.test', '[]', '2026-12-15T10:00:00Z', 1000, '', NULL, 0, 0, 0, 0);",
            )
            .unwrap();
            let _ = now_ms;
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                        let raw = b"From: a@ex.test\r\nSubject: Malformed\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"m1\"\r\n\r\n--m1\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nPartial malformed body kept\r\n--m1\r\nContent-Type: multipart/alternative\r\n\r\nmissing nested boundary\r\n--m1--\r\n";
                        send_imap_fetch_response(&mut s, tag, 11, raw);
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "acct-im", "emailId": "m-mal-noprev" }
            }),
        );
        assert_eq!(reply["value"]["success"], true, "{reply}");
        assert_eq!(reply["value"]["data"]["email"]["bodyComplete"], false);
        assert_eq!(reply["value"]["data"]["email"]["hasBody"], true);
        assert!(
            reply["value"]["data"]["email"]["textBody"]
                .as_str()
                .unwrap_or("")
                .contains("Partial malformed body kept"),
            "{reply}"
        );
        assert!(
            !reply["value"]["data"]["email"]["bodyWarning"]
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty(),
            "{reply}"
        );

        let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
        let retry_blocked: i64 = db
            .query_row(
                "SELECT body_retry_blocked FROM messages WHERE id = 'm-mal-noprev'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(retry_blocked, 1);

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r14_w1b_remove_account_cancels_inflight_bg_body_fill_without_resurrection_or_broadcast() {
        let dir = fresh_temp_dir("morrow-r14-w1b-bug3");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-del", "pw").unwrap();
        effects.write_secret("acct-keep", "pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-del', 'del@ex.test', 'del@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap'),
                        ('acct-keep', 'keep@ex.test', 'keep@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-del', 'INBOX', 'Inbox', 'inbox', 77),
                        ('acct-keep', 'INBOX', 'Inbox', 'inbox', 78);",
            )
            .unwrap();
            insert_msg(&db, "m-del-1", "acct-del", "INBOX", 10, now_ms + 200, (0, 0, 0));
            insert_msg(&db, "m-del-2", "acct-del", "INBOX", 11, now_ms + 100, (0, 0, 0));
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let gate_pair = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gp = Arc::clone(&gate_pair);
        let fetched_uids = Arc::new(Mutex::new(Vec::<i64>::new()));
        let fetched_srv = Arc::clone(&fetched_uids);

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 2 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)") {
                        let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                        let uid: i64 = upper
                            .strip_prefix("UID FETCH ")
                            .and_then(|rest| rest.split_whitespace().next())
                            .and_then(|tok| tok.parse().ok())
                            .unwrap_or(0);
                        fetched_srv.lock().unwrap().push(uid);
                        if uid == 10 {
                            let (lk, cv) = &*gp;
                            let mut g = lk.lock().unwrap();
                            g.0 = true;
                            cv.notify_all();
                            while !g.1 {
                                g = cv.wait(g).unwrap();
                            }
                        }
                        let raw = format!(
                            "From: del@ex.test\r\nSubject: Del {uid}\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nDel body {uid}"
                        );
                        send_imap_fetch_response(&mut s, tag, uid, raw.as_bytes());
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:bodyUpdated" }),
        );
        let poll_ts = now_epoch_ms();
        core.with_state(|s| {
            let del = s.bg_accounts.entry("acct-del".to_owned()).or_default();
            del.healthy = true;
            del.last_poll_at_ms = poll_ts;
            let keep = s.bg_accounts.entry("acct-keep".to_owned()).or_default();
            keep.healthy = true;
            keep.last_poll_at_ms = poll_ts;
            keep.body_caught_up = true;
        });

        let bg_core = core.clone_without_scheduler();
        let bg_handle = std::thread::spawn(move || run_background_sync_tick(&bg_core));
        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        let rm = core.reply(
            Window::Main,
            &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-del" } }),
        );
        assert_eq!(rm["value"]["success"], true, "{rm}");

        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        let _ = bg_handle.join().unwrap();

        assert!(
            !core.with_state(|s| s.bg_accounts.contains_key("acct-del")),
            "removed account must not be resurrected in bg_accounts"
        );
        assert!(
            !fetched_uids.lock().unwrap().contains(&11),
            "in-flight batch must yield and skip remaining messages after removeAccount: {:?}",
            *fetched_uids.lock().unwrap()
        );
        let drained = core.drain_all_events();
        let leaked_body_update = drained
            .into_iter()
            .flat_map(|(_, evs)| evs)
            .any(|ev| {
                ev["channel"] == "mail:bodyUpdated" && ev["payload"]["accountId"] == "acct-del"
            });
        assert!(
            !leaked_body_update,
            "removed account must not emit mail:bodyUpdated"
        );
        let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
        assert!(morrow_mail_engine::storage::account_by_id(&db, "acct-keep").is_some());
        assert!(morrow_mail_engine::storage::account_by_id(&db, "acct-del").is_none());

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r14_w1b_password_imap_auth_fail_in_bg_body_fill_persists_auth_error_and_paused_status() {
        let dir = fresh_temp_dir("morrow-r14-w1b-bug4");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-pw", "bad-pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-pw', 'pw@ex.test', 'pw@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-pw', 'INBOX', 'Inbox', 'inbox', 77);",
            )
            .unwrap();
            insert_msg(&db, "m-pw", "acct-pw", "INBOX", 10, now_ms, (0, 0, 0));
        }

        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        imap_listener.set_nonblocking(true).unwrap();
        let smtp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();
        smtp_listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_imap = Arc::clone(&stop);
        let stop_smtp = Arc::clone(&stop);
        let allow_auth = Arc::new(AtomicBool::new(false));
        let allow_imap = Arc::clone(&allow_auth);
        let allow_smtp = Arc::clone(&allow_auth);
        let login_attempts = Arc::new(AtomicUsize::new(0));
        let login_srv = Arc::clone(&login_attempts);

        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let allow_imap = Arc::clone(&allow_imap);
                let login_srv = Arc::clone(&login_srv);
                std::thread::spawn(move || {
                    let mut s = s;
                    s.set_nonblocking(false).unwrap();
                    let mut reader = StdBufReader::new(s.try_clone().unwrap());
                    let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                    let _ = s.flush();
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        let cmd = line.trim_end_matches(['\r', '\n']);
                        let mut parts = cmd.splitn(2, ' ');
                        let tag = parts.next().unwrap_or("");
                        let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                        if upper.starts_with("LOGIN ") {
                            login_srv.fetch_add(1, Ordering::SeqCst);
                            if allow_imap.load(Ordering::SeqCst) {
                                let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                            } else {
                                let _ = s.write_all(
                                    format!("{tag} NO [AUTHENTICATIONFAILED] Bad credentials\r\n")
                                        .as_bytes(),
                                );
                                let _ = s.flush();
                                break;
                            }
                        } else if upper.starts_with("LIST ") {
                            let _ = s.write_all(
                                format!(
                                    "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if upper.starts_with("SELECT ") {
                            let _ = s.write_all(
                                format!(
                                    "* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                                )
                                .as_bytes(),
                            );
                        } else if upper.starts_with("UID SEARCH ") {
                            let _ = s.write_all(
                                format!("* SEARCH 10\r\n{tag} OK SEARCH\r\n").as_bytes(),
                            );
                        } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)") {
                            let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                        } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                            let raw = b"From: pw@ex.test\r\nSubject: Recovered\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nRecovered body";
                            send_imap_fetch_response(&mut s, tag, 10, raw);
                        } else if upper.starts_with("UID FETCH ") {
                            let _ = s.write_all(format!("{tag} OK FETCH\r\n").as_bytes());
                        } else if upper == "LOGOUT" {
                            let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                            let _ = s.flush();
                            break;
                        } else {
                            let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                        }
                        let _ = s.flush();
                        line.clear();
                    }
                });
            }
        });

        let smtp_srv = std::thread::spawn(move || {
            while !stop_smtp.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = smtp_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"220 smtp.ex.test ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let upper = line.trim().to_ascii_uppercase();
                    if upper.starts_with("EHLO ") {
                        let _ = s.write_all(b"250-smtp.ex.test\r\n250 AUTH PLAIN\r\n");
                    } else if upper.starts_with("AUTH PLAIN ") {
                        if allow_smtp.load(Ordering::SeqCst) {
                            let _ = s.write_all(b"235 Authentication successful\r\n");
                        } else {
                            let _ = s.write_all(b"535 Authentication failed\r\n");
                        }
                    } else if upper == "QUIT" {
                        let _ = s.write_all(b"221 bye\r\n");
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": imap_port, "smtpPort": smtp_port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:accountsUpdated" }),
        );
        core.with_state(|s| {
            let bg = s.bg_accounts.entry("acct-pw".to_owned()).or_default();
            bg.healthy = true;
            bg.last_poll_at_ms = now_epoch_ms();
        });

        let _ = run_background_sync_tick(&core);
        let drained = core.drain_all_events();

        assert!(
            core.with_state(|s| s.bg_accounts["acct-pw"].needs_auth),
            "password auth failure must set bg_accounts.needs_auth"
        );
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            let auth_err: Option<String> = db
                .query_row(
                    "SELECT auth_error FROM accounts WHERE id = 'acct-pw'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                auth_err.as_deref().is_some_and(|s| !s.is_empty()),
                "password IMAP ConnectImapErr::Auth must persist accounts.auth_error, got {auth_err:?}"
            );
        }

        let status_reply = core.reply(
            Window::Main,
            &json!({ "channel": "mail:getBodySyncStatus", "payload": {} }),
        );
        let row = &status_reply["value"]["data"]["accounts"][0];
        assert_eq!(row["accountId"], "acct-pw");
        assert_eq!(row["state"], "paused", "{row}");
        assert_eq!(row["reason"], "connection", "{row}");

        let saw_reauth_event = drained.into_iter().flat_map(|(_, evs)| evs).any(|ev| {
            ev["channel"] == "mail:accountsUpdated"
                && ev["payload"]["accounts"]
                    .as_array()
                    .is_some_and(|accts| {
                        accts
                            .iter()
                            .any(|a| a["id"] == "acct-pw" && a["needsReauth"] == true)
                    })
        });
        assert!(
            saw_reauth_event,
            "password IMAP auth failure must broadcast mail:accountsUpdated with needsReauth=true"
        );

        let logins_after_fail = login_attempts.load(Ordering::SeqCst);
        let _ = run_background_sync_tick(&core);
        assert_eq!(
            login_attempts.load(Ordering::SeqCst),
            logins_after_fail,
            "paused needs_auth account must not hammer server on subsequent ticks"
        );

        // Reconnect via mail:connectImapSmtp clears auth_error & bg.needs_auth and resumes body fill.
        allow_auth.store(true, Ordering::SeqCst);
        let reconnect = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:connectImapSmtp",
                "payload": {
                    "expectedAccountId": "acct-pw",
                    "email": "pw@ex.test",
                    "username": "pw@ex.test",
                    "password": "good-pw",
                    "profile": "custom",
                    "custom": {
                        "imap": { "host": "127.0.0.1", "port": imap_port, "tls": false },
                        "smtp": { "host": "127.0.0.1", "port": smtp_port, "tls": false }
                    }
                }
            }),
        );
        assert_eq!(reconnect["value"]["success"], true, "{reconnect}");
        assert!(!core.with_state(|s| s.bg_accounts["acct-pw"].needs_auth));
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            let auth_err: Option<String> = db
                .query_row(
                    "SELECT auth_error FROM accounts WHERE id = 'acct-pw'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(auth_err, None);
        }
        core.with_state(|s| {
            let bg = s.bg_accounts.entry("acct-pw".to_owned()).or_default();
            bg.last_poll_at_ms = now_epoch_ms();
        });
        let _ = run_background_sync_tick(&core);
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            let complete: i64 = db
                .query_row(
                    "SELECT body_complete FROM messages WHERE id = 'm-pw'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(complete, 1);
        }

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        smtp_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r14_w1b_multi_account_bg_sync_tick_does_not_resurrect_removed_second_account() {
        let dir = fresh_temp_dir("morrow-r14-w1b-multi-del");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-1", "pw1").unwrap();
        effects.write_secret("acct-2", "pw2").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, created_at, auth_kind, mail_transport)
                 VALUES ('acct-1', 'one@ex.test', 'one@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 1000, 'password', 'imap'),
                        ('acct-2', 'two@ex.test', 'two@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 2000, 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-1', 'INBOX', 'Inbox', 'inbox', 77),
                        ('acct-2', 'INBOX', 'Inbox', 'inbox', 78);",
            )
            .unwrap();
            insert_msg(&db, "m-1", "acct-1", "INBOX", 10, now_ms + 100, (0, 0, 0));
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let gate_pair = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gp = Arc::clone(&gate_pair);
        let saw_acct2_login = Arc::new(AtomicBool::new(false));
        let saw_acct2_srv = Arc::clone(&saw_acct2_login);

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let body = parts.next().unwrap_or("");
                    let upper = body.to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        if body.contains("two@ex.test") {
                            saw_acct2_srv.store(true, Ordering::SeqCst);
                        }
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 1 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID FETCH ") && upper.contains("RFC822.SIZE)") {
                        let _ = s.write_all(format!("{tag} OK SIZE\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") && upper.contains("BODY.PEEK[]") {
                        let (lk, cv) = &*gp;
                        let mut g = lk.lock().unwrap();
                        g.0 = true;
                        cv.notify_all();
                        while !g.1 {
                            g = cv.wait(g).unwrap();
                        }
                        let raw = b"From: one@ex.test\r\nSubject: One\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBody one";
                        send_imap_fetch_response(&mut s, tag, 10, raw);
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        let poll_ts = now_epoch_ms();
        core.with_state(|s| {
            let one = s.bg_accounts.entry("acct-1".to_owned()).or_default();
            one.healthy = true;
            one.last_poll_at_ms = poll_ts;
            let two = s.bg_accounts.entry("acct-2".to_owned()).or_default();
            two.healthy = true;
            two.last_poll_at_ms = poll_ts;
        });

        let bg_core = core.clone_without_scheduler();
        let bg_handle = std::thread::spawn(move || run_background_sync_tick(&bg_core));
        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        let rm = core.reply(
            Window::Main,
            &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-2" } }),
        );
        assert_eq!(rm["value"]["success"], true, "{rm}");

        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        let _ = bg_handle.join().unwrap();

        assert!(
            !saw_acct2_login.load(Ordering::SeqCst),
            "must not sync or connect IMAP for second account removed before tick reached it"
        );
        assert!(
            !core.with_state(|s| s.bg_accounts.contains_key("acct-2")),
            "removed second account must not be resurrected in bg_accounts"
        );
        assert!(
            !core.with_state(|s| s.sync_states.keys().any(|(a, _)| a == "acct-2")),
            "removed second account must not be resurrected in sync_states"
        );
        assert!(core.with_state(|s| s.bg_accounts.contains_key("acct-1")));

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r14_w1b_execute_sync_scope_skips_state_notifications_and_broadcast_when_removed_inflight() {
        let dir = fresh_temp_dir("morrow-r14-w1b-exec-scope-del");
        let mut effects = BgTestEffects::with_notifications();
        effects.write_secret("acct-del", "pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        let imap_date = jiff::Timestamp::now()
            .strftime("%d-%b-%Y %H:%M:%S +0000")
            .to_string();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-del', 'del@ex.test', 'del@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity, uid_cursor, initial_sync_done)
                 VALUES ('acct-del', 'INBOX', 'Inbox', 'inbox', 77, 10, 1);",
            )
            .unwrap();
            insert_msg(&db, "m-old", "acct-del", "INBOX", 10, now_ms - 60_000, (1, 1, 0));
        }

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let gate_pair = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gp = Arc::clone(&gate_pair);

        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                s.set_nonblocking(false).unwrap();
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let cmd = line.trim_end_matches(['\r', '\n']);
                    let mut parts = cmd.splitn(2, ' ');
                    let tag = parts.next().unwrap_or("");
                    let upper = parts.next().unwrap_or("").to_ascii_uppercase();
                    if upper.starts_with("LOGIN ") {
                        let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if upper.starts_with("SELECT ") {
                        let _ = s.write_all(
                            format!(
                                "* 2 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                            )
                            .as_bytes(),
                        );
                    } else if upper.starts_with("UID SEARCH ") {
                        let _ = s.write_all(format!("* SEARCH 11\r\n{tag} OK SEARCH\r\n").as_bytes());
                    } else if upper.starts_with("UID FETCH ") {
                        {
                            let (lk, cv) = &*gp;
                            let mut g = lk.lock().unwrap();
                            g.0 = true;
                            cv.notify_all();
                            while !g.1 {
                                g = cv.wait(g).unwrap();
                            }
                        }
                        let hdr = b"From: Alice <alice@ex.test>\r\nSubject: New Arrival\r\nMessage-ID: <m11@ex.test>\r\n\r\n";
                        let txt = b"Hello world";
                        let item = format!(
                            "* 2 FETCH (UID 11 FLAGS () INTERNALDATE \"{imap_date}\" RFC822.SIZE 128 BODY[HEADER] {{{}}}\r\n{} BODY[TEXT]<0> {{{}}}\r\n{})\r\n{tag} OK FETCH\r\n",
                            hdr.len(),
                            std::str::from_utf8(hdr).unwrap(),
                            txt.len(),
                            std::str::from_utf8(txt).unwrap(),
                        );
                        let _ = s.write_all(item.as_bytes());
                    } else if upper.starts_with("LIST ") {
                        let _ = s.write_all(
                            format!("* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n{tag} OK LIST\r\n")
                                .as_bytes(),
                        );
                    } else if upper == "LOGOUT" {
                        let _ = s.write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes());
                        let _ = s.flush();
                        break;
                    }
                    let _ = s.flush();
                    line.clear();
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        core.with_state(|s| {
            s.notification_gate_since_ms = 0;
        });
        for ch in ["mail:syncStatus", "mail:emailsUpdated"] {
            let _ = core.reply(
                Window::Main,
                &json!({ "operation": "subscribe", "channel": ch }),
            );
        }

        let sync_core = core.clone_without_scheduler();
        let sync_handle = std::thread::spawn(move || {
            let payload = json!({
                "accountId": "acct-del",
                "folderId": "INBOX",
                "limit": 100,
                "offset": 0,
                "background": true,
            });
            execute_sync_scope(&sync_core, "acct-del", "INBOX", &payload, true)
        });
        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        let rm = core.reply(
            Window::Main,
            &json!({ "channel": "mail:removeAccount", "payload": { "accountId": "acct-del" } }),
        );
        assert_eq!(rm["value"]["success"], true, "{rm}");
        let _ = core.drain_all_events();

        {
            let (lk, cv) = &*gate_pair;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        let sync_reply = sync_handle.join().unwrap();
        assert_eq!(sync_reply["value"]["success"], false, "{sync_reply}");

        assert!(
            !core.with_state(|s| s.sync_states.keys().any(|(a, _)| a == "acct-del")),
            "removed account must not remain in sync_states after in-flight execute_sync_scope"
        );
        assert!(
            !core.with_state(|s| s.bg_accounts.contains_key("acct-del")),
            "removed account must not remain in bg_accounts after in-flight execute_sync_scope"
        );
        assert!(
            core.with_effects(|e| e.shown_notifications.is_empty()),
            "removed account must not trigger desktop arrival notifications"
        );

        let events: Vec<Value> = core
            .drain_all_events()
            .into_iter()
            .flat_map(|(_, evs)| evs)
            .collect();
        assert!(
            !events.iter().any(|ev| {
                ev["channel"] == "mail:emailsUpdated" && ev["payload"]["accountId"] == "acct-del"
            }),
            "removed account must not broadcast mail:emailsUpdated: {events:?}"
        );
        assert!(
            !events.iter().any(|ev| {
                ev["channel"] == "mail:syncStatus" && ev["payload"]["accountId"] == "acct-del"
            }),
            "removed account must not broadcast mail:syncStatus after removal: {events:?}"
        );

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r15_local_folders_save_list_and_cancellable_remote_prefetch_and_local_zip() {
        let dir = fresh_temp_dir("morrow-r15-local-sl");
        let mut effects = BgTestEffects::new();
        effects
            .write_secret("imap-cancel", &json!({ "password": "pw" }).to_string())
            .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();

        // Seed local-folders.sqlite only (no mail.sqlite records needed for __morrow_local__).
        {
            let ldb = Connection::open(dir.join(super::super::LOCAL_FOLDERS_DB)).unwrap();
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
            let info_str = json!({
                "subject": "Local Save List Msg",
                "from": "Local Sender <local@example.invalid>",
                "date": "2026-12-16T08:00:00Z",
                "attachments": [
                    { "id": "loc-a1", "filename": "local-report.txt", "mimeType": "text/plain", "size": 11 },
                    { "id": "loc-a2", "filename": "local-notes.txt", "mimeType": "text/plain", "size": 10 }
                ],
                "hasAttachments": true,
                "hasBody": true,
                "bodyComplete": true
            })
            .to_string();
            let body_str = json!({ "textBody": "Local body", "htmlBody": "<p>Local</p>" }).to_string();
            let raw = b"From: local@example.invalid\r\n\r\nRaw\r\n";
            ldb.execute(
                "INSERT INTO messages (id, folder_id, info, info_sha, body, body_sha, raw, raw_sha, raw_size, unread, starred, sort_ts, created_at)
                 VALUES ('local-message:sl-1', 'local-folder:archive', ?1, 'info-sha-1', ?2, 'body-sha-1', ?3, 'raw-sha-1', ?4, 0, 0, 1000, 1000)",
                rusqlite::params![&info_str, &body_str, raw.as_slice(), raw.len() as i64],
            )
            .unwrap();
            ldb.execute(
                "INSERT INTO attachments VALUES ('local-message:sl-1', 'loc-a1', ?1, 'sha1'), ('local-message:sl-1', 'loc-a2', ?2, 'sha2')",
                rusqlite::params![b"hello local".as_slice(), b"more bytes".as_slice()],
            )
            .unwrap();
        }

        // 1. Local Folders mail:attachmentSaveList (add -> prepare -> save) works in Main & Reader!
        let add_local = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:attachmentSaveList",
                "payload": {
                    "action": "add",
                    "accountId": "__morrow_local__",
                    "emailId": "local-message:sl-1",
                    "attachmentId": "loc-a1",
                    "folderId": "local-folder:archive",
                    "filename": "local-report.txt",
                }
            }),
        );
        assert_eq!(add_local["value"]["success"], true, "local add failed: {add_local}");
        assert_eq!(add_local["value"]["data"]["items"].as_array().unwrap().len(), 1);

        let dest = dir.join("local-sl-dest");
        std::fs::create_dir_all(&dest).unwrap();
        let prep_local = core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "mail:attachmentSaveList",
                "payload": { "action": "prepare", "directory": &dest }
            }),
            true,
        );
        assert_eq!(prep_local["value"]["success"], true, "{prep_local}");
        let review_id = prep_local["value"]["data"]["reviewId"].as_str().unwrap().to_owned();
        let saved_local = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:attachmentSaveList",
                "payload": { "action": "save", "reviewId": review_id, "requestId": "req-loc-sl-save" }
            }),
        );
        assert_eq!(saved_local["value"]["success"], true, "{saved_local}");
        assert_eq!(saved_local["value"]["data"]["files"][0]["status"], "saved");
        assert_eq!(
            std::fs::read(dest.join("local-report.txt")).unwrap(),
            b"hello local"
        );

        // Window::Reader scoped Local Folders save-list add (and mismatch rejection).
        core.with_state(|s| {
            s.reader_seed = Some(json!({
                "accountId": "__morrow_local__",
                "messageId": "local-message:sl-1",
            }));
        });
        let reader_add = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:attachmentSaveList",
                "payload": {
                    "action": "add",
                    "accountId": "__morrow_local__",
                    "emailId": "local-message:sl-1",
                    "attachmentId": "loc-a2",
                    "folderId": "local-folder:archive",
                    "filename": "local-notes.txt",
                }
            }),
        );
        assert_eq!(reader_add["value"]["success"], true, "reader local add failed: {reader_add}");
        let reader_mismatch = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:attachmentSaveList",
                "payload": {
                    "action": "add",
                    "accountId": "__morrow_local__",
                    "emailId": "local-message:other",
                    "attachmentId": "loc-a2",
                }
            }),
        );
        assert_eq!(reader_mismatch["value"]["success"], false, "mismatched reader message must fail: {reader_mismatch}");
        let _ = core.reply(
            Window::Reader,
            &json!({ "channel": "mail:attachmentSaveList", "payload": { "action": "clear" } }),
        );

        // 2. Local Folders mail:downloadAttachmentsZip emits progress with count/index/total and supports cancel!
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:attachmentProgress" }),
        );
        let zip_out = dest.join("local-bundle.zip");
        let zip_ok = core.reply_for_key_with_shell_save_auth(
            WindowKey::Main,
            &json!({
                "channel": "mail:downloadAttachmentsZip",
                "payload": {
                    "requestId": "req-loc-zip-ok",
                    "accountId": "__morrow_local__",
                    "emailId": "local-message:sl-1",
                    "attachmentIds": ["loc-a1", "loc-a2"],
                    "targetPath": &zip_out,
                }
            }),
            true,
        );
        assert_eq!(zip_ok["value"]["success"], true, "{zip_ok}");
        let zip_events: Vec<&Value> = zip_ok["events"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["channel"] == "mail:attachmentProgress")
            .map(|e| &e["payload"])
            .collect();
        assert!(
            zip_events
                .iter()
                .any(|p| p["phase"] == "packing" && p["count"] == 2 && p["total"] == 2 && p["index"].is_u64()),
            "local zip must emit packing progress with count/total/index: {zip_events:?}"
        );
        let fetched_local = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:fetchAttachmentBytes",
                "payload": {
                    "requestId": "req-loc-fetch",
                    "accountId": "__morrow_local__",
                    "emailId": "local-message:sl-1",
                    "attachmentId": "loc-a1",
                }
            }),
        );
        assert_eq!(fetched_local["value"]["success"], true, "{fetched_local}");

        // 3. fast IPC channel check: mail:cancelAttachmentRequest bypasses slow SpokePool!
        assert!(
            !super::super::async_ipc::is_slow_spoke_channel(
                Window::Main,
                &json!({ "channel": "mail:cancelAttachmentRequest" })
            ),
            "cancelAttachmentRequest must bypass slow SpokePool"
        );

        // 4. Remote prefetch cancellation: slow IMAP server pauses until mail:cancelAttachmentRequest arrives!
        {
            let mdb = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            mdb.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('imap-cancel', 'u@ex.test', 'u@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('imap-cancel', 'INBOX', 'Inbox', 'inbox', 1);",
            ).unwrap();
            let atts = json!([
                { "id": "2", "partId": "2", "filename": "slow.bin", "mimeType": "application/octet-stream", "size": 100 }
            ]).to_string();
            mdb.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-slow', 'imap-cancel', 'INBOX', 10, 1, 't-slow', 'Slow Att', 'Snip', 'a@ex', '[]', '2026-12-16T08:00:00Z', 1000, 1, 1, 'Body', '<p>Body</p>', ?1, 1)",
                [&atts],
            ).unwrap();
        }

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_srv = Arc::clone(&gate);
        let stop_imap = Arc::new(AtomicBool::new(false));
        let stop_imap_srv = Arc::clone(&stop_imap);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        let srv_thread = std::thread::spawn(move || {
            while !stop_imap_srv.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let _ = stream.write_all(b"* OK Ready\r\n");
                let mut reader = StdBufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_owned();
                    line.clear();
                    let tag = trimmed.split_whitespace().next().unwrap_or("");
                    if trimmed.contains("LOGIN ") || trimmed.contains("AUTHENTICATE ") {
                        let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if trimmed.contains("SELECT ") {
                        let _ = stream.write_all(b"* 1 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n");
                        let _ = stream.write_all(format!("{tag} OK SELECT\r\n").as_bytes());
                    } else if trimmed.contains("UID FETCH ") {
                        {
                            let (lk, cv) = &*gate_srv;
                            let mut g = lk.lock().unwrap();
                            g.0 = true;
                            cv.notify_all();
                            while !g.1 {
                                let (ng, res) = cv.wait_timeout(g, Duration::from_millis(50)).unwrap();
                                g = ng;
                                if res.timed_out() && stop_imap_srv.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                        }
                        break;
                    } else if trimmed.contains("LOGOUT") {
                        let _ = stream.write_all(format!("{tag} OK BYE\r\n").as_bytes());
                        break;
                    } else {
                        let _ = stream.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                }
            }
        });

        let _lp = LoopbackGuard::set(&json!({ "imapPort": imap_port }));
        morrow_mail_engine::transport::set_online(true);

        let dl_core = core.clone_without_scheduler();
        let dl_target = dest.join("slow.bin");
        let dl_target_clone = dl_target.clone();
        let dl_handle = std::thread::spawn(move || {
            dl_core.reply_for_key_with_shell_save_auth(
                WindowKey::Main,
                &json!({
                    "channel": "mail:downloadAttachment",
                    "payload": {
                        "requestId": "req-prefetch-cancel",
                        "accountId": "imap-cancel",
                        "emailId": "m-slow",
                        "attachmentId": "2",
                        "targetPath": &dl_target_clone,
                    }
                }),
                true,
            )
        });

        {
            let (lk, cv) = &*gate;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        let cancel_res = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:cancelAttachmentRequest",
                "payload": { "requestId": "req-prefetch-cancel" }
            }),
        );
        assert_eq!(
            cancel_res["value"]["data"], true,
            "cancel during remote prefetch must find active requestId and return true: {cancel_res}"
        );

        let dl_reply = dl_handle.join().unwrap();
        assert_eq!(dl_reply["value"]["success"], false, "{dl_reply}");
        assert_eq!(dl_reply["value"]["error"]["code"], "cancelled", "{dl_reply}");
        assert!(!dl_target.exists());

        // Release server thread cleanly
        {
            let (lk, cv) = &*gate;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        stop_imap.store(true, Ordering::SeqCst);
        srv_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r15_cancelled_attachment_save_skips_remote_prefetch() {
        struct GoogleOauthEnvReset(Option<String>);
        impl Drop for GoogleOauthEnvReset {
            fn drop(&mut self) {
                match self.0.as_ref() {
                    Some(v) => std::env::set_var("MORROW_GOOGLE_OAUTH_JSON", v),
                    None => std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON"),
                }
            }
        }

        let dir = fresh_temp_dir("morrow-r15-cancelled-prefetch");
        let mut effects = BgTestEffects::new();
        effects
            .write_secret("imap-cancelled", &json!({ "password": "pw" }).to_string())
            .unwrap();
        effects
            .write_secret(
                "g-cancelled",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-test.apps.googleusercontent.com",
                    "accessToken": "tok-r15-cancel",
                    "refreshToken": "ref-r15-cancel",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        core.with_state(|state| {
            for acct in ["imap-cancelled", "g-cancelled"] {
                state
                    .bg_accounts
                    .entry(acct.to_owned())
                    .or_default()
                    .paused_until_ms = u64::MAX / 2;
            }
        });

        {
            let mdb = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            mdb.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('imap-cancelled', 'u@ex.test', 'u@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('imap-cancelled', 'INBOX', 'Inbox', 'inbox', 1);
                 INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at, gmail_generation, display_name, send_as_json)
                 VALUES ('g-cancelled', 'g@gmail.com', 'g@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'oauth2', 'gmail_api', 1000, 1, 'G', '{\"email\":\"g@gmail.com\"}');
                 INSERT INTO folders (account_id, path, name, well_known, provider_id)
                 VALUES ('g-cancelled', 'INBOX', 'Inbox', 'inbox', 'INBOX');",
            )
            .unwrap();
            let imap_atts = json!([
                { "id": "2", "partId": "2", "filename": "slow.bin", "mimeType": "application/octet-stream", "size": 5 }
            ])
            .to_string();
            mdb.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-imap', 'imap-cancelled', 'INBOX', 10, 1, 't-imap', 'IMAP Att', 'Snip', 'a@ex', '[]', '2026-12-16T08:00:00Z', 1000, 1, 1, 'Body', '<p>Body</p>', ?1, 1)",
                [&imap_atts],
            )
            .unwrap();
            let gmail_atts = json!([
                { "id": "p-att", "attachmentId": "p-att", "providerAttachmentId": "G-ATT", "filename": "g.pdf", "mimeType": "application/pdf", "size": 5 }
            ])
            .to_string();
            mdb.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, gmail_id, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-gmail', 'g-cancelled', 'INBOX', 1, 1, 't-gmail', 'Gmail Att', 'Snip', 'sender@example.com', '[]', '2026-12-16T08:00:00Z', 1000, 'gm-att', 1, 1, 'Body', '<p>Body</p>', ?1, 1)",
                [&gmail_atts],
            )
            .unwrap();
        }

        let imap_hits = Arc::new(AtomicUsize::new(0));
        let imap_hits_srv = Arc::clone(&imap_hits);
        let stop_imap = Arc::new(AtomicBool::new(false));
        let stop_imap_srv = Arc::clone(&stop_imap);
        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let imap_thread = std::thread::spawn(move || {
            while !stop_imap_srv.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                imap_hits_srv.fetch_add(1, Ordering::SeqCst);
                stream.set_nonblocking(false).unwrap();
                let _ = stream.write_all(b"* OK Ready\r\n");
                let mut reader = StdBufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_owned();
                    line.clear();
                    let tag = trimmed.split_whitespace().next().unwrap_or("");
                    if trimmed.contains("SELECT ") {
                        let _ = stream.write_all(b"* 1 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n");
                        let _ = stream.write_all(format!("{tag} OK SELECT\r\n").as_bytes());
                    } else if trimmed.contains("UID FETCH ") {
                        let _ = stream.write_all(b"* 1 FETCH (UID 10 BODY[2] {5}\r\nhello)\r\n");
                        let _ = stream.write_all(format!("{tag} OK FETCH\r\n").as_bytes());
                    } else if trimmed.contains("LOGOUT") {
                        let _ = stream.write_all(format!("{tag} OK BYE\r\n").as_bytes());
                        break;
                    } else {
                        let _ = stream.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                }
            }
        });

        let gm_hits = Arc::new(AtomicUsize::new(0));
        let gm_hits_srv = Arc::clone(&gm_hits);
        let stop_gm = Arc::new(AtomicBool::new(false));
        let stop_gm_srv = Arc::clone(&stop_gm);
        let gm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        gm_listener.set_nonblocking(true).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        let gm_thread = std::thread::spawn(move || {
            while !stop_gm_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                gm_hits_srv.fetch_add(1, Ordering::SeqCst);
                s.set_nonblocking(false).unwrap();
                let mut tmp = [0u8; 4096];
                let _ = std::io::Read::read(&mut s, &mut tmp);
                let body = json!({ "data": "aGVsbG8", "size": 5 }).to_string();
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let _lp = LoopbackGuard::set(&json!({
            "imapPort": imap_port,
            "gmailPort": gm_port,
            "nowMs": 60_000
        }));
        let _oauth_env = GoogleOauthEnvReset(std::env::var("MORROW_GOOGLE_OAUTH_JSON").ok());
        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-test.apps.googleusercontent.com", "client_secret": "csec-test" } }).to_string(),
        );

        let cases = [
            (
                "mail:downloadAttachment",
                json!({
                    "accountId": "imap-cancelled",
                    "emailId": "m-imap",
                    "attachmentId": "2",
                    "cancelled": true,
                }),
            ),
            (
                "mail:downloadAttachmentsZip",
                json!({
                    "accountId": "imap-cancelled",
                    "emailId": "m-imap",
                    "attachmentIds": ["2"],
                    "canceled": true,
                }),
            ),
            (
                "mail:downloadAttachment",
                json!({
                    "accountId": "g-cancelled",
                    "emailId": "m-gmail",
                    "attachmentId": "p-att",
                    "cancelled": true,
                }),
            ),
            (
                "mail:downloadAttachmentsZip",
                json!({
                    "accountId": "g-cancelled",
                    "emailId": "m-gmail",
                    "attachmentIds": ["p-att"],
                    "canceled": true,
                }),
            ),
        ];

        for (channel, payload) in cases {
            let reply = core.reply(
                Window::Main,
                &json!({ "channel": channel, "payload": payload }),
            );
            assert_eq!(reply["value"]["success"], false, "{channel}: {reply}");
            assert_eq!(
                reply["value"]["error"]["code"], "cancelled",
                "{channel}: {reply}"
            );
        }
        assert_eq!(
            imap_hits.load(Ordering::SeqCst),
            0,
            "cancelled attachment save must not trigger IMAP prefetch"
        );
        assert_eq!(
            gm_hits.load(Ordering::SeqCst),
            0,
            "cancelled attachment save must not trigger Gmail prefetch"
        );

        stop_imap.store(true, Ordering::SeqCst);
        stop_gm.store(true, Ordering::SeqCst);
        imap_thread.join().unwrap();
        gm_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_reconnect_clears_stale_error_and_paused_sync_states() {
        let dir = fresh_temp_dir("morrow-w8-reconnect-sync-states");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-reconn", "old-pw").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let imap_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        imap_listener.set_nonblocking(true).unwrap();
        let imap_port = imap_listener.local_addr().unwrap().port();
        let smtp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        smtp_listener.set_nonblocking(true).unwrap();
        let smtp_port = smtp_listener.local_addr().unwrap().port();

        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(&format!(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_error, auth_kind, mail_transport)
                 VALUES ('acct-reconn', 'reconn@ex.test', 'reconn@ex.test', 'custom', '127.0.0.1', {imap_port}, 0, '127.0.0.1', {smtp_port}, 0, '/', 'Authentication failed.', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-reconn', 'INBOX', 'Inbox', 'inbox', 1);"
            ))
            .unwrap();
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_imap = Arc::clone(&stop);
        let imap_srv = std::thread::spawn(move || {
            while !stop_imap.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = imap_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = s.write_all(b"* OK Ready\r\n");
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let trimmed = line.trim().to_owned();
                    line.clear();
                    let tag = trimmed.split_whitespace().next().unwrap_or("");
                    let upper = trimmed.to_ascii_uppercase();
                    if upper.contains("CAPABILITY") {
                        let _ = s.write_all(b"* CAPABILITY IMAP4rev1\r\n");
                        let _ = s.write_all(format!("{tag} OK CAPABILITY\r\n").as_bytes());
                    } else if upper.contains("LIST ") {
                        let _ = s.write_all(b"* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n");
                        let _ = s.write_all(format!("{tag} OK LIST\r\n").as_bytes());
                    } else if upper.contains("LOGOUT") {
                        let _ = s.write_all(format!("{tag} OK BYE\r\n").as_bytes());
                        break;
                    } else {
                        let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                }
            }
        });

        let stop_smtp = Arc::clone(&stop);
        let smtp_srv = std::thread::spawn(move || {
            while !stop_smtp.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = smtp_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = s.write_all(b"220 mock-smtp\r\n");
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let upper = line.trim().to_ascii_uppercase();
                    line.clear();
                    if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        let _ = s.write_all(b"250-mock\r\n250 AUTH PLAIN LOGIN\r\n");
                    } else if upper.starts_with("AUTH PLAIN") {
                        let _ = s.write_all(b"235 Authentication successful\r\n");
                    } else if upper == "QUIT" {
                        let _ = s.write_all(b"221 bye\r\n");
                        break;
                    } else {
                        let _ = s.write_all(b"250 OK\r\n");
                    }
                }
            }
        });

        let _guard = LoopbackGuard::set(&json!({ "imapPort": imap_port, "smtpPort": smtp_port }));
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        core.with_state(|state| {
            state.sync_states.insert(
                ("acct-reconn".to_owned(), "INBOX".to_owned()),
                json!({
                    "accountId": "acct-reconn",
                    "accountLabel": "reconn@ex.test",
                    "folderId": "INBOX",
                    "folderLabel": "Inbox",
                    "state": "error",
                    "lastError": "Authentication failed.",
                    "updatedAt": 6000,
                }),
            );
            state.sync_states.insert(
                ("acct-reconn".to_owned(), "Sent".to_owned()),
                json!({
                    "accountId": "acct-reconn",
                    "accountLabel": "reconn@ex.test",
                    "folderId": "Sent",
                    "folderLabel": "Sent",
                    "state": "paused",
                    "lastError": "Rate limited.",
                    "updatedAt": 6001,
                }),
            );
            state.sync_states.insert(
                ("acct-reconn".to_owned(), "Archive".to_owned()),
                json!({
                    "accountId": "acct-reconn",
                    "accountLabel": "reconn@ex.test",
                    "folderId": "Archive",
                    "folderLabel": "Archive",
                    "state": "done",
                    "lastSuccessAt": 5500,
                    "updatedAt": 5500,
                }),
            );
            state.sync_states.insert(
                ("acct-other".to_owned(), "INBOX".to_owned()),
                json!({
                    "accountId": "acct-other",
                    "accountLabel": "other@ex.test",
                    "folderId": "INBOX",
                    "folderLabel": "Inbox",
                    "state": "error",
                    "lastError": "Other failure.",
                    "updatedAt": 6002,
                }),
            );
            state.last_sync_key = Some(("acct-reconn".to_owned(), "INBOX".to_owned()));
        });

        let reconnect = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:connectImapSmtp",
                "payload": {
                    "expectedAccountId": "acct-reconn",
                    "email": "reconn@ex.test",
                    "username": "reconn@ex.test",
                    "password": "good-pw",
                    "profile": "custom",
                    "custom": {
                        "imap": { "host": "127.0.0.1", "port": imap_port, "tls": false },
                        "smtp": { "host": "127.0.0.1", "port": smtp_port, "tls": false }
                    }
                }
            }),
        );
        assert_eq!(reconnect["value"]["success"], true, "{reconnect}");

        core.with_state(|state| {
            assert!(
                !state
                    .sync_states
                    .contains_key(&("acct-reconn".to_owned(), "INBOX".to_owned())),
                "reconnect must clear stale error sync_states entry"
            );
            assert!(
                !state
                    .sync_states
                    .contains_key(&("acct-reconn".to_owned(), "Sent".to_owned())),
                "reconnect must clear stale paused sync_states entry"
            );
            assert!(
                state
                    .sync_states
                    .contains_key(&("acct-reconn".to_owned(), "Archive".to_owned())),
                "reconnect must preserve healthy done sync_states entry"
            );
            assert!(
                state
                    .sync_states
                    .contains_key(&("acct-other".to_owned(), "INBOX".to_owned())),
                "reconnect must not clear another account's sync_states"
            );
            assert_eq!(
                state.last_sync_key, None,
                "reconnect must clear last_sync_key when its error entry was removed"
            );
        });

        let cache_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-reconn", "folderId": "INBOX" }
            }),
        );
        assert_eq!(
            cache_reply["value"]["data"]["sync"]["state"], "done",
            "listFromCache must not replay stale error after reconnect: {cache_reply}"
        );

        drop(_guard);
        stop.store(true, Ordering::SeqCst);
        imap_srv.join().unwrap();
        smtp_srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_set_account_label_syncs_cached_sync_states_label() {
        let dir = fresh_temp_dir("morrow-w8-set-account-label");
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, label, auth_kind, mail_transport)
                 VALUES ('acct-lbl', 'lbl@ex.test', 'lbl@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'Old Label', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-lbl', 'INBOX', 'Inbox', 'inbox', 1);",
            )
            .unwrap();
        }

        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        core.with_state(|state| {
            state.sync_states.insert(
                ("acct-lbl".to_owned(), "INBOX".to_owned()),
                json!({
                    "accountId": "acct-lbl",
                    "accountLabel": "Old Label",
                    "folderId": "INBOX",
                    "folderLabel": "Inbox",
                    "state": "done",
                    "lastSuccessAt": 5000,
                    "updatedAt": 5000,
                }),
            );
            state.last_sync_key = Some(("acct-lbl".to_owned(), "INBOX".to_owned()));
        });

        let rename = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:setAccountLabel",
                "payload": { "accountId": "acct-lbl", "label": "Work Mail" }
            }),
        );
        assert_eq!(rename["value"]["success"], true, "{rename}");

        let (acct_lbl, _, _) = sync_scope_labels_and_prev(&core, "acct-lbl", "INBOX");
        assert_eq!(
            acct_lbl, "Work Mail",
            "sync_scope_labels_and_prev must reflect renamed accountLabel"
        );
        let status = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:getSyncStatus",
                "payload": { "accountId": "acct-lbl", "folderId": "INBOX" }
            }),
        );
        assert_eq!(
            status["value"]["data"]["accountLabel"], "Work Mail",
            "getSyncStatus must reflect renamed accountLabel: {status}"
        );

        // Clearing custom label falls back to email.
        let clear = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:setAccountLabel",
                "payload": { "accountId": "acct-lbl", "label": "" }
            }),
        );
        assert_eq!(clear["value"]["success"], true, "{clear}");
        let (fallback_lbl, _, _) = sync_scope_labels_and_prev(&core, "acct-lbl", "INBOX");
        assert_eq!(
            fallback_lbl, "lbl@ex.test",
            "clearing custom label must fall back to email in sync_states"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_auth_sync_error_codes_and_empty_folder_broadcast() {
        for code in ["needs_auth", "auth", "scope_missing", "google_client_changed"] {
            assert!(is_auth_sync_error(code), "expected auth error for {code}");
        }
        for code in ["sync", "offline", "rate_limited", "rate-limit", ""] {
            assert!(
                !is_auth_sync_error(code),
                "expected non-auth error for {code}"
            );
        }

        struct GoogleOauthEnvReset(Option<String>);
        impl Drop for GoogleOauthEnvReset {
            fn drop(&mut self) {
                match self.0.as_ref() {
                    Some(v) => std::env::set_var("MORROW_GOOGLE_OAUTH_JSON", v),
                    None => std::env::remove_var("MORROW_GOOGLE_OAUTH_JSON"),
                }
            }
        }

        let dir = fresh_temp_dir("morrow-w8-auth-sync-broadcast");
        let mut effects = BgTestEffects::new();
        effects
            .write_secret(
                "g-auth-err",
                &json!({
                    "provider": "google",
                    "purpose": "imap",
                    "googleClientId": "cid-w8.apps.googleusercontent.com",
                    "accessToken": "tok-w8",
                    "refreshToken": "ref-w8",
                    "grantedScopes": "openid email https://www.googleapis.com/auth/gmail.modify",
                    "expiresAtMs": 9_999_999_999i64
                })
                .to_string(),
            )
            .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport, created_at, gmail_generation, display_name, send_as_json)
                 VALUES ('g-auth-err', 'g@gmail.com', 'g@gmail.com', 'gmail', 'imap.gmail.com', 993, 1, 'smtp.gmail.com', 465, 1, '/', 'oauth2', 'gmail_api', 1000, 1, 'G', '{\"email\":\"g@gmail.com\"}');
                 INSERT INTO folders (account_id, path, name, well_known, provider_id)
                 VALUES ('g-auth-err', 'INBOX', 'Inbox', 'inbox', 'INBOX'),
                        ('g-auth-err', 'Archive', 'Archive', 'archive', 'ARCHIVE');
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, has_body, body_complete, text_body, html_body)
                 VALUES ('m-cached', 'g-auth-err', 'INBOX', 1, 1, 't-1', 'Cached', 'Snip', 'a@ex', '[]', '2026-12-16T08:00:00Z', 1000, 1, 1, 'Hi', '<p>Hi</p>');",
            )
            .unwrap();
        }

        let status_code = Arc::new(AtomicUsize::new(403));
        let status_code_srv = Arc::clone(&status_code);
        let stop_gm = Arc::new(AtomicBool::new(false));
        let stop_gm_srv = Arc::clone(&stop_gm);
        let gm_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        gm_listener.set_nonblocking(true).unwrap();
        let gm_port = gm_listener.local_addr().unwrap().port();
        let gm_thread = std::thread::spawn(move || {
            while !stop_gm_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = gm_listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let mut tmp = [0u8; 4096];
                let _ = std::io::Read::read(&mut s, &mut tmp);
                let code = status_code_srv.load(Ordering::SeqCst);
                let (status_line, body) = if code == 403 {
                    (
                        "HTTP/1.1 403 Forbidden",
                        r#"{"error":{"code":403,"message":"Insufficient Permission"}}"#,
                    )
                } else {
                    (
                        "HTTP/1.1 401 Unauthorized",
                        r#"{"error":{"code":401,"message":"Invalid Credentials"}}"#,
                    )
                };
                let _ = s.write_all(
                    format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
        });

        let _lp = LoopbackGuard::set(&json!({ "gmailPort": gm_port, "nowMs": 60_000 }));
        let _oauth_env = GoogleOauthEnvReset(std::env::var("MORROW_GOOGLE_OAUTH_JSON").ok());
        std::env::set_var(
            "MORROW_GOOGLE_OAUTH_JSON",
            json!({ "installed": { "client_id": "cid-w8.apps.googleusercontent.com", "client_secret": "csec-w8" } }).to_string(),
        );

        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:accountsUpdated" }),
        );

        // 1. Cached folder hitting 403 -> scope_missing: must set bg.needs_auth = true and retrying = false.
        let cached_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromNetwork",
                "payload": { "accountId": "g-auth-err", "folderId": "INBOX" }
            }),
        );
        assert_eq!(cached_reply["value"]["success"], true, "{cached_reply}");
        assert_eq!(cached_reply["value"]["data"]["sync"]["state"], "error");
        assert_eq!(
            cached_reply["value"]["data"]["sync"]["retrying"], false,
            "scope_missing must not set retrying=true: {cached_reply}"
        );
        core.with_state(|state| {
            let bg = &state.bg_accounts["g-auth-err"];
            assert!(bg.needs_auth, "scope_missing must set bg.needs_auth = true");
            assert_eq!(
                bg.consecutive_failures, 0,
                "scope_missing must not increment transient failure backoff"
            );
        });
        let _ = core.drain_all_events();

        // 2. Empty folder (0 cached messages) hitting 401 -> needs_auth (else branch):
        // must set bg.needs_auth = true AND broadcast mail:accountsUpdated with needsReauth = true.
        core.with_state(|state| {
            let bg = state.bg_accounts.entry("g-auth-err".to_owned()).or_default();
            bg.needs_auth = false;
            bg.consecutive_failures = 0;
        });
        status_code.store(401, Ordering::SeqCst);
        let empty_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromNetwork",
                "payload": { "accountId": "g-auth-err", "folderId": "Archive" }
            }),
        );
        assert_eq!(empty_reply["value"]["success"], false, "{empty_reply}");
        assert_eq!(empty_reply["value"]["error"]["code"], "needs_auth");
        core.with_state(|state| {
            assert!(
                state.bg_accounts["g-auth-err"].needs_auth,
                "empty-folder needs_auth must set bg.needs_auth = true"
            );
        });
        let mut emitted: Vec<Value> = empty_reply["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        emitted.extend(core.drain_all_events().into_iter().flat_map(|(_, evs)| evs));
        let saw_reauth_broadcast = emitted.iter().any(|ev| {
            ev["channel"] == "mail:accountsUpdated"
                && ev["payload"]["accounts"]
                    .as_array()
                    .is_some_and(|accts| {
                        accts
                            .iter()
                            .any(|a| a["id"] == "g-auth-err" && a["needsReauth"] == true)
                    })
        });
        assert!(
            saw_reauth_broadcast,
            "empty-folder auth failure must broadcast mail:accountsUpdated with needsReauth=true; events={emitted:?}"
        );

        drop(_oauth_env);
        drop(_lp);
        stop_gm.store(true, Ordering::SeqCst);
        gm_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn setup_password_imap_idle_db(dir: &std::path::Path, account_id: &str) {
        let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
        db.execute(
            "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, created_at, display_name, auth_kind, mail_transport)
             VALUES (?1, 'pw@example.com', 'pw@example.com', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 1000, 'PW User', 'password', 'imap')",
            rusqlite::params![account_id],
        )
        .unwrap();
    }

    fn read_account_auth_error(dir: &std::path::Path, account_id: &str) -> Option<String> {
        let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
        db.query_row(
            "SELECT auth_error FROM accounts WHERE id = ?1",
            rusqlite::params![account_id],
            |row| row.get(0),
        )
        .ok()
        .flatten()
    }

    fn has_reauth_broadcast(events: &[Value], account_id: &str) -> bool {
        events.iter().any(|ev| {
            ev["channel"] == "mail:accountsUpdated"
                && ev["payload"]["accounts"].as_array().is_some_and(|accts| {
                    accts
                        .iter()
                        .any(|a| a["id"] == account_id && a["needsReauth"] == true)
                })
        })
    }

    #[test]
    fn w8_imap_idle_password_auth_failed_persists_auth_error_and_broadcasts_accounts_updated() {
        let dir = fresh_temp_dir("morrow-w8-idle-pw-auth");
        let mut effects = BgTestEffects::new();
        effects
            .write_secret("acct-pw-idle", "wrong-password")
            .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        setup_password_imap_idle_db(&dir, "acct-pw-idle");

        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:accountsUpdated" }),
        );
        let _ = core.drain_all_events();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let t = line.trim();
                    let tag = t.split_whitespace().next().unwrap_or("A001");
                    if t.to_ascii_uppercase().contains(" LOGIN ") {
                        let _ = s.write_all(
                            format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                                .as_bytes(),
                        );
                        let _ = s.flush();
                        break;
                    }
                    line.clear();
                }
            }
        });

        morrow_mail_engine::transport::set_online(true);
        let _lp = LoopbackGuard::set(&json!({ "imapPort": port }));

        let cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
        core.app_runtime
            .block_on(run_account_idle_task_with_retry_delay_ms(
                core.clone_without_scheduler(),
                "acct-pw-idle".to_owned(),
                cancel,
                15,
            ));

        drop(_lp);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();

        core.with_state(|s| {
            let bg = s
                .bg_accounts
                .get("acct-pw-idle")
                .expect("bg state must exist");
            assert!(bg.needs_auth, "AuthFailed must set bg.needs_auth = true");
            assert!(!bg.healthy, "AuthFailed must clear bg.healthy");
        });
        let persisted = read_account_auth_error(&dir, "acct-pw-idle");
        assert!(
            persisted.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "AuthFailed must persist non-empty auth_error in SQLite, got: {persisted:?}"
        );
        let events: Vec<Value> = core
            .drain_all_events()
            .into_iter()
            .flat_map(|(_, evs)| evs)
            .collect();
        assert!(
            has_reauth_broadcast(&events, "acct-pw-idle"),
            "AuthFailed must broadcast mail:accountsUpdated with needsReauth=true; events={events:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_imap_idle_prepare_needs_auth_persists_and_broadcasts_accounts_updated() {
        let dir = fresh_temp_dir("morrow-w8-idle-prep-auth");
        // OAuth2 account with no stored secret -> prepare_imap_idle_target writes auth_error
        // and returns Err(("needs_auth", ...)).
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, created_at, display_name, auth_kind, mail_transport)
                 VALUES ('acct-missing-cred', 'oa@outlook.com', 'oa@outlook.com', 'outlook', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 1000, 'OA User', 'oauth2', 'imap')",
                [],
            )
            .unwrap();
        }

        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:accountsUpdated" }),
        );
        let _ = core.drain_all_events();

        morrow_mail_engine::transport::set_online(true);
        let _lp = LoopbackGuard::set(&json!({ "imapPort": 1993 }));

        let cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
        core.app_runtime
            .block_on(run_account_idle_task_with_retry_delay_ms(
                core.clone_without_scheduler(),
                "acct-missing-cred".to_owned(),
                cancel,
                15,
            ));

        drop(_lp);

        core.with_state(|s| {
            let bg = s
                .bg_accounts
                .get("acct-missing-cred")
                .expect("bg state must exist");
            assert!(
                bg.needs_auth,
                "prepare needs_auth must set bg.needs_auth = true"
            );
            assert!(!bg.healthy, "prepare needs_auth must clear bg.healthy");
        });
        let persisted = read_account_auth_error(&dir, "acct-missing-cred");
        assert!(
            persisted.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "prepare needs_auth must ensure non-empty auth_error in SQLite, got: {persisted:?}"
        );
        let events: Vec<Value> = core
            .drain_all_events()
            .into_iter()
            .flat_map(|(_, evs)| evs)
            .collect();
        assert!(
            has_reauth_broadcast(&events, "acct-missing-cred"),
            "prepare needs_auth must broadcast mail:accountsUpdated with needsReauth=true; events={events:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w8_imap_idle_auth_failed_respects_removed_account_guard() {
        let dir = fresh_temp_dir("morrow-w8-idle-removed");
        let mut effects = BgTestEffects::new();
        effects
            .write_secret("acct-removed-idle", "wrong-password")
            .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        setup_password_imap_idle_db(&dir, "acct-removed-idle");

        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();
        let _ = core.reply(
            Window::Main,
            &json!({ "operation": "subscribe", "channel": "mail:accountsUpdated" }),
        );
        let _ = core.drain_all_events();

        let (login_seen_tx, login_seen_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let srv = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::SeqCst) {
                let Ok((mut s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = StdBufReader::new(s.try_clone().unwrap());
                let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1 IDLE] ready\r\n");
                let _ = s.flush();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 {
                    let t = line.trim();
                    let tag = t.split_whitespace().next().unwrap_or("A001");
                    if t.to_ascii_uppercase().contains(" LOGIN ") {
                        let _ = login_seen_tx.send(());
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        let _ = s.write_all(
                            format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
                                .as_bytes(),
                        );
                        let _ = s.flush();
                        break;
                    }
                    line.clear();
                }
            }
        });

        morrow_mail_engine::transport::set_online(true);
        let _lp = LoopbackGuard::set(&json!({ "imapPort": port }));

        let remover_core = core.clone_without_scheduler();
        let remover = std::thread::spawn(move || {
            login_seen_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("IMAP server must see LOGIN");
            bump_bg_account_cancellation(&remover_core, "acct-removed-idle");
            let _ = release_tx.send(());
        });

        let cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
        core.app_runtime
            .block_on(run_account_idle_task_with_retry_delay_ms(
                core.clone_without_scheduler(),
                "acct-removed-idle".to_owned(),
                cancel,
                15,
            ));

        remover.join().unwrap();
        drop(_lp);
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();

        let persisted = read_account_auth_error(&dir, "acct-removed-idle");
        assert!(
            persisted.is_none(),
            "removed account must not have auth_error written back, got: {persisted:?}"
        );
        let has_bg = core.with_state(|s| s.bg_accounts.contains_key("acct-removed-idle"));
        assert!(
            !has_bg,
            "removed account must not re-create bg_accounts entry"
        );
        let events: Vec<Value> = core
            .drain_all_events()
            .into_iter()
            .flat_map(|(_, evs)| evs)
            .collect();
        assert!(
            !events.iter().any(|ev| ev["channel"] == "mail:accountsUpdated"),
            "removed account must not broadcast mail:accountsUpdated; events={events:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rt1_live_sqlite_keeps_fast_db_cache_warm_across_mark_read_and_closes_on_discard() {
        let dir = fresh_temp_dir("morrow-rt1-warm-cache");
        let effects = BgTestEffects::new();
        let mail_db_opens = Arc::clone(&effects.mail_db_opens);
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let conn = rusqlite::Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            conn.execute(
                "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-warm', 'warm@example.invalid', 'Warm', 'custom')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-warm', 'INBOX', 'Inbox', 'inbox')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-warm', 'Trash', 'Trash', 'deleteditems')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (
                   id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                   date_iso, list_sort_ts, unread, starred, has_body, body_complete, snippet, text_body,
                   to_json, cc_json, bcc_json, attachments_json
                 ) VALUES (
                   'm-warm-1', 'acct-warm', 'INBOX', 'Warm Cache Test', 'sender@example.invalid',
                   'sender@example.invalid', 'Sender', '2026-12-23T01:00:00Z', 1798000001000,
                   1, 0, 1, 1, 'Hello', 'Hello body', '[\"warm@example.invalid\"]', '[]', '[]', '[]'
                 )",
                [],
            )
            .unwrap();
        }

        let raw_core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();
        let _cancel_guard = Arc::clone(&raw_core.cancel_on_drop);
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);
        core.close_cached_db();
        let opens_before_initial = mail_db_opens.load(Ordering::SeqCst);
        let initial = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(initial["value"]["success"], true, "{initial}");
        assert_eq!(initial["value"]["data"]["emails"][0]["unread"], true);
        assert!(core.has_cached_mail());
        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            opens_before_initial + 1,
            "initial listFromCache should open MAIL_DB once to populate fast_db_cache"
        );
        let epoch_before = core.db_cache_epoch.load(Ordering::SeqCst);

        // First markRead (with accountId, matching production IPC payloads so
        // emit_post_commit_domain_mutation actually runs) initializes mailbox-state
        // auxiliary tables (one-time schema_version bump).
        let r1 = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:markRead",
                "payload": { "accountId": "acct-warm", "emailId": "m-warm-1", "isRead": true }
            }),
        );
        assert_eq!(r1["value"]["success"], true, "{r1}");
        assert!(
            core.delta_coalescer.lock().unwrap().has_pending(),
            "markRead with accountId must emit post-commit DomainMutation::FlagsChanged"
        );
        let _ = core.flush_pending_deltas_now();
        assert!(
            core.has_cached_mail(),
            "live_sqlite markRead must keep fast_db_cache warm"
        );
        assert_eq!(
            core.db_cache_epoch.load(Ordering::SeqCst),
            epoch_before,
            "live_sqlite in-place write with accountId must not bump db_cache_epoch"
        );

        let after_read = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(after_read["value"]["data"]["emails"][0]["unread"], false);
        let accts_after_read = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listAccounts", "payload": {} }),
        );
        assert_eq!(accts_after_read["value"]["success"], true, "{accts_after_read}");
        assert_eq!(
            accts_after_read["value"]["data"][0]["unreadCount"], 0,
            "listAccounts unreadCount must refresh via PRAGMA data_version without stale cache: {accts_after_read}"
        );
        assert!(core.has_cached_mail());
        let dv_steady_0 = core
            .fast_cached_mail_data_version()
            .expect("cached mail data_version must be present");

        // Mark FTS clean before steady-state flag mutations so we also prove
        // FlagsChanged does not dirty FTS state.
        let _ = core.take_fts_dirty_ids();
        core.fts_resync_needed.store(false, Ordering::SeqCst);
        core.fts_catch_up_clean.store(true, Ordering::SeqCst);

        // Steady-state in-place markRead writes (with accountId) must reuse the warm
        // fast_db_cache connection with 0 MAIL_DB reopens and advancing PRAGMA data_version.
        let r2 = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:markRead",
                "payload": { "accountId": "acct-warm", "emailId": "m-warm-1", "isRead": false }
            }),
        );
        assert_eq!(r2["value"]["success"], true, "{r2}");
        assert!(
            core.delta_coalescer.lock().unwrap().has_pending(),
            "steady-state markRead with accountId must emit post-commit DomainMutation"
        );
        let _ = core.flush_pending_deltas_now();
        assert!(core.has_cached_mail());
        assert_eq!(core.db_cache_epoch.load(Ordering::SeqCst), epoch_before);
        assert!(core.snapshot_fts_dirty_ids().is_empty());
        assert!(!core.fts_resync_needed.load(Ordering::SeqCst));
        assert!(core.fts_catch_up_clean.load(Ordering::SeqCst));

        let opens_before_after_unread = mail_db_opens.load(Ordering::SeqCst);
        let after_unread = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(after_unread["value"]["data"]["emails"][0]["unread"], true);
        let accts_after_unread = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listAccounts", "payload": {} }),
        );
        assert_eq!(accts_after_unread["value"]["success"], true, "{accts_after_unread}");
        assert_eq!(
            accts_after_unread["value"]["data"][0]["unreadCount"], 1,
            "listAccounts unreadCount must reflect unread=true via PRAGMA data_version without stale cache: {accts_after_unread}"
        );
        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            opens_before_after_unread,
            "listFromCache/listAccounts after in-place markRead must reuse warm fast_db_cache without reopening MAIL_DB"
        );
        let dv_steady_1 = core
            .fast_cached_mail_data_version()
            .expect("cached mail data_version must remain present");
        assert!(
            dv_steady_1 > dv_steady_0,
            "warm cached connection must advance PRAGMA data_version across markRead ({dv_steady_0} -> {dv_steady_1})"
        );

        let r3 = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:markRead",
                "payload": { "accountId": "acct-warm", "emailId": "m-warm-1", "isRead": true }
            }),
        );
        assert_eq!(r3["value"]["success"], true, "{r3}");
        assert!(core.delta_coalescer.lock().unwrap().has_pending());
        let _ = core.flush_pending_deltas_now();
        assert!(core.has_cached_mail());
        assert_eq!(core.db_cache_epoch.load(Ordering::SeqCst), epoch_before);

        let opens_before_after_read2 = mail_db_opens.load(Ordering::SeqCst);
        let after_read2 = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(after_read2["value"]["data"]["emails"][0]["unread"], false);
        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            opens_before_after_read2,
            "second steady-state listFromCache after markRead must reuse warm fast_db_cache without reopening MAIL_DB"
        );
        let dv_steady_2 = core
            .fast_cached_mail_data_version()
            .expect("cached mail data_version must remain present");
        assert!(
            dv_steady_2 > dv_steady_1,
            "warm cached connection must advance PRAGMA data_version on subsequent markRead ({dv_steady_1} -> {dv_steady_2})"
        );

        // Steady-state toggleStar (with accountId) must also keep fast_db_cache warm,
        // refresh unread/starred state via PRAGMA data_version, and leave FTS clean.
        let r4 = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:toggleStar",
                "payload": { "accountId": "acct-warm", "emailId": "m-warm-1", "isStarred": true }
            }),
        );
        assert_eq!(r4["value"]["success"], true, "{r4}");
        assert!(core.delta_coalescer.lock().unwrap().has_pending());
        let _ = core.flush_pending_deltas_now();
        assert!(core.has_cached_mail());
        assert_eq!(core.db_cache_epoch.load(Ordering::SeqCst), epoch_before);
        let opens_before_after_star = mail_db_opens.load(Ordering::SeqCst);
        let after_star = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(after_star["value"]["data"]["emails"][0]["unread"], false);
        assert_eq!(after_star["value"]["data"]["emails"][0]["isStarred"], true);
        let accts_after_star = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listAccounts", "payload": {} }),
        );
        assert_eq!(accts_after_star["value"]["success"], true, "{accts_after_star}");
        let starred_total = accts_after_star["value"]["data"][0]["folders"]["primary"]
            .as_array()
            .and_then(|folders| folders.iter().find(|f| f["id"] == "__morrow_starred__"))
            .and_then(|f| f["totalCount"].as_i64());
        assert_eq!(
            starred_total,
            Some(1),
            "listAccounts __morrow_starred__ virtual total must refresh via PRAGMA data_version: {accts_after_star}"
        );
        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            opens_before_after_star,
            "listFromCache/listAccounts after in-place toggleStar must reuse warm fast_db_cache without reopening MAIL_DB"
        );
        let dv_steady_3 = core
            .fast_cached_mail_data_version()
            .expect("cached mail data_version must remain present");
        assert!(
            dv_steady_3 > dv_steady_2,
            "warm cached connection must advance PRAGMA data_version across toggleStar ({dv_steady_2} -> {dv_steady_3})"
        );

        // DomainMutationSink::FlagsChanged must NOT bump db_cache_epoch or dirty FTS,
        // while still queuing UiDeltaCoalescer.
        let sink = core.domain_mutation_sink();
        sink(DomainMutation::FlagsChanged {
            account_id: "acct-warm".to_owned(),
            message_ids: vec!["m-warm-1".to_owned()],
        });
        assert_eq!(
            core.db_cache_epoch.load(Ordering::SeqCst),
            epoch_before,
            "DomainMutation::FlagsChanged must not bump db_cache_epoch"
        );
        assert!(
            core.snapshot_fts_dirty_ids().is_empty(),
            "DomainMutation::FlagsChanged must not queue fts_dirty_ids"
        );
        assert!(
            !core.fts_resync_needed.load(Ordering::SeqCst),
            "DomainMutation::FlagsChanged must not set fts_resync_needed"
        );
        assert!(
            core.fts_catch_up_clean.load(Ordering::SeqCst),
            "DomainMutation::FlagsChanged must not clear fts_catch_up_clean"
        );
        assert!(
            core.delta_coalescer.lock().unwrap().has_pending(),
            "DomainMutation::FlagsChanged must still feed UiDeltaCoalescer"
        );
        let _ = core.flush_pending_deltas_now();

        // Replacing mail.db on disk with a new inode must invalidate the cached slot and reopen.
        #[cfg(unix)]
        {
            let db_path = dir.join(super::super::MAIL_DB);
            let replacement = dir.join("mail.db.replacement");
            std::fs::copy(&db_path, &replacement).unwrap();
            std::fs::rename(&replacement, &db_path).unwrap();
            let opens_before_replace = mail_db_opens.load(Ordering::SeqCst);
            let after_replace = core.reply(
                Window::Main,
                &json!({
                    "channel": "mail:listFromCache",
                    "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
                }),
            );
            assert_eq!(after_replace["value"]["success"], true, "{after_replace}");
            assert_eq!(
                mail_db_opens.load(Ordering::SeqCst),
                opens_before_replace + 1,
                "replacing mail.db with a new file identity must reopen MAIL_DB"
            );
        }

        // Destructive DB file operations (mail:mboxDiscard) must still close fast_db_cache and reopen next read.
        let _ = core.reply(
            Window::Main,
            &json!({ "channel": "mail:mboxDiscard", "payload": {} }),
        );
        assert!(
            !core.has_cached_mail(),
            "mail:mboxDiscard must close fast_db_cache"
        );
        assert!(core.db_cache_epoch.load(Ordering::SeqCst) > epoch_before);
        let opens_before_post_discard = mail_db_opens.load(Ordering::SeqCst);
        let after_discard = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-warm", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(after_discard["value"]["success"], true, "{after_discard}");
        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            opens_before_post_discard + 1,
            "listFromCache after mail:mboxDiscard must reopen MAIL_DB"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_live_sqlite_foreground_open_preserves_fast_db_cache() {
        let dir = fresh_temp_dir("morrow-w3-fg-open-cache");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-fg-open", "pw").unwrap();
        let mail_db_opens = Arc::clone(&effects.mail_db_opens);
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        let now_ms = i64::try_from(now_epoch_ms()).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-fg-open', 'fg@ex.test', 'fg@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES ('acct-fg-open', 'INBOX', 'INBOX', 'inbox', 77)",
                [],
            )
            .unwrap();
            insert_msg(
                &db,
                "m-fg-warmup",
                "acct-fg-open",
                "INBOX",
                10,
                now_ms - 1000,
                (0, 0, 0),
            );
            insert_msg(
                &db,
                "m-fg-uncached",
                "acct-fg-open",
                "INBOX",
                11,
                now_ms,
                (0, 0, 0),
            );
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));

        let server_stop = Arc::new(AtomicBool::new(false));
        let server_stop_srv = Arc::clone(&server_stop);
        let _ = listener.set_nonblocking(true);
        let server = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !server_stop_srv.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        conns.push(std::thread::spawn(move || {
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                            let _ = s.flush();
                            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
                            let mut line = String::new();
                            while r.read_line(&mut line).unwrap_or(0) > 0 {
                                let t = line.trim();
                                let mut sp = t.splitn(2, ' ');
                                let tag = sp.next().unwrap_or("");
                                let rest = sp.next().unwrap_or("");
                                let upper = rest.to_ascii_uppercase();
                                if upper.starts_with("LOGIN ") {
                                    let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                                } else if upper.starts_with("SELECT ")
                                    || upper.starts_with("EXAMINE ")
                                {
                                    let _ = s.write_all(
                                        format!("* 2 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n")
                                            .as_bytes(),
                                    );
                                } else if upper.starts_with("UID FETCH ") {
                                    let uid: i64 = upper
                                        .strip_prefix("UID FETCH ")
                                        .and_then(|rest| rest.split_whitespace().next())
                                        .and_then(|tok| tok.parse().ok())
                                        .unwrap_or(11);
                                    let raw = format!(
                                        "From: fg@ex.test\r\nSubject: Hello {uid}\r\n\r\nDownloaded foreground body {uid}."
                                    );
                                    send_imap_fetch_response(&mut s, tag, uid, raw.as_bytes());
                                } else if upper == "LOGOUT" {
                                    let _ = s.write_all(
                                        format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes(),
                                    );
                                    let _ = s.flush();
                                    break;
                                } else {
                                    let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                                }
                                let _ = s.flush();
                                line.clear();
                            }
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        });

        let raw_core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();
        let _cancel_guard = Arc::clone(&raw_core.cancel_on_drop);
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);

        // First open completes any one-time schema initialization inside mail-engine storage.
        let first_open = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "acct-fg-open", "emailId": "m-fg-warmup", "full": true }
            }),
        );
        assert_eq!(first_open["value"]["success"], true, "{first_open}");

        // Warm fast_db_cache via listFromCache.
        let warm = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-fg-open", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(warm["value"]["success"], true, "{warm}");
        assert!(core.has_cached_mail());
        let epoch_before = core.db_cache_epoch.load(Ordering::SeqCst);

        // Steady-state foreground open downloads uncached body in live_sqlite mode without closing fast_db_cache.
        let opened = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:openEmail",
                "payload": { "accountId": "acct-fg-open", "emailId": "m-fg-uncached", "full": true }
            }),
        );
        assert_eq!(opened["value"]["success"], true, "{opened}");
        assert_eq!(opened["value"]["data"]["email"]["bodyComplete"], true);
        assert!(
            core.has_cached_mail(),
            "live_sqlite foreground open must keep fast_db_cache warm"
        );
        assert_eq!(
            core.db_cache_epoch.load(Ordering::SeqCst),
            epoch_before,
            "live_sqlite foreground open must not bump db_cache_epoch"
        );

        let opens_before_list = mail_db_opens.load(Ordering::SeqCst);
        let after_list = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:listFromCache",
                "payload": { "accountId": "acct-fg-open", "folderId": "INBOX", "limit": 10, "offset": 0 }
            }),
        );
        assert_eq!(after_list["value"]["success"], true, "{after_list}");
        assert_eq!(
            mail_db_opens.load(Ordering::SeqCst),
            opens_before_list,
            "listFromCache immediately after live_sqlite foreground open must hit warm fast_db_cache with 0 reopens"
        );

        server_stop.store(true, Ordering::SeqCst);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_search_prepopulates_fts_doc_complete_when_clean() {
        let dir = fresh_temp_dir("morrow-w3-fts-clean-prepop");
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-fts', 'fts@ex.test', 'FTS', 'custom')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body, unread)
                 VALUES ('m-fts-1', 'acct-fts', 'INBOX', 'Quarterly Budget', 'cfo@ex.test', '2026-12-23T00:00:00Z', 1798000000000, 'budget approval details', 1)",
                [],
            )
            .unwrap();
        }

        let raw_core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();
        let _cancel_guard = Arc::clone(&raw_core.cancel_on_drop);
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);

        let report = core.run_fts_catch_up_slice().unwrap();
        assert_eq!(report.indexed, 1);
        assert!(!report.remaining);
        assert!(core.fts_catch_up_clean.load(Ordering::SeqCst));

        // Bump PRAGMA data_version via an unrelated in-place write (markRead).
        let mark = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:markRead",
                "payload": { "emailId": "m-fts-1", "isRead": true }
            }),
        );
        assert_eq!(mark["value"]["success"], true, "{mark}");

        let search = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": { "query": "Quarterly", "limit": 20 }
            }),
        );
        assert_eq!(search["value"]["success"], true, "{search}");
        assert_eq!(search["value"]["data"].as_array().map(Vec::len), Some(1));

        let sender = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchSender",
                "payload": { "address": "cfo@ex.test", "limit": 20 }
            }),
        );
        assert_eq!(sender["value"]["success"], true, "{sender}");
        assert_eq!(
            sender["value"]["data"]["rows"].as_array().map(Vec::len),
            Some(1)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_multi_account_bg_sync_prioritizes_all_inboxes_before_secondary_folders() {
        let dir = fresh_temp_dir("morrow-w3-multi-acct-inbox");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-1", "pw1").unwrap();
        effects.write_secret("acct-2", "pw2").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();

        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            for (id, email) in [("acct-1", "one@ex.test"), ("acct-2", "two@ex.test")] {
                db.execute(
                    "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                     VALUES (?1, ?2, ?2, 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap')",
                    params![id, email],
                )
                .unwrap();
                for (path, wk) in [("INBOX", Some("inbox")), ("Archive", Some("archive"))] {
                    db.execute(
                        "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES (?1, ?2, ?2, ?3, 77)",
                        params![id, path, wk],
                    )
                    .unwrap();
                }
            }
        }

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _guard = LoopbackGuard::set(&json!({ "imapPort": port }));

        let selected_order: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let selected_order_srv = Arc::clone(&selected_order);
        let server_stop = Arc::new(AtomicBool::new(false));
        let server_stop_srv = Arc::clone(&server_stop);
        let _ = listener.set_nonblocking(true);

        let server = std::thread::spawn(move || {
            let mut conns = Vec::new();
            while !server_stop_srv.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let order = Arc::clone(&selected_order_srv);
                        conns.push(std::thread::spawn(move || {
                            let _ = s.set_nonblocking(false);
                            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                            let _ = s.write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n");
                            let _ = s.flush();
                            let mut r = std::io::BufReader::new(s.try_clone().unwrap());
                            let mut line = String::new();
                            let mut user = String::new();
                            while r.read_line(&mut line).unwrap_or(0) > 0 {
                                let t = line.trim();
                                let mut sp = t.splitn(2, ' ');
                                let tag = sp.next().unwrap_or("");
                                let rest = sp.next().unwrap_or("");
                                let upper = rest.to_ascii_uppercase();
                                if upper.starts_with("LOGIN ") {
                                    user = rest
                                        .split_whitespace()
                                        .nth(1)
                                        .unwrap_or("")
                                        .trim_matches('"')
                                        .to_owned();
                                    let _ = s.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                                } else if upper.starts_with("SELECT ")
                                    || upper.starts_with("EXAMINE ")
                                {
                                    let folder = rest
                                        .splitn(2, ' ')
                                        .nth(1)
                                        .unwrap_or("")
                                        .trim_matches('"')
                                        .to_owned();
                                    order.lock().unwrap().push((user.clone(), folder));
                                    let _ = s.write_all(
                                        format!(
                                            "* 0 EXISTS\r\n* OK [UIDVALIDITY 77] ok\r\n{tag} OK SELECT\r\n"
                                        )
                                        .as_bytes(),
                                    );
                                } else if upper.starts_with("UID SEARCH ") {
                                    let _ = s.write_all(
                                        format!("* SEARCH\r\n{tag} OK SEARCH\r\n").as_bytes(),
                                    );
                                } else if upper == "LOGOUT" {
                                    let _ = s.write_all(
                                        format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes(),
                                    );
                                    let _ = s.flush();
                                    break;
                                } else {
                                    let _ = s.write_all(format!("{tag} OK\r\n").as_bytes());
                                }
                                let _ = s.flush();
                                line.clear();
                            }
                        }));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for h in conns {
                let _ = h.join();
            }
        });

        let core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();

        let _ = run_background_sync_tick(&core);

        server_stop.store(true, Ordering::SeqCst);
        let _ = server.join();

        let visits = selected_order.lock().unwrap().clone();
        assert!(
            visits.len() >= 4,
            "expected INBOX + Archive for both accounts, got {visits:?}"
        );
        let inbox1 = visits
            .iter()
            .position(|(u, f)| u == "one@ex.test" && f.eq_ignore_ascii_case("INBOX"))
            .expect("acct-1 INBOX must be polled");
        let inbox2 = visits
            .iter()
            .position(|(u, f)| u == "two@ex.test" && f.eq_ignore_ascii_case("INBOX"))
            .expect("acct-2 INBOX must be polled");
        let archive1 = visits
            .iter()
            .position(|(u, f)| u == "one@ex.test" && f.eq_ignore_ascii_case("Archive"))
            .expect("acct-1 Archive must be polled in phase 2");
        assert!(
            inbox1 < archive1 && inbox2 < archive1,
            "both accounts' INBOX must be polled before acct-1 Archive; order was {visits:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_p1_1_read_syncable_skips_slow_pool_and_active_spokes_reclaim_backs_off() {
        let dir = fresh_temp_dir("morrow-w3-p1-1-slow-pool");
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let raw_core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();
        let _cancel_guard = Arc::clone(&raw_core.cancel_on_drop);
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);
        core.slow_db_pool.try_close_idle();

        // read_syncable_accounts_and_folders_checked uses fast_db_cache, not slow_db_pool.
        let accounts = read_syncable_accounts_and_folders_checked(&core).unwrap();
        assert!(accounts.is_empty());
        assert!(
            !core.has_slow_cached_mail(),
            "read_syncable_accounts_and_folders_checked must not warm slow_db_pool"
        );
        assert_eq!(
            core.slow_db_pool
                .next_idle_reclaim_at(super::super::SLOW_DB_POOL_IDLE_TTL_MS),
            None
        );

        // Warm slow_db_pool and verify read_syncable_accounts_and_folders_checked does not bump TTL.
        core.with_slow_mail_db(|cached| {
            let _: i64 = cached.conn.query_row("SELECT 1", [], |r| r.get(0)).unwrap();
            Ok(())
        })
        .unwrap();
        let reclaim_at = core
            .slow_db_pool
            .next_idle_reclaim_at(super::super::SLOW_DB_POOL_IDLE_TTL_MS)
            .expect("warm slow slot should schedule reclaim");
        std::thread::sleep(Duration::from_millis(5));
        let _ = read_syncable_accounts_and_folders_checked(&core);
        assert_eq!(
            core.slow_db_pool
                .next_idle_reclaim_at(super::super::SLOW_DB_POOL_IDLE_TTL_MS),
            Some(reclaim_at),
            "read_syncable_accounts_and_folders_checked must not refresh slow_db_pool last_used_ms"
        );

        // When active_spokes > 0 past TTL, reclaim is deferred with future backoff (never <= now_ms).
        let now_past_ttl = reclaim_at.saturating_add(100);
        let active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
        let deferred_wake = reclaim_idle_slow_db_pool_and_next_wake(&core, now_past_ttl);
        assert!(
            core.has_slow_cached_mail(),
            "active_spokes > 0 must defer closing slow_db_pool slots"
        );
        assert_eq!(
            deferred_wake,
            Some(now_past_ttl.saturating_add(SLOW_DB_POOL_RECLAIM_BACKOFF_MS)),
            "deferred reclaim must clamp wake to future backoff instead of spinning at <= now"
        );
        drop(active_guard);

        // Once active_spokes == 0, expired slow slot closes cleanly and stops scheduling wakes.
        let after_wake = reclaim_idle_slow_db_pool_and_next_wake(&core, now_past_ttl);
        assert!(!core.has_slow_cached_mail());
        assert_eq!(after_wake, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_p1_2_search_guards_fts_doc_complete_during_active_spoke_and_pre_clears_mutating_spoke() {
        let dir = fresh_temp_dir("morrow-w3-p1-2-fts-toctou");
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-fts', 'fts@ex.test', 'FTS', 'custom')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body, unread)
                 VALUES ('m-1', 'acct-fts', 'INBOX', 'Initial Indexed Mail', 'init@ex.test', '2026-12-23T00:00:00Z', 1798000000000, 'initial body', 1)",
                [],
            )
            .unwrap();
        }

        let raw_core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();
        let _cancel_guard = Arc::clone(&raw_core.cancel_on_drop);
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);

        let report = core.run_fts_catch_up_slice().unwrap();
        assert_eq!(report.indexed, 1);
        assert!(!report.remaining);
        assert!(core.fts_catch_up_clean.load(Ordering::SeqCst));

        // Simulate an in-flight writer committing a new unindexed message while active_spokes > 0.
        let active_guard = ActiveSpokeGuard::enter(&core.active_spokes);
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute(
                "INSERT INTO messages (id, account_id, folder_path, subject, from_addr, date_iso, list_sort_ts, text_body, unread)
                 VALUES ('m-2', 'acct-fts', 'INBOX', 'Fresh Unindexed Arrival', 'fresh@ex.test', '2026-12-23T00:01:00Z', 1798000060000, 'fresh unindexed body', 1)",
                [],
            )
            .unwrap();
        }

        let search = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": { "query": "Fresh Unindexed", "limit": 20 }
            }),
        );
        assert_eq!(search["value"]["success"], true, "{search}");
        assert_eq!(
            search["value"]["data"].as_array().map(Vec::len),
            Some(1),
            "searchLocal must not poison fts_doc_complete or miss unindexed rows while active_spokes > 0"
        );
        let cached_complete = core
            .with_slow_mail_db(|cached| Ok(cached.fts_doc_complete))
            .unwrap();
        assert_eq!(
            cached_complete,
            Some(false),
            "cached.fts_doc_complete must reflect incomplete FTS during active spoke"
        );

        let sender = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchSender",
                "payload": { "address": "fresh@ex.test", "limit": 20 }
            }),
        );
        assert_eq!(sender["value"]["success"], true, "{sender}");
        assert_eq!(
            sender["value"]["data"]["rows"].as_array().map(Vec::len),
            Some(1),
            "searchSender must not poison fts_doc_complete or miss unindexed rows while active_spokes > 0"
        );
        drop(active_guard);

        // Once catch-up finishes and active_spokes == 0, searchLocal populates fts_doc_complete = Some(true).
        let report2 = core.run_fts_catch_up_slice().unwrap();
        assert_eq!(report2.indexed, 1);
        assert!(!report2.remaining);
        assert!(core.fts_catch_up_clean.load(Ordering::SeqCst));

        let search_clean = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": { "query": "Fresh Unindexed", "limit": 20 }
            }),
        );
        assert_eq!(search_clean["value"]["success"], true, "{search_clean}");
        assert_eq!(
            search_clean["value"]["data"].as_array().map(Vec::len),
            Some(1)
        );
        let cached_complete_after = core
            .with_slow_mail_db(|cached| Ok(cached.fts_doc_complete))
            .unwrap();
        assert_eq!(cached_complete_after, Some(true));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w3_p1_3_yielded_multi_and_single_account_bg_sync_defers_without_spinning_or_clobbering_poll() {
        let dir = fresh_temp_dir("morrow-w3-p1-3-yield-defer");
        let mut effects = BgTestEffects::new();
        effects.write_secret("acct-1", "pw1").unwrap();
        effects.write_secret("acct-2", "pw2").unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            for (id, email) in [("acct-1", "one@ex.test"), ("acct-2", "two@ex.test")] {
                db.execute(
                    "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                     VALUES (?1, ?2, ?2, 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 587, 0, '/', 'password', 'imap')",
                    params![id, email],
                )
                .unwrap();
                for (path, wk) in [("INBOX", Some("inbox")), ("Archive", Some("archive"))] {
                    db.execute(
                        "INSERT INTO folders (account_id, path, name, well_known, uid_validity) VALUES (?1, ?2, ?2, ?3, 77)",
                        params![id, path, wk],
                    )
                    .unwrap();
                }
            }
        }

        let core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();

        // Multi-account path: global foreground yield must return future wake and never clobber last_poll_at_ms.
        let fg_guard = core.enter_foreground_mail_activity();
        let before_multi = now_epoch_ms();
        let wake_multi = run_background_sync_tick(&core);
        let wake_multi_ts = wake_multi.expect("yielded multi-account tick must schedule future retry");
        assert!(
            wake_multi_ts > before_multi,
            "yielded multi-account tick must not return past wake timestamp (got {wake_multi_ts} <= {before_multi})"
        );
        core.with_state(|state| {
            for id in ["acct-1", "acct-2"] {
                let bg = state.bg_accounts.get(id).cloned().unwrap_or_default();
                assert_eq!(bg.last_poll_at_ms, 0, "{id} last_poll_at_ms must not be stamped on visited==0");
                assert_eq!(bg.folder_cursor, 0, "{id} folder_cursor must not advance on visited==0");
            }
        });

        // Single-account path: visited == 0 yield must also return future wake and keep last_poll_at_ms == 0.
        {
            let db = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            db.execute("DELETE FROM accounts WHERE id = 'acct-2'", [])
                .unwrap();
        }
        core.release_cached_db_for_write();
        let before_single = now_epoch_ms();
        let wake_single = run_background_sync_tick(&core);
        let wake_single_ts =
            wake_single.expect("yielded single-account tick must schedule future retry");
        assert!(
            wake_single_ts > before_single,
            "yielded single-account tick must not return past wake timestamp (got {wake_single_ts} <= {before_single})"
        );
        core.with_state(|state| {
            let bg = state.bg_accounts.get("acct-1").cloned().unwrap_or_default();
            assert_eq!(
                bg.last_poll_at_ms, 0,
                "single-account last_poll_at_ms must not be stamped on visited==0"
            );
            assert_eq!(
                bg.folder_cursor, 0,
                "single-account folder_cursor must not advance on visited==0"
            );
        });
        drop(fg_guard);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w4_rs1_in_place_sqlite_write_covers_non_lifecycle_spokes() {
        for in_place in [
            "mail:upsertDraft",
            "mail:scheduleSend",
            "mail:cancelScheduled",
            "mail:editScheduled",
            "mail:restoreScheduled",
            "mail:dsnRedraft",
            "mail:saveTemplate",
            "mail:deleteTemplate",
            "mail:upsertSignature",
            "mail:deleteSignature",
            "mail:sentFollowups",
            "mail:send",
            "mail:setAccountLabel",
            "mail:fetchAttachmentBytes",
            "mail:downloadAttachment",
            "mail:uploadAttachment",
            "mail:downloadAttachmentsZip",
            "mail:modifyMessageLabels",
            "mail:moveProviderMessage",
            "mail:saveInboxRule",
            "mail:deleteInboxRule",
            "mail:unsubscribe",
            "timeline:generate",
            "timeline:delete",
            "timeline:download",
        ] {
            assert!(
                spoke_requires_db_cache_release(in_place),
                "{in_place} must require db cache release"
            );
            assert!(
                spoke_is_in_place_sqlite_write(in_place),
                "{in_place} must preserve fast_db_cache via in-place write path"
            );
        }

        for lifecycle in [
            "mail:addAccount",
            "mail:connectImapSmtp",
            "mail:removeAccount",
            "mail:migrateGmail",
            "mail:mboxDiscard",
        ] {
            assert!(
                spoke_requires_db_cache_release(lifecycle),
                "{lifecycle} must require db cache release"
            );
            assert!(
                !spoke_is_in_place_sqlite_write(lifecycle),
                "{lifecycle} must use full DB teardown"
            );
        }

        assert!(!spoke_is_in_place_sqlite_write("mail:listLocal"));
    }

    #[test]
    fn w4_bug_d2_preview_attachment_data_remote_prefetch_is_cancellable_and_cleans_up() {
        let dir = fresh_temp_dir("morrow-w4-bug-d2-preview-cancel");
        let mut effects = BgTestEffects::new();
        effects
            .write_secret("imap-preview-cancel", &json!({ "password": "pw" }).to_string())
            .unwrap();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let core = LiveCore::new_with_settlement(dir.clone(), effects, true).unwrap();

        {
            let mdb = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            mdb.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('imap-preview-cancel', 'u@ex.test', 'u@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('imap-preview-cancel', 'INBOX', 'Inbox', 'inbox', 1);",
            )
            .unwrap();
            let atts = json!([
                { "id": "2", "partId": "2", "filename": "report.csv", "mimeType": "text/csv", "size": 64 }
            ])
            .to_string();
            mdb.execute(
                "INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, to_json, date_iso, list_sort_ts, has_body, body_complete, text_body, html_body, attachments_json, has_attachments)
                 VALUES ('m-preview-slow', 'imap-preview-cancel', 'INBOX', 10, 1, 't-preview-slow', 'Slow CSV', 'Snip', 'a@ex', '[]', '2026-12-23T08:00:00Z', 1000, 1, 1, 'Body', '<p>Body</p>', ?1, 1)",
                [&atts],
            )
            .unwrap();
        }

        // Prime fast_db_cache so we can verify in-place write preserves it in live_sqlite mode.
        let accounts_before = core.reply(
            Window::Main,
            &json!({ "channel": "mail:listAccounts", "payload": {} }),
        );
        assert_eq!(accounts_before["value"]["success"], true, "{accounts_before}");
        let prime_epoch = core.db_cache_epoch.load(Ordering::SeqCst);

        let gate = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let gate_srv = Arc::clone(&gate);
        let stop_imap = Arc::new(AtomicBool::new(false));
        let stop_imap_srv = Arc::clone(&stop_imap);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let imap_port = listener.local_addr().unwrap().port();
        let srv_thread = std::thread::spawn(move || {
            while !stop_imap_srv.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let _ = stream.write_all(b"* OK Ready\r\n");
                let mut reader = StdBufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let tag = trimmed.split_whitespace().next().unwrap_or("A0");
                    if trimmed.contains("LOGIN ") {
                        let _ = stream.write_all(format!("{tag} OK LOGIN\r\n").as_bytes());
                    } else if trimmed.contains("SELECT ") {
                        let _ = stream.write_all(b"* 1 EXISTS\r\n* OK [UIDVALIDITY 1]\r\n");
                        let _ = stream.write_all(format!("{tag} OK SELECT\r\n").as_bytes());
                    } else if trimmed.contains("UID FETCH ") {
                        {
                            let (lk, cv) = &*gate_srv;
                            let mut g = lk.lock().unwrap();
                            g.0 = true;
                            cv.notify_all();
                            while !g.1 {
                                let (ng, res) =
                                    cv.wait_timeout(g, Duration::from_millis(50)).unwrap();
                                g = ng;
                                if res.timed_out() && stop_imap_srv.load(Ordering::SeqCst) {
                                    break;
                                }
                            }
                        }
                        break;
                    } else if trimmed.contains("LOGOUT") {
                        let _ = stream.write_all(format!("{tag} OK BYE\r\n").as_bytes());
                        break;
                    } else {
                        let _ = stream.write_all(format!("{tag} OK\r\n").as_bytes());
                    }
                }
            }
        });

        let _lp = LoopbackGuard::set(&json!({ "imapPort": imap_port }));
        morrow_mail_engine::transport::set_online(true);

        let preview_core = core.clone_without_scheduler();
        let preview_handle = std::thread::spawn(move || {
            preview_core.reply(
                Window::Main,
                &json!({
                    "channel": "mail:previewAttachmentData",
                    "payload": {
                        "requestId": "req-preview-cancel",
                        "accountId": "imap-preview-cancel",
                        "emailId": "m-preview-slow",
                        "attachmentId": "2",
                    }
                }),
            )
        });

        {
            let (lk, cv) = &*gate;
            let mut g = lk.lock().unwrap();
            while !g.0 {
                g = cv.wait(g).unwrap();
            }
        }

        let cancel_res = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:cancelAttachmentRequest",
                "payload": { "requestId": "req-preview-cancel" }
            }),
        );
        assert_eq!(
            cancel_res["value"]["data"], true,
            "cancel during preview remote prefetch must find active requestId and return true: {cancel_res}"
        );

        let preview_reply = preview_handle.join().unwrap();
        assert_eq!(preview_reply["value"]["success"], false, "{preview_reply}");
        assert_eq!(
            preview_reply["value"]["error"]["code"], "cancelled",
            "{preview_reply}"
        );
        assert_eq!(
            core.db_cache_epoch.load(Ordering::SeqCst),
            prime_epoch,
            "live_sqlite preview prefetch must use in-place write release and preserve fast_db_cache"
        );

        // Request slot must be cleaned up on exit.
        let cancel_after = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:cancelAttachmentRequest",
                "payload": { "requestId": "req-preview-cancel" }
            }),
        );
        assert_eq!(
            cancel_after["value"]["data"], false,
            "requestId must be deregistered after preview returns: {cancel_after}"
        );

        {
            let (lk, cv) = &*gate;
            let mut g = lk.lock().unwrap();
            g.1 = true;
            cv.notify_all();
        }
        stop_imap.store(true, Ordering::SeqCst);
        srv_thread.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn w11_idle_blocking_helper_allows_nested_runtime_block_on_and_catches_panic() {
        let rt = super::super::app_runtime::AppRuntime::new().unwrap();
        let task_cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
        let idle_cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();

        let nested_res = rt.block_on(run_idle_blocking_cancellable(
            &task_cancel,
            &idle_cancel,
            || {
                let inner = super::super::app_runtime::AppRuntime::new()
                    .expect("nested AppRuntime must build on blocking thread");
                inner.block_on(async { 42u32 })
            },
        ));
        assert!(
            matches!(nested_res, IdleBlockingOutcome::Completed(42)),
            "offloaded work must run nested Runtime::block_on without panicking"
        );

        let panic_res: IdleBlockingOutcome<()> = rt.block_on(run_idle_blocking_cancellable(
            &task_cancel,
            &idle_cancel,
            || panic!("simulated blocking failure"),
        ));
        assert!(
            matches!(panic_res, IdleBlockingOutcome::Panicked),
            "panic inside blocking thread must map to IdleBlockingOutcome::Panicked"
        );
    }

    #[test]
    fn w11_idle_blocking_helper_cancels_promptly_on_task_cancel_and_idle_cancel() {
        let rt = super::super::app_runtime::AppRuntime::new().unwrap();

        for use_idle_cancel in [false, true] {
            let task_cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
            let idle_cancel = morrow_mail_engine::transport::ImapIdleCancelHandle::default();
            let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
            let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

            let trigger_handle = if use_idle_cancel {
                idle_cancel.clone()
            } else {
                task_cancel.clone()
            };
            let cancel_thread = std::thread::spawn(move || {
                started_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("blocking task must start");
                trigger_handle.cancel();
            });

            let started = std::time::Instant::now();
            let outcome = rt.block_on(run_idle_blocking_cancellable(
                &task_cancel,
                &idle_cancel,
                move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv_timeout(Duration::from_secs(5));
                    99u32
                },
            ));
            let elapsed = started.elapsed();

            let _ = release_tx.send(());
            cancel_thread.join().unwrap();

            assert!(
                matches!(outcome, IdleBlockingOutcome::Cancelled),
                "expected Cancelled when use_idle_cancel={use_idle_cancel}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "cancellation must interrupt waiting promptly (elapsed={elapsed:?}, use_idle_cancel={use_idle_cancel})"
            );
        }
    }

    #[test]
    fn p2_w4a_cancel_ingress_strips_metadata_and_rejects_malformed() {
        let tmp = tempfile::tempdir().unwrap();
        let core = LiveCore::new(tmp.path().to_path_buf(), BgTestEffects::new()).unwrap();

        // Malformed non-object cancel fails closed with structured validation error.
        let bad_type = core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:listAccounts",
                "payload": { "cancel": "bad" }
            }),
        );
        assert_eq!(bad_type["value"]["success"], false);
        assert_eq!(bad_type["value"]["error"]["code"], "invalid_cancel");

        // Zero epoch, overlong surface (>32), overlong requestId (>64), unknown field all fail closed.
        for bad_cancel in [
            json!({ "surface": "list", "epoch": 0, "requestId": "r-1" }),
            json!({ "surface": "a".repeat(33), "epoch": 1, "requestId": "r-1" }),
            json!({ "surface": "list", "epoch": 1, "requestId": "r".repeat(65) }),
            json!({ "surface": "list", "epoch": 1, "requestId": "r-1", "extra": true }),
        ] {
            let reply = core.reply_for_key(
                WindowKey::Main,
                &json!({
                    "channel": "mail:listAccounts",
                    "payload": { "cancel": bad_cancel }
                }),
            );
            assert_eq!(reply["value"]["success"], false, "expected error for {bad_cancel}");
            assert_eq!(reply["value"]["error"]["code"], "invalid_cancel");
        }

        // Valid cancel metadata is stripped before domain deserializers (including deny_unknown_fields).
        let (parsed, stripped) = strip_and_parse_cancel_meta(&json!({
            "accountId": "acc-1",
            "query": "invoice",
            "cancel": { "surface": "search", "epoch": 2, "requestId": "r-search-2" }
        }))
        .unwrap();
        let meta = parsed.expect("parsed cancel meta");
        assert_eq!(meta.surface, CancelSurface::Search);
        assert_eq!(meta.epoch, 2);
        assert_eq!(meta.request_id, "r-search-2");
        let stripped = stripped.expect("stripped payload");
        assert!(stripped.get("cancel").is_none());
        assert_eq!(stripped["accountId"], "acc-1");
        assert_eq!(stripped["query"], "invoice");
    }

    #[test]
    fn p2_w4a_epoch_bump_cancels_inflight_query_and_search_include_interrupt_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let core = LiveCore::new(dir.clone(), effects).unwrap();
        {
            let conn = Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            conn.execute_batch(
                "INSERT INTO accounts (id, email, username, profile, imap_host, imap_port, imap_tls, smtp_host, smtp_port, smtp_tls, delimiter, auth_kind, mail_transport)
                 VALUES ('acct-p2', 'p2@ex.test', 'p2@ex.test', 'custom', '127.0.0.1', 993, 0, '127.0.0.1', 465, 0, '/', 'password', 'imap');
                 INSERT INTO folders (account_id, path, name, well_known, uid_validity)
                 VALUES ('acct-p2', 'INBOX', 'Inbox', 'inbox', 1);
                 INSERT INTO messages (id, account_id, folder_path, uid, uid_validity, thread_id, subject, snippet, from_addr, date_iso, list_sort_ts, unread)
                 VALUES ('m-needle', 'acct-p2', 'INBOX', 1, 1, 't-1', 'Quarterly Invoice Needle', 'Invoice body', 'boss@ex.test', '2026-12-24T10:00:00Z', 1000, 1);",
            )
            .unwrap();
        }

        // Legacy bare array when includeInterruptMeta is omitted.
        let bare = core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": {
                    "accountId": "acct-p2",
                    "query": "Needle",
                    "cancel": { "surface": "search", "epoch": 1, "requestId": "r-s1" }
                }
            }),
        );
        assert_eq!(bare["value"]["success"], true, "{bare}");
        assert!(bare["value"]["data"].is_array(), "legacy search must return bare array: {bare}");
        assert_eq!(bare["value"]["data"].as_array().unwrap().len(), 1);

        // Wrapped { emails, interrupted: false } when includeInterruptMeta == true.
        let wrapped = core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": {
                    "accountId": "acct-p2",
                    "query": "Needle",
                    "includeInterruptMeta": true,
                    "cancel": { "surface": "search", "epoch": 2, "requestId": "r-s2" }
                }
            }),
        );
        assert_eq!(wrapped["value"]["success"], true, "{wrapped}");
        assert_eq!(wrapped["value"]["data"]["interrupted"], false);
        assert_eq!(wrapped["value"]["data"]["emails"].as_array().unwrap().len(), 1);

        // Epoch 2 arrival cancels an in-flight Epoch 1 CancelToken on the same (window, surface),
        // while leaving other windows' tokens untouched.
        let main_e1 = core.app_runtime.cancel_tree().request(
            "acct-p2",
            WindowKey::Main,
            CancelSurface::Search,
            10,
            "r-inflight-e10",
        );
        let reader_e1 = core.app_runtime.cancel_tree().request(
            "acct-p2",
            WindowKey::Reader(1),
            CancelSurface::Search,
            10,
            "r-reader-e10",
        );
        assert!(!main_e1.is_cancelled());
        assert!(!reader_e1.is_cancelled());

        let _e11_reply = core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:searchLocal",
                "payload": {
                    "accountId": "acct-p2",
                    "query": "Needle",
                    "includeInterruptMeta": true,
                    "cancel": { "surface": "search", "epoch": 11, "requestId": "r-s11" }
                }
            }),
        );
        assert!(main_e1.is_cancelled(), "epoch 11 on Main must cancel epoch 10 on Main");
        assert!(!reader_e1.is_cancelled(), "epoch 11 on Main must NOT cancel Reader(1)");

        // When an active CancelToken is already cancelled, mail:searchLocal with includeInterruptMeta
        // returns { emails: [], interrupted: true } without touching the DB.
        let cancelled_tok = core.app_runtime.cancel_tree().request(
            "acct-p2",
            WindowKey::Main,
            CancelSurface::Search,
            12,
            "r-s12",
        );
        cancelled_tok.cancel();
        let interrupted_reply = {
            let _scope = super::super::RequestCancelScope::enter(Some(cancelled_tok));
            let gen = core.begin_cancellable_query(QueryLane::Search);
            core.with_cancellable_mail_db(
                QueryLane::Search,
                gen,
                || search_interrupted_result(true),
                |_cached| panic!("cancelled token must short-circuit before running query"),
            )
            .unwrap()
        };
        assert_eq!(interrupted_reply["interrupted"], true);
        assert_eq!(interrupted_reply["emails"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn p2_w4a_cancel_window_and_cancel_account_isolate_subtrees() {
        let tmp = tempfile::tempdir().unwrap();
        let core = LiveCore::new(tmp.path().to_path_buf(), BgTestEffects::new()).unwrap();

        let main_tok = core.app_runtime.cancel_tree().request(
            "acct-a",
            WindowKey::Main,
            CancelSurface::MailList,
            1,
            "r-main-1",
        );
        let reader1_tok = core.app_runtime.cancel_tree().request(
            "acct-a",
            WindowKey::Reader(1),
            CancelSurface::OpenEmail,
            1,
            "r-reader1-1",
        );
        let reader2_tok = core.app_runtime.cancel_tree().request(
            "acct-a",
            WindowKey::Reader(2),
            CancelSurface::OpenEmail,
            1,
            "r-reader2-1",
        );
        let other_acct_tok = core.app_runtime.cancel_tree().request(
            "acct-b",
            WindowKey::Main,
            CancelSurface::MailList,
            1,
            "r-acctb-1",
        );

        assert_eq!(core.cancel_window(WindowKey::Reader(1)), 1);
        assert!(reader1_tok.is_cancelled());
        assert!(!reader2_tok.is_cancelled());
        assert!(!main_tok.is_cancelled());
        assert!(!other_acct_tok.is_cancelled());

        assert!(core.cancel_account("acct-a"));
        assert!(main_tok.is_cancelled());
        assert!(reader2_tok.is_cancelled());
        assert!(!other_acct_tok.is_cancelled());
    }

    #[test]
    fn p2_w4a_request_id_scoped_per_window_and_concurrent_same_epoch() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        let core = LiveCore::new(dir, effects).unwrap();

        // Cross-window collision guard: Main and Reader(1) both start client requestSeq at 0
        // and send identical requestId ("req-1") at epoch 1. Neither may cancel the other.
        let main_tok = register_ingress_cancel_token(
            &core,
            "acct-a",
            WindowKey::Main,
            ParsedCancelMeta {
                surface: CancelSurface::MailList,
                epoch: 1,
                request_id: "req-1".to_owned(),
            },
        );
        let reader_tok = register_ingress_cancel_token(
            &core,
            "acct-a",
            WindowKey::Reader(1),
            ParsedCancelMeta {
                surface: CancelSurface::MailList,
                epoch: 1,
                request_id: "req-1".to_owned(),
            },
        );
        assert!(
            !main_tok.is_cancelled(),
            "Reader(1) reusing requestId must NOT cancel Main"
        );
        assert!(
            !reader_tok.is_cancelled(),
            "Reader(1) token should remain live"
        );

        // Same-window same-epoch multi-account concurrent prefetch reusing identical requestId
        // must also NOT cancel an active sibling token.
        let main_acct_b_tok = register_ingress_cancel_token(
            &core,
            "acct-b",
            WindowKey::Main,
            ParsedCancelMeta {
                surface: CancelSurface::MailList,
                epoch: 1,
                request_id: "req-1".to_owned(),
            },
        );
        assert!(
            !main_tok.is_cancelled(),
            "same-window same-epoch concurrent request reusing requestId must NOT cancel sibling"
        );
        assert!(!main_acct_b_tok.is_cancelled());

        // End-to-end ingress dispatch from Reader(1) and Main with the same requestId at epoch 1
        // must leave all live epoch-1 tokens intact.
        core.with_state(|state| {
            state.reader_seed = Some(json!({ "emailId": "m-1" }));
        });
        let reader_reply = core.reply_for_key(
            WindowKey::Reader(1),
            &json!({
                "channel": "reader:pullSeed",
                "payload": {
                    "accountId": "acct-a",
                    "cancel": { "surface": "list", "epoch": 1, "requestId": "req-1" }
                }
            }),
        );
        assert!(reader_reply.get("error").is_none(), "{reader_reply}");
        assert!(
            !main_tok.is_cancelled() && !main_acct_b_tok.is_cancelled() && !reader_tok.is_cancelled(),
            "Reader(1) ingress with identical requestId must not cancel Main or sibling Reader(1)"
        );

        let main_same_epoch_reply = core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:listAccounts",
                "payload": {
                    "accountId": "acct-c",
                    "cancel": { "surface": "list", "epoch": 1, "requestId": "req-1" }
                }
            }),
        );
        assert_eq!(
            main_same_epoch_reply["value"]["success"],
            true,
            "{main_same_epoch_reply}"
        );
        assert!(
            !main_tok.is_cancelled() && !main_acct_b_tok.is_cancelled() && !reader_tok.is_cancelled(),
            "Main same-epoch ingress with identical requestId must not cancel active Main tokens"
        );

        // Epoch 2 on Main still cancels Main's epoch-1 tokens while leaving Reader(1) untouched.
        let _main_e2 = core.reply_for_key(
            WindowKey::Main,
            &json!({
                "channel": "mail:listAccounts",
                "payload": {
                    "accountId": "acct-a",
                    "cancel": { "surface": "list", "epoch": 2, "requestId": "req-1" }
                }
            }),
        );
        assert!(main_tok.is_cancelled());
        assert!(main_acct_b_tok.is_cancelled());
        assert!(!reader_tok.is_cancelled());
    }

    #[test]
    fn p2_w4a_with_mail_db_short_circuits_cancelled_token_and_reveal_id() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let core = LiveCore::new(dir.clone(), BgTestEffects::new()).unwrap();

        // 1. Pre-cancelled token short-circuits with_mail_db before acquiring/opening DB.
        let pre_cancelled = core.app_runtime.cancel_tree().request(
            "acct-p2",
            WindowKey::Main,
            CancelSurface::OpenEmail,
            1,
            "r-pre-cancel",
        );
        pre_cancelled.cancel();
        {
            let _scope = super::super::RequestCancelScope::enter(Some(pre_cancelled.clone()));
            let err = core
                .with_mail_db::<Value>(|_cached| {
                    panic!("cancelled token must short-circuit with_mail_db before touching DB")
                })
                .expect_err("pre-cancelled token must return query_interrupted error");
            assert!(
                db::is_query_interrupted_envelope(&err),
                "expected query_interrupted envelope, got {err}"
            );
            assert!(
                !core.has_cached_mail(),
                "short-circuited with_mail_db must not open or cache mail.db"
            );

            // 2. mail:listFromCache revealId path uses with_mail_db and must map the
            //    short-circuited error to { interrupted: true } without touching DB.
            let reveal_reply = reply_main(
                &core,
                "mail:listFromCache",
                &json!({
                    "accountId": "acct-p2",
                    "folderId": "INBOX",
                    "revealId": "m-needle"
                }),
                false,
            );
            assert_eq!(reveal_reply["value"]["success"], true, "{reveal_reply}");
            assert_eq!(reveal_reply["value"]["data"]["interrupted"], true);
            assert_eq!(
                reveal_reply["value"]["data"]["emails"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );
            assert!(
                !core.has_cached_mail(),
                "short-circuited revealId path must not open or cache mail.db"
            );
        }

        // 3. Cancellation occurring during with_mail_db drains SELECT 1 and returns
        //    query_interrupted, leaving the cached connection clean for the next query.
        super::super::mail_schema::ensure_live_mail_db(&BgTestEffects::new(), &dir).unwrap();
        let mid_cancel = core.app_runtime.cancel_tree().request(
            "acct-p2",
            WindowKey::Main,
            CancelSurface::OpenEmail,
            2,
            "r-mid-cancel",
        );
        {
            let _scope = super::super::RequestCancelScope::enter(Some(mid_cancel.clone()));
            let err = core
                .with_mail_db(|cached| {
                    let _: i64 = cached.conn.query_row("SELECT 1", [], |r| r.get(0)).unwrap();
                    mid_cancel.cancel();
                    Ok(json!({ "ok": true }))
                })
                .expect_err("mid-query cancellation must return query_interrupted");
            assert!(
                db::is_query_interrupted_envelope(&err),
                "expected query_interrupted envelope, got {err}"
            );
        }
        let follow_up: i64 = core
            .with_mail_db(|cached| {
                cached
                    .conn
                    .query_row("SELECT 42", [], |r| r.get(0))
                    .map_err(|e| error_envelope("db_err", &e.to_string()))
            })
            .expect("cached connection must remain clean after drained interrupt");
        assert_eq!(follow_up, 42);
    }

    #[test]
    fn c3_read_cached_body_live_routes_batch_and_compose_to_pooled_and_preserves_synthetic_fallback() {
        let dir = fresh_temp_dir("morrow-c3-read-cached-body-lanes");
        let effects = BgTestEffects::new();
        super::super::mail_schema::ensure_live_mail_db(&effects, &dir).unwrap();
        {
            let conn = rusqlite::Connection::open(dir.join(super::super::MAIL_DB)).unwrap();
            conn.execute(
                "INSERT INTO accounts (id, email, label, profile) VALUES ('acct-c3', 'c3@example.invalid', 'C3', 'custom')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO folders (account_id, path, name, well_known) VALUES ('acct-c3', 'INBOX', 'Inbox', 'inbox')",
                [],
            )
            .unwrap();
            for i in 1..=3_i64 {
                conn.execute(
                    "INSERT INTO messages (
                       id, account_id, folder_path, subject, from_addr, from_address, from_display_name,
                       date_iso, list_sort_ts, unread, starred, has_body, body_complete, snippet, text_body,
                       to_json, cc_json, bcc_json, attachments_json
                     ) VALUES (
                       ?1, 'acct-c3', 'INBOX', ?2, 'sender@example.invalid',
                       'sender@example.invalid', 'Sender', '2026-12-28T01:00:00Z', ?3,
                       1, 0, 1, 1, 'Snippet', ?4, '[\"c3@example.invalid\"]', '[]', '[]', '[]'
                     )",
                    rusqlite::params![
                        format!("m-c3-{i}"),
                        format!("Subject {i}"),
                        1798000000000_i64 + i,
                        format!("Body content {i}")
                    ],
                )
                .unwrap();
            }
        }

        // 1. Live SQLite mode: engine is mounted.
        let raw_core = LiveCore::new_with_options(dir.clone(), effects, false, true).unwrap();
        let _cancel_guard = Arc::clone(&raw_core.cancel_on_drop);
        let core = raw_core.clone_without_scheduler();
        drop(raw_core);
        core.close_cached_db();

        let engine = core
            .mail_db_engine()
            .expect("live_sqlite core must expose MailDbEngine");
        assert!(!engine.stats().readers.fast_open);
        assert_eq!(engine.stats().readers.pooled_idle, 0);

        // 1a. Window::Main batch emailIds -> ReadLane::Pooled (never opens ReadLane::Fast or fast_db_cache).
        let batch_reply = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailIds": ["m-c3-2", "m-c3-1", "m-c3-2"]
                }
            }),
        );
        assert_eq!(batch_reply["value"]["success"], true, "{batch_reply}");
        let batch_bodies = batch_reply["value"]["data"]["bodies"].as_array().unwrap();
        assert_eq!(batch_bodies.len(), 2);
        assert_eq!(batch_bodies[0]["id"], "m-c3-2");
        assert_eq!(batch_bodies[1]["id"], "m-c3-1");
        let after_batch = engine.stats().readers;
        assert!(
            !after_batch.fast_open && !after_batch.fast_in_use,
            "Main batch readCachedBody must stay on ReadLane::Pooled: {after_batch:?}"
        );
        assert!(
            after_batch.pooled_idle >= 1 && after_batch.pooled_in_use == 0,
            "Main batch readCachedBody must use and release ReadLane::Pooled: {after_batch:?}"
        );
        assert!(
            !core.has_cached_mail(),
            "Main batch readCachedBody must not contend with legacy fast_db_cache"
        );

        // 1b. Window::Compose single emailId -> ReadLane::Pooled (slow-lane isolation from ReadLane::Fast).
        let compose_reply = core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailId": "m-c3-1",
                    "bodyEpoch": 0
                }
            }),
        );
        assert_eq!(compose_reply["value"]["success"], true, "{compose_reply}");
        assert_eq!(compose_reply["value"]["data"]["email"]["id"], "m-c3-1");
        assert_eq!(
            compose_reply["value"]["data"]["email"]["textBody"],
            "Body content 1"
        );
        let after_compose = engine.stats().readers;
        assert!(
            !after_compose.fast_open && !after_compose.fast_in_use,
            "Window::Compose single readCachedBody must stay isolated on ReadLane::Pooled: {after_compose:?}"
        );
        assert!(after_compose.pooled_idle >= 1 && after_compose.pooled_in_use == 0);

        // 1c. Window::Main single emailId -> ReadLane::Fast.
        let main_single = core.reply(
            Window::Main,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailId": "m-c3-3",
                    "bodyEpoch": 0
                }
            }),
        );
        assert_eq!(main_single["value"]["success"], true, "{main_single}");
        assert_eq!(main_single["value"]["data"]["email"]["id"], "m-c3-3");
        let after_main_single = engine.stats().readers;
        assert!(
            after_main_single.fast_open && !after_main_single.fast_in_use,
            "Window::Main single readCachedBody must use ReadLane::Fast: {after_main_single:?}"
        );

        // 1d. Window::Reader single emailId -> ReadLane::Fast (seeded reader window).
        core.with_state(|s| {
            s.reader_seed = Some(json!({ "accountId": "acct-c3", "messageId": "m-c3-2" }));
        });
        let reader_single = core.reply(
            Window::Reader,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailId": "m-c3-2",
                    "bodyEpoch": 0
                }
            }),
        );
        assert_eq!(reader_single["value"]["success"], true, "{reader_single}");
        assert_eq!(reader_single["value"]["data"]["email"]["id"], "m-c3-2");
        assert!(!engine.stats().readers.fast_in_use);

        // 2. Non-live_sqlite synthetic fallback: mail_db_engine() is None, still succeeds via with_mail_db / with_slow_mail_db.
        let synth_effects = BgTestEffects::new();
        let synth_raw = LiveCore::new_with_options(dir.clone(), synth_effects, false, false).unwrap();
        let _synth_cancel = Arc::clone(&synth_raw.cancel_on_drop);
        let synth_core = synth_raw.clone_without_scheduler();
        drop(synth_raw);
        assert!(synth_core.mail_db_engine().is_none());

        let synth_main = synth_core.reply(
            Window::Main,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailId": "m-c3-1",
                    "bodyEpoch": 0
                }
            }),
        );
        assert_eq!(synth_main["value"]["success"], true, "{synth_main}");
        assert_eq!(synth_main["value"]["data"]["email"]["textBody"], "Body content 1");

        let synth_compose = synth_core.reply(
            Window::Compose,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailId": "m-c3-2",
                    "bodyEpoch": 0
                }
            }),
        );
        assert_eq!(synth_compose["value"]["success"], true, "{synth_compose}");
        assert_eq!(synth_compose["value"]["data"]["email"]["textBody"], "Body content 2");

        let synth_batch = synth_core.reply(
            Window::Main,
            &json!({
                "channel": "mail:readCachedBody",
                "payload": {
                    "accountId": "acct-c3",
                    "emailIds": ["m-c3-1", "m-c3-3"]
                }
            }),
        );
        assert_eq!(synth_batch["value"]["success"], true, "{synth_batch}");
        assert_eq!(
            synth_batch["value"]["data"]["bodies"].as_array().unwrap().len(),
            2
        );
    }
}
