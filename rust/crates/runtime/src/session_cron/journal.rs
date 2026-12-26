//! Managed session directories offer a durable WAL, not conditional files.
//! The registered host publishes only the fresh journal UUID. A conflicting
//! append is harmless: only the first successor of a revision takes effect.
use std::{collections::BTreeMap, io, sync::Arc};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{SessionCron, Snapshot};
use crate::fs_backend::{RecordLog, RecordLogMode};

type Fields = Map<String, Value>;
type Jobs = BTreeMap<String, Fields>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    version: u8,
    id: Uuid,
    parent: Option<Uuid>,
    sid: String,
    binding: Uuid,
    counter: u64,
    request: Option<Uuid>,
    updates: Jobs,
    removed: Vec<String>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid scheduled message journal",
    )
}

fn fields(state: &Snapshot) -> io::Result<Jobs> {
    state
        .jobs
        .iter()
        .map(|job| {
            let Value::Object(object) = serde_json::to_value(job)? else {
                return Err(invalid());
            };
            Ok((job.cron_id.clone(), object))
        })
        .collect()
}

pub(super) struct Journal {
    log: Arc<dyn RecordLog>,
    cursor: u64,
    head: Option<Uuid>,
    jobs: Jobs,
}

impl SessionCron {
    fn journal(&self, id: Uuid, mode: RecordLogMode) -> io::Result<Journal> {
        let path = format!("{}.{id}.wal", self.storage.path);
        Ok(Journal {
            log: self.storage.fs.record_log(&path, mode)?,
            cursor: 0,
            head: None,
            jobs: Jobs::new(),
        })
    }

    /// Create before publishing the opaque locator in the registered route.
    /// Never initialize at a known path or reopen a missing log as an empty one.
    pub fn provision(&self, binding: Uuid) -> Result<Option<Uuid>, String> {
        let _guard = self.writer.write()?;
        if self.storage.fs.fenced_locks() {
            return Ok(None);
        }
        let id = Uuid::new_v4();
        let mut journal = self
            .journal(id, RecordLogMode::CreateNew)
            .map_err(|e| e.to_string())?;
        journal
            .append(&Revision {
                version: 1,
                id,
                parent: None,
                sid: self.sid.clone(),
                binding,
                counter: 0,
                request: None,
                updates: Jobs::new(),
                removed: Vec::new(),
            })
            .map_err(|e| e.to_string())?;
        Ok(Some(id))
    }

    pub(super) fn reopen(&self, id: Uuid, state: &mut Snapshot) -> io::Result<Journal> {
        let mut journal = self.journal(id, RecordLogMode::Existing)?;
        while let Some(event) = journal.next()? {
            if event.version != 1 || event.binding != state.binding || event.sid != state.sid {
                return Err(invalid());
            }
            if journal.head.is_none() && (event.id != id || event.parent.is_some()) {
                return Err(invalid());
            }
            if event.parent != journal.head {
                continue;
            }
            journal.head = Some(event.id);
            state.counter = event.counter;
            if let Some(request) = event.request {
                state.remember(request);
            }
            for key in event.removed {
                journal.jobs.remove(&key);
            }
            for (key, changes) in event.updates {
                journal.jobs.entry(key).or_default().extend(changes);
            }
        }
        if journal.head.is_none() || journal.jobs.len() > 128 {
            return Err(invalid());
        }
        for (key, job) in &journal.jobs {
            let entry: super::CronEntry = serde_json::from_value(Value::Object(job.clone()))?;
            if &entry.cron_id != key {
                return Err(invalid());
            }
            state.jobs.push(entry);
        }
        Ok(journal)
    }
}

impl Journal {
    fn next(&mut self) -> io::Result<Option<Revision>> {
        let (frame, next) = self.log.read(self.cursor)?;
        if frame.is_empty() {
            return Ok(None);
        }
        self.cursor = next;
        Ok(Some(serde_json::from_slice(&frame)?))
    }

    fn append(&mut self, revision: &Revision) -> io::Result<()> {
        let mut frame = serde_json::to_vec(revision)?;
        frame.push(b'\n');
        self.log.append(&frame)?;
        // Observe the ordered prefix through our own record. An unknown
        // outcome must never authorize delivery, even after a timeout.
        while let Some(event) = self.next()? {
            if event.parent == self.head {
                if event.id == revision.id {
                    return Ok(());
                }
                return Err(io::Error::other("concurrent scheduled message update"));
            }
        }
        Err(io::Error::other("scheduled message commit not observed"))
    }

    pub(super) fn commit(&mut self, state: &Snapshot, previous: Option<Uuid>) -> io::Result<()> {
        // Persist only changed fields. A claim or completion never copies
        // task prompts, other definitions or the request window into the WAL.
        let mut updates = fields(state)?;
        let mut removed = Vec::new();
        for (key, old) in &self.jobs {
            if let Some(changes) = updates.get_mut(key) {
                for name in old.keys() {
                    changes.entry(name.clone()).or_insert(Value::Null);
                }
                changes.retain(|name, value| old.get(name) != Some(value));
            } else {
                removed.push(key.clone());
            }
        }
        updates.retain(|_, changes| !changes.is_empty());
        let request = state
            .requests
            .back()
            .copied()
            .filter(|id| Some(*id) != previous);
        if updates.is_empty() && removed.is_empty() && request.is_none() {
            return Ok(());
        }
        self.append(&Revision {
            version: 1,
            id: Uuid::new_v4(),
            parent: self.head,
            sid: state.sid.clone(),
            binding: state.binding,
            counter: state.counter,
            request,
            updates,
            removed,
        })
    }
}
