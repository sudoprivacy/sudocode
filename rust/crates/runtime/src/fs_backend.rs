//! Unified filesystem backend trait.
//!
//! Abstracts file operations so sudo-code works identically whether running
//! standalone (`StdFsBackend` → `std::fs`), in-process inside nexusd
//! (`KernelFsBackend` → kernel syscalls), or remote (`NexusVfsClient` → gRPC).
//!
//! Cold paths (session persistence, config loading) use `Arc<dyn FsBackend>`
//! for simplicity. Hot paths (tool-facing `file_ops`) take `&dyn FsBackend`
//! to avoid the Arc overhead.

use std::io;
use std::sync::Arc;

use crate::workspace_root::current_workspace_root;
use crate::zone_context::{ContextSource, HostZoneContext, ResourceAccessKind, ZoneAuthError};
use kernel::core::agents::registry::AgentDescriptor;
use kernel::kernel::conditional_content::{
    ConditionalContentError, ConditionalContentResult, VersionedContent,
};
use kernel::kernel::convenience::KernelConvenience;
use kernel::kernel::syscall::ReaddirOpts;
use kernel::kernel::{Kernel, KernelError, OperationContext, StatResult};
use kernel::meta_store::{DT_LINK, DT_STREAM};
use kernel::Permission;

mod conditional_content;
mod record_log;
pub use record_log::{RecordLog, RecordLogMode};

/// A stable transcript view that can be rewound for format detection.
pub trait SnapshotReader: io::Read + io::Seek {
    /// Formats that need the complete object can consume an already materialized snapshot.
    fn into_bytes(mut self: Box<Self>) -> io::Result<Vec<u8>> {
        self.rewind()?;
        let mut bytes = Vec::new();
        self.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}

impl SnapshotReader for std::fs::File {}

impl SnapshotReader for io::Cursor<Vec<u8>> {
    fn into_bytes(self: Box<Self>) -> io::Result<Vec<u8>> {
        Ok((*self).into_inner())
    }
}

/// An exclusive backend lock. Dropping the handle releases ownership.
/// Renewal returning false means ownership was lost and writes must stop.
pub trait FsLock: Send + Sync {
    fn renew(&self) -> io::Result<bool>;
}

struct BackendLock {
    renew: Box<dyn Fn() -> io::Result<bool> + Send + Sync>,
    release: Box<dyn Fn() + Send + Sync>,
}

impl FsLock for BackendLock {
    fn renew(&self) -> io::Result<bool> {
        (self.renew)()
    }
}

impl Drop for BackendLock {
    fn drop(&mut self) {
        (self.release)();
    }
}

struct HostLock {
    _file: std::fs::File,
}

impl FsLock for HostLock {
    fn renew(&self) -> io::Result<bool> {
        Ok(true)
    }
}

fn atomic_temp_path(path: &str) -> String {
    format!("{path}.tmp.{}", uuid::Uuid::new_v4())
}

fn write_atomic_staged<F: FsBackend + ?Sized>(fs: &F, path: &str, data: &[u8]) -> io::Result<()> {
    let temp = atomic_temp_path(path);
    let result = fs.write(&temp, data).and_then(|()| fs.rename(&temp, path));
    if result.is_err() {
        let _ = fs.delete(&temp);
    }
    result
}

pub use contracts::{VersionToken, WriteOutcome};

// ---------------------------------------------------------------------------
// Metadata types
// ---------------------------------------------------------------------------

/// Filesystem metadata returned by [`FsBackend::stat`].
#[derive(Debug, Clone)]
pub struct FsMetadata {
    pub len: u64,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
    pub modified: Option<std::time::SystemTime>,
}

fn modification_time(milliseconds: Option<i64>) -> Option<std::time::SystemTime> {
    milliseconds.and_then(|ms| {
        let duration = std::time::Duration::from_millis(ms.unsigned_abs());
        if ms < 0 {
            std::time::UNIX_EPOCH.checked_sub(duration)
        } else {
            std::time::UNIX_EPOCH.checked_add(duration)
        }
    })
}

/// Directory entry returned by [`FsBackend::readdir`].
#[derive(Debug, Clone)]
pub struct FsDirEntry {
    pub name: String,
    pub is_dir: bool,
}

// ---------------------------------------------------------------------------
// FsBackend trait
// ---------------------------------------------------------------------------

/// A stored concern whose ROOT the backend decides.
///
/// One enum and one method rather than one method per concern. With two it was
/// tolerable; with memory it would have been three bodies each repeating the same
/// host-or-VFS decision, so "where does a co-hosted agent's world live" would
/// have had three answers that could disagree. Here it is one match per backend:
/// adding a concern is a variant plus an arm, and the compiler requires both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedRoot {
    /// Session transcripts.
    Sessions,
    /// Sub-agents this session spawns: their manifests, outputs and resumable
    /// sessions.
    SubAgents,
    /// Remembered context.
    Memory,
    /// The session's todo list.
    Todos,
}

/// Names of the per-agent subtrees sudocode creates under the agents base.
///
/// The BASES belong to nexus-vfs, which owns the VFS namespace
/// (`a2a::A2A_INBOX_BASE`, `contracts::SESSIONS_BASE`); these two leaves are
/// sudocode's own, so they are named once, here, beside the match that uses
/// them. They are the siblings of `a2a::AGENT_CONVERSATIONS_SEGMENT` and belong
/// next to it if that crate ever owns them.
const SUBAGENTS_SEGMENT: &str = "/subagents";
const MEMORY_SEGMENT: &str = "/memory";

/// Where a managed agent's state of each concern lives in the VFS namespace.
/// One definition for every backend that hosts managed agents, so a session
/// is found at the same path whichever host serves it.
fn managed_vfs_root(agent: Option<&str>, concern: ManagedRoot) -> Option<String> {
    // Under the agent. Keyed by the agent rather than by a workspace path,
    // which is what stops two agents on one daemon from colliding — the host
    // paths these replace are derived from the daemon's own directory, which
    // every co-hosted agent shares.
    let subtree =
        |segment: &str| agent.map(|agent| format!("{}/{agent}{segment}", a2a::A2A_INBOX_BASE));
    match concern {
        // Flat and session-id-keyed: no `.scode`, no `workspace_hash`,
        // because isolation here is policy plus `owner`, not path.
        ManagedRoot::Sessions => Some(contracts::SESSIONS_BASE.to_string()),
        ManagedRoot::SubAgents => subtree(SUBAGENTS_SEGMENT),
        ManagedRoot::Memory => subtree(MEMORY_SEGMENT),
        // Beside the agent's other state rather than in a subtree of its own:
        // a todo list is one small file, and a directory per file is a
        // namespace nobody browses.
        ManagedRoot::Todos => subtree(""),
    }
}

/// Managed process mounts change on each attach. Relative paths resolve
/// through the live backend, so the prompt and its cache key can use `.`
/// without naming a stale process. This is never used to authorize file I/O.
#[must_use]
pub fn prompt_workspace<'a>(fs: &dyn FsBackend, root: &'a str) -> &'a str {
    let process_mount = root
        .strip_prefix("/proc/")
        .and_then(|path| path.strip_suffix("/workspace"))
        .is_some_and(|pid| !pid.is_empty() && !pid.contains('/'));
    if process_mount && fs.managed_root(ManagedRoot::Sessions).is_some() {
        "."
    } else {
        root
    }
}

/// A migrated stream binds a producer's request ID to one exact frame.
/// An error, including Unsupported, never permits an ordinary append.
pub trait StreamAppender: Send + Sync {
    /// Next record offset on the authorized transcript, before first submission.
    ///
    /// # Errors
    /// Refuse non-streams and unavailable observations. Never invent a tail.
    fn observed_tail(&self, path: &str) -> io::Result<u64>;

    /// Return the original frame offset, including zero on a fresh stream.
    ///
    /// # Errors
    /// The request was refused, or its commit could not be confirmed.
    fn write_stream_once(
        &self,
        path: &str,
        data: &[u8],
        request_id: &[u8],
    ) -> Result<u64, ConditionalContentError>;
}

// Bind the send and receive sides to one transport and one authenticated
// principal. Only an explicit Busy is a standby result.
pub(crate) trait PeerStreamBackend: FsBackend + StreamAppender {
    fn receiver_zone(&self, actor: &str) -> Result<&str, String>;

    fn claim_streams(&self) -> Result<a2a::RemoteReceiver<'static>, a2a::ReceiveError>;

    fn receive_streams(&self, actor: &str) -> Result<Option<a2a::RemoteReceiver<'static>>, String> {
        let zone = self.receiver_zone(actor)?;
        let claim = self.claim_streams();
        let owner = match claim {
            Ok(owner) => owner,
            Err(a2a::ReceiveError::Busy) => return Ok(None),
            Err(error) => return Err(format!("stream receiver claim: {error:?}")),
        };
        if owner.actor() != actor || owner.zone() != zone {
            let release = owner.release();
            return Err(format!(
                "stream receiver binding mismatch, release: {release:?}"
            ));
        }
        Ok(Some(owner))
    }
}

fn peer_zone(context: &HostZoneContext) -> Result<&str, String> {
    if context.has_resource_restriction()
        || !matches!(context.source(), ContextSource::TrustedLocal)
    {
        return Err(
            "stream receiving requires an unrestricted authenticated peer transport".into(),
        );
    }
    context
        .zone_id()
        .ok_or_else(|| "missing receiver zone".into())
}

/// Unified filesystem abstraction.
///
/// Every method mirrors a common `std::fs` operation. Implementations must be
/// thread-safe so a single backend can be shared across the runtime.
pub trait FsBackend: Send + Sync + std::any::Any {
    /// Open complete durable records. Reopening a Nexus log requires a trusted
    /// initialization binding to a fresh WAL path with unlimited retention.
    fn record_log(&self, _path: &str, _mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "backend has no durable atomic record log",
        ))
    }

    /// True only for locks that exclude a previous writer until it exits.
    /// Expiring advisory leases do not meet the completion-journal contract.
    fn fenced_locks(&self) -> bool {
        false
    }
    /// Try an atomic exclusive claim. Unsupported backends must fail explicitly.
    fn try_lock(&self, _path: &str, _ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "backend has no atomic lock",
        ))
    }
    /// Repair an incomplete final JSONL append while its commit lock is held.
    /// Backends with atomic append frames use their native recovery semantics.
    fn recover_append_log(&self, _path: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "append-log recovery unavailable",
        ))
    }
    /// The content of `path` with the version it was read at, both from the
    /// same committed version; `None` when the path does not exist.
    ///
    /// A backend without an atomic conditional write answers `Unsupported`.
    fn read_versioned(&self, _path: &str) -> io::Result<Option<(Vec<u8>, VersionToken)>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "backend has no conditional write",
        ))
    }
    /// Write `data` only if `path` is still at `expected` (`None`: only if it
    /// does not exist), as one atomic step.
    ///
    /// A backend that cannot do this atomically answers `Unsupported`. It must
    /// never fall back to an unconditional write, which would let a stale
    /// holder overwrite the current one.
    fn write_if_version(
        &self,
        _path: &str,
        _expected: Option<&VersionToken>,
        _data: &[u8],
    ) -> io::Result<WriteOutcome> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "backend has no conditional write",
        ))
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>>;
    /// Read a complete view coordinated with backend record writers.
    /// Atomic object and framed-stream backends use their ordinary read.
    fn read_snapshot(&self, path: &str) -> io::Result<Vec<u8>> {
        self.read(path)
    }
    fn open_snapshot(&self, path: &str) -> io::Result<Box<dyn SnapshotReader>> {
        Ok(Box::new(io::Cursor::new(self.read_snapshot(path)?)))
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()>;
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()>;
    /// Selected locally by a migrated backend, never by probing a live writer.
    fn stream_appender(&self) -> Option<&dyn StreamAppender> {
        None
    }
    fn delete(&self, path: &str) -> io::Result<()>;
    /// Remove an owned directory tree without following links to other objects.
    fn remove_dir_all(&self, _path: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "backend has no directory tree removal",
        ))
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata>;
    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>>;
    /// Only a missing entry is false. Admission and storage failures are errors.
    fn exists(&self, path: &str) -> io::Result<bool> {
        match self.stat(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
    fn create_dir_all(&self, path: &str) -> io::Result<()>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn canonicalize(&self, path: &str) -> io::Result<String>;
    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata>;

    /// Convenience: read a file and decode as UTF-8.
    fn read_to_string(&self, path: &str) -> io::Result<String> {
        let bytes = self.read(path)?;
        String::from_utf8(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8"))
    }

    /// Atomic write: write to a temporary file then rename into place.
    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        write_atomic_staged(self, path, data)
    }

    /// Create `path` as an append-only log, ready for [`FsBackend::append`].
    ///
    /// The default creates an empty regular file (host FS / VFS `DT_REG`),
    /// which `append` then extends. Backends with a native append-log
    /// primitive override this — [`KernelFsBackend`] creates a durable
    /// `DT_STREAM` so `append` becomes an O(1) frame write. `retention` is the
    /// cold-storage budget in bytes for backends that spill cold segments
    /// out of the hot tier (`0` = keep-forever); regular-file backends
    /// ignore it.
    fn create_append_log(&self, path: &str, _retention: u64) -> io::Result<()> {
        if !self.exists(path)? {
            if let Some(parent) = std::path::Path::new(path).parent() {
                let _ = self.create_dir_all(&parent.to_string_lossy());
            }
            self.write(path, b"")?;
        }
        Ok(())
    }

    /// True when `path` is a native append-log (e.g. a VFS `DT_STREAM`) for
    /// which `append` is an O(1) frame write and snapshot rewrite / rotation
    /// do not apply. Regular-file backends return `false`.
    fn is_append_stream(&self, _path: &str) -> io::Result<bool> {
        Ok(false)
    }

    /// Whether [`Self::create_append_log`] makes a log this backend frames
    /// itself, one record per append. A backend that keeps append logs as
    /// plain files answers false.
    fn frames_append_logs(&self) -> bool {
        false
    }

    /// Where `concern` is stored, when this backend imposes its own namespace.
    ///
    /// `None` — every host backend, for every concern — means the caller keeps
    /// its own layout: `<cwd>/.scode/sessions/<workspace_hash>/`,
    /// `<workspace>/.sudocode-agents/`, `$HOME/.scode/projects/<slug>/memory`.
    /// A VFS backend answers with a place inside the namespace it serves.
    ///
    /// This is what makes a root swap **with the backend**: callers ask rather
    /// than hardcode, so pointing sessions, sub-agents or memory at nexus is a
    /// backend swap and not three code changes to remember.
    fn managed_root(&self, _concern: ManagedRoot) -> Option<String> {
        None
    }

    /// A standalone session may use a mounted workspace for tools but a
    /// different store for durable history. By default keep the original
    /// backend, including for unscoped remote backends without a managed root.
    fn standalone_session_fs(&self, _path: &str) -> io::Result<Option<Arc<dyn FsBackend>>> {
        Ok(None)
    }

    /// Create a link `alias` → `target` (a pointer, not a byte-copy).
    ///
    /// # The NAME is the cross-backend contract; the SHAPE is not
    ///
    /// Every backend must make `alias` appear in a `readdir` of its parent, because
    /// that listing is what the chat-list index is FOR — a receiver enumerates its
    /// conversations by name and derives the transcript from the peer name, never from
    /// this entry's content or type. What the entry IS differs by backend and callers
    /// must not branch on it:
    ///
    /// * the VFS (`KernelFsBackend`, `NexusVfsFsBackend`) makes a real `DT_LINK`, the
    ///   destination in metadata — which a mount with no content store keeps, while it
    ///   drops bytes;
    /// * a host FS uses an unprivileged Unix symlink or Windows directory junction,
    ///   with a pointer file fallback when the platform cannot create that link.
    ///   The fallback supports indexes through `read_link`, not ordinary path
    ///   traversal by shell or Git tools.
    ///
    /// [`Self::read_link`] resolves both the native link and pointer-file shapes.
    /// Removing an alias must leave its target intact. None of these link types
    /// provides reference-counted reclamation of managed temporary objects.
    ///
    /// The default is a no-op so a backend with no namespace of its own stays silent —
    /// but a backend that serves a chat list MUST override it, or the index is empty and
    /// nothing errors.
    fn link(&self, _alias: &str, _target: &str) -> io::Result<()> {
        Ok(())
    }

    /// Resolve a link `alias` back to the `target` it points at — the follow
    /// half of [`Self::link`]. The two are a pair: a backend that plants links
    /// must be able to follow them, or callers see one behaviour on the VFS and
    /// a silently different one on a host FS (the `link` docstring's failure
    /// mode, one level up). On the VFS this reads the `DT_LINK` target; on a
    /// host FS it reads back the pointer file `link` wrote. The default errors
    /// so a backend that plants no links also follows none, rather than
    /// pretending a missing link resolved.
    fn read_link(&self, alias: &str) -> io::Result<String> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("read_link unsupported by this backend: {alias}"),
        ))
    }

    /// The absolute working root that relative paths resolve against and
    /// that `glob` / `grep` fall back to when given no explicit path.
    /// `StdFsBackend` → the process cwd; `KernelFsBackend` → the agent's
    /// VFS workspace; the gRPC backend → the server root.
    fn working_root(&self) -> io::Result<String> {
        Ok(String::from("/"))
    }

    /// Resolve `path` to the absolute, backend-native form the other
    /// methods expect. Relative paths resolve against [`FsBackend::working_root`].
    ///
    /// The default is a pure *lexical* resolution (no host filesystem
    /// touch) suitable for VFS / remote backends whose namespaces are
    /// already canonical and whose paths must NOT be canonicalised against
    /// the host — `StdFsBackend` overrides it with `current_dir` +
    /// `canonicalize` host semantics.
    fn normalize(&self, path: &str) -> io::Result<String> {
        lexical_join(&self.working_root()?, path)
    }

    /// Like [`FsBackend::normalize`] but tolerates a missing final
    /// component (write targets whose leaf does not yet exist). The lexical
    /// default already tolerates missing paths; `StdFsBackend` overrides
    /// for host canonicalisation that falls back when the leaf is absent.
    fn normalize_allow_missing(&self, path: &str) -> io::Result<String> {
        self.normalize(path)
    }

    /// Join a directory path and a child name in the backend's NATIVE path
    /// form. The default is forward-slash (VFS / remote). `StdFsBackend`
    /// overrides with the host separator — critical on Windows, where a
    /// verbatim `\\?\C:\…` base (what `canonicalize` yields) rejects a
    /// forward slash, so a `/`-joined child would be an unreadable path.
    /// Used by the `readdir`-composed `glob` / `grep` traversal to build
    /// child paths the other methods can then read.
    fn join_path(&self, dir: &str, name: &str) -> String {
        format!("{}/{}", dir.trim_end_matches(['/', '\\']), name)
    }

    /// Blocking tail read from an append-only log at `cursor`.
    ///
    /// Returns `(data, next_cursor, eof)`:
    /// - `data` — new bytes appended since `cursor` (empty when no new data
    ///   arrived before the deadline).
    /// - `next_cursor` — position to pass on the next call.
    /// - `eof` — `true` when the deadline expired with no new data.
    ///
    /// `block_ms = 0` is a non-blocking drain (return immediately).
    ///
    /// The default polls file size at 100ms intervals (cross-platform).
    /// `KernelFsBackend` overrides with the kernel's blocking `sys_read`.
    /// `NexusVfsFsBackend` uses the typed Read RPC with a bounded stream wait.
    fn tail_read(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> io::Result<(Vec<u8>, u64, bool)> {
        read_byte_tail(self, path, cursor, block_ms)
    }
}

