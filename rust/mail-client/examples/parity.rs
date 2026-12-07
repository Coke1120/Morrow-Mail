#![forbid(unsafe_code)]

use chrono::{FixedOffset, NaiveDate};
use morrow_mail_client::{
    date, gmail, gmail_sync, imap, oauth_flow, provider, redacted_diag, Checkpoint,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::{BufReader, Write as _},
    num::NonZeroU32,
    time::Duration,
};

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Retry {
    explicit_ms: Option<f64>,
    header: Option<String>,
    fallback: Option<String>,
    now_ms: i64,
}

impl Retry {
    fn wait(&self) -> Option<f64> {
        provider::retry_after_ms(
            self.explicit_ms,
            self.header.as_deref(),
            self.fallback.as_deref(),
            self.now_ms,
            provider::parse_retry_date,
        )
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Body {
    mode: provider::BodyMode,
    length: Option<f64>,
    #[serde(default)]
    aborted: bool,
    chunks: Vec<Option<Vec<u8>>>,
}

impl Body {
    fn json(&self) -> Value {
        provider::error_json(
            self.mode,
            self.length,
            self.aborted,
            self.chunks.iter().map(Option::as_deref),
        )
        .unwrap_or(Value::Null)
    }
}

#[derive(Deserialize)]
struct SelectionCommand {
    name: String,
    responses: Vec<(Option<String>, Option<String>)>,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
enum Case {
    Body {
        body: Body,
    },
    Gmail {
        body: Body,
        status: u16,
        operation: String,
        method: String,
        retry: Retry,
    },
    Http {
        body: Body,
        status: u16,
        url: String,
        method: String,
        retry: Retry,
    },
    Retry {
        retry: Retry,
    },
    Quota {
        strikes: f64,
        hint: Option<f64>,
    },
    GmailPolicy {
        profile: String,
        host: String,
        alias: String,
    },
    Units {
        operation: String,
        format: Option<String>,
    },
    Pace {
        rate: f64,
        reservations: Vec<(f64, f64)>,
    },
    Checkpoint {
        input: Checkpoint,
    },
    SyncPage {
        history: bool,
        committed: usize,
        total: usize,
        next_page_token: String,
        prior_history_id: String,
        page_history_id: String,
    },
    SyncRebootstrap {
        stored: serde_json::Map<String, Value>,
        horizon_days: Option<u32>,
        expired: bool,
    },
    Headroom {
        database: f64,
        available: Option<f64>,
    },
    CheckpointRetry {
        failures: f64,
        low: bool,
    },
    ImapError {
        evidence: Value,
        secret: String,
        yahoo: bool,
    },
    Disposition {
        kind_name: Option<imap::Disposition>,
        writable: bool,
        permanent: Option<Vec<String>>,
        current: Option<Vec<String>>,
        present: bool,
        read_only: bool,
        changed: bool,
        unusable: bool,
        after: Option<Vec<String>>,
        after_present: bool,
    },
    Flags {
        flags: Option<Vec<String>>,
    },
    Settle {
        state: String,
        now_ms: i64,
    },
    Visible {
        observed: Option<bool>,
        local: bool,
    },
    Selection {
        exec: bool,
        commands: Vec<SelectionCommand>,
        mailbox_not_sticky: bool,
    },
    Dates {
        from: Option<String>,
        through: Option<String>,
        zone: String,
    },
    Uids {
        values: Vec<NonZeroU32>,
    },
    UidAfter {
        cursor: u32,
    },
}

fn refs(strings: &Option<Vec<String>>) -> Option<Vec<&str>> {
    strings
        .as_ref()
        .map(|values| values.iter().map(String::as_str).collect())
}

fn run(case: Case) -> Result<Value, serde_json::Error> {
    Ok(match case {
        Case::Body { body } => body.json(),
        Case::Gmail {
            body,
            status,
            operation,
            method,
            retry,
        } => {
            let error = gmail::rejection(status, &operation, &method, &body.json(), retry.wait());
            let mut out = serde_json::to_value(&error)?;
            out["message"] = json!(error.gmail_diagnostic.safe_message());
            out
        }
        Case::Http {
            body,
            status,
            url,
            method,
            retry,
        } => {
            json!(provider::http_rejection(
                status,
                &url,
                &method,
                &body.json(),
                retry.wait()
            ))
        }
        Case::Retry { retry } => json!(retry.wait()),
        Case::Quota { strikes, hint } => json!(provider::quota_pause_ms(strikes, hint)),
        Case::GmailPolicy {
            profile,
            host,
            alias,
        } => json!(gmail::is_gmail(&profile, &host, &alias)),
        Case::Units { operation, format } => {
            json!(gmail::read_units(&operation, format.as_deref()))
        }
        Case::Pace { rate, reservations } => {
            let mut pacer = gmail::ReadPacer::default();
            json!(reservations
                .into_iter()
                .map(|(now, units)| {
                    [gmail::gap_ms(units, rate), pacer.reserve(units, rate, now)]
                })
                .collect::<Vec<_>>())
        }
        Case::SyncPage {
            history,
            committed,
            total,
            next_page_token,
            prior_history_id,
            page_history_id,
        } => {
            match gmail_sync::finish_page(
                history,
                committed,
                total,
                &next_page_token,
                &prior_history_id,
                &page_history_id,
            ) {
                Some(gmail_sync::PageCheckpoint::Bootstrap {
                    page_token,
                    complete,
                }) => json!({ "pageToken": page_token, "complete": complete }),
                Some(gmail_sync::PageCheckpoint::History {
                    page_token,
                    history_id,
                }) => json!({ "pageToken": page_token, "historyId": history_id }),
                None => Value::Null,
            }
        }
        Case::SyncRebootstrap {
            stored,
            horizon_days,
            expired,
        } => {
            let stored_horizon = stored
                .get("horizonDays")
                .map(|days| serde_json::from_value::<Option<u32>>(days.clone()))
                .transpose()?;
            json!(gmail_sync::needs_rebootstrap(
                stored_horizon,
                horizon_days,
                expired.then_some("history_expired")
            ))
        }
        Case::Checkpoint { input } => json!(morrow_mail_client::checkpoint_delay(&input)),
        Case::Headroom {
            database,
            available,
        } => json!(morrow_mail_client::checkpoint_headroom(database, available)),
        Case::CheckpointRetry { failures, low } => {
            json!(morrow_mail_client::checkpoint_retry(failures, low))
        }
        Case::ImapError {
            evidence,
            secret,
            yahoo,
        } => {
            let error = provider::ErrorEvidence::deserialize(&evidence)?;
            json!({
                "rate": provider::is_rate_limit(&error),
                "searchCode": imap::search_error_code(&error),
                "message": imap::error_message(&error, &secret, yahoo),
            })
        }
        Case::Disposition {
            kind_name,
            writable,
            permanent,
            current,
            present,
            read_only,
            changed,
            unusable,
            after,
            after_present,
        } => {
            let permanent = refs(&permanent);
            let flag = imap::disposition_flag(kind_name, writable, permanent.as_deref());
            let Some((kind, flag)) = kind_name.zip(flag) else {
                return Ok(json!({"state": "unsupported"}));
            };
            let current = refs(&current);
            match imap::before_disposition_store(
                kind,
                present.then_some(current.as_deref()),
                read_only,
            ) {
                imap::BeforeStore::Finished(state) => json!({ "state": state }),
                imap::BeforeStore::AddFlag => {
                    let state = match imap::disposition_store_result(changed, unusable) {
                        imap::StoreResult::Finished(state) => state,
                        imap::StoreResult::ReadBack => {
                            let after = refs(&after);
                            imap::after_disposition_store(
                                kind,
                                after_present.then_some(after.as_deref()),
                            )
                        }
                    };
                    json!({"state": state, "flag": flag})
                }
            }
        }
        Case::Settle { state, now_ms } => json!(imap::settle_disposition(&state, now_ms)),
        Case::Visible { observed, local } => {
            json!(imap::visible_disposition(observed, local).map(u8::from))
        }
        Case::Flags { flags } => {
            let flags = refs(&flags);
            json!({
                "replied": imap::Disposition::Replied.observed(flags.as_deref()),
                "forwarded": imap::Disposition::Forwarded.observed(flags.as_deref()),
            })
        }
        Case::Selection {
            exec,
            commands,
            mailbox_not_sticky,
        } => {
            let result = imap::Selection::new(exec).and_then(|mut selection| {
                for command in commands {
                    if let Some(mut responses) = selection.command(&command.name) {
                        for (untagged, marker) in command.responses {
                            responses.observe(untagged.as_deref(), marker.as_deref());
                        }
                    }
                }
                selection.finish(mailbox_not_sticky)
            });
            match result {
                Ok(()) => json!({ "persistent": true }),
                Err(error) => json!(error),
            }
        }
        Case::Dates {
            from,
            through,
            zone,
        } => {
            match date::bounds(from.as_deref(), through.as_deref(), |day| {
                fixture_midnight(day, &zone)
            }) {
                Ok(bounds) => json!(bounds),
                Err(error) => json!({ "error": error.message() }),
            }
        }
        Case::Uids { values } => json!(imap::uid_list(&values)),
        Case::UidAfter { cursor } => json!(imap::uid_after(cursor)),
    })
}

// Fixture transitions are explicit here. The Node oracle uses its real TZ database.
fn fixture_midnight(day: NaiveDate, zone: &str) -> Option<chrono::DateTime<FixedOffset>> {
    let d = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
    let (resolved, hour, offset) = match zone {
        "UTC" => return date::utc_midnight(day),
        "Asia/Hong_Kong" => (day, 0, 8),
        "America/New_York" => (
            day,
            0,
            if day > d(2026, 3, 8) && day <= d(2026, 11, 1) {
                -4
            } else {
                -5
            },
        ),
        "America/Sao_Paulo" => (
            day,
            u32::from(day == d(2018, 11, 4)),
            if day >= d(2018, 11, 4) { -2 } else { -3 },
        ),
        "Pacific/Apia" => (
            if day == d(2011, 12, 30) {
                day.succ_opt()?
            } else {
                day
            },
            0,
            if day >= d(2011, 12, 30) { 14 } else { -10 },
        ),
        _ => return None,
    };
    resolved
        .and_hms_opt(hour, 0, 0)?
        .and_local_timezone(FixedOffset::east_opt(offset * 3600)?)
        .single()
}

fn run_sec07_loopback() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        token_port: u16,
    }
    let input: Input = serde_json::from_reader(BufReader::new(std::io::stdin().lock()))?;

    assert_eq!(oauth_flow::all_redirect_paths().len(), 4);
    assert!(oauth_flow::is_valid_redirect_path(
        "/api/oauth/google/callback"
    ));
    assert!(oauth_flow::is_valid_redirect_path(
        "/api/calendar-oauth/google/callback"
    ));
    assert!(oauth_flow::is_valid_redirect_path(
        "/api/oauth/microsoft/callback"
    ));
    assert!(oauth_flow::is_valid_redirect_path(
        "/api/calendar-oauth/microsoft/callback"
    ));
    assert!(!oauth_flow::is_valid_redirect_path("/oauth/evil"));

    assert_eq!(
        oauth_flow::secret_slot_id(
            "acct-1",
            oauth_flow::Provider::Microsoft,
            oauth_flow::Purpose::Imap
        ),
        "acct-1"
    );
    assert_eq!(
        oauth_flow::secret_slot_id(
            "acct-1",
            oauth_flow::Provider::Microsoft,
            oauth_flow::Purpose::Bundle
        ),
        "acct-1:bundle"
    );
    assert_eq!(
        oauth_flow::secret_slot_id(
            "acct-1",
            oauth_flow::Provider::Google,
            oauth_flow::Purpose::Calendar
        ),
        "acct-1:calendar"
    );
    assert!(oauth_flow::assert_microsoft_resource_scopes(
        "https://outlook.office.com/IMAP.AccessAsUser.All Mail.ReadWrite"
    )
    .is_err());

    let graph_aud_jwt =
        "eyJhbGciOiJub25lIn0.eyJhdWQiOiJodHRwczovL2dyYXBoLm1pY3Jvc29mdC5jb20ifQ.sig";
    assert_eq!(
        oauth_flow::assert_microsoft_token_usage(
            "acct-1",
            oauth_flow::ResourceTarget::MicrosoftOutlook,
            graph_aud_jwt
        )
        .unwrap_err()
        .code,
        redacted_diag::SafeErrorCode::AudienceMismatch
    );
    assert_eq!(
        oauth_flow::assert_microsoft_token_usage(
            "acct-1",
            oauth_flow::ResourceTarget::MicrosoftGraph,
            graph_aud_jwt
        )
        .unwrap_err()
        .code,
        redacted_diag::SafeErrorCode::ResourceIsolationViolation
    );
    assert!(oauth_flow::assert_microsoft_token_usage(
        "acct-1:bundle",
        oauth_flow::ResourceTarget::MicrosoftGraph,
        graph_aud_jwt
    )
    .is_ok());
    assert_eq!(
        oauth_flow::validate_google_client_id(
            Some("old.apps.googleusercontent.com"),
            Some("new.apps.googleusercontent.com")
        )
        .unwrap_err()
        .code,
        redacted_diag::SafeErrorCode::GoogleClientChanged
    );

    let lease = oauth_flow::GoogleClientLease::default();
    let guard = lease.acquire().unwrap();
    assert!(lease.acquire().is_err());
    drop(guard);
    let guard2 = lease.acquire().unwrap();
    drop(guard2);

    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let state = "expected-state-42-sec07-valid-state";
    let cb_server = oauth_flow::LoopbackCallbackServer::bind(
        oauth_flow::Provider::Google,
        oauth_flow::Purpose::Imap,
        state.to_owned(),
    )?;
    let cb_port = cb_server.port;
    let redirect = cb_server.redirect_uri();
    assert_eq!(
        oauth_flow::redirect_uri(
            cb_port,
            oauth_flow::Provider::Google,
            oauth_flow::Purpose::Imap
        )
        .as_deref(),
        Some(redirect.as_str())
    );
    let auth_url = oauth_flow::build_authorize_url(&oauth_flow::AuthorizeUrlRequest {
        base_authorize_url: &format!("http://127.0.0.1:{}/authorize", input.token_port),
        provider: oauth_flow::Provider::Google,
        purpose: oauth_flow::Purpose::Imap,
        client_id: "cid-1.apps.googleusercontent.com",
        redirect_uri: &redirect,
        state,
        verifier,
        login_hint: None,
    })?;
    assert!(auth_url.contains("code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
    assert!(auth_url.contains("code_challenge_method=S256"));

    println!("READY {cb_port}");
    std::io::stdout().flush()?;

    let cb = cb_server.wait_for_code(Duration::from_secs(5))?;
    let grant = oauth_flow::exchange_loopback(&oauth_flow::TokenExchangeRequest {
        port: input.token_port,
        provider: oauth_flow::Provider::Google,
        purpose: oauth_flow::Purpose::Imap,
        client_id: "cid-1.apps.googleusercontent.com",
        client_secret: None,
        code: &cb.code,
        redirect_uri: &redirect,
        verifier,
        now_ms: 1_000,
    })?;
    let retained = oauth_flow::refresh_loopback(
        input.token_port,
        oauth_flow::Provider::Google,
        &grant,
        "cid-1.apps.googleusercontent.com",
        None,
        2_000,
    )?;
    let leaked_err = oauth_flow::refresh_loopback(
        input.token_port,
        oauth_flow::Provider::Google,
        &retained,
        "cid-1.apps.googleusercontent.com",
        None,
        3_000,
    )
    .unwrap_err();
    let leaked_rendered = format!("{leaked_err} | {leaked_err:?}");
    let grant_debug = format!("{grant:?}");
    assert!(!grant_debug.contains(&grant.access_token));
    assert!(!grant_debug.contains(&grant.refresh_token));
    assert!(!redacted_diag::contains_secret_material(&leaked_rendered));
    assert!(!leaked_rendered.contains("ya29."));

    let mut imap_retry = oauth_flow::ImapLoginRetry::default();
    let first_retry = imap_retry.on_login_rejected(true);
    let second_retry = imap_retry.on_login_rejected(true);

    serde_json::to_writer(
        std::io::stdout().lock(),
        &json!({
            "callbackCode": cb.code,
            "ignoredNoiseCount": cb.ignored_noise_count,
            "exchangedAccess": grant.access_token,
            "exchangedRefresh": grant.refresh_token,
            "retainedRefresh": retained.refresh_token,
            "refreshedAccess": retained.access_token,
            "needsRefreshEarly": retained.needs_refresh(2_000 + 3_550_000),
            "needsRefreshFresh": retained.needs_refresh(2_000),
            "redactedErrCode": leaked_err.code,
            "redactedProviderCode": leaked_err.provider_code,
            "redactedHasSecret": redacted_diag::contains_secret_material(&leaked_rendered),
            "imapRetrySequence": [first_retry, second_retry],
        }),
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--sec07-loopback") {
        return run_sec07_loopback();
    }
    let cases: Vec<Case> = serde_json::from_reader(BufReader::new(std::io::stdin().lock()))?;
    let actual = cases.into_iter().map(run).collect::<Result<Vec<_>, _>>()?;
    serde_json::to_writer(std::io::stdout().lock(), &actual)?;
    Ok(())
}
