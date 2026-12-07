use morrow_mail_client::oauth_flow::{Provider, ResourceTarget, StoredOAuthGrant};
use morrow_mail_client::redacted_diag::{RedactedError, SafeErrorCode, SafeOp};
use morrow_mail_engine::{actions, credential_commit, discovery, idle, provider, queue};
use serde::Deserialize;
use serde_json::{json, value::RawValue, Value};
use std::{
    collections::{BTreeMap, HashMap},
    io,
};

#[derive(Deserialize)]
struct Xml {
    url: String,
    body: String,
}

#[derive(Default, Deserialize)]
struct Lookup {
    #[serde(default)]
    mx: Vec<discovery::Mx>,
    #[serde(default)]
    xml: BTreeMap<String, Xml>,
    #[serde(default)]
    srv: BTreeMap<String, Vec<discovery::Srv>>,
    #[serde(skip)]
    calls: Vec<Value>,
}

impl discovery::Lookup for Lookup {
    fn mx(&mut self, domain: &str, timeout: u64) -> Vec<discovery::Mx> {
        self.calls.push(json!(["mx", domain, timeout]));
        std::mem::take(&mut self.mx)
    }

    fn xml(&mut self, url: &str, timeout: u64) -> Option<(String, String)> {
        self.calls.push(json!(["xml", url, timeout]));
        self.xml.remove(url).map(|xml| (xml.url, xml.body))
    }

