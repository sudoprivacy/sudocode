//! A registered host wakes a durable session at its next deadline. A wake is
//! only a hint. The session commit barrier decides whether a run can fire.
mod journal;

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
pub use uuid::Uuid as BindingId;
use uuid::Uuid;

use crate::{
    cron_registry::{CronCreateParams, CronEntry, CronKind, CronRegistry, CronTarget},
    cron_schedule, cron_scheduler,
    cron_service::{self, CronUpdate},
    session_snapshot as snapshot,
    session_writer::SessionWriter,
    Session,
};

pub(crate) fn storage_path(path: &Path) -> PathBuf {
    path.with_extension("cron.json")
}

#[derive(Clone)]
pub struct SessionCron {
    journal: Option<Uuid>,
    writer: Arc<SessionWriter>,
    storage: Arc<snapshot::Snapshot>,
    sid: String,
}

impl Session {
    pub fn cron_store(&self) -> Result<SessionCron, String> {
        let sidecars = self
            .sidecars()
            .ok_or("Cron requires a persistent session")?;
        Ok(SessionCron {
            journal: None,
            writer: self.persisted_writer()?,
            storage: Arc::clone(&sidecars.cron),
            sid: self.session_id.clone(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u8,
    sid: String,
    binding: Uuid,
    counter: u64,
    jobs: Vec<CronEntry>,
    requests: VecDeque<Uuid>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    List,
    Provision,
    Create {
        request_id: Uuid,
        cron: Box<CronUpdate>,
    },
    Update {
        cron_id: String,
        changes: Box<CronUpdate>,
    },
    Remove {
        cron_id: String,
    },
    Trigger {
        cron_id: String,
        request_id: Uuid,
    },
    Tick,
    PauseAll,
    #[serde(skip)]
    SteerDue {
        cron_id: String,
    },
}

#[derive(Serialize)]
pub struct View {
    #[serde(serialize_with = "serialize_jobs")]
    pub crons: Vec<CronEntry>,
    pub next_run_at: Option<u64>,
}

// Project the state only on the wire. The durable snapshot and journal
// continue to carry a single copy of the scheduler's source fields.
fn serialize_jobs<S: serde::Serializer>(
    jobs: &[CronEntry],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Job<'a> {
        #[serde(flatten)]
        entry: &'a CronEntry,
        schedule_state: cron_schedule::ScheduleState,
    }
    serializer.collect_seq(jobs.iter().map(|entry| Job {
        entry,
        schedule_state: cron_schedule::state(entry),
    }))
}

pub struct Outcome {
    pub view: View,
    /// A create or its replay resolved to this live job in the same snapshot.
    pub created_cron_id: Option<String>,
    pub claimed: Option<CronEntry>,
}

impl Snapshot {
    fn apply(&mut self, action: Operation, now: u64) -> Result<Outcome, String> {
        let registry = CronRegistry::from_snapshot(self.counter, std::mem::take(&mut self.jobs));
        let mut claimed = None;
        let mut created_cron_id = None;
        match action {
            Operation::List => (),
            Operation::Provision => return Err("Use the registered provision operation".into()),
            Operation::PauseAll => {
                for entry in registry.list(true) {
                    registry.disable(&entry.cron_id)?;
                }
            }
            Operation::Create {
                request_id,
                mut cron,
            } => {
                normalize(&mut cron)?;
                let id = format!("cron_{request_id}");
                if let Some(existing) = registry.get(&id) {
                    created_cron_id = Some(existing.cron_id);
                } else if self.remember(request_id) {
                    if registry.len() >= 128 {
                        return Err("Too many scheduled messages".into());
                    }
                    let job = cron_service::create_in(
                        &registry,
                        CronCreateParams {
                            kind: cron.kind.unwrap_or_default(),
                            schedule: cron.schedule.ok_or("missing schedule")?,
                            prompt: cron.prompt.ok_or("missing prompt")?,
                            name: cron.name,
                            description: cron.description,
                            tz: cron.tz,
                            delivery: cron.delivery,
                            target: CronTarget::Agent {
                                name: "self".to_owned(),
                            },
                            ..CronCreateParams::default()
                        },
                        Some(id),
                    )?;
                    if cron.enabled == Some(false) {
                        registry.disable(&job.cron_id)?;
                    }
                    created_cron_id = Some(job.cron_id);
                }
            }
            Operation::Update {
                cron_id,
                mut changes,
            } => {
                normalize(&mut changes)?;
                cron_service::update_in(&registry, &cron_id, *changes)?;
            }
            Operation::Remove { cron_id } => {
                registry.delete(&cron_id)?;
            }
            Operation::Trigger {
                cron_id,
                request_id,
            } => {
                if self.remember(request_id) {
                    claimed = cron_scheduler::claim(
                        &registry,
                        &cron_id,
                        now,
                        Some(&request_id.to_string()),
                    )?;
                }
            }
            Operation::Tick => {
                if let Some(entry) = registry
                    .list(true)
                    .into_iter()
                    .filter(|e| cron_schedule::is_due(e, now))
                    .min_by_key(|e| e.next_run_at)
                {
                    claimed = cron_scheduler::claim(&registry, &entry.cron_id, now, None)?;
                }
            }
            Operation::SteerDue { cron_id } => {
                if registry
                    .get(&cron_id)
                    .is_some_and(|job| job.delivery.is_steer())
                {
                    claimed = cron_scheduler::claim(&registry, &cron_id, now, None)?;
                }
            }
        }
        Ok(Outcome {
            view: self.view(&registry),
            created_cron_id,
            claimed,
        })
    }

    fn remember(&mut self, id: Uuid) -> bool {
        if self.requests.contains(&id) {
            return false;
        }
        if self.requests.len() >= 256 {
            self.requests.pop_front();
        }
        self.requests.push_back(id);
        true
    }

    fn view(&mut self, registry: &CronRegistry) -> View {
        self.counter = registry.counter();
        self.jobs = registry.list(false);
        let next_run_at = self
            .jobs
            .iter()
            .filter(|e| e.enabled)
            .filter_map(|e| e.next_run_at)
            .min();
        View {
            crons: self.jobs.clone(),
            next_run_at,
        }
    }
}

fn normalize(change: &mut CronUpdate) -> Result<(), String> {
    if change.cwd.is_some() || change.target.is_some() {
        return Err("A registered job can only deliver to this session".into());
    }
    if change.prompt.as_ref().is_some_and(|s| s.len() > 65536)
        || change.schedule.as_ref().is_some_and(|s| s.len() > 256)
        || change
            .name
            .as_ref()
            .is_some_and(|s| s.trim().is_empty() || s.len() > 256)
        || change.description.as_ref().is_some_and(|s| s.len() > 2048)
    {
        return Err("Invalid scheduled message fields".into());
    }
    if let Some(schedule) = change.schedule.as_mut() {
        // Legacy Enterprise drafts may contain shorthand. Normalize on
        // ingress only, keeping a single scheduler and one wire format.
        let text = schedule.trim().to_ascii_lowercase();
        if change.kind.unwrap_or_default() == CronKind::Cron {
            let interval = match text.as_str() {
                "@hourly" => Some(3600),
                "@daily" => Some(86400),
                _ => text
                    .strip_prefix("@every ")
                    .map(legacy_seconds)
                    .transpose()?,
            };
            if let Some(seconds) = interval {
                change.kind = Some(CronKind::Every);
                *schedule = seconds.to_string();
            }
        }
        if schedule
            .trim()
            .parse::<u64>()
            .is_ok_and(|s| s > 253_402_300_799 - cron_service::now_secs())
        {
            return Err("Scheduled time exceeds the supported range".into());
        }
    }
    Ok(())
}

fn legacy_seconds(mut text: &str) -> Result<u64, String> {
    let mut seconds = 0_u64;
    while !text.is_empty() {
        let n = text
            .find(|c: char| !c.is_ascii_digit())
            .ok_or("Missing interval unit")?;
        let amount = text[..n].parse::<u64>().map_err(|_| "Invalid interval")?;
        let scale = match text.as_bytes()[n] {
            b'h' => 3600,
            b'm' => 60,
            b's' => 1,
            _ => return Err("Use whole hours, minutes or seconds".into()),
        };
        seconds = seconds.saturating_add(amount.saturating_mul(scale));
        text = &text[n + 1..];
    }
    Ok(seconds)
}

#[derive(Debug)]
pub enum Failure {
    Invalid(String),
    Storage(String),
}

impl From<String> for Failure {
    fn from(error: String) -> Self {
        Self::Storage(error)
    }
}

impl SessionCron {
    #[must_use]
    pub fn with_journal(mut self, journal: Option<Uuid>) -> Self {
        self.journal = journal;
        self
    }

    fn change<T>(
        &self,
        binding: Uuid,
        change: impl FnOnce(&mut Snapshot) -> Result<T, String>,
    ) -> Result<T, Failure> {
        let guard = self.writer.write()?;
        let mut state = Snapshot {
            version: 1,
            sid: self.sid.clone(),
            binding,
            counter: 0,
            jobs: Vec::new(),
            requests: VecDeque::new(),
        };
        let mut native = None;
        let mut journal = None;
        if self.storage.fs.fenced_locks() {
            if self.journal.is_some() {
                return Err(Failure::Storage(
                    "Unexpected journal on native session".into(),
                ));
            }
            let (bytes, version) = self.storage.read(&guard)?;
            if let Some(data) = &bytes {
                state = serde_json::from_slice(data).map_err(|e| e.to_string())?;
            }
            native = Some((bytes, version));
        } else if let Some(id) = self.journal {
            journal = Some(self.reopen(id, &mut state).map_err(|e| e.to_string())?);
        }
        if state.version != 1 || state.sid != self.sid || state.binding != binding {
            return Err(Failure::Invalid(
                "Scheduled message identity mismatch".into(),
            ));
        }
        let previous = state.requests.back().copied();
        let out = change(&mut state).map_err(Failure::Invalid)?;
        let data = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
        if data.len() > snapshot::MAX_BYTES {
            return Err(Failure::Invalid(
                "Scheduled messages exceed session storage limit".into(),
            ));
        }
        if let Some((bytes, version)) = native {
            if (bytes.is_some() || !state.jobs.is_empty())
                && bytes.as_deref() != Some(data.as_slice())
            {
                self.storage.write(&version, &data, &guard)?;
            }
        } else if let Some(mut log) = journal {
            log.commit(&state, previous).map_err(|e| e.to_string())?;
        } else if !state.jobs.is_empty() {
            return Err(Failure::Storage(
                "Managed schedule requires a journal".into(),
            ));
        }
        Ok(out)
    }

    pub fn apply(&self, binding: Uuid, action: Operation) -> Result<Outcome, Failure> {
        if !self.storage.fs.fenced_locks()
            && self.journal.is_none()
            && !matches!(action, Operation::List)
        {
            return Err(Failure::Storage(
                "Managed schedule requires a journal".into(),
            ));
        }
        self.change(binding, |state| {
            state.apply(action, cron_service::now_secs())
        })
    }

    pub fn finish(&self, binding: Uuid, job: &CronEntry, status: &str) -> Result<View, Failure> {
        self.change(binding, |state| {
            let registry =
                CronRegistry::from_snapshot(state.counter, std::mem::take(&mut state.jobs));
            cron_scheduler::finish(&registry, job, status, None)?;
            Ok(state.view(&registry))
        })
    }
}
