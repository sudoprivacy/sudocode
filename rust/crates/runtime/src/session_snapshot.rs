//! Bounded sidecar snapshots under the existing session commit barrier.
//! Native storage compares its last snapshot while that OS lock is held.
//! Remote storage uses conditional writes or a durable managed record log.
mod log;
use crate::fs_backend::ManagedRoot;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

use sha2::{Digest, Sha256};

use crate::fs_backend::{FsBackend, VersionToken, WriteOutcome};
use crate::session_writer::SessionWriteGuard;

pub(crate) const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(PartialEq, Eq)]
pub(crate) enum Version {
    Native(Option<[u8; 32]>),
    Conditional(Option<VersionToken>),
    Log(Uuid),
}

fn bounded(bytes: Option<Vec<u8>>) -> Result<Option<Vec<u8>>, String> {
    if bytes.as_ref().is_some_and(|bytes| bytes.len() > MAX_BYTES) {
        return Err("session snapshot exceeds its storage limit".into());
    }
    Ok(bytes)
}

fn native_read(fs: &dyn FsBackend, path: &str) -> Result<Option<Vec<u8>>, String> {
    match fs.stat(path) {
        Ok(metadata) if metadata.len > MAX_BYTES as u64 => {
            return Err("session snapshot exceeds its storage limit".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    }
    bounded(Some(fs.read(path).map_err(|error| error.to_string())?))
}

pub(crate) struct Sidecars {
    pub tasks: Arc<Snapshot>,
    pub cron: Arc<Snapshot>,
    pub interactions: Arc<Snapshot>,
}

pub(crate) struct Snapshot {
    pub fs: Arc<dyn FsBackend>,
    pub path: String,
    prefix: Mutex<log::Prefix>,
    managed: bool,
}

impl Sidecars {
    pub fn new(fs: &Arc<dyn FsBackend>, transcript: &Path) -> Self {
        let managed = !fs.fenced_locks()
            && fs
                .managed_root(ManagedRoot::Sessions)
                .is_some_and(|root| transcript.starts_with(root));
        let bind = |path: PathBuf| {
            Arc::new(Snapshot {
                fs: Arc::clone(fs),
                path: path.to_string_lossy().into_owned(),
                prefix: Mutex::default(),
                managed,
            })
        };
        Self {
            tasks: bind(crate::session_tasks::storage_path(transcript)),
            cron: bind(crate::session_cron::storage_path(transcript)),
            interactions: bind(crate::session_interactions::storage_path(transcript)),
        }
    }
}

impl Snapshot {
    pub fn exists(&self) -> Result<bool, String> {
        let exists = self.fs.exists(&self.path).map_err(|e| e.to_string())?;
        if !exists
            && self.managed
            && self
                .prefix
                .lock()
                .map_err(|_| "session snapshot poisoned")?
                .initialized()
        {
            return Err("session snapshot disappeared; reopen the session".into());
        }
        Ok(exists)
    }

    pub fn read(
        &self,
        _write: &SessionWriteGuard<'_>,
    ) -> Result<(Option<Vec<u8>>, Version), String> {
        self.inspect()
    }

    /// A read-only snapshot cannot authorize a write. Writers re-read under the
    /// commit barrier and compare the exact digest, version or log parent.
    pub fn inspect(&self) -> Result<(Option<Vec<u8>>, Version), String> {
        let fs = self.fs.as_ref();
        let path = &self.path;
        if fs.fenced_locks() {
            let bytes = native_read(fs, path)?;
            let digest = bytes.as_ref().map(|bytes| Sha256::digest(bytes).into());
            return Ok((bytes, Version::Native(digest)));
        }
        if self.managed {
            if fs.is_append_stream(path).map_err(|e| e.to_string())? {
                return self.read_log();
            }
            if self
                .prefix
                .lock()
                .map_err(|_| "session snapshot poisoned")?
                .initialized()
            {
                return Err("session snapshot log changed type; reopen the session".into());
            }
        }
        match fs.read_versioned(path) {
            Ok(Some((bytes, version))) => {
                Ok((bounded(Some(bytes))?, Version::Conditional(Some(version))))
            }
            Ok(None) => Ok((None, Version::Conditional(None))),
            // Only initialize a fresh path on an explicitly unsupported managed
            // mount. Never convert an existing file or retry a rejected write.
            Err(error)
                if self.managed
                    && error.kind() == std::io::ErrorKind::Unsupported
                    && !self.exists()? =>
            {
                Ok((None, Version::Log(Uuid::nil())))
            }
            Err(error) => Err(error.to_string()),
        }
    }

    pub fn write(
        &self,
        expected: &Version,
        bytes: &[u8],
        _write: &SessionWriteGuard<'_>,
    ) -> Result<Version, String> {
        let fs = self.fs.as_ref();
        let path = &self.path;
        match expected {
            Version::Log(parent) => self.publish(*parent, bytes),
            Version::Native(previous) => {
                // All native session writers hold the same OS commit lock here.
                // A separately loaded context must not replace a newer decision.
                let current =
                    native_read(fs, path)?.map(|bytes| <[u8; 32]>::from(Sha256::digest(bytes)));
                if &current != previous {
                    return Err("session snapshot changed; reopen the session".into());
                }
                fs.write_atomic(path, bytes)
                    .map_err(|error| error.to_string())?;
                Ok(Version::Native(Some(Sha256::digest(bytes).into())))
            }
            Version::Conditional(version) => {
                match fs
                    .write_if_version(path, version.as_ref(), bytes)
                    .map_err(|error| error.to_string())?
                {
                    WriteOutcome::Committed(version) => Ok(Version::Conditional(Some(version))),
                    WriteOutcome::Conflict { .. } => {
                        Err("session snapshot changed; reopen the session".into())
                    }
                    WriteOutcome::Unknown => {
                        Err("session snapshot commit outcome is unknown; reopen the session".into())
                    }
                }
            }
        }
    }
}
