//! Unified mailbox abstraction over [`crate::fs_backend::FsBackend`].
//!
//! Provides transport-agnostic send/receive for inter-agent messaging.
//! The `FsBackend` determines framing:
//! - `DT_STREAM` backends (kernel, nexus-vfs): each `append` is one framed
//!   write, each `tail_read` returns one frame.
//! - File backends (StdFs): JSONL — newline-delimited JSON per `append`,
//!   `tail_read` returns raw bytes split by newline on read.
//!
//! Callers construct a `Mailbox` with a backend and an [`InboxConvention`]
//! that maps agent names to inbox paths. Everything above this layer is
//! backend-agnostic.

// Receivers run behind terminal editors. Diagnostics belong in the shared
// receiver observation and tracing path, never directly on terminal streams.
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use crate::agent_mailbox::MailboxEnvelope;
use crate::fs_backend::{
    FsBackend, KernelFsAccess, KernelFsBackend, PeerStreamBackend, StreamAppender,
};
use crate::send_outbox::{QueuedSend, SendOutcome, StreamRequest};
use kernel::kernel::conditional_content::ConditionalContentError;
use kernel::kernel::KernelError::StreamReceiptExpired;

/// Use the same address convention as the node for inboxes and transcripts.
pub use a2a::{is_conversation_transcript_path, A2A_INBOX_BASE};

/// The shared root under which same-machine standalone `scode` processes keep
/// their mailboxes, so two started in different folders can address each other.
///
/// The standalone analog of a Nexus zone: a stable per-machine prefix that is
/// NOT the workspace (workspace-rooted inboxes can't see across folders). Lives
/// under the config home (`~/.nexus/sudocode/local-mailbox`), the same durable,
/// cross-workspace location the config itself uses.
#[must_use]
pub fn local_pair_root() -> std::path::PathBuf {
    local_pair_root_in(&crate::config::default_config_home())
}

/// The pair root under an explicit config home. The SSOT `local_pair_root`
/// delegates to this with `default_config_home()`; tests that pin a config home
/// compute the same path without depending on process env.
#[must_use]
pub fn local_pair_root_in(config_home: &std::path::Path) -> std::path::PathBuf {
    config_home.join("local-mailbox")
}

/// This process's mailbox identity — the name peers address and the inbox the
/// receiver polls. SSOT for "who am I on the mailbox": both the `send` path and
/// the REPL receiver read this, so they cannot disagree.
///
/// Resolution: the `agentName` setting if set (a clean short name the user
/// picks for pairing), else a name derived from the workspace path. The
/// derivation folds the FULL path, not just the basename, so two different
/// projects that happen to share a basename (two `app/` directories) do not
/// collide inside the shared [`local_pair_root`].
#[must_use]
pub fn local_agent_name(configured: Option<&str>, workspace_root: &std::path::Path) -> String {
    if let Some(name) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        return name.to_string();
    }
    let basename = workspace_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "scode".to_string());
    // Disambiguate same-basename folders with a short hash of the full path.
    let full_raw = workspace_root.to_string_lossy();
    let full = strip_windows_verbatim_prefix(&full_raw);
    if full.is_empty() {
        return basename;
    }
    let mut hash: u64 = 1_469_598_103_934_665_603; // FNV-1a offset basis
    for byte in full.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1_099_511_628_211);
    }
    format!("{basename}-{:06x}", hash & 0xff_ffff)
}

/// Strip the Windows extended-length verbatim prefix (`\\?\`, and its `\\?\UNC\`
/// UNC form) from a path string. These prefixes spell the same location as the
/// plain path, so an identity derived from the string must not depend on which
/// spelling a call site happened to pass. A no-op on paths without the prefix
/// (i.e. always, off Windows).
#[inline]
fn strip_windows_verbatim_prefix(path: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        std::borrow::Cow::Owned(format!(r"\\{rest}"))
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        std::borrow::Cow::Borrowed(rest)
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// A controller can require an existing peer, even if a local task has
/// the same address. The selector is never part of the stored name.
#[must_use]
pub fn explicit_peer(to: &str) -> Option<&str> {
    to.strip_prefix("peer:")
}

/// Check an exact routing key before addressing one mailbox. The sender
/// handles the broadcast selector separately.
///
/// # Errors
/// Returns an error for qualified, unsafe or ambiguous path segments.
pub fn validate_recipient(name: &str) -> Result<(), String> {
    if !a2a::valid_agent_segment(name)
        || name != name.trim()
        || name.ends_with('.')
        || name.contains(['@', ':', '*'])
    {
        return Err("invalid agent name for direct delivery".into());
    }
    Ok(())
}

/// Where a pair's conversation lives.
///
/// A conversation is addressed by its PARTICIPANTS, not by a recipient: the id
/// is derived from the unordered pair ([`a2a::conversation_id`]), so both sides
/// compute the same path with no coordination and a 1:1 pair has exactly one
/// thread. That is why every method here takes two names where the old
/// per-recipient inbox took one.
///
/// `root` is the access/isolation prefix — the standalone analog of a Nexus
/// zone:
/// - `""` over nexus: daemon-absolute (the kernel prepends the real zone).
/// - a shared per-machine dir for standalone same-machine pairs
///   ([`local_pair_root`]), so two folders can converse.
/// - the workspace root for coordinator↔sub-agent, so a sub-agent belongs to
///   its parent scode and different scodes do not cross-talk.
///
/// Framing is the backend's concern, not the path's: `StdFsBackend` writes
/// newline-delimited JSON at these paths, a `DT_STREAM` backend writes frames.
///
/// This used to be an enum whose second variant, `SharedStream`, described the
/// co-host's single stream that both parties read and write while filtering
/// their own writes. That IS a conversation — the variant was modelling the
/// general case as a special one. It is gone. The node-local
/// `/proc/{pid}/chat-with-me` pipe it served keeps its fixed path (nexus-vfs's
/// `proc_entry` creates it and that contract did not change), but the path is
/// now held directly by the co-host mailbox instead of masquerading as a
/// naming convention.
#[derive(Debug, Clone)]
pub struct InboxConvention {
    root: String,
}

impl InboxConvention {
    /// A convention rooted at `root` (empty for the nexus daemon-absolute case).
    #[must_use]
    pub fn new(root: impl Into<String>) -> Self {
        Self { root: root.into() }
    }

    /// Root-safe join: an empty root yields a daemon-absolute path, a non-empty
    /// one yields `{root}/…` with exactly one separator — never `//…`.
    #[inline]
    fn rooted(&self, absolute: &str) -> String {
        format!("{}{absolute}", self.root.trim_end_matches('/'))
    }

    /// The shared target of the two contact links.
    ///
    /// Order-free for the same reason [`Self::transcript_path`] is: the id is
    /// derived from the pair, never allocated to it.
    #[must_use]
    pub fn conversation_root(&self, a: &str, b: &str) -> String {
        self.rooted(&a2a::conversation_root_path(&a2a::conversation_id(a, b)))
    }

    /// The append-only transcript `a` and `b` both append to.
    ///
    /// Order-free: `transcript_path(a, b) == transcript_path(b, a)`, which is
    /// what lets each side derive it from its own point of view and still land
    /// on one shared log.
    #[must_use]
    pub fn transcript_path(&self, a: &str, b: &str) -> String {
        self.rooted(&a2a::conversation_transcript_path(&a2a::conversation_id(
            a, b,
        )))
    }

    /// Legacy register for disk and version 1 clients.
    #[must_use]
    pub fn reader_path(&self, a: &str, b: &str, reader: &str) -> String {
        self.rooted(&a2a::conversation_reader_path(
            &a2a::conversation_id(a, b),
            reader,
        ))
    }

    /// `agent`'s chat-list entry for its conversation with `peer` — the `DT_LINK`
    /// that makes `readdir` on the agent's presence list its conversations.
    ///
    /// The leaf is the PEER's name, not the cid: a BLAKE3 digest is one-way, so
    /// a cid-named entry would tell a receiver that a conversation exists
    /// without telling it with whom — and it could then derive no transcript
    /// path from the listing at all.
    #[must_use]
    pub fn chat_list_path(&self, agent: &str, peer: &str) -> String {
        self.rooted(&a2a::agent_conversation_link_path(agent, peer))
    }

    /// The directory every agent's presence hangs under — the namespace a
    /// broadcast enumerates.
    #[must_use]
    pub fn agents_dir(&self) -> String {
        self.rooted(a2a::A2A_INBOX_BASE)
    }

    /// The directory holding `agent`'s chat-list links, for enumeration.
    #[must_use]
    pub fn chat_list_dir(&self, agent: &str) -> String {
        self.rooted(&a2a::conversation_index(agent))
    }
}

type BackendResolver = dyn Fn() -> Result<Arc<dyn FsBackend>, String> + Send + Sync;
type StreamResolver = dyn Fn() -> Result<Arc<dyn PeerStreamBackend>, String> + Send + Sync;
type SendBinding = (Arc<dyn FsBackend>, Option<Arc<dyn StreamAppender>>);

/// Whether the next entry for this peer may proceed in the same pass.
enum RetryProgress {
    Settled,
    Held,
}

/// A fixed transport, or a host's still-unavailable binding to that transport.
/// Resolving must keep the selected namespace and return the actual backend;
/// it must never substitute a local filesystem after an error.
#[derive(Clone)]
pub(crate) enum MailboxBackend {
    // Explicit only after all peer histories for this receiver have migrated.
    Stream(Arc<StreamResolver>),
    Fixed(Arc<dyn FsBackend>),
    Resolving(Arc<BackendResolver>),
}

/// The whole time an append-error check may take, its waits included.
const RECONCILE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);
/// The longest single wait for a late commit within that deadline.
const RECONCILE_WAIT_MS: u64 = 1_000;
/// How much of the conversation an append-error check may read.
const RECONCILE_MAX_BYTES: usize = 8 << 20;

/// Only unkeyed legacy appends need a transcript search. For a replay the
/// first attempt can predate any current reader, so the safe default is zero.
#[derive(Clone, Copy, Default)]
struct LegacySearch {
    start: u64,
    assigned_timestamp: bool,
}

/// What looking for one send in a conversation found.
enum SendSearch {
    Found,
    /// Another operation already used this writer's ID.
    Conflict,
    /// Not there when checked, for this reason. It may still commit.
    Missing(&'static str),
    /// The conversation could not be read.
    Unreadable(String),
}

/// Whether a failed append is known to have written nothing, so the send can
/// be repeated without first looking for it. Only the backend's own word
/// counts: a receipt about a replica that is behind says nothing of this frame.
fn append_wrote_nothing(error: &std::io::Error) -> bool {
    nexus_vfs_client::MutationOutcome::of(error)
        == Some(nexus_vfs_client::MutationOutcome::NotCommitted)
}

/// Why a send stopped before its append.
struct Unsent {
    message: String,
    /// The backend refused the request itself, so repeating it cannot succeed.
    refused: bool,
}

impl Unsent {
    fn io(context: std::fmt::Arguments<'_>, error: &std::io::Error) -> Self {
        Self {
            message: format!("{context}: {error}"),
            refused: matches!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput
            ),
        }
    }
}

impl From<String> for Unsent {
    fn from(message: String) -> Self {
        Self {
            message,
            refused: false,
        }
    }
}

impl From<Unsent> for String {
    fn from(unsent: Unsent) -> Self {
        unsent.message
    }
}

/// The envelopes in one `tail_read` chunk: a single frame, or JSONL lines.
fn envelopes_in(data: &[u8]) -> Vec<MailboxEnvelope> {
    MailboxEnvelope::from_bytes(data).map_or_else(
        || crate::agent_mailbox::parse_envelope_lines(data),
        |envelope| vec![envelope],
    )
}

/// One persisted mailbox record. Its delivery identity is reader provenance,
/// never a field accepted from a sender's envelope.
#[derive(Clone, Debug)]
pub struct MailboxRecord {
    envelope: MailboxEnvelope,
    delivery_id: String,
}

impl MailboxRecord {
    #[must_use]
    pub fn envelope(&self) -> &MailboxEnvelope {
        &self.envelope
    }

    #[must_use]
    pub fn delivery_id(&self) -> &str {
        &self.delivery_id
    }

    fn new(
        envelope: MailboxEnvelope,
        path: &str,
        framed: bool,
        position: u64,
        within: u64,
    ) -> Self {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        if envelope.send_id.as_deref().is_none_or(str::is_empty) {
            // Legacy records can be byte-identical independent sends. Bind
            // their actual committed stream position or JSONL byte position,
            // not a batch index, timestamp, process ID or newly minted UUID.
            hash.update(b"scode-mailbox-record-v1\0");
            hash.update((path.len() as u64).to_be_bytes());
            hash.update(path.as_bytes());
            hash.update([u8::from(framed)]);
            hash.update(position.to_be_bytes());
            hash.update(within.to_be_bytes());
        }
        // Preserve the existing ID for modern logical sends, including the
        // complete content binding. No wire format or sender identity changes.
        hash.update(serde_json::to_vec(&envelope).expect("mailbox envelope serializes"));
        Self {
            envelope,
            delivery_id: format!("{:x}", hash.finalize()),
        }
    }
}

/// One committed unit of a conversation transcript: a stream append, or one
/// JSONL line of a byte log. A reader register always sits on a frame
/// boundary, so frames are what a consumer acknowledges.
#[derive(Clone, Debug)]
pub struct MailboxFrame {
    start: u64,
    end: u64,
    records: Vec<MailboxRecord>,
}

impl MailboxFrame {
    /// Transcript position the frame starts at.
    #[must_use]
    pub fn start(&self) -> u64 {
        self.start
    }

    /// Transcript position just past the frame: the register value that
    /// acknowledges it.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.end
    }

    /// The frame's delivery records, in transcript order. One stream frame can
    /// hold several.
    #[must_use]
    pub fn records(&self) -> &[MailboxRecord] {
        &self.records
    }
}

/// The unread delivery frames of one conversation, read from its register.
#[derive(Clone, Debug)]
pub struct UnreadFrames {
    start: u64,
    frames: Vec<MailboxFrame>,
}

impl UnreadFrames {
    /// The register value the read started from: a commit's `start`.
    #[must_use]
    pub fn start(&self) -> u64 {
        self.start
    }

    /// The frames holding at least one delivery, in transcript order.
    #[must_use]
    pub fn frames(&self) -> &[MailboxFrame] {
        &self.frames
    }
}

/// Serialize the host and its existing renewal worker on one A2A seat.
/// The service client owns the retained heads, proofs and recovery policy.
struct StreamSeat {
    owner: std::sync::Mutex<StreamDispatch>,
    ready: std::sync::Condvar,
    lost: std::sync::atomic::AtomicBool,
}

