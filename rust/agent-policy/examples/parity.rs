#![forbid(unsafe_code)]

use morrow_agent_policy::{config, consent, context, persona, provider, refresh, Error};
use serde::Serialize;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::io;

const NONCE: &str = "synthetic-policy-nonce";

fn outcome(result: Result<impl Serialize, Error>) -> Value {
    match result {
        Ok(value) => json!(value),
        Err(error) => json!({"error": error}),
    }
}

fn fixture_error(message: &str, code: Option<&'static str>) -> Error {
    Error {
        message: message.into(),
        code,
    }
}

fn rows(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn snapshot(row: &Value, current: &Value) -> Result<consent::Snapshot, Error> {
    let saved = current.get("saved").unwrap_or(&row["saved"]);
    let account = current.get("account").unwrap_or(&row["account"]);
    let versions = row.get("versions").map_or_else(
        || Ok(consent::ScopeVersions::default()),
        consent::ScopeVersions::parse,
    )?;
    consent::Snapshot::capture(
        consent::target(saved, account, None)?,
        consent::SavedConsent {
            record: current.get("record").unwrap_or(&row["record"]),
            versions,
            nonce: NONCE,
            epoch: row["epoch"].as_u64().unwrap_or_default(),
            blocked: row["blocked"] == true,
        },
        |version| {
            consent::target(
                row.get("legacySaved").unwrap_or(saved),
                account,
                Some(version),
            )
        },
    )
}

fn check_consent(row: &Value) -> Value {
    let reads = Cell::new(0);
    let check_state = |current| {
        reads.set(reads.get() + 1);
        snapshot(row, current)
    };
    let result = (|| {
        let initial = check_state(&Value::Null)?;
        let request = consent::Request::direct(row);
        let permit = consent::acquire(
            &initial,
            request,
            || {
                consent::target(
                    row.get("wanted").unwrap_or(&row["saved"]),
                    &row["account"],
                    None,
                )
            },
            row["aborted"] == true,
            || check_state(&row["current"]),
        )?;
        if let Some(late) = row.get("late") {
            permit.check(late["aborted"] == true, || check_state(late))?;
        }
        Ok(true)
    })();
    json!({"result": outcome(result), "reads": reads.get()})
}

fn client_options(row: &Value) -> Value {
    let captures = Cell::new(0);
    let capture = |field| {
        captures.set(captures.get() + 1);
        row[field].as_str().expect("fixture stamp").to_owned()
    };
    let stamp = (row["operation"] == true)
        .then(|| consent::operation_stamp(None, || capture("initialStamp")));
    let stamp = stamp
        .as_deref()
        .map(|stamp| consent::operation_stamp(Some(stamp), || capture("secondStamp")));
    let request = consent::Request::for_client(
        &row["options"],
        stamp.as_deref(),
        row["backgroundContext"] == true,
    );
    json!({"captures": captures.get(), "scope": request.scope, "stamp": request.stamp, "automatic": request.automatic})
}

fn response_error(row: &Value) -> Value {
    let trace = RefCell::new(Vec::new());
    let checks = Cell::new(0);
    let recheck = || {
        checks.set(checks.get() + 1);
        trace.borrow_mut().push("check");
        if row["staleAt"] == checks.get() {
            return Err(fixture_error(
                "Synthetic settings changed",
                Some("ai-consent-required"),
            ));
        }
        Ok(())
    };
    let result = provider::check_api_completion(
        row["detailed"] == true,
        row["requireComplete"] == true,
        recheck,
        || {
            trace.borrow_mut().push("fetch");
            match row["fetchError"].as_str() {
                Some(message) => Err(fixture_error(message, None)),
                None => Ok(status(row)),
            }
        },
        || {
            trace.borrow_mut().push("json");
            if let Some(message) = row["jsonError"].as_str() {
                Err(fixture_error(message, None))
            } else {
                Ok(row["payload"].clone())
            }
        },
        || {
            trace.borrow_mut().push("text");
            row["text"].as_str().map(str::to_owned)
        },
    );
    let result = match result {
        Ok(()) => json!(true),
        Err(provider::ApiFailure::Policy(error)) => json!({"error": {
            "code": error.code, "message": error.message.encode_utf16().collect::<Vec<_>>(),
        }}),
        Err(provider::ApiFailure::Http(message)) => {
            json!({"error": {"code": null, "message": message}})
        }
    };
    json!({"result": result, "trace": trace.into_inner()})
}

fn status(row: &Value) -> u16 {
    row["status"]
        .as_u64()
        .unwrap_or(200)
        .try_into()
        .expect("fixture HTTP status")
}

fn request_ids(row: &Value) -> provider::RequestIds<'_> {
    provider::RequestIds {
        openai: row["openaiId"].as_str(),
        fallback: row["fallbackId"].as_str(),
    }
}

