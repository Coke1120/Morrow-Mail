#![forbid(unsafe_code)]

pub mod ipc;

mod agent;
mod agent_handlers;
mod brain_handlers;
mod calendar_context;
mod consent_client;
pub mod followup_semantic;
mod learning;
mod mailbox;
mod store;
mod timeline;

pub use agent::normalize_skill_result;
pub use brain_handlers::{
    cancel_dry_runs_for_dir, next_due_schedule_ms, pump_due_schedules, ScheduleTickOutcome,
};
pub use consent_client::{load_ai_config, verify_automatic_consent, AiConfig};
pub use followup_semantic::verified_followup_target_fp;
pub use timeline::{Completed, EventSummary, Selection, TimelineJob, TimelineOutput};

/// Read saved writing rules from `<profile_dir>/brain.json` without modifying the store.
pub fn read_writing_brief(profile_dir: &Path) -> String {
    store::BrainStore::load(profile_dir).writing_brief()
}

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const DAY_MS: u64 = 86_400_000;
const MAX_SETTINGS_BYTES: u64 = 256 * 1024;
const MAX_JOBS: usize = 42;
const CONSENT_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    Core,
    Timeline,
    Case,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Cadence {
    #[default]
    Daily,
    Weekly,
    Manual,
}

pub fn next_brain_due(
    cadence: Cadence,
    success_at: Option<u64>,
    attempt_at: Option<u64>,
) -> Option<u64> {
    let interval = match cadence {
        Cadence::Daily => DAY_MS,
        Cadence::Weekly => 7 * DAY_MS,
        Cadence::Manual => return None,
    };
    Some(
        success_at
            .max(attempt_at)
            .map_or(0, |time| time.saturating_add(interval)),
    )
}