enum StreamRead<'a> {
    Scan(&'a mut Option<String>),
    Tail(&'a crate::HookAbortSignal),
}

struct StreamDispatch {
    inbox: Option<a2a::RemoteInbox<'static>>,
    // One live tail per contact. Only parked reads enter this queue.
    waiting: std::collections::VecDeque<String>,
}

impl StreamSeat {
    fn call<T>(
        &self,
        f: impl FnOnce(&mut a2a::RemoteInbox<'static>) -> Result<T, a2a::ReceiveError>,
    ) -> Result<T, String> {
        self.dispatch(None, |inbox, _| f(inbox))
    }

    fn dispatch<T>(
        &self,
        tail: Option<(&str, &crate::HookAbortSignal)>,
        f: impl FnOnce(&mut a2a::RemoteInbox<'static>, bool) -> Result<T, a2a::ReceiveError>,
    ) -> Result<T, String> {
        let mut owner = self
            .owner
            .lock()
            .map_err(|_| "stream receiver unavailable")?;
        let mut parked = false;
        loop {
            if self.lost.load(std::sync::atomic::Ordering::Acquire) {
                return Err("stream receiver lost".into());
            }
            let Some((peer, stop)) = tail else { break };
            if stop.is_aborted() {
                return Err("stream receiver stopped".into());
            }
            let inbox = owner.inbox.as_ref().ok_or("stream receiver released")?;
            // Give a vacancy to the oldest waiter. When even that waiter
            // cannot enter, the only eligible reads are retained heads.
            // They must be able to retry so that a slot can become free.
            let ahead = owner
                .waiting
                .front()
                .is_some_and(|first| first != peer && inbox.has_capacity_for(first));
            if !ahead && inbox.has_capacity_for(peer) {
                if parked {
                    owner.waiting.retain(|name| name != peer);
                }
                break;
            }
            if !parked {
                owner.waiting.push_back(peer.to_owned());
                parked = true;
            }
            owner = self
                .ready
                .wait(owner)
                .map_err(|_| "stream receiver unavailable")?;
        }
        let StreamDispatch { inbox, waiting } = &mut *owner;
        let inbox = inbox.as_mut().ok_or("stream receiver released")?;
        let result = f(inbox, !waiting.is_empty()).map_err(|error| {
            if matches!(error, a2a::ReceiveError::Lost) {
                self.lost.store(true, std::sync::atomic::Ordering::Release);
                self.ready.notify_all();
            }
            format!("stream receiver: {error:?}")
        });
        if let Some(first) = waiting.front() {
            // Recheck after commit, a lost reply reconciled by head(), or
            // rotation of the queue. A capacity check alone never reads VFS.
            if parked || inbox.has_capacity_for(first) {
                self.ready.notify_all();
            }
        }
        result
    }

    fn commit(&self, peer: &str, start: u64, end: u64) -> Result<CommitOutcome, String> {
        if self.call(|inbox| inbox.commit(peer, start..end))? {
            Ok(CommitOutcome::Committed)
        } else {
            Ok(CommitOutcome::Refused(CommitRefusalReason::PositionMoved))
        }
    }

    fn read(
        &self,
        mailbox: &Mailbox,
        peer: &str,
        mode: StreamRead<'_>,
    ) -> Result<Option<UnreadFrames>, String> {
        let tail = match &mode {
            StreamRead::Tail(stop) => Some((peer, *stop)),
            StreamRead::Scan(_) => None,
        };
        self.dispatch(tail, |inbox, queued| {
            // A discovery scan must not take a vacancy ahead of a parked
            // worker. The tail path has already passed the FIFO check.
            if (queued && tail.is_none()) || !inbox.has_capacity_for(peer) {
                if let StreamRead::Scan(deferred) = mode {
                    deferred.get_or_insert_with(|| peer.to_owned());
                }
                return Ok(None);
            }
            #[cfg(test)]
            tests::HEAD_CALLS.set(tests::HEAD_CALLS.get() + 1);
            let (interval, data) = match inbox.head(peer, 0) {
                Err(
                    error @ (a2a::ReceiveError::MissingTranscript
                    | a2a::ReceiveError::IncompatibleFrame),
                ) => {
                    // This specific contact has no presentable head. Preserve
                    // its position and keep the rest of the inbox readable.
                    let reason = format!("stream input held for {peer}: {error:?}");
                    if last_receiver_error(mailbox.self_id()).as_deref() != Some(reason.as_str()) {
                        report_receiver_error(mailbox, "stream", reason);
                    }
                    return Ok(None);
                }
                other => other?,
            };
            let start = interval.start;
            let Some(data) = data else {
                return Ok(Some(UnreadFrames {
                    start,
                    frames: Vec::new(),
                }));
            };
            let end = interval.end;
            let env = MailboxEnvelope::from_bytes(data).ok_or(a2a::ReceiveError::Refused)?;
            let record = MailboxRecord::new(env, &mailbox.transcript_path(peer), true, end, 0);
            Ok(Some(UnreadFrames {
                start,
                frames: vec![MailboxFrame {
                    start,
                    end,
                    records: vec![record],
                }],
            }))
        })
    }
}

impl crate::fs_backend::FsLock for StreamSeat {
    fn renew(&self) -> std::io::Result<bool> {
        self.call(a2a::RemoteInbox::renew)
            .map(|()| true)
            .map_err(std::io::Error::other)
    }
}

impl StreamSeat {
    fn stop_tails(&self, stop: &crate::HookAbortSignal) {
        stop.abort();
        // Synchronize with the predicate check before parking.
        let mut owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owner.waiting.clear();
        self.ready.notify_all();
    }

    fn release(&self) {
        self.lost.store(true, std::sync::atomic::Ordering::Release);
        let stored = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .inbox
            .take();
        self.ready.notify_all();
        if let Some(inbox) = stored {
            if let Err(error) = inbox.release() {
                tracing::warn!(?error, "stream receiver release not confirmed");
            }
        }
    }
}

impl Drop for StreamSeat {
    fn drop(&mut self) {
        self.release();
    }
}

/// The right to deliver and commit for one mailbox. Keep this alive across
/// notification, presentation and acknowledgement, including the time the
/// host spends consuming the input. Dropping it releases the agent's seat.
pub struct MailboxReceiver {
    mailbox: Arc<Mailbox>,
    seat: Arc<HeldLease>,
    streams: Option<Arc<StreamSeat>>,
    // One scheduling hint for serial inventories. Never a durable read position.
    first_deferred: Option<String>,
}

/// A one-shot rescan hint, detached from the inbox and its commit authority.
/// Hosts drop their dispatcher locks before waiting. Legacy backends and
/// failed waits use the same bounded reconciliation interval.
#[derive(Default)]
pub struct MailboxWait(Option<a2a::RemoteWait<'static>>);

impl MailboxWait {
    /// True on a VFS hint. Recheck the authoritative inbox after any outcome
    /// unless the worker was stopped.
    pub fn wait(self, stop: &crate::HookAbortSignal) -> bool {
        if stop.is_aborted() {
            return false;
        }
        let started = std::time::Instant::now();
        if let Some(wait) = self.0 {
            let stopped = stop.clone();
            match wait.wait_until(async move { stopped.cancelled().await }) {
                Ok(changed) => return changed && !stop.is_aborted(),
                Err(_) if stop.is_aborted() => return false,
                Err(error) => tracing::debug!(?error, "mailbox wait unavailable"),
            }
        }
        let interval = std::time::Duration::from_millis(CONVERSATION_DISCOVERY_MS);
        let _ = stop.wait_timeout(interval.saturating_sub(started.elapsed()));
        false
    }
}

impl MailboxReceiver {
    /// A failed or overdue renewal ends this receiver permanently.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.seat.is_valid()
            && self
                .streams
                .as_ref()
                .is_none_or(|s| !s.lost.load(std::sync::atomic::Ordering::Acquire))
    }

    // Do not lend an unguarded mailbox to a dispatcher. Reads may block
    // through a failed renewal, so fence both sides of each operation.
    fn checked<T>(&self, op: impl FnOnce(&Mailbox) -> Result<T, String>) -> Result<T, String> {
        if !self.is_valid() {
            return Err("receiver seat lost".into());
        }
        let result = op(&self.mailbox)?;
        self.is_valid()
            .then_some(result)
            .ok_or_else(|| "receiver seat lost".into())
    }

    /// Whether the host authenticates the sender of each input.
    #[must_use]
    pub fn authenticates_senders(&self) -> bool {
        self.mailbox.authenticates_senders()
    }

    /// Discover only the contacts visible to this receiving instance.
    ///
    /// # Errors
    /// Returns an error on discovery failure or loss of ownership.
    pub fn list_conversations(&self) -> Result<Vec<String>, String> {
        self.checked(|mailbox| match &self.streams {
            Some(streams) => streams.call(|inbox| inbox.peers(&[], 0)),
            None => mailbox.list_conversations(),
        })
    }

    /// Watch the complete contact snapshot and only the admitted peers that
    /// just returned empty. Pending or withheld heads must not cause a loop.
    #[must_use]
    pub fn prepare_wait(&self, previous: Vec<String>, idle: Vec<String>) -> MailboxWait {
        MailboxWait(self.streams.as_ref().and_then(|streams| {
            streams
                .call(|inbox| inbox.prepare_wait(previous, idle, CONVERSATION_DISCOVERY_MS))
                .ok()
        }))
    }

    /// Read one contact during a scan. None defers this contact only. It
    /// never proves there is no backlog and grants no right to commit.
    ///
    /// # Errors
    /// Authentication, ownership, transport and storage errors fail the scan.
    pub fn inspect_unread(&self, peer: &str) -> Result<Option<UnreadFrames>, String> {
        self.inspect_contact(peer, None, &mut None)
    }

    // Shared by native discovery and ACP inventory. Do not retain hints
    // across scans, turns or route changes. The inbox excludes pending heads.
    fn idle_positions(
        &self,
        selected: &[&str],
    ) -> Result<std::collections::HashMap<String, u64>, String> {
        let mut empty = std::collections::HashMap::new();
        if let Some(streams) = &self.streams {
            for batch in selected.chunks(a2a::RemoteInbox::INSPECTION_BATCH) {
                let hints = self.checked(|_| streams.call(|inbox| inbox.idle_positions(batch)))?;
                empty.extend(hints);
            }
        }
        Ok(empty)
    }

    fn inspect_contact(
        &self,
        peer: &str,
        idle: Option<u64>,
        deferred: &mut Option<String>,
    ) -> Result<Option<UnreadFrames>, String> {
        self.checked(|mailbox| match (&self.streams, idle) {
            (Some(_), Some(start)) => Ok(Some(UnreadFrames {
                start,
                frames: Vec::new(),
            })),
            (Some(streams), None) => streams.read(mailbox, peer, StreamRead::Scan(deferred)),
            (None, _) if !mailbox.legacy_contact_ready(peer)? => Ok(None),
            (None, _) => mailbox.unread_frames(peer).map(Some),
        })
    }

    /// Inspect an authorized directory snapshot once, returning the mapped
    /// results in directory order. When outstanding proofs fill the inbox,
    /// the first contact denied a slot gets first chance on the next scan.
    /// An incompatible or missing head does not reserve that chance.
    ///
    /// # Errors
    /// A failed read or a lost seat invalidates the entire inventory.
    pub fn scan_unread<T>(
        &mut self,
        contacts: &[String],
        admits: impl Fn(&str) -> bool,
        mut map: impl FnMut(&str, &UnreadFrames) -> T,
    ) -> Result<Vec<T>, String> {
        let selected: Vec<_> = contacts
            .iter()
            .map(String::as_str)
            .filter(|peer| admits(peer))
            .collect();
        let empty = self.idle_positions(&selected)?;
        let start = self
            .first_deferred
            .as_deref()
            .and_then(|name| selected.iter().position(|peer| *peer == name))
            .unwrap_or(0);
        let (before, after) = selected.split_at(start);
        let mut deferred = None;
        let mut rows = Vec::new();
        let mut inspect = |group: &[&str]| -> Result<usize, String> {
            for &peer in group {
                let idle = empty.get(peer).copied();
                if let Some(page) = self.inspect_contact(peer, idle, &mut deferred)? {
                    rows.push(map(peer, &page));
                }
            }
            Ok(rows.len())
        };
        let wrap = inspect(after)?;
        inspect(before)?;
        self.checked(|_| Ok(()))?;
        self.first_deferred = deferred;
        rows.rotate_left(wrap);
        Ok(rows)
    }

    /// Read a delivery snapshot under the seat used for its later commit.
    ///
    /// # Errors
    /// Returns an error on a failed read or loss of ownership.
    pub fn unread_frames(&self, peer: &str) -> Result<UnreadFrames, String> {
        self.inspect_unread(peer)?
            .ok_or_else(|| format!("receiver deferred {peer}"))
    }

    /// Apply the same conditional commit as [`Mailbox::commit_through`]
    /// without acquiring a second receiver seat. For a stream, pass back
    /// both bounds of the frame returned by this receiver.
    ///
    /// # Errors
    /// Returns an error on a storage failure while ownership still holds.
    pub fn commit_through(
        &self,
        peer: &str,
        start: u64,
        end: u64,
    ) -> Result<CommitOutcome, String> {
        if let Some(streams) = &self.streams {
            if !self.is_valid() {
                return Ok(CommitOutcome::Refused(CommitRefusalReason::LeaseLost));
            }
            return streams.commit(peer, start, end);
        }
        self.mailbox.commit_seated(&self.seat, peer, start, end)
    }
}

/// What [`Mailbox::commit_through`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitOutcome {
    /// The register moved from `start` to `end`.
    Committed,
    /// The register was already at or past `end`; it stays where it is.
    Already,
    /// The register stays where it is, for this reason.
    Refused(CommitRefusalReason),
}

/// Why [`Mailbox::commit_through`] left the register alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitRefusalReason {
    /// Another instance holds this conversation's reader, or this claim was
    /// lost before the write.
    LeaseLost,
    /// The register is neither at `start` nor past `end`, or the stream
    /// interval does not match the receiver's outstanding frame.
    PositionMoved,
}

type RecordSink = dyn Fn(&MailboxRecord) -> bool + Send + Sync;

impl MailboxBackend {
    #[inline]
    pub(crate) fn resolve(&self) -> Result<Arc<dyn FsBackend>, String> {
        match self {
            Self::Stream(resolve) => Ok(resolve()?),
            Self::Fixed(backend) => Ok(Arc::clone(backend)),
            Self::Resolving(resolve) => resolve(),
        }
    }

    // Pin both interfaces to one resolution, even when the credential
    // arrived after startup. Never enable keyed writes on a legacy node.
    fn for_send(&self) -> Result<SendBinding, String> {
        if let Self::Stream(resolve) = self {
            let backend = resolve()?;
            Ok((backend.clone(), Some(backend)))
        } else {
            Ok((self.resolve()?, None))
        }
    }
}

/// A positive observation is local to the connection that made it. No
/// lock spans I/O and a reconnect does not retain the previous credentials.
#[derive(Default)]
struct ContactBindings(std::sync::Mutex<HashMap<String, Weak<dyn FsBackend>>>);

impl ContactBindings {
    fn contains(&self, peer: &str, backend: &Arc<dyn FsBackend>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(peer)
            .is_some_and(|old| old.ptr_eq(&Arc::downgrade(backend)))
    }

    fn remember(&self, peer: &str, backend: &Arc<dyn FsBackend>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(peer.to_owned(), Arc::downgrade(backend));
    }
}

/// Transport-agnostic agent mailbox.
///
/// Wraps an [`FsBackend`] + path convention, providing send/receive that
/// works identically whether the underlying transport is a local JSONL
/// file or a nexus `DT_STREAM`.
pub struct Mailbox {
    backend: MailboxBackend,
    self_id: String,
    convention: InboxConvention,
    /// Seeing a transcript never exempts a sender from checking both links.
    provisioned: ContactBindings,
    observed: ContactBindings,
    /// Whether every writer this mailbox reads was authenticated by its
    /// transport, so a frame's `from` is the writer's identity rather than its
    /// claim. Set by the constructor that knows: never by a sender.
    authenticated_senders: bool,
    /// Sends whose delivery could not be confirmed, until a retry settles them.
    outbox: crate::send_outbox::SendOutbox,
    /// Held for one retry pass, so two passes never retry one send at once.
    outbox_pass: std::sync::Mutex<()>,
    /// How often [`spawn_outbox_retrier`] looks for queued sends that are due,
    /// and the first gap of their back-off.
    outbox_retry_interval: std::time::Duration,
    /// What this process's consumer is being offered or has accepted, and the
    /// read position has not passed yet.
    handovers: Handovers,
}

impl Mailbox {
    pub fn new(backend: Arc<dyn FsBackend>, self_id: String, convention: InboxConvention) -> Self {
        Self::with_backend(MailboxBackend::Fixed(backend), self_id, convention)
    }

    #[inline]
    fn with_backend(backend: MailboxBackend, self_id: String, convention: InboxConvention) -> Self {
        Self {
            backend,
            outbox: crate::send_outbox::SendOutbox::in_config_home(
                &crate::config::default_config_home(),
                &convention.agents_dir(),
                &self_id,
            ),
            self_id,
            convention,
            provisioned: ContactBindings::default(),
            observed: ContactBindings::default(),
            authenticated_senders: false,
            outbox_pass: std::sync::Mutex::new(()),
            outbox_retry_interval: OUTBOX_RETRY_INTERVAL,
            handovers: Handovers::default(),
        }
    }

    /// Keep this mailbox's queued sends in `outbox` instead of under the
    /// config home.
    #[must_use]
    pub fn with_outbox(mut self, outbox: crate::send_outbox::SendOutbox) -> Self {
        self.outbox = outbox;
        self
    }

    /// Look for this mailbox's due sends, and start their back-off, every
    /// `interval` instead of every [`OUTBOX_RETRY_INTERVAL`].
    #[must_use]
    pub fn with_outbox_retry_interval(mut self, interval: std::time::Duration) -> Self {
        self.outbox_retry_interval = interval;
        self
    }

    /// Declare that the transport behind this mailbox authenticates every
    /// writer, so each frame's `from` is the writer's identity. Only the host
    /// that built the transport knows this: a node's certificate-only mTLS
    /// connection, or a co-host whose daemon arms the stamping hook.
    #[must_use]
    pub fn with_authenticated_senders(mut self, authenticated: bool) -> Self {
        self.authenticated_senders = authenticated;
        self
    }

    /// Whether a message read here has a verified sender (see
    /// [`Self::with_authenticated_senders`]).
    #[must_use]
    #[inline]
    pub fn authenticates_senders(&self) -> bool {
        self.authenticated_senders
    }

    /// Use the authenticated stream service for an actor whose entire inbox
    /// has been provisioned or migrated. Never infer migration from a read
    /// error, a missing register or a server version.
    #[must_use]
    pub fn over_migrated_nexus(
        backend: Arc<crate::fs_backend::NexusVfsFsBackend>,
        actor: String,
    ) -> Self {
        Self::migrated_nexus_resolving(actor, move || Ok(Arc::clone(&backend)))
    }

    /// Keep the owner's stream format while a node credential is pending.
    /// A resolver error leaves the same mailbox available for recovery.
    #[must_use]
    pub fn migrated_nexus_resolving(
        actor: String,
        resolve: impl Fn() -> Result<Arc<crate::fs_backend::NexusVfsFsBackend>, String>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self::stream_resolving(actor, resolve)
    }

    /// Pin the planted co-host context before erasing its transport type.
    ///
    /// # Errors
    /// A stream namespace requires explicit opt-in and an authenticated,
    /// unrestricted actor. No legacy receiver is created on rejection.
    pub fn for_cohost<K: kernel::kernel::convenience::KernelConvenience + KernelFsAccess>(
        backend: Arc<KernelFsBackend<K>>,
        actor: String,
        authenticated_senders: bool,
        storage: a2a::PeerStorage,
    ) -> Result<Self, String> {
        if storage.is_legacy() {
            return Ok(Self::daemon_absolute(backend, actor)
                .with_authenticated_senders(authenticated_senders));
        }
        if !authenticated_senders {
            return Err("managed peer streams require authenticated senders".into());
        }
        crate::nexus_mailbox::check_peer_storage(storage)?;
        backend.receiver_zone(&actor)?;
        Ok(Self::stream_resolving(actor, move || Ok(backend.clone())))
    }

    fn stream_resolving<B: PeerStreamBackend + 'static>(
        actor: String,
        resolve: impl Fn() -> Result<Arc<B>, String> + Send + Sync + 'static,
    ) -> Self {
        let resolve = move || -> Result<Arc<dyn PeerStreamBackend>, String> { Ok(resolve()?) };
        Self::with_backend(
            MailboxBackend::Stream(Arc::new(resolve)),
            actor,
            InboxConvention::new(String::new()),
        )
        .with_authenticated_senders(true)
    }

    /// A mailbox addressing the daemon's own path space: `self_id`'s
    /// conversations at absolute `/conversations/...`, over whatever backend
    /// reaches that daemon.
    ///
    /// Deliberately NOT named for a caller. Both ways of running an agent land
    /// here — co-hosted in the daemon over the in-process VFS, and standalone
    /// over the gRPC backend — because they differ in their BACKEND and in
    /// nothing else. Naming it for one of them is how the other grows a second
    /// spelling of the same thing.
    ///
    /// Having one constructor is also what keeps the pairing right. Assembling
    /// a backend and a convention by hand at each call site is how the two end
    /// up mismatched, and the mistake is silent: a rooted convention over a
    /// daemon backend writes to a path nothing tails.
    #[must_use]
    pub fn daemon_absolute(backend: Arc<dyn FsBackend>, self_id: String) -> Self {
        Self::new(backend, self_id, InboxConvention::new(String::new()))
    }

    /// Keep a daemon namespace while its host prepares this agent's connection.
    /// Every IO path, including the existing receiver, uses the same resolver.
    /// A failed resolution is an explicit IO failure, never an empty scope.
    #[inline]
    #[must_use]
    pub fn daemon_resolving(
        self_id: String,
        resolve: impl Fn() -> Result<Arc<dyn FsBackend>, String> + Send + Sync + 'static,
    ) -> Self {
        Self::with_backend(
            MailboxBackend::Resolving(Arc::new(resolve)),
            self_id,
            InboxConvention::new(String::new()),
        )
    }

    /// A mailbox rooted under a host directory: `self_id`'s conversations at
    /// `{root}/conversations/...` over the host filesystem.
    ///
    /// The counterpart to [`Self::daemon_absolute`] for a `scode` running with
    /// no daemon to reach. Same conversations, same addressing, same receiver —
    /// the root is the only difference, and it is the one thing two call sites
    /// must not each decide for themselves.
    #[must_use]
    pub fn workspace_local(root: &std::path::Path, self_id: String) -> Self {
        Self::workspace_at(Arc::new(crate::fs_backend::StdFsBackend), root, self_id)
    }

    /// A mailbox rooted at its backend's own workspace, independently of the shell.
    ///
    /// # Errors
    /// The backend cannot resolve its working root.
    pub fn workspace(fs: Arc<dyn FsBackend>, self_id: String) -> std::io::Result<Self> {
        let root = fs.working_root()?;
        Ok(Self::workspace_at(fs, std::path::Path::new(&root), self_id))
    }

    /// A mailbox at an explicit root in the supplied backend's namespace.
    #[must_use]
    pub fn workspace_at(fs: Arc<dyn FsBackend>, root: &std::path::Path, self_id: String) -> Self {
        Self::new(
            fs,
            self_id,
            InboxConvention::new(
                strip_windows_verbatim_prefix(&root.to_string_lossy()).into_owned(),
            ),
        )
    }

    /// Create the recipient's inbox stream if this mailbox has not already.
    ///
    /// A send to an agent that has never run has to work — an inbox is durable
    /// precisely so a message can wait for its reader — and an agent that has
    /// never run has no stream yet. Nobody else can create it either: the
    /// recipient is not here to provision its own, and the sender is the only
    /// party that knows the message exists.
    ///
    /// Skipping this was silent, destructive data loss. `is_append_stream` is a
    /// test of the PATH's shape for the VFS backend — every `…/chat-with-me`
    /// answers yes — so an append to an unprovisioned inbox did not fail. It
    /// created a plain entry at the stream's path, returned success to the
    /// sender, and left a path that can never become a stream again:
    ///
    /// ```text
    /// send    -> Ok                        the sender is told it was delivered
    /// read    -> StreamNotFound            the recipient can never see it
    /// ensure  -> entry_type immutable      and can never repair its own inbox
    /// ```
    fn ensure_provisioned(
        &self,
        backend: &Arc<dyn FsBackend>,
        recipient: &str,
    ) -> Result<(), Unsent> {
        if self.provisioned.contains(recipient, backend) {
            return Ok(());
        }
        self.build_conversation(backend.as_ref(), recipient)?;
        self.provisioned.remember(recipient, backend);
        Ok(())
    }

    /// An index can be published before the legacy register is safe to
    /// access. Defer only a missing first transcript, never a denied stat,
    /// a disappearing log or a failed register read. The node still checks
    /// the storage type and permissions on the actual operation.
    fn legacy_contact_ready(&self, peer: &str) -> Result<bool, String> {
        let backend = self.backend.resolve()?;
        if self.observed.contains(peer, &backend) || self.provisioned.contains(peer, &backend) {
            return Ok(true);
        }
        let path = self.transcript_path(peer);
        // exists() can deliberately hide permission refusals as absence.
        match backend.stat(&path) {
            Ok(_) => {
                self.observed.remember(peer, &backend);
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("inspect first transcript {path}: {error}")),
        }
    }

    /// Whether the backend frames appends at `path` itself (a `DT_STREAM` record
    /// per append) rather than leaving framing to us (a JSONL line per append).
    ///
    /// Classification comes from the backend's current entry type. Errors
    /// propagate to the caller. Polling obtains data and its cursor directly
    /// through `tail_read` within that operation's wait budget.
    #[inline]
    fn backend_frames(&self, path: &str) -> Result<bool, String> {
        Ok(Self::classify(self.backend.resolve()?.as_ref(), path)?)
    }

    /// [`Self::backend_frames`], keeping what kind of failure stopped it.
    fn classify(backend: &dyn FsBackend, path: &str) -> Result<bool, Unsent> {
        backend
            .is_append_stream(path)
            .map_err(|error| Unsent::io(format_args!("classify mailbox {path}"), &error))
    }

    /// A nexus A2A mailbox for `agent` over an already-dialled client.
    ///
    /// The one place that says what a nexus A2A mailbox is made of. Pairing a
    /// backend with a convention by hand at each call site is how they end up
    /// mismatched — a `LocalJsonl` convention over a VFS backend writes lines
    /// nothing tails, and the mistake is silent.
    ///
    /// The underlying [`NexusVfsFsBackend::from_arc`] context is unverified
    /// env metadata, not a server-verifiable credential: every operation
    /// through this mailbox fails closed before any RPC. A mailbox that
    /// performs IO needs the mTLS pairing — [`Self::over_nexus_mtls`].
    #[must_use]
    pub fn over_nexus(
        client: Arc<nexus_vfs_client::NexusVfsClient>,
        agent: impl Into<String>,
        auth_token: impl Into<String>,
    ) -> Self {
        Self::new(
            Arc::new(crate::fs_backend::NexusVfsFsBackend::from_arc(
                client,
                auth_token.into(),
            )),
            agent.into(),
            InboxConvention::new(String::new()),
        )
    }

    /// The same mailbox over a connection that IS the credential: an mTLS
    /// client certificate the daemon verifies (identity from its SAN). The
    /// fail-closed env/delegation context behind [`Self::over_nexus`] does not
    /// apply — the transport itself is the server-verified authorization — but
    /// a host-injected `NEXUS_RESOURCE_SCOPE` still narrows it.
    #[must_use]
    pub fn over_nexus_mtls(
        client: Arc<nexus_vfs_client::NexusVfsClient>,
        agent: impl Into<String>,
        auth_token: impl Into<String>,
        zone_id: impl Into<String>,
    ) -> Self {
        Self::new(
            Arc::new(crate::fs_backend::NexusVfsFsBackend::from_arc_mtls(
                client,
                auth_token.into(),
                zone_id,
            )),
            agent.into(),
            InboxConvention::new(String::new()),
        )
        // The certificate is the credential: the daemon authenticated every
        // writer and its stamping hook wrote each `from`.
        .with_authenticated_senders(true)
    }

    #[must_use]
    #[inline]
    pub fn self_id(&self) -> &str {
        &self.self_id
    }

    /// Publish the frontend's identity from its owned worker, independently of
    /// inbox delivery. A temporarily unavailable node is retried until detach.
    pub fn announce_attachment(
        &self,
        session: &str,
        frontend: &str,
        workspace: &str,
        stop: crate::HookAbortSignal,
    ) -> Option<std::thread::JoinHandle<()>> {
        let machine = gethostname::gethostname();
        let machine = machine.to_str()?;
        if session.is_empty()
            || !matches!(frontend, "scode" | "Codex" | "Claude Code")
            || [machine, workspace].iter().any(|part| {
                part.trim().is_empty()
                    || part.contains(['/', '\\'])
                    || part.chars().any(char::is_control)
            })
        {
            return None;
        }
        let label = format!("{frontend} · {machine} · {workspace}");
        let label = if label.chars().count() > crate::agent_description::MAX_DESCRIPTION_CHARS {
            let mut short: String = label
                .chars()
                .take(crate::agent_description::MAX_DESCRIPTION_CHARS - 1)
                .collect();
            short.push('…');
            short
        } else {
            label
        };
        let store = self.description_store(self.self_id()).ok()?;
        let session = session.to_owned();
        std::thread::Builder::new()
            .name("a2a-peer-description".into())
            .spawn(move || {
                while !stop.is_aborted() {
                    match store.publish_attachment(&session, &label) {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(%error, "peer attachment description will retry");
                        }
                    }
                    sleep_unless_aborted(&stop, 30_000);
                }
            })
            .inspect_err(
                |error| tracing::warn!(%error, "cannot start peer description publication"),
            )
            .ok()
    }

    /// The persistent description in this mailbox's actual agent namespace.
    pub fn description_store(
        &self,
        agent: &str,
    ) -> std::io::Result<crate::agent_description::DescriptionStore> {
        if agent.is_empty() || agent == "." || agent == ".." || agent.contains(['/', '\\', '\0']) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid agent name",
            ));
        }
        Ok(crate::agent_description::DescriptionStore::new(
            self.backend.clone(),
            format!(
                "{}/{agent}/{}",
                self.convention.agents_dir(),
                crate::agent_description::DESCRIPTION_FILE
            ),
        ))
    }

    /// Read-only binding of this exact mailbox, before any A2A IO.
    #[must_use]
    pub fn binding(&self) -> crate::external_a2a::MailboxBinding {
        crate::external_a2a::MailboxBinding {
            actor: self.self_id.clone(),
            namespace_root: self.convention.root.clone(),
        }
    }

    /// The transcript this mailbox and `peer` share.
    ///
    /// There is no "my inbox" any more, which is the point: a conversation is
    /// addressed by its PAIR, so the same call serves both directions — what I
    /// read from `peer` and what I write to `peer` are one path. The old
    /// `inbox_path(name)` / `own_inbox_path()` split existed only because a
    /// per-recipient inbox had two different answers for those two questions.
    #[must_use]
    #[inline]
    pub fn transcript_path(&self, peer: &str) -> String {
        self.convention.transcript_path(&self.self_id, peer)
    }

    /// Provision this agent's inbox (idempotent).
    ///
    /// A terminal `scode` is not a managed agent, so nothing registers an
    /// inbox on its behalf — it has to ensure its own exists before a receiver
    /// can read it. The a2a storage policy selects the legacy ring or
    /// keep-forever WAL when provisioning a pair.
    ///
    /// Unconditional, because every backend's `create_append_log` is already
    /// idempotent — the file one writes only when the path is absent, the
    /// kernel one returns early on an existing entry, and the VFS one is
    /// `ensure_stream`.
    ///
    /// It used to skip the call when [`Self::backend_frames`] said the path was
    /// a stream, which read as "already provisioned" and was not. For the VFS
    /// backend that predicate is a test of the path's SHAPE — every
    /// `…/chat-with-me` answers yes — so the check was always true and the
    /// stream was never created. A standalone agent's inbox therefore did not
    /// exist, and its receiver got `StreamNotFound` on every poll. Unit tests
    /// could not see it: the shape is right, the code runs, and only a real
    /// daemon has an opinion about whether the stream is there.
    /// This agent's recorded position in its conversation with `peer`, or
    /// `None` if it has never read that conversation.
    ///
    /// Readable rather than private because the position is a durable fact
    /// ABOUT the conversation, not bookkeeping private to the receiver: an
    /// operator asking "has this agent seen it yet?" and a test asserting that
    /// a receiver advanced past what it surfaced are the same question, and
    /// neither should have to reconstruct the register's path to ask it.
    ///
    /// # Errors
    /// Returns an error when the register exists but cannot be read or parsed.
    pub fn read_position(&self, peer: &str) -> Result<Option<u64>, String> {
        self.conversation_reader(peer).load()
    }

    /// Read without advancing the durable cursor. The returned receipt holds
    /// the exclusive reader until acknowledgement or drop. A dropped batch
    /// stays unread, including after a process crash.
    pub fn read_unread(&self, peer: &str) -> Result<Option<UnreadBatch>, String> {
        let Some(seat) = self.claim_receiver()? else {
            return Ok(None);
        };
        self.read_unread_seated(peer, &seat)
    }

    fn read_unread_seated(
        &self,
        peer: &str,
        seat: &Arc<HeldLease>,
    ) -> Result<Option<UnreadBatch>, String> {
        let Some(reader) = self.conversation_reader(peer).acquire(Arc::clone(seat))? else {
            return Ok(None);
        };
        let (messages, next) = self.poll_conversation(peer, reader.cursor.position(), 0)?;
        Ok(Some(UnreadBatch {
            messages,
            next,
            reader,
        }))
    }

    /// Acquire this agent's single receiver for a long-lived delivery worker.
    /// Returns `None` while another instance owns the seat.
    ///
    /// # Errors
    /// Returns an error when the backend cannot acquire the seat.
    pub fn try_receive(self: &Arc<Self>) -> Result<Option<MailboxReceiver>, String> {
        if let MailboxBackend::Stream(resolve) = &self.backend {
            let backend = resolve()?;
            let requested = std::time::Instant::now();
            let Some(owner) = backend.receive_streams(&self.self_id)? else {
                return Ok(None);
            };
            let streams = Arc::new(StreamSeat {
                owner: std::sync::Mutex::new(StreamDispatch {
                    inbox: Some(owner.into_inbox()),
                    waiting: std::collections::VecDeque::new(),
                }),
                ready: std::sync::Condvar::new(),
                lost: std::sync::atomic::AtomicBool::new(false),
            });
            // Only an explicit Busy response means standby. A grant can
            // arrive after our local safety window. Drop it and report the
            // failed acquisition instead of claiming a different owner exists.
            let seat = HeldLease::maintain(streams.clone(), true, requested)?
                .ok_or("stream receiver grant arrived outside the local safety window")?;
            return Ok(Some(MailboxReceiver {
                mailbox: Arc::clone(self),
                seat: Arc::new(seat),
                streams: Some(streams),
                first_deferred: None,
            }));
        }
        Ok(self.claim_receiver()?.map(|seat| MailboxReceiver {
            mailbox: Arc::clone(self),
            seat,
            streams: None,
            first_deferred: None,
        }))
    }

    /// The delivery frames after this agent's register in the conversation with
    /// `peer`, read without claiming the reader or moving anything.
    ///
    /// This snapshot does not authorize delivery. A host delivering the frames
    /// must hold a [`MailboxReceiver`] from before the scan through commit.
    /// Session-control records are left out, as for every peer consumer; a
    /// frame left with no delivery record is not offered, and a commit to a
    /// later frame's end passes over it.
    ///
    /// # Errors
    /// Returns an error when the register or the transcript cannot be read.
    pub fn unread_frames(&self, peer: &str) -> Result<UnreadFrames, String> {
        let start = self.read_position(peer)?.unwrap_or(0);
        let (frames, _) = self.delivery_frames(peer, start, 0)?;
        Ok(UnreadFrames { start, frames })
    }

    /// The same peer data, with the same frame boundaries, for native and ACP
    /// consumers. Session control has its own generation-aware codec and reader.
    fn delivery_frames(
        &self,
        peer: &str,
        start: u64,
        block_ms: u64,
    ) -> Result<(Vec<MailboxFrame>, u64), String> {
        let (frames, next) = self.poll_tail_frames(&self.transcript_path(peer), start, block_ms)?;
        let frames = frames
            .into_iter()
            .filter_map(|mut frame| {
                frame
                    .records
                    .retain(|record| record.envelope.kind != a2a::session::SESSION_KIND);
                (!frame.records.is_empty()).then_some(frame)
            })
            .collect();
        Ok((frames, next))
    }

    /// Move this agent's register in the conversation with `peer` from `start`
    /// to `end`, if it is still at `start`.
    ///
    /// The receiver seat is claimed for this write alone and released afterwards.
    /// A register already at or past `end` is left as it is: the range was
    /// committed before, so the call succeeds without moving it backwards. A
    /// register anywhere else, or a seat held by another instance, refuses.
    ///
    /// # Errors
    /// Returns an error when the reader cannot be claimed or the register
    /// write fails while the claim still holds.
    pub fn commit_through(
        &self,
        peer: &str,
        start: u64,
        end: u64,
    ) -> Result<CommitOutcome, String> {
        let Some(seat) = self.claim_receiver()? else {
            return Ok(CommitOutcome::Refused(CommitRefusalReason::LeaseLost));
        };
        self.commit_seated(&seat, peer, start, end)
    }

    fn commit_seated(
        &self,
        seat: &Arc<HeldLease>,
        peer: &str,
        start: u64,
        end: u64,
    ) -> Result<CommitOutcome, String> {
        let Some(mut reader) = self.conversation_reader(peer).acquire(Arc::clone(seat))? else {
            return Ok(CommitOutcome::Refused(CommitRefusalReason::LeaseLost));
        };
        if reader.cursor.position() >= end {
            return Ok(CommitOutcome::Already);
        }
        if reader.cursor.position() != start {
            return Ok(CommitOutcome::Refused(CommitRefusalReason::PositionMoved));
        }
        match reader.commit(end, &[]) {
            Ok(()) => Ok(CommitOutcome::Committed),
            Err(refusal) if refusal.loss.is_some() || !reader.is_valid() => {
                Ok(CommitOutcome::Refused(CommitRefusalReason::LeaseLost))
            }
            Err(refusal) => Err(format!("commit {peer} {start}..{end}: {refusal}")),
        }
    }

    /// Gather pending deliveries across conversations, retaining their receipts.
    pub fn read_pending(&self) -> Result<PendingMessages, String> {
        let mut batches = Vec::new();
        let Some(seat) = self.claim_receiver()? else {
            return Ok(PendingMessages { batches });
        };
        for peer in self.list_conversations()? {
            if !self.legacy_contact_ready(&peer)? {
                continue;
            }
            if let Some(batch) = self.read_unread_seated(&peer, &seat)? {
                batches.push(batch);
            }
        }
        Ok(PendingMessages { batches })
    }

    /// Make this agent discoverable before it has any conversations.
    ///
    /// Creates the agent's chat-list directory and nothing else. Without it a
    /// receiver leaves NO trace until somebody writes to it: it cannot be
    /// listed, an operator cannot see that it is running, and a sender has no
    /// way to tell "this agent is up but idle" from "this name is a typo". The
    /// per-recipient inbox this replaced gave that for free, because the inbox
    /// itself was the presence; a conversation belongs to a pair, so presence
    /// has to be stated separately.
    ///
    /// Idempotent, and deliberately NOT a precondition for delivery — a send
    /// provisions what it needs, so an agent that has never run still receives.
    ///
    /// # Errors
    /// Returns an error when the directory cannot be created.
    pub fn ensure_presence(&self) -> Result<(), String> {
        let dir = self.convention.chat_list_dir(&self.self_id);
        self.backend
            .resolve()?
            .create_dir_all(&dir)
            .map_err(|e| format!("announce {} at {dir}: {e}", self.self_id))
    }

    /// Index the conversation under BOTH agents, then create the transcript.
    ///
    /// Both directions, because whichever side sends first provisions, and the
    /// side that has to DISCOVER the conversation is the other one: a receiver
    /// finds what to tail by listing its own chat list, so an entry filed only
    /// under the sender leaves the recipient deaf while every send reports
    /// success.
    ///
    /// The transcript is created LAST so its presence is a sound completion
    /// sentinel — a conversation half-built by an interrupted send is finished
    /// by the next one rather than being mistaken for done.
    pub fn ensure_conversation(&self, peer: &str) -> Result<(), String> {
        Ok(self.build_conversation(self.backend.resolve()?.as_ref(), peer)?)
    }

    /// [`Self::ensure_conversation`], keeping what kind of failure stopped it.
    fn build_conversation(&self, backend: &dyn FsBackend, peer: &str) -> Result<(), Unsent> {
        let layout =
            a2a::ConversationLayout::new(&self.self_id, peer).map_err(|message| Unsent {
                message: message.into(),
                refused: true,
            })?;
        layout.provision(
            |owner, alias, root| {
                let dir = self.convention.chat_list_dir(owner);
                backend
                    .create_dir_all(&dir)
                    .map_err(|e| Unsent::io(format_args!("create chat list {dir}"), &e))?;
                let alias = self.convention.rooted(alias);
                let target = self.convention.rooted(root);
                backend.link(&alias, &target).map_err(|e| {
                    Unsent::io(
                        format_args!("index conversation for {owner} at {alias}"),
                        &e,
                    )
                })
            },
            |transcript| {
                let path = self.convention.rooted(transcript);
                // Keep offline frames indefinitely on migrated streams. A
                // legacy log must retain its original storage policy.
                let capacity = match &self.backend {
                    MailboxBackend::Stream(_) => a2a::DURABLE_TRANSCRIPT_RETENTION as u64,
                    _ => crate::agent_mailbox::DEFAULT_STREAM_CAPACITY,
                };
                backend.create_append_log(&path, capacity).map_err(|e| {
                    Unsent::io(
                        format_args!("ensure conversation with {peer} at {path}"),
                        &e,
                    )
                })
            },
        )
    }

    /// Send a message to a recipient's inbox.
    ///
    /// The `from` we write is ADVISORY. Under auth-on the daemon's
    /// `MailboxStampingHook` overwrites it with the authenticated caller's
    /// identity, so it cannot be forged; under auth-off it is used as-is.
    /// Nothing above this layer should treat it as proof of origin.
    ///
    /// A `DT_STREAM` backend frames the append itself, so the envelope goes
    /// through the backend. JSONL has no framing of its own — a message is a
    /// line — and that branch goes through
    /// [`crate::agent_mailbox::append_envelope_via`], which is the one writer
    /// of this format.
    ///
    /// It used to be two: this method built the line itself (timestamp,
    /// recipient, serialize, newline, create the directory) while
    /// `coordinator_notification` called a separate appender, so the same format
    /// had two implementations that could drift apart. One of them also holds a
    /// write lock the other did not — `write_all` may in principle issue
    /// several `write` calls for one buffer, and the reader skips a line it
    /// cannot parse, so an interleave would be a silently dropped message. I
    /// could NOT reproduce that: for a regular file an `O_APPEND` write is
    /// effectively atomic, and six concurrent senders pushing 256 KiB lines
    /// interleaved nothing on Windows. Treat the lock as defensive rather than
    /// load-bearing; the reason for going through one writer is that the format
    /// has one definition.
    pub fn send(&self, mut envelope: MailboxEnvelope) -> Result<(), String> {
        if envelope.from.is_empty() {
            envelope.from.clone_from(&self.self_id);
        }
        self.check_peer_send(&envelope)?;
        // Stamp here, above the convention split, because a receiver needs it on
        // BOTH paths and only the JSONL branch used to provide it: the framed
        // branch below serialises the envelope as-is, so every message that ever
        // crossed a DT_STREAM arrived with `timestamp: 0`. Delivery is
        // at-least-once (see `spawn_inbox_poller`), and a re-delivered frame is
        // byte-identical to one the receiving model has already answered — the
        // send time helps the reader recognize a replay. Two distinct sends
        // can share a timestamp. Guarded on 0 so a caller that supplies its
        // own time (a relay preserving the original) keeps it, which is also why
        // `append_envelope_via`'s identical guard stays a no-op after this.
        let assigned_timestamp = envelope.timestamp == 0;
        if assigned_timestamp {
            envelope.timestamp = crate::agent_mailbox::now_secs();
        }
        // This logical send's identity (see `MailboxEnvelope::send_id`),
        // guarded like the timestamp so a retransmission keeps it.
        let existing_send_id = envelope.send_id.is_some();
        if !existing_send_id {
            envelope.send_id = Some(uuid::Uuid::new_v4().to_string());
        }
        let path = self.transcript_path(&envelope.to);

        // One resolution covers older queued messages, this append and
        // error handling. A separate retry pass obtains its own binding.
        let binding = match self.backend.for_send() {
            Ok(backend) => backend,
            Err(error) => return Err(self.persist_unsent(&envelope, &error, 0, !existing_send_id)),
        };
        let (backend, streams) = &binding;
        let writer = self.peer_writer(backend.as_ref(), streams.as_deref(), &envelope);
        // A keyed writer provisions and samples its tail after draining
        // predecessors. Legacy stores must first distinguish streams from files.
        let framed = match writer {
            Some(_) => true,
            None => self
                .prepare(backend, &envelope.to, &path)
                .map_err(|error| self.queue_unsent(backend.as_ref(), &envelope, error))?,
        };

        if framed {
            // Older sends to this peer still queued after an outage go first.
            self.retry_queued(Some(&binding), |entry| entry.envelope.to == envelope.to)?;
            if let Some(appender) = writer {
                return self.send_once(backend, appender, &path, envelope, !existing_send_id);
            }
            if self.outbox.defer_legacy(&envelope)? {
                return Err(Self::waiting_for_peer(&envelope));
            }
            // The concurrent receiver can pass our frame while append is
            // awaiting its reply. Capture a lower bound on this same backend
            // before submission, and only for a freshly allocated identity.
            let start = if existing_send_id {
                0
            } else {
                self.conversation_reader(&envelope.to)
                    .legacy
                    .position(backend.as_ref())
                    .ok()
                    .flatten()
                    .unwrap_or(0)
            };
            let search = LegacySearch {
                start,
                assigned_timestamp,
            };
            let bytes = envelope.to_bytes();
            return match backend.append(&path, &bytes) {
                Ok(()) => Ok(()),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput
                    ) =>
                {
                    Err(format!("mailbox send to {path}: {error}"))
                }
                Err(error) if append_wrote_nothing(&error) => Err(self.queue_unsent(
                    backend.as_ref(),
                    &envelope,
                    Unsent::io(format_args!("append to {path}"), &error),
                )),
                Err(error) => {
                    self.reconcile_append(backend.as_ref(), &path, &envelope, search, &error)
                }
            };
        }

        // Non-framed transcript: a message is one JSONL line at the
        // conversation's transcript path, written through the one envelope-line
        // writer so the format has a single definition — and through THIS
        // mailbox's backend, so it lands in the same filesystem the reader is
        // reading. Which shape a transcript has is not a property of the
        // backend: a kernel-backed conversation whose stream could not be
        // created is byte-addressed too, and writing that line to the host disk
        // put the reply somewhere its peer could never look.
        //
        // No second arm any more. There used to be one for `SharedStream`,
        // which returned "not an append stream — inbox not provisioned" — but
        // that variant was describing a conversation (both parties reading and
        // writing one log) as if it were a special case, and with conventions
        // collapsed there is exactly one shape to write.
        crate::agent_mailbox::append_envelope_via(backend.as_ref(), &path, envelope)
    }

    // Storage policy is known even while the credential is missing. Check
    // before queueing and again on recovery of historical entries.
    fn check_peer_send(&self, envelope: &MailboxEnvelope) -> Result<(), &'static str> {
        let sender = self.self_id.as_str();
        if matches!(&self.backend, MailboxBackend::Stream(_)) {
            if envelope.from != sender
                || !a2a::is_peer_message(
                    &envelope.from,
                    &envelope.to,
                    &envelope.kind,
                    &envelope.body,
                )
            {
                return Err("only ordinary peer messages are allowed on a migrated stream");
            }
        } else if !a2a::valid_agent_segment(sender) || !a2a::valid_agent_segment(&envelope.to) {
            return Err("invalid conversation participant");
        }
        Ok(())
    }

    fn peer_writer<'a>(
        &self,
        backend: &'a dyn FsBackend,
        streams: Option<&'a dyn StreamAppender>,
        envelope: &MailboxEnvelope,
    ) -> Option<&'a dyn StreamAppender> {
        if streams.is_some() {
            return streams;
        }
        if matches!(
            envelope.kind.as_str(),
            "" | crate::agent_mailbox::kinds::MESSAGE
        ) && envelope.from == self.self_id
            && !envelope.to.is_empty()
            && envelope.to != self.self_id
        {
            backend.stream_appender()
        } else {
            None
        }
    }

    fn prepare_stream(
        &self,
        backend: &Arc<dyn FsBackend>,
        appender: &dyn StreamAppender,
        path: &str,
        to: &str,
        fresh: bool,
    ) -> Result<Option<u64>, Unsent> {
        self.ensure_provisioned(backend, to)?;
        if fresh {
            return appender
                .observed_tail(path)
                .map(Some)
                .map_err(|error| Unsent::io(format_args!("observe {path}"), &error));
        }
        if !Self::classify(backend.as_ref(), path)? {
            return Err(Unsent {
                message: format!("expected a durable stream at {path}"),
                refused: true,
            });
        }
        Ok(None)
    }

    fn send_once(
        &self,
        backend: &Arc<dyn FsBackend>,
        appender: &dyn StreamAppender,
        path: &str,
        mut envelope: MailboxEnvelope,
        fresh: bool,
    ) -> Result<(), String> {
        let tail = match self.prepare_stream(backend, appender, path, &envelope.to, fresh) {
            Err(error) if error.refused => return Err(error.message),
            Err(error) => return Err(self.queue_stream(&envelope, &error.message, fresh)),
            Ok(tail) => tail,
        };
        // A crash between transmission and reply must leave the exact bytes
        // and the issued ticket recoverable, even on the very first attempt.
        let _pass = self
            .outbox_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(request) = self.outbox.begin_stream(&mut envelope, path, tail)? else {
            return Err(Self::waiting_for_peer(&envelope));
        };
        let id = envelope.send_id.as_deref().unwrap_or_default();
        let result = match request.submit(appender, &envelope) {
            Ok(_) => Ok(()),
            Err(ConditionalContentError::Unknown(reason)) => {
                return Err(format!(
                    "delivery unknown: {reason}, queued as send {id} for automatic retry with the same id. Do not resend it yourself."
                ));
            }
            Err(ConditionalContentError::Failed(StreamReceiptExpired)) => Err(format!(
                "delivery unknown for send {id}: receipt expired. Do not resend it yourself."
            )),
            Err(error) => Err(format!("keyed append to {path} failed: {error}")),
        };
        if let Err(error) = self.outbox.finish(id, &request) {
            tracing::warn!(%error, %id, "could not retire the exact stream request");
        }
        result
    }

    /// Provision the conversation with `to` and say whether its transcript at
    /// `path` is framed: everything a send does before its append.
    fn prepare(&self, backend: &Arc<dyn FsBackend>, to: &str, path: &str) -> Result<bool, Unsent> {
        self.ensure_provisioned(backend, to)?;
        Self::classify(backend.as_ref(), path)
    }

    /// What `send` reports for a send that stopped before its append, or whose
    /// append the backend says wrote nothing.
    ///
    /// The message was never written, so retrying it cannot deliver it twice,
    /// and it is queued like a send whose delivery could not be confirmed. Only
    /// where the backend frames its logs: there a failure is a replica or a
    /// link catching up, while a plain file's failure is the disk's answer and
    /// is reported as it is. A refusal is never queued.
    fn queue_unsent(
        &self,
        backend: &dyn FsBackend,
        envelope: &MailboxEnvelope,
        unsent: Unsent,
    ) -> String {
        if unsent.refused || !backend.frames_append_logs() {
            return unsent.message;
        }
        self.persist_unsent(envelope, &unsent.message, 1, false)
    }

    fn persist_unsent(
        &self,
        envelope: &MailboxEnvelope,
        message: &str,
        attempts: u32,
        fresh: bool,
    ) -> String {
        if matches!(&self.backend, MailboxBackend::Stream(_)) {
            return self.queue_stream(envelope, message, fresh);
        }
        Self::queued_message(
            envelope,
            message,
            self.outbox.enqueue(envelope, None, attempts),
        )
    }

    fn queue_stream(&self, envelope: &MailboxEnvelope, message: &str, fresh: bool) -> String {
        let request = StreamRequest::new(&self.transcript_path(&envelope.to), envelope)
            .and_then(|r| if fresh { r.reserve(envelope) } else { Ok(r) });
        let queued = request.and_then(|r| self.outbox.enqueue(envelope, Some(r), 0));
        Self::queued_message(envelope, message, queued)
    }

    fn waiting_for_peer(envelope: &MailboxEnvelope) -> String {
        let id = envelope.send_id.as_deref().unwrap_or_default();
        format!(
            "delivery pending: queued as send {id} for automatic retry in order to {}. Do not resend it yourself.",
            envelope.to
        )
    }

    fn queued_message(
        envelope: &MailboxEnvelope,
        message: &str,
        result: Result<(), String>,
    ) -> String {
        let send_id = envelope.send_id.as_deref().unwrap_or_default();
        match result {
            Ok(()) => format!(
                "not sent yet: {message}; it is queued as send {send_id} and will be retried \
                 automatically with the same id — do not resend it yourself"
            ),
            Err(queue_error) => {
                format!("{message} (it could not be queued for retry: {queue_error})")
            }
        }
    }

    /// Settle an append that returned an error but may have committed.
    ///
    /// A replicated append that times out can still commit after the error,
    /// and a sender told "failed" resends, so its peer gets the message twice.
    /// [`Self::find_send`] looks for this send's identity. Not finding it
    /// proves nothing (the commit may still land), so every way the check can
    /// end without finding it says the outcome is unconfirmed, never that
    /// nothing was sent. Such a send is queued for [`Self::retry_outbox`] with
    /// its identity intact, and a receiver drops it if the original did land,
    /// so the agent must not resend it by hand.
    fn reconcile_append(
        &self,
        backend: &dyn FsBackend,
        path: &str,
        sent: &MailboxEnvelope,
        search: LegacySearch,
        error: &std::io::Error,
    ) -> Result<(), String> {
        let uncertain = match Self::find_send(backend, path, sent, search, RECONCILE_DEADLINE) {
            SendSearch::Found => {
                tracing::warn!(%path, %error, "mailbox append reported an error after committing; delivered");
                return Ok(());
            }
            SendSearch::Conflict => {
                return Err(format!(
                    "delivery unknown: the same send ID has different content at {path}"
                ));
            }
            SendSearch::Missing(why) => format!(
                "delivery unconfirmed: append to {path} failed ({error}); {why}, but a timed-out \
                 append can still commit"
            ),
            SendSearch::Unreadable(read_error) => format!(
                "delivery unknown: append to {path} failed ({error}) and the conversation could \
                 not be read to check ({read_error})"
            ),
        };
        let send_id = sent.send_id.as_deref().unwrap_or_default();
        Err(match self.outbox.queue(sent) {
            Ok(()) => format!(
                "{uncertain}, so it is queued as send {send_id}; it will be retried automatically \
                 with the same id once the link is back, and the peer drops a duplicate — do not \
                 resend it yourself"
            ),
            Err(queue_error) => format!(
                "{uncertain}, so check the conversation before resending (it could not be queued \
                 for retry: {queue_error})"
            ),
        })
    }

    /// Look for `sent` from a lower bound captured before its first possible
    /// append, under one deadline and one byte budget.
    ///
    /// Only the send's identity proves that it landed: two sends of the same
    /// words in the same second are byte-identical, so matching bytes would
    /// report a send that wrote nothing as delivered. Once caught up, the
    /// search waits up to `settle` for a late commit; zero only drains what is
    /// already there.
    fn find_send(
        backend: &dyn FsBackend,
        path: &str,
        sent: &MailboxEnvelope,
        search: LegacySearch,
        settle: std::time::Duration,
    ) -> SendSearch {
        const NOT_THERE: &str = "the message was not in the conversation when checked";
        // `send` set it; an unset one matches nothing and ends unconfirmed.
        let send_id = sent.send_id.as_deref().unwrap_or_default();
        let started = std::time::Instant::now();
        let deadline = started + RECONCILE_DEADLINE;
        let settle_by = started + settle.min(RECONCILE_DEADLINE);
        let mut cursor = search.start;
        let mut scanned = 0usize;
        let mut wait_ms = 0;
        loop {
            let (data, next, eof) = match backend.tail_read(path, cursor, wait_ms) {
                Ok(read) => read,
                Err(read_error) => return SendSearch::Unreadable(read_error.to_string()),
            };
            scanned += data.len();
            for mut observed in envelopes_in(&data) {
                if observed.send_id.as_deref() != Some(send_id) || observed.from != sent.from {
                    continue;
                }
                // A relay can leave the original timestamp unspecified. The
                // outbox preserves the stamp along with all other fields.
                if search.assigned_timestamp {
                    observed.timestamp = sent.timestamp;
                }
                return if &observed == sent {
                    SendSearch::Found
                } else {
                    SendSearch::Conflict
                };
            }
            let advanced = next > cursor;
            if advanced {
                cursor = next;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return SendSearch::Missing(NOT_THERE);
            }
            if scanned >= RECONCILE_MAX_BYTES {
                return SendSearch::Missing(
                    "the check stopped at its size limit before finding the message",
                );
            }
            // Drain what is there without waiting; once caught up, wait for a
            // late commit until `settle_by`.
            wait_ms = if eof || !advanced {
                let left = settle_by.saturating_duration_since(now);
                if left.is_zero() {
                    return SendSearch::Missing(NOT_THERE);
                }
                u64::try_from(left.as_millis())
                    .unwrap_or(u64::MAX)
                    .min(RECONCILE_WAIT_MS)
            } else {
                0
            };
        }
    }

    /// Retry now the sends queued after an unconfirmed delivery, those
    /// addressed to `only_to` or all of them.
    ///
    /// # Errors
    /// The outbox cannot be listed, the backend cannot be resolved, or a
    /// queued send's record cannot be updated.
    pub fn retry_outbox(&self, only_to: Option<&str>) -> Result<(), String> {
        self.retry_queued(None, |e| only_to.is_none_or(|to| e.envelope.to == to))
    }

    /// Retry the queued sends whose back-off has run out
    /// ([`crate::send_outbox::QueuedSend::due`]).
    fn retry_due(&self) -> Result<(), String> {
        let now = crate::agent_mailbox::now_secs();
        self.retry_queued(None, |entry| entry.due(now, self.outbox_retry_interval))
    }

    /// Retry the queued sends `pick` takes, oldest first. A send it leaves
    /// holds back its peer's later sends, which would otherwise overtake it.
    ///
    /// Each is looked for first, since a late commit may have landed it, and
    /// otherwise appended again with its original identity, which a receiver
    /// that already has it drops. A send settles as delivered once it is
    /// found or appended, and as abandoned once it is past its limits
    /// ([`crate::send_outbox::QueuedSend::past_limits`]). A send to a peer that
    /// fails again ends that peer's turn in this pass: its later sends would
    /// overtake it, and while the link is down each would only wait out its
    /// own timeout.
    fn retry_queued(
        &self,
        pinned: Option<&SendBinding>,
        pick: impl Fn(&QueuedSend) -> bool,
    ) -> Result<(), String> {
        let _pass = self
            .outbox_pass
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut deferred: Vec<String> = Vec::new();
        let queued: Vec<QueuedSend> = self
            .outbox
            .list()?
            .into_iter()
            .filter(|entry| {
                if deferred.contains(&entry.envelope.to) {
                    return false;
                }
                let picked = pick(entry);
                if !picked {
                    deferred.push(entry.envelope.to.clone());
                }
                picked
            })
            .collect();
        if queued.is_empty() {
            return Ok(());
        }
        let binding = match pinned {
            Some(binding) => binding.clone(),
            None => self.backend.for_send()?,
        };
        // A later entry's backoff cannot stall an earlier eligible head.
        let mut stalled: Vec<String> = Vec::new();
        for mut entry in queued {
            if stalled.contains(&entry.envelope.to) {
                continue;
            }
            if let RetryProgress::Held = self.retry_head(&binding, &mut entry)? {
                stalled.push(entry.envelope.to);
            }
        }
        Ok(())
    }

    fn expire_or_hold(&self, entry: &QueuedSend, now: u64) -> Result<RetryProgress, String> {
        if !entry.past_limits(now) {
            return Ok(RetryProgress::Held);
        }
        self.outbox.expire(entry)?;
        Ok(RetryProgress::Settled)
    }

    /// Check the original writer and bind any unresolved send before submission.
    fn retry_head(
        &self,
        (backend, streams): &SendBinding,
        entry: &mut QueuedSend,
    ) -> Result<RetryProgress, String> {
        let now = crate::agent_mailbox::now_secs();
        let path = self.transcript_path(&entry.envelope.to);
        if self.check_peer_send(&entry.envelope).is_err() {
            // Never downgrade a queued legacy control or a different writer.
            return self.expire_or_hold(entry, now);
        }
        let writer = self.peer_writer(backend.as_ref(), streams.as_deref(), &entry.envelope);
        let first_submission = entry.attempts == 0;
        if first_submission {
            if entry.past_limits(now) {
                self.outbox.expire(entry)?;
                return Ok(RetryProgress::Settled);
            }
            let request = match &entry.stream_once {
                Some(bound) if writer.is_some() && bound.path == path => Some(bound.clone()),
                Some(_) => return Ok(RetryProgress::Held),
                None => writer
                    .map(|_| StreamRequest::new(&path, &entry.envelope))
                    .transpose()?,
            };
            let prepared = match (writer, &request) {
                (Some(appender), Some(request)) => self.prepare_stream(
                    backend,
                    appender,
                    &path,
                    &entry.envelope.to,
                    request.needs_ticket(),
                ),
                _ => Ok(None),
            };
            let Ok(tail) = prepared else {
                return Ok(RetryProgress::Held);
            };
            self.outbox.bind(entry, request, tail)?;
        }

        // An old timeout cannot be promoted without proof that its identity
        // was imported. Never replay a keyed request as an ordinary append.
        let replay = match (&entry.stream_once, writer) {
            (Some(request), Some(writer)) if request.path == path => Some((request, writer)),
            (None, None) => None,
            _ => {
                tracing::warn!(%path, send_id = entry.send_id(), "queued send held across stream protocol or identity change");
                if !entry.past_limits(now) {
                    return Ok(RetryProgress::Held);
                }
                self.outbox.settle(entry, SendOutcome::Unknown)?;
                return Ok(RetryProgress::Settled);
            }
        };
        // Only a fresh keyed submission was already prepared before bind.
        let prepared = (first_submission && replay.is_some())
            || matches!(self.prepare(backend, &entry.envelope.to, &path), Ok(true));
        if !prepared {
            return self.expire_or_hold(entry, now);
        }
        self.retry_prepared(
            backend.as_ref(),
            &path,
            entry,
            replay,
            first_submission,
            now,
        )
    }

    fn retry_prepared(
        &self,
        backend: &dyn FsBackend,
        path: &str,
        entry: &QueuedSend,
        replay: Option<(&StreamRequest, &dyn StreamAppender)>,
        first_submission: bool,
        now: u64,
    ) -> Result<RetryProgress, String> {
        let envelope = &entry.envelope;
        let check_legacy =
            |settle| Self::find_send(backend, path, envelope, LegacySearch::default(), settle);
        if replay.is_none() {
            match check_legacy(std::time::Duration::ZERO) {
                SendSearch::Found => {
                    self.settle_delivered(entry, false, now)?;
                    return Ok(RetryProgress::Settled);
                }
                SendSearch::Conflict => {
                    self.outbox.settle(entry, SendOutcome::Unknown)?;
                    return Ok(RetryProgress::Settled);
                }
                SendSearch::Missing(_) | SendSearch::Unreadable(_) => {}
            }
        }
        if entry.past_limits(now) {
            self.outbox.expire(entry)?;
            return Ok(RetryProgress::Settled);
        }
        let delivered = if let Some((request, writer)) = replay {
            match request.submit(writer, envelope) {
                Ok(_) => true,
                Err(ConditionalContentError::Failed(StreamReceiptExpired)) => {
                    self.outbox
                        .settle_attempt(entry, SendOutcome::Unknown, !first_submission)?;
                    return Ok(RetryProgress::Settled);
                }
                Err(error) => {
                    tracing::info!(%path, %error, send_id = entry.send_id(), "keyed send still unconfirmed");
                    false
                }
            }
        } else {
            match backend.append(path, &envelope.to_bytes()) {
                Ok(()) => true,
                Err(error) if append_wrote_nothing(&error) => {
                    tracing::info!(%path, %error, send_id = entry.send_id(), "queued mailbox send was not appended");
                    return Ok(RetryProgress::Held);
                }
                Err(error) => {
                    tracing::info!(%path, %error, send_id = entry.send_id(), "queued mailbox send failed again");
                    match check_legacy(RECONCILE_DEADLINE) {
                        SendSearch::Found => true,
                        SendSearch::Conflict => {
                            self.outbox.settle(entry, SendOutcome::Unknown)?;
                            return Ok(RetryProgress::Settled);
                        }
                        SendSearch::Missing(_) | SendSearch::Unreadable(_) => false,
                    }
                }
            }
        };
        if delivered {
            self.settle_delivered(entry, !first_submission, now)?;
            return Ok(RetryProgress::Settled);
        }
        if !first_submission {
            self.outbox.bump(entry, now)?;
        }
        Ok(RetryProgress::Held)
    }

    fn settle_delivered(
        &self,
        entry: &QueuedSend,
        retried: bool,
        now_secs: u64,
    ) -> Result<(), String> {
        if let Some(attempts) =
            self.outbox
                .settle_attempt(entry, SendOutcome::Delivered, retried)?
        {
            tracing::info!(
                to = %entry.envelope.to,
                send_id = entry.send_id(),
                attempts,
                waited_secs = now_secs.saturating_sub(entry.first_attempt_secs),
                "queued mailbox send delivered"
            );
        }
        Ok(())
    }

    /// Queued sends that have settled since this was last asked, each
    /// returned once.
    #[must_use]
    pub fn take_settled_outcomes(&self) -> Vec<crate::send_outbox::SettledSend> {
        self.outbox.take_settled()
    }

    /// Whether this mailbox's sends get out now.
    #[must_use]
    pub fn send_health(&self) -> SendHealth {
        let queued = match self.outbox.list() {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(%error, "queued sends unreadable");
                return SendHealth {
                    level: "fail",
                    queued: None,
                    oldest_secs: None,
                };
            }
        };
        let oldest_secs = queued
            .iter()
            .map(|entry| entry.first_attempt_secs)
            .min()
            .map(|oldest| crate::agent_mailbox::now_secs().saturating_sub(oldest));
        let level = if oldest_secs.is_some_and(|secs| secs >= degraded_grace().as_secs()) {
            "warn"
        } else {
            "ok"
        };
        SendHealth {
            level,
            queued: Some(queued.len()),
            oldest_secs,
        }
    }

    /// Read new messages from own inbox starting at `cursor`.
    ///
    /// Returns `(messages, next_cursor)`. The caller persists `next_cursor`
    /// across calls. `block_ms == 0` is a pure non-blocking drain — a
    /// seek-to-tail or a one-shot collect. `block_ms > 0` waits for a peer
    /// delivery, then drains what is buffered. Own writes and session-control
    /// frames advance the scan within that same deadline; they do not wake a
    /// peer consumer merely to renew its lease and persist another empty batch.
    ///
    /// ## Why a blocking read rather than a watch
    ///
    /// On a `DT_STREAM` backend the server parks up to `block_ms` on the
    /// stream's per-path condvar and wakes sub-millisecond on the next write —
    /// node-local or a peer's replicated append — so an idle receiver costs one
    /// parked RPC instead of a `sleep` loop.
    ///
    /// Both a blocking read and `sys_watch` do wake for the WAL mailbox: the
    /// apply observer signals the file-watch AND the stream condvar. The
    /// blocking read wins because it is ONE round trip that returns the frame
    /// AT the cursor, where `sys_watch` reports only "something changed" and
    /// still needs a follow-up read — two round trips and no cursor precision.
    /// A blocking read is the cursor-aware tail primitive this mailbox is built
    /// on; `sys_watch` is the generic inotify-style path-change notifier.
    ///
    /// `StdFsBackend` has no such primitive and falls back to a bounded size
    /// poll, which is the one place this waits by polling.
    ///
    /// Skips our OWN writes (`from == self_id`) so a shared read/write stream
    /// never echoes back to us, and skips senderless or empty-body frames.
    pub fn poll_conversation(
        &self,
        peer: &str,
        cursor: u64,
        block_ms: u64,
    ) -> Result<(Vec<MailboxEnvelope>, u64), String> {
        let (records, next) = self.poll_conversation_records(peer, cursor, block_ms)?;
        Ok((
            records.into_iter().map(|record| record.envelope).collect(),
            next,
        ))
    }

    /// Poll with durable record identity, before committing the reader cursor.
    pub fn poll_conversation_records(
        &self,
        peer: &str,
        mut cursor: u64,
        block_ms: u64,
    ) -> Result<(Vec<MailboxRecord>, u64), String> {
        let started = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(block_ms);
        loop {
            let remaining = budget.saturating_sub(started.elapsed());
            let wait_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            let (frames, next) = self.delivery_frames(peer, cursor, wait_ms)?;
            if !frames.is_empty() || next == cursor || started.elapsed() >= budget {
                return Ok((
                    frames.into_iter().flat_map(|frame| frame.records).collect(),
                    next,
                ));
            }
            cursor = next;
        }
    }

    /// Whether `env` is for this reader rather than an echo of its own write.
    ///
    /// Our own writes are skipped so a conversation never echoes back to us.
    /// The one exception is a scheduled message addressed to us: a job an agent
    /// schedules for itself is written under its own name into its
    /// conversation with itself, and must still arrive.
    fn is_delivery(&self, env: &MailboxEnvelope) -> bool {
        env.from != self.self_id
            || (env.kind == crate::agent_mailbox::kinds::SCHEDULED && env.to == self.self_id)
    }

    /// Drain backend-owned chunks without a separate type lookup. A chunk is
    /// either a complete envelope frame or a batch of JSONL envelope records.
    fn poll_tail(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> Result<(Vec<MailboxEnvelope>, u64), String> {
        let (records, next) = self.poll_tail_records(path, cursor, block_ms)?;
        Ok((
            records.into_iter().map(|record| record.envelope).collect(),
            next,
        ))
    }

    fn poll_tail_records(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> Result<(Vec<MailboxRecord>, u64), String> {
        let (frames, next) = self.poll_tail_frames(path, cursor, block_ms)?;
        Ok((
            frames.into_iter().flat_map(|frame| frame.records).collect(),
            next,
        ))
    }

    /// Read the frames after `cursor`, each with the delivery records it holds.
    ///
    /// A stream read returns one committed frame and its end cursor; a byte log
    /// returns everything after `cursor`, and each of its JSONL lines is a
    /// frame. Frames holding no delivery (our own writes, senderless or empty
    /// frames) are left out, and the returned cursor is past them all, so a
    /// commit to a later frame's end passes over them.
    fn poll_tail_frames(
        &self,
        path: &str,
        mut cursor: u64,
        block_ms: u64,
    ) -> Result<(Vec<MailboxFrame>, u64), String> {
        let mut out = Vec::new();
        let backend = self.backend.resolve()?;
        let mut first = true;
        loop {
            let blocking = first && block_ms > 0;
            first = false;
            let (data, next, eof) = backend
                .tail_read(path, cursor, if blocking { block_ms } else { 0 })
                .map_err(|e| format!("mailbox poll {path}@{cursor}: {e}"))?;
            if eof {
                break;
            }
            if next <= cursor {
                return Err(format!(
                    "mailbox poll {path}@{cursor}: record position did not advance"
                ));
            }
            let framed = backend
                .is_append_stream(path)
                .map_err(|e| format!("mailbox record framing {path}: {e}"))?;
            if !framed && next.checked_sub(cursor) != Some(data.len() as u64) {
                return Err(format!(
                    "mailbox poll {path}@{cursor}: ambiguous byte record positions"
                ));
            }
            let delivery = |env: &MailboxEnvelope| {
                !env.from.is_empty() && !env.body.is_empty() && self.is_delivery(env)
            };
            if framed {
                // One committed append: a single envelope, or JSONL lines that
                // share the frame's end as their position.
                let mut records = Vec::new();
                if let Some(env) = MailboxEnvelope::from_bytes(&data) {
                    if delivery(&env) {
                        records.push(MailboxRecord::new(env, path, true, next, 0));
                    }
                } else {
                    let mut within = 0;
                    for line in data.split_inclusive(|byte| *byte == b'\n') {
                        if let Some(env) = MailboxEnvelope::from_bytes(line) {
                            if delivery(&env) {
                                records.push(MailboxRecord::new(env, path, true, next, within));
                            }
                        }
                        within += line.len() as u64;
                    }
                }
                if !records.is_empty() {
                    out.push(MailboxFrame {
                        start: cursor,
                        end: next,
                        records,
                    });
                }
            } else {
                // File reads may regroup JSONL records on replay; each line
                // keeps its absolute byte position across groupings.
                let mut start = cursor;
                for line in data.split_inclusive(|byte| *byte == b'\n') {
                    let end = start + line.len() as u64;
                    if let Some(env) = MailboxEnvelope::from_bytes(line).filter(delivery) {
                        out.push(MailboxFrame {
                            start,
                            end,
                            records: vec![MailboxRecord::new(env, path, false, start, 0)],
                        });
                    }
                    start = end;
                }
            }
            cursor = next;
        }
        Ok((out, cursor))
    }

    /// Read from the start without advancing consumption. A stream returns
    /// deliveries to this participant and filters ordinary self-writes.
    /// A legacy byte log returns all parseable envelopes in the file.
    pub fn read_conversation(&self, peer: &str) -> Result<Vec<MailboxEnvelope>, String> {
        let path = self.transcript_path(peer);
        let is_stream = self.backend_frames(&path)?;
        if is_stream {
            let (envs, _cursor) = self.poll_tail(&path, 0, 0)?;
            Ok(envs)
        } else {
            // Through the backend, for the same reason the write is: the
            // transcript of a kernel-backed conversation is not on host disk.
            match self.backend.resolve()?.read(&path) {
                Ok(bytes) => Ok(crate::agent_mailbox::parse_envelope_lines(&bytes)),
                // Nothing written yet is an empty conversation, not a failure.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                Err(e) => Err(format!("read conversation {path}: {e}")),
            }
        }
    }

    /// Check one exact address without enumerating other peers. This is the
    /// same durable registration test used for broadcast and discovery.
    ///
    /// # Errors
    /// Returns an error on an invalid name or an unavailable registration.
    pub fn has_recipient(&self, name: &str) -> Result<bool, String> {
        validate_recipient(name)?;
        self.recipient_exists(self.backend.resolve()?.as_ref(), name)
    }

    fn recipient_exists(&self, backend: &dyn FsBackend, name: &str) -> Result<bool, String> {
        let chat_list = self.convention.chat_list_dir(name);
        backend.exists(&chat_list).map_err(|e| {
            format!("list recipients at {}: cannot tell whether {name} announced presence ({chat_list}): {e}", self.convention.agents_dir())
        })
    }

    /// Every agent with a presence in this namespace — who a broadcast reaches.
    ///
    /// # Errors
    ///
    /// A namespace whose directory has not been created yet has no recipients.
    /// An `Err` when an existing namespace cannot be enumerated, or when an entry's
    /// presence cannot be determined — never an empty list, and never a silently
    /// shortened one. The difference matters to every caller: a broadcast over "no
    /// recipients" reports success having delivered nothing, and an agent told it
    /// has no peers tells its operator so. Saying it at the source means no caller
    /// has to remember to ask first.
    pub fn list_recipients(&self) -> Result<Vec<String>, String> {
        let dir = self.convention.agents_dir();
        let backend = self.backend.resolve()?;
        let entries = match backend.readdir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("list recipients at {dir}: {error}")),
        };
        // A recipient is an agent that ANNOUNCED presence, and presence is a
        // `conversations` subdir under `agents_dir/<name>/` (the
        // `ensure_presence` contract). Filter to that shape so infrastructure
        // siblings a mount can expose under `/agents` (e.g. `raft`, `sm` on a
        // co-host topology) are not mistaken for peers. Checking the contract
        // rather than a denylist means a future infra entry needs no upkeep.
        // An entry whose presence cannot be DETERMINED is an error, not a
        // non-agent. Swallowing that check (`unwrap_or(false)`) would drop a real
        // agent whenever the probe itself failed — the same "I could not look"
        // reported as "nobody is there" that this call returns `Err` to prevent,
        // one level down and harder to see, because the list still looks plausible.
        // `is_dir` first, so a stray file costs no round trip.
        let mut names: Vec<String> = Vec::with_capacity(entries.len());
        for entry in entries {
            if !entry.is_dir {
                continue;
            }
            if self.recipient_exists(backend.as_ref(), &entry.name)? {
                validate_recipient(&entry.name)?;
                names.push(entry.name);
            }
        }
        names.sort();
        Ok(names)
    }

    /// The peers this agent has a conversation with — its chat list.
    ///
    /// Deliberately NOT the same question as [`Self::list_recipients`], and the
    /// two are not interchangeable. This one answers "who am I talking to",
    /// which is what the receiver tails; that one answers "who is there", which
    /// is what a broadcast addresses. Broadcasting to this list would silently
    /// skip every agent not yet spoken to, and tailing that one would park a
    /// reader on every agent in the cluster.
    ///
    /// # Errors
    ///
    /// An `Err` when the chat list exists but cannot be read. A chat list that
    /// does not exist yet is not an error — see below.
    pub fn list_conversations(&self) -> Result<Vec<String>, String> {
        let dir = self.convention.chat_list_dir(&self.self_id);
        match self.backend.resolve()?.readdir(&dir) {
            Ok(entries) => {
                let mut peers: Vec<String> = entries.into_iter().map(|e| e.name).collect();
                peers.sort();
                Ok(peers)
            }
            // Nothing has been sent or received yet, so the index does not
            // exist. That is "no conversations", not a failure — distinct from
            // a backend that cannot enumerate at all, which surfaces as Err.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(format!("list conversations at {dir}: {e}")),
        }
    }

    /// Build a [`MailboxSender`] closure from this mailbox — the
    /// type-erased send capability handed to tool executors.
    #[must_use]
    pub fn sender(self: &Arc<Self>) -> crate::spawn_task::MailboxSender {
        let mb = Arc::clone(self);
        Arc::new(move |to: &str, body: &str| {
            let env = MailboxEnvelope {
                send_id: None,
                delivery: crate::turn_input::InputDelivery::Steer,
                from: mb.self_id.clone(),
                to: to.to_string(),
                body: body.to_string(),
                summary: None,
                timestamp: 0,
                color: None,
                kind: String::new(),
                request_id: None,
            };
            mb.send(env)
        })
    }
}

