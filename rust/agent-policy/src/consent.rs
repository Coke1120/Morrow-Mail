//! Saved destination binding and admission over host-captured consent state.

use crate::{config, js, Error};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use url::Url;

const SCOPED: &str = "scoped-ai-use-v1";
const BACKGROUND: &str = "ai-background-v1";
const CANCELLED: &str = "AI request cancelled because its settings changed.";

fn denied(message: impl Into<String>) -> Error {
    Error::coded("ai-consent-required", message)
}

fn hash(value: &Value) -> String {
    let mut input = String::new();
    js::write_json(value, &mut input);
    format!("{:x}", Sha256::digest(input))
}

#[derive(Serialize)]
pub struct Destination {
    pub destination: String,
    pub model: Value,
    pub label: String,
    pub ready: bool,
    pub blocker: String,
    pub local: bool,
}

pub struct Target {
    fingerprint: String,
    revision: Value,
    view: Destination,
}

impl Target {
    /// For trusted storage and equality checks. Present `destination` to users.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn destination(&self) -> &Destination {
        &self.view
    }

    pub fn connection_revision(&self) -> &Value {
        &self.revision
    }
}

pub fn target(config: &Value, account: &Value, version: Option<u8>) -> Result<Target, Error> {
    if config.is_null() {
        return Err(Error::new(
            "Cannot read properties of null (reading 'authMode')",
        ));
    }
    let empty = json!("");
    let api_mode = json!("api_key");
    let mut steps = Vec::new();
    let (url, model, registration, key, label, revision) = if config["authMode"] == "chatgpt" {
        if account.is_null() {
            return Err(Error::new(
                "Cannot read properties of null (reading 'activeId')",
            ));
        }
        let registration = js::or(&account["activeId"], &empty);
        let accounts = &account["accounts"];
        if js::truthy(accounts) && !accounts.is_array() {
            return Err(Error::new("(status.accounts || []).find is not a function"));
        }
        let mut label = &empty;
        for row in js::list(accounts) {
            if row.is_null() {
                return Err(Error::new("Cannot read properties of null (reading 'id')"));
            }
            let id_matches = if registration.is_number() {
                row["id"].as_f64() == registration.as_f64()
            } else {
                row.get("id") == Some(registration) && !js::object(registration)
            };
            if id_matches {
                label = &row["label"];
                break;
            }
        }
        let label = if js::truthy(label) {
            js::text(label)?
        } else {
            "no account connected".into()
        };
        if js::truthy(&account["pending"]) {
            steps.push("Finish connecting ChatGPT");
        } else if !js::truthy(&account["connected"]) {
            steps.push("Connect ChatGPT");
        } else if !js::truthy(&account["planEnabled"]) {
            steps.push("Enable ChatGPT plan usage");
        }
        let model = js::or(&config["chatgptModel"], &empty);
        if !js::truthy(model) {
            steps.push(if steps.is_empty() {
                "Save a ChatGPT model"
            } else {
                "save a ChatGPT model"
            });
        }
        (
            Url::parse("https://api.openai.com/v1/responses").expect("constant URL"),
            model,
            registration,
            &empty,
            format!("OpenAI · ChatGPT · {label}"),
            account
                .get("connectionRevision")
                .filter(|revision| !revision.is_null())
                .cloned()
                .unwrap_or(json!(0)),
        )
    } else {
        let url = Url::parse(&config::completions_url(&config["baseUrl"])?)
            .map_err(|_| Error::coded("ERR_INVALID_URL", "Invalid URL"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some_and(|password| !password.is_empty())
            || url.fragment().is_some_and(|fragment| !fragment.is_empty())
        {
            return Err(denied(
                "Use an HTTP(S) AI endpoint without embedded login credentials or a fragment.",
            ));
        }
        let model = js::or(&config["model"], &empty);
        let key = js::or(&config["apiKey"], &empty);
        if !js::truthy(key) {
            steps.push("Save an API key");
        }
        if !js::truthy(model) {
            steps.push(if steps.is_empty() {
                "Save a model"
            } else {
                "a model"
            });
        }
        let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
        let label = format!("API / custom endpoint · {host}");
        (url, model, &empty, key, label, json!(0))
    };
    let fingerprint = hash(&json!([
        version.map_or(json!(SCOPED), |version| json!(version)),
        js::or(&config["authMode"], &api_mode),
        url.as_str(),
        model,
        registration,
        key
    ]));
    Ok(Target {
        fingerprint,
        revision,
        view: Destination {
            destination: format!(
                "{}{}{}",
                url.origin().ascii_serialization(),
                url.path(),
                if url.query().is_some_and(|query| !query.is_empty()) {
                    " (with query parameters)"
                } else {
                    ""
                },
            ),
            ready: steps.is_empty(),
            blocker: if steps.is_empty() {
                String::new()
            } else {
                format!("{} in Settings → AI.", steps.join(" and "))
            },
            model: model.clone(),
            label,
            local: matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        },
    })
}

/// A previously invalid connection can be replaced by a valid saved target.
pub fn configuration_changed(
    before: Result<Target, Error>,
    after: Result<Target, Error>,
) -> Result<bool, Error> {
    let after = after?;
    Ok(!before.is_ok_and(|before| before.fingerprint == after.fingerprint))
}

#[derive(Clone, Copy)]
pub struct ScopeVersions {
    core: u64,
    background: u64,
}

impl Default for ScopeVersions {
    fn default() -> Self {
        Self {
            core: 1,
            background: 1,
        }
    }
}

impl ScopeVersions {
    pub fn parse(value: &Value) -> Result<Self, Error> {
        fn version(value: &Value) -> Option<u64> {
            let n = value.as_f64()?;
            (n.fract() == 0.0 && (1.0..=9_007_199_254_740_991.0).contains(&n)).then_some(n as u64)
        }
        if value.is_null() {
            return Err(Error::new("Cannot convert undefined or null to object"));
        }
        let invalid = || Error::new("Invalid AI scope versions");
        if value.as_object().map(|map| map.len()) != Some(4)
            || version(&value["timeline"]).is_none()
            || version(&value["case"]).is_none()
        {
            return Err(invalid());
        }
        Ok(Self {
            core: version(&value["core"]).ok_or_else(invalid)?,
            background: version(&value["background"]).ok_or_else(invalid)?,
        })
    }
}

pub struct SavedConsent<'a> {
    pub record: &'a Value,
    pub versions: ScopeVersions,
    pub blocked: bool,
    pub nonce: &'a str,
    pub epoch: u64,
}

pub struct Snapshot {
    target: Target,
    automatic: bool,
    stamp: String,
}

impl Snapshot {
    /// A legacy grant causes a second read of the saved target, only when needed.
    pub fn capture(
        selected: Target,
        saved: SavedConsent<'_>,
        legacy: impl FnOnce(u8) -> Result<Target, Error>,
    ) -> Result<Self, Error> {
        let record = saved.record;
        let scopes = &record["scopes"];
        let mut automatic = false;
        if !saved.blocked && selected.view.ready && record["background"] == true {
            let format = &record["format"];
            if format == BACKGROUND || (format == SCOPED && record["manual"] == true) {
                automatic = record["fingerprint"] == selected.fingerprint
                    && scopes["core"].as_f64() == Some(saved.versions.core as f64)
                    && scopes["background"].as_f64() == Some(saved.versions.background as f64);
            } else if !js::truthy(format)
                && record["manual"] == true
                && saved.versions.core == 1
                && saved.versions.background == 1
            {
                if let Some(version @ (1.0 | 2.0 | 3.0 | 4.0)) = record["version"].as_f64() {
                    automatic = record["fingerprint"] == legacy(version as u8)?.fingerprint;
                }
            }
        }
        let stamp = hash(&json!([
            saved.nonce,
            saved.epoch,
            selected.fingerprint,
            selected.view.ready,
            selected.revision,
            record["id"],
            automatic,
        ]));
        Ok(Self {
            target: selected,
            automatic,
            stamp,
        })
    }

    pub fn stamp(&self) -> &str {
        &self.stamp
    }

    pub fn background_allowed(&self) -> bool {
        self.automatic
    }

    pub fn check_grant(&self, input: &Value) -> Result<(), Error> {
        if input.is_null() {
            return Err(Error::new(
                "Cannot read properties of null (reading 'token')",
            ));
        }
        if input["token"] != self.stamp || !self.target.view.ready {
            return Err(denied(
                "The saved AI connection changed. Reopen AI settings and try again.",
            ));
        }
        if input["background"] != true {
            return Err(denied("Choose automatic processing in AI settings first."));
        }
        Ok(())
    }
}

/// The trusted host captures an operation stamp on an explicit user action or scheduled entry.
pub fn operation_stamp(existing: Option<&str>, capture: impl FnOnce() -> String) -> String {
    existing
        .filter(|stamp| !stamp.is_empty())
        .map_or_else(capture, str::to_owned)
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub scope: Option<&'a str>,
    pub stamp: Option<&'a str>,
    pub automatic: bool,
}

impl<'a> Request<'a> {
    /// Options passed directly to the consent gate.
    pub fn direct(options: &'a Value) -> Self {
        Self {
            scope: options.get("scope").map_or(Some("core"), Value::as_str),
            stamp: options["stamp"].as_str(),
            automatic: js::truthy(&options["background"]),
        }
    }

    pub fn for_client(
        options: &'a Value,
        operation_stamp: Option<&'a str>,
        background_context: bool,
    ) -> Self {
        let scope = &options["consentScope"];
        Self {
            scope: if js::truthy(scope) {
                scope.as_str()
            } else {
                Some("core")
            },
            stamp: options
                .get("consentStamp")
                .filter(|stamp| !stamp.is_null())
                .map_or(operation_stamp, Value::as_str),
            automatic: options["background"] == true || background_context,
        }
    }
}

/// An admitted request can recheck against fresh state without retaining credentials.
#[must_use]
pub struct Permit(String);

/// Match the request against the initial saved snapshot, then perform the first
/// cancellation and freshness check. The caller rechecks the permit after waits.
pub fn acquire(
    initial: &Snapshot,
    request: Request<'_>,
    requested: impl FnOnce() -> Result<Target, Error>,
    aborted: bool,
    current: impl FnOnce() -> Result<Snapshot, Error>,
) -> Result<Permit, Error> {
    if !initial.target.view.ready {
        return Err(denied(&initial.target.view.blocker));
    }
    if request.automatic && !initial.automatic {
        return Err(denied(
            "Background AI is off. Change Automatic processing in Settings → AI to enable it.",
        ));
    }
    if !matches!(request.scope, Some("core" | "timeline" | "case"))
        || (request.automatic && request.scope != Some("core"))
    {
        return Err(denied("This AI action must be started manually."));
    }
    if requested()?.fingerprint != initial.target.fingerprint
        || request.stamp != Some(initial.stamp())
    {
        return Err(denied("The saved AI connection or request changed. Save the connection if needed and start the action again."));
    }
    let permit = Permit(initial.stamp.clone());
    permit.check(aborted, current)?;
    Ok(permit)
}

impl Permit {
    /// Call at each host recheck. Aborted work never reads the saved state again.
    pub fn check(
        &self,
        aborted: bool,
        current: impl FnOnce() -> Result<Snapshot, Error>,
    ) -> Result<(), Error> {
        if aborted || current()?.stamp != self.0 {
            return Err(denied(CANCELLED));
        }
        Ok(())
    }
}