    fn srv(&mut self, name: &str, timeout: u64) -> Vec<discovery::Srv> {
        self.calls.push(json!(["srv", name, timeout]));
        self.srv.remove(name).unwrap_or_default()
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
enum Step {
    Enqueue {
        epoch: u64,
        background: bool,
        key: Option<String>,
        aborted: bool,
    },
    Cancel {
        id: u64,
    },
    Reserve,
    Start {
        id: u64,
        epoch: u64,
    },
    Finish {
        id: u64,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", tag = "op")]
enum Case {
    Discovery {
        email: String,
        lookup: Lookup,
    },
    Idle {
        disconnects: usize,
    },
    Provider {
        method: String,
        redirect: String,
        headers: BTreeMap<String, String>,
        body: Option<String>,
        statuses: Vec<u16>,
    },
    Folders {
        paths: Vec<String>,
        active: String,
        cursor: i64,
        visited: Vec<String>,
        find: String,
    },
    Queue {
        steps: Vec<Step>,
    },
    Action {
        exists: bool,
        newer: bool,
        issued: bool,
        failed: bool,
    },
}

fn run(case: Case) -> Value {
    match case {
        Case::Discovery { email, mut lookup } => {
            let result = discovery::discover(&email, &mut lookup);
            json!({ "result": result, "calls": lookup.calls })
        }
        Case::Idle { disconnects } => {
            let mut session = idle::Session::default();
            let delays: Vec<_> = (0..disconnects)
                .map(|_| {
                    session.start_idle();
                    assert_eq!(session.idle_finished(true, 0, 0), idle::Outcome::Closed);
                    session.retry_delay(true, false, false, false).unwrap()
                })
                .collect();
            let heartbeat = session.start_idle();
            session.request_renewal();
            assert_eq!(
                session.idle_finished(false, 0, heartbeat),
                idle::Outcome::Renew
            );
            let after = session.retry_delay(true, false, false, false).unwrap();
            json!({ "delays": delays, "heartbeat": heartbeat, "after": after })
        }
        Case::Provider {
            method,
            redirect,
            headers,
            body,
            statuses,
        } => {
            let body = body.map(|json| RawValue::from_string(json).unwrap());
            let mut retry = provider::Retry::default();
            let mut requests = Vec::new();
            for status in statuses {
                let credential = if requests.is_empty() {
                    "synthetic-v1"
                } else {
                    "synthetic-v2"
                };
                let request =
                    provider::request(&method, &redirect, &headers, credential, body.as_deref());
                requests.push(json!({
                    "method": request.method,
                    "redirect": request.redirect,
                    "timeout": request.timeout_ms,
                    "headers": request.headers,
                    "body": request.body,
                }));
                if !retry.refresh_after(request.method, true, status) {
                    break;
                }
            }
            json!(requests)
        }
        Case::Folders {
            paths,
            active,
            cursor,
            visited,
            find,
        } => {
            let paths: Vec<_> = paths.iter().map(String::as_str).collect();
            let visited: Vec<_> = visited.iter().map(String::as_str).collect();
            json!(queue::folders(&paths, &active, cursor, &visited, &find))
        }
        Case::Queue { steps } => {
            let mut lane = queue::Lane::default();
            Value::Array(
                steps
                    .into_iter()
                    .map(|step| match step {
                        Step::Enqueue {
                            epoch,
                            background,
                            key,
                            aborted,
                        } => json!(lane.enqueue(epoch, background, key, aborted)),
                        Step::Cancel { id } => json!(lane.cancel(id)),
                        Step::Reserve => json!(lane.reserve()),
                        Step::Start { id, epoch } => json!(lane.start(id, epoch)),
                        Step::Finish { id } => json!(lane.finish(id)),
                    })
                    .collect(),
            )
        }
        Case::Action {
            exists,
            newer,
            issued,
            failed,
        } => json!(actions::after_publish(exists, newer, issued, failed)),
    }
}

#[derive(Default)]
struct MemoryStores {
    grants: HashMap<String, StoredOAuthGrant>,
    accounts: HashMap<String, credential_commit::AccountIdentity>,
    fail_sqlite: bool,
    fail_delete: bool,
}

impl credential_commit::SecretCommitStore for MemoryStores {
    fn read_grant(&self, slot_id: &str) -> Result<Option<StoredOAuthGrant>, RedactedError> {
        Ok(self.grants.get(slot_id).cloned())
    }

    fn write_grant(
        &mut self,
        slot_id: &str,
        grant: &StoredOAuthGrant,
    ) -> Result<(), RedactedError> {
        self.grants.insert(slot_id.to_owned(), grant.clone());
        Ok(())
    }

    fn delete_grant(&mut self, slot_id: &str) -> Result<(), RedactedError> {
        if self.fail_delete {
            return Err(RedactedError::new(
                SafeErrorCode::SecureStorageWrite,
                SafeOp::CredentialStore,
            ));
        }
        self.grants.remove(slot_id);
        Ok(())
    }
}

impl credential_commit::SqliteAccountStore for MemoryStores {
    fn current_identity(&self, account_id: &str) -> Option<credential_commit::AccountIdentity> {
        self.accounts.get(account_id).cloned()
    }

    fn commit_transition(
        &mut self,
        account_id: &str,
        expected_incarnation: u64,
        new_login_type: credential_commit::LoginType,
        new_google_client_id: Option<&str>,
    ) -> Result<credential_commit::AccountIdentity, RedactedError> {
        if self.fail_sqlite {
            return Err(RedactedError::new(
                SafeErrorCode::Conflict,
                SafeOp::CredentialStore,
            ));
        }
        let entry = self
            .accounts
            .get_mut(account_id)
            .filter(|acct| acct.incarnation == expected_incarnation)
            .ok_or_else(|| {
                RedactedError::new(SafeErrorCode::AccountRemoved, SafeOp::CredentialStore)
            })?;
        entry.login_type = new_login_type;
        entry.credential_revision += 1;
        entry.google_client_id = new_google_client_id.map(str::to_owned);
        Ok(entry.clone())
    }
}

fn run_sec07_loopback() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Input {
        token_port: u16,
        api_port: u16,
    }
    let input: Input = serde_json::from_reader(io::stdin().lock())?;

    let mut reads = credential_commit::InFlightCredentialReads::default();
    assert_eq!(reads.cached_count(), 0);
    let key = credential_commit::InFlightKey {
        slot_id: "acct-1".to_owned(),
        incarnation: 1,
        credential_revision: 1,
    };
    let leader = reads.begin_or_join(key.clone());
    assert!(matches!(leader, credential_commit::ReadJoin::Leader(_)));
    assert!(matches!(
        reads.begin_or_join(key.clone()),
        credential_commit::ReadJoin::Coalesced(_)
    ));
    reads.invalidate_slot("acct-1");
    assert_eq!(reads.cached_count(), 0);

    assert_eq!(
        credential_commit::verify_profile_email("owner@example.test", "other@example.test")
            .unwrap_err()
            .code,
        SafeErrorCode::Conflict
    );

    let identity = credential_commit::AccountIdentity {
        account_id: "acct-1".to_owned(),
        incarnation: 1,
        login_type: credential_commit::LoginType::OAuthGoogle,
        credential_revision: 1,
        google_client_id: Some("cid-1.apps.googleusercontent.com".to_owned()),
        email: "owner@example.test".to_owned(),
    };
    let initial_grant = StoredOAuthGrant {
        access_token: "access-stale".to_owned(),
        refresh_token: "rt-1".to_owned(),
        expires_at_ms: 500_000,
        granted_scopes: "https://www.googleapis.com/auth/gmail.modify".to_owned(),
        google_client_id: Some("cid-1.apps.googleusercontent.com".to_owned()),
    };

    let mut comp_secrets = MemoryStores::default();
    let mut comp_sqlite = MemoryStores {
        fail_sqlite: true,
        ..MemoryStores::default()
    };
    comp_sqlite
        .accounts
        .insert("acct-1".to_owned(), identity.clone());
    let comp = credential_commit::commit_with_compensation(
        &mut comp_secrets,
        &mut comp_sqlite,
        &mut reads,
        &identity,
        "acct-1",
        &initial_grant,
        credential_commit::LoginType::OAuthGoogle,
    );
    let compensated_ok = matches!(comp, credential_commit::CommitResult::Compensated { .. })
        && comp_secrets.grants.is_empty();

    let mut double_fail_secrets = MemoryStores {
        fail_delete: true,
        ..MemoryStores::default()
    };
    let double_fail = credential_commit::commit_with_compensation(
        &mut double_fail_secrets,
        &mut comp_sqlite,
        &mut reads,
        &identity,
        "acct-1",
        &initial_grant,
        credential_commit::LoginType::OAuthGoogle,
    );
    let uncertain_ok = matches!(
        double_fail,
        credential_commit::CommitResult::UncertainReconnectRequired { .. }
    );

    let mut live_secrets = MemoryStores::default();
    let mut live_sqlite = MemoryStores::default();
    live_secrets
        .grants
        .insert("acct-1".to_owned(), initial_grant);
    live_sqlite
        .accounts
        .insert("acct-1".to_owned(), identity.clone());

    let ctx = credential_commit::GuardedHttpContext {
        provider: Provider::Google,
        target: ResourceTarget::GoogleMail,
        slot_id: "acct-1",
        pinned: &identity,
        configured_google_client_id: Some("cid-1.apps.googleusercontent.com"),
        microsoft_client_id: "ms-cid",
        google_client_secret: None,
        token_port: input.token_port,
        api_port: input.api_port,
        now_ms: 10_000,
    };

    let get_resp = credential_commit::execute_http_with_guarded_token(
        &mut live_secrets,
        &live_sqlite,
        &ctx,
        "GET",
        "/gmail/messages",
        None,
    )?;
    let persisted_after_get = live_secrets
        .grants
        .get("acct-1")
        .map(|g| g.access_token.clone())
        .unwrap_or_default();

    let post_401 = credential_commit::execute_http_with_guarded_token(
        &mut live_secrets,
        &live_sqlite,
        &ctx,
        "POST",
        "/gmail/send",
        Some("{\"raw\":\"a\"}"),
    )
    .unwrap_err();
    let post_503 = credential_commit::execute_http_with_guarded_token(
        &mut live_secrets,
        &live_sqlite,
        &ctx,
        "POST",
        "/gmail/send",
        Some("{\"raw\":\"b\"}"),
    )
    .unwrap_err();

    live_sqlite.accounts.get_mut("acct-1").unwrap().incarnation = 2;
    let stale_incarnation = credential_commit::execute_http_with_guarded_token(
        &mut live_secrets,
        &live_sqlite,
        &ctx,
        "GET",
        "/gmail/messages",
        None,
    )
    .unwrap_err();

    serde_json::to_writer(
        io::stdout().lock(),
        &json!({
            "compensatedOk": compensated_ok,
            "uncertainOk": uncertain_ok,
            "getStatus": get_resp.status,
            "getBody": get_resp.body,
            "persistedAccessToken": persisted_after_get,
            "post401Code": post_401.code,
            "post503Code": post_503.code,
            "staleIncarnationCode": stale_incarnation.code,
        }),
    )?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("--sec07-loopback") {
        return run_sec07_loopback();
    }
    let cases: Vec<Case> = serde_json::from_reader(io::stdin().lock())?;
    let answers: Vec<_> = cases.into_iter().map(run).collect();
    serde_json::to_writer(io::stdout().lock(), &answers)?;
    Ok(())
}
