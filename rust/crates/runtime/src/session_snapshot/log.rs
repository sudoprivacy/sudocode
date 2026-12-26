//! A managed session can have durable, unbounded record streams even when its
//! mount cannot conditionally replace files. The first committed child of a
//! revision wins. Replay observes the exact proposal before returning success.
use super::{Snapshot, Version, MAX_BYTES};
use crate::fs_backend::{RecordLog, RecordLogMode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const CHANGED: &str = "session snapshot changed; reopen the session";
const UNKNOWN: &str = "session snapshot commit outcome is unknown; reopen the session";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    snapshot_log_version: u8,
    binding: String,
    id: Uuid,
    parent: Uuid,
    image: String,
}

/// Only the applied prefix is cached. A rebind or restart replays the same
/// stream. No cursor, lease or secondary index needs a separate durable write.
#[derive(Default)]
pub(super) struct Prefix {
    cursor: u64,
    head: Uuid,
    image: Option<Vec<u8>>,
}

impl Prefix {
    pub(super) fn initialized(&self) -> bool {
        self.image.is_some()
    }

    fn advance(
        &mut self,
        log: &dyn RecordLog,
        path: &str,
        receipt: Option<(u64, Uuid)>,
    ) -> Result<(), String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let (bytes, next) = log.read(self.cursor).map_err(|e| e.to_string())?;
            if bytes.is_empty() {
                if next != self.cursor {
                    return Err("session snapshot log skipped records".into());
                }
                if receipt.is_none() {
                    return self
                        .initialized()
                        .then_some(())
                        .ok_or_else(|| "missing session snapshot log origin".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            } else {
                if next <= self.cursor || !bytes.ends_with(b"\n") {
                    return Err("invalid session snapshot log boundary".into());
                }
                let mut head = self.head;
                let mut image = None;
                let mut observed = None;
                for line in bytes.split_inclusive(|b| *b == b'\n') {
                    let frame: Frame = serde_json::from_slice(line).map_err(|e| e.to_string())?;
                    if frame.snapshot_log_version != 1
                        || frame.binding != path
                        || frame.image.len() > MAX_BYTES
                        || frame.id.is_nil()
                        || frame.id == frame.parent
                        || frame.parent.is_nil() != head.is_nil()
                    {
                        return Err("invalid session snapshot log binding or revision".into());
                    }
                    let accepted = frame.parent == head;
                    if accepted {
                        head = frame.id;
                        image = Some(frame.image.into_bytes());
                    }
                    if receipt.is_some_and(|(_, id)| frame.id == id) {
                        observed = Some(accepted);
                    }
                }
                self.cursor = next;
                self.head = head;
                if image.is_some() {
                    self.image = image;
                }
                if let Some((after, _)) = receipt {
                    if next >= after || observed.is_some() {
                        return match observed {
                            Some(true) if next >= after => Ok(()),
                            Some(false) => Err(CHANGED.into()),
                            _ => Err(UNKNOWN.into()),
                        };
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err("session snapshot log did not catch up".into());
            }
        }
    }
}

impl Snapshot {
    pub(super) fn read_log(&self) -> Result<(Option<Vec<u8>>, Version), String> {
        let log = self
            .fs
            .record_log(&self.path, RecordLogMode::Existing)
            .map_err(|e| e.to_string())?;
        let mut prefix = self.prefix.lock().map_err(|_| CHANGED)?;
        prefix.advance(log.as_ref(), &self.path, None)?;
        Ok((prefix.image.clone(), Version::Log(prefix.head)))
    }

    pub(super) fn publish(&self, parent: Uuid, bytes: &[u8]) -> Result<Version, String> {
        let mut prefix = self.prefix.lock().map_err(|_| CHANGED)?;
        if prefix.head != parent {
            return Err(CHANGED.into());
        }
        let mode = if parent.is_nil() {
            RecordLogMode::CreateNew
        } else {
            RecordLogMode::Existing
        };
        let id = Uuid::new_v4();
        let mut record = serde_json::to_vec(&Frame {
            snapshot_log_version: 1,
            binding: self.path.clone(),
            id,
            parent,
            image: String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?,
        })
        .map_err(|e| e.to_string())?;
        record.push(b'\n');
        let log = self
            .fs
            .record_log(&self.path, mode)
            .map_err(|e| e.to_string())?;
        let after = log.append(&record).map_err(|_| UNKNOWN)?;
        prefix.advance(log.as_ref(), &self.path, Some((after, id)))?;
        Ok(Version::Log(id))
    }
}
