use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{json_size, utf16_len};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceDate {
    Header,
    Received,
    CachedUnknown,
    Unknown,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DateEvidence {
    pub date: Option<String>,
    pub date_source: SourceDate,
}

/// Normalize a cached RFC 3339 mail timestamp with an explicit zone.
/// The date mentioned in the body is never promoted to the chronology.
pub fn date_evidence(date: Option<&str>, source: Option<&str>) -> DateEvidence {
    let parsed = date
        .filter(|date| {
            date.ends_with(['Z', 'z'])
                || matches!(date.as_bytes(), [.., b'+' | b'-', _, _, b':', _, _])
        })
        .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
        .filter(|date| date.timestamp_subsec_nanos() < 1_000_000_000);
    match (parsed, source) {
        (Some(date), source) if source != Some("unknown") => DateEvidence {
            date: Some(
                date.with_timezone(&Utc)
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            ),
            date_source: match source {
                Some("header") => SourceDate::Header,
                Some("received") => SourceDate::Received,
                _ => SourceDate::CachedUnknown,
            },
        },
        _ => DateEvidence {
            date: None,
            date_source: SourceDate::Unknown,
        },
    }
}

/// One event with existing, validated source provenance.
#[derive(Debug, Deserialize, Serialize)]
pub struct Event {
    pub source_message_id: String,
    pub occurred_at: Option<String>,
    pub date_source: SourceDate,
    pub phase: String,
    pub from: Value,
    pub summary: String,
    pub open_actions: Vec<String>,
    pub unclear: Vec<String>,
}

fn event_timestamp(event: &Event) -> Option<i64> {
    DateTime::parse_from_rfc3339(event.occurred_at.as_deref()?)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

/// Order dated events first, with source UUIDs breaking ties.
pub fn sort_events(events: &mut [Event]) {
    events.sort_by_cached_key(|event| {
        (
            event_timestamp(event).map_or((true, 0), |time| (false, time)),
            event.source_message_id.clone(),
        )
    });
}

/// UTC bounds of the dated evidence. Undated events do not extend the period.
pub fn event_period(events: &[Event]) -> Option<[String; 2]> {
    let mut times = events.iter().filter_map(event_timestamp);
    let first = times.next()?;
    let (start, end) = times.fold((first, first), |(start, end), time| {
        (start.min(time), end.max(time))
    });
    let format = |time| {
        DateTime::from_timestamp_millis(time)
            .expect("timestamps came from parsed dates")
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    Some([format(start), format(end)])
}

#[derive(Debug, Serialize)]
pub struct CaseEvidence<'a> {
    pub source_message_ids: [&'a str; 1],
    pub phase: &'a str,
    pub from: &'a Value,
    pub mail_timestamp: Option<&'a str>,
    pub date_source: SourceDate,
    #[serde(flatten)]
    pub content: CaseContent<'a>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseContent<'a> {
    Summary(&'a str),
    RequestForReview(&'a str),
    Uncertainty(&'a str),
}

/// Keep every semantic item separate and attributed to its reviewed source.
pub fn case_evidence(events: &[Event]) -> Vec<CaseEvidence<'_>> {
    events
        .iter()
        .flat_map(|event| {
            std::iter::once(CaseContent::Summary(&event.summary))
                .chain(
                    event
                        .open_actions
                        .iter()
                        .map(|text| CaseContent::RequestForReview(text)),
                )
                .chain(
                    event
                        .unclear
                        .iter()
                        .map(|text| CaseContent::Uncertainty(text)),
                )
                .map(|content| CaseEvidence {
                    source_message_ids: [&event.source_message_id],
                    phase: &event.phase,
                    from: &event.from,
                    mail_timestamp: event.occurred_at.as_deref(),
                    date_source: event.date_source,
                    content,
                })
        })
        .collect()
}

/// Split a JSON-serialized timeline body without breaking Unicode or dropping text.
pub fn split_text(mut text: &str, limit: usize) -> Result<Vec<&str>, &'static str> {
    let mut parts = Vec::new();
    while !text.is_empty() {
        if json_size(&text) <= limit {
            parts.push(text);
            break;
        }
        let end = fitting_prefix(text, |prefix| json_size(&prefix) <= limit);
        if end == 0 {
            return Err("request-bytes");
        }
        let (part, rest) = text.split_at(end);
        parts.push(part);
        text = rest;
    }
    Ok(parts)
}

fn fitting_prefix(text: &str, fits: impl Fn(&str) -> bool) -> usize {
    let boundaries: Vec<_> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect();
    let count = boundaries.partition_point(|&end| fits(&text[..end]));
    let end = boundaries[count.saturating_sub(1)];
    paragraph_end(text, end)
}

pub(crate) fn paragraph_end(text: &str, end: usize) -> usize {
    if end < text.len() {
        let prefix = &text[..end];
        if let Some(newline) = prefix.rfind('\n') {
            if utf16_len(&prefix[..newline]) * 2 >= utf16_len(prefix) {
                return newline + 1;
            }
        }
    }
    end
}

/// A validated model candidate for one numbered part of a captured source.
#[derive(Debug, Deserialize, Serialize)]
pub struct Candidate {
    pub source_token: String,
    pub summary: String,
    pub open_actions: Vec<String>,
    pub unclear: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MergedParts<'a> {
    pub parts: Vec<&'a Candidate>,
    pub summary: String,
    pub open_actions: Vec<&'a str>,
    pub unclear: Vec<&'a str>,
}

/// Order and deduplicate evidence for one source before any model consolidation.
pub fn merge_parts<'a>(
    source_id: &str,
    candidates: &'a [Candidate],
) -> Result<MergedParts<'a>, &'static str> {
    let mut parts: Vec<_> = candidates
        .iter()
        .filter_map(|candidate| {
            let (id, index) = candidate.source_token.rsplit_once(':')?;
            (id == source_id).then_some((index, candidate))
        })
        .map(|(index, candidate)| {
            Ok((
                index.parse::<usize>().map_err(|_| "timeline-references")?,
                candidate,
            ))
        })
        .collect::<Result<_, &str>>()?;
    if parts.is_empty() {
        return Err("timeline-references");
    }
    parts.sort_by_key(|&(index, _)| index);
    let parts: Vec<_> = parts.into_iter().map(|(_, candidate)| candidate).collect();
    let summary = unique(parts.iter().map(|part| part.summary.as_str())).join(" ");
    let open_actions = unique(
        parts
            .iter()
            .flat_map(|part| part.open_actions.iter().map(String::as_str)),
    );
    let unclear = unique(
        parts
            .iter()
            .flat_map(|part| part.unclear.iter().map(String::as_str)),
    );
    Ok(MergedParts {
        parts,
        summary,
        open_actions,
        unclear,
    })
}

fn unique<'a>(items: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    items.filter(|item| seen.insert(*item)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_date_evidence_preserves_rfc3339_boundaries() {
        for input in [
            "2026-12-18T09:30:00Z",
            "2026-12-18t09:30:00Z",
            "2026-12-18T09:30:00+00:00",
            "2026-12-18T17:30:00+08:00",
            "2026-12-18T09:30:00z",
            "2026-12-18t09:30:00z",
        ] {
            let evidence = date_evidence(Some(input), Some("header"));
            assert_eq!(
                evidence.date.as_deref(),
                Some("2026-12-18T09:30:00.000Z"),
                "{input}"
            );
            assert_eq!(evidence.date_source, SourceDate::Header, "{input}");
        }
        for input in [
            "2026-12-18T09:30:00",
            "2026-12-18T09:30:00+0000",
            "2026-12-18T09:30:60z",
        ] {
            let evidence = date_evidence(Some(input), Some("header"));
            assert_eq!(evidence.date, None, "{input}");
            assert_eq!(evidence.date_source, SourceDate::Unknown, "{input}");
        }
    }
}