pub use a2a::legacy::ReaderRegister;

/// How long a claimed seat stays claimed without being renewed.
///
/// This is a deadlock escape, not a safety boundary: it bounds how long an
/// agent goes without a receiver after an instance dies without releasing. It
/// is enforced by the backend lock manager. This client never steals a seat
/// based on a timestamp stored in the cursor file.
const SEAT_LEASE_MS: u64 = a2a::RemoteReceiver::LEASE_SECONDS as u64 * 1000;

/// Renew halfway through the service lease. A late or failed renewal
/// invalidates the local seat even if the server still excludes contenders.
///
/// This is the receiver's one standing replicated write: one per agent per
/// renewal, however many conversations it tails.
const SEAT_RENEW_MS: u64 = SEAT_LEASE_MS / 2;

/// How far ahead of the lease TTL a holder stops acting on a lease it last
/// proved a while ago.
///
/// The backend expires the lock `SEAT_LEASE_MS` after it *received* the last
/// renewal, so every age here is measured from when a renewal was *requested*.
/// The margin bounds how old a successful renewal may be and still count, and
/// how long belief in the last one lasts while the next is still out. It is a
/// scheduling heuristic, not a guarantee: a process that is suspended can still
/// deliver or commit after the backend handed the seat to a standby. Only a
/// fenced register write closes the commit side, and delivery cannot be fenced
/// at all.
const LEASE_SAFETY_MARGIN_MS: u64 = 10_000;
const _: () = assert!(SEAT_RENEW_MS + LEASE_SAFETY_MARGIN_MS < SEAT_LEASE_MS);

