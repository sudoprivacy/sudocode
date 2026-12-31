//! Serialize durable commits while independent runtimes keep their contexts.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use sha2::{Digest, Sha256};

use crate::fs_backend::{FsBackend, FsLock, RecordLogMode};
use crate::session::history::ContextHistory;

/// The writer that claimed an approved operation. Native identity refers to
/// the existing SID writer-presence lock, never a second lease or heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutionOwner {
    NativeWriter {
        id: uuid::Uuid,
    },
    /// Identity alone permits the original instance to finish its claim. It
    /// cannot prove retirement after a lost connection or on another instance.
    UnverifiedInstance {
        id: uuid::Uuid,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExecutionOwnerState {
    Current,
    Live,
    Retired,
    Unverified,
}

pub struct SessionWriter {
    backend: CommitBackend,
    transcript: PathBuf,
    instance_id: uuid::Uuid,
    // All TaskStore clones for this writer share a snapshot cursor. Once
    // opened as managed, a missing sidecar never becomes a fresh task store.
    pub(crate) managed_goal: std::sync::OnceLock<Mutex<Option<[u8; 32]>>>,
    cursor: Mutex<Option<String>>,
    deleted: AtomicBool,
    append_uncertain: AtomicBool,
    writes: Mutex<()>,
    history: Mutex<Option<ActiveHistory>>,
    // Rust drops fields in declaration order. Keep admission visible until
    // the record-log client and legacy writer handle have both retired.
    native: Mutex<NativeHandles>,
}

#[derive(Default)]
struct NativeHandles {
    legacy_owner: Option<Arc<dyn FsLock>>,
    presence: Option<WriterPresence>,
}

struct ActiveHistory {
    context: ContextHistory,
    view_revision: u64,
}

struct WriterPresence {
    fs: Arc<dyn FsBackend>,
    path: PathBuf,
    _lock: Arc<dyn FsLock>,
}

impl Drop for WriterPresence {
    fn drop(&mut self) {
        // Each writer owns a fresh UUID; another writer never reuses this path.
        let _ = self.fs.delete(&self.path.to_string_lossy());
    }
}

enum CommitBackend {
    Native(Arc<dyn FsBackend>),
    Stream(Arc<dyn FsBackend>),
}

pub struct SessionWriteGuard<'a> {
    _operation: MutexGuard<'a, ()>,
    _storage: Option<Arc<dyn FsLock>>,
}

pub(crate) struct SessionPurgeGuard {
    _storage: Arc<dyn FsLock>,
    _owners: Vec<Arc<dyn FsLock>>,
}

struct BackupCommitGuard {
    owner: Arc<dyn FsLock>,
    backup: Arc<dyn FsLock>,
}

impl FsLock for BackupCommitGuard {
    fn renew(&self) -> std::io::Result<bool> {
        Ok(self.owner.renew()? && self.backup.renew()?)
    }
}

impl SessionWriter {
    pub(crate) fn execution_owner(&self) -> Result<ExecutionOwner, String> {
        let native = self
            .native
            .lock()
            .map_err(|_| "native writer handles poisoned")?;
        self.check()?;
        match &native.presence {
            Some(presence) => Ok(ExecutionOwner::NativeWriter {
                id: presence
                    .path
                    .file_stem()
                    .and_then(|id| id.to_str())
                    .ok_or("writer presence identity missing")?
                    .parse()
                    .map_err(|_| "invalid writer presence identity")?,
            }),
            None => Ok(ExecutionOwner::UnverifiedInstance {
                id: self.instance_id,
            }),
        }
    }

    pub(crate) fn execution_owner_state(
        &self,
        owner: Option<&ExecutionOwner>,
    ) -> Result<ExecutionOwnerState, String> {
        self.check()?;
        let Some(owner) = owner else {
            // Older claims lacked an owner. Only retained legacy exclusive
            // admission proves that no earlier writer can still execute it.
            let native = self
                .native
                .lock()
                .map_err(|_| "native writer handles poisoned")?;
            self.check()?;
            return Ok(if native.legacy_owner.is_some() {
                ExecutionOwnerState::Retired
            } else {
                ExecutionOwnerState::Unverified
            });
        };
        if *owner == self.execution_owner()? {
            return Ok(ExecutionOwnerState::Current);
        }
        let (ExecutionOwner::NativeWriter { id }, CommitBackend::Native(fs)) =
            (owner, &self.backend)
        else {
            return Ok(ExecutionOwnerState::Unverified);
        };
        let path = crate::session_backup::owner(&self.transcript)
            .with_extension("writers")
            .join(format!("{id}.lock"));
        if !fs
            .exists(&path.to_string_lossy())
            .map_err(|error| error.to_string())?
        {
            return Ok(ExecutionOwnerState::Retired);
        }
        // IDs are never reused. A successful lock or a missing presence is a
        // retirement proof in this existing fenced native storage domain.
        Ok(
            if fs
                .try_lock(&path.to_string_lossy(), 30_000)
                .map_err(|error| error.to_string())?
                .is_some()
            {
                ExecutionOwnerState::Retired
            } else {
                ExecutionOwnerState::Live
            },
        )
    }

