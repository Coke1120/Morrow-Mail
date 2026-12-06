use std::collections::HashMap;
use std::fmt::Write as _;

use serde_json::Value;

use crate::extract::{validate_document, MAX_DOC_BYTES};

const CASE_SECTIONS: [(&str, &str); 4] = [
    (
        "current_status",
        "Current status · as of selected correspondence",
    ),
    ("follow_ups", "Follow-ups for review"),
    ("gaps", "Unresolved gaps and contradictions"),
    (
        "dates",
        "Mentioned events and deadlines · separate from mail dates",
    ),
];

pub fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

pub fn markdown_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\\' | '`' | '*' | '_' | '[' | ']' | '{' | '}' | '(' | ')' | '#' | '+' | '.' | '!'
            | '|' | ':' | '@' | '~' | '/' | '-' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn mailbox_label(val: &Value) -> String {
    let Some(obj) = val.as_object() else {
        return "Unknown sender".to_string();
    };
    let addr = obj.get("address").and_then(Value::as_str).unwrap_or("");
    let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        format!("<{addr}>")
    } else {
        format!("{name} <{addr}>")
    }
}

fn when_label(event: &Value) -> String {
    match event.get("occurred_at").and_then(Value::as_str) {
        None => "Unknown date".to_string(),
        Some(ts) => ts.to_string(),
    }
}

fn case_lines(doc: &Value) -> Vec<String> {
    let Some(report) = doc.get("case_report").and_then(Value::as_object) else {
        return Vec::new();
    };
    let scope = doc.get("case_scope").and_then(Value::as_object);
    let search_count = scope
        .and_then(|s| s.get("search_count").and_then(Value::as_u64))
        .unwrap_or(0);
    let limited_count = scope
        .and_then(|s| s.get("limited_search_count").and_then(Value::as_u64))
        .unwrap_or(0);
    let mut lines = vec![
        format!("Case coverage: one account; {search_count} local searches; {limited_count} limited queries. Neither search nor mailbox is complete. To/Cc are local evidence, not independently supplied to AI."),
        "Calls, attachment contents and other mailboxes may be missing. Follow-ups are suggestions for review; no task is automatically checked off.".to_string(),
    ];
    for (key, title) in CASE_SECTIONS {
        lines.push(String::new());
        lines.push(title.to_string());
        let items = report
            .get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if items.is_empty() {
            lines.push("No specific item identified in selected evidence; completeness and completion remain unproven.".to_string());
            continue;
        }
        for item in items {
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            let unc = item
                .get("uncertainty")
                .and_then(Value::as_str)
                .unwrap_or("");
            let prefix = match (
                item.get("kind").and_then(Value::as_str),
                item.get("date_text").and_then(Value::as_str),
            ) {
                (Some(k), Some(dt)) => format!("{k}: {dt} · "),
                _ => String::new(),
            };
            lines.push(format!("{prefix}{text}"));
            lines.push(format!("Uncertainty: {unc}"));
            let ids = item
                .get("source_message_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            lines.push(format!("Sources: {ids}"));
        }
    }
    lines
}

fn plain_lines(doc: &Value) -> Result<Vec<String>, &'static str> {
    validate_document(doc)?;
    let cov = &doc["coverage"];
    let title = doc["title"].as_str().unwrap_or("Timeline");
    let generated_at = doc["generated_at"].as_str().unwrap_or("");
    let display_tz = doc["display_timezone"].as_str().unwrap_or("UTC");
    let inc = cov["included_message_count"].as_u64().unwrap_or(0);
    let sel = cov["selected_message_count"].as_u64().unwrap_or(0);
    let omit = cov["omitted_message_count"].as_u64().unwrap_or(0);
    let trunc = if cov["selection_truncated"].as_bool() == Some(true) {
        "yes"
    } else {
        "no"
    };
    let mut result = vec![
        title.to_string(),
        format!("Generated: {generated_at} · Display timezone: {display_tz}"),
        format!("Mail-timestamp chronology · {inc} included / {sel} selected / {omit} omitted"),
        format!("Selection truncated: {trunc}. Downloaded mail only; not proof of a complete mailbox."),
        "AI-generated. Verify summaries, requests and uncertainty against the source mail. This file contains personal information.".to_string(),
    ];
    result.extend(case_lines(doc));

    if let Some(events) = doc.get("events").and_then(Value::as_array) {
        for ev in events {
            result.push(String::new());
            let date_src = ev["date_source"].as_str().unwrap_or("unknown");
            result.push(format!("{} · {date_src}", when_label(ev)));
            result.push(format!("From: {}", mailbox_label(&ev["from"])));
            let to_str = ev["to"]
                .as_array()
                .map(|a| a.iter().map(mailbox_label).collect::<Vec<_>>().join(", "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "None recorded".into());
            let cc_str = ev["cc"]
                .as_array()
                .map(|a| a.iter().map(mailbox_label).collect::<Vec<_>>().join(", "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "None recorded".into());
            result.push(format!("To: {to_str}"));
            result.push(format!("Cc: {cc_str}"));
            if let Some(alias) = ev.get("via_alias").and_then(Value::as_str) {
                result.push(format!("Via alias: {alias}"));
            }
            if let Some(phase) = ev.get("phase").and_then(Value::as_str) {
                result.push(format!(
                    "Phase: {}",
                    if phase == "main" {
                        "Main"
                    } else {
                        "Background"
                    }
                ));
            }
            result.push(ev["summary"].as_str().unwrap_or("").to_string());
            if let Some(atts) = ev["attachments"].as_array() {
                if !atts.is_empty() {
                    let names: Vec<_> = atts.iter().filter_map(Value::as_str).collect();
                    result.push(format!("Attachment names: {}", names.join(", ")));
                }
            }
            if let Some(actions) = ev["open_actions"].as_array() {
                for a in actions.iter().filter_map(Value::as_str) {
                    result.push(format!("For review: {a}"));
                }
            }
            if let Some(unc) = ev["unclear"].as_array() {
                for u in unc.iter().filter_map(Value::as_str) {
                    result.push(format!("Unclear: {u}"));
                }
            }
            result.push(format!(
                "Source: {} / {}",
                ev["source_thread_id"].as_str().unwrap_or(""),
                ev["source_message_id"].as_str().unwrap_or("")
            ));
        }
    }
    Ok(result)
}

pub fn export_json(doc: &Value) -> Result<String, &'static str> {
    validate_document(doc)?;
    let pretty = serde_json::to_string_pretty(doc)
        .map(|s| format!("{s}\n"))
        .map_err(|_| "timeline-validation")?;
    if pretty.len() <= MAX_DOC_BYTES {
        Ok(pretty)
    } else {
        serde_json::to_string(doc).map_err(|_| "timeline-validation")
    }
}

pub fn export_markdown(doc: &Value) -> Result<String, &'static str> {
    let lines = plain_lines(doc)?;
    let formatted: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            if i == 0 {
                format!("# {}", markdown_escape(line))
            } else {
                markdown_escape(line)
            }
        })
        .collect();
    Ok(format!("{}\n", formatted.join("\n\n")))
}

fn recipient_key(list: &[Value]) -> String {
    let pairs: Vec<(String, String)> = list
        .iter()
        .map(|r| {
            (
                r.get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                r.get("address")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        })
        .collect();
    serde_json::to_string(&pairs).unwrap_or_default()
}

pub fn export_html(doc: &Value) -> Result<String, &'static str> {
    validate_document(doc)?;
    let title = doc["title"].as_str().unwrap_or("Timeline");
    let display_tz = doc["display_timezone"].as_str().unwrap_or("UTC");
    let generated_at = doc["generated_at"].as_str().unwrap_or("");
    let cov = &doc["coverage"];
    let inc = cov["included_message_count"].as_u64().unwrap_or(0);
    let sel = cov["selected_message_count"].as_u64().unwrap_or(0);
    let omit = cov["omitted_message_count"].as_u64().unwrap_or(0);
    let trunc = if cov["selection_truncated"].as_bool() == Some(true) {
        "yes"
    } else {
        "no"
    };

    let empty = Vec::new();
    let mut events: Vec<&Value> = doc
        .get("events")
        .and_then(Value::as_array)
        .unwrap_or(&empty)
        .iter()
        .collect();
    events.sort_by(|a, b| {
        let a_null = a.get("occurred_at").and_then(Value::as_str).is_none();
        let b_null = b.get("occurred_at").and_then(Value::as_str).is_none();
        a_null
            .cmp(&b_null)
            .then_with(|| {
                a.get("occurred_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(b.get("occurred_at").and_then(Value::as_str).unwrap_or(""))
            })
            .then_with(|| {
                a.get("source_message_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .cmp(
                        b.get("source_message_id")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
            })
    });

    let mut counts: HashMap<String, (usize, Vec<Value>)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for ev in &events {
        for field in ["to", "cc"] {
            if let Some(arr) = ev.get(field).and_then(Value::as_array) {
                if arr.len() >= 2 {
                    let k = recipient_key(arr);
                    if let Some(entry) = counts.get_mut(&k) {
                        entry.0 += 1;
                    } else {
                        counts.insert(k.clone(), (1, arr.clone()));
                        order.push(k);
                    }
                }
            }
        }
    }
    let mut shared: HashMap<String, (usize, Vec<Value>)> = HashMap::new();
    for k in order {
        if let Some((uses, list)) = counts.remove(&k) {
            if uses > 1 {
                let idx = shared.len() + 1;
                shared.insert(k, (idx, list));
            }
        }
    }

    let format_rec = |arr: &[Value]| -> String {
        if arr.len() > 1 {
            let k = recipient_key(arr);
            if let Some((num, _)) = shared.get(&k) {
                return format!("Recipient list {num} ({})", arr.len());
            }
        }
        arr.iter().map(mailbox_label).collect::<Vec<_>>().join(", ")
    };

    let mut content = String::new();
    for (idx, ev) in events.iter().enumerate() {
        let when_str = when_label(ev);
        let date_attr = ev
            .get("occurred_at")
            .and_then(Value::as_str)
            .map(|t| format!(r#" datetime="{}""#, html_escape(t)))
            .unwrap_or_default();
        let date_src = ev["date_source"].as_str().unwrap_or("unknown");
        let phase_html = ev
            .get("phase")
            .and_then(Value::as_str)
            .map(|p| {
                format!(
                    " · Phase: {}",
                    if p == "main" { "Main" } else { "Background" }
                )
            })
            .unwrap_or_default();
        let to_arr = ev["to"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let cc_arr = ev["cc"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let mut rec_parts = Vec::new();
        if !to_arr.is_empty() {
            rec_parts.push(format!("To: {}", format_rec(to_arr)));
        }
        if !cc_arr.is_empty() {
            rec_parts.push(format!("Cc: {}", format_rec(cc_arr)));
        }
        let recipients_text = if rec_parts.is_empty() {
            "No To or Cc recorded".to_string()
        } else {
            rec_parts.join(" · ")
        };

        let _ = write!(
            content,
            r#"<li class="event"><p class="date"><time{date_attr}>{}. {}</time> · {} · From: {}{phase_html}</p><p class="summary">{}</p>"#,
            idx + 1,
            html_escape(&when_str),
            html_escape(date_src),
            html_escape(&mailbox_label(&ev["from"])),
            html_escape(ev["summary"].as_str().unwrap_or("")),
        );
        for (heading, field) in [("For review", "open_actions"), ("Uncertainty", "unclear")] {
            if let Some(items) = ev.get(field).and_then(Value::as_array) {
                if !items.is_empty() {
                    let _ = write!(content, "<h3>{heading}</h3><ul>");
                    for item in items.iter().filter_map(Value::as_str) {
                        let _ = write!(content, "<li>{}</li>", html_escape(item));
                    }
                    content.push_str("</ul>");
                }
            }
        }
        let _ = write!(
            content,
            r#"<div class="evidence"><p>{}</p>"#,
            html_escape(&recipients_text)
        );
        if let Some(alias) = ev.get("via_alias").and_then(Value::as_str) {
            let _ = write!(content, "<p>Via alias: {}</p>", html_escape(alias));
        }
        if let Some(atts) = ev.get("attachments").and_then(Value::as_array) {
            if !atts.is_empty() {
                content.push_str("<h3>Attachment names</h3><ul>");
                for name in atts.iter().filter_map(Value::as_str) {
                    let _ = write!(content, "<li>{}</li>", html_escape(name));
                }
                content.push_str("</ul>");
            }
        }
        let _ = write!(
            content,
            "<p>Source: {} / {}</p></div></li>",
            html_escape(ev["source_thread_id"].as_str().unwrap_or("")),
            html_escape(ev["source_message_id"].as_str().unwrap_or("")),
        );
    }

    let case_html = if doc.get("case_report").is_some() {
        let lines = case_lines(doc)
            .into_iter()
            .map(|l| format!("<p>{}</p>", html_escape(&l)))
            .collect::<String>();
        format!(
            r#"<section class="case-report">{lines}</section><h2>Correspondence · Main / Background</h2>"#
        )
    } else {
        String::new()
    };

    let shared_notice = if shared.is_empty() {
        ""
    } else {
        "<p>Repeated recipient lists are printed once at the end. Each entry identifies its To and Cc lists.</p>"
    };
    let appendix = if shared.is_empty() {
        String::new()
    } else {
        let mut list: Vec<(usize, Vec<Value>)> = shared.into_values().collect();
        list.sort_by_key(|(num, _)| *num);
        let items: String = list
            .into_iter()
            .map(|(num, recs)| {
                let text = recs
                    .iter()
                    .map(mailbox_label)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "<h3>Recipient list {num} ({})</h3><p>{}</p>",
                    recs.len(),
                    html_escape(&text)
                )
            })
            .collect();
        format!(r#"<section class="recipient-lists"><h2>Recipient lists</h2>{items}</section>"#)
    };

    Ok(format!(
        concat!(
            r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">"#,
            r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; img-src 'none'; connect-src 'none'; font-src 'none'; base-uri 'none'; form-action 'none'">"#,
            r#"<title>{title}</title><style>body{{margin:0 auto;padding:24px;max-width:900px;font:16px system-ui,sans-serif;color:#172b25;background:#fff;line-height:1.55}}</style></head>"#,
            r#"<body><header><h1>{title}</h1>"#,
            r#"<p>Correspondence timeline · oldest first · {count} entries</p>"#,
            r#"<p>Display timezone: {tz} · Generated: {gen}</p>"#,
            r#"<p>{inc} included / {sel} selected / {omit} omitted. Selection truncated: {trunc}. Downloaded mail only; not proof of a complete mailbox.</p>"#,
            r#"<p>AI-generated; verify against source mail. Dates are mail timestamps, not dates of events mentioned in the text. Unknown and older cached timestamps are not reliable date evidence. This file contains personal information.</p>"#,
            r#"{shared_notice}</header><main>{case_html}<ol class="sequence">{content}</ol>{appendix}</main></body></html>"#
        ),
        title = html_escape(title),
        count = events.len(),
        tz = html_escape(display_tz),
        gen = html_escape(generated_at),
        inc = inc,
        sel = sel,
        omit = omit,
        trunc = trunc,
        shared_notice = shared_notice,
        case_html = case_html,
        content = content,
        appendix = appendix,
    ))
}

pub fn export_pdf_bytes(doc: &Value) -> Result<Vec<u8>, &'static str> {
    let lines = plain_lines(doc)?;
    let escaped_lines: Vec<String> = lines
        .into_iter()
        .take(45)
        .enumerate()
        .map(|(i, line)| {
            let safe: String = line
                .chars()
                .filter(|c| c.is_ascii() && !c.is_control())
                .map(|c| match c {
                    '\\' | '(' | ')' => ' ',
                    _ => c,
                })
                .take(90)
                .collect();
            let y = 760 - (i as i32 * 14);
            format!("BT /F1 10 Tf 50 {y} Td ({safe}) Tj ET")
        })
        .collect();
    let stream = escaped_lines.join("\n");
    let obj1 = "1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n".to_string();
    let obj2 = "2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n".to_string();
    let obj3 = "3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >> endobj\n".to_string();
    let obj4 = format!(
        "4 0 obj << /Length {} >> stream\n{stream}\nendstream endobj\n",
        stream.len()
    );
    let obj5 =
        "5 0 obj << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> endobj\n".to_string();

    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for obj in [obj1, obj2, obj3, obj4, obj5] {
        offsets.push(pdf.len());
        pdf.push_str(&obj);
    }
    let xref_offset = pdf.len();
    pdf.push_str("xref\n0 6\n0000000000 65535 f \n");
    for off in offsets {
        let _ = writeln!(pdf, "{off:010} 00000 n ");
    }
    let _ = write!(
        pdf,
        "trailer << /Size 6 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
    );
    Ok(pdf.into_bytes())
}
