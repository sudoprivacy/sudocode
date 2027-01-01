//! Read the existing writer's conversation without acquiring a turn's runtime
//! mutex or opening another writer. No streaming fragment journal is created.

use super::{HostedSessionIdentity, Session, SessionError, SessionPersistence, SessionWriterState};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct SessionSnapshotReader {
    persistence: SessionPersistence,
    session_id: String,
    workspace_root: Option<PathBuf>,
    identity: Option<HostedSessionIdentity>,
}

impl SessionSnapshotReader {
    /// Read the task sidecar on demand, without loading the conversation.
    pub fn task_snapshot(&self) -> Result<serde_json::Value, String> {
        crate::session_tasks::TaskReader::new(self.persistence.sidecars(), &self.session_id)
            .snapshot()
    }

    /// Lossless UTF-8 pages of conversation JSONL. Revision checks prevent a
    /// client from assembling pages from different committed conversation views.
    /// Only the requested page is retained in addition to the storage snapshot.
    pub fn page(&self, offset: usize, revision: Option<&str>) -> Result<serde_json::Value, String> {
        const PAGE_BYTES: usize = 128 * 1024;
        if offset != 0 && revision.is_none() {
            return Err("history pages after offset zero require a revision".into());
        }
        let session = self.read().map_err(|error| error.to_string())?;
        let mut hash = Sha256::new();
        hash.update(session.session_id.as_bytes());
        hash.update(b"\n");
        let mut total = 0_usize;
        let mut page = String::new();
        let mut complete = false;
        for message in session.messages() {
            let mut line = message.to_json().render();
            line.push('\n');
            hash.update(line.as_bytes());
            if !complete && offset < total + line.len() {
                let start = offset.saturating_sub(total);
                if !line.is_char_boundary(start) {
                    return Err("history offset must be a UTF-8 boundary".into());
                }
                let mut end = (start + PAGE_BYTES - page.len()).min(line.len());
                while !line.is_char_boundary(end) {
                    end -= 1;
                }
                page.push_str(&line[start..end]);
                complete = end != line.len() || page.len() == PAGE_BYTES;
            }
            total += line.len();
        }
        if offset > total {
            return Err("history offset exceeds the conversation".into());
        }
        let current_revision = format!("{:x}", hash.finalize());
        if revision.is_some_and(|revision| revision != current_revision) {
            return Err("history_changed: restart history paging from offset zero".into());
        }
        let next = offset + page.len();
        Ok(serde_json::json!({
            "sessionId":session.session_id,"format":"sudocode-conversation-jsonl/1",
            "revision":current_revision,"offset":offset,
            "nextOffset":(next < total).then_some(next),"totalBytes":total,"text":page,
        }))
    }
    /// Capture only the storage binding; history is read on demand.
    pub(super) fn new(session: &Session) -> Option<Self> {
        Some(Self {
            persistence: session.persistence.clone()?,
            session_id: session.session_id.clone(),
            workspace_root: session.workspace_root.clone(),
            identity: session.identity.clone(),
        })
    }

    /// A graph projection contains messages, not a filesystem binding.
    /// Reattach the captured source for on-demand reads of tool attachments.
    /// The snapshot never needs to acquire another writer.
    pub fn inspect_history(&self, visit: &mut dyn FnMut(&Session)) -> Result<(), String> {
        let session = self
            .read()
            .map_err(|error| error.to_string())?
            .with_persistence_path(&self.persistence.path)
            .with_fs_backend(Arc::clone(&self.persistence.fs));
        visit(&session);
        Ok(())
    }

    pub fn read(&self) -> Result<Session, SessionError> {
        let persistence = &self.persistence;
        let writer = match &*persistence
            .writer
            .lock()
            .map_err(|_| SessionError::Format("session writer poisoned".into()))?
        {
            SessionWriterState::Closed => {
                return Err(SessionError::Format("session_closed".into()));
            }
            SessionWriterState::Active(writer) => Some(Arc::clone(writer)),
            SessionWriterState::Unopened => None,
        };
        let _write = writer
            .as_ref()
            .map(|writer| writer.write().map_err(SessionError::Format))
            .transpose()?;
        let history = writer
            .as_ref()
            .map(|writer| {
                writer
                    .refresh_history_session()
                    .map_err(SessionError::Format)
            })
            .transpose()?
            .flatten();
        // Active record history retains its actual unanswered tool calls.
        // Legacy source loading preserves the existing recovery policy.
        let restored = match history {
            Some(session) => session,
            None => Session::load_from_path_with(persistence.fs.as_ref(), &persistence.path)?,
        };
        if restored.session_id != self.session_id
            || restored.workspace_root != self.workspace_root
            || restored.identity != self.identity
        {
            return Err(SessionError::SourceChanged);
        }
        Ok(restored)
    }
}

impl Session {
    #[must_use]
    pub fn snapshot_reader(&self) -> Option<SessionSnapshotReader> {
        SessionSnapshotReader::new(self)
    }
}