/// The VFS path that names a HOST path.
///
/// A host directory mounted into the VFS needs exactly one VFS name, and that
/// name has to agree with what the model later writes: the host mounts a root
/// at `vfs_path_for_host_path(root)`, and every absolute path a tool is then
/// handed for a file under it resolves through the same rule. Two rules would
/// mean a file readable under one spelling and missing under the other.
///
/// The host filesystem, for a path that is a HOST path.
///
/// The filesystem that answers for a stored concern is the one that ROOTED it.
/// A backend answers [`FsBackend::managed_root`] with `Some` only for the
/// concerns it keeps inside its own namespace; `None` means the caller's own
/// layout, and those layouts are host paths — `$HOME/.scode/projects/<slug>/`,
/// `<workspace>/.sudocode-agents`, `$SUDOCODE_TODO_STORE`. An operator's
/// override is a host path for the same reason: it was typed on the host.
///
/// Reading them through the SESSION's filesystem is wrong, not merely
/// roundabout: a CLI session's kernel serves its workspace and nothing else, so
/// every path outside the workspace is refused. Memory came back empty and an
/// operator's store override was silently never written.
///
/// Zero-sized, so the handle is free; `_arc` exists for the callers that store
/// one rather than borrow it.
#[must_use]
pub fn host_fs() -> &'static (dyn FsBackend + 'static) {
    static HOST: StdFsBackend = StdFsBackend;
    &HOST
}

/// [`host_fs`] as a shareable handle. One `Arc` for the process: the backend is
/// zero-sized and the handle exists only to satisfy a shared signature.
#[must_use]
pub fn host_fs_arc() -> &'static Arc<dyn FsBackend> {
    static HOST: std::sync::OnceLock<Arc<dyn FsBackend>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| Arc::new(StdFsBackend))
}

/// On unix this is the identity — a host path already *is* a VFS path. On
/// Windows it is not: a host path carries a drive (`C:\a\b`) or a verbatim
/// prefix (`\\?\C:\a\b`, which is what `canonicalize` yields), and neither is
/// a VFS path. The drive becomes the leading segment (`/C/a/b`), which keeps
/// the mapping total and reversible.
///
/// The rule is deliberately NOT `cfg(windows)`-gated: a Linux test then proves
/// the Windows behaviour, and `C:…` is not a relative name any tool emits.
pub fn vfs_path_for_host_path(path: &std::path::Path) -> io::Result<String> {
    let as_str = path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("host path is not valid UTF-8: {}", path.display()),
        )
    })?;
    match host_absolute_as_vfs(as_str)? {
        Some(vfs) => Ok(collapse_lexically(&vfs)),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("host path is not absolute, so it names no VFS path: {as_str}"),
        )),
    }
}

/// `path`'s absolute VFS form, or `None` when `path` is relative.
///
/// Refusing the shapes it cannot map is the point. A UNC path has no drive to
/// lift and a drive-relative `C:x` has no root at all; treated as "relative"
/// either would be joined onto the workspace root and silently read a
/// different file than the caller named.
fn host_absolute_as_vfs(path: &str) -> io::Result<Option<String>> {
    // Windows accepts either separator spelling for the extended-length
    // prefix. Recognize it before the POSIX-root branch, or //?/C:/file
    // becomes /?/C:/file and misses the mounted /C drive.
    let bare = strip_host_verbatim_prefix(path).unwrap_or(path);
    if bare == path && path.starts_with('/') {
        return Ok(Some(path.to_string()));
    }
    let unsupported = |what: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} has no VFS path: {path}"),
        ))
    };
    if bare.starts_with(r"\\") {
        return unsupported("a UNC path");
    }
    let bytes = bare.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = &bare[2..];
        if !rest.is_empty() && !rest.starts_with(['/', '\\']) {
            return unsupported("a drive-relative path");
        }
        return Ok(Some(format!("/{}{rest}", bare[..1].to_ascii_uppercase())));
    }
    if bare != path {
        return unsupported("a verbatim path without a drive");
    }
    if bare.starts_with('\\') {
        return unsupported("a drive-less rooted path");
    }
    Ok(None)
}

/// Collapse `.` / `..` and emit forward-slash (VFS-native) separators.
///
/// A `..` that would escape is clamped at `/`: the VFS namespace has no
/// parent to walk into, so there is nothing above the root to reach.
fn collapse_lexically(path: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    for seg in path.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }
    format!("/{}", stack.join("/"))
}

/// Resolve `path` against `root` without touching any filesystem.
///
/// Absolute paths — VFS (`/a/b`) or host (`C:\a\b`, see
/// [`vfs_path_for_host_path`]) — are taken as themselves; relative paths are
/// joined onto `root`. This is the resolution the VFS-backed
/// [`KernelFsBackend`] uses; host paths go through `StdFsBackend`'s
/// `canonicalize` override instead.
fn lexical_join(root: &str, path: &str) -> io::Result<String> {
    let combined = match host_absolute_as_vfs(path)? {
        Some(abs) => abs,
        None => format!("{}/{}", root.trim_end_matches('/'), path),
    };
    Ok(collapse_lexically(&combined))
}

// Blanket impl: Arc<dyn FsBackend> delegates to the inner backend.
impl FsBackend for Arc<dyn FsBackend> {
    fn stream_appender(&self) -> Option<&dyn StreamAppender> {
        (**self).stream_appender()
    }
    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        (**self).record_log(path, mode)
    }

    fn fenced_locks(&self) -> bool {
        (**self).fenced_locks()
    }
    fn try_lock(&self, path: &str, ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        (**self).try_lock(path, ttl_ms)
    }
    fn recover_append_log(&self, path: &str) -> io::Result<()> {
        (**self).recover_append_log(path)
    }
    fn read_versioned(&self, path: &str) -> io::Result<Option<(Vec<u8>, VersionToken)>> {
        (**self).read_versioned(path)
    }
    fn write_if_version(
        &self,
        path: &str,
        expected: Option<&VersionToken>,
        data: &[u8],
    ) -> io::Result<WriteOutcome> {
        (**self).write_if_version(path, expected, data)
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        (**self).read(path)
    }
    fn read_snapshot(&self, path: &str) -> io::Result<Vec<u8>> {
        (**self).read_snapshot(path)
    }
    fn open_snapshot(&self, path: &str) -> io::Result<Box<dyn SnapshotReader>> {
        (**self).open_snapshot(path)
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        (**self).write(path, data)
    }
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        (**self).append(path, data)
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        (**self).delete(path)
    }
    fn remove_dir_all(&self, path: &str) -> io::Result<()> {
        (**self).remove_dir_all(path)
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        (**self).stat(path)
    }
    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        (**self).readdir(path)
    }
    fn exists(&self, path: &str) -> io::Result<bool> {
        (**self).exists(path)
    }
    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        (**self).create_dir_all(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        (**self).rename(from, to)
    }
    fn canonicalize(&self, path: &str) -> io::Result<String> {
        (**self).canonicalize(path)
    }
    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        (**self).symlink_metadata(path)
    }
    fn read_to_string(&self, path: &str) -> io::Result<String> {
        (**self).read_to_string(path)
    }
    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        (**self).write_atomic(path, data)
    }
    fn create_append_log(&self, path: &str, retention: u64) -> io::Result<()> {
        (**self).create_append_log(path, retention)
    }
    fn is_append_stream(&self, path: &str) -> io::Result<bool> {
        (**self).is_append_stream(path)
    }
    fn frames_append_logs(&self) -> bool {
        (**self).frames_append_logs()
    }
    fn managed_root(&self, concern: ManagedRoot) -> Option<String> {
        (**self).managed_root(concern)
    }
    fn standalone_session_fs(&self, path: &str) -> io::Result<Option<Arc<dyn FsBackend>>> {
        (**self).standalone_session_fs(path)
    }
    fn link(&self, alias: &str, target: &str) -> io::Result<()> {
        (**self).link(alias, target)
    }
    fn read_link(&self, alias: &str) -> io::Result<String> {
        (**self).read_link(alias)
    }
    fn working_root(&self) -> io::Result<String> {
        (**self).working_root()
    }
    fn normalize(&self, path: &str) -> io::Result<String> {
        (**self).normalize(path)
    }
    fn normalize_allow_missing(&self, path: &str) -> io::Result<String> {
        (**self).normalize_allow_missing(path)
    }
    fn join_path(&self, dir: &str, name: &str) -> String {
        (**self).join_path(dir, name)
    }
    fn tail_read(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> io::Result<(Vec<u8>, u64, bool)> {
        (**self).tail_read(path, cursor, block_ms)
    }
}

/// Byte-addressed fallback for object backends whose read returns the whole file.
fn read_byte_tail<B: FsBackend + ?Sized>(
    backend: &B,
    path: &str,
    cursor: u64,
    block_ms: u64,
) -> io::Result<(Vec<u8>, u64, bool)> {
    read_tail_with(cursor, block_ms, |_| {
        Ok(TailPayload::whole_file(backend.read(path)?, cursor))
    })
}

enum TailPayload {
    /// Regular-file bytes beginning at the requested cursor.
    Bytes(Vec<u8>),
    Frame(Vec<u8>, u64),
}

impl TailPayload {
    fn whole_file(mut bytes: Vec<u8>, cursor: u64) -> Self {
        if cursor == 0 {
            return Self::Bytes(bytes);
        }
        let start = usize::try_from(cursor).map_or(bytes.len(), |start| start.min(bytes.len()));
        Self::Bytes(bytes.split_off(start))
    }

    fn from_entry(entry_type: i32, data: Vec<u8>, next: u64) -> io::Result<Self> {
        match entry_type {
            kind if kind == i32::from(DT_STREAM) => Ok(Self::Frame(data, next)),
            kind if kind == i32::from(kernel::meta_store::DT_REG) => Ok(Self::Bytes(data)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "tail requires a file or stream",
            )),
        }
    }
}