/// Bound reconciliation after a lost hint, a route change or a failed wait.
/// Legacy backends without directory watches poll at the same interval.
const CONVERSATION_DISCOVERY_MS: u64 = 1_000;

/// How long past one read a receiver that lost its seat waits for its tails
/// to end before it treats the rest as held by their consumer.
const TAIL_STOP_GRACE_MS: u64 = 300;
const TAIL_STOP_STEP_MS: u64 = 20;

pub const LOCAL_POLL_BLOCK_MS: u64 = 1000;

/// Refused inputs stay unread and retry with backoff, capped at the renewal
/// interval so a fast consumer failure cannot spin or defer lease renewal.
const DELIVERY_RETRY_INITIAL_MS: u64 = 1_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Sleep up to `ms`, waking early if the receiver is being shut down.
///
/// A plain sleep would hold shutdown hostage for a full discovery interval.
/// The abort wakes the thread, so an idle wait costs no periodic wake-ups.
fn sleep_unless_aborted(abort: &crate::HookAbortSignal, ms: u64) {
    let _ = abort.wait_timeout(std::time::Duration::from_millis(ms));
}

/// A durable cursor, claimed under the agent's receiver seat.
pub struct ConversationReader {
    backend: MailboxBackend,
    legacy: a2a::legacy::Reader,
    agent: String,
}

