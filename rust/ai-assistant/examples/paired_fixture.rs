#![forbid(unsafe_code)]

use morrow_ai_assistant::TimelineOutput;
use morrow_ai_assistant::{
    normalize_skill_result, Assistant, Cadence, Connection, Error, JobKind, Schedule, Scope,
    Selection,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeMap, io};
use uuid::Uuid;

#[derive(Deserialize)]
struct Fixture {
    now: u64,
    model: Value,
    accounts: BTreeMap<String, String>,
    schedule: Schedule,
    document: Value,
    suggestions: BTreeMap<Uuid, morrow_ai_assistant::EventSummary>,
    calls: u32,
    timeline_elapsed_ms: u64,
}

fn allows(ai: &Assistant, scope: Scope, background: bool) -> bool {
    ai.authorize(ai.status().token, scope, background).is_ok()
}

fn main() {
    let input: Fixture = serde_json::from_reader(io::stdin().lock()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let connection = Connection {
        target: Uuid::new_v4(),
        revision: 1,
        ready: true,
        provider_allows_background: true,
    };
    let mut ai = Assistant::open(root.path(), connection).unwrap();
    let token = ai.status().token;
    let before = allows(&ai, Scope::Core, true);
    ai.grant_background(token).unwrap();
    let scopes = json!({
        "before": before, "core": allows(&ai, Scope::Core, false),
        "timeline": allows(&ai, Scope::Timeline, false), "case": allows(&ai, Scope::Case, false),
        "background": allows(&ai, Scope::Core, true),
        "timelineBackground": allows(&ai, Scope::Timeline, true),
        "caseBackground": allows(&ai, Scope::Case, true),
        "stale": ai.authorize(token, Scope::Core, false).is_ok(),
    });

    ai.set_cadence(Cadence::Weekly).unwrap();
    ai.set_schedule("morning-brief", input.schedule).unwrap();
    let brain = ai.start_due(1, JobKind::Brain, input.now).unwrap().unwrap();
    let duplicate = matches!(ai.start_due(1, JobKind::Brain, input.now), Err(Error::Busy));
    let pending = ai.suspend();
    let blocked = matches!(
        ai.start_due(1, JobKind::Agent("morning-brief".into()), input.now),
        Err(Error::Suspended)
    );
    let can_drain = ai.check(1, brain).is_ok();
    ai.finish(1, brain, input.now, false).unwrap();
    let drained = ai.pending();
    ai.resume();
    let skill = ai
        .start_due(1, JobKind::Agent("morning-brief".into()), input.now)
        .unwrap()
        .unwrap();
    ai.finish(1, skill, input.now, true).unwrap();
    drop(ai);

    let mut ai = Assistant::open(root.path(), connection).unwrap();
    let settings = json!({
        "background": ai.status().background, "nextBrainDue": ai.brain_due(), "schedule": ai.schedule("morning-brief"),
        "brainRetried": ai.start_due(1, JobKind::Brain, input.now).unwrap().is_some()
    });
    let result = normalize_skill_result(&input.model, "Organize Inbox", true, &input.accounts);

    let revision = Uuid::new_v4();
    let messages: BTreeMap<_, _> = input.document["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            (
                event["source_message_id"]
                    .as_str()
                    .unwrap()
                    .parse()
                    .unwrap(),
                event["source_thread_id"].as_str().unwrap().parse().unwrap(),
            )
        })
        .collect();
    let manifest = ai
        .prepare_timeline(
            1,
            Selection {
                revision,
                messages: messages.clone(),
                omitted: 0,
                case: true,
            },
            input.now,
        )
        .unwrap();
    let unreviewed = ai
        .start_timeline(1, manifest, revision, false, true, input.now)
        .unwrap_err()
        .code();
    let manifest = ai
        .prepare_timeline(
            1,
            Selection {
                revision,
                messages: messages.clone(),
                omitted: 0,
                case: false,
            },
            input.now,
        )
        .unwrap();
    let wrong_owner = ai
        .start_timeline(2, manifest, revision, true, true, input.now)
        .unwrap_err()
        .code();
    let timeline = ai
        .start_timeline(1, manifest, revision, true, true, input.now)
        .unwrap();
    assert_eq!(
        ai.start_timeline(1, manifest, revision, true, true, input.now)
            .unwrap_err()
            .code(),
        "timeline-manifest"
    );
    assert_eq!(
        ai.check_timeline(1, timeline, Uuid::new_v4())
            .err()
            .unwrap()
            .code(),
        "timeline-source-changed"
    );
    let mut envelope = input.document.clone();
    let metadata = envelope
        .as_object_mut()
        .unwrap()
        .remove("events")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|event| {
            let mut value = event.as_object().unwrap().clone();
            for field in ["summary", "open_actions", "unclear"] {
                value.remove(field);
            }
            Value::Object(value)
        })
        .collect();
    let (document, receipt) = ai
        .timeline_result(
            1,
            timeline,
            revision,
            TimelineOutput {
                envelope,
                metadata,
                summaries: input.suggestions,
                calls: input.calls,
            },
        )
        .unwrap();
    let mut receipt = serde_json::to_value(receipt).unwrap();
    receipt.as_object_mut().unwrap().remove("jobId");
    ai.finish(1, timeline, input.now, true).unwrap();
    let unchanged = ai
        .check_timeline_source(1, manifest, revision, input.now)
        .is_ok();
    let replay = ai
        .start_timeline(1, manifest, revision, true, true, input.now)
        .unwrap_err()
        .code();
    let changed = ai
        .check_timeline_source(1, manifest, Uuid::new_v4(), input.now)
        .unwrap_err()
        .code();

    let mut settled_proofs = serde_json::Map::new();
    for phase in ["failed", "cancelled"] {
        let capture = ai
            .prepare_timeline(
                1,
                Selection {
                    revision,
                    messages: messages.clone(),
                    omitted: 0,
                    case: false,
                },
                input.now,
            )
            .unwrap();
        let job = ai
            .start_timeline(1, capture, revision, true, true, input.now)
            .unwrap();
        let finished_at = input.now + input.timeline_elapsed_ms;
        if phase == "cancelled" {
            ai.cancel(1, job).unwrap();
        }
        ai.finish(1, job, finished_at, false).unwrap();
        let expires_at = finished_at + 300_000;
        let valid = ai
            .check_timeline_source(1, capture, revision, expires_at)
            .is_ok();
        let expired = ai
            .check_timeline_source(1, capture, revision, expires_at + 1)
            .err()
            .map(|error| error.code());
        settled_proofs.insert(phase.into(), json!({ "valid": valid, "expired": expired }));
    }

    ai.revoke_background().unwrap();
    drop(ai);
    let mut ai = Assistant::open(root.path(), connection).unwrap();
    let revoked = !ai.status().background;
    ai.grant_background(ai.status().token).unwrap();
    let stale = ai.status().token;
    ai.set_connection(Connection {
        target: Uuid::new_v4(),
        ..connection
    })
    .unwrap();
    ai.set_connection(connection).unwrap();
    let switched = !ai.status().background && ai.authorize(stale, Scope::Core, false).is_err();

    println!(
        "{}",
        json!({
            "scopes": scopes, "settings": settings, "result": result, "revoked": revoked, "switched": switched,
            "jobs": { "duplicate": duplicate, "pending": pending, "blocked": blocked, "canDrain": can_drain, "drained": drained },
            "timeline": { "wrongOwner": wrong_owner, "replay": replay, "unchanged": unchanged, "changed": changed, "unreviewed": unreviewed, "receipt": receipt, "document": document, "settledProofs": settled_proofs },
        })
    );
}