/// The Read RPC has no bit distinguishing older whole-file `DT_REG` replies
/// from newer ones already sliced at the requested offset. Resolve that
/// ambiguity only for remote byte logs. The linked kernel already honors
/// byte offsets. Streams keep one read per frame on either backend.
fn read_rpc_tail_with(
    cursor: u64,
    block_ms: u64,
    mut read: impl FnMut(u64, u64) -> io::Result<TailPayload>,
) -> io::Result<(Vec<u8>, u64, bool)> {
    let mut offset = cursor;
    read_tail_with(cursor, block_ms, |wait_ms| loop {
        match read(offset, if offset == cursor { wait_ms } else { 0 })? {
            TailPayload::Bytes(_) if offset != 0 => offset = 0,
            TailPayload::Bytes(bytes) => return Ok(TailPayload::whole_file(bytes, cursor)),
            TailPayload::Frame(..) if offset != cursor => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "byte log became a stream during tail read",
                ))
            }
            frame @ TailPayload::Frame(..) => return Ok(frame),
        }
    })
}

/// Byte logs poll within one wait budget; framed reads carry their own cursor.
fn read_tail_with(
    cursor: u64,
    block_ms: u64,
    mut read: impl FnMut(u64) -> io::Result<TailPayload>,
) -> io::Result<(Vec<u8>, u64, bool)> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(block_ms);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let wait_ms = if block_ms == 0 {
            0
        } else {
            u64::try_from(remaining.as_millis())
                .unwrap_or(u64::MAX)
                .max(1)
        };
        match read(wait_ms) {
            Ok(TailPayload::Bytes(bytes)) if !bytes.is_empty() => {
                let next = cursor.checked_add(bytes.len() as u64).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "file cursor overflow")
                })?;
                return Ok((bytes, next, false));
            }
            Ok(TailPayload::Bytes(_)) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(TailPayload::Frame(bytes, next)) => {
                if next < cursor || (!bytes.is_empty() && next == cursor) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "stream read did not advance its cursor",
                    ));
                }
                let eof = bytes.is_empty() && next == cursor;
                return Ok((bytes, next, eof));
            }
        }
        if block_ms == 0 || std::time::Instant::now() >= deadline {
            return Ok((Vec::new(), cursor, true));
        }
        std::thread::sleep(
            std::time::Duration::from_millis(100)
                .min(deadline.saturating_duration_since(std::time::Instant::now())),
        );
    }
}

// ---------------------------------------------------------------------------
// StdFsBackend — zero-size, compiler inlines all methods
// ---------------------------------------------------------------------------

/// Standard-library filesystem backend for standalone CLI usage.
///
/// Zero-size struct — the compiler monomorphizes and inlines every call
/// down to a direct `std::fs` syscall wrapper with no indirection.
pub struct StdFsBackend;

/// The unprivileged OS link for this platform: a symlink on Unix, a junction on Windows.
///
/// Separated from the caller so the fallback decision reads as one line there. An error
/// is the caller's signal to fall back, not something to report — a filesystem without
/// reparse points is a legitimate place to run.
#[cfg(unix)]
fn platform_link(alias: &str, target: &str) -> io::Result<()> {
    std::os::unix::fs::symlink(target, alias)
}

/// Windows: a JUNCTION, not a symlink.
///
/// A symlink needs `SeCreateSymbolicLinkPrivilege` — administrator, or Developer Mode.
/// A junction needs nothing at all, can be created before its target exists, and reads
/// back as a link both to PowerShell (`LinkType: Junction`) and to POSIX-flavoured
/// tools. Verified non-elevated on Windows 11 before this was written.
///
/// Shelled out through `mklink /J` rather than `DeviceIoControl` with
/// `FSCTL_SET_REPARSE_POINT`: the reparse-buffer dance is dozens of lines of `unsafe`
/// around a hand-built `REPARSE_DATA_BUFFER`, for a call that runs once per conversation
/// on a provisioning path. `mklink` ships with Windows, so this adds no dependency, and
/// any failure lands in the same fallback as every other.
#[cfg(windows)]
fn platform_link(alias: &str, target: &str) -> io::Result<()> {
    let status = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J", alias, target])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "mklink /J {alias} -> {target} failed"
        )))
    }
}

impl FsBackend for StdFsBackend {
    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        Ok(Arc::new(record_log::NativeRecordLog::open(path, mode)?))
    }

    fn recover_append_log(&self, path: &str) -> io::Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        // Recovery mutates the same inode that snapshot readers lock.
        file.lock()?;
        let length = file.metadata()?.len();
        if length == 0 {
            return Ok(());
        }
        file.seek(SeekFrom::End(-1))?;
        let mut final_byte = [0];
        file.read_exact(&mut final_byte)?;
        if final_byte[0] == b'\n' {
            return Ok(());
        }
        let mut window = length.min(65536);
        loop {
            let offset = length - window;
            file.seek(SeekFrom::Start(offset))?;
            let mut bytes = vec![0; usize::try_from(window).map_err(io::Error::other)?];
            file.read_exact(&mut bytes)?;
            let newline = bytes.iter().rposition(|byte| *byte == b'\n');
            if newline.is_some() || offset == 0 {
                let start = newline.map_or(0, |position| position + 1);
                if serde_json::from_slice::<serde_json::Value>(&bytes[start..]).is_ok() {
                    file.seek(SeekFrom::End(0))?;
                    file.write_all(b"\n")?;
                } else {
                    file.set_len(offset + u64::try_from(start).map_err(io::Error::other)?)?;
                }
                file.sync_data()?;
                return Ok(());
            }
            window = window.saturating_mul(2).min(length);
        }
    }
    fn fenced_locks(&self) -> bool {
        true
    }
    fn tail_read(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> io::Result<(Vec<u8>, u64, bool)> {
        use std::io::{Read, Seek, SeekFrom};
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_millis(block_ms);
        let poll_interval = Duration::from_millis(100);

        loop {
            let len = match self.stat(path) {
                Ok(meta) => meta.len,
                Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e),
            };
            if len > cursor {
                let mut f = std::fs::File::open(path)?;
                f.seek(SeekFrom::Start(cursor))?;
                let length = usize::try_from(len - cursor).map_err(io::Error::other)?;
                let mut buf = vec![0u8; length];
                f.read_exact(&mut buf)?;
                return Ok((buf, len, false));
            }
            if block_ms == 0 || Instant::now() >= deadline {
                return Ok((vec![], cursor, true));
            }
            std::thread::sleep(poll_interval.min(deadline - Instant::now()));
        }
    }

    fn try_lock(&self, path: &str, _ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Keep this inode separate from the cursor file, which is replaced by rename.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Arc::new(HostLock { _file: file }))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        std::fs::read(path)
    }
    fn read_snapshot(&self, path: &str) -> io::Result<Vec<u8>> {
        record_log::read_native_snapshot(path)
    }
    fn open_snapshot(&self, path: &str) -> io::Result<Box<dyn SnapshotReader>> {
        Ok(Box::new(record_log::open_native_snapshot(path)?))
    }

    /// A real OS link where the platform gives one without privilege, else a small
    /// file holding the path it points at.
    ///
    /// Deliberately NOT the inherited no-op. An index built out of links is read back
    /// by LISTING it — the chat list that tells a receiver which conversations to tail
    /// is exactly that — so a backend that silently does nothing here yields an empty
    /// index and a receiver that hears nothing, with no error raised anywhere.
    ///
    /// # Why a real link, and why no privilege is needed for one
    ///
    /// This used to write a pointer file on every platform, because a native Windows
    /// symlink needs Developer Mode or admin. That reasoning held for symlinks and was
    /// applied one step too far: both platforms have an unprivileged answer.
    ///
    /// * Unix — `std::os::unix::fs::symlink` never needed a privilege.
    /// * Windows — a **junction** (a directory reparse point) needs none either, and it
    ///   can be created before its target exists. Verified non-elevated on Windows 11:
    ///   `LinkType: Junction`, and Git Bash reports it `lrwxrwxrwx` like a symlink.
    ///
    /// Elevating the daemon to get `SeCreateSymbolicLinkPrivilege` was the other option
    /// and is the wrong trade: it changes the ownership and ACL of everything the
    /// process creates, not just this entry, and it does nothing for a standalone CLI,
    /// which must not require an administrator.
    ///
    /// The pointer file remains as the fallback for when the platform call fails (a
    /// filesystem without reparse points, a target on another volume). [`Self::read_link`]
    /// reads both shapes, so a caller never learns which one it got — and entries
    /// written before this change are still followable.
    fn link(&self, alias: &str, target: &str) -> io::Result<()> {
        if let Some(parent) = std::path::Path::new(alias).parent() {
            std::fs::create_dir_all(parent)?;
        }
        // An existing entry is replaced: provisioning is idempotent, and a stale
        // pointer file would otherwise shadow the link we are asked to plant.
        if std::fs::symlink_metadata(alias).is_ok() {
            let _ = std::fs::remove_file(alias);
            let _ = std::fs::remove_dir(alias);
        }
        if platform_link(alias, target).is_ok() {
            return Ok(());
        }
        std::fs::write(alias, target)
    }

    /// Follow a link planted by [`Self::link`] — the target, whichever shape it is.
    ///
    /// A real link answers from `read_link`; a pointer file answers from its body. Both
    /// because the second is the fallback and also what entries written before real
    /// links look like, and a reader that handles one of them strands the other.
    fn read_link(&self, alias: &str) -> io::Result<String> {
        if let Ok(target) = std::fs::read_link(alias) {
            return Ok(target.to_string_lossy().into_owned());
        }
        let bytes = std::fs::read(alias)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        std::fs::write(path, data)
    }

    fn create_append_log(&self, path: &str, _retention: u64) -> io::Result<()> {
        // Either side may provision first. A check followed by an empty
        // write could truncate the other side's first successful append.
        let path = std::path::Path::new(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::File::create_new(path) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if std::fs::symlink_metadata(path)?.is_file() {
                    Ok(())
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            // Windows requires read access to lock an append handle.
            .read(cfg!(windows))
            .create(true)
            .append(true)
            .open(path)?;
        // Coordinate legacy appends with native snapshots and record writers.
        file.lock()?;
        file.write_all(data)
    }

    fn delete(&self, path: &str) -> io::Result<()> {
        // A Windows directory junction is removed as a directory entry. Never
        // traverse its target: removing a runtime alias must preserve the object.
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            if std::fs::symlink_metadata(path)?
                .file_type()
                .is_symlink_dir()
            {
                return std::fs::remove_dir(path);
            }
        }
        std::fs::remove_file(path)
    }

    fn remove_dir_all(&self, path: &str) -> io::Result<()> {
        std::fs::remove_dir_all(path)
    }

    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        let meta = std::fs::metadata(path)?;
        Ok(FsMetadata {
            len: meta.len(),
            is_dir: meta.is_dir(),
            is_file: meta.is_file(),
            is_symlink: false, // metadata() follows symlinks
            modified: meta.modified().ok(),
        })
    }

    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let entry = entry?;
            // `read_dir` hands back a whole directory block at a time, so an
            // entry it names can already be gone by the time we stat it — on
            // Unix `DirEntry::metadata` is a separate `lstat` and returns
            // `NotFound`. That is normal in any directory something else
            // writes to: a temp dir, a cache dir, a log dir another process is
            // rotating. It is not a reason to abandon the listing. Callers that
            // clean up by listing then deleting would silently stop cleaning
            // up, and the only symptom is disk that never comes back.
            //
            // Skip the vanished entry; report every other error, including
            // permission errors — dropping those would under-report a
            // directory we simply are not allowed to read, which is worse than
            // failing loudly.
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            entries.push(FsDirEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                is_dir: meta.is_dir(),
            });
        }
        Ok(entries)
    }

    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        std::fs::create_dir_all(path)
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn canonicalize(&self, path: &str) -> io::Result<String> {
        Ok(std::fs::canonicalize(path)?.to_string_lossy().into_owned())
    }

    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        let meta = std::fs::symlink_metadata(path)?;
        Ok(FsMetadata {
            len: meta.len(),
            is_dir: meta.is_dir(),
            is_file: meta.is_file(),
            is_symlink: meta.is_symlink(),
            modified: meta.modified().ok(),
        })
    }

    fn read_to_string(&self, path: &str) -> io::Result<String> {
        std::fs::read_to_string(path)
    }

    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        use std::io::Write;

        let temp = atomic_temp_path(path);
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&temp, path)?;
            #[cfg(unix)]
            {
                let parent = std::path::Path::new(path)
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| std::path::Path::new("."));
                std::fs::File::open(parent)?.sync_all()?;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }

    /// The turn's workspace root (see [`crate::workspace_root`]), which is
    /// the process cwd outside an ACP turn. Relative tool paths resolve
    /// against it, so concurrent sessions in different directories never
    /// see each other's files.
    fn working_root(&self) -> io::Result<String> {
        Ok(current_workspace_root()?.to_string_lossy().into_owned())
    }

    fn normalize(&self, path: &str) -> io::Result<String> {
        let candidate = if std::path::Path::new(path).is_absolute() {
            std::path::PathBuf::from(path)
        } else {
            current_workspace_root()?.join(path)
        };
        Ok(candidate.canonicalize()?.to_string_lossy().into_owned())
    }

    fn normalize_allow_missing(&self, path: &str) -> io::Result<String> {
        let candidate = if std::path::Path::new(path).is_absolute() {
            std::path::PathBuf::from(path)
        } else {
            current_workspace_root()?.join(path)
        };
        if let Ok(canonical) = candidate.canonicalize() {
            return Ok(canonical.to_string_lossy().into_owned());
        }
        if let Some(parent) = candidate.parent() {
            let canonical_parent = parent
                .canonicalize()
                .unwrap_or_else(|_| parent.to_path_buf());
            if let Some(name) = candidate.file_name() {
                return Ok(canonical_parent.join(name).to_string_lossy().into_owned());
            }
        }
        Ok(candidate.to_string_lossy().into_owned())
    }

    fn join_path(&self, dir: &str, name: &str) -> String {
        std::path::Path::new(dir)
            .join(name)
            .to_string_lossy()
            .into_owned()
    }
}

// ---------------------------------------------------------------------------
// KernelFsBackend — in-process kernel syscalls for nexusd
// ---------------------------------------------------------------------------

enum KernelPathView {
    Virtual,
    HostRoot(String),
    LocalWorkspace(std::path::PathBuf),
}

/// Kernel-backed filesystem for in-process execution inside nexusd.
/// Operations retain the caller's identity and pass through the kernel policy.
pub struct KernelFsBackend<K: KernelConvenience> {
    kernel: Arc<K>,
    ctx: OperationContext,
    zone_context: Option<HostZoneContext>,
    /// Absolute VFS path that relative tool paths resolve against and that
    /// `glob` / `grep` default to (e.g. `/proc/{pid}/workspace`).
    workspace_root: String,
    /// The tool-facing spelling. CLI files retain their host paths and state
    /// directories. A local workspace projects only its project directory;
    /// managed session streams, memory, and messaging keep their VFS paths.
    path_view: KernelPathView,
}