/// Supplied by a trusted host after checking its saved destination and provider.
/// The opaque ID must change whenever the endpoint, model, account or credentials change.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Connection {
    pub target: Uuid,
    pub revision: u64,
    pub ready: bool,
    pub provider_allows_background: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Schedule {
    pub every_minutes: u16,
    pub paused: bool,
    pub next_run_at: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settings {
    cadence: Cadence,
    brain_attempt_at: Option<u64>,
    brain_success_at: Option<u64>,
    schedules: BTreeMap<String, Schedule>,
    background: Option<Grant>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Grant {
    target: Uuid,
    core: u8,
    background: u8,
}

impl Grant {
    fn for_target(target: Uuid) -> Self {
        Self {
            target,
            core: CONSENT_VERSION,
            background: CONSENT_VERSION,
        }
    }

    fn allows(self, target: Uuid) -> bool {
        self.target == target && self.core == CONSENT_VERSION && self.background == CONSENT_VERSION
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum JobKind {
    Brain,
    Agent(String),
    Timeline,
    Case,
}

impl JobKind {
    fn scope(&self) -> Scope {
        match self {
            Self::Brain | Self::Agent(_) => Scope::Core,
            Self::Timeline => Scope::Timeline,
            Self::Case => Scope::Case,
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Json(serde_json::Error),
    Consent,
    Suspended,
    Busy,
    Invalid,
    SettingsInvalid,
    TimelineValidation,
    NotFound,
    Manifest,
    SourceChanged,
    Partial,
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Io(_) | Self::Json(_) | Self::SettingsInvalid => "ai-settings-error",
            Self::Consent => "ai-consent-required",
            Self::Suspended => "ai-suspended",
            Self::Busy => "ai-busy",
            Self::Invalid => "timeline-input",
            Self::TimelineValidation => "timeline-validation",
            Self::NotFound => "timeline-not-found",
            Self::Manifest => "timeline-manifest",
            Self::SourceChanged => "timeline-source-changed",
            Self::Partial => "timeline-partial",
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug)]
pub struct ConsentStatus {
    pub token: Uuid,
    pub ready: bool,
    pub background: bool,
}

struct Job {
    owner: u64,
    kind: JobKind,
    consent: Uuid,
    background: bool,
    cancelled: bool,
    brain_success_at: Option<u64>,
    timeline: Option<TimelineJob>,
}

/// One owner per disposable profile. Callers drive work and the clock.
pub struct Assistant {
    directory: PathBuf,
    _lock: File,
    settings: Settings,
    connection: Connection,
    consent: Uuid,
    suspended: bool,
    jobs: HashMap<Uuid, Job>,
    manifests: HashMap<Uuid, timeline::Manifest>,
}

impl Assistant {
    pub fn open(directory: &Path, connection: Connection) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("assistant.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        let settings = match File::open(directory.join("assistant-settings.json")) {
            Ok(file) => {
                let mut bytes = Vec::new();
                file.take(MAX_SETTINGS_BYTES + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > MAX_SETTINGS_BYTES {
                    return Err(Error::SettingsInvalid);
                }
                serde_json::from_slice(&bytes)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Settings::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            directory: directory.to_owned(),
            _lock: lock,
            settings,
            connection,
            consent: Uuid::new_v4(),
            suspended: false,
            jobs: HashMap::new(),
            manifests: HashMap::new(),
        })
    }

    fn save(&mut self, change: impl FnOnce(&mut Settings)) -> Result<()> {
        let mut updated = self.settings.clone();
        change(&mut updated);
        let file = NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(file.as_file(), &updated)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join("assistant-settings.json"))
            .map_err(|error| error.error)?;
        self.settings = updated;
        Ok(())
    }

    pub fn status(&self) -> ConsentStatus {
        ConsentStatus {
            token: self.consent,
            ready: self.connection.ready,
            background: self.connection.ready
                && self.connection.provider_allows_background
                && self
                    .settings
                    .background
                    .is_some_and(|grant| grant.allows(self.connection.target)),
        }
    }

    pub fn set_connection(&mut self, connection: Connection) -> Result<()> {
        if connection.target != self.connection.target {
            self.connection.ready = false;
            self.revoke_background()?;
        }
        if connection != self.connection {
            self.consent = Uuid::new_v4();
            self.connection = connection;
        }
        Ok(())
    }

    pub fn grant_background(&mut self, token: Uuid) -> Result<()> {
        self.authorize(token, Scope::Core, false)?;
        let target = self.connection.target;
        self.save(|settings| settings.background = Some(Grant::for_target(target)))?;
        self.consent = Uuid::new_v4();
        Ok(())
    }

    pub fn revoke_background(&mut self) -> Result<()> {
        self.consent = Uuid::new_v4();
        // A failed write must still close admission in this process.
        self.settings.background = None;
        self.save(|_| {})
    }

    pub fn authorize(&self, token: Uuid, scope: Scope, automatic: bool) -> Result<()> {
        let status = self.status();
        if !status.ready
            || token != status.token
            || (automatic && (scope != Scope::Core || !status.background))
        {
            return Err(Error::Consent);
        }
        Ok(())
    }

    pub fn set_cadence(&mut self, cadence: Cadence) -> Result<()> {
        self.save(|settings| settings.cadence = cadence)
    }

    pub fn brain_due(&self) -> Option<u64> {
        next_brain_due(
            self.settings.cadence,
            self.settings.brain_success_at,
            self.settings.brain_attempt_at,
        )
    }

    pub fn set_schedule(&mut self, skill_id: &str, schedule: Schedule) -> Result<()> {
        if skill_id.is_empty()
            || skill_id.len() > 128
            || !(1..=10080).contains(&schedule.every_minutes)
            || (!self.settings.schedules.contains_key(skill_id)
                && self.settings.schedules.len() == 40)
        {
            return Err(Error::SettingsInvalid);
        }
        self.save(|settings| {
            settings.schedules.insert(skill_id.into(), schedule);
        })
    }

    pub fn schedule(&self, skill_id: &str) -> Option<&Schedule> {
        self.settings.schedules.get(skill_id)
    }

    /// Stop admitting work. Previously admitted jobs remain pending until their owners settle.
    pub fn suspend(&mut self) -> usize {
        self.suspended = true;
        self.jobs.len()
    }

    pub fn resume(&mut self) {
        self.suspended = false;
    }

    fn check_admission(&self, kind: &JobKind) -> Result<()> {
        if self.suspended {
            return Err(Error::Suspended);
        }
        if self.jobs.len() >= MAX_JOBS
            || self.jobs.values().any(|job| {
                job.kind == *kind
                    || (job.timeline.is_some() && matches!(kind, JobKind::Timeline | JobKind::Case))
            })
        {
            return Err(Error::Busy);
        }
        Ok(())
    }

    fn admit(
        &mut self,
        owner: u64,
        kind: JobKind,
        token: Uuid,
        background: bool,
        timeline: Option<TimelineJob>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        self.jobs.insert(
            id,
            Job {
                owner,
                kind,
                consent: token,
                background,
                timeline,
                cancelled: false,
                brain_success_at: None,
            },
        );
        id
    }

    pub fn start_manual(&mut self, owner: u64, kind: JobKind, token: Uuid) -> Result<Uuid> {
        if matches!(kind, JobKind::Timeline | JobKind::Case) {
            return Err(Error::Manifest);
        }
        self.authorize(token, kind.scope(), false)?;
        self.check_admission(&kind)?;
        Ok(self.admit(owner, kind, token, false, None))
    }

    /// The trusted caller supplies only installed, eligible Agent skills.
    pub fn start_due(&mut self, owner: u64, kind: JobKind, now: u64) -> Result<Option<Uuid>> {
        let consent = self.consent;
        self.authorize(consent, kind.scope(), true)?;
        self.check_admission(&kind)?;
        match &kind {
            JobKind::Brain if self.brain_due().is_some_and(|due| due <= now) => {
                self.save(|settings| settings.brain_attempt_at = Some(now))?;
            }
            JobKind::Agent(skill) => {
                let Some(schedule) = self.schedule(skill) else {
                    return Ok(None);
                };
                if schedule.paused || schedule.next_run_at > now {
                    return Ok(None);
                }
                let mut upcoming = schedule.clone();
                upcoming.next_run_at =
                    now.saturating_add(u64::from(upcoming.every_minutes) * 60_000);
                self.set_schedule(skill, upcoming)?;
            }
            _ => return Ok(None),
        }
        Ok(Some(self.admit(owner, kind, consent, true, None)))
    }

    fn job(&self, owner: u64, id: Uuid) -> Result<&Job> {
        self.jobs
            .get(&id)
            .filter(|job| job.owner == owner)
            .ok_or(Error::NotFound)
    }

    /// Check again immediately before using sensitive data or committing output.
    pub fn check(&self, owner: u64, id: Uuid) -> Result<()> {
        let job = self.job(owner, id)?;
        if job.cancelled {
            return Err(Error::Consent);
        }
        self.authorize(job.consent, job.kind.scope(), job.background)
    }

    pub fn cancel(&mut self, owner: u64, id: Uuid) -> Result<()> {
        let job = self
            .jobs
            .get_mut(&id)
            .filter(|job| job.owner == owner)
            .ok_or(Error::NotFound)?;
        job.cancelled = true;
        Ok(())
    }

    pub fn close_owner(&mut self, owner: u64) {
        self.manifests.retain(|_, manifest| manifest.owner != owner);
        for job in self.jobs.values_mut().filter(|job| job.owner == owner) {
            job.cancelled = true;
        }
    }

    /// Settle every terminal outcome at the time the work ended.
    pub fn finish(
        &mut self,
        owner: u64,
        id: Uuid,
        finished_at: u64,
        succeeded: bool,
    ) -> Result<()> {
        let job = self.job(owner, id)?;
        let result = if succeeded {
            self.check(owner, id)
        } else {
            Ok(())
        };
        if succeeded && result.is_ok() && job.kind == JobKind::Brain {
            // Keep the first completion time until the settings write succeeds.
            let job = self.jobs.get_mut(&id).ok_or(Error::NotFound)?;
            let completed_at = *job.brain_success_at.get_or_insert(finished_at);
            self.save(|settings| {
                settings.brain_success_at = settings.brain_success_at.max(Some(completed_at));
            })?;
        }
        let job = self.jobs.remove(&id).ok_or(Error::NotFound)?;
        if let Some(timeline) = job.timeline {
            self.settle_timeline_source(&timeline, finished_at);
        }
        result
    }

    pub fn pending(&self) -> usize {
        self.jobs.len()
    }
}
