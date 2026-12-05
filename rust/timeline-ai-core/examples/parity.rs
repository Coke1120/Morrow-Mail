#![forbid(unsafe_code)]

use std::io::{self, Read};

use morrow_timeline_ai_core::{
    case_evidence, date_evidence, event_period, merge_parts, message_input, sort_events,
    split_text, summary_input, validate_summary, AiContext, Candidate, Event, Mail, Summary,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request<'a> {
    Date {
        date: Option<&'a str>,
        source: Option<&'a str>,
    },
    Events {
        events: Vec<Event>,
    },
    Split {
        text: String,
        limit: usize,
    },
    Merge {
        source: &'a str,
        candidates: Vec<Candidate>,
    },
    Summary {
        mail: Value,
    },
    Validate {
        summary: Value,
        final_part: bool,
    },
    Context {
        first: &'a str,
        second: &'a str,
    },
}

fn result<T: serde::Serialize>(result: Result<T, &'static str>) -> Value {
    match result {
        Ok(value) => json!(value),
        Err(code) => json!({ "error": code }),
    }
}

fn context_state(context: &AiContext<'_>) -> Value {
    json!([context.stamp(), context.is_background()])
}

fn run(request: Request<'_>) -> Value {
    match request {
        Request::Date { date, source } => json!(date_evidence(date, source)),
        Request::Events { mut events } => {
            sort_events(&mut events);
            json!({ "events": events, "evidence": case_evidence(&events), "period": event_period(&events) })
        }
        Request::Split { text, limit } => result(split_text(&text, limit)),
        Request::Merge { source, candidates } => result(merge_parts(source, &candidates)),
        Request::Summary { mail } => {
            let mail: Mail<'_> = Mail::deserialize(&mail).expect("synthetic mail fixture");
            match summary_input(&mail) {
                Ok(plan) => json!({
                    "plan": plan,
                    "request": message_input(&plan.headers, plan.excerpt, &plan.warnings, 1, true),
                }),
                Err(code) => json!({ "error": code }),
            }
        }
        Request::Validate {
            summary,
            final_part,
        } => result(
            serde_json::from_value::<Summary>(summary)
                .map_err(|_| "summary-format")
                .and_then(|summary| validate_summary(summary, final_part)),
        ),
        Request::Context { first, second } => {
            let root = AiContext::default();
            let foreground = root.operation(|| Some(first));
            let background = foreground
                .background()
                .operation(|| panic!("stamp must be inherited"));
            let sibling = root.background().operation(|| Some(second));
            json!([
                context_state(&foreground),
                context_state(&background),
                context_state(&sibling),
                context_state(&foreground),
                context_state(&root),
                context_state(&background.request(Some(second), false)),
            ])
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut input = String::new();
    io::stdin()
        .take(2 * 1024 * 1024)
        .read_to_string(&mut input)?;
    let requests = serde_json::from_str::<Vec<Request<'_>>>(&input)?;
    let outputs: Vec<_> = requests.into_iter().map(run).collect();
    serde_json::to_writer(io::stdout().lock(), &outputs)?;
    Ok(())
}