/// Host operations needed by the in-process filesystem adapter.
/// Implementations retain the caller's full identity and delegate to the kernel.
pub trait KernelFsAccess {
    /// Claim through the installed A2A service with the planted identity.
    fn claim_peer_receiver(
        self: Arc<Self>,
        ctx: &OperationContext,
    ) -> Result<a2a::RemoteReceiver<'static>, a2a::ReceiveError>;
    /// List direct children under the caller's zone, preserving directory errors.
    fn list_directory(
        &self,
        path: &str,
        ctx: &OperationContext,
    ) -> Result<Vec<(String, u8)>, KernelError>;

    fn read_versioned_content(
        &self,
        path: &str,
        ctx: &OperationContext,
    ) -> Result<Option<VersionedContent>, ConditionalContentError>;

    fn replace_content_if_version(
        &self,
        path: &str,
        ctx: &OperationContext,
        content: &[u8],
        expected_version: Option<&[u8]>,
    ) -> Result<ConditionalContentResult, ConditionalContentError>;

    /// Inspect through the kernel's I/O resolver, preserving operation authority.
    fn inspect_io_target(
        &self,
        path: &str,
        permission: Permission,
        ctx: &OperationContext,
    ) -> Result<kernel::kernel::IoTarget, KernelError>;

    fn check_fs_permission(
        &self,
        path: &str,
        permission: Permission,
        ctx: &OperationContext,
    ) -> Result<(), KernelError>;

    /// Resolve an authorized, reference-backed project directory for native
    /// execution. `None` means the route has no local filesystem view.
    fn local_workspace_directory(
        &self,
        path: &str,
        ctx: &OperationContext,
    ) -> Result<Option<std::path::PathBuf>, KernelError>;
}

impl KernelFsAccess for Kernel {
    fn claim_peer_receiver(
        self: Arc<Self>,
        ctx: &OperationContext,
    ) -> Result<a2a::RemoteReceiver<'static>, a2a::ReceiveError> {
        a2a::RemoteReceiver::claim_embedded(self, ctx.clone())
    }
    fn list_directory(
        &self,
        path: &str,
        ctx: &OperationContext,
    ) -> Result<Vec<(String, u8)>, KernelError> {
        self.sys_readdir_checked(path, &ctx.zone_id, false, ReaddirOpts::default())
    }

    fn read_versioned_content(
        &self,
        path: &str,
        ctx: &OperationContext,
    ) -> Result<Option<VersionedContent>, ConditionalContentError> {
        Kernel::read_versioned_content(self, path, ctx)
    }

    fn replace_content_if_version(
        &self,
        path: &str,
        ctx: &OperationContext,
        content: &[u8],
        expected_version: Option<&[u8]>,
    ) -> Result<ConditionalContentResult, ConditionalContentError> {
        Kernel::replace_content_if_version(self, path, ctx, content, expected_version)
    }

    fn inspect_io_target(
        &self,
        path: &str,
        permission: Permission,
        ctx: &OperationContext,
    ) -> Result<kernel::kernel::IoTarget, KernelError> {
        self.inspect_target(path, permission, ctx)
    }

    fn check_fs_permission(
        &self,
        path: &str,
        permission: Permission,
        ctx: &OperationContext,
    ) -> Result<(), KernelError> {
        self.check_permission(path, permission, ctx)
    }

    fn local_workspace_directory(
        &self,
        path: &str,
        ctx: &OperationContext,
    ) -> Result<Option<std::path::PathBuf>, KernelError> {
        // Resolve once. A lagging or remote volume cannot be treated as a
        // local directory miss, and both gates must see this exact backend.
        let route = self
            .vfs_router_arc()
            .try_route(path, &ctx.zone_id)
            .map_err(|error| KernelError::from_metastore(&error, error.to_string()))?;
        for permission in [Permission::Read, Permission::Write] {
            self.check_permission_with_route(path, route.as_ref(), permission, ctx)?;
        }
        let Some(route) = route else {
            return Ok(None);
        };
        let Some(backend) = route.backend else {
            return Ok(None);
        };
        let Some(physical) = backend.resolve_physical_path(&route.backend_path) else {
            return Ok(None);
        };
        let root = backend
            .resolve_physical_path("")
            .and_then(|path| path.canonicalize().ok())
            .ok_or_else(|| KernelError::IOError("workspace backend has no local root".into()))?;
        let ancestor = physical
            .ancestors()
            .find(|path| path.exists())
            .and_then(|path| path.canonicalize().ok())
            .ok_or_else(|| KernelError::IOError("workspace has no existing parent".into()))?;
        if !ancestor.starts_with(&root) {
            return Err(KernelError::PermissionDenied(
                "workspace directory escapes its backend root".into(),
            ));
        }
        self.mkdir(path, ctx, true, true)?;
        let physical = physical
            .canonicalize()
            .map_err(|error| KernelError::IOError(format!("workspace directory: {error}")))?;
        if !physical.starts_with(&root) || !physical.is_dir() {
            return Err(KernelError::PermissionDenied(
                "workspace directory escapes its backend root".into(),
            ));
        }
        Ok(Some(physical))
    }
}

impl<K: KernelConvenience + KernelFsAccess> KernelFsBackend<K> {
    /// Build a backend whose zone authority is unverified by construction.
    ///
    /// `new` is the raw seam: whatever the caller claims in `ctx`, nothing
    /// here elevates it to zone trust, so every operation stays behind the
    /// fail-closed `UnverifiedDelegationRef` gate. Trusted zone sources have
    /// their own constructors — [`Self::for_agent_descriptor`] (planted
    /// descriptor) and [`Self::for_standalone_session`] (standalone-local /
    /// host env).
    pub fn new(kernel: Arc<K>, ctx: OperationContext, workspace_root: impl Into<String>) -> Self {
        let zone_context = HostZoneContext::from_trusted_parts(
            &ctx.zone_id,
            None,
            None,
            ContextSource::UnverifiedDelegationRef,
        );
        Self {
            kernel,
            ctx,
            zone_context: Some(zone_context),
            workspace_root: workspace_root.into(),
            path_view: KernelPathView::Virtual,
        }
    }

    /// Build the backend a standalone CLI session drives.
    ///
    /// The context is the session's own agent identity — `is_admin=false`,
    /// `is_system=false`, subject=`agent` — exactly the shape main's
    /// `for_agent` gave the CLI: file tools are not system operations, and
    /// the kernel's permission gates and any audit row attribute the
    /// session's writes to the agent it names.
    ///
    /// With no hosted metadata, file tools address native mounts in the
    /// local root zone. A runner-supplied context applies its resource
    /// admission policy before the kernel call, including when incomplete.
    ///
    /// Two zones on purpose when env is present: `zone_context.zone_id`
    /// (the env zone) governs the zone contract (ResourceRef/scope
    /// matching), while `ctx.zone_id` ("root") governs kernel routing
    /// (the mounts live there) — a denial fires in `authorize_target`,
    /// before any syscall, so the two layers never conflict.
    pub fn for_standalone_session(
        kernel: Arc<K>,
        agent_name: &str,
        workspace_root: impl Into<String>,
    ) -> Self {
        let ctx = crate::agent_operation_context(agent_name, "root", agent_name);
        let env_ctx = crate::zone_context::host_zone_once().trusted_for_in_process_kernel();
        let zone_context = (env_ctx.source() != &ContextSource::Absent).then_some(env_ctx);
        Self {
            kernel,
            ctx,
            zone_context,
            workspace_root: workspace_root.into(),
            path_view: KernelPathView::Virtual,
        }
    }

    /// Build the co-host backend from the complete planted descriptor so its
    /// delegation reference participates in every target authorization.
    pub fn for_agent_descriptor(
        kernel: Arc<K>,
        desc: &AgentDescriptor,
        workspace_root: impl Into<String>,
    ) -> Self {
        let ctx = crate::agent_operation_context(&desc.owner_id, &desc.zone_id, &desc.name);
        Self {
            kernel,
            ctx,
            zone_context: Some(HostZoneContext::from_planted_descriptor(desc)),
            workspace_root: workspace_root.into(),
            path_view: KernelPathView::Virtual,
        }
    }

    /// Admit the caller spelling and the kernel-resolved I/O target.
    /// Resolution includes ancestor directory aliases and missing creation targets.
    fn authorize_target(&self, path: &str, access_kind: ResourceAccessKind) -> io::Result<()> {
        let path = self.to_kernel(path)?;
        let Some(zone_context) = &self.zone_context else {
            // An unhosted session operates on mounted local files. The kernel
            // still authorizes each operation as the session's agent.
            if path == contracts::SYSTEM_PATH_PREFIX.trim_end_matches('/')
                || contracts::is_system_path(&path)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "kernel-owned filesystem namespace",
                ));
            }
            return contracts::zone_path::validate_zone_path(&path)
                .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error));
        };
        admit_scope(zone_context, &path, access_kind)?;
        if zone_context.has_resource_restriction() {
            let target = self
                .kernel
                .inspect_io_target(&path, operation_permission(access_kind), &self.ctx)
                .map_err(kernel_err)?;
            admit_scope(zone_context, &target.path, access_kind)?;
        }
        Ok(())
    }

    /// Answer in the host's spelling, `host_root` being how the host names the
    /// directory this backend's `workspace_root` mounts.
    #[must_use]
    pub fn with_host_root(mut self, host_root: impl Into<String>) -> Self {
        self.path_view = KernelPathView::HostRoot(host_root.into());
        self
    }

    /// Expose a reference-backed project in the same spelling native commands
    /// use. Other VFS namespaces retain their paths and authorization.
    pub fn with_local_workspace(
        mut self,
        mount: impl Into<std::path::PathBuf>,
    ) -> io::Result<Self> {
        let mount = mount.into();
        if !mount.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a local workspace requires an absolute path",
            ));
        }
        self.path_view = KernelPathView::LocalWorkspace(std::path::PathBuf::from(
            host_lexical_join(&mount.to_string_lossy(), "."),
        ));
        Ok(self)
    }

    /// The VFS path a caller's `path` names.
    ///
    /// One entry point for every syscall in this backend, and idempotent: a
    /// path already in VFS form comes back unchanged, so a method that converts
    /// and then delegates to another does not convert twice. Relative paths
    /// resolve against the workspace root; a host-absolute path (`C:\a\b`) is
    /// mapped by [`vfs_path_for_host_path`]'s rule.
    fn to_kernel(&self, path: &str) -> io::Result<String> {
        if let KernelPathView::LocalWorkspace(mount) = &self.path_view {
            // Compare equivalent native prefixes before resolving `..`, so an
            // escaping caller still fails the workspace boundary below.
            let mount = native_path_for_matching(mount);
            let caller = native_path_for_matching(std::path::Path::new(path));
            if caller.starts_with(mount.as_ref()) {
                let normalized =
                    host_lexical_join(&mount.to_string_lossy(), &caller.to_string_lossy());
                let relative = std::path::Path::new(&normalized)
                    .strip_prefix(mount.as_ref())
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            "path escapes the local workspace",
                        )
                    })?;
                return lexical_join(
                    &self.workspace_root,
                    &relative.to_string_lossy().replace('\\', "/"),
                );
            }
        }
        lexical_join(&self.workspace_root, path)
    }

    fn authorize(&self, path: &str, permission: Permission) -> io::Result<()> {
        self.kernel
            .check_fs_permission(path, permission, &self.ctx)
            .map_err(kernel_err)
    }

    fn stat_entry(&self, path: &str) -> io::Result<Option<StatResult>> {
        self.kernel
            .try_stat(path, &self.ctx.zone_id)
            .map_err(kernel_err)
    }

    /// Turn a not-found into a transparent error when the cause is that no
    /// mount covers the path, rather than a missing file. `err` is the
    /// original not-found (its detail preserved for the missing-file case);
    /// `caller_path` is the path as the caller spelled it, `vfs` its routed
    /// form. Only reclassifies `NotFound`; every other error passes through.
    #[inline]
    fn explain_not_found(&self, caller_path: &str, vfs: &str, err: io::Error) -> io::Error {
        if err.kind() == io::ErrorKind::NotFound && !self.kernel.is_mounted(vfs, &self.ctx.zone_id)
        {
            return io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{caller_path} is outside this session's mounts \
                     (add its drive/root to mountRoots or additionalDirectories)"
                ),
            );
        }
        err
    }

    /// `<agents base>/<this agent>/<segment>` — a subtree of the agent itself.
    ///
    /// `None` when the context names no agent: a subtree keyed by an agent that
    /// does not exist would be one directory every anonymous caller shared,
    /// which is the bug this shape exists to prevent.
    /// A VFS path in the spelling this backend ANSWERS in.
    ///
    /// The inverse of [`Self::to_kernel`], needed by the one method that returns
    /// a path the kernel stored rather than one the caller passed: `read_link`
    /// reads back a `DT_LINK` target, which was converted on the way in.
    ///
    /// CLI drive conversion is asymmetric with the forward direction. Reading `C:\a\b` as
    /// drive-absolute is safe on any platform (no unix path looks like that), so
    /// the forward rule is platform-independent and a unix test proves the
    /// Windows branch. The reverse is not: `/C/a` is this mapping's output on
    /// Windows and an ordinary path on unix, so undoing it anywhere else would
    /// corrupt a perfectly good path.
    fn to_host(&self, vfs: &str) -> String {
        if let KernelPathView::LocalWorkspace(mount) = &self.path_view {
            if let Ok(relative) = std::path::Path::new(vfs).strip_prefix(&self.workspace_root) {
                if relative.as_os_str().is_empty() {
                    return mount.to_string_lossy().into_owned();
                }
                return mount.join(relative).to_string_lossy().into_owned();
            }
            return vfs.to_string();
        }
        if matches!(&self.path_view, KernelPathView::Virtual) {
            return vfs.to_string();
        }
        #[cfg(windows)]
        {
            let mut segments = vfs.trim_start_matches('/').splitn(2, '/');
            if let Some(drive) = segments.next() {
                if drive.len() == 1 && drive.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    let rest = segments.next().unwrap_or_default().replace('/', "\\");
                    return format!("{}:\\{rest}", drive.to_ascii_uppercase());
                }
            }
        }
        vfs.to_string()
    }

    /// Classify a target under the authority of the operation being performed.
    fn is_stream_entry(&self, path: &str, permission: Permission) -> io::Result<bool> {
        self.kernel
            .inspect_io_target(path, permission, &self.ctx)
            .map(|target| target.entry_type == Some(DT_STREAM))
            .map_err(kernel_err)
    }

    fn read_unchecked(&self, path: &str) -> io::Result<Vec<u8>> {
        read_complete_contents(|offset| {
            let result = self
                .kernel
                .sys_read(path, &self.ctx, 0, offset)
                .map_err(kernel_err)?;
            let is_stream = result.entry_type == DT_STREAM;
            let data = match result.data {
                Some(data) => data,
                None if is_stream => Vec::new(),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("{path}: no data"),
                    ))
                }
            };
            Ok(EntryRead {
                data,
                is_stream,
                next_offset: result.stream_next_offset.map_or(offset, |next| next as u64),
            })
        })
    }
}

fn operation_permission(access: ResourceAccessKind) -> Permission {
    match access {
        ResourceAccessKind::Read => Permission::Read,
        ResourceAccessKind::Write => Permission::Write,
    }
}

