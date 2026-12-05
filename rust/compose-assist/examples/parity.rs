#![forbid(unsafe_code)]

use std::io;

use morrow_compose_assist::{draft, menu, summary_input, translate, validate_summary};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

fn outcome(value: Result<impl Serialize, &'static str>) -> Value {
    match value {
        Ok(value) => json!(value),
        Err(error) => json!({ "error": error }),
    }
}

fn read<'a, T: Deserialize<'a>>(value: &'a Value) -> T {
    T::deserialize(value).expect("valid fixture shape")
}

fn units(value: &Value) -> Option<Vec<u16>> {
    if let Some(text) = value.as_str() {
        Some(text.encode_utf16().collect())
    } else {
        Vec::<u16>::deserialize(value)
            .ok()
            .filter(|_| value.is_array())
    }
}

fn menu_state(row: &Value) -> Value {
    let context: menu::MenuContext = read(&row["context"]);
    let target: menu::Target = read(&row["target"]);
    let freshness: menu::Freshness = read(&row["freshness"]);
    let options: menu::Options = read(&row["options"]);
    let captured = context.eligible() && target.eligible();
    let opened = captured && row["aliveAfterCapture"] == true;
    let items = if opened {
        menu::items(&options)
    } else {
        vec![]
    };
    json!({
        "prevented": context.eligible(),
        "opened": opened,
        "current": opened && target.current(&freshness),
        "items": items,
    })
}

fn run(row: &Value) -> Value {
    let text = || units(&row["text"]);
    let typed_text = || {
        row["text"]
            .as_str()
            .map(|text| text.encode_utf16().collect::<Vec<_>>())
    };
    match row["op"].as_str().expect("fixture operation") {
        "language" => outcome(translate::language(row["value"].as_str(), row["loose"] == true)
            .map(|lang| json!({ "code": lang.code(), "label": lang.label(), "instruction": lang.instruction() }))),
        "split" => json!(translate::split_segment(
            &text().unwrap_or_default(),
            row["limit"].as_f64().unwrap_or_default(),
        )),
        "plan" => {
            let nodes: Vec<translate::Node> = read(&row["nodes"]);
            let batches = translate::plan_translate(&nodes);
            json!({ "pieces": batches.iter().flatten().collect::<Vec<_>>(), "batches": batches })
        }
        "assemble" => {
            let ids: Vec<&str> = read(&row["ids"]);
            let events: Vec<translate::NodeText> = read(&row["events"]);
            json!(translate::assemble_translation(read(&row["reqId"]), &ids, &events))
        }
        "selection" => outcome(translate::validate_selection(
            typed_text().as_deref(),
            row["source"].as_str(),
            row["target"].as_str(),
        ).map(|selection| json!({
            "source": selection.source.map_or("auto", translate::Language::code), "target": selection.target.code()
        }))),
        "output" => outcome(translate::validate_output(typed_text().as_deref())),
        "menu" => menu_state(row),
        "summaryInput" => outcome(summary_input(&read(&row["mail"]))),
        "summaryValidate" => outcome(
            Deserialize::deserialize(&row["value"]).map_err(|_| "summary-format")
                .and_then(|summary| validate_summary(summary, row["final"] == true)),
        ),
        "draft" => outcome(
            row["reqId"].as_str().ok_or("invalid-draft-request")
                .and_then(|req_id| draft::draft_request(req_id, &row["body"], read(&row["rules"]))),
        ),
        "draftBlock" => outcome(draft::draft_block_reason(&row["body"]).map(|reason| reason.unwrap_or(""))),
        "escape" => json!(draft::escape_html_chunk(&text().expect("chunk"))),
        op => panic!("unknown fixture operation {op}"),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fixtures: Vec<Value> = serde_json::from_reader(io::stdin().lock())?;
    let answers: Vec<_> = fixtures.iter().map(run).collect();
    serde_json::to_writer(io::stdout().lock(), &answers)?;
    Ok(())
}
