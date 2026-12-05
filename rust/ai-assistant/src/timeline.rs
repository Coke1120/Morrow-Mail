use crate::{Assistant, Error, JobKind, Result, Scope};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

const MANIFEST_MS: u64 = 300_000;
const JOB_MS: u64 = 600_000;
const MAX_MANIFESTS: usize = 8;
const MAX_MESSAGES: usize = 1000;

/// Created by the trusted mailbox adapter from reviewed sources. The revision
/// changes on any captured account or source mutation.
pub struct Selection {
    pub revision: Uuid,
    pub messages: BTreeMap<Uuid, Uuid>,
    pub omitted: usize,
    pub case: bool,
}

pub(super) struct Manifest {
    pub owner: u64,
    consent: Uuid,
    expires: u64,
    revision: Uuid,
    selection: Option<Selection>, // Taken on admission, leaving only the source proof.
}

pub struct TimelineJob {
    manifest: Uuid,
    selection: Selection,
}

pub struct TimelineOutput {
    pub envelope: Value,
    pub metadata: Vec<Value>,
    pub summaries: BTreeMap<Uuid, EventSummary>,
    pub calls: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Completed {
    pub phase: &'static str,
    pub job_id: Uuid,
    pub timeline_id: Uuid,
    pub revision: u32,
    pub calls: u32,
}

impl Assistant {
    /// The token binds the owner, immutable capture and consent. Keep options
    /// with that capture in the adapter, never supply changed options at start.
    pub fn prepare_timeline(&mut self, owner: u64, selection: Selection, now: u64) -> Result<Uuid> {
        if selection.messages.len().saturating_add(selection.omitted) > MAX_MESSAGES {
            return Err(Error::Invalid);
        }
        self.manifests
            .retain(|_, value| value.owner != owner && value.expires >= now);
        if self.manifests.len() >= MAX_MANIFESTS {
            return Err(Error::Busy);
        }
        let token = Uuid::new_v4();
        self.manifests.insert(
            token,
            Manifest {
                owner,
                consent: self.consent,
                expires: now.saturating_add(MANIFEST_MS),
                revision: selection.revision,
                selection: Some(selection),
            },
        );
        Ok(token)
    }

    fn timeline_manifest(
        &self,
        owner: u64,
        token: Uuid,
        current_revision: Uuid,
        now: u64,
    ) -> Result<&Manifest> {
        let entry = self
            .manifests
            .get(&token)
            .filter(|entry| entry.owner == owner && entry.expires >= now)
            .ok_or(Error::Manifest)?;
        if entry.revision != current_revision {
            return Err(Error::SourceChanged);
        }
        Ok(entry)
    }

    /// Check the captured sources even after generation has settled.
    pub fn check_timeline_source(
        &self,
        owner: u64,
        token: Uuid,
        current_revision: Uuid,
        now: u64,
    ) -> Result<()> {
        self.timeline_manifest(owner, token, current_revision, now)?;
        Ok(())
    }

    pub fn start_timeline(
        &mut self,
        owner: u64,
        token: Uuid,
        current_revision: Uuid,
        reviewed: bool,
        accept_partial: bool,
        now: u64,
    ) -> Result<Uuid> {
        let entry = self.timeline_manifest(owner, token, current_revision, now)?;
        let selection = entry.selection.as_ref().ok_or(Error::Manifest)?;
        if selection.case && !reviewed {
            return Err(Error::Invalid);
        }
        if selection.messages.is_empty() || (selection.omitted > 0 && !accept_partial) {
            return Err(Error::Partial);
        }
        let (kind, scope) = if selection.case {
            (JobKind::Case, Scope::Case)
        } else {
            (JobKind::Timeline, Scope::Timeline)
        };
        self.authorize(entry.consent, scope, false)?;
        self.check_admission(&kind)?;
        let entry = self.manifests.get_mut(&token).ok_or(Error::Manifest)?;
        let selection = entry.selection.take().ok_or(Error::Manifest)?;
        let consent = entry.consent;
        entry.expires = now.saturating_add(JOB_MS + MANIFEST_MS);
        Ok(self.admit(
            owner,
            kind,
            consent,
            false,
            Some(TimelineJob {
                manifest: token,
                selection,
            }),
        ))
    }