fn admit_scope(
    context: &HostZoneContext,
    path: &str,
    access: ResourceAccessKind,
) -> io::Result<()> {
    let capability = match access {
        ResourceAccessKind::Read => "zone.data.read",
        ResourceAccessKind::Write => "zone.data.write",
    };
    context
        .authorize_path_for(access, capability, path)
        .map(|_| ())
        .map_err(|error| io::Error::new(io::ErrorKind::PermissionDenied, error))
}

/// The resolved entry type and payload returned together by an authorized read.
struct EntryRead {
    data: Vec<u8>,
    is_stream: bool,
    next_offset: u64,
}

/// Read a regular object once, or concatenate stream frames through the live
/// tail. Classification uses the actual read target, including through links.
fn read_complete_contents(
    mut read: impl FnMut(u64) -> io::Result<EntryRead>,
) -> io::Result<Vec<u8>> {
    let first = read(0)?;
    if !first.is_stream {
        return Ok(first.data);
    }
    let mut first = Some(first);
    let mut contents = Vec::new();
    let mut offset = 0;
    loop {
        let entry = match first.take() {
            Some(first) => first,
            None => read(offset)?,
        };
        if !entry.is_stream {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stream entry type changed during read",
            ));
        }
        if entry.data.is_empty() && entry.next_offset == offset {
            return Ok(contents);
        }
        if entry.next_offset <= offset {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stream read did not advance its cursor",
            ));
        }
        contents.extend_from_slice(&entry.data);
        offset = entry.next_offset;
    }
}

/// Preserve the error kinds filesystem callers use for admission and creation.
fn kernel_err(error: KernelError) -> io::Error {
    let kind = match &error {
        KernelError::FileNotFound(_) => io::ErrorKind::NotFound,
        KernelError::PermissionDenied(_) => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, error)
}

impl<K: KernelConvenience + KernelFsAccess> PeerStreamBackend for KernelFsBackend<K> {
    fn receiver_zone(&self, actor: &str) -> Result<&str, String> {
        if self.ctx.agent_id.as_deref() != Some(actor)
            || self.ctx.user_id.is_empty()
            || !a2a::valid_agent_segment(actor)
            || std::env::var_os(crate::zone_context::ENV_NEXUS_RESOURCE_SCOPE).is_some()
        {
            return Err("invalid or scoped co-host peer identity".into());
        }
        let zone = peer_zone(self.zone_context.as_ref().ok_or("missing co-host zone")?)?;
        if zone != self.ctx.zone_id {
            return Err("co-host peer zone mismatch".into());
        }
        Ok(zone)
    }

    fn claim_streams(&self) -> Result<a2a::RemoteReceiver<'static>, a2a::ReceiveError> {
        Arc::clone(&self.kernel).claim_peer_receiver(&self.ctx)
    }
}

impl<K: KernelConvenience + KernelFsAccess> KernelFsBackend<K> {
    fn peer_stream_stat(&self, path: &str) -> io::Result<StatResult> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        if self.to_kernel(path)? != path || !crate::mailbox::is_conversation_transcript_path(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.authorize(path, Permission::Read)?;
        let stat = self.stat_entry(path)?.ok_or(io::ErrorKind::NotFound)?;
        if stat.entry_type != DT_STREAM {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(stat)
    }
}

impl KernelFsBackend<Kernel> {
    // Offline only. A frozen destination lets the writer compare its own
    // Raft receipt and the original frame without claiming a reader seat.
    pub(crate) fn restored_peer_frame(
        &self,
        actor: &str,
        path: &str,
        request: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        self.receiver_zone(actor).map_err(io::Error::other)?;
        let stat = self.peer_stream_stat(path)?;
        if stat.stream_capacity != Some(a2a::DURABLE_TRANSCRIPT_RETENTION as u64) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let Some(offset) = self
            .kernel
            .stream_append_offset(path, &self.ctx, request)
            .map_err(kernel_err)?
        else {
            return Ok(None);
        };
        let (data, next, eof) = self.tail_read(path, offset, 0)?;
        if offset >= stat.size || eof || offset.checked_add(1) != Some(next) {
            return Err(io::Error::other("incomplete restored stream receipt"));
        }
        Ok(Some(data))
    }
}

impl<K: KernelConvenience + KernelFsAccess> StreamAppender for KernelFsBackend<K> {
    fn observed_tail(&self, path: &str) -> io::Result<u64> {
        Ok(self.peer_stream_stat(path)?.size)
    }

    fn write_stream_once(
        &self,
        path: &str,
        data: &[u8],
        request_id: &[u8],
    ) -> Result<u64, ConditionalContentError> {
        let target = self
            .authorize_target(path, ResourceAccessKind::Write)
            .and_then(|()| self.to_kernel(path))
            .map_err(|error| {
                ConditionalContentError::Failed(KernelError::PermissionDenied(error.to_string()))
            })?;
        if target != path || !crate::mailbox::is_conversation_transcript_path(path) {
            return Err(ConditionalContentError::Unsupported);
        }
        self.kernel
            .write_stream_once(path, &self.ctx, data, request_id)
    }
}

impl<K: KernelConvenience + KernelFsAccess + Send + Sync + 'static> FsBackend
    for KernelFsBackend<K>
{
    fn read_versioned(&self, path: &str) -> io::Result<Option<(Vec<u8>, VersionToken)>> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        let path = self.to_kernel(path)?;
        conditional_content::read(self.kernel.read_versioned_content(&path, &self.ctx))
    }

    fn write_if_version(
        &self,
        path: &str,
        expected: Option<&VersionToken>,
        data: &[u8],
    ) -> io::Result<WriteOutcome> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = self.to_kernel(path)?;
        conditional_content::write(self.kernel.replace_content_if_version(
            &path,
            &self.ctx,
            data,
            expected.map(|token| token.0.as_slice()),
        ))
    }

    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        record_log::open_kernel(self, path, mode)
    }

    fn try_lock(&self, path: &str, ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = self.to_kernel(path)?;
        self.kernel
            .check_fs_permission(&path, Permission::Write, &self.ctx)
            .map_err(kernel_err)?;
        let ttl_secs = ttl_ms / 1000 + 1;
        let Some(id) = self
            .kernel
            .sys_lock(&path, "", 1, ttl_secs, &self.ctx.user_id)
            .map_err(kernel_err)?
        else {
            return Ok(None);
        };
        let kernel = Arc::clone(&self.kernel);
        let renew_kernel = Arc::clone(&kernel);
        let renew_path = path.clone();
        let renew_id = id.clone();
        let renew_ctx = self.ctx.clone();
        let release_ctx = self.ctx.clone();
        Ok(Some(Arc::new(BackendLock {
            renew: Box::new(move || {
                renew_kernel
                    .check_fs_permission(&renew_path, Permission::Write, &renew_ctx)
                    .map_err(kernel_err)?;
                renew_kernel
                    .sys_lock(&renew_path, &renew_id, 1, ttl_secs, "")
                    .map(|id| id.is_some())
                    .map_err(kernel_err)
            }),
            release: Box::new(move || {
                if kernel
                    .check_fs_permission(&path, Permission::Write, &release_ctx)
                    .is_ok()
                {
                    let _ = kernel.sys_unlock(&path, &id, false);
                }
            }),
        })))
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        let vfs = self.to_kernel(path)?;
        self.read_unchecked(&vfs)
            .map_err(|error| self.explain_not_found(path, &vfs, error))
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = &self.to_kernel(path)?;
        self.kernel
            .sys_write(path, &self.ctx, data, 0)
            .map(|_| ())
            .map_err(kernel_err)
    }

    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = &self.to_kernel(path)?;
        // A DT_STREAM appends `data` as one framed record in O(1): `sys_write`
        // pushes to the log tail (the offset arg is ignored for streams).
        // Regular files have no O(1) append, so fall back to read-concat-write
        // (kernel `sys_write` is a whole-object replace, not an OS append).
        if self.is_stream_entry(path, Permission::Write)? {
            return self.write(path, data);
        }
        let existing = match self.read_unchecked(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let mut combined = existing;
        combined.extend_from_slice(data);
        self.write(path, &combined)
    }

    fn create_append_log(&self, path: &str, retention: u64) -> io::Result<()> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = &self.to_kernel(path)?;
        self.authorize(path, Permission::Write)?;
        // A migrated transcript requires a typed WAL reopen even for an
        // existing inode. Other logs retain their original fallback.
        let durable_peer = retention == a2a::DURABLE_TRANSCRIPT_RETENTION as u64
            && crate::mailbox::is_conversation_transcript_path(path);
        if !durable_peer && self.stat_entry(path)?.is_some() {
            return Ok(());
        }
        if let Some(parent) = std::path::Path::new(path).parent() {
            self.create_dir_all(&parent.to_string_lossy())?;
        }
        // Prefer a durable, raft-replicated WAL DT_STREAM: O(1) frame append,
        // tail-read via `sys_stat.size`, unbounded via cold-segment auto-spill
        // (`capacity` == retention budget in bytes; 0 = keep-forever). The
        // "wal" profile requires federation (NEXUS_PEERS); when it is
        // unavailable we degrade to a DT_REG so the transcript stays durable
        // on the local metastore — never a bounded, node-local "memory"
        // stream that would silently lose history on restart.
        let created_stream = self.kernel.sys_setattr(
            path,
            &self.ctx,
            i32::from(DT_STREAM),
            "",    // backend_name
            None,  // backend
            None,  // metastore
            None,  // raft_backend
            "wal", // io_profile — durable raft-replicated stream
            &self.ctx.zone_id,
            false, // is_external
            usize::try_from(retention).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "stream retention exceeds platform capacity",
                )
            })?, // capacity == cold-storage retention budget
            None,  // read_fd
            None,  // write_fd
            None,  // mime_type
            None,  // modified_at_ms
            None,  // content_id
            None,  // size
            None,  // version
            None,  // created_at_ms
            None,  // link_target
            None,  // source
            None,  // remote_metastore
        );
        if durable_peer {
            return created_stream.map(|_| ()).map_err(kernel_err);
        }
        if created_stream.is_err() {
            // Degrade to a durable regular file; `append` detects the
            // non-stream entry and uses read-concat-write.
            self.write(path, b"")?;
        }
        Ok(())
    }

    fn is_append_stream(&self, path: &str) -> io::Result<bool> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        let vfs = &self.to_kernel(path)?;
        self.is_stream_entry(vfs, Permission::Read)
    }

    fn frames_append_logs(&self) -> bool {
        true
    }

    fn tail_read(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> io::Result<(Vec<u8>, u64, bool)> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        let path = &self.to_kernel(path)?;
        read_tail_with(cursor, block_ms, |wait_ms| {
            let result = self
                .kernel
                .sys_read(path, &self.ctx, wait_ms, cursor)
                .map_err(kernel_err)?;
            TailPayload::from_entry(
                i32::from(result.entry_type),
                result.data.unwrap_or_default(),
                result.stream_next_offset.map_or(cursor, |next| next as u64),
            )
        })
    }

    fn managed_root(&self, concern: ManagedRoot) -> Option<String> {
        // A host-spelled session imposes nothing, for any concern: its
        // transcripts, sub-agents and memory belong where its own tooling looks
        // (`scode --resume`, `.sudocode-agents`, the project memory dir), and
        // they outlive a VFS that exists only while the session does.
        if matches!(&self.path_view, KernelPathView::HostRoot(_)) {
            return None;
        }
        managed_vfs_root(self.ctx.agent_id.as_deref(), concern).map(|path| self.to_host(&path))
    }

    fn standalone_session_fs(&self, path: &str) -> io::Result<Option<Arc<dyn FsBackend>>> {
        // Only the standalone host maps native paths by reference. A managed
        // workspace, including a local project mount, keeps its stream writer.
        if !matches!(&self.path_view, KernelPathView::HostRoot(_))
            || !std::path::Path::new(path).is_absolute()
            || self
                .zone_context
                .as_ref()
                .is_some_and(HostZoneContext::has_resource_restriction)
        {
            return Ok(None);
        }
        let vfs = self.to_kernel(path)?;
        if !self.kernel.is_mounted(&vfs, &self.ctx.zone_id) {
            return Ok(None);
        }
        self.authorize_target(path, ResourceAccessKind::Read)?;
        self.authorize_target(path, ResourceAccessKind::Write)?;
        self.authorize(&vfs, Permission::Read)?;
        self.authorize(&vfs, Permission::Write)?;
        Ok(Some(Arc::clone(host_fs_arc())))
    }

    fn link(&self, alias: &str, target: &str) -> io::Result<()> {
        self.authorize_target(alias, ResourceAccessKind::Write)?;
        self.authorize_target(target, ResourceAccessKind::Write)?;
        let alias = &self.to_kernel(alias)?;
        let target = &self.to_kernel(target)?;
        self.authorize(alias, Permission::Write)?;
        // DT_LINK: a VFS-internal pointer alias → target (e.g. the
        // `/agents/{name}/sessions/<sid>` enum index → `/sessions/<sid>`).
        if let Some(parent) = std::path::Path::new(alias).parent() {
            self.create_dir_all(&parent.to_string_lossy())?;
        }
        self.kernel
            .sys_setattr(
                alias,
                &self.ctx,
                i32::from(DT_LINK),
                "",   // backend_name
                None, // backend
                None, // metastore
                None, // raft_backend
                "",   // io_profile
                &self.ctx.zone_id,
                false,        // is_external
                0,            // capacity
                None,         // read_fd
                None,         // write_fd
                None,         // mime_type
                None,         // modified_at_ms
                None,         // content_id
                None,         // size
                None,         // version
                None,         // created_at_ms
                Some(target), // link_target
                None,         // source
                None,         // remote_metastore
            )
            .map_err(kernel_err)
            .map(|_| ())
    }

    fn read_link(&self, alias: &str) -> io::Result<String> {
        self.authorize_target(alias, ResourceAccessKind::Read)?;
        let alias = &self.to_kernel(alias)?;
        // `sys_stat` is lstat — for a `DT_LINK` it fills `link_target` with the
        // path this alias points at. The host-FS `read_link` returns the same
        // target string, so a caller resolving a link is backend-agnostic.
        self.authorize(alias, Permission::Read)?;
        self.stat_entry(alias)?
            .and_then(|s| s.link_target)
            // The target was converted on the way in, so it comes back in VFS
            // spelling; a caller gets paths in the one spelling this backend
            // speaks, not two depending on which method answered.
            .map(|target| self.to_host(&target))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{alias}: not a link or no target"),
                )
            })
    }

    fn delete(&self, path: &str) -> io::Result<()> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = &self.to_kernel(path)?;
        self.kernel
            .sys_unlink(path, &self.ctx, false)
            .map_err(kernel_err)
            .map(|_| ())
    }

    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        let vfs = &self.to_kernel(path)?;
        self.authorize(vfs, Permission::Read)?;
        self.stat_entry(vfs)?
            .ok_or_else(|| {
                self.explain_not_found(
                    path,
                    vfs,
                    io::Error::new(io::ErrorKind::NotFound, format!("{path}: not found")),
                )
            })
            .map(|s| FsMetadata {
                len: s.size,
                is_dir: s.is_directory,
                is_file: !s.is_directory,
                // A DT_LINK is a link, and this backend plants them — the chat-list
                // index is one. Hardcoding `false` made "is this a link?" answer
                // differently on the VFS than on a host FS, for an entry the two
                // create from the ONE shared `link()` call.
                //
                // `sys_stat` is lstat, so this describes the entry itself rather than
                // whatever it points at, which is what the question means.
                is_symlink: s.entry_type == DT_LINK,
                modified: modification_time(s.modified_at_ms),
            })
    }

    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        let path = &self.to_kernel(path)?;
        self.authorize(path, Permission::Read)?;
        let entries = self
            .kernel
            .list_directory(path, &self.ctx)
            .map_err(kernel_err)?;
        let mut visible = Vec::with_capacity(entries.len());
        for (child, entry_type) in entries {
            match self.authorize(&child, Permission::Read) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => continue,
                Err(error) => return Err(error),
            }
            visible.push(FsDirEntry {
                name: child
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&child)
                    .to_string(),
                is_dir: entry_type == 1, // DT_DIR
            });
        }
        Ok(visible)
    }

    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        self.authorize_target(path, ResourceAccessKind::Write)?;
        let path = &self.to_kernel(path)?;
        self.authorize(path, Permission::Write)?;
        // Writing `/ws/sub/c.rs` creates only the leaf's metastore entry —
        // the intermediate `/ws/sub` dirent is NOT auto-planted, so a later
        // `readdir("/ws")` would not see `sub` and a recursive walk could
        // not descend. Plant an explicit DT_DIR for every intermediate
        // component (idempotent: re-setattr on an existing dir is a no-op).
        // Each intermediate prefix is admitted by the same contract as the
        // leaf: a scope cannot be walked out of by creating directories.
        let mut prefix = String::new();
        for comp in path.split(['/', '\\']).filter(|c| !c.is_empty()) {
            prefix.push('/');
            prefix.push_str(comp);
            // Skip if it already exists as a directory.
            if self.stat_entry(&prefix)?.is_some_and(|s| s.is_directory) {
                continue;
            }
            self.authorize_target(&prefix, ResourceAccessKind::Write)?;
            self.authorize(&prefix, Permission::Write)?;
            self.kernel
                .sys_setattr(
                    &prefix,
                    &self.ctx,
                    1, // DT_DIR
                    "",
                    None,
                    None,
                    None,
                    "balanced",
                    &self.ctx.zone_id,
                    false,
                    0,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .map_err(kernel_err)?;
        }
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.authorize_target(from, ResourceAccessKind::Write)?;
        self.authorize_target(to, ResourceAccessKind::Write)?;
        let from = &self.to_kernel(from)?;
        let to = &self.to_kernel(to)?;
        self.kernel
            .sys_rename(from, to, &self.ctx)
            .map_err(kernel_err)
            .and_then(|result| {
                if result.hit {
                    Ok(())
                } else {
                    Err(io::Error::other(format!(
                        "Nexus did not rename {from} to {to}: no backend handled the path \
                         or its VFS lock timed out"
                    )))
                }
            })
    }

    fn canonicalize(&self, path: &str) -> io::Result<String> {
        self.authorize_target(path, ResourceAccessKind::Read)?;
        // No host canonicalisation: the kernel decides what exists, and
        // resolving symlinks here would reach past the mount on purpose.
        self.normalize(path)
    }

    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        // `sys_stat` / `Stat` are lstat: they describe the entry, not what it points
        // at, so a plain delegation IS the no-follow answer. (It used to say "VFS has
        // no symlinks", which stopped being true the moment these backends started
        // planting DT_LINKs.)
        self.stat(path)
    }

    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        if matches!(&self.path_view, KernelPathView::Virtual) {
            // Virtual objects publish in one kernel write. The local connector
            // overwrites host files in place, so host spellings need a rename
            // to retain atomic visibility for native readers as well.
            self.write(path, data)
        } else {
            write_atomic_staged(self, path, data)
        }
    }

    fn working_root(&self) -> io::Result<String> {
        Ok(match &self.path_view {
            KernelPathView::HostRoot(root) => root.clone(),
            _ => self.to_host(&self.workspace_root),
        })
    }

    /// Absolute, lexically clean, in this backend's spelling.
    ///
    /// Host spelling keeps the host's separators and drive, so what a tool
    /// reports is what the user typed and what `bash` will accept.
    /// `normalize_allow_missing` is the trait's default, which is this: the
    /// resolution is lexical either way, so a missing leaf is not special.
    fn normalize(&self, path: &str) -> io::Result<String> {
        match &self.path_view {
            KernelPathView::LocalWorkspace(_) => {
                self.to_kernel(path).map(|path| self.to_host(&path))
            }
            KernelPathView::HostRoot(root) => Ok(host_lexical_join(root, path)),
            KernelPathView::Virtual => lexical_join(&self.workspace_root, path),
        }
    }

    fn join_path(&self, dir: &str, name: &str) -> String {
        match &self.path_view {
            // Host separators, for the same reason `StdFsBackend` uses them:
            // the composed path is handed back to the user and to `bash`.
            KernelPathView::HostRoot(_) | KernelPathView::LocalWorkspace(_) => {
                std::path::Path::new(dir)
                    .join(name)
                    .to_string_lossy()
                    .into_owned()
            }
            KernelPathView::Virtual => format!("{}/{}", dir.trim_end_matches(['/', '\\']), name),
        }
    }
}