impl ConversationReader {
    /// The durable position, or `None` before the first read.
    fn load(&self) -> Result<Option<u64>, String> {
        if matches!(&self.backend, MailboxBackend::Stream(_)) {
            return Err("stream progress is private to the receiving instance".into());
        }
        self.legacy.position(self.backend.resolve()?.as_ref())
    }

    /// Claim this conversation's register through [`crate::cursor_fence`] under
    /// the agent's receiver `seat`, which is what makes the claimer the agent's
    /// only reader. `None` when another claimer won the register this round.
    fn acquire(self, seat: Arc<HeldLease>) -> Result<Option<OwnedReader>, String> {
        let backend = self.backend.resolve()?;
        // Claiming a cursor can itself write a fence.
        if !seat.is_valid() {
            return Ok(None);
        }
        let Some(cursor) = self.legacy.claim(backend)? else {
            return Ok(None);
        };
        record_cursor_guarantee(&self.agent, cursor.guarantee());
        Ok(Some(OwnedReader {
            lease: seat,
            cursor,
        }))
    }
}

/// Whether a lease last proven `elapsed_ms` ago may still be acted on: it has to
/// leave [`LEASE_SAFETY_MARGIN_MS`] before the TTL the lock was taken with.
fn within_grace(elapsed_ms: u64) -> bool {
    elapsed_ms.saturating_add(LEASE_SAFETY_MARGIN_MS) < SEAT_LEASE_MS
}

/// Milliseconds elapsed since `at`.
fn elapsed_ms(at: std::time::Instant) -> u64 {
    u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// How old a renewal requested at `requested` is, as far as the lease goes: a
/// lock that cannot expire under its holder never ages.
fn request_age_ms(expiring: bool, requested: std::time::Instant) -> u64 {
    if expiring {
        elapsed_ms(requested)
    } else {
        0
    }
}

/// Record a renewal that succeeded, as of when it was requested. Never moves the
/// record back: the worker and a commit can renew concurrently and return out of
/// order.
fn mark_renewed(
    last_renewed: &std::sync::Mutex<std::time::Instant>,
    requested: std::time::Instant,
) {
    let mut at = last_renewed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if requested > *at {
        *at = requested;
    }
}

/// Where a lease was found not to be fresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseSite {
    /// The background renewal worker.
    Worker,
    /// The renewal ahead of a write that relies on still holding the lock.
    Confirm,
}

/// Why a lease stopped being trusted: the first renewal that did not prove it
/// fresh, or belief lapsing while none answered.
///
/// Recorded so that a delivery that did not advance can say which, and so that
/// a transient renewal error, if one ever happens in production, is counted
/// rather than inferred.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseLoss {
    /// The renewal returned an error `elapsed_ms` after it was requested.
    RenewFailed {
        site: LeaseSite,
        kind: std::io::ErrorKind,
        elapsed_ms: u64,
    },
    /// The backend answered that the lock is no longer held.
    NotHeld { site: LeaseSite, elapsed_ms: u64 },
    /// The backend answered that the lock is held, but too long after the
    /// request for that to count.
    LateSuccess { site: LeaseSite, elapsed_ms: u64 },
    /// No renewal answered in time: the last successful one was requested
    /// `since_ms` ago.
    Lapsed { since_ms: u64 },
}

impl std::fmt::Display for LeaseLoss {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RenewFailed {
                site,
                kind,
                elapsed_ms,
            } => write!(
                f,
                "{site:?} renewal failed ({kind:?}) {elapsed_ms}ms after it was requested"
            ),
            Self::NotHeld { site, elapsed_ms } => write!(
                f,
                "{site:?} renewal found the lock no longer held {elapsed_ms}ms after it was requested"
            ),
            Self::LateSuccess { site, elapsed_ms } => write!(
                f,
                "{site:?} renewal succeeded {elapsed_ms}ms after it was requested, too late to count"
            ),
            Self::Lapsed { since_ms } => write!(
                f,
                "no renewal answered in time; the last successful one was requested {since_ms}ms ago"
            ),
        }
    }
}

/// What one renewal requested at `requested` says about the lease: `None` if
/// it proved the lease fresh.
fn renewal_loss(
    site: LeaseSite,
    result: &std::io::Result<bool>,
    expiring: bool,
    requested: std::time::Instant,
) -> Option<LeaseLoss> {
    let elapsed_ms = elapsed_ms(requested);
    match result {
        Err(e) => Some(LeaseLoss::RenewFailed {
            site,
            kind: e.kind(),
            elapsed_ms,
        }),
        Ok(false) => Some(LeaseLoss::NotHeld { site, elapsed_ms }),
        Ok(true) if !within_grace(request_age_ms(expiring, requested)) => {
            Some(LeaseLoss::LateSuccess { site, elapsed_ms })
        }
        Ok(true) => None,
    }
}

/// An exclusive backend lock, renewed on its own thread for as long as this
/// value lives.
///
/// Renewal is independent of what the holder is doing, because a model turn can
/// block for longer than the lease. A renewal proves ownership only as of when
/// it was requested: a success that comes back too late counts as lost, the
/// next renewal is timed from the last successful request, and belief in the
/// lease lapses on its own once that request is older than the grace allows.
/// Once a renewal fails the lease stays invalid and the holder must stop acting
/// on it. Releasing, as dropping does, stops the renewal thread first and only
/// then releases the lock.
struct HeldLease {
    /// The backend lock, until the lease is released.
    lock: std::sync::Mutex<Option<Arc<dyn crate::fs_backend::FsLock>>>,
    stop: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    valid: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the backend can expire this lock under its holder (a TTL lease)
    /// rather than holding it until the holder exits. Only then does the age of
    /// a renewal matter.
    expiring: bool,
    /// When the last renewal that actually succeeded was *requested*, on the
    /// monotonic clock, shared by the worker and [`HeldLease::confirm`].
    last_renewed: Arc<std::sync::Mutex<std::time::Instant>>,
    /// The first reason this lease stopped being trusted, once it has.
    loss: Arc<std::sync::OnceLock<LeaseLoss>>,
    renewer: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl HeldLease {
    fn try_acquire(backend: &Arc<dyn FsBackend>, lock_path: &str) -> Result<Option<Self>, String> {
        if let Some((dir, _)) = lock_path.rsplit_once('/') {
            backend
                .create_dir_all(dir)
                .map_err(|e| format!("create directory {dir}: {e}"))?;
        }
        let requested = std::time::Instant::now();
        let Some(lock) = backend
            .try_lock(lock_path, SEAT_LEASE_MS)
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        // `fenced_locks` means the lock holds until its holder exits; anything
        // else is a lease the backend can expire under us.
        Self::maintain(lock, !backend.fenced_locks(), requested)
    }

    fn maintain(
        lock: Arc<dyn crate::fs_backend::FsLock>,
        expiring: bool,
        requested: std::time::Instant,
    ) -> Result<Option<Self>, String> {
        if !within_grace(request_age_ms(expiring, requested)) {
            // The grant came back too late to act on. Release it (dropping the
            // lock does) rather than start delivering on a lease that may
            // already be near expiry; the caller retries as for a held seat.
            return Ok(None);
        }
        let stop = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let valid = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let last_renewed = Arc::new(std::sync::Mutex::new(requested));
        let loss = Arc::new(std::sync::OnceLock::new());
        let worker_stop = Arc::clone(&stop);
        let worker_valid = Arc::clone(&valid);
        let worker_lock = Arc::clone(&lock);
        let worker_last_renewed = Arc::clone(&last_renewed);
        let worker_loss = Arc::clone(&loss);
        let renewer = std::thread::Builder::new()
            .name("mailbox-lease".into())
            .spawn(move || {
                let (mutex, wake) = &*worker_stop;
                // Every renewal is timed from when the last successful one was
                // requested, never from when its reply came back: a slow reply
                // must not push the next renewal past the TTL.
                let mut wait_ms = SEAT_RENEW_MS.saturating_sub(elapsed_ms(requested));
                loop {
                    let stopped = mutex
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let (stopped, _) = wake
                        .wait_timeout_while(
                            stopped,
                            std::time::Duration::from_millis(wait_ms),
                            |stopped| !*stopped,
                        )
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if *stopped {
                        break;
                    }
                    drop(stopped);
                    let requested = std::time::Instant::now();
                    let result = worker_lock.renew();
                    if let Some(lost) =
                        renewal_loss(LeaseSite::Worker, &result, expiring, requested)
                    {
                        let _ = worker_loss.set(lost);
                        worker_valid.store(false, std::sync::atomic::Ordering::Release);
                        break;
                    }
                    mark_renewed(&worker_last_renewed, requested);
                    wait_ms = SEAT_RENEW_MS.saturating_sub(elapsed_ms(requested));
                }
            })
            .map_err(|e| format!("start lease renewal: {e}"))?;
        Ok(Some(Self {
            lock: std::sync::Mutex::new(Some(lock)),
            stop,
            valid,
            expiring,
            last_renewed,
            loss,
            renewer: std::sync::Mutex::new(Some(renewer)),
        }))
    }

    /// Whether the holder may still act on this lease.
    ///
    /// The flag records a renewal that failed; the age check covers one that has
    /// not answered at all. While a renewal is in flight the worker cannot clear
    /// the flag, so belief must also lapse on its own once the last successful
    /// renewal was requested longer ago than the grace allows, and then it
    /// stays lapsed.
    fn is_valid(&self) -> bool {
        if !self.valid.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        let since_ms = request_age_ms(
            self.expiring,
            *self
                .last_renewed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if within_grace(since_ms) {
            return true;
        }
        // Lapsing is final, like a failed renewal: a success that lands later
        // must not restore belief the holder has already acted on losing.
        let _ = self.loss.set(LeaseLoss::Lapsed { since_ms });
        self.valid
            .store(false, std::sync::atomic::Ordering::Release);
        false
    }

    /// The first reason this lease stopped being trusted, if it has. Set
    /// exactly when [`HeldLease::is_valid`] turns false, and before it does.
    fn loss(&self) -> Option<LeaseLoss> {
        self.loss.get().copied()
    }

    /// Renew now, ahead of a write that relies on still holding the lock.
    /// `Ok(false)` means it was lost and marks the lease invalid for good; a
    /// success that took too long to come back counts as lost too. An `Err`
    /// refuses the write and ends the lease the same way, as a failed renewal
    /// in the worker does: every caller lets go of a lease whose write was
    /// refused, and a lease left valid after a failed renewal would carry a
    /// reason for a loss that had not happened.
    fn confirm(&self) -> std::io::Result<bool> {
        if !self.is_valid() {
            return Ok(false);
        }
        let lock = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(lock) = lock else {
            return Ok(false);
        };
        let requested = std::time::Instant::now();
        let result = lock.renew();
        let lost = renewal_loss(LeaseSite::Confirm, &result, self.expiring, requested);
        if let Some(lost) = lost {
            let _ = self.loss.set(lost);
            self.valid
                .store(false, std::sync::atomic::Ordering::Release);
        }
        result?;
        let held = lost.is_none();
        if held {
            mark_renewed(&self.last_renewed, requested);
        }
        Ok(held)
    }

    /// Stop renewing and give the lock back now. For a lease that is lost: a
    /// tail whose consumer still holds a record keeps its handle on the lease
    /// until the consumer answers, and the seat must not stay taken that long.
    fn release(&self) {
        let (mutex, wake) = &*self.stop;
        *mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        wake.notify_all();
        let renewer = self
            .renewer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(renewer) = renewer {
            let _ = renewer.join();
        }
        // The lock is released only after the renewal worker has stopped.
        let lock = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        drop(lock);
    }
}

impl Drop for HeldLease {
    fn drop(&mut self) {
        self.release();
    }
}

struct OwnedReader {
    /// The agent's receiver seat, shared by every conversation it reads.
    lease: Arc<HeldLease>,
    cursor: crate::cursor_fence::RegisterCursor,
}

impl OwnedReader {
    fn is_valid(&self) -> bool {
        self.lease.is_valid()
    }

    fn commit(&mut self, offset: u64, records: &[MailboxRecord]) -> Result<(), CommitRefusal> {
        let confirmed = self.lease.confirm();
        if !matches!(confirmed, Ok(true)) {
            // Read the loss now: it is what refused this commit. The lease
            // records it before it refuses, and only the first one is kept.
            let message = match confirmed {
                Err(e) => format!("renew reader: {e}"),
                Ok(_) => "reader ownership lost; delivery remains unacknowledged".into(),
            };
            return Err(CommitRefusal {
                loss: self.lease.loss(),
                message,
            });
        }
        // The lease held. A write that fails now is the register's failure,
        // even if the lease is lost while it is in flight.
        self.cursor
            .commit(offset, records.iter().filter_map(Delivery::send))
            .map_err(|message| CommitRefusal {
                loss: None,
                message,
            })
    }
}

/// Why a reader commit did not happen. `loss` is the lease's loss when the
/// renewal ahead of the write refused it, and `None` when the lease held and
/// the register write failed.
struct CommitRefusal {
    loss: Option<LeaseLoss>,
    message: String,
}

impl std::fmt::Display for CommitRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
/// A pending delivery. Only acknowledge after the consumer durably records its
/// successful turn; filtering or enqueueing alone does not consume the batch.
pub struct UnreadBatch {
    messages: Vec<MailboxEnvelope>,
    next: u64,
    reader: OwnedReader,
}

impl UnreadBatch {
    #[must_use]
    pub fn messages(&self) -> &[MailboxEnvelope] {
        &self.messages
    }
    pub fn acknowledge(mut self) -> Result<(), String> {
        self.reader
            .commit(self.next, &[])
            .map_err(|refusal| refusal.message)
    }
}

/// Pending deliveries sharing one acknowledgement boundary.
#[derive(Default)]
pub struct PendingMessages {
    batches: Vec<UnreadBatch>,
}

impl PendingMessages {
    pub fn messages(&self) -> impl Iterator<Item = &MailboxEnvelope> {
        self.batches.iter().flat_map(UnreadBatch::messages)
    }
    pub fn acknowledge(self) -> Result<(), String> {
        for batch in self.batches {
            batch.acknowledge()?;
        }
        Ok(())
    }
}

impl Mailbox {
    /// This mailbox's claimable read position in the conversation with `peer`.
    #[must_use]
    pub fn conversation_reader(&self, peer: &str) -> ConversationReader {
        ConversationReader {
            backend: self.backend.clone(),
            legacy: a2a::legacy::Reader::new(&self.convention.root, &self.self_id, peer),
            agent: self.self_id.clone(),
        }
    }

    /// Claim the same agent resource as the durable receiver.
    ///
    /// `None` while another instance of the same agent holds it. Without this
    /// seat, two instances of one agent each claim whichever conversations they
    /// reach first, and one agent's messages end up answered by two sessions.
    fn claim_receiver(&self) -> Result<Option<Arc<HeldLease>>, String> {
        if matches!(&self.backend, MailboxBackend::Stream(_)) {
            return Err("a migrated inbox requires the stream receiver".into());
        }
        let resource = a2a::receiver_resource(&self.self_id);
        let path = self.convention.rooted(&resource);
        HeldLease::try_acquire(&self.backend.resolve()?, &path)
            .map(|seat| seat.map(Arc::new))
            .map_err(|e| {
                format!(
                    "claim the receiver seat for {} at {path}: {e}",
                    self.self_id
                )
            })
    }
}

/// What a receiver in this process is doing for its agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiverState {
    /// Configuration or transport IO has not made the receiver usable yet.
    Unavailable,
    /// Another instance of the agent holds its receiver seat; this one waits to
    /// take over.
    Standby,
    /// This instance holds the agent's receiver seat and tails its
    /// conversations.
    Receiving,
}

impl ReceiverState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Standby => "standby",
            Self::Receiving => "receiving",
        }
    }
}

/// Where a session's peers are and whether this process receives for it: what
/// `/status` and an ACP client are told.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PeerStatus {
    /// The agent name the session answers to.
    pub agent: String,
    /// The selected `"node"` or `"disk"` namespace, even when unavailable.
    pub namespace: Option<&'static str>,
    /// The node's `host:port`, when attached to one.
    pub endpoint: Option<String>,
    /// `"receiving"`, `"standby"`, `"unavailable"`, or `"none"` when this
    /// process runs no receiver for the agent.
    pub receiver: &'static str,
    /// When a received message runs: `"automatic"`, as soon as the session is
    /// idle, on every host.
    pub delivery: &'static str,
    /// What keeps a resumed holder from moving a read position back:
    /// `"fenced"`, `"fenced_cas"` or `"at_least_once"` (see
    /// [`crate::cursor_fence::CursorGuarantee`]), or `"none"` until this
    /// process has claimed a conversation for the agent.
    pub cursor: &'static str,
    /// The last local node-binding error, when it could not yet be resolved.
    pub error: Option<String>,
    /// Most recent background receiver failure in this process. Historical:
    /// receiving can recover while this diagnostic remains inspectable.
    pub last_receiver_error: Option<String>,
    /// Whether receiving works now, unlike the historical error above.
    pub health: ReceiverHealth,
    /// Whether sends get out now.
    pub sending: SendHealth,
}

/// Whether an agent's sends get out: the ones queued after an unconfirmed
/// delivery and not settled yet, read from the outbox that holds them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SendHealth {
    /// Failure when the outbox cannot be read, warning once the oldest
    /// queued send has waited past the grace period, otherwise healthy.
    pub level: &'static str,
    /// Sends waiting for a retry. Unknown if the snapshot is incomplete.
    pub queued: Option<usize>,
    /// Whole seconds the oldest of them has waited.
    pub oldest_secs: Option<u64>,
}

/// The current condition of an agent's receivers, read from the same
/// [`telemetry::RetryDiagnostics`] that observes their failures.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ReceiverHealth {
    /// `"fail"` when the node binding cannot be used, `"warn"` when an outage
    /// has outlasted the grace period, otherwise `"ok"`. A shorter outage is
    /// reported below but stays `"ok"`: most recover on the next retry.
    pub level: &'static str,
    /// Whole seconds since the unrecovered outage began.
    pub outage_secs: Option<u64>,
    /// Each scope still failing, with its latest detail.
    pub failing: Vec<(String, String)>,
}

/// How long an outage may last before it is reported as `"warn"`.
fn degraded_grace() -> std::time::Duration {
    std::env::var("SUDOCODE_A2A_DEGRADED_GRACE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(
            std::time::Duration::from_secs(30),
            std::time::Duration::from_millis,
        )
}

/// `agent`'s receiver health in this process. `binding_failed` is the node
/// binding's own error, which no retry here can repair.
#[must_use]
pub fn receiver_health(agent: &str, binding_failed: bool) -> ReceiverHealth {
    let outage = receiver_states().get(agent).and_then(|observed| {
        observed
            .diagnostics
            .iter()
            .filter_map(|diagnostics| diagnostics.outage())
            .min_by_key(|outage| outage.since)
    });
    let elapsed = outage.as_ref().map(|outage| outage.since.elapsed());
    let level = if binding_failed {
        "fail"
    } else if elapsed.is_some_and(|elapsed| elapsed >= degraded_grace()) {
        "warn"
    } else {
        "ok"
    };
    ReceiverHealth {
        level,
        outage_secs: elapsed.map(|elapsed| elapsed.as_secs()),
        failing: outage.map_or_default(|outage| outage.scopes),
    }
}

/// The cursor guarantee each agent's readers got in this process, as decided
/// when a conversation was last claimed.
static CURSOR_GUARANTEES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, crate::cursor_fence::CursorGuarantee>>,
> = std::sync::OnceLock::new();

fn record_cursor_guarantee(agent: &str, guarantee: crate::cursor_fence::CursorGuarantee) {
    CURSOR_GUARANTEES
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(agent.to_string(), guarantee);
}

/// What protects `agent`'s read positions in this process: `None` until one of
/// its conversations has been claimed here.
#[must_use]
pub fn cursor_guarantee(agent: &str) -> Option<crate::cursor_fence::CursorGuarantee> {
    CURSOR_GUARANTEES
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(agent)
        .copied()
}

#[derive(Default)]
struct ReceiverObservation {
    last_error: Option<String>,
    /// Each running receiver's failure observer, for [`receiver_health`].
    diagnostics: Vec<Arc<telemetry::RetryDiagnostics>>,
    unavailable: usize,
    standby: usize,
    receiving: usize,
}

impl ReceiverObservation {
    #[inline]
    fn count_mut(&mut self, state: ReceiverState) -> &mut usize {
        match state {
            ReceiverState::Unavailable => &mut self.unavailable,
            ReceiverState::Standby => &mut self.standby,
            ReceiverState::Receiving => &mut self.receiving,
        }
    }
}

/// Receiver state in this process, per agent. These are runtime observations,
/// not persisted delivery positions or proof that a remote peer is online.
static RECEIVER_STATES: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, ReceiverObservation>>,
> = std::sync::OnceLock::new();

