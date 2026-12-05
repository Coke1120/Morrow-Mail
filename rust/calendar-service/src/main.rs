#![forbid(unsafe_code)]

use morrow_calendar_service as calendar;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};

const MAX_INPUT: u64 = 8 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Request {
    Calendar {
        provider: calendar::Provider,
        item: Value,
    },
    Google {
        item: Value,
        #[serde(default)]
        calendar_id: Value,
    },
    Graph {
        item: Value,
        #[serde(default)]
        calendar_id: Value,
        #[serde(default)]
        dates: Value,
    },
    Write {
        draft: Value,
        #[serde(default)]
        updating: bool,
    },
    CreateBody {
        provider: calendar::Provider,
        draft: Value,
    },
    GoogleBody {
        draft: Value,
    },
    GraphBody {
        draft: Value,
    },
    PageToken {
        value: Value,
    },
    Window {
        start: String,
        end: String,
    },
    ProviderError {
        provider: calendar::Provider,
        status: u16,
        method: String,
        body: Value,
        retry_after: String,
        now_ms: i64,
        #[serde(default)]
        updating: bool,
    },
    ParseIcs {
        input: String,
    },
    BuildIcs {
        events: Vec<calendar::Event>,
    },
    CalDav {
        resource: Value,
    },
    SyncToken {
        value: String,
    },
    Rsvp {
        provider: calendar::Provider,
        response: String,
        target: calendar::Provider,
    },
}

fn emit<T: Serialize>(out: &mut impl Write, value: T) -> serde_json::Result<()> {
    serde_json::to_writer(out, &value)
}

#[derive(Serialize)]
#[serde(untagged)]
enum Outcome<T> {
    Ok(T),
    Error { error: calendar::Error },
}

fn outcome<T>(result: Result<T, calendar::Error>) -> Outcome<T> {
    match result {
        Ok(value) => Outcome::Ok(value),
        Err(error) => Outcome::Error { error },
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut input = io::stdin().lock().take(MAX_INPUT + 1);
    let mut line = String::new();
    while input.read_line(&mut line)? != 0 {
        if input.limit() == 0 {
            return Err("calendar service input exceeds its batch limit".into());
        }
        let request = serde_json::from_str(&line)?;
        match request {
            Request::Calendar { provider, item } => {
                emit(&mut out, calendar::normalize_calendar(provider, &item))
            }
            Request::Google { item, calendar_id } => emit(
                &mut out,
                calendar::normalize_google_event(&item, &calendar_id),
            ),
            Request::Graph {
                item,
                calendar_id,
                dates,
            } => emit(
                &mut out,
                calendar::normalize_graph_event(&item, &calendar_id, &dates),
            ),
            Request::Write { draft, updating } => {
                emit(&mut out, outcome(calendar::write_event(&draft, updating)))
            }
            Request::CreateBody { provider, draft } => emit(
                &mut out,
                outcome(calendar::create_event_body(provider, &draft)),
            ),
            Request::GoogleBody { draft } => emit(&mut out, calendar::google_event_body(&draft)),
            Request::GraphBody { draft } => emit(&mut out, calendar::graph_event_body(&draft)),
            Request::PageToken { value } => emit(&mut out, calendar::page_token(&value)),
            Request::Window { start, end } => emit(&mut out, calendar::month_window(&start, &end)),
            Request::ProviderError {
                provider,
                status,
                method,
                body,
                retry_after,
                now_ms,
                updating,
            } => {
                let error = calendar::provider_error(
                    provider,
                    status,
                    &method,
                    &body,
                    &retry_after,
                    now_ms,
                );
                emit(
                    &mut out,
                    if updating {
                        calendar::update_error(provider, error)
                    } else {
                        error
                    },
                )
            }
            Request::ParseIcs { input } => emit(&mut out, outcome(calendar::parse_ics(&input))),
            Request::BuildIcs { events } => emit(&mut out, outcome(calendar::build_ics(&events))),
            Request::CalDav { resource } => {
                let resource = calendar::CalDavResource::deserialize(&resource)?;
                emit(&mut out, outcome(calendar::caldav_event(&resource)))
            }
            Request::SyncToken { value } => emit(&mut out, calendar::sync_token(&value)),
            Request::Rsvp {
                provider,
                response,
                target,
            } => {
                let result = calendar::Rsvp::parse(provider, &response);
                emit(
                    &mut out,
                    json!({"state":result,"wire":result.and_then(|state| state.wire(target))}),
                )
            }
        }?;
        out.write_all(b"\n")?;
        line.clear();
    }
    out.flush()?;
    Ok(())
}