    pub fn acquire(fs: Arc<dyn FsBackend>, transcript: &Path) -> Result<Arc<Self>, String> {
        Self::acquire_native(fs, transcript, true)
    }

    /// A short-lived metadata writer shares the SID commit barrier without
    /// claiming the legacy runtime's exclusive message-writing admission.
    pub(crate) fn acquire_maintenance(
        fs: Arc<dyn FsBackend>,
        transcript: &Path,
    ) -> Result<Arc<Self>, String> {
        Self::acquire_native(fs, transcript, false)
    }

    fn acquire_native(
        fs: Arc<dyn FsBackend>,
        transcript: &Path,
        exclusive: bool,
    ) -> Result<Arc<Self>, String> {
        if !fs.fenced_locks() {
            return Err("completion_storage_exclusion_unavailable".into());
        }
        let guard = Self::commit_lock(fs.as_ref(), transcript)?;
        let legacy_owner = exclusive
            .then(|| {
                fs.try_lock(
                    &transcript
                        .with_extension("legacy-writer.lock")
                        .to_string_lossy(),
                    30_000,
                )
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "session_writer_busy".to_owned())
            })
            .transpose()?;
        crate::subagent_completion::prepare_shared_storage(fs.as_ref(), transcript)?;
        let path = transcript.to_string_lossy();
        if fs.exists(&path).map_err(|error| error.to_string())?
            && fs.stat(&path).map_err(|error| error.to_string())?.len > 0
        {
            let source = crate::session::transcript::Transcript::open(fs.as_ref(), transcript)
                .map_err(|error| error.to_string())?;
            if source.format != crate::session::transcript::Format::Shared {
                let converted = source.upgrade().map_err(|error| error.to_string())?;
                fs.write_atomic(&path, converted.as_bytes())
                    .map_err(|error| error.to_string())?;
            }
        }
        let owners = crate::session_backup::owner(transcript).with_extension("writers");
        fs.create_dir_all(&owners.to_string_lossy())
            .map_err(|error| error.to_string())?;
        let path = owners.join(format!("{}.lock", uuid::Uuid::new_v4()));
        let presence = WriterPresence {
            _lock: fs
                .try_lock(&path.to_string_lossy(), 30_000)
                .map_err(|error| error.to_string())?
                .ok_or("session_writer_busy")?,
            fs: Arc::clone(&fs),
            path,
        };
        drop(guard);
        Self::watch(Arc::new(Self {
            backend: CommitBackend::Native(fs),
            transcript: transcript.to_path_buf(),
            instance_id: uuid::Uuid::new_v4(),
            managed_goal: std::sync::OnceLock::new(),
            cursor: Mutex::default(),
            deleted: AtomicBool::new(false),
            append_uncertain: AtomicBool::new(false),
            writes: Mutex::new(()),
            native: Mutex::new(NativeHandles {
                presence: Some(presence),
                legacy_owner,
            }),
            history: Mutex::default(),
        }))
    }

    pub fn acquire_stream(
        fs: Arc<dyn FsBackend>,
        transcript: &Path,
        retention_bytes: u64,
    ) -> Result<Arc<Self>, String> {
        let path = transcript.to_string_lossy();
        fs.create_append_log(&path, retention_bytes)
            .map_err(|error| error.to_string())?;
        if !fs
            .is_append_stream(&path)
            .map_err(|error| error.to_string())?
        {
            return Err("shared_session_requires_atomic_append_storage".into());
        }
        let contents = fs
            .read_to_string(&path)
            .map_err(|error| error.to_string())?;
        if !contents.trim().is_empty()
            && crate::Session::shared_history_suffix(&contents)?.is_none()
        {
            let converted = crate::Session::upgrade_legacy_transcript(&contents)
                .map_err(|error| error.to_string())?;
            fs.append(&path, converted.as_bytes())
                .map_err(|error| error.to_string())?;
        }
        Ok(Arc::new(Self {
            backend: CommitBackend::Stream(fs),
            transcript: transcript.to_path_buf(),
            instance_id: uuid::Uuid::new_v4(),
            managed_goal: std::sync::OnceLock::new(),
            cursor: Mutex::default(),
            deleted: AtomicBool::new(false),
            append_uncertain: AtomicBool::new(false),
            writes: Mutex::new(()),
            native: Mutex::default(),
            history: Mutex::default(),
        }))
    }

    /// Fresh sessions use a dedicated durable record log. Existing logs may
    /// only reopen after the reader has recognized their initialization record.
    pub(crate) fn acquire_history(
        fs: Arc<dyn FsBackend>,
        transcript: &Path,
        seed: &crate::Session,
        source: Option<&str>,
        view_revision: u64,
    ) -> Result<Arc<Self>, String> {
        let native = fs.fenced_locks();
        let _guard = native
            .then(|| Self::commit_lock(fs.as_ref(), transcript))
            .transpose()?;
        if let Some(parent) = transcript.parent() {
            fs.create_dir_all(&parent.to_string_lossy())
                .map_err(|error| error.to_string())?;
        }
        let path = transcript.to_string_lossy();
        let mode = if fs.exists(&path).map_err(|error| error.to_string())? {
            let bytes = fs.read_snapshot(&path).map_err(|error| error.to_string())?;
            if !crate::session::history::is_record_history(&bytes) {
                if !native {
                    return Err("session history initialization binding missing".into());
                }
                let _owners = Self::exclude_writers_at(fs.as_ref(), transcript, None)?;
                Self::migrate_native_history(fs.as_ref(), transcript, &bytes, seed)?;
            }
            RecordLogMode::Existing
        } else {
            RecordLogMode::CreateNew
        };
        if native {
            crate::subagent_completion::prepare_shared_storage(fs.as_ref(), transcript)?;
        }
        let log = fs
            .record_log(&path, mode)
            .map_err(|error| error.to_string())?;
        let context =
            ContextHistory::open(log, Some(seed), source).map_err(|error| error.to_string())?;
        if context
            .session()
            .map_err(|error| error.to_string())?
            .session_id
            != seed.session_id
        {
            return Err("session history identity mismatch".into());
        }
        let presence = if native {
            let owners = crate::session_backup::owner(transcript).with_extension("writers");
            fs.create_dir_all(&owners.to_string_lossy())
                .map_err(|error| error.to_string())?;
            let path = owners.join(format!("{}.lock", uuid::Uuid::new_v4()));
            Some(WriterPresence {
                _lock: fs
                    .try_lock(&path.to_string_lossy(), 30_000)
                    .map_err(|error| error.to_string())?
                    .ok_or("session_writer_busy")?,
                fs: Arc::clone(&fs),
                path,
            })
        } else {
            None
        };
        Self::watch(Arc::new(Self {
            backend: if native {
                CommitBackend::Native(fs)
            } else {
                CommitBackend::Stream(fs)
            },
            transcript: transcript.to_path_buf(),
            instance_id: uuid::Uuid::new_v4(),
            managed_goal: std::sync::OnceLock::new(),
            cursor: Mutex::default(),
            deleted: AtomicBool::new(false),
            append_uncertain: AtomicBool::new(false),
            writes: Mutex::new(()),
            native: Mutex::new(NativeHandles {
                presence,
                legacy_owner: None,
            }),
            history: Mutex::new(Some(ActiveHistory {
                context,
                view_revision,
            })),
        }))
    }

    fn watch(writer: Arc<Self>) -> Result<Arc<Self>, String> {
        if let CommitBackend::Native(fs) = &writer.backend {
            crate::session_cleanup::watch(Arc::clone(fs), &writer.transcript, &writer)?;
        }
        Ok(writer)
    }

    fn history(&self) -> Result<MutexGuard<'_, Option<ActiveHistory>>, String> {
        let history = self
            .history
            .lock()
            .map_err(|_| "session history poisoned")?;
        if self.deleted() {
            return Err("session_deleted".into());
        }
        Ok(history)
    }

    /// Preserve the source bytes before publishing the new record-log binding.
    /// The caller holds the SID transaction and has excluded all old writers.
    fn migrate_native_history(
        fs: &dyn FsBackend,
        transcript: &Path,
        bytes: &[u8],
        seed: &crate::Session,
    ) -> Result<(), String> {
        let contents = crate::session_history::decode(bytes).map_err(|error| error.to_string())?;
        let source =
            crate::Session::from_persisted_contents(contents).map_err(|error| error.to_string())?;
        if source.session_id != seed.session_id {
            return Err("session history identity mismatch".into());
        }
        let record = crate::session::history::HistoryRecord::initialize(&source)
            .and_then(|record| record.encode())
            .map_err(|error| error.to_string())?;
        drop(source);
        let valid = crate::session::history::HistoryGraph::decode(&record)
            .map(|graph| graph.latest_commit().is_some())
            .map_err(|error| error.to_string())?;
        if !valid {
            return Err("legacy session history initialization rejected".into());
        }
        let archive = format!(
            "{}.before-history-upgrade-{:x}",
            transcript.display(),
            Sha256::digest(bytes)
        );
        let is_archived = fs.exists(&archive).map_err(|error| error.to_string())?;
        if is_archived && fs.read(&archive).map_err(|error| error.to_string())? != bytes {
            return Err("legacy session archive contents changed".into());
        }
        crate::subagent_completion::prepare_shared_storage(fs, transcript)?;
        if !is_archived {
            fs.write_atomic(&archive, bytes)
                .map_err(|error| error.to_string())?;
        }
        fs.write_atomic(&transcript.to_string_lossy(), &record)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn history_session(&self) -> Result<Option<crate::Session>, String> {
        self.history()?
            .as_ref()
            .map(|active| active.context.session().map_err(|error| error.to_string()))
            .transpose()
    }

    #[inline]
    pub(crate) fn refresh_history_session(&self) -> Result<Option<crate::Session>, String> {
        self.history()?
            .as_mut()
            .map(|active| {
                active
                    .context
                    .refresh_session()
                    .map_err(|error| error.to_string())
            })
            .transpose()
    }

    pub(crate) fn has_history(&self) -> Result<bool, String> {
        Ok(self.history()?.is_some())
    }

    pub(crate) fn message_head(&self) -> Result<Option<String>, String> {
        let history = self.history()?;
        if let Some(active) = &*history {
            return active
                .context
                .message_head()
                .map(|id| id.map(str::to_owned))
                .map_err(|error| error.to_string());
        }
        drop(history);
        self.history_head()
    }

    pub(crate) fn append_history(
        &self,
        message: &crate::ConversationMessage,
        session: &crate::Session,
    ) -> Result<bool, String> {
        let mut history = self.history()?;
        let Some(active) = &mut *history else {
            return Ok(false);
        };
        active
            .context
            .append(message, session)
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    pub(crate) fn update_history(
        &self,
        message: &crate::ConversationMessage,
    ) -> Result<bool, String> {
        let mut history = self.history()?;
        let Some(active) = &mut *history else {
            return Ok(false);
        };
        active
            .context
            .update(message)
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    pub(crate) fn save_history(
        &self,
        session: &crate::Session,
        view_revision: u64,
    ) -> Result<bool, String> {
        let mut history = self.history()?;
        let Some(active) = &mut *history else {
            return Ok(false);
        };
        active
            .context
            .save(session, active.view_revision != view_revision)
            .map_err(|error| error.to_string())?;
        active.view_revision = view_revision;
        Ok(true)
    }

    pub(crate) fn finish_history(&self, turn_id: &str) -> Result<(), String> {
        if let Some(active) = &mut *self.history()? {
            active
                .context
                .finish(turn_id)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    pub(crate) fn observe_head(&self, head: Option<String>) -> Result<(), String> {
        *self
            .cursor
            .lock()
            .map_err(|_| "session history cursor poisoned")? = head;
        Ok(())
    }

    pub(crate) fn history_head(&self) -> Result<Option<String>, String> {
        if let Some(active) = &*self.history()? {
            return active
                .context
                .revision()
                .map(|id| Some(id.into()))
                .map_err(|error| error.to_string());
        }
        self.cursor
            .lock()
            .map(|head| head.clone())
            .map_err(|_| "session history cursor poisoned".into())
    }

    /// None selects the legacy transcript. A record-log error cannot fall
    /// back to a possibly older projection.
    pub(crate) fn peer_admission(
        &self,
        peer: &crate::turn_input::PeerDelivery,
        text: &str,
        live: &[crate::ConversationMessage],
    ) -> Result<Option<crate::turn_input::PromptAdmission>, String> {
        self.history()?
            .as_mut()
            .map(|active| {
                active
                    .context
                    .peer_admission(peer, text, live)
                    .map_err(|e| e.to_string())
            })
            .transpose()
    }

    /// Receipt recovery observes the whole authoritative log, even when this
    /// continuation intentionally restores an older completed projection.
    pub(crate) fn committed_interactions(
        &self,
        candidates: &[crate::turn_input::InteractionReceipt],
    ) -> Result<Vec<crate::turn_input::InteractionReceipt>, String> {
        let mut history = self.history()?;
        match history.as_mut() {
            Some(active) => active
                .context
                .committed_interactions(candidates)
                .map_err(|error| error.to_string()),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn commit_lock(
        fs: &dyn FsBackend,
        transcript: &Path,
    ) -> Result<Arc<dyn FsLock>, String> {
        let owner = crate::session_backup::owner(transcript);
        if owner != transcript {
            let owner_lock = Self::commit_lock_at(fs, &owner)?;
            if owner.with_extension("writer.lock") == transcript.with_extension("writer.lock") {
                return Ok(owner_lock);
            }
            let backup = Self::commit_lock_at(fs, transcript)?;
            return Ok(Arc::new(BackupCommitGuard {
                owner: owner_lock,
                backup,
            }));
        }
        Self::commit_lock_at(fs, transcript)
    }

    fn commit_lock_at(fs: &dyn FsBackend, transcript: &Path) -> Result<Arc<dyn FsLock>, String> {
        let started = std::time::Instant::now();
        let path = transcript.with_extension("writer.lock");
        loop {
            if let Some(lock) = fs
                .try_lock(&path.to_string_lossy(), 30_000)
                .map_err(|error| error.to_string())?
            {
                return Ok(lock);
            }
            if started.elapsed() >= std::time::Duration::from_secs(5) {
                return Err("session_commit_busy".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// The caller holds the native commit lock. A backend error may follow
    /// the write. Look only at the bytes beyond this attempt's original end:
    /// assistant updates can legitimately reuse the same message ID and body.
    pub(crate) fn append_frame(
        &self,
        data: &[u8],
        known_length: Option<u64>,
    ) -> std::io::Result<()> {
        let path = self.transcript.to_string_lossy();
        let fs = match &self.backend {
            CommitBackend::Native(fs) => fs,
            CommitBackend::Stream(fs) => return fs.append(&path, data),
        };
        let start = match known_length {
            Some(length) => length,
            None => fs.stat(&path)?.len,
        };
        if let Err(error) = fs.append(&path, data) {
            if start.checked_add(data.len() as u64).is_some_and(|end| {
                fs.stat(&path).is_ok_and(|stat| stat.len == end)
                    && fs
                        .tail_read(&path, start, 0)
                        .is_ok_and(|(tail, position, _)| position == end && tail == data)
            }) {
                return Ok(());
            }
            // Never send another frame with this writer after ambiguous I/O.
            // A fresh load replays the actual committed tail before admitting work.
            self.append_uncertain.store(true, Ordering::Release);
            return Err(error);
        }
        Ok(())
    }

    pub fn check(&self) -> Result<(), String> {
        if self.append_uncertain.load(Ordering::Acquire) {
            return Err("session append outcome unknown; reload the transcript".into());
        }
        if self.deleted() {
            return Err("session_deleted".into());
        }
        match &self.backend {
            CommitBackend::Native(fs) => {
                if let Err(error) =
                    crate::subagent_completion::check_shared_storage(fs.as_ref(), &self.transcript)
                {
                    if error == "session_deleted" {
                        self.retire();
                    }
                    return Err(error);
                }
            }
            CommitBackend::Stream(fs)
                if !fs
                    .is_append_stream(&self.transcript.to_string_lossy())
                    .map_err(|error| error.to_string())? =>
            {
                return Err("session_storage_lost".into())
            }
            CommitBackend::Stream(_) => {}
        }
        Ok(())
    }

    /// Serialize transcript writes with journal deletion for this lifetime.
    /// Checking the tombstone before taking this mutex leaves a deletion race.
    pub fn write(&self) -> Result<SessionWriteGuard<'_>, String> {
        let guard = self.writes.lock().map_err(|_| "session writer poisoned")?;
        let storage = if let CommitBackend::Native(fs) = &self.backend {
            Some(Self::commit_lock(fs.as_ref(), &self.transcript)?)
        } else {
            None
        };
        self.check()?;
        if let CommitBackend::Native(fs) = &self.backend {
            fs.recover_append_log(&self.transcript.to_string_lossy())
                .map_err(|error| error.to_string())?;
        }
        Ok(SessionWriteGuard {
            _operation: guard,
            _storage: storage,
        })
    }

    /// Physical cleanup never waits on an admitted writer or its commit.
    pub(crate) fn try_purge_lock(
        fs: &dyn FsBackend,
        transcript: &Path,
    ) -> Result<Option<SessionPurgeGuard>, String> {
        if !fs.fenced_locks() {
            return Err("completion_storage_exclusion_unavailable".into());
        }
        let Some(storage) = fs
            .try_lock(
                &transcript.with_extension("writer.lock").to_string_lossy(),
                30_000,
            )
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        let owners = match Self::exclude_writers(fs, transcript, None) {
            Ok(owners) => owners,
            Err(error) if error == "session_writer_busy" => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(SessionPurgeGuard {
            _storage: storage,
            _owners: owners,
        }))
    }

    /// The caller already holds the source SID barrier. New backup writers
    /// register there; any remaining old per-backup writer must retire first.
    pub(crate) fn backup_retirement_lock(
        fs: &dyn FsBackend,
        backup: &Path,
    ) -> Result<SessionPurgeGuard, String> {
        let storage = fs
            .try_lock(
                &backup.with_extension("writer.lock").to_string_lossy(),
                30_000,
            )
            .map_err(|error| error.to_string())?
            .ok_or("session_commit_busy")?;
        let owners = Self::exclude_writers_at(fs, backup, None)?;
        Ok(SessionPurgeGuard {
            _storage: storage,
            _owners: owners,
        })
    }

    pub(crate) fn backup_commit_lock(
        fs: &dyn FsBackend,
        backup: &Path,
    ) -> Result<Arc<dyn FsLock>, String> {
        Self::commit_lock_at(fs, backup)
    }

    // The caller holds the SID commit lock, excluding new owner registration.
    fn exclude_writers(
        fs: &dyn FsBackend,
        transcript: &Path,
        own: Option<&Path>,
    ) -> Result<Vec<Arc<dyn FsLock>>, String> {
        Self::exclude_writers_at(fs, &crate::session_backup::owner(transcript), own)
    }

    fn exclude_writers_at(
        fs: &dyn FsBackend,
        transcript: &Path,
        own: Option<&Path>,
    ) -> Result<Vec<Arc<dyn FsLock>>, String> {
        if !fs.fenced_locks() {
            return Err("completion_storage_exclusion_unavailable".into());
        }
        let directory = transcript.with_extension("writers");
        if !fs
            .exists(&directory.to_string_lossy())
            .map_err(|error| error.to_string())?
        {
            return Ok(Vec::new());
        }
        let mut owners = Vec::new();
        for entry in fs
            .readdir(&directory.to_string_lossy())
            .map_err(|error| error.to_string())?
        {
            if entry.is_dir
                || Path::new(&entry.name).extension() != Some(std::ffi::OsStr::new("lock"))
            {
                continue;
            }
            let path = directory.join(entry.name);
            if own == Some(path.as_path()) {
                continue;
            }
            owners.push(
                fs.try_lock(&path.to_string_lossy(), 30_000)
                    .map_err(|error| error.to_string())?
                    .ok_or("session_writer_busy")?,
            );
        }
        Ok(owners)
    }

    pub fn retire(&self) {
        self.deleted.store(true, Ordering::Release);
    }

    pub(crate) fn deleted(&self) -> bool {
        self.deleted.load(Ordering::Acquire)
    }
}

impl crate::session_cleanup::StorageHandles for SessionWriter {
    fn try_retire(&self) -> bool {
        self.retire();
        // The operation barrier covers transcript, attachments, compaction and
        // completion writes. History also has readers that retain its log FD.
        let Ok(_writes) = self.writes.try_lock() else {
            return false;
        };
        let Ok(mut history) = self.history.try_lock() else {
            return false;
        };
        let Ok(mut native) = self.native.try_lock() else {
            return false;
        };
        drop(history.take());
        drop(native.legacy_owner.take());
        drop(native.presence.take());
        true
    }
}
