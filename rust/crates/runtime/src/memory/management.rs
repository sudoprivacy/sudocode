//! User-directed edits of existing, agent-local memory documents. Directory
//! selection stays inside the engine, including for a remote ACP client.

use std::io;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::MemoryContext;
use crate::fs_backend::{FsBackend, ManagedRoot, WriteOutcome};

const MAX_DOCUMENT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum MemoryOperation {
    List,
    Read {
        id: String,
    },
    Replace {
        id: String,
        revision: String,
        content: String,
    },
    Delete {
        id: String,
        revision: String,
    },
}

impl MemoryOperation {
    #[must_use]
    pub fn is_write(&self) -> bool {
        matches!(self, Self::Replace { .. } | Self::Delete { .. })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum MemoryResult {
    List {
        ids: Vec<String>,
    },
    Document {
        id: String,
        revision: String,
        content: String,
    },
    Deleted,
    Conflict,
    Missing,
    Unavailable,
}

fn valid_name(name: &str) -> bool {
    name.len() <= 255
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && name.to_ascii_lowercase().ends_with(".md")
}

fn revision(id: &str, body: &[u8]) -> String {
    format!(
        "{:x}",
        Sha256::new()
            .chain_update(id)
            .chain_update([0])
            .chain_update(body)
            .finalize()
    )
}

fn document(id: String, content: String) -> MemoryResult {
    MemoryResult::Document {
        revision: revision(&id, content.as_bytes()),
        id,
        content,
    }
}

fn operate(fs: &dyn FsBackend, root: &str, op: MemoryOperation) -> io::Result<MemoryResult> {
    let meta = fs.symlink_metadata(root)?;
    if !meta.is_dir || meta.is_symlink {
        return Ok(MemoryResult::Unavailable);
    }
    let id = match &op {
        MemoryOperation::List => {
            let mut ids: Vec<_> = fs
                .readdir(root)?
                .into_iter()
                .filter(|item| !item.is_dir && valid_name(&item.name))
                .map(|item| item.name)
                .collect();
            ids.sort_unstable();
            return Ok(MemoryResult::List { ids });
        }
        MemoryOperation::Read { id }
        | MemoryOperation::Replace { id, .. }
        | MemoryOperation::Delete { id, .. } => id,
    };
    if !valid_name(id)
        || matches!(&op, MemoryOperation::Replace {content, ..} if content.len() > MAX_DOCUMENT_BYTES)
    {
        return Ok(MemoryResult::Unavailable);
    }
    let path = fs.join_path(root, id);
    // Coordinate dashboard writers across sessions, including delete. File
    // tools are independent writers, so additionally use native CAS for VFS.
    let lease = if op.is_write() {
        let key = fs.join_path(root, ".memory-edit.lock");
        if fs
            .symlink_metadata(&key)
            .is_ok_and(|m| m.is_symlink || !m.is_file)
        {
            return Ok(MemoryResult::Unavailable);
        }
        let Some(guard) = fs.try_lock(&key, 30_000)? else {
            return Ok(MemoryResult::Conflict);
        };
        Some(guard)
    } else {
        None
    };
    let meta = fs.symlink_metadata(&path)?;
    if !meta.is_file || meta.is_symlink || meta.len > MAX_DOCUMENT_BYTES as u64 {
        return Ok(MemoryResult::Unavailable);
    }
    // Ordinary managed memory mounts can expose advisory locking and atomic
    // publication without versioned reads. Select the protocol before writing.
    // A failed or uncertain conditional write is never retried as a plain write.
    let snapshot = if matches!(op, MemoryOperation::Replace { .. })
        && fs.managed_root(ManagedRoot::Memory).is_some()
    {
        match fs.read_versioned(&path) {
            Ok(Some(snapshot)) => Some(snapshot),
            Ok(None) => return Ok(MemoryResult::Missing),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => None,
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let (bytes, version) = match snapshot {
        Some((data, token)) => (data, Some(token)),
        None => (fs.read(&path)?, None),
    };
    if let Some(guard) = lease {
        if !guard.renew()? {
            return Ok(MemoryResult::Conflict);
        }
        return mutate(fs, &path, op, &bytes, version, guard.as_ref());
    }
    match op {
        MemoryOperation::Read { id } if bytes.len() <= MAX_DOCUMENT_BYTES => Ok(document(
            id,
            String::from_utf8(bytes).map_err(io::Error::other)?,
        )),
        _ => Ok(MemoryResult::Unavailable),
    }
}

fn mutate(
    fs: &dyn FsBackend,
    path: &str,
    op: MemoryOperation,
    bytes: &[u8],
    version: Option<crate::fs_backend::VersionToken>,
    guard: &dyn crate::fs_backend::FsLock,
) -> io::Result<MemoryResult> {
    if bytes.len() > MAX_DOCUMENT_BYTES || std::str::from_utf8(bytes).is_err() {
        return Ok(MemoryResult::Unavailable);
    }
    let (MemoryOperation::Delete {
        id,
        revision: expected,
    }
    | MemoryOperation::Replace {
        id,
        revision: expected,
        ..
    }) = &op
    else {
        return Ok(MemoryResult::Unavailable);
    };
    if revision(id, bytes) != *expected {
        return Ok(MemoryResult::Conflict);
    }
    if version.is_none() {
        let m = fs.symlink_metadata(path)?;
        if m.is_symlink
            || !m.is_file
            || m.len != bytes.len() as u64
            || fs.read(path)? != bytes
            || !guard.renew()?
        {
            return Ok(MemoryResult::Conflict);
        }
    }
    match op {
        MemoryOperation::List | MemoryOperation::Read { .. } => unreachable!(),
        MemoryOperation::Delete { .. } => {
            fs.delete(path)?;
            Ok(MemoryResult::Deleted)
        }
        MemoryOperation::Replace { id, content, .. } => {
            match version {
                Some(token) => {
                    match fs.write_if_version(path, Some(&token), content.as_bytes())? {
                        WriteOutcome::Committed(_) => {}
                        WriteOutcome::Conflict { .. } => return Ok(MemoryResult::Conflict),
                        WriteOutcome::Unknown => return Ok(MemoryResult::Unavailable),
                    }
                }
                None => fs.write_atomic(path, content.as_bytes())?,
            }
            Ok(document(id, content))
        }
    }
}

/// No global, legacy or sub-agent memory is made available here.
#[must_use]
pub fn manage(context: &MemoryContext, fs: &dyn FsBackend, op: MemoryOperation) -> MemoryResult {
    let list = matches!(op, MemoryOperation::List);
    match operate(fs, &context.memory_dir.to_string_lossy(), op) {
        Ok(result) => result,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if list {
                MemoryResult::List { ids: vec![] }
            } else {
                MemoryResult::Missing
            }
        }
        Err(_) => MemoryResult::Unavailable,
    }
}