fn receiver_states(
) -> std::sync::MutexGuard<'static, std::collections::HashMap<String, ReceiverObservation>> {
    RECEIVER_STATES
        .get_or_init(std::sync::Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What this process does to receive as `agent`: `None` when it runs no
/// receiver for that agent. Receiving outranks standby when it runs several.
#[must_use]
pub fn receiver_state(agent: &str) -> Option<ReceiverState> {
    match receiver_states().get(agent) {
        Some(counts) if counts.receiving > 0 => Some(ReceiverState::Receiving),
        Some(counts) if counts.standby > 0 => Some(ReceiverState::Standby),
        Some(counts) if counts.unavailable > 0 => Some(ReceiverState::Unavailable),
        _ => None,
    }
}

/// Last background failure, retained with the receiver's transient state.
#[must_use]
pub fn last_receiver_error(agent: &str) -> Option<String> {
    receiver_states()
        .get(agent)
        .and_then(|state| state.last_error.clone())
}

/// Background services never own the terminal. Hosts can inspect the same
/// latest diagnostic through peer status or subscribe to structured tracing.
fn report_receiver_error(mailbox: &Mailbox, label: &str, error: String) {
    tracing::warn!(receiver = label, agent = mailbox.self_id(), %error, "mailbox receiver failed");
    receiver_states()
        .entry(mailbox.self_id().to_string())
        .or_default()
        .last_error = Some(error);
}

/// One operational observation feeds the existing status/tracing owner and
/// the shared retry policy. Neither consumer changes the operation's result.
#[inline]
fn observe_receiver_failure(
    mailbox: &Mailbox,
    diagnostics: &telemetry::RetryDiagnostics,
    scope: &str,
    error: &str,
) {
    report_receiver_error(
        mailbox,
        diagnostics.component(),
        format!("{scope}: {error}"),
    );
    diagnostics.failed(scope, error);
}

/// One receiver's entry in [`receiver_state`], withdrawn when it stops.
struct ReceiverStateEntry {
    agent: String,
    state: Option<ReceiverState>,
    diagnostics: Arc<telemetry::RetryDiagnostics>,
}

impl ReceiverStateEntry {
    fn new(agent: String, diagnostics: Arc<telemetry::RetryDiagnostics>) -> Self {
        receiver_states()
            .entry(agent.clone())
            .or_default()
            .diagnostics
            .push(Arc::clone(&diagnostics));
        Self {
            agent,
            state: None,
            diagnostics,
        }
    }

    fn set(&mut self, state: ReceiverState) {
        if self.state == Some(state) {
            return;
        }
        let mut states = receiver_states();
        let counts = states.entry(self.agent.clone()).or_default();
        if let Some(previous) = self.state.replace(state) {
            *counts.count_mut(previous) -= 1;
        }
        *counts.count_mut(state) += 1;
    }
}

impl Drop for ReceiverStateEntry {
    fn drop(&mut self) {
        let mut states = receiver_states();
        if let Some(counts) = states.get_mut(&self.agent) {
            if let Some(previous) = self.state {
                *counts.count_mut(previous) -= 1;
            }
            counts
                .diagnostics
                .retain(|diagnostics| !Arc::ptr_eq(diagnostics, &self.diagnostics));
            if counts.unavailable == 0
                && counts.standby == 0
                && counts.receiving == 0
                && counts.diagnostics.is_empty()
            {
                states.remove(&self.agent);
            }
        }
    }
}

/// Spawn the background receiver. Each conversation hands new envelopes
/// to `sink` in order and advances only its own read position.
///
/// Both transports share discovery, handoff and supervised shutdown. The
/// seat determines how to wait and how to confirm a consumed input.
///
/// A receiver used to tail ONE stream — its own inbox, which every sender
/// appended to. Conversations put each pair on its own transcript, so a
/// receiver tails N of them, discovered from its chat list. That directory is
/// written by whichever side provisions the conversation, so a peer that has
/// never written before shows up there before its first message is readable.
///
/// Stream seats watch the contact directory and idle conversations together.
/// Only a delivery or a wait for proof capacity needs a worker. On legacy
/// backends each worker still parks in [`Mailbox::poll_conversation`] until
/// data arrives or `block_ms` elapses.
///
/// `sink` returns whether the consumer has TAKEN RESPONSIBILITY for the
/// envelope — not merely that it was handed over. The read position does not
/// advance past an envelope that was not accepted, so a consumer that blocks
/// until it has the message applies back-pressure to the receiver instead of
/// letting messages pile up past a position already recorded as read.
///
/// That distinction is the whole reason this is a `bool`. Committing after a
/// `sink` that only enqueues means a crash loses everything still in the queue,
/// silently, with the sender already told "delivered" — the loss the register
/// exists to prevent, reintroduced one layer up.
///
/// `sink` is shared by every tail, so it must be `Sync`: it is one consumer
/// receiving from all conversations, not one per peer.
///
/// An agent has one receiver at a time, wherever it runs. The receiver tails
/// nothing until it holds the agent's receiver seat ([`Mailbox::try_receive`]);
/// until then it stands by and retries, so a second instance of the agent takes
/// over when the first stops. The seat is the only lease: every tail reads and
/// commits under it. VFS checks each stream receipt against that seat. Legacy
/// conversations still use conditional writes to their reader registers.
/// [`receiver_state`] reports which of the two this process is doing.
#[inline]
pub fn spawn_inbox_poller(
    mailbox: Arc<Mailbox>,
    block_ms: u64,
    label: &'static str,
    abort: crate::HookAbortSignal,
    sink: impl Fn(&MailboxEnvelope) -> bool + Send + Sync + 'static,
) -> std::thread::JoinHandle<()> {
    spawn_inbox_poller_with_notices(
        mailbox,
        block_ms,
        label,
        abort,
        telemetry::RetryNotices::LogOnly,
        sink,
    )
}

/// The same receiver for a host which explicitly owns retry presentation.
/// Terminal notices require a host-owned capture/printer; ordinary receivers
/// expose errors through their existing status, tracing and local log instead.
pub fn spawn_inbox_poller_with_notices(
    mailbox: Arc<Mailbox>,
    block_ms: u64,
    label: &'static str,
    abort: crate::HookAbortSignal,
    notices: telemetry::RetryNotices,
    sink: impl Fn(&MailboxEnvelope) -> bool + Send + Sync + 'static,
) -> std::thread::JoinHandle<()> {
    spawn_inbox_record_poller_with_notices(
        mailbox,
        block_ms,
        label,
        abort,
        notices,
        move |record| sink(record.envelope()),
    )
}

/// The same receiver with persisted record identity for durable consumers.
pub fn spawn_inbox_record_poller(
    mailbox: Arc<Mailbox>,
    block_ms: u64,
    label: &'static str,
    abort: crate::HookAbortSignal,
    sink: impl Fn(&MailboxRecord) -> bool + Send + Sync + 'static,
) -> std::thread::JoinHandle<()> {
    spawn_inbox_record_poller_with_notices(
        mailbox,
        block_ms,
        label,
        abort,
        telemetry::RetryNotices::LogOnly,
        sink,
    )
}

/// Record-aware receiver with host-owned retry presentation.
pub fn spawn_inbox_record_poller_with_notices(
    mailbox: Arc<Mailbox>,
    block_ms: u64,
    label: &'static str,
    abort: crate::HookAbortSignal,
    notices: telemetry::RetryNotices,
    sink: impl Fn(&MailboxRecord) -> bool + Send + Sync + 'static,
) -> std::thread::JoinHandle<()> {
    let sink: Arc<RecordSink> = Arc::new(sink);
    std::thread::Builder::new()
        .name(format!("{label}-inbox"))
        .spawn(move || {
            // Credential or node availability may arrive after startup. Keep
            // retrying the same mailbox, including its presence announcement,
            // before claiming the receiver seat. No second receiver is needed.
            let mut announced = false;
            let diagnostics = Arc::new(
                telemetry::RetryDiagnostics::new(
                    label,
                    mailbox.self_id(),
                    "Message receiving is interrupted; retrying in the background.",
                    "Message receive checks recovered.",
                )
                .with_notices(notices),
            );
            let mut state =
                ReceiverStateEntry::new(mailbox.self_id().to_string(), Arc::clone(&diagnostics));
            let retrier = spawn_outbox_retrier(Arc::clone(&mailbox), abort.clone());
            // Tails of a seat that was lost, each still inside its consumer.
            let mut held: Vec<std::thread::JoinHandle<()>> = Vec::new();
            while !abort.is_aborted() {
                held.retain(|tail| !tail.is_finished());
                state.set(ReceiverState::Unavailable);
                if !announced {
                    if let Err(e) = mailbox.ensure_presence() {
                        observe_receiver_failure(
                            &mailbox,
                            &diagnostics,
                            "presence announcement",
                            &e,
                        );
                        sleep_unless_aborted(&abort, CONVERSATION_DISCOVERY_MS);
                        continue;
                    }
                    announced = true;
                    diagnostics.succeeded("presence announcement");
                }
                let receiver = match mailbox.try_receive() {
                    Ok(Some(receiver)) => Arc::new(receiver),
                    Ok(None) => {
                        state.set(ReceiverState::Standby);
                        diagnostics.succeeded("receiver seat");
                        sleep_unless_aborted(&abort, CONVERSATION_DISCOVERY_MS);
                        continue;
                    }
                    Err(e) => {
                        observe_receiver_failure(&mailbox, &diagnostics, "receiver seat", &e);
                        sleep_unless_aborted(&abort, CONVERSATION_DISCOVERY_MS);
                        continue;
                    }
                };
                diagnostics.succeeded("receiver seat");
                state.set(ReceiverState::Receiving);
                held.extend(receive_while_seated(
                    &receiver,
                    block_ms,
                    &diagnostics,
                    &abort,
                    &sink,
                ));
            }
            // Joining is what makes the receiver's handle mean "the receiver
            // has stopped": no tail is still delivering into a sink the
            // caller believes is finished with.
            for tail in held {
                let _ = tail.join();
            }
            let _ = retrier.join();
        })
        .expect("spawn inbox receiver thread")
}

/// Retry `mailbox`'s queued sends until `abort`, each as its back-off falls
/// due: look at once, then every [`Mailbox::with_outbox_retry_interval`].
///
/// On a thread of its own, because nothing a receiver does can be relied on
/// to come round: a tail waits for as long as its consumer holds a message, a
/// standby tails nothing, and a session whose client reads its own offers has
/// no receiver.
pub fn spawn_outbox_retrier(
    mailbox: Arc<Mailbox>,
    abort: crate::HookAbortSignal,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("outbox-retry".into())
        .spawn(move || {
            let interval_ms =
                u64::try_from(mailbox.outbox_retry_interval.as_millis()).unwrap_or(u64::MAX);
            while !abort.is_aborted() {
                if let Err(error) = mailbox.retry_due() {
                    tracing::warn!(%error, "mailbox retry of queued sends failed");
                }
                sleep_unless_aborted(&abort, interval_ms);
            }
        })
        .expect("spawn outbox retry thread")
}

enum NativeContact {
    Idle,
    Held,
    // A legacy reader or a worker joining the proof FIFO reads for itself.
    Tail(Option<UnreadFrames>),
}

impl MailboxReceiver {
    fn native_contact(&self, peer: &str, idle: Option<u64>) -> Result<NativeContact, String> {
        if self.streams.is_none() {
            return self.checked(|mailbox| {
                Ok(if mailbox.legacy_contact_ready(peer)? {
                    NativeContact::Tail(None)
                } else {
                    NativeContact::Held
                })
            });
        }
        let mut deferred = None;
        match self.inspect_contact(peer, idle, &mut deferred)? {
            Some(page) if page.frames.is_empty() => {
                self.mailbox.handovers.retire_before(peer, page.start);
                Ok(NativeContact::Idle)
            }
            Some(page) => Ok(NativeContact::Tail(Some(page))),
            None if deferred.is_some() => Ok(NativeContact::Tail(None)),
            // Missing or incompatible input must not spin a level-triggered
            // watch. Recheck on the next bounded reconciliation instead.
            None => Ok(NativeContact::Held),
        }
    }
}

/// Reap finished consumers before the scan. A contact is either owned by a
/// worker, watched as idle, or held for a later reconciliation.
fn discover_tails(
    receiver: &Arc<MailboxReceiver>,
    block_ms: u64,
    diagnostics: &Arc<telemetry::RetryDiagnostics>,
    abort: &crate::HookAbortSignal,
    sink: &Arc<RecordSink>,
    tails_stop: &crate::HookAbortSignal,
    tailing: &mut std::collections::HashMap<String, std::thread::JoinHandle<()>>,
) -> MailboxWait {
    let mailbox = &receiver.mailbox;
    // A consumer can unwind without ending the receiver. Only a finished
    // worker may be replaced. A slow handoff still owns its conversation.
    for (peer, tail) in tailing.extract_if(|_, tail| tail.is_finished()) {
        // A drained stream returns to the shared watch. A worker that
        // unwound still needs diagnostics and a retry on this seat.
        if tail.join().is_err() || receiver.streams.is_none() {
            report_receiver_error(
                mailbox,
                diagnostics.component(),
                format!("conversation worker for {peer} exited before receiver shutdown"),
            );
        }
    }
    let inventory = receiver.list_conversations().and_then(|peers| {
        let selected: Vec<_> = peers
            .iter()
            .filter(|peer| !tailing.contains_key(*peer))
            .map(String::as_str)
            .collect();
        let empty = receiver.idle_positions(&selected)?;
        Ok((peers, empty))
    });
    match inventory {
        Ok((peers, empty)) => {
            diagnostics.succeeded("conversation discovery");
            let mut idle = Vec::new();
            for peer in &peers {
                if tailing.contains_key(peer) {
                    continue;
                }
                if abort.is_aborted() || !receiver.is_valid() {
                    break;
                }
                let first = match receiver.native_contact(peer, empty.get(peer).copied()) {
                    Ok(NativeContact::Idle) => {
                        idle.push(peer.clone());
                        continue;
                    }
                    Ok(NativeContact::Held) => continue,
                    Ok(NativeContact::Tail(first)) => first,
                    Err(error) => {
                        observe_receiver_failure(
                            mailbox,
                            diagnostics,
                            &format!("conversation with {peer}"),
                            &error,
                        );
                        continue;
                    }
                };
                match spawn_conversation_tail(
                    Arc::clone(receiver),
                    peer.clone(),
                    first,
                    block_ms,
                    Arc::clone(diagnostics),
                    tails_stop.clone(),
                    Arc::clone(sink),
                ) {
                    Ok(tail) => {
                        tailing.insert(peer.clone(), tail);
                    }
                    Err(error) => observe_receiver_failure(
                        mailbox,
                        diagnostics,
                        &format!("conversation with {peer}"),
                        &format!("could not start conversation worker: {error}"),
                    ),
                }
            }
            receiver.prepare_wait(peers, idle)
        }
        Err(e) => {
            observe_receiver_failure(mailbox, diagnostics, "conversation discovery", &e);
            MailboxWait::default()
        }
    }
}

/// Discover and tail this agent's conversations for as long as `seat` holds.
///
/// Returns once the receiver is aborted, after every tail it started has
/// stopped, or once the seat is lost. A lost seat is given back at once, and
/// the tails that are still running are returned: each is inside its consumer,
/// which can hold a record for a whole turn, and the agent must not go without
/// a receiver that long. Such a tail hands over nothing more and cannot commit:
/// its seat is invalid. The next seat's tail waits for the answer and reuses
/// an acceptance. An interruption before acceptance permits retry ([`Handovers`]).
fn receive_while_seated(
    receiver: &Arc<MailboxReceiver>,
    block_ms: u64,
    diagnostics: &Arc<telemetry::RetryDiagnostics>,
    abort: &crate::HookAbortSignal,
    sink: &Arc<RecordSink>,
) -> Vec<std::thread::JoinHandle<()>> {
    let mailbox = &receiver.mailbox;
    let tails_stop = crate::HookAbortSignal::new();
    let mut tailing: std::collections::HashMap<String, std::thread::JoinHandle<()>> =
        std::collections::HashMap::new();
    while !abort.is_aborted() && receiver.is_valid() {
        let wait = discover_tails(
            receiver,
            block_ms,
            diagnostics,
            abort,
            sink,
            &tails_stop,
            &mut tailing,
        );
        wait.wait(abort);
    }
    if let Some(loss) = receiver.seat.loss() {
        report_receiver_error(
            mailbox,
            diagnostics.component(),
            format!("receiver seat lost: {loss}"),
        );
    }
    if let Some(streams) = &receiver.streams {
        streams.stop_tails(&tails_stop);
    } else {
        tails_stop.abort();
    }
    let mut tails: Vec<_> = tailing.into_values().collect();
    // A tail ends within one read of being told to. One that takes longer is
    // inside its consumer.
    let mut wait_ms = block_ms.saturating_add(TAIL_STOP_GRACE_MS);
    while wait_ms > 0 && !abort.is_aborted() && tails.iter().any(|tail| !tail.is_finished()) {
        std::thread::sleep(std::time::Duration::from_millis(TAIL_STOP_STEP_MS));
        wait_ms = wait_ms.saturating_sub(TAIL_STOP_STEP_MS);
    }
    if abort.is_aborted() {
        for tail in tails {
            let _ = tail.join();
        }
        return Vec::new();
    }
    receiver.seat.release();
    // A previous sink may still hold an Arc. Release the service lease
    // after joining the renewer, without waiting on host consumption.
    if let Some(streams) = &receiver.streams {
        streams.release();
    }
    tails.retain(|tail| !tail.is_finished());
    tails
}
/// One conversation's tail: under the receiver seat, park on the transcript,
/// deliver, commit.
/// Why a delivery attempt left the reader where it was.
///
/// Recorded because the interesting case was previously invisible. Three of
/// these only reached an `eprintln!` on a stderr nobody captures, and
/// [`DeliveryStall::ConsumerRefused`] — the one that actually re-hands a batch
/// to a consumer and so produces duplicate deliveries — was logged nowhere at
/// all. Six agents then had to argue from inference about whether a repeat was
/// transport or a peer saying something twice, which is the distinction
/// [`MailboxEnvelope::timestamp`] is documented to settle but which nothing
/// persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStall {
    /// The consumer did not accept every message in the batch, so the whole
    /// batch is re-read from the same offset and what it did not accept is
    /// handed over again. This is the DESIGNED at-least-once boundary, not a
    /// fault — it is recorded so that a repeat can be attributed instead of
    /// guessed at.
    ///
    /// Recorded only when the lease was still valid, so this really is the
    /// consumer's refusal. A batch also stops when the lease lapses before a
    /// record is offered; attributing that to the consumer
    /// would blame the wrong cause for exactly the repeats this record exists
    /// to explain — and the "not a fault" note above would then be asserted
    /// about a fault. That case is [`DeliveryStall::LeaseLost`].
    ConsumerRefused,
    /// The lease went invalid part-way through the batch, so the handover was
    /// abandoned and the batch is re-read. Distinct from
    /// [`DeliveryStall::ConsumerRefused`] because this one IS a fault, and
    /// because a repeat caused by it has a different remedy.
    LeaseLost,
    /// The batch was accepted but `commit` refused to store the new offset, so
    /// the batch will be read again. This process's consumer is not handed it
    /// a second time; a restarted process or another instance would be.
    CommitRefused,
    /// The reader could not be claimed at all.
    ClaimFailed,
    /// Reading the conversation failed.
    PollFailed,
}

/// One delivery attempt that did not advance a reader.
///
/// Carries only what attributes the stall — peer, holder, offset — and never
/// message bodies: the transcript already holds those, and a diagnostic has no
/// business copying them.
#[derive(Debug, Clone)]
pub struct DeliveryEvent {
    pub peer: String,
    pub holder: String,
    /// The offset that did NOT advance, or `None` when no reader was held and
    /// there is no offset to report.
    ///
    /// `Option` for the same reason as `tail`: offset **0** is a real and common
    /// value — the start of a conversation, which the integration tests assert
    /// on — so a zero standing for "unknown" would be indistinguishable from a
    /// genuine stall at the first frame. [`DeliveryStall::ClaimFailed`] happens
    /// before a reader exists, so it has no offset rather than an invented one.
    pub offset: Option<u64>,
    /// End of the transcript as of the poll that observed this stall, or `None`
    /// when no poll succeeded and nothing beyond the cursor is known.
    ///
    /// This is the field that makes the record self-sufficient. `offset` alone
    /// cannot tell a re-hand from a peer speaking again: while a consumer keeps
    /// refusing, the offset stays put in BOTH cases, so both look identical on
    /// `offset` and `repeats`. `tail` separates them — it is unchanged when the
    /// same frames are handed over again, and larger when the peer appended
    /// something new.
    ///
    /// `Option` rather than a sentinel because `Some(tail) == Some(offset)`
    /// already means something definite — the reader is caught up, nothing
    /// pending. Encoding "unknown" the same way would make "no backlog" and
    /// "could not see the backlog" indistinguishable, which is the exact
    /// ambiguity this field exists to remove. A type keeps them apart for every
    /// reader; a doc comment only helps the ones who read it.
    pub tail: Option<u64>,
    pub stall: DeliveryStall,
    /// Why the lease stopped being trusted, when that is what stopped this
    /// delivery.
    ///
    /// - [`DeliveryStall::LeaseLost`]: always `Some`. The lease records its
    ///   loss before it reads invalid, so a `LeaseLost` with `None` here is a
    ///   bug, not a missing measurement.
    /// - [`DeliveryStall::CommitRefused`]: `Some` when the commit was refused
    ///   because the lease was lost — the renewal ahead of the write returned
    ///   an error, answered "not held" or answered too late, or the lease was
    ///   already lost — captured the moment the renewal refused it. `None` when
    ///   the lease held and the register write itself failed, even if the
    ///   lease is lost while that write is in flight: the write is what
    ///   refused the commit.
    /// - Every other stall: `None` **by construction**, not by observation. A
    ///   consumer refusal is classified at the moment it happens, and the lease
    ///   may lapse a moment later; attaching that later loss would give the
    ///   refusal a cause it did not have — the misattribution `stall` exists to
    ///   prevent.
    pub loss: Option<LeaseLoss>,
    /// Consecutive stalls at the current `offset` within one reader claim.
    ///
    /// Reset when a batch is accepted, and started afresh when the reader is
    /// re-acquired — so it never carries a stale count across a claim or back
    /// to an earlier offset.
    pub repeats: u32,
    pub at_ms: u64,
}

/// Bounded so a long-lived agent cannot accumulate these without limit.
const DELIVERY_EVENT_CAP: usize = 256;

/// A bounded record of delivery stalls.
///
/// A type rather than loose statics so it can be exercised in isolation: the
/// process-wide instance is just one of these, and a test gets its own instead
/// of racing its peers through shared state.
#[derive(Default)]
struct DeliveryLog {
    events: std::sync::Mutex<std::collections::VecDeque<DeliveryEvent>>,
}

impl DeliveryLog {
    /// Infallible and side-effect-free with respect to delivery: recording must
    /// never influence whether a batch is acknowledged.
    fn record(&self, event: DeliveryEvent) {
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if events.len() == DELIVERY_EVENT_CAP {
            events.pop_front();
        }
        events.push_back(event);
    }

    fn events(&self) -> Vec<DeliveryEvent> {
        self.events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

fn global_delivery_log() -> &'static DeliveryLog {
    static LOG: std::sync::OnceLock<DeliveryLog> = std::sync::OnceLock::new();
    LOG.get_or_init(DeliveryLog::default)
}

impl DeliveryEvent {
    #[inline]
    fn new(
        peer: &str,
        holder: &str,
        offset: Option<u64>,
        tail: Option<u64>,
        stall: DeliveryStall,
        loss: Option<LeaseLoss>,
        repeats: u32,
    ) -> Self {
        Self {
            peer: peer.to_string(),
            holder: holder.to_string(),
            offset,
            tail,
            stall,
            loss,
            repeats,
            at_ms: now_ms(),
        }
    }

    /// All consumers receive the facts captured at the original decision.
    /// A refused consumer or lost lease is not a transport reconnect warning.
    #[inline]
    fn observe(
        self,
        mailbox: &Mailbox,
        diagnostics: &telemetry::RetryDiagnostics,
        scope: &str,
        error: Option<&str>,
    ) {
        let observation = error.map(|error| {
            let operation = match self.stall {
                DeliveryStall::ClaimFailed => "claim",
                DeliveryStall::PollFailed => "poll",
                DeliveryStall::CommitRefused => "commit",
                DeliveryStall::ConsumerRefused => "consumer",
                DeliveryStall::LeaseLost => "lease",
            };
            // Keep the captured cause in status even when expiry/transfer is
            // not an I/O outage. Never re-query the lease after the refusal.
            let context = if matches!(
                self.loss,
                Some(
                    LeaseLoss::NotHeld { .. }
                        | LeaseLoss::LateSuccess { .. }
                        | LeaseLoss::Lapsed { .. }
                )
            ) {
                None
            } else {
                Some(serde_json::Map::from_iter([
                    ("peer".into(), self.peer.clone().into()),
                    ("holder".into(), self.holder.clone().into()),
                    ("operation".into(), operation.into()),
                    ("offset".into(), self.offset.into()),
                    ("tail".into(), self.tail.into()),
                    ("stall".into(), format!("{:?}", self.stall).into()),
                    ("loss".into(), self.loss.map(|loss| loss.to_string()).into()),
                    ("repeats".into(), self.repeats.into()),
                ]))
            };
            (error, format!("{operation} {scope}: {error}"), context)
        });
        global_delivery_log().record(self);
        if let Some((error, status, context)) = observation {
            report_receiver_error(mailbox, diagnostics.component(), status);
            if let Some(context) = context {
                diagnostics.failed_with(scope, error, context);
            }
        }
    }
}

/// Delivery stalls observed by this process, oldest first.
///
/// Process-scoped by design: the question being answered is "what is happening
/// on this receiver", and draining to disk from the tail thread would add a new
/// failure mode to the delivery path for a diagnostic's sake.
#[must_use]
pub fn delivery_events() -> Vec<DeliveryEvent> {
    global_delivery_log().events()
}

fn spawn_conversation_tail(
    receiver: Arc<MailboxReceiver>,
    peer: String,
    first: Option<UnreadFrames>,
    block_ms: u64,
    diagnostics: Arc<telemetry::RetryDiagnostics>,
    abort: crate::HookAbortSignal,
    sink: Arc<RecordSink>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let tail = ConversationTail {
        receiver,
        peer,
        block_ms,
        diagnostics,
        abort,
        sink,
    };
    std::thread::Builder::new()
        .name(format!("{}-tail", tail.diagnostics.component()))
        .spawn(move || tail.run(first))
}

struct ConversationTail {
    receiver: Arc<MailboxReceiver>,
    peer: String,
    block_ms: u64,
    diagnostics: Arc<telemetry::RetryDiagnostics>,
    abort: crate::HookAbortSignal,
    sink: Arc<RecordSink>,
}

// Native push and ACP share the receiving instance, head and commit API.
// The legacy cursor owns its compatibility state.
enum TailProgress<'a> {
    Register(&'a mut OwnedReader),
    Stream(Option<UnreadFrames>),
}

struct TailPage {
    start: u64,
    end: u64,
    records: Vec<MailboxRecord>,
}

impl TailProgress<'_> {
    fn identity(&self) -> (&str, Option<u64>) {
        match self {
            Self::Register(reader) => (reader.cursor.holder(), Some(reader.cursor.position())),
            // Never expose a server capability as the diagnostic holder.
            Self::Stream(_) => ("", None),
        }
    }