fn chatgpt_response(row: &Value) -> Value {
    let provider_failure =
        |error: provider::ProviderError| json!({"error": error, "paused": error.pause_usage()});
    if !(200..300).contains(&status(row)) {
        return provider_failure(provider::chatgpt_http_error(
            row.get("payload"),
            status(row),
            request_ids(row),
        ));
    }
    let policy_failure = |error: Error| json!({"error": error, "paused": false});
    let mut stream =
        match provider::Stream::start(row["hasBody"] != false, row["contentType"].as_str()) {
            Ok(stream) => stream,
            Err(error) => return policy_failure(error),
        };
    let mut text = String::new();
    for frame in rows(&row["frames"]) {
        match stream.event(
            frame.as_str().expect("fixture SSE data"),
            status(row),
            request_ids(row),
            row["maxBytes"].as_u64().map(|limit| limit as usize),
            || Ok(()),
        ) {
            Ok(provider::StreamEvent::Continue) => {}
            Ok(provider::StreamEvent::Delta(delta)) => text.push_str(&delta),
            Ok(provider::StreamEvent::Completed) => break,
            Err(provider::StreamFailure::Provider(error)) => return provider_failure(*error),
            Err(provider::StreamFailure::Policy(error)) => return policy_failure(error),
        }
    }
    match stream.finish() {
        Ok(()) => json!({"text": text, "paused": false}),
        Err(error) => policy_failure(error),
    }
}

fn run(row: &Value) -> Value {
    let value = &row["value"];
    match row["op"].as_str().expect("fixture operation") {
        "loadConfig" => {
            let decoded = row["rawFile"].as_str().map(|raw| serde_json::from_str(raw).unwrap_or(Value::Null));
            let config = config::load(decoded.as_ref().unwrap_or(&row["file"]), &row["env"]);
            json!({"public": config.public(), "configured": outcome(config.require_configured().map(|()| true))})
        }
        "saveConfig" => outcome(config::prepare_save(&row["file"], &row["input"], &row["account"]).map(|save| {
            let published = config::load(save.config.host_record(), &row["env"]);
            json!({"public": published.public(), "saved": save.config.public(), "invalidations": u8::from(save.invalidate_chatgpt_requests)})
        })),
        "urls" => outcome(config::completions_url(value).and_then(|completions| {
            Ok(json!({"completions": completions, "models": config::models_url(value)?}))
        })),
        "target" => outcome(consent::target(&row["saved"], &row["account"], row["version"].as_u64().map(|n| n as u8))
            .map(|target| json!({"destination": target.destination(), "fingerprint": target.fingerprint(), "revision": target.connection_revision()}))),
        "configurationChanged" => outcome(consent::configuration_changed(
            consent::target(&row["before"], &row["account"], None),
            consent::target(&row["saved"], &row["account"], None),
        )),
        "snapshot" => outcome(snapshot(row, &Value::Null).map(|state| {
            json!({"automatic": state.background_allowed(), "stamp": state.stamp()})
        })),
        "grant" => outcome(snapshot(row, &Value::Null).and_then(|state| state.check_grant(&row["input"])).map(|()| true)),
        "acquire" => check_consent(row),
        "clientOptions" => client_options(row),
        "profile" => {
            let limits = context::profile_limits(&row["mode"]);
            let sample = context::profile_sample(&row["mode"], rows(&row["sent"]), rows(&row["inbox"]), rows(&row["fallback"]));
            json!({"sample": sample, "limits": limits})
        }
        "prompt" => {
            let prompt = if row["draft"] == true { context::Prompt::Draft } else { context::Prompt::Question };
            outcome(context::prompt_mail(prompt, rows(value)).map(|messages| json!({"messages": messages, "limit": prompt.inbox_limit()})))
        }
        "events" => outcome(context::calendar_events(value)),
        "observation" => outcome(context::reply_observation(value)),
        "writing" => outcome(persona::normalize_writing(value)),
        "quotes" => outcome(persona::normalize_quotes(value)),
        "sections" => outcome(persona::normalize_sections(value)),
        "weakNickname" => outcome(persona::is_weak_nickname(value)),
        "identity" => outcome(persona::merge_identity(&row["prior"], value, &row["emails"])),
        "rewrite" => outcome(persona::rewrite_identity_item(&row["identity"], &row["itemId"], value)),
        "cadence" => outcome(refresh::cadence(row.get("value"), row["loose"] == true)),
        "cooldown" => outcome(refresh::next_due_at(row.get("store"), row.get("value"), |date| row["parsed"][date].as_i64())),
        "providerError" => {
            let error = provider::provider_error(row.get("payload"), row["status"].as_u64().map(|n| n as u16), row["requestId"].as_str());
            json!({"error": error, "paused": error.pause_usage()})
        }
        "chatgpt" => chatgpt_response(row),
        "api" => response_error(row),
        op => panic!("unknown fixture operation {op}"),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let inputs: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    let outputs: Vec<_> = inputs.iter().map(run).collect();
    serde_json::to_writer(io::stdout().lock(), &outputs)?;
    Ok(())
}