/// Recognize the extended-length marker consistently in native and VFS views.
fn strip_host_verbatim_prefix(path: &str) -> Option<&str> {
    path.strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix("//?/"))
}

/// Compare native Windows path aliases without changing stored host spelling,
/// consulting the host filesystem, or reinterpreting a VFS namespace.
pub(crate) fn native_path_for_matching(
    path: &std::path::Path,
) -> std::borrow::Cow<'_, std::path::Path> {
    if cfg!(windows) {
        if let Some(bare) = path.to_str().and_then(strip_host_verbatim_prefix) {
            let ordinary = match bare
                .strip_prefix(r"UNC\")
                .or_else(|| bare.strip_prefix("UNC/"))
            {
                Some(share) => format!(r"\\{}", share.replace('/', r"\")),
                None => bare.replace('/', r"\"),
            };
            let ordinary = std::path::PathBuf::from(ordinary);
            // Volume/device prefixes have no equivalent ordinary absolute path.
            if ordinary.is_absolute() {
                return std::borrow::Cow::Owned(ordinary);
            }
        }
    }
    std::borrow::Cow::Borrowed(path)
}

/// Resolve `path` against `root` in HOST spelling, touching no filesystem.
///
/// The host-side twin of [`lexical_join`]: relative paths join onto `root`,
/// `.` / `..` collapse lexically, and the result keeps the platform's own
/// separators. Deliberately not `canonicalize`: the kernel is the authority for
/// what exists, and resolving symlinks here would reach past the mount that
/// contains the session.
fn host_lexical_join(root: &str, path: &str) -> String {
    use std::path::{Component, Path, PathBuf};
    let candidate = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Path::new(root).join(path)
    };
    let mut out = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// NexusVfsClient adapter — remote A2A access without a server-verifiable
// delegation credential. All operations fail closed before issuing RPCs.
// ---------------------------------------------------------------------------

/// Wraps a [`nexus_vfs_client::NexusVfsClient`] + auth token to implement
/// [`FsBackend`]. Its env/descriptor context is unverified metadata and cannot
/// authorize a remote operation by itself.
pub struct NexusVfsFsBackend {
    client: std::sync::Arc<nexus_vfs_client::NexusVfsClient>,
    auth_token: String,
    zone_context: HostZoneContext,
    /// Set for a managed agent: its workspace and managed roots. `None`
    /// passes every path through as given, the mailbox/peer shape.
    workspace: Option<ManagedWorkspace>,
}

/// The managed agent a [`NexusVfsFsBackend`] serves.
struct ManagedWorkspace {
    agent: String,
    root: String,
    peer_storage: a2a::PeerStorage,
}

impl NexusVfsFsBackend {
    #[must_use]
    pub fn new(client: nexus_vfs_client::NexusVfsClient, auth_token: String) -> Self {
        Self {
            client: std::sync::Arc::new(client),
            auth_token,
            zone_context: HostZoneContext::from_host_env(),
            workspace: None,
        }
    }

    /// Build a remote backend whose zone authority is the (unverified) host
    /// environment.
    ///
    /// Env/descriptor metadata cannot authorize a remote operation by itself:
    /// nothing here is a credential the VFS server verifies, so every
    /// operation fails closed before any RPC leaves the process. A remote
    /// backend that performs IO needs a transport the server itself
    /// authenticates — see [`Self::from_arc_mtls`].
    #[must_use]
    pub fn from_arc(
        client: std::sync::Arc<nexus_vfs_client::NexusVfsClient>,
        auth_token: String,
    ) -> Self {
        Self {
            client,
            auth_token,
            zone_context: HostZoneContext::from_host_env(),
            workspace: None,
        }
    }

    /// Build the backend over a connection that IS the credential: an mTLS
    /// client certificate the daemon verifies (identity from its SAN). Unlike
    /// [`Self::from_arc`] the transport itself is the server-verified
    /// authorization, so the zone context is [`ContextSource::TrustedLocal`]
    /// and local `ResourceRef` checks are the early-deny layer, not the only
    /// one. A host-injected `NEXUS_RESOURCE_SCOPE` still narrows it.
    pub fn from_arc_mtls(
        client: std::sync::Arc<nexus_vfs_client::NexusVfsClient>,
        auth_token: String,
        zone_id: impl Into<String>,
    ) -> Self {
        Self {
            client,
            auth_token,
            zone_context: HostZoneContext::from_verified_transport(zone_id),
            workspace: None,
        }
    }

    /// Bind an explicit narrowing scope to an already authenticated transport.
    #[must_use]
    pub fn from_arc_mtls_with_scope(
        client: Arc<nexus_vfs_client::NexusVfsClient>,
        auth_token: String,
        zone_id: &str,
        scope_json: &str,
    ) -> Self {
        Self {
            client,
            auth_token,
            zone_context: HostZoneContext::from_parts_with_scope(
                zone_id,
                None,
                None,
                Some(scope_json),
                ContextSource::TrustedLocal,
            ),
            workspace: None,
        }
    }

    /// A managed agent's backend over its authenticated connection, the same
    /// transport [`Self::from_arc_mtls`] trusts. Relative paths resolve in
    /// `workspace_root`, and sessions, sub-agents, memory and todos live under
    /// the managed roots the in-process kernel uses for the same agent, so a
    /// managed session reads and writes the same VFS objects on either host.
    ///
    /// # Errors
    /// Refuses a stream binding before workspace IO when the child cannot
    /// use the peer service under its existing resource scope.
    pub fn for_managed_workspace(
        client: Arc<nexus_vfs_client::NexusVfsClient>,
        desc: &AgentDescriptor,
        workspace_root: &str,
        peer_storage: a2a::PeerStorage,
    ) -> Result<Self, String> {
        crate::nexus_mailbox::check_peer_storage(peer_storage)?;
        let backend = Self {
            workspace: Some(ManagedWorkspace {
                agent: desc.name.clone(),
                root: workspace_root.to_owned(),
                peer_storage,
            }),
            ..Self::from_arc_mtls(client, String::new(), &desc.zone_id)
        };
        if !peer_storage.is_legacy() {
            if HostZoneContext::from_planted_descriptor(desc).has_resource_restriction() {
                return Err("managed peer streams cannot widen a descriptor scope".into());
            }
            backend.receiver_zone(&desc.name)?;
        }
        Ok(backend)
    }

    /// Admit `path` and return the VFS path to operate on: resolved in the
    /// managed workspace when there is one, otherwise exactly as given.
    fn authorize_target(&self, path: &str, access_kind: ResourceAccessKind) -> io::Result<String> {
        let path = match &self.workspace {
            Some(workspace) => lexical_join(&workspace.root, path)?,
            None => path.to_owned(),
        };
        let normalized = lexical_join("/", &path)?.replace('\\', "/");
        admit_scope(&self.zone_context, &normalized, access_kind)?;
        // Descriptor/env metadata alone cannot authenticate a remote request.
        if !matches!(self.zone_context.source(), ContextSource::TrustedLocal) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                ZoneAuthError::DelegationInvalid,
            ));
        }
        if self.zone_context.has_resource_restriction() {
            let target = self.inspect_target(&normalized, access_kind)?;
            admit_scope(&self.zone_context, &target.path, access_kind)?;
        }
        Ok(path)
    }

    fn inspect_target(
        &self,
        path: &str,
        access: ResourceAccessKind,
    ) -> io::Result<nexus_vfs_client::VfsIoTarget> {
        let access = match access {
            ResourceAccessKind::Read => nexus_vfs_client::TargetAccess::Read,
            ResourceAccessKind::Write => nexus_vfs_client::TargetAccess::Write,
        };
        self.client.inspect_target(path, access, &self.auth_token)
    }

    /// The entry type at `path`, for choosing how to read or append it.
    ///
    /// The node's target query answers it. A node older than that query
    /// answers `Unimplemented`, which arrives here as `Unsupported`; the
    /// entry's own stat gives the type then, as it did before the query
    /// existed, without following a link. Classification only: authorization
    /// keeps the target query and fails closed without it.
    fn entry_type(&self, path: &str, access: ResourceAccessKind) -> io::Result<Option<i32>> {
        match self.inspect_target(path, access) {
            Ok(target) => Ok(target.entry_type),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                match self.client.stat(path, &self.auth_token) {
                    Ok(stat) => Ok(Some(stat.entry_type)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    fn remote_stat(&self, path: &str) -> io::Result<nexus_vfs_client::VfsStat> {
        self.client.stat(path, &self.auth_token)
    }

    /// Whether the node shows an entry at an admitted `path`.
    ///
    /// A missing entry is `false`, and so is one the node refuses to show this
    /// caller: the node answers a refusal as a refusal, and reading it as
    /// absence here means a refused caller learns nothing by probing. Any
    /// other failure is no answer: the node did not reply, or could not check.
    /// That is an error, because "nothing is there" is an answer nobody gave.
    fn shows(&self, path: &str) -> io::Result<bool> {
        match self.remote_stat(path) {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

/// How long an idempotent write keeps trying through failures that leave its outcome
/// open. Long enough to ride out a leader restart or a network blip between nodes
/// (observed: about 20 s), short enough that a caller still hears about an outage.
const IDEMPOTENT_WRITE_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Apply an idempotent write whose failure can leave its outcome open.
///
/// A write sent without an answer may have landed, and one refused before it applied
/// did not; [`nexus_vfs_client::MutationOutcome`] says which. A node that is behind
/// its zone says so with a receipt ([`nexus_vfs_client::metadata_visibility`]). Each
/// is settled by reading the state back (`landed`, which reports a missing entry as
/// `Ok(false)`): the write is there, or it is sent again with backoff, for at most
/// `budget`. A write the receipt says is committed is never sent again; only its
/// read-back repeats until this node shows it. An error that carries neither is a
/// definite answer and returns at once.
///
/// The read-back also asks whether the node still answers, and it retries only
/// while it does. The open outcomes worth riding out come from behind a live node:
/// its zone leader restarting, a blip between the two. A read-back that cannot
/// reach the node says the failure is local — the node is down or unreachable, or
/// this client's worker is gone — so the caller hears that at once, not after the
/// budget. A read-back answered with a receipt is an answer: the entry is not
/// visible here yet.
///
/// Only for writes whose repetition is harmless — a directory, a link to a fixed
/// target. An append or a message send must never come through here: a second copy
/// is a duplicate, not a no-op.
fn apply_idempotent<T>(
    what: &str,
    budget: std::time::Duration,
    mut apply: impl FnMut() -> io::Result<T>,
    mut landed: impl FnMut() -> io::Result<bool>,
) -> io::Result<()> {
    let deadline = std::time::Instant::now() + budget;
    let mut delay = std::time::Duration::from_millis(100);
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        let Err(error) = apply() else {
            return Ok(());
        };
        let Some((committed, state)) = open_write(&error) else {
            return Err(error);
        };
        loop {
            match landed() {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(behind) if nexus_vfs_client::metadata_visibility(&behind).is_some() => {}
                Err(unreachable) => {
                    return Err(io::Error::new(
                        error.kind(),
                        format!(
                            "{what}: the node did not answer a read-back ({unreachable}): {error}"
                        ),
                    ))
                }
            }
            if std::time::Instant::now() + delay > deadline {
                return Err(io::Error::new(
                    error.kind(),
                    format!(
                        "{what}: {attempts} attempt(s) over {budget:?} failed and {state}: {error}"
                    ),
                ));
            }
            std::thread::sleep(delay);
            delay = (delay * 2).min(std::time::Duration::from_secs(2));
            if !committed {
                break;
            }
        }
    }
}

/// What a failed idempotent write left open: whether the node committed it, and
/// what to say if it never settles. `None` for a definite answer.
fn open_write(error: &io::Error) -> Option<(bool, &'static str)> {
    use nexus_vfs_client::{MetadataVisibility, MutationOutcome};
    match (
        nexus_vfs_client::metadata_visibility(error),
        MutationOutcome::of(error),
    ) {
        (Some(MetadataVisibility::CommittedNotVisible { .. }), _) => {
            Some((true, "the node committed it but does not show it yet"))
        }
        (_, Some(MutationOutcome::NotCommitted)) => Some((false, "the node applied none of them")),
        (_, Some(MutationOutcome::Unknown)) => Some((false, "its outcome is still unknown")),
        (Some(_), None) => Some((false, "this node is behind its zone")),
        (None, None) => None,
    }
}

/// How long a link written through a zone leader may take to become visible on this
/// node before the replica is reported as lagging.
const LINK_VISIBILITY_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Read a link back after `Setattr`. Two different things can stand between the
/// write and a usable link, and only one of them is permanent:
/// - a daemon that predates the wire field drops the target silently (an unknown
///   proto field is ignored by design), so the entry exists as a link to NOWHERE and
///   the index would name a conversation nobody can follow;
/// - a node that forwarded the write to its zone's leader shows the entry only once
///   its own replica applies it, so a stat right after can miss it.
///
/// Retries only while the entry is not visible yet, for at most `wait`.
fn verify_link(
    alias: &str,
    target: &str,
    wait: std::time::Duration,
    mut stat: impl FnMut() -> io::Result<nexus_vfs_client::VfsStat>,
) -> io::Result<()> {
    let deadline = std::time::Instant::now() + wait;
    let mut delay = std::time::Duration::from_millis(50);
    loop {
        match stat() {
            Ok(found) => {
                return match found.link_target {
                    Some(got) if got == target => Ok(()),
                    Some(got) => Err(io::Error::other(format!(
                        "{alias}: link target came back as {got:?}, expected {target:?}"
                    ))),
                    None => Err(io::Error::other(format!(
                        "{alias}: the daemon stored the link without a target — it is older \
                         than the `Setattr` link_target field, so the index would name a \
                         conversation nobody can follow"
                    ))),
                };
            }
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    || nexus_vfs_client::metadata_visibility(&e).is_some() =>
            {
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "{alias}: the node accepted the link but still does not show it \
                             after {wait:?}: this node's replica of the zone is behind its \
                             leader (replica lag), so the conversation is indexed only once \
                             it catches up"
                        ),
                    ));
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(std::time::Duration::from_secs(1));
            }
            Err(e) => return Err(e),
        }
    }
}

impl PeerStreamBackend for NexusVfsFsBackend {
    fn receiver_zone(&self, actor: &str) -> Result<&str, String> {
        if self
            .workspace
            .as_ref()
            .is_some_and(|workspace| workspace.peer_storage.is_legacy() || workspace.agent != actor)
        {
            return Err("stream receiver requires its provisioned workspace identity".into());
        }
        peer_zone(&self.zone_context)
    }

    fn claim_streams(&self) -> Result<a2a::RemoteReceiver<'static>, a2a::ReceiveError> {
        let client = Arc::clone(&self.client);
        let credential = self.auth_token.clone();
        a2a::RemoteReceiver::claim_with_cancellation(move |method, payload, cancel| {
            client.call_with_cancellation(method, payload, &credential, cancel)
        })
    }
}

impl StreamAppender for NexusVfsFsBackend {
    fn observed_tail(&self, path: &str) -> io::Result<u64> {
        let target = self.authorize_target(path, ResourceAccessKind::Read)?;
        if target != path || !crate::mailbox::is_conversation_transcript_path(path) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let stat = self.remote_stat(&target)?;
        if stat.entry_type != i32::from(DT_STREAM) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(stat.size)
    }

    fn write_stream_once(
        &self,
        path: &str,
        data: &[u8],
        request_id: &[u8],
    ) -> Result<u64, ConditionalContentError> {
        let target = self
            .authorize_target(path, ResourceAccessKind::Write)
            .map_err(|error| {
                ConditionalContentError::Failed(KernelError::PermissionDenied(error.to_string()))
            })?;
        if target != path || !crate::mailbox::is_conversation_transcript_path(path) {
            return Err(ConditionalContentError::Unsupported);
        }
        self.client
            .write_stream_once(&target, data, request_id, &self.auth_token)
    }
}

impl FsBackend for NexusVfsFsBackend {
    fn read_versioned(&self, path: &str) -> io::Result<Option<(Vec<u8>, VersionToken)>> {
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        conditional_content::read(self.client.read_versioned(path, &self.auth_token))
    }

    fn write_if_version(
        &self,
        path: &str,
        expected: Option<&VersionToken>,
        data: &[u8],
    ) -> io::Result<WriteOutcome> {
        let path = &self.authorize_target(path, ResourceAccessKind::Write)?;
        conditional_content::write(self.client.write_if_version(
            path,
            expected.map(|token| token.0.as_slice()),
            data,
            &self.auth_token,
        ))
    }

    fn record_log(&self, path: &str, mode: RecordLogMode) -> io::Result<Arc<dyn RecordLog>> {
        record_log::open_remote(self, path, mode)
    }

    fn managed_root(&self, concern: ManagedRoot) -> Option<String> {
        let workspace = self.workspace.as_ref()?;
        managed_vfs_root(Some(&workspace.agent), concern)
    }

    fn working_root(&self) -> io::Result<String> {
        Ok(self
            .workspace
            .as_ref()
            .map_or_else(|| String::from("/"), |workspace| workspace.root.clone()))
    }

    fn try_lock(&self, path: &str, ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        let path = &self.authorize_target(path, ResourceAccessKind::Write)?;
        let Some(id) = self.client.lock(path, "", ttl_ms, &self.auth_token)? else {
            return Ok(None);
        };
        let client = Arc::clone(&self.client);
        let token = self.auth_token.clone();
        let path = path.to_owned();
        let renew_client = Arc::clone(&client);
        let renew_token = token.clone();
        let renew_path = path.clone();
        let renew_id = id.clone();
        Ok(Some(Arc::new(BackendLock {
            renew: Box::new(move || {
                renew_client
                    .lock(&renew_path, &renew_id, ttl_ms, &renew_token)
                    .map(|id| id.is_some())
            }),
            release: Box::new(move || {
                let _ = client.unlock(&path, &id, &token);
            }),
        })))
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        read_complete_contents(|offset| {
            let result = self.client.read_entry(path, offset, &self.auth_token)?;
            Ok(EntryRead {
                data: result.data,
                is_stream: result.entry_type == i32::from(DT_STREAM),
                next_offset: result.next_offset.unwrap_or(offset),
            })
        })
    }

    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let path = &self.authorize_target(path, ResourceAccessKind::Write)?;
        self.client.write(path, data.to_vec(), &self.auth_token)
    }

    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        // A failure before the frame is sent wrote nothing, and only this
        // function knows it stopped there, so the error says so.
        let unsent = |error| nexus_vfs_client::MutationOutcome::NotCommitted.attach(&error);
        let path = &self
            .authorize_target(path, ResourceAccessKind::Write)
            .map_err(unsent)?;
        // Stream identity comes from the server's entry type and uses its
        // atomic frame append. Ordinary files retain their byte append path.
        let entry_type = self
            .entry_type(path, ResourceAccessKind::Write)
            .map_err(unsent)?;
        if entry_type == Some(i32::from(DT_STREAM)) {
            self.client
                .stream_write(path, data.to_vec(), &self.auth_token)
                .map(|_offset| ())
        } else {
            let mut existing = match self.client.read(path, &self.auth_token) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(error) => return Err(error),
            };
            existing.extend_from_slice(data);
            self.client.write(path, existing, &self.auth_token)
        }
    }

    fn create_append_log(&self, path: &str, retention: u64) -> io::Result<()> {
        let path = &self.authorize_target(path, ResourceAccessKind::Write)?;
        // Zero selects keep-forever WAL retention. A zero-byte ring could
        // never hold a frame. Use a typed reopen to verify the inode policy.
        let profile = if retention == 0 { "wal" } else { "wal,memory" };
        self.client
            .ensure_stream(path, profile, retention, &self.auth_token)
            .map(|_| ())
    }

    fn is_append_stream(&self, path: &str) -> io::Result<bool> {
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        self.entry_type(path, ResourceAccessKind::Read)
            .map(|entry_type| entry_type == Some(i32::from(DT_STREAM)))
    }

    fn frames_append_logs(&self) -> bool {
        true
    }

    fn delete(&self, path: &str) -> io::Result<()> {
        let path = &self.authorize_target(path, ResourceAccessKind::Write)?;
        self.client.delete(path, &self.auth_token)
    }

    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        let stat = self.remote_stat(path)?;
        Ok(FsMetadata {
            len: stat.size,
            is_dir: stat.is_directory,
            is_file: !stat.is_directory,
            // A link is one whichever backend answers. `Stat` is lstat, so a target
            // present means this entry IS the link rather than the thing it points at.
            is_symlink: stat.link_target.is_some(),
            modified: modification_time(stat.modified_at_ms),
        })
    }

    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        let entries = self.client.readdir(path, &self.auth_token)?;
        Ok(entries
            .into_iter()
            .map(|e| FsDirEntry {
                // The node answers with FULL paths; `FsDirEntry::name` is an
                // entry name, which is what the other backends return and what
                // callers join back onto the directory they listed. Passed
                // through whole it is not a name at all: a receiver enumerating
                // its chat list read `/agents/me/conversations/<peer>` as the
                // peer's NAME, derived a conversation id from that string, and
                // tailed a transcript nobody writes to — reporting
                // `StreamNotFound` in a loop while messages waited elsewhere.
                name: e
                    .name
                    .rsplit('/')
                    .next()
                    .unwrap_or(e.name.as_str())
                    .to_string(),
                is_dir: e.is_directory,
            })
            .collect())
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        // Admission refusals (scope verdict, unverified source) are errors.
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        self.shows(path)
    }

    /// A `DT_LINK`, with the destination in the entry's metadata.
    ///
    /// This backend was the one that could not do it: `Setattr` carried no link target
    /// on the wire, so `link` fell through to the trait's silent no-op and a standalone
    /// agent over this transport planted no chat-list index at all — a receiver that
    /// never learned the conversation existed. That is why the index was a plain file
    /// holding a path, on every backend, including the two that could do better.
    ///
    /// The wire carries it now (nexi-lab/nexus-vfs#362), so all three backends realise
    /// the same shared `link()` call: a `DT_LINK` here and on the in-process kernel, a
    /// pointer file on the host FS where no privilege-free symlink exists.
    fn link(&self, alias: &str, target: &str) -> io::Result<()> {
        let alias = &self.authorize_target(alias, ResourceAccessKind::Write)?;
        let target = &self.authorize_target(target, ResourceAccessKind::Write)?;
        if let Some(parent) = std::path::Path::new(alias).parent() {
            self.create_dir_all(&parent.to_string_lossy())?;
        }
        apply_idempotent(
            alias,
            IDEMPOTENT_WRITE_BUDGET,
            || self.client.ensure_link(alias, target, &self.auth_token),
            || match self.remote_stat(alias) {
                Ok(found) => Ok(found.link_target.as_deref() == Some(target.as_str())),
                Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(unreachable) => Err(unreachable),
            },
        )?;
        verify_link(alias, target, LINK_VISIBILITY_WAIT, || {
            self.remote_stat(alias)
        })
    }

    /// Follow a link planted by [`Self::link`] — the target out of its metadata.
    ///
    /// Reads `link_target`, not the body: a pointer whose destination is content is
    /// unreadable on a mount that keeps metadata and drops bytes, which is the mount
    /// shape federation uses.
    fn read_link(&self, alias: &str) -> io::Result<String> {
        let alias = &self.authorize_target(alias, ResourceAccessKind::Read)?;
        let stat = self.remote_stat(alias)?;
        let target = stat.link_target.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{alias}: not a link or no target"),
            )
        })?;
        Ok(target)
    }

    /// Provision each component as a `DT_DIR`, idempotently.
    ///
    /// This used to return `Ok(())` having done nothing, on the reasoning that "VFS
    /// servers typically auto-create intermediate paths on write". A write does plant
    /// rows — but there is no write here, and the one caller that matters is
    /// `Mailbox::ensure_presence`, whose whole job is to announce an agent by
    /// creating a directory. So it reported success and created nothing: an agent
    /// that had announced itself but not yet conversed was invisible to every
    /// `agent_list` in the cluster, on every node, and the call that was supposed to
    /// make it visible said it had.
    ///
    /// Per component rather than the leaf alone, which is what `create_dir_all`
    /// promises and what the in-process a2a provisioner does for the same paths.
    ///
    /// The `exists` fast path is there because most callers are writes asking for a
    /// parent that is already present — the same steady-state exit
    /// `a2a::ensure_conversation` takes, and for the same reason: one `stat` beats N
    /// `setattr` round trips on a path that is already provisioned. A write does
    /// plant its own rows, so the cost this adds to a write is that one `stat`.
    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        let path = &self.authorize_target(path, ResourceAccessKind::Write)?;
        // The fast path needs a yes. With no answer about the entry, the
        // writes below settle it and ride out what can be ridden out.
        let probe = &self.authorize_target(path, ResourceAccessKind::Read)?;
        if self.shows(probe).unwrap_or(false) {
            return Ok(());
        }
        let mut prefix = String::with_capacity(path.len());
        for component in path.split('/').filter(|c| !c.is_empty()) {
            prefix.push('/');
            prefix.push_str(component);
            apply_idempotent(
                &prefix,
                IDEMPOTENT_WRITE_BUDGET,
                || self.client.ensure_dir(&prefix, &self.auth_token),
                || match self.remote_stat(&prefix) {
                    Ok(found) => Ok(found.is_directory),
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(unreachable) => Err(unreachable),
                },
            )?;
        }
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let from = &self.authorize_target(from, ResourceAccessKind::Write)?;
        let to = &self.authorize_target(to, ResourceAccessKind::Write)?;
        self.client.rename(from, to, &self.auth_token)
    }

    fn write_atomic(&self, path: &str, data: &[u8]) -> io::Result<()> {
        // The node's sys_write replaces the object in one call — no temp file.
        self.write(path, data)
    }

    fn canonicalize(&self, path: &str) -> io::Result<String> {
        let path = self.authorize_target(path, ResourceAccessKind::Read)?;
        // VFS paths are already canonical over gRPC — no host symlinks.
        Ok(path)
    }

    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        // `sys_stat` / `Stat` are lstat: they describe the entry, not what it points
        // at, so a plain delegation IS the no-follow answer. (It used to say "VFS has
        // no symlinks", which stopped being true the moment these backends started
        // planting DT_LINKs.)
        self.stat(path)
    }

    fn tail_read(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> io::Result<(Vec<u8>, u64, bool)> {
        let path = &self.authorize_target(path, ResourceAccessKind::Read)?;
        read_rpc_tail_with(cursor, block_ms, |offset, wait_ms| {
            let result = self
                .client
                .read_entry_wait(path, offset, wait_ms, &self.auth_token)?;
            TailPayload::from_entry(
                result.entry_type,
                result.data,
                result.next_offset.unwrap_or(offset),
            )
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The error of a write the node committed but does not show yet.
    fn committed_not_visible() -> io::Error {
        nexus_vfs_client::visibility_error(
            nexus_vfs_client::MetadataVisibility::CommittedNotVisible {
                committed: Some(9),
                applied: 7,
            },
            io::ErrorKind::Other,
            "committed at 9, applied 7",
        )
    }

    /// The error of an operation refused by a node that is behind its zone.
    fn replica_behind() -> io::Error {
        nexus_vfs_client::visibility_error(
            nexus_vfs_client::MetadataVisibility::ReplicaBehind {
                required: 9,
                applied: 7,
            },
            io::ErrorKind::Other,
            "requires 9, applied 7",
        )
    }

    /// A write the node says it committed is never sent again: only its read-back
    /// repeats, until this node shows the entry.
    #[test]
    fn a_write_the_node_committed_is_read_back_and_never_sent_again() {
        use nexus_vfs_client::MutationOutcome;
        use std::cell::Cell;
        use std::time::Duration;
        let budget = Duration::from_secs(5);

        // Committed, not visible yet: read back until it shows, never sent again.
        let (sent, read) = (Cell::new(0), Cell::new(0));
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                Err::<(), _>(committed_not_visible())
            },
            || {
                read.set(read.get() + 1);
                match read.get() {
                    1 => Ok(false),
                    2 => Err(replica_behind()),
                    _ => Ok(true),
                }
            },
        )
        .unwrap();
        assert_eq!((sent.get(), read.get()), (1, 3));

        // Committed, and the answer was lost on the way back as well: still not
        // sent again.
        let (sent, read) = (Cell::new(0), Cell::new(0));
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                Err::<(), _>(MutationOutcome::Unknown.attach(&committed_not_visible()))
            },
            || {
                read.set(read.get() + 1);
                Ok(read.get() > 1)
            },
        )
        .unwrap();
        assert_eq!(sent.get(), 1);

        // Committed and never shown: said so once the budget is spent.
        let sent = Cell::new(0);
        let hidden = apply_idempotent(
            "/a",
            Duration::from_millis(250),
            || {
                sent.set(sent.get() + 1);
                Err::<(), _>(committed_not_visible())
            },
            || Ok(false),
        )
        .unwrap_err();
        assert_eq!(sent.get(), 1);
        assert!(
            hidden
                .to_string()
                .contains("committed it but does not show it yet"),
            "{hidden}"
        );
    }

    /// A node that is behind its zone is alive: a write it could not admit is sent
    /// again, and a read-back it cannot serve yet does not end the write.
    #[test]
    fn a_write_to_a_node_that_is_behind_is_sent_again() {
        use nexus_vfs_client::MutationOutcome;
        use std::cell::Cell;
        use std::time::Duration;
        let budget = Duration::from_secs(5);

        // The node could not admit the write: sent again, and the second one answers.
        let sent = Cell::new(0);
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                if sent.get() == 1 {
                    Err(replica_behind())
                } else {
                    Ok(())
                }
            },
            || Ok(false),
        )
        .unwrap();
        assert_eq!(sent.get(), 2);

        // A read-back answered with a receipt is a live node that is behind, not
        // a dead one: the write goes on.
        let sent = Cell::new(0);
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                if sent.get() == 1 {
                    Err(MutationOutcome::Unknown.error(io::ErrorKind::Other, "connection lost"))
                } else {
                    Ok(())
                }
            },
            || Err(replica_behind()),
        )
        .unwrap();
        assert_eq!(sent.get(), 2);
    }

    /// An idempotent write settles an open outcome: by reading it back when it may
    /// have landed, by sending it again when it did not, and never past a definite
    /// refusal.
    #[test]
    fn an_idempotent_write_settles_an_open_outcome() {
        use nexus_vfs_client::MutationOutcome::{NotCommitted, Unknown};
        use std::cell::Cell;
        use std::time::Duration;
        let open = |outcome: nexus_vfs_client::MutationOutcome| {
            outcome.error(io::ErrorKind::Other, "connection lost")
        };
        let budget = Duration::from_secs(5);

        // Sent, no answer, and it is there: no second write.
        let sent = Cell::new(0);
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                Err::<(), _>(open(Unknown))
            },
            || Ok(true),
        )
        .unwrap();
        assert_eq!(sent.get(), 1);

        // Sent, no answer, not there: sent again, and the second one answers.
        let sent = Cell::new(0);
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                if sent.get() == 1 {
                    Err(open(Unknown))
                } else {
                    Ok(())
                }
            },
            || Ok(false),
        )
        .unwrap();
        assert_eq!(sent.get(), 2);

        // Refused with nothing applied: the read-back finds nothing, so it is sent again.
        let sent = Cell::new(0);
        apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                if sent.get() == 1 {
                    Err(open(NotCommitted))
                } else {
                    Ok(())
                }
            },
            || Ok(false),
        )
        .unwrap();
        assert_eq!(sent.get(), 2);

        // A definite answer returns at once, untouched.
        let sent = Cell::new(0);
        let denied = apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                Err::<(), _>(io::Error::from(io::ErrorKind::PermissionDenied))
            },
            || Ok(true),
        )
        .unwrap_err();
        assert_eq!(
            (sent.get(), denied.kind()),
            (1, io::ErrorKind::PermissionDenied)
        );

        // A node that cannot answer the read-back is down: no further attempt.
        let sent = Cell::new(0);
        let down = apply_idempotent(
            "/a",
            budget,
            || {
                sent.set(sent.get() + 1);
                Err::<(), _>(open(Unknown))
            },
            || Err(io::Error::from(io::ErrorKind::ConnectionRefused)),
        )
        .unwrap_err();
        assert_eq!(sent.get(), 1);
        assert!(
            down.to_string().contains("did not answer a read-back"),
            "{down}"
        );

        // An outcome that stays open is reported as such once the budget is spent.
        let lost = apply_idempotent(
            "/a",
            Duration::from_millis(250),
            || Err::<(), _>(open(Unknown)),
            || Ok(false),
        )
        .unwrap_err();
        let message = lost.to_string();
        assert!(
            message.contains("its outcome is still unknown"),
            "{message}"
        );
        assert!(message.contains("attempt(s)"), "{message}");
    }

    fn link_stat(target: Option<&str>) -> nexus_vfs_client::VfsStat {
        nexus_vfs_client::VfsStat {
            size: 0,
            is_directory: false,
            entry_type: 6,
            zone_id: "sharedzone".into(),
            modified_at_ms: None,
            link_target: target.map(str::to_owned),
        }
    }

    fn not_found() -> io::Error {
        io::Error::new(io::ErrorKind::NotFound, ": not found")
    }

    /// A link the local replica has not applied yet appears without an error.
    #[test]
    fn a_link_that_appears_after_replica_lag_is_accepted() {
        let mut calls = 0;
        verify_link(
            "/agents/a/conversations/b",
            "/conversations/c",
            std::time::Duration::from_secs(2),
            || {
                calls += 1;
                match calls {
                    1 => Err(not_found()),
                    // The node saying it is behind is the same answer, typed.
                    2 => Err(replica_behind()),
                    _ => Ok(link_stat(Some("/conversations/c"))),
                }
            },
        )
        .expect("a link that becomes visible is accepted");
        assert_eq!(calls, 3);
    }

    /// A link that never becomes visible is replica lag, never an old daemon.
    #[test]
    fn a_link_that_stays_invisible_reports_replica_lag() {
        let error = verify_link(
            "/agents/a/conversations/b",
            "/conversations/c",
            std::time::Duration::from_millis(120),
            || Err(not_found()),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(error.to_string().contains("replica lag"), "{error}");
        assert!(!error.to_string().contains("older than"), "{error}");
    }

    /// Only an entry stored without its target means the daemon dropped the field.
    #[test]
    fn a_link_stored_without_target_reports_an_old_daemon() {
        let error = verify_link("/a", "/t", std::time::Duration::from_secs(1), || {
            Ok(link_stat(None))
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("older than the `Setattr` link_target field"),
            "{error}"
        );
        let wrong = verify_link("/a", "/t", std::time::Duration::from_secs(1), || {
            Ok(link_stat(Some("/u")))
        })
        .unwrap_err();
        assert!(wrong.to_string().contains("came back as"), "{wrong}");
    }

    /// Any other stat failure is returned as is, without waiting.
    #[test]
    fn a_failed_stat_is_returned_unchanged() {
        let started = std::time::Instant::now();
        let error = verify_link("/a", "/t", std::time::Duration::from_secs(5), || {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    fn temp_path(label: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        format!(
            "{}/fs-backend-{label}-{nanos}",
            std::env::temp_dir().display()
        )
    }

    #[test]
    fn std_backend_read_write_round_trip() {
        let path = temp_path("rw");
        let fs = StdFsBackend;
        fs.write(&path, b"hello world").unwrap();
        let data = fs.read(&path).unwrap();
        assert_eq!(data, b"hello world");
        let text = fs.read_to_string(&path).unwrap();
        assert_eq!(text, "hello world");
        fs.delete(&path).unwrap();
    }

    #[test]
    fn std_backend_append() {
        let path = temp_path("append");
        let fs = StdFsBackend;
        fs.write(&path, b"line1\n").unwrap();
        fs.append(&path, b"line2\n").unwrap();
        let text = fs.read_to_string(&path).unwrap();
        assert_eq!(text, "line1\nline2\n");
        fs.delete(&path).unwrap();
    }

    #[test]
    fn std_backend_link_read_link_round_trip() {
        // link() plants a pointer file; read_link() follows it back to the
        // target — the host-FS pair matching the VFS DT_LINK plant+follow, so a
        // caller resolving a link sees the same target on both backends.
        let alias = temp_path("link-alias");
        let fs = StdFsBackend;
        fs.link(&alias, "/sessions/sid-xyz").unwrap();
        assert_eq!(fs.read_link(&alias).unwrap(), "/sessions/sid-xyz");
        fs.delete(&alias).unwrap();
    }

    #[test]
    fn std_backend_stat() {
        let path = temp_path("stat");
        let fs = StdFsBackend;
        fs.write(&path, b"twelve bytes").unwrap();
        let meta = fs.stat(&path).unwrap();
        assert_eq!(meta.len, 12);
        assert!(meta.is_file);
        assert!(!meta.is_dir);
        fs.delete(&path).unwrap();
    }

    #[test]
    fn std_backend_exists() {
        let path = temp_path("exists");
        let fs = StdFsBackend;
        assert!(!fs.exists(&path).unwrap());
        fs.write(&path, b"x").unwrap();
        assert!(fs.exists(&path).unwrap());
        fs.delete(&path).unwrap();
    }

    #[test]
    fn std_backend_create_dir_all_and_readdir() {
        let dir = temp_path("readdir");
        let fs = StdFsBackend;
        fs.create_dir_all(&dir).unwrap();
        fs.write(&format!("{dir}/a.txt"), b"a").unwrap();
        fs.write(&format!("{dir}/b.txt"), b"b").unwrap();
        let entries = fs.readdir(&dir).unwrap();
        assert_eq!(entries.len(), 2);
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"a.txt"));
        assert!(names.contains(&"b.txt"));
        fs.delete(&format!("{dir}/a.txt")).unwrap();
        fs.delete(&format!("{dir}/b.txt")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn std_backend_rename() {
        let src = temp_path("rename-src");
        let dst = temp_path("rename-dst");
        let fs = StdFsBackend;
        fs.write(&src, b"moved").unwrap();
        fs.rename(&src, &dst).unwrap();
        assert!(!fs.exists(&src).unwrap());
        assert_eq!(fs.read_to_string(&dst).unwrap(), "moved");
        fs.delete(&dst).unwrap();
    }

    #[test]
    fn std_backend_write_atomic() {
        let path = temp_path("atomic");
        let fs = StdFsBackend;
        fs.write_atomic(&path, b"safe content").unwrap();
        assert_eq!(fs.read_to_string(&path).unwrap(), "safe content");
        fs.delete(&path).unwrap();
    }

    #[test]
    fn arc_dyn_backend_delegates() {
        let path = temp_path("arc");
        let fs: Arc<dyn FsBackend> = Arc::new(StdFsBackend);
        fs.write(&path, b"via arc").unwrap();
        assert_eq!(fs.read_to_string(&path).unwrap(), "via arc");
        fs.delete(&path).unwrap();
    }
}