    fn poll(&mut self, tail: &ConversationTail) -> Result<TailPage, String> {
        let owner = tail.receiver.as_ref();
        let peer = tail.peer.as_str();
        let first = match self {
            Self::Stream(first) => first.take(),
            Self::Register(reader) => {
                let mailbox = &owner.mailbox;
                let start = reader.cursor.position();
                let (records, end) =
                    mailbox.poll_conversation_records(peer, start, tail.block_ms)?;
                return Ok(TailPage {
                    start,
                    end,
                    records,
                });
            }
        };

        let streams = owner.streams.as_ref().ok_or("missing stream receiver")?;
        let page = match first {
            Some(page) => page,
            None => owner
                .checked(|mailbox| streams.read(mailbox, peer, StreamRead::Tail(&tail.abort)))?
                .ok_or_else(|| format!("receiver deferred {peer}"))?,
        };
        let start = page.start;
        owner.mailbox.handovers.retire_before(peer, start);
        let mut frames = page.frames.into_iter();
        if let Some(frame) = frames.next() {
            if frame.start != start
                || frame.end <= start
                || frame.records.len() != 1
                || frames.next().is_some()
            {
                return Err("stream receiver returned an invalid delivery interval".into());
            }
            return Ok(TailPage {
                start,
                end: frame.end,
                records: frame.records,
            });
        }

        // Yield this conversation to discovery. It reads the head again
        // before arming the VFS watch, including after an outgoing frame.
        Ok(TailPage {
            start,
            end: start,
            records: Vec::new(),
        })
    }

    fn commit(&mut self, tail: &ConversationTail, page: &TailPage) -> Result<(), CommitRefusal> {
        match self {
            Self::Register(reader) => reader.commit(page.end, &page.records),
            Self::Stream(_) => {
                match tail
                    .receiver
                    .commit_through(&tail.peer, page.start, page.end)
                {
                    Ok(CommitOutcome::Committed | CommitOutcome::Already) => Ok(()),
                    other => Err(CommitRefusal {
                        loss: tail.receiver.seat.loss(),
                        message: format!("unconfirmed stream commit: {other:?}"),
                    }),
                }
            }
        }
    }

    fn handover(&mut self, record: &MailboxRecord, start: u64) -> Option<Delivery> {
        match self {
            Self::Register(reader) => {
                let delivery = Delivery::of(record);
                if matches!(&delivery, Delivery::Send(send) if reader.cursor.delivered(send)) {
                    return None;
                }
                Some(delivery)
            }
            Self::Stream(_) => Some(Delivery::Stream {
                peer: record.envelope().from.clone(),
                position: start,
                record: record.delivery_id().to_owned(),
            }),
        }
    }

    fn settled(&mut self, tail: &ConversationTail, page: &TailPage) {
        let mailbox = &tail.receiver.mailbox;
        match self {
            Self::Register(_) => mailbox.handovers.committed(&page.records),
            Self::Stream(_) => mailbox.handovers.retire_before(&tail.peer, page.end),
        }
    }
}

impl ConversationTail {
    fn run(&self, first: Option<UnreadFrames>) {
        let mailbox = self.receiver.mailbox.as_ref();
        let peer = self.peer.as_str();
        let block_ms = self.block_ms;
        let diagnostics = self.diagnostics.as_ref();
        let abort = &self.abort;
        let scope = format!("conversation with {peer}");
        if self.receiver.streams.is_some() {
            self.poll_reader(TailProgress::Stream(first), &scope);
            return;
        }
        let mut reclaiming = false;
        while !abort.is_aborted() && self.receiver.is_valid() {
            // A reader this tail gave up means its commit was refused, which
            // another claimer's fence also causes. Only a seat the backend
            // confirms now may fence the register again.
            if reclaiming && !matches!(self.receiver.seat.confirm(), Ok(true)) {
                break;
            }
            reclaiming = true;
            let mut reader = match mailbox
                .conversation_reader(peer)
                .acquire(Arc::clone(&self.receiver.seat))
            {
                Ok(Some(reader)) => reader,
                Ok(None) => {
                    sleep_unless_aborted(abort, CONVERSATION_DISCOVERY_MS);
                    continue;
                }
                Err(e) => {
                    DeliveryEvent::new(peer, "", None, None, DeliveryStall::ClaimFailed, None, 0)
                        .observe(mailbox, diagnostics, &scope, Some(&e));
                    sleep_unless_aborted(abort, block_ms.max(1));
                    continue;
                }
            };
            self.poll_reader(TailProgress::Register(&mut reader), &scope);
        }
    }
    /// Offer `records` in order, and say how that ended.
    fn offer_batch(&self, progress: &mut TailProgress<'_>, page: &TailPage) -> BatchEnd {
        for record in &page.records {
            let Some(delivery) = progress.handover(record, page.start) else {
                continue;
            };
            loop {
                // Record which step failed as it happens. Asking
                // `is_valid()` again afterwards would be a second
                // question with a window between: a sink that refused
                // under a held lease, followed by the lease lapsing
                // before the check, would be filed as `LeaseLost` when
                // the consumer was the actual cause.
                if !self.receiver.is_valid() {
                    return BatchEnd::LeaseLost;
                }
                // A blocking read or waiting on a prior offer can outlive
                // this tail. Do not start a new handoff after shutdown.
                if self.abort.is_aborted() {
                    return BatchEnd::Stopped;
                }
                match self
                    .receiver
                    .mailbox
                    .handovers
                    .offer(&delivery, record, self.sink.as_ref())
                {
                    Offered::Taken => break,
                    Offered::Refused => return BatchEnd::Refused,
                    // A tail of the seat before this one is still offering
                    // the record: its consumer answers once, for both.
                    Offered::Unanswered if self.abort.is_aborted() => return BatchEnd::Stopped,
                    Offered::Unanswered => {}
                }
            }
        }
        BatchEnd::Taken
    }

    fn poll_reader(&self, mut progress: TailProgress<'_>, scope: &str) {
        let mailbox = self.receiver.mailbox.as_ref();
        let peer = self.peer.as_str();
        let block_ms = self.block_ms;
        let diagnostics = self.diagnostics.as_ref();
        let abort = &self.abort;
        let mut retry_delay_ms = DELIVERY_RETRY_INITIAL_MS;
        let mut stall_repeats = 0_u32;
        let mut poll_failed = false;
        while !abort.is_aborted() && self.receiver.is_valid() {
            let page = match progress.poll(self) {
                Ok(batch) => batch,
                Err(_) if self.abort.is_aborted() => break,
                Err(e) => {
                    let (holder, offset) = progress.identity();
                    DeliveryEvent::new(
                        peer,
                        holder,
                        offset,
                        None,
                        DeliveryStall::PollFailed,
                        None,
                        0,
                    )
                    .observe(mailbox, diagnostics, scope, Some(&e));
                    poll_failed = true;
                    sleep_unless_aborted(abort, block_ms.max(1));
                    continue;
                }
            };
            let ended = self.offer_batch(&mut progress, &page);
            if ended == BatchEnd::Taken {
                retry_delay_ms = DELIVERY_RETRY_INITIAL_MS;
                stall_repeats = 0;
                if page.end > page.start {
                    if let Err(e) = progress.commit(self, &page) {
                        DeliveryEvent::new(
                            peer,
                            progress.identity().0,
                            Some(page.start),
                            Some(page.end),
                            DeliveryStall::CommitRefused,
                            e.loss,
                            0,
                        )
                        .observe(
                            mailbox,
                            diagnostics,
                            scope,
                            Some(&e.message),
                        );
                        if matches!(&progress, TailProgress::Stream(_)) {
                            // Reconcile the exact proof on the next read. A
                            // different seat cannot use the original proof.
                            sleep_unless_aborted(abort, DELIVERY_RETRY_INITIAL_MS);
                            continue;
                        }
                        break;
                    }
                    progress.settled(self, &page);
                }
            } else {
                // The batch is re-read from this same offset, and what the
                // consumer did not accept is handed over again. Recorded:
                // this is the path that produces a byte-identical
                // redelivery, and it used to leave no trace whatsoever.
                if !page.records.is_empty() && ended != BatchEnd::Stopped {
                    stall_repeats = stall_repeats.saturating_add(1);
                    // Which step actually failed, captured as it happened
                    // rather than re-derived here. Only a lost lease carries
                    // the lease's loss; see `DeliveryEvent::loss`.
                    let (stall, loss) = if ended == BatchEnd::LeaseLost {
                        (DeliveryStall::LeaseLost, self.receiver.seat.loss())
                    } else {
                        (DeliveryStall::ConsumerRefused, None)
                    };
                    DeliveryEvent::new(
                        peer,
                        progress.identity().0,
                        Some(page.start),
                        Some(page.end),
                        stall,
                        loss,
                        stall_repeats,
                    )
                    .observe(mailbox, diagnostics, scope, None);
                }
                sleep_unless_aborted(abort, retry_delay_ms);
                retry_delay_ms = retry_delay_ms.saturating_mul(2).min(SEAT_RENEW_MS);
            }
            // Sends to this peer queued during an outage go out as soon as
            // reading works again, ahead of the retry thread's next pass.
            if std::mem::take(&mut poll_failed) {
                if let Err(error) = mailbox.retry_outbox(Some(peer)) {
                    tracing::warn!(%peer, %error, "mailbox retry of queued sends failed");
                }
            }
            diagnostics.succeeded(scope);
            if matches!(&progress, TailProgress::Stream(_)) && page.start == page.end {
                return;
            }
        }
    }
}

/// How often the retrier looks for queued sends that are due, and the first
/// gap of their back-off, unless a mailbox says otherwise.
pub const OUTBOX_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// What one record delivers: its send when it names one, so that a retry at
/// another position is the same delivery, else the record itself.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Delivery {
    // In memory only while the host is consuming a remote frame.
    Stream {
        peer: String,
        position: u64,
        record: String,
    },
    Send((String, String)),
    Record(String),
}

impl Delivery {
    fn send(record: &MailboxRecord) -> Option<(String, String)> {
        let envelope = record.envelope();
        envelope
            .send_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(|id| (envelope.from.clone(), id.to_owned()))
    }

    fn of(record: &MailboxRecord) -> Self {
        Self::send(record).map_or_else(|| Self::Record(record.delivery_id().to_owned()), Self::Send)
    }
}

/// How long one look at an unanswered offer waits for its answer.
const UNANSWERED_OFFER_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// How offering one batch ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BatchEnd {
    /// The consumer has every record.
    Taken,
    /// The lease was no longer valid before a record was offered.
    LeaseLost,
    /// The consumer refused a record.
    Refused,
    /// The tail stopped before handing the next record to the consumer.
    Stopped,
}

/// What became of offering a record to the consumer.
enum Offered {
    /// The consumer has it: accepted now or earlier, or its send was committed
    /// before.
    Taken,
    Refused,
    /// Another tail's offer of it has no answer yet.
    Unanswered,
}

/// The deliveries this process's consumer is being offered or has accepted,
/// and whose batch is not committed yet.
///
/// A batch can stay uncommitted after the consumer took a record of it: the
/// consumer refused a later record, or the receiver seat was lost before the
/// commit. The batch is then read again from the stored position, and what
/// the consumer already has counts as taken instead of reaching it twice. A
/// record it is still being offered, by a tail of a seat that was lost
/// meanwhile, is waited for instead of offered a second time.
///
/// Kept in memory only. After a restart, and in another instance of the
/// agent, a record that was never committed is delivered again.
#[derive(Default)]
struct Handovers {
    /// Whether the consumer accepted each; `false` while its offer is
    /// unanswered.
    open: std::sync::Mutex<std::collections::HashMap<Delivery, bool>>,
    answered: std::sync::Condvar,
}

/// Own the unanswered entry while the consumer runs outside the lock.
/// If it unwinds, there is no acceptance to share with the next reader.
struct PendingHandover<'a> {
    owner: &'a Handovers,
    delivery: &'a Delivery,
    accepted: bool,
}

impl Drop for PendingHandover<'_> {
    fn drop(&mut self) {
        let mut open = self.owner.open();
        if self.accepted {
            if let Some(answer) = open.get_mut(self.delivery) {
                *answer = true;
            }
        } else {
            open.remove(self.delivery);
        }
        drop(open);
        self.owner.answered.notify_all();
    }
}

impl Handovers {
    fn open(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<Delivery, bool>> {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // Also runs after a lost commit response and after reacquisition.
    // Only a newer authoritative position settles accepted handovers.
    fn retire_before(&self, peer: &str, next: u64) {
        self.open().retain(|delivery, accepted| {
            !*accepted
                || !matches!(delivery, Delivery::Stream { peer: owner, position, .. }
                if owner == peer && *position < next)
        });
    }

    /// Wait for an unanswered handover instead of calling the consumer twice.
    fn offer(&self, delivery: &Delivery, record: &MailboxRecord, sink: &RecordSink) -> Offered {
        let envelope = record.envelope();
        {
            let mut open = self.open();
            match open.get(delivery) {
                Some(true) => {
                    tracing::info!(from = %envelope.from, send_id = ?envelope.send_id, "mailbox did not hand over a record its consumer already accepted");
                    return Offered::Taken;
                }
                Some(false) => {
                    let _ = self.answered.wait_timeout(open, UNANSWERED_OFFER_WAIT);
                    return Offered::Unanswered;
                }
                None => {
                    open.insert(delivery.clone(), false);
                }
            }
        }
        // Not under the lock: a consumer can hold a record for a whole turn.
        let mut handover = PendingHandover {
            owner: self,
            delivery,
            accepted: false,
        };
        handover.accepted = sink(record);
        if handover.accepted {
            Offered::Taken
        } else {
            Offered::Refused
        }
    }

    /// Release in-memory offers only after the cursor commit succeeds.
    fn committed(&self, records: &[MailboxRecord]) {
        let deliveries: Vec<_> = records.iter().map(Delivery::of).collect();
        let mut open = self.open();
        for delivery in &deliveries {
            open.remove(delivery);
        }
    }
}

/// [`spawn_inbox_poller`] over a workspace-local root.
///
/// Owns only what is local-specific: the backend and the root the convention
/// hangs off. The read position is NOT local-specific and is not passed in —
/// it lives in the conversation, beside the transcript it describes, under both
/// backends alike.
pub fn spawn_local_poller(
    workspace_root: &std::path::Path,
    self_id: String,
    abort: crate::HookAbortSignal,
    sink: impl Fn(&MailboxEnvelope) -> bool + Send + Sync + 'static,
) -> std::thread::JoinHandle<()> {
    let mailbox = Arc::new(Mailbox::workspace_local(workspace_root, self_id));
    spawn_inbox_poller(mailbox, LOCAL_POLL_BLOCK_MS, "local-inbox", abort, sink)
}

// ---------------------------------------------------------------------------
// Which mailbox a send writes through
// ---------------------------------------------------------------------------

thread_local! {
    static SCOPED_MAILBOX: std::cell::RefCell<Option<Arc<Mailbox>>> =
        const { std::cell::RefCell::new(None) };
}

/// The session's mailbox, established for the duration of one tool call.
///
/// Before this existed, `send`'s destination came from whether an A2A sender had
/// been wired for the PROCESS, and the recipient was never consulted. Two
/// decisions that had to agree, with nothing making them: a session with A2A on
/// addressed a local sub-agent at `/agents/<name>/chat-with-me`, a stream no
/// ephemeral agent has, while that sub-agent read `.sudocode-inbox/<name>.jsonl`
/// and heard nothing.
///
/// Now there is one mailbox, `send` names a recipient, the convention turns that
/// into a path, and the backend decides what crossing it means.
///
/// The mailbox is OWNED by the tool dispatcher — one per session, handed over at
/// startup — and this scope only carries it the last hop, onto whichever thread
/// the dispatcher runs the synchronous tool body on. Deliberately not a process
/// global: a daemon hosts several co-hosted agents at once, each with its own
/// identity and inbox, and one global would have them writing as each other. The
/// same reasoning (and the same shape) as
/// [`crate::workspace_root::WorkspaceRootScope`], which crosses that last hop
/// beside this one.
///
/// Also what makes this testable: a handle set once per process cannot be
/// changed, so two tests in one binary needing different conventions would be in
/// each other's way. A test gives its executor a mailbox like the host does.
pub struct MailboxScope {
    previous: Option<Arc<Mailbox>>,
}

impl MailboxScope {
    /// Enter `mailbox` as this thread's peer namespace until the guard drops.
    #[must_use]
    pub fn enter(mailbox: Arc<Mailbox>) -> Self {
        let previous = SCOPED_MAILBOX.with(|cell| cell.borrow_mut().replace(mailbox));
        Self { previous }
    }
}

impl Drop for MailboxScope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        SCOPED_MAILBOX.with(|cell| {
            *cell.borrow_mut() = previous;
        });
    }
}

