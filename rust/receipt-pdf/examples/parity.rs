//! JSON fixture transport for the Node differential check. Never pass live keys.
use morrow_receipt_pdf::{
    document::{receipt_html, Email, HtmlEvent},
    local_link, preview,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, io};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Fixture {
    Document {
        email: Email,
        presentation: String,
        events: Vec<HtmlEvent>,
    },
    Link {
        url: Option<String>,
    },
    LinkPayload {
        plaintext: Vec<u8>,
        current: Option<String>,
    },
    PreviewContract,
    PreviewRequest {
        method: String,
        url: String,
        resource_type: String,
        allow_document: bool,
    },
    PreviewFrame {
        active: bool,
        same_sender: bool,
        same_main_frame: bool,
        url: String,
    },
    PreviewSize {
        len: usize,
    },
}

fn evaluate(fixture: Fixture) -> Value {
    match fixture {
        Fixture::Document {
            email,
            presentation,
            events,
        } => match receipt_html(&email, &presentation, |_| events) {
            Ok(html) => json!({ "html": html }),
            Err(error) => json!({ "error": error.to_string() }),
        },
        Fixture::Link { url } => {
            json!(url.as_deref().and_then(local_link::parse).map(|envelope| {
                let (nonce, tag, ciphertext) = envelope.parts();
                json!([nonce, tag, ciphertext])
            }))
        }
        Fixture::LinkPayload { plaintext, current } => {
            let mut proof_request = None;
            let target =
                local_link::resolve_authenticated(&plaintext, |account, message, metadata| {
                    proof_request = Some(json!([account, message, metadata]));
                    current
                });
            json!({ "target": target, "proofRequest": proof_request })
        }
        Fixture::PreviewContract => json!({
            "url": preview::URL,
            "options": preview::WINDOW_OPTIONS,
            "methods": preview::preload_methods().collect::<BTreeMap<_, _>>(),
        }),
        Fixture::PreviewRequest {
            method,
            url,
            resource_type,
            allow_document,
        } => json!({
            "asset": preview::asset(&url),
            "allowed": preview::allows_request(&method, &url, &resource_type, allow_document),
        }),
        Fixture::PreviewFrame {
            active,
            same_sender,
            same_main_frame,
            url,
        } => {
            json!(preview::trusted_frame(
                active,
                same_sender,
                same_main_frame,
                &url
            ))
        }
        Fixture::PreviewSize { len } => json!(preview::accepts_pdf_size(len)),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fixtures: Vec<Fixture> = serde_json::from_reader(io::stdin().lock())?;
    let results: Vec<_> = fixtures.into_iter().map(evaluate).collect();
    serde_json::to_writer(io::stdout().lock(), &results)?;
    Ok(())
}