    pub(super) fn settle_timeline_source(&mut self, timeline: &TimelineJob, now: u64) {
        if let Some(entry) = self.manifests.get_mut(&timeline.manifest) {
            entry.expires = now.saturating_add(MANIFEST_MS);
        }
    }

    pub fn check_timeline(
        &self,
        owner: u64,
        id: Uuid,
        current_revision: Uuid,
    ) -> Result<&TimelineJob> {
        self.check(owner, id)?;
        let timeline = self
            .job(owner, id)?
            .timeline
            .as_ref()
            .ok_or(Error::NotFound)?;
        if timeline.selection.revision != current_revision {
            return Err(Error::SourceChanged);
        }
        Ok(timeline)
    }

    /// Assemble the output from ordered, trusted mailbox metadata and model
    /// summaries. The adapter validates the complete schema and saves before
    /// publishing the returned receipt, then settles the job with finish.
    pub fn timeline_result(
        &self,
        owner: u64,
        id: Uuid,
        current_revision: Uuid,
        output: TimelineOutput,
    ) -> Result<(Value, Completed)> {
        let TimelineOutput {
            mut envelope,
            metadata,
            mut summaries,
            calls,
        } = output;
        let timeline = self.check_timeline(owner, id, current_revision)?;
        let selection = &timeline.selection;
        let version = if selection.case { "1.1.0" } else { "1.0.0" };
        let coverage = &envelope["coverage"];
        if envelope["schema_version"] != version
            || envelope["$schema"] != format!("urn:morrow-mail:timeline:{version}")
            || envelope["time_basis"] != "mail_timestamp"
            || coverage["included_message_count"].as_u64() != Some(selection.messages.len() as u64)
            || coverage["omitted_message_count"].as_u64() != Some(selection.omitted as u64)
            || coverage["selected_message_count"].as_u64()
                != Some((selection.messages.len() + selection.omitted) as u64)
            || (selection.case
                && (!envelope["case_scope"].is_object() || !envelope["case_report"].is_object()))
            || metadata.len() != selection.messages.len()
            || summaries.len() != metadata.len()
        {
            return Err(Error::TimelineValidation);
        }
        let mut events = Vec::with_capacity(metadata.len());
        for mut event in metadata {
            let message = parse_id(&event["source_message_id"])?;
            let thread = parse_id(&event["source_thread_id"])?;
            if selection.messages.get(&message) != Some(&thread) {
                return Err(Error::SourceChanged);
            }
            let summary = summaries.remove(&message).ok_or(Error::SourceChanged)?;
            summary.validate()?;
            let fields = event.as_object_mut().ok_or(Error::TimelineValidation)?;
            fields.insert("summary".into(), summary.summary.into());
            fields.insert("open_actions".into(), summary.open_actions.into());
            fields.insert("unclear".into(), summary.unclear.into());
            events.push(event);
        }
        let timeline_id = parse_id(&envelope["timeline_id"])?;
        envelope["events"] = events.into();
        Ok((
            envelope,
            Completed {
                phase: "completed",
                job_id: id,
                timeline_id,
                revision: 1,
                calls,
            },
        ))
    }
}

fn parse_id(value: &serde_json::Value) -> Result<Uuid> {
    value
        .as_str()
        .and_then(|value| Uuid::parse_str(value).ok())
        .ok_or(Error::TimelineValidation)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventSummary {
    pub summary: String,
    pub open_actions: Vec<String>,
    pub unclear: Vec<String>,
}

impl EventSummary {
    fn validate(&self) -> Result<()> {
        let valid = |text: &str| {
            !text.is_empty()
                && text.chars().count() <= 500
                && !text.contains(|ch| {
                    matches!(ch, '\u{0}'..='\u{1f}' | '\u{7f}' | '\u{2028}' | '\u{2029}')
                })
        };
        if self.open_actions.len() > 25
            || self.unclear.len() > 25
            || !valid(&self.summary)
            || self
                .open_actions
                .iter()
                .chain(&self.unclear)
                .any(|text| !valid(text))
        {
            return Err(Error::TimelineValidation);
        }
        Ok(())
    }
}