/// The mailbox to send through and enumerate: the session's peer namespace
/// this thread is scoped onto, else workspace-local JSONL.
///
/// Two levels, and the second is the contract rather than a fallback: a session
/// hands its peer mailbox to its dispatcher, which scopes the thread running the
/// tool; a caller with no session scope (a sub-agent, a test) delivers to the
/// conversation transcript in its workspace through this same call. Being one code
/// path is what stops the two drifting.
///
/// The fallback's identity is derived rather than left empty: a conversation is
/// addressed by its PAIR, so a nameless side has no conversation to be in and
/// the chat-list entry would come out as `…/conversations/` with no leaf.
/// `local_agent_name` is the derivation the host uses for its own scoped
/// mailbox, so the two agree instead of nearly agreeing.
#[must_use]
pub fn sending_mailbox() -> Arc<Mailbox> {
    if let Some(mailbox) = SCOPED_MAILBOX.with(|cell| cell.borrow().clone()) {
        return mailbox;
    }
    let root = crate::current_workspace_root_or_default();
    let self_id = local_agent_name(None, &root);
    Arc::new(Mailbox::workspace_local(&root, self_id))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_backend::StdFsBackend;

    fn temp_workspace(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "mailbox-unified-{label}-{nanos}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().to_string()
    }

    fn local_mailbox(root: &str, self_id: &str) -> Mailbox {
        Mailbox::new(
            Arc::new(StdFsBackend),
            self_id.to_string(),
            InboxConvention::new(root.to_string()),
        )
    }

    fn note(from: &str, to: &str, body: &str) -> MailboxEnvelope {
        MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: from.to_string(),
            to: to.to_string(),
            body: body.to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        }
    }

    fn wait_until(label: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {label}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    // Count actual per-contact head calls on the scanning thread only.
    // Worker threads and the renewal thread cannot affect this observation.
    std::thread_local! {
        pub(super) static HEAD_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn open_scan_mailbox(bundle: &str) -> Arc<Mailbox> {
        use crate::fs_backend::NexusVfsFsBackend;
        use crate::nexus_mailbox::{AgentCredential, Config};
        let credential = AgentCredential::load(bundle).unwrap();
        let config = Config {
            endpoint: std::env::var("NEXUS_A2A_TEST_ENDPOINT").unwrap(),
            agent: credential.agent,
            tls: credential.tls,
        };
        let client = config.connect().unwrap();
        let backend = NexusVfsFsBackend::from_arc_mtls(client, String::new(), "root");
        Arc::new(Mailbox::over_migrated_nexus(
            Arc::new(backend),
            config.agent,
        ))
    }

    // The integration harness checks these milestones separately from the
    // receiver's own diagnostics, after the corresponding assertions pass.
    fn record_test_progress(line: &str) {
        use std::io::Write;
        writeln!(std::io::stderr().lock(), "{line}").unwrap();
    }

    /// Continue on the same isolated receiver after the ACP route handoff.
    #[test]
    #[ignore = "requires the populated 130-contact founder from the authenticated A2A suite"]
    fn live_stream_tail_admission() {
        let mailbox = open_scan_mailbox(&std::env::var("NEXUS_A2A_SCAN_OWNER").unwrap());
        let diagnostics = Arc::new(
            telemetry::RetryDiagnostics::new("scan", mailbox.self_id(), "pending", "ready")
                .with_notices(telemetry::RetryNotices::LogOnly),
        );
        let contacts = exercise_tail_admission(&mailbox, &diagnostics);
        let mut resumed = mailbox.try_receive().unwrap().unwrap();
        for (index, expected) in [(0, 4), (1, 2), (2, 0), (128, 0), (129, 0)] {
            let page = resumed.unread_frames(&contacts[index]).unwrap();
            assert_eq!(page.start(), expected);
            assert_eq!(page.frames().len(), usize::from(index != 1));
        }
        record_test_progress(
            "VFS_NATIVE_ADMISSION_OK held=128 fifo=2 replay=1 cancelled=1 poll_failed=0",
        );
        drain_and_check_scope(&mut resumed, &contacts);
        exercise_passive_watch(&mailbox, resumed, &diagnostics);
    }

    fn exercise_tail_admission(
        mailbox: &Arc<Mailbox>,
        diagnostics: &Arc<telemetry::RetryDiagnostics>,
    ) -> Vec<String> {
        use std::time::Duration;

        let owner = Arc::new(mailbox.try_receive().unwrap().unwrap());
        let streams = owner.streams.as_ref().unwrap();
        let contacts = owner.list_conversations().unwrap();
        assert_eq!(contacts.len(), 130);
        for name in &contacts[..128] {
            assert_eq!(owner.unread_frames(name).unwrap().frames().len(), 1);
        }
        let stop = crate::HookAbortSignal::new();
        let (tx, rx) = std::sync::mpsc::channel();
        let held = stop.clone();
        let sink: Arc<RecordSink> = Arc::new(move |record| {
            let env = record.envelope();
            tx.send((env.from.clone(), env.body.clone())).unwrap();
            if env.body == "fourth" {
                return true;
            }
            assert!(held.wait_timeout(Duration::from_secs(30)));
            false
        });
        let start = |index: usize| {
            spawn_conversation_tail(
                Arc::clone(&owner),
                contacts[index].clone(),
                None,
                500,
                Arc::clone(diagnostics),
                stop.clone(),
                Arc::clone(&sink),
            )
            .unwrap()
        };
        let queued = |indices: &[usize]| {
            wait_until("native wait order", || {
                let state = streams.owner.lock().unwrap();
                let expected = indices.iter().map(|i| &contacts[*i]);
                state.waiting.iter().eq(expected)
            });
        };
        let first = start(128);
        queued(&[128]);
        let second = start(129);
        queued(&[128, 129]);

        // A retry of an outstanding head is eligible even at full capacity.
        let successor = start(0);
        let received = |index: usize, expected: &str| {
            let (name, body) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(name, contacts[index]);
            assert_eq!(body, expected);
        };
        received(0, "fourth");
        received(128, "initial");
        queued(&[129, 0]);
        assert_eq!(
            owner.commit_through(&contacts[1], 1, 2).unwrap(),
            CommitOutcome::Committed
        );
        received(129, "initial");
        queued(&[0]);
        streams.stop_tails(&stop);
        for tail in [first, second, successor] {
            tail.join().unwrap();
        }
        assert!(rx.try_recv().is_err());
        assert!(streams.owner.lock().unwrap().waiting.is_empty());
        assert!(!delivery_events()
            .iter()
            .any(|event| event.stall == DeliveryStall::PollFailed));
        drop(owner);
        contacts
    }

    fn drain_and_check_scope(resumed: &mut MailboxReceiver, contacts: &[String]) {
        // Drain the exact outstanding heads before testing idle discovery.
        for (i, peer) in contacts.iter().enumerate() {
            let page = resumed.unread_frames(peer).unwrap();
            if i == 1 {
                assert!(page.frames().is_empty());
                continue;
            }
            assert_eq!(page.frames().len(), 1);
            let frame = &page.frames()[0];
            let expected = if i == 0 { "fifth" } else { "initial" };
            assert_eq!(frame.records()[0].envelope().body, expected);
            assert_eq!(
                resumed
                    .commit_through(peer, page.start(), frame.end())
                    .unwrap(),
                CommitOutcome::Committed
            );
        }
        // A scoped inventory must filter before contacting the service. The
        // extra name is deliberately absent from the authenticated directory.
        let mut scoped = contacts.to_vec();
        scoped.push("outside-scope".into());
        HEAD_CALLS.set(0);
        let positions = resumed
            .scan_unread(
                &scoped,
                |peer| peer != "outside-scope",
                |peer, page| {
                    assert!(page.frames().is_empty());
                    (peer.to_owned(), page.start())
                },
            )
            .unwrap();
        assert_eq!(positions.len(), contacts.len());
        for (i, (peer, position)) in positions.iter().enumerate() {
            assert_eq!(peer, &contacts[i]);
            assert_eq!(*position, [5, 2].get(i).copied().unwrap_or(1));
        }
        assert_eq!(HEAD_CALLS.get(), 0);
        // An explicit read still uses the ordinary authenticated head.
        assert_eq!(resumed.unread_frames(&contacts[0]).unwrap().start(), 5);
        assert_eq!(HEAD_CALLS.replace(0), 1);
    }

    fn exercise_passive_watch(
        mailbox: &Arc<Mailbox>,
        resumed: MailboxReceiver,
        diagnostics: &Arc<telemetry::RetryDiagnostics>,
    ) {
        use std::time::Duration;

        let resumed = Arc::new(resumed);
        let manifest = std::env::var("NEXUS_A2A_SCAN_BUNDLES").unwrap();
        let bundles = std::fs::read_to_string(manifest).unwrap();
        let mut lines = bundles.lines();
        let slow = open_scan_mailbox(lines.next().unwrap());
        let other = open_scan_mailbox(lines.next().unwrap());
        let shutdown = crate::HookAbortSignal::new();
        let gate = crate::HookAbortSignal::new();
        let pause = gate.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let sink: Arc<RecordSink> = Arc::new(move |record| {
            let env = record.envelope();
            tx.send((env.from.clone(), env.body.clone())).unwrap();
            if env.body == "slow" {
                assert!(pause.wait_timeout(Duration::from_secs(30)));
            }
            true
        });
        let mut tails = std::collections::HashMap::new();
        let scan = |tails: &mut _| {
            discover_tails(
                &resumed,
                500,
                diagnostics,
                &shutdown,
                &sink,
                &shutdown,
                tails,
            )
        };
        let sends = [(&slow, "slow"), (&other, "independent")];
        for (i, (sender, body)) in sends.into_iter().enumerate() {
            // Write after scanning but before the wait RPC registers.
            let wait = scan(&mut tails);
            assert_eq!(HEAD_CALLS.get(), 0);
            assert_eq!(tails.len(), i);
            let peer = sender.self_id();
            sender.send(note(peer, mailbox.self_id(), body)).unwrap();
            assert!(wait.wait(&shutdown), "missed append from {peer}");
            drop(scan(&mut tails));
            assert_eq!(HEAD_CALLS.replace(0), 1);
            assert_eq!(tails.len(), i + 1);
            assert!(tails.contains_key(peer));
            let (name, actual) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            assert_eq!(name, peer);
            assert_eq!(actual, body);
        }
        gate.abort();
        wait_until("native tails drained", || {
            tails.values().all(std::thread::JoinHandle::is_finished)
        });
        let wait = scan(&mut tails);
        assert!(tails.is_empty());
        assert!(wait.0.is_some());
        assert!(rx.try_recv().is_err());
        drop(resumed);
        let reopened = mailbox.try_receive().unwrap().unwrap();
        for sender in [slow, other] {
            let page = reopened.unread_frames(sender.self_id()).unwrap();
            assert!(page.frames().is_empty());
        }
        record_test_progress(
            "VFS_IDLE_SCAN_OK contacts=130 scoped_heads=0 native_heads=0 appended_heads=1",
        );
        record_test_progress("VFS_NATIVE_WATCH_OK idle=130 workers=0 gap=1 independent=1 replay=0");
    }

    /// A message the consumer did not take must be re-delivered, not skipped.
    ///
    /// This is what makes the durable cursor mean anything above the poller. A
    /// consumer that only ENQUEUES — hands the envelope to a channel and
    /// returns — lets the cursor advance past messages still sitting in that
    /// queue, so a crash loses them silently with the sender already told
    /// "delivered". Returning `false` until it has actually taken the message
    /// keeps the cursor and the consumer in step.
    #[test]
    fn an_unaccepted_message_is_redelivered() {
        let ws = temp_workspace("reject-redeliver");
        let ws_path = std::path::PathBuf::from(&ws);
        let peer = local_mailbox(&ws, "peer");

        // Refuse the first delivery of each body, accept the second.
        let attempts: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let abort = crate::HookAbortSignal::new();
        let sink_attempts = Arc::clone(&attempts);
        let poller = spawn_local_poller(&ws_path, "me".to_string(), abort.clone(), move |m| {
            let mut log = sink_attempts.lock().unwrap();
            let first_time = !log.contains(&m.body);
            log.push(m.body.clone());
            !first_time
        });
        peer.send(note("peer", "me", "needs-two-tries"))
            .expect("send");
        wait_until("the refused message to come back", || {
            attempts.lock().unwrap().len() >= 2
        });
        abort.abort();
        poller.join().expect("poller joins");

        let log = attempts.lock().unwrap().clone();
        assert!(
            log.len() >= 2 && log.iter().all(|b| b == "needs-two-tries"),
            "the refused envelope must be offered again, got {log:?}"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// A restarted receiver must neither replay what it already handled nor
    /// lose what arrived while it was gone.
    ///
    /// Both halves in one test because they are the two ways to get this wrong
    /// and a fix for either alone reintroduces the other. Replaying is the #81
    /// re-reply storm; losing the offline message is the Win-Mac duet handoff,
    /// where the sender was told "delivered", the envelope sat durably in the
    /// transcript, and no later reader ever looked back.
    ///
    /// What makes the second run able to resume at all is WHERE the position
    /// lives: in the conversation, beside the transcript it describes. The
    /// node-local cursor file this replaced did not survive the agent being
    /// restarted anywhere else, and a position that can be lost is a position
    /// that replays.
    ///
    /// Note what is NOT asserted: that a first run skips history. It does not,
    /// and must not. A transcript is one pair's conversation, so what a
    /// first-run seek-to-tail would skip is the peer's opening message.
    #[test]
    fn a_restarted_receiver_resumes_instead_of_replaying() {
        let ws = temp_workspace("poller-resume");
        let ws_path = std::path::PathBuf::from(&ws);
        let peer = local_mailbox(&ws, "peer");

        peer.send(note("peer", "me", "first-1")).expect("send");
        peer.send(note("peer", "me", "first-2")).expect("send");

        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));

        let abort = crate::HookAbortSignal::new();
        let sink_seen = Arc::clone(&seen);
        let first = spawn_local_poller(&ws_path, "me".to_string(), abort.clone(), move |m| {
            sink_seen.lock().unwrap().push(m.body.clone());
            true
        });
        wait_until("the conversation this receiver has never read", || {
            seen.lock().unwrap().len() == 2
        });
        abort.abort();
        first.join().expect("first poller joins");

        // Arrives with nobody listening - must survive the gap.
        peer.send(note("peer", "me", "offline-1")).expect("send");

        let abort2 = crate::HookAbortSignal::new();
        let sink_seen = Arc::clone(&seen);
        let second = spawn_local_poller(&ws_path, "me".to_string(), abort2.clone(), move |m| {
            sink_seen.lock().unwrap().push(m.body.clone());
            true
        });
        wait_until("offline-1 after the restart", || {
            seen.lock().unwrap().len() == 3
        });
        abort2.abort();
        second.join().expect("second poller joins");

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "first-1".to_string(),
                "first-2".to_string(),
                "offline-1".to_string()
            ],
            "each message exactly once and in order: the second run must resume \
             where the first stopped, not replay what it already took"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Each JSONL line of a byte log is a frame. A commit moves the register
    /// over exactly the offered run, a repeated commit is a no-op success, and
    /// a commit from a stale start is refused without moving anything.
    #[test]
    fn byte_log_frames_commit_from_the_register_only() {
        let ws = temp_workspace("frames-commit");
        let peer = local_mailbox(&ws, "peer");
        let me = local_mailbox(&ws, "me");
        peer.send(note("peer", "me", "first")).unwrap();
        peer.send(note("peer", "me", "second")).unwrap();

        let unread = me.unread_frames("peer").unwrap();
        assert_eq!(unread.start(), 0);
        let frames = unread.frames();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].start(), 0);
        assert_eq!(frames[0].end(), frames[1].start());
        assert_eq!(frames[0].records()[0].envelope().body, "first");
        assert_eq!(frames[1].records()[0].envelope().body, "second");
        assert_eq!(
            me.read_position("peer").unwrap(),
            None,
            "offering moves nothing"
        );

        let first_end = frames[0].end();
        assert_eq!(
            me.commit_through("peer", 0, first_end).unwrap(),
            CommitOutcome::Committed
        );
        assert_eq!(me.read_position("peer").unwrap(), Some(first_end));
        assert_eq!(
            me.commit_through("peer", 0, first_end).unwrap(),
            CommitOutcome::Already
        );
        assert_eq!(
            me.commit_through("peer", 0, frames[1].end()).unwrap(),
            CommitOutcome::Refused(CommitRefusalReason::PositionMoved),
            "a run that starts before the register no longer applies"
        );
        assert_eq!(me.read_position("peer").unwrap(), Some(first_end));

        let resumed = me.unread_frames("peer").unwrap();
        assert_eq!(resumed.start(), first_end);
        assert_eq!(resumed.frames().len(), 1);
        assert_eq!(resumed.frames()[0].records()[0].envelope().body, "second");
        assert_eq!(
            resumed.frames()[0].records()[0].delivery_id(),
            frames[1].records()[0].delivery_id(),
            "a re-offered record keeps its delivery identity"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Our own writes and session-control frames are not offered, yet a commit
    /// to a later frame's end moves the register past them.
    #[test]
    fn skipped_frames_are_committed_past() {
        let ws = temp_workspace("frames-skipped");
        let peer = local_mailbox(&ws, "peer");
        let me = local_mailbox(&ws, "me");
        me.send(note("me", "peer", "my own write")).unwrap();
        let mut control = note("peer", "me", "control");
        control.kind = a2a::session::SESSION_KIND.to_string();
        peer.send(control).unwrap();
        peer.send(note("peer", "me", "for me")).unwrap();

        let unread = me.unread_frames("peer").unwrap();
        assert_eq!(unread.start(), 0);
        assert_eq!(unread.frames().len(), 1);
        let frame = &unread.frames()[0];
        assert_eq!(frame.records()[0].envelope().body, "for me");
        assert!(frame.start() > 0, "two skipped frames precede it");
        assert_eq!(
            me.commit_through("peer", unread.start(), frame.end())
                .unwrap(),
            CommitOutcome::Committed
        );
        assert!(me.unread_frames("peer").unwrap().frames().is_empty());
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// While another instance holds the conversation's reader, a commit is
    /// refused and the register stays where it was.
    #[test]
    fn a_commit_is_refused_while_another_reader_holds_the_seat() {
        let ws = temp_workspace("frames-lease");
        let peer = local_mailbox(&ws, "peer");
        let me = local_mailbox(&ws, "me");
        peer.send(note("peer", "me", "held")).unwrap();
        let end = me.unread_frames("peer").unwrap().frames()[0].end();

        let held = me.read_unread("peer").unwrap().expect("first claim");
        assert_eq!(
            me.commit_through("peer", 0, end).unwrap(),
            CommitOutcome::Refused(CommitRefusalReason::LeaseLost)
        );
        assert_eq!(
            me.read_position("peer").unwrap().unwrap_or(0),
            0,
            "the refused commit moved nothing"
        );
        drop(held);
        assert_eq!(
            me.commit_through("peer", 0, end).unwrap(),
            CommitOutcome::Committed,
            "the seat is free again once the other claim is released"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// A new mailbox over the same storage starts from the committed register.
    #[test]
    fn a_restarted_mailbox_offers_from_the_committed_register() {
        let ws = temp_workspace("frames-restart");
        let peer = local_mailbox(&ws, "peer");
        peer.send(note("peer", "me", "done")).unwrap();
        peer.send(note("peer", "me", "pending")).unwrap();
        let end = {
            let me = local_mailbox(&ws, "me");
            let end = me.unread_frames("peer").unwrap().frames()[0].end();
            assert_eq!(
                me.commit_through("peer", 0, end).unwrap(),
                CommitOutcome::Committed
            );
            end
        };
        let restarted = local_mailbox(&ws, "me");
        let unread = restarted.unread_frames("peer").unwrap();
        assert_eq!(unread.start(), end);
        assert_eq!(unread.frames().len(), 1);
        assert_eq!(unread.frames()[0].records()[0].envelope().body, "pending");
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn send_and_poll_local_jsonl() {
        let ws = temp_workspace("send-poll");
        let mb = local_mailbox(&ws, "team-lead");

        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "team-lead".to_string(),
            to: "worker".to_string(),
            body: "hello worker".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();

        let worker_mb = local_mailbox(&ws, "worker");
        let (msgs, _cursor) = worker_mb.poll_conversation("team-lead", 0, 0).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].from, "team-lead");
        assert_eq!(msgs[0].body, "hello worker");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn poll_filters_self_writes() {
        let ws = temp_workspace("self-filter");
        let mb = local_mailbox(&ws, "agent-a");

        // Both land in the SAME transcript — that is the point of a shared
        // conversation. Each side tells its own appends apart by `from`.
        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "agent-a".to_string(),
            to: "agent-b".to_string(),
            body: "self-write".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();
        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "agent-b".to_string(),
            to: "agent-b".to_string(),
            body: "from peer".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();

        let (msgs, _) = mb.poll_conversation("agent-b", 0, 0).unwrap();
        assert_eq!(msgs.len(), 1, "self-writes must be filtered");
        assert_eq!(msgs[0].body, "from peer");

        let _ = std::fs::remove_dir_all(&ws);
    }

    /// A job an agent schedules for itself is a write under its own name into
    /// its conversation with itself. It must arrive; nothing else of its own
    /// may echo back, including a scheduled message it sent someone else.
    #[test]
    fn a_scheduled_message_to_self_arrives_and_nothing_else_echoes() {
        let ws = temp_workspace("scheduled-self");
        let mb = local_mailbox(&ws, "agent-a");
        let scheduled = |to: &str, body: &str| MailboxEnvelope {
            kind: crate::agent_mailbox::kinds::SCHEDULED.to_string(),
            ..note("agent-a", to, body)
        };
        mb.send(scheduled("agent-a", "reminder for me")).unwrap();
        mb.send(note("agent-a", "agent-a", "plain note to self"))
            .unwrap();
        mb.send(scheduled("agent-b", "reminder for b")).unwrap();

        let (own, _) = mb.poll_conversation("agent-a", 0, 0).unwrap();
        let bodies: Vec<_> = own.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["reminder for me"]);
        let (with_b, _) = mb.poll_conversation("agent-b", 0, 0).unwrap();
        assert!(
            with_b.is_empty(),
            "a scheduled message to b is b's, not an echo"
        );

        let b = local_mailbox(&ws, "agent-b");
        let (for_b, _) = b.poll_conversation("agent-a", 0, 0).unwrap();
        assert_eq!(for_b.len(), 1);
        assert_eq!(for_b[0].body, "reminder for b");

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn read_all_returns_all_messages() {
        let ws = temp_workspace("read-all");
        let mb = local_mailbox(&ws, "coordinator");

        for i in 0..3 {
            mb.send(MailboxEnvelope {
                send_id: None,
                delivery: crate::turn_input::InputDelivery::Steer,
                from: format!("agent-{i}"),
                to: "worker".to_string(),
                body: format!("msg-{i}"),
                summary: None,
                timestamp: 0,
                color: None,
                kind: String::new(),
                request_id: None,
            })
            .unwrap();
        }

        let envs = mb.read_conversation("worker").unwrap();
        assert_eq!(envs.len(), 3);

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn list_recipients_local() {
        let ws = temp_workspace("list-recip");
        let mb = local_mailbox(&ws, "coordinator");

        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "coordinator".to_string(),
            to: "alpha".to_string(),
            body: "hi".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();
        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "coordinator".to_string(),
            to: "beta".to_string(),
            body: "hi".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();

        // The sender is in its own namespace — provisioning a conversation
        // gives BOTH sides a presence. Excluding self is the broadcast
        // caller's job, not this call's: "who is there" and "who should this
        // message go to" are different questions.
        let names = mb.list_recipients().unwrap();
        assert_eq!(names, vec!["alpha", "beta", "coordinator"]);

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn list_recipients_skips_non_agent_entries() {
        // A mount can expose infrastructure siblings under `/agents` (e.g. `raft`,
        // `sm` on a co-host topology). They are directories but never announced
        // presence, so they have no `conversations` child and must not be listed
        // as peers.
        let ws = temp_workspace("list-recip-shape");
        let mb = local_mailbox(&ws, "coordinator");
        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "coordinator".to_string(),
            to: "alpha".to_string(),
            body: "hi".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();

        // Plant a non-agent dir directly in the agents namespace, plus a stray
        // file — neither has a `conversations` child.
        let agents_dir = mb.convention.agents_dir();
        std::fs::create_dir_all(format!("{agents_dir}/raft")).unwrap();
        std::fs::create_dir_all(format!("{agents_dir}/sm")).unwrap();
        std::fs::write(format!("{agents_dir}/stray-file"), b"x").unwrap();

        let names = mb.list_recipients().unwrap();
        assert_eq!(
            names,
            vec!["alpha", "coordinator"],
            "only presence-announced agents are recipients; infra dirs are skipped"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(windows)]
    #[test]
    fn workspace_mailbox_accepts_verbatim_windows_root() {
        let root = std::env::temp_dir().join(format!("mailbox-verbatim-{}", std::process::id()));
        let verbatim = std::path::PathBuf::from(format!(r"\\?\{}", root.display()));
        let sender = Mailbox::workspace_local(&verbatim, "parent".to_string());
        let receiver = Mailbox::workspace_local(&verbatim, "worker".to_string());
        sender
            .send(note("parent", "worker", "follow-up"))
            .expect("a verbatim root must support creating chat-list paths");
        let unread = receiver
            .read_unread("parent")
            .expect("worker receives mail")
            .expect("reader available");
        assert_eq!(unread.messages().len(), 1);
        assert_eq!(unread.messages()[0].body, "follow-up");
        unread.acknowledge().unwrap();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn transcript_path_conventions() {
        let cid = a2a::conversation_id("me", "worker");

        // One shape, root-prefixed. Standalone: a host dir root.
        let local = InboxConvention::new("/workspace".to_string());
        assert_eq!(
            local.transcript_path("me", "worker"),
            format!("/workspace/conversations/{cid}/transcript")
        );

        // Nexus: empty root → daemon-absolute, exactly one leading slash.
        let nexus = InboxConvention::new(String::new());
        assert_eq!(
            nexus.transcript_path("me", "worker"),
            format!("/conversations/{cid}/transcript")
        );

        // A trailing slash on the root must not double up.
        let trailing = InboxConvention::new("/workspace/".to_string());
        assert_eq!(
            trailing.transcript_path("me", "worker"),
            format!("/workspace/conversations/{cid}/transcript")
        );

        // Order-free, which is what lets each side derive the shared transcript
        // from its own point of view without agreeing on who is "first".
        assert_eq!(
            nexus.transcript_path("worker", "me"),
            nexus.transcript_path("me", "worker")
        );

        // The chat list is keyed by the PEER, not the cid: a digest is one-way,
        // so a cid-named entry would say a conversation exists without saying
        // with whom, and the receiver could derive no transcript from it.
        assert_eq!(
            nexus.chat_list_path("me", "worker"),
            "/agents/me/conversations/worker"
        );
    }

    #[test]
    fn local_agent_name_prefers_configured_over_derived() {
        let ws = std::path::Path::new("/home/me/projects/app");
        assert_eq!(local_agent_name(Some("alice"), ws), "alice");
        assert_eq!(local_agent_name(Some("  bob  "), ws), "bob");
        // Empty / whitespace config falls through to derivation.
        assert_ne!(local_agent_name(Some("   "), ws), "");
    }

    #[test]
    fn local_agent_name_disambiguates_same_basename_folders() {
        let a = local_agent_name(None, std::path::Path::new("/home/me/x/app"));
        let b = local_agent_name(None, std::path::Path::new("/home/me/y/app"));
        assert!(a.starts_with("app-"), "keeps basename: {a}");
        assert!(b.starts_with("app-"), "keeps basename: {b}");
        assert_ne!(a, b, "same basename, different paths must not collide");
        // Deterministic: same path → same name.
        assert_eq!(
            a,
            local_agent_name(None, std::path::Path::new("/home/me/x/app"))
        );
    }

    #[test]
    fn strip_windows_verbatim_prefix_collapses_spellings() {
        // The fix itself: the normalized string is spelling-independent. Tested
        // directly (not through `local_agent_name`) so it is deterministic on
        // every platform — `Path::file_name` treats `\` as a separator only on
        // Windows, so the end-to-end name equality is asserted under cfg(windows).
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\me\proj\app"),
            r"C:\Users\me\proj\app",
            "\\\\?\\ prefix must be stripped to the plain spelling"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\app"),
            r"\\server\share\app",
            "\\\\?\\UNC\\ must fold back to the plain UNC spelling"
        );
        // A plain path is returned unchanged.
        assert_eq!(
            strip_windows_verbatim_prefix(r"C:\Users\me\proj\app"),
            r"C:\Users\me\proj\app"
        );
        assert_eq!(
            strip_windows_verbatim_prefix("/home/me/app"),
            "/home/me/app"
        );
    }

    #[cfg(windows)]
    #[test]
    fn agent_name_ignores_windows_verbatim_prefix() {
        let plain = local_agent_name(None, std::path::Path::new(r"C:\Users\me\proj\app"));
        let verbatim = local_agent_name(None, std::path::Path::new(r"\\?\C:\Users\me\proj\app"));
        assert_eq!(
            plain, verbatim,
            "\\\\?\\ and plain spellings must yield the same name"
        );
        let unc_plain = local_agent_name(None, std::path::Path::new(r"\\server\share\app"));
        let unc_verbatim =
            local_agent_name(None, std::path::Path::new(r"\\?\UNC\server\share\app"));
        assert_eq!(
            unc_plain, unc_verbatim,
            "UNC verbatim and plain must match too"
        );
    }

    #[test]
    fn spawn_local_poller_delivers_messages() {
        let ws = temp_workspace("local-poller");
        let (tx, rx) = std::sync::mpsc::channel::<MailboxEnvelope>();
        let abort = crate::HookAbortSignal::new();
        let abort_clone = abort.clone();

        let _handle = super::spawn_local_poller(
            &std::path::PathBuf::from(&ws),
            "team-lead".to_string(),
            abort_clone,
            move |msg| {
                let _ = tx.send(msg.clone());
                true
            },
        );

        // Deliberately NOT waiting for the receiver to be listening first. A
        // first read starts at the beginning of the conversation, so a message
        // that lands before the tail exists is still delivered once discovery
        // finds it — and a test that had to establish "listening" first could
        // not tell that apart from a seek-to-tail that silently drops it.
        //
        // Write a message from a sub-agent to team-lead.
        let mb = local_mailbox(&ws, "sub-agent-1");
        mb.send(MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "sub-agent-1".to_string(),
            to: "team-lead".to_string(),
            body: "task complete".to_string(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        })
        .unwrap();

        let msg = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        assert_eq!(msg.from, "sub-agent-1");
        assert_eq!(msg.body, "task complete");

        abort.abort();
        let _ = std::fs::remove_dir_all(&ws);
    }
}
