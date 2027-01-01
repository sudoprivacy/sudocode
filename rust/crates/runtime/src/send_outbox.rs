//! Sends whose delivery could not be confirmed, kept on this host until a
//! retry settles them.
//!
//! A framed append that times out can still commit, so its sender cannot tell
//! whether the peer has the message, and during the outage it cannot look. A
//! send queued here is retried with its original `send_id` once the link is
//! back. Legacy sends rely on receiver deduplication. A keyed send must keep
//! its exact request bytes through restarts and must never become an ordinary
//! append on rollback. Host-local files rather
//! than the mailbox backend, because the backend is what is unreachable.
//!
//! The background retrier backs off ([`QueuedSend::due`]), so a long outage
//! ends a send by its age rather than by its attempts.

use std::path::{Path, PathBuf};

use kernel::kernel::stream_delivery::{stream_ticket, ticket_tail};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::agent_mailbox::MailboxEnvelope;

/// Appends after which a queued send is abandoned, the original included.
/// The background schedule alone stays under it within [`MAX_AGE_SECS`]; it
/// bounds the retries a new send or a recovered read makes at once.
pub const MAX_ATTEMPTS: u32 = 50;
/// Age after which a queued send is abandoned.
pub const MAX_AGE_SECS: u64 = 24 * 60 * 60;
/// The longest the background retrier waits between two attempts of a send.
pub const MAX_RETRY_DELAY: std::time::Duration = std::time::Duration::from_hours(1);
/// Sends one agent may have queued at once.
pub const MAX_QUEUED: usize = 256;

/// The original request, kept even if a future envelope encoder changes.
/// Only a fresh send queued offline has a local reservation. It names the
/// same file before and after issuing the wire ID, never an alternate key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamRequest {
    pub(crate) path: String,
    pub(crate) frame: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reservation: Option<String>,
}

impl StreamRequest {
    pub(crate) fn reserve(mut self, envelope: &MailboxEnvelope) -> Result<Self, String> {
        let nonce = validate_id(envelope)?;
        uuid::Uuid::parse_str(nonce).map_err(|error| error.to_string())?;
        self.reservation = Some(nonce.to_owned());
        Ok(self)
    }

    pub(crate) fn needs_ticket(&self) -> bool {
        self.reservation.is_some()
    }

    pub(crate) fn issue(envelope: &mut MailboxEnvelope, tail: u64) -> Result<(), String> {
        let id = validate_id(envelope)?;
        let nonce = uuid::Uuid::parse_str(id).map_err(|error| error.to_string())?;
        envelope.send_id = Some(stream_ticket(tail, nonce.as_u128()));
        Ok(())
    }

    pub(crate) fn submit(
        &self,
        appender: &dyn crate::fs_backend::StreamAppender,
        envelope: &MailboxEnvelope,
    ) -> Result<u64, kernel::kernel::conditional_content::ConditionalContentError> {
        let id = envelope.send_id.as_deref().unwrap_or_default();
        appender.write_stream_once(&self.path, self.frame.as_bytes(), id.as_bytes())
    }

    pub(crate) fn new(path: &str, envelope: &MailboxEnvelope) -> Result<Self, String> {
        if envelope.send_id.as_deref().is_none_or(str::is_empty) {
            return Err("a keyed append requires a send id".into());
        }
        let frame = String::from_utf8(envelope.to_bytes()).map_err(|error| error.to_string())?;
        if frame.is_empty() {
            return Err("could not encode queued stream frame".into());
        }
        Ok(Self {
            path: path.to_owned(),
            frame,
            reservation: None,
        })
    }
}

// Exactly one payload. Old readers require "envelope", so they skip a
// stream_once record instead of resending it through their unkeyed writer.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    #[serde(skip_serializing_if = "Option::is_none")]
    envelope: Option<MailboxEnvelope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream_once: Option<StreamRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unresolved: Option<MailboxEnvelope>,
    attempts: u32,
    first_attempt_secs: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    queue_order: Option<u64>,
}

impl TryFrom<Record> for QueuedSend {
    type Error = String;

    fn try_from(record: Record) -> Result<Self, String> {
        let envelope = match (record.envelope, &record.stream_once, record.unresolved) {
            (None, None, Some(env)) if record.attempts == 0 => env,
            (Some(env), None, None) if record.attempts > 0 => env,
            (None, Some(request), None) => MailboxEnvelope::from_bytes(request.frame.as_bytes())
                .ok_or("invalid queued stream frame")?,
            _ => return Err("expected exactly one queued payload".into()),
        };
        let id = validate_id(&envelope)?;
        if let Some(nonce) = record
            .stream_once
            .as_ref()
            .and_then(|request| request.reservation.as_deref())
        {
            let reserved = uuid::Uuid::parse_str(nonce).map_err(|error| error.to_string())?;
            // A submitted offline request keeps the local name and carries
            // that same nonce in its wire ticket. Never sample a new tail.
            let matches = if record.attempts == 0 {
                nonce == id
            } else {
                ticket_tail(id.as_bytes())
                    .map_err(|error| error.to_string())?
                    .is_some_and(|tail| stream_ticket(tail, reserved.as_u128()) == id)
            };
            if !matches {
                return Err("inconsistent queued stream reservation".into());
            }
        }
        Ok(Self {
            envelope,
            stream_once: record.stream_once,
            attempts: record.attempts,
            first_attempt_secs: record.first_attempt_secs,
            queue_order: record.queue_order,
        })
    }
}

impl From<QueuedSend> for Record {
    fn from(send: QueuedSend) -> Self {
        Self {
            unresolved: (send.attempts == 0 && send.stream_once.is_none())
                .then(|| send.envelope.clone()),
            envelope: (send.attempts > 0 && send.stream_once.is_none()).then_some(send.envelope),
            stream_once: send.stream_once,
            attempts: send.attempts,
            first_attempt_secs: send.first_attempt_secs,
            queue_order: send.queue_order,
        }
    }
}

/// One send waiting for a retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Record", into = "Record")]
pub struct QueuedSend {
    pub envelope: MailboxEnvelope,
    pub stream_once: Option<StreamRequest>,
    /// Appends made for this send so far, the original included.
    /// Zero means no submission yet, including sends behind a stalled peer.
    pub attempts: u32,
    /// When the send started, in Unix seconds. Used only for retry timing.
    pub first_attempt_secs: u64,
    /// Local order among pending records. Absent on pre-upgrade records.
    pub queue_order: Option<u64>,
}

impl QueuedSend {
    #[must_use]
    pub fn send_id(&self) -> &str {
        self.stream_once
            .as_ref()
            .and_then(|request| request.reservation.as_deref())
            .or(self.envelope.send_id.as_deref())
            .unwrap_or_default()
    }

    fn same_request(&self, other: &Self) -> bool {
        self.first_attempt_secs == other.first_attempt_secs
            && self.queue_order == other.queue_order
            && self.envelope == other.envelope
            && self.stream_once == other.stream_once
            && (self.attempts == 0) == (other.attempts == 0)
    }

    fn sort_key(&self) -> (Option<u64>, u64, u64, &str) {
        (
            self.queue_order,
            self.first_attempt_secs,
            self.envelope.timestamp,
            self.send_id(),
        )
    }

    fn expired_outcome(&self) -> SendOutcome {
        if self.attempts > 0 && self.stream_once.is_some() {
            SendOutcome::Unknown
        } else {
            SendOutcome::Abandoned
        }
    }

    /// Whether this send has had all the attempts and time it gets.
    #[must_use]
    pub fn past_limits(&self, now_secs: u64) -> bool {
        self.attempts >= MAX_ATTEMPTS
            || now_secs.saturating_sub(self.first_attempt_secs) >= MAX_AGE_SECS
    }

    /// Whether the background retrier should take this send now: it is past
    /// its limits and only has to be settled, or its next attempt has fallen
    /// due. The first retry is due at once; the next `base` after the original
    /// append, then twice as far apart each time up to [`MAX_RETRY_DELAY`].
    /// Counted from the first attempt, so a restart or a second process keeps
    /// the same schedule. An attempt that wrote nothing is not counted and
    /// leaves the send due.
    #[must_use]
    pub fn due(&self, now_secs: u64, base: std::time::Duration) -> bool {
        // A persisted attempt count can exceed our limit. Settle it before
        // computing backoff so it cannot stall the entire retry pass.
        if self.past_limits(now_secs) {
            return true;
        }
        let mut gap = base.min(MAX_RETRY_DELAY);
        let mut next = std::time::Duration::ZERO;
        for _ in 1..self.attempts {
            next = next.saturating_add(gap);
            gap = gap.saturating_mul(2).min(MAX_RETRY_DELAY);
        }
        now_secs.saturating_sub(self.first_attempt_secs) >= next.as_secs()
    }
}

/// How a queued send ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SendOutcome {
    Delivered,
    Abandoned,
    /// Retries stopped without authoritative evidence of delivery or refusal.
    Unknown,
}

/// A queued send that has ended, kept until it is reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettledSend {
    pub to: String,
    pub send_id: String,
    pub outcome: SendOutcome,
    pub attempts: u32,
}

// A terminal report first replaces the pending record at its original path.
// Moving it to settled/ is housekeeping. A crash between those renames must
// leave a report, never another opportunity to send.
#[derive(Deserialize)]
#[serde(untagged)]
enum QueueFile {
    Pending(Box<QueuedSend>),
    Settled(SettledSend),
}

impl std::fmt::Display for SettledSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            to,
            send_id,
            attempts,
            ..
        } = self;
        match self.outcome {
            // Found before any retry: the original append committed late.
            SendOutcome::Delivered if *attempts == 1 => write!(
                f,
                "Earlier queued send {send_id} to {to}: delivered, its original attempt landed"
            ),
            SendOutcome::Delivered => write!(
                f,
                "Earlier queued send {send_id} to {to}: delivered after retry ({attempts} attempts)"
            ),
            SendOutcome::Unknown => write!(
                f,
                "Earlier queued send {send_id} to {to}: delivery unknown after {attempts} attempts. Check delivery before any new send."
            ),
            SendOutcome::Abandoned => write!(
                f,
                "Earlier queued send {send_id} to {to}: abandoned after {attempts} attempts — \
                 resend if still needed"
            ),
        }
    }
}

/// One agent's queued sends, `<dir>/<send_id>.json`, and the ones that have
/// ended and are not reported yet, `<dir>/settled/<send_id>.json`.
#[derive(Debug, Clone)]
pub struct SendOutbox {
    dir: PathBuf,
}

impl SendOutbox {
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// `agent`'s outbox under a config home, beside the same-machine pair root
    /// ([`crate::mailbox::local_pair_root_in`]). `namespace` names where the
    /// agent's conversations live, so a workspace mailbox and a node mailbox
    /// that share an agent name never retry each other's sends.
    #[must_use]
    pub fn in_config_home(config_home: &Path, namespace: &str, agent: &str) -> Self {
        use sha2::{Digest, Sha256};
        use std::fmt::Write as _;
        let digest = Sha256::digest(namespace.as_bytes());
        let key = digest[..8].iter().fold(String::new(), |mut key, byte| {
            let _ = write!(key, "{byte:02x}");
            key
        });
        Self::new(config_home.join("a2a-outbox").join(key).join(agent))
    }

    /// Queue `envelope` for retry. A send already queued keeps its record.
    ///
    /// # Errors
    /// The envelope's `send_id` cannot name a file, the outbox already holds
    /// [`MAX_QUEUED`] sends, or the record cannot be written.
    pub fn queue(&self, envelope: &MailboxEnvelope) -> Result<(), String> {
        self.enqueue(envelope, None, 1)
    }

    /// Reconcile one submitted legacy head after an offline pair restore.
    /// Use only the frozen writer's outbox and its isolated destination.
    /// Returns the settled ID, or None when no head can be confirmed. Never
    /// submits a request, advances a reader or skips an unresolved predecessor.
    ///
    /// # Errors
    /// Invalid identity, conflicting bytes, or unreadable evidence. Leave
    /// the destination offline and retain the original queue for recovery.
    pub fn reconcile_restored(
        &self,
        writer: &crate::KernelFsBackend<kernel::kernel::Kernel>,
        peer: &str,
    ) -> Result<Option<String>, String> {
        let Some(entry) = self.list()?.into_iter().find(|e| e.envelope.to == peer) else {
            return Ok(None);
        };
        if entry.stream_once.is_some() || entry.attempts == 0 {
            return Ok(None);
        }
        let env = &entry.envelope;
        let id = entry.send_id();
        let ticket = ticket_tail(id.as_bytes()).map_err(|e| e.to_string())?;
        if ticket.is_some() || !a2a::is_peer_message(&env.from, peer, &env.kind, &env.body) {
            return Err("expected an ordinary legacy send".into());
        }
        let path = crate::mailbox::InboxConvention::new("").transcript_path(&env.from, peer);
        let Some(frame) = writer
            .restored_peer_frame(&env.from, &path, id.as_bytes())
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if frame.is_empty() || frame != env.to_bytes() {
            return Err("restored receipt names different message bytes".into());
        }
        // No queue lock spans a kernel call. Only the original request
        // can be retired, through the same terminal report as a live retry.
        self.settle_attempt(&entry, SendOutcome::Delivered, false)
            .map(|settled| settled.map(|_| id.to_owned()))
    }

    /// Bind a previously unresolved request before any writer can see it.
    /// Old outbox entries always had at least one attempt.
    pub(crate) fn bind(
        &self,
        entry: &mut QueuedSend,
        request: Option<StreamRequest>,
        tail: Option<u64>,
    ) -> Result<(), String> {
        if entry.attempts != 0 {
            return Err("cannot rebind a submitted request".into());
        }
        if entry.stream_once.is_some() && entry.stream_once != request {
            return Err("cannot replace a pending stream request".into());
        }
        let path = self.entry_path(validate_id(&entry.envelope)?);
        // Two processes can observe the same offline item at different
        // tails. Serialize the compare-and-replace across those processes.
        // This host-local lock is never held during a network operation.
        let _guard = self.lock_queue()?;
        if read_json::<QueuedSend>(&path)? != *entry {
            return Err("pending send changed before binding".into());
        }
        entry.stream_once = request;
        if let Some(pending) = entry.stream_once.as_mut().filter(|r| r.needs_ticket()) {
            let tail = tail.ok_or("missing stream observation")?;
            StreamRequest::issue(&mut entry.envelope, tail)?;
            pending.frame = StreamRequest::new(&pending.path, &entry.envelope)?.frame;
        } else if tail.is_some() {
            return Err("cannot issue a ticket for an existing send id".into());
        }
        entry.attempts = 1;
        write_json(&path, entry)
    }

    fn lock_queue(&self) -> Result<std::fs::File, String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let file = std::fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(".outbox-lock"))
            .map_err(|e| e.to_string())?;
        file.lock().map_err(|e| e.to_string())?;
        Ok(file)
    }

    // Called under lock_queue after an RPC. Other owners of the same local
    // profile may have retried, retired or replaced this request meanwhile.
    fn current(&self, entry: &QueuedSend) -> Result<Option<QueuedSend>, String> {
        validate_id(&entry.envelope)?;
        let path = self.entry_path(entry.send_id());
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(None);
        }
        match read_json::<QueueFile>(&path)? {
            QueueFile::Pending(saved) if saved.same_request(entry) => Ok(Some(*saved)),
            _ => Ok(None),
        }
    }

    pub(crate) fn enqueue(
        &self,
        envelope: &MailboxEnvelope,
        stream_once: Option<StreamRequest>,
        attempts: u32,
    ) -> Result<(), String> {
        validate_id(envelope)?;
        let _guard = self.lock_queue()?;
        self.insert(&self.pending()?, envelope, stream_once, attempts)
    }

    /// Check the legacy fast path without creating a queue on an idle host.
    pub(crate) fn defer_legacy(&self, envelope: &MailboxEnvelope) -> Result<bool, String> {
        if !self.dir.try_exists().map_err(|e| e.to_string())? {
            return Ok(false);
        }
        let _guard = self.lock_queue()?;
        let pending = self.pending()?;
        if !pending.iter().any(|p| p.envelope.to == envelope.to) {
            return Ok(false);
        }
        self.insert(&pending, envelope, None, 0)?;
        Ok(true)
    }

    /// Admit the first RPC only if no earlier send to this peer remains.
    /// A waiting send reserves its nonce and samples the tail again at the
    /// head, so time spent waiting cannot age an unused wire ticket.
    pub(crate) fn begin_stream(
        &self,
        envelope: &mut MailboxEnvelope,
        path: &str,
        tail: Option<u64>,
    ) -> Result<Option<StreamRequest>, String> {
        let _guard = self.lock_queue()?;
        let pending = self.pending()?;
        let wait = pending.iter().any(|p| p.envelope.to == envelope.to);
        if let Some(offset) = tail.filter(|_| !wait) {
            StreamRequest::issue(envelope, offset)?;
        }
        let mut request = StreamRequest::new(path, envelope)?;
        if wait && tail.is_some() {
            request = request.reserve(envelope)?;
        }
        self.insert(&pending, envelope, Some(request.clone()), u32::from(!wait))?;
        Ok((!wait).then_some(request))
    }

    // Called with the same lock that protects the pending snapshot. The
    // order only needs to outlive outstanding work, never a drained queue.
    fn insert(
        &self,
        pending: &[QueuedSend],
        envelope: &MailboxEnvelope,
        stream_once: Option<StreamRequest>,
        attempts: u32,
    ) -> Result<(), String> {
        let send_id = validate_id(envelope)?;
        let path = self.entry_path(send_id);
        if self
            .settled_path(send_id)
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err(format!("a result for send {send_id} awaits collection"));
        }
        if path.try_exists().map_err(|error| error.to_string())? {
            let old = read_json::<QueuedSend>(&path)?;
            if old.envelope != *envelope || old.stream_once != stream_once {
                return Err(format!(
                    "different request already queued for send {send_id}"
                ));
            }
            return Ok(());
        }
        let queued = pending.len();
        if queued >= MAX_QUEUED {
            return Err(format!(
                "the outbox at {} already holds {queued} unsent messages, its limit",
                self.dir.display()
            ));
        }
        let order = pending
            .iter()
            .filter_map(|entry| entry.queue_order)
            .max()
            .unwrap_or_default()
            .checked_add(1)
            .ok_or("outbox sequence exhausted")?;
        write_json(
            &path,
            &QueuedSend {
                envelope: envelope.clone(),
                stream_once,
                attempts,
                first_attempt_secs: crate::agent_mailbox::now_secs(),
                queue_order: Some(order),
            },
        )
    }

    /// Immediately resolved submissions have no deferred outcome to report.
    pub(crate) fn finish(&self, id: &str, request: &StreamRequest) -> Result<(), String> {
        let _guard = self.lock_queue()?;
        let path = self.entry_path(id);
        if !path.try_exists().map_err(|e| e.to_string())? {
            return Ok(());
        }
        if read_json::<QueuedSend>(&path)?.stream_once.as_ref() != Some(request) {
            return Err("queued request changed before retirement".into());
        }
        remove_pending(&path)
    }

    /// Every queued send, oldest first. A missing outbox is an empty one, so
    /// an idle local mailbox never creates queue files just to check.
    ///
    /// # Errors
    /// The outbox cannot be locked or a pending record cannot be identified.
    pub fn list(&self) -> Result<Vec<QueuedSend>, String> {
        if !self.dir.try_exists().map_err(|e| e.to_string())? {
            return Ok(Vec::new());
        }
        let _guard = self.lock_queue()?;
        self.pending()
    }

    // Take one consistent view across sessions. A partial directory scan
    // must never admit a follower while its predecessor is being replaced.
    fn pending(&self) -> Result<Vec<QueuedSend>, String> {
        let mut queued = Vec::new();
        for path in json_files(&self.dir)? {
            match read_json::<QueueFile>(&path) {
                Ok(QueueFile::Pending(entry)) if self.entry_path(entry.send_id()) == path => {
                    queued.push(*entry);
                }
                Ok(QueueFile::Settled(report)) if self.entry_path(&report.send_id) == path => {}
                Ok(_) => {
                    return Err(format!(
                        "queued send filename and id differ: {}",
                        path.display()
                    ))
                }
                Err(error) => return Err(format!("read queued send {}: {error}", path.display())),
            }
        }
        // Retain the old tie-break only within the unnumbered legacy prefix.
        queued.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        let mut previous = 0;
        for order in queued.iter().filter_map(|entry| entry.queue_order) {
            if order <= previous {
                return Err("invalid or duplicate outbox sequence".into());
            }
            previous = order;
        }
        Ok(queued)
    }

    /// Record one more failed attempt for `entry`, abandoning it once it is
    /// past its limits. Returns whether it was abandoned.
    ///
    /// # Errors
    /// The record cannot be written.
    pub fn bump(&self, entry: &QueuedSend, now_secs: u64) -> Result<bool, String> {
        let _guard = self.lock_queue()?;
        if self.current(entry)?.as_ref() != Some(entry) {
            return Ok(false);
        }
        let bumped = QueuedSend {
            attempts: entry.attempts.saturating_add(1),
            ..entry.clone()
        };
        if bumped.past_limits(now_secs) {
            self.record(&bumped, bumped.expired_outcome())?;
            return Ok(true);
        }
        write_json(&self.entry_path(bumped.send_id()), &bumped)?;
        Ok(false)
    }

    pub(crate) fn expire(&self, entry: &QueuedSend) -> Result<(), String> {
        self.settle(entry, entry.expired_outcome())
    }

    /// End `entry` with `outcome` after its `attempts`: record the outcome for
    /// reporting, then take the send off the queue.
    ///
    /// # Errors
    /// Either file operation fails.
    pub fn settle(&self, entry: &QueuedSend, outcome: SendOutcome) -> Result<(), String> {
        self.settle_attempt(entry, outcome, false).map(|_| ())
    }

    pub(crate) fn settle_attempt(
        &self,
        entry: &QueuedSend,
        outcome: SendOutcome,
        retried: bool,
    ) -> Result<Option<u32>, String> {
        let _guard = self.lock_queue()?;
        let Some(mut saved) = self.current(entry)? else {
            return Ok(None);
        };
        // A matching receipt is conclusive even if another caller has since
        // recorded a timeout. A stale failure cannot end a newer attempt.
        if saved.attempts != entry.attempts && outcome != SendOutcome::Delivered {
            return Ok(None);
        }
        saved.attempts = saved.attempts.saturating_add(u32::from(retried));
        self.record(&saved, outcome)?;
        Ok(Some(saved.attempts))
    }

    fn record(&self, entry: &QueuedSend, outcome: SendOutcome) -> Result<(), String> {
        let settled = SettledSend {
            to: entry.envelope.to.clone(),
            send_id: entry.send_id().to_string(),
            outcome,
            attempts: entry.attempts,
        };
        let path = self.entry_path(entry.send_id());
        let archive = self.settled_path(entry.send_id());
        write_json(&path, &settled)?;
        if let Err(error) = std::fs::create_dir_all(self.settled_dir())
            .and_then(|()| std::fs::rename(&path, archive))
        {
            tracing::warn!(%error, "settled send remains at its original path");
        }
        Ok(())
    }

    /// The settled sends not reported yet, each returned once.
    #[must_use]
    pub fn take_settled(&self) -> Vec<SettledSend> {
        if !self.dir.exists() {
            return Vec::new();
        }
        let _guard = match self.lock_queue() {
            Ok(guard) => guard,
            Err(error) => {
                tracing::warn!(%error, "cannot lock settled sends");
                return Vec::new();
            }
        };
        let mut settled = Vec::new();
        for dir in [self.settled_dir(), self.dir.clone()] {
            let paths = json_files(&dir).unwrap_or_else(|error| {
                tracing::warn!(%error, "settled sends unreadable");
                Vec::new()
            });
            for path in paths {
                // Pending records start with a payload key. Strict report
                // decoding stops at that key, before buffering the payload.
                let report = std::fs::File::open(&path)
                    .map(std::io::BufReader::new)
                    .and_then(|reader| {
                        serde_json::from_reader::<_, SettledSend>(reader)
                            .map_err(std::io::Error::other)
                    });
                let Ok(report) = report else {
                    if dir != self.dir {
                        tracing::warn!(path = %path.display(), "unreadable send report retained");
                    }
                    continue;
                };
                if path != dir.join(format!("{}.json", report.send_id)) {
                    tracing::warn!(path = %path.display(), "misnamed send report retained");
                    continue;
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => settled.push(report),
                    Err(error) => tracing::warn!(%error, "settled send not cleared"),
                }
            }
        }
        settled.sort_by(|a, b| (&a.to, &a.send_id).cmp(&(&b.to, &b.send_id)));
        settled
    }

    fn entry_path(&self, send_id: &str) -> PathBuf {
        self.dir.join(format!("{send_id}.json"))
    }

    fn settled_dir(&self) -> PathBuf {
        self.dir.join("settled")
    }

    fn settled_path(&self, send_id: &str) -> PathBuf {
        self.settled_dir().join(format!("{send_id}.json"))
    }
}

/// The `.json` files directly in `dir`; none when it does not exist.
fn json_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("list {}: {error}", dir.display())),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("list {}: {error}", dir.display()))?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        // Ignoring an unreadable predecessor can admit a later send first.
        let kind = entry
            .file_type()
            .map_err(|error| format!("inspect {}: {error}", path.display()))?;
        if !kind.is_file() {
            return Err(format!(
                "expected a regular outbox file: {}",
                path.display()
            ));
        }
        files.push(path);
    }
    Ok(files)
}

fn remove_pending(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove queued send {}: {error}", path.display())),
    }
}

fn validate_id(envelope: &MailboxEnvelope) -> Result<&str, String> {
    let id = envelope.send_id.as_deref().unwrap_or_default();
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!("send id {id:?} cannot name a queued send"));
    }
    Ok(id)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

/// Written beside its final name and renamed into place, so a crash leaves the
/// old record or the new one, never half of one.
fn write_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let failed = |error: &dyn std::fmt::Display| format!("write {}: {error}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| failed(&error))?;
    }
    let bytes = serde_json::to_vec(value).map_err(|error| failed(&error))?;
    let staged = path.with_extension("json.tmp");
    let mut file = std::fs::File::create(&staged).map_err(|error| failed(&error))?;
    std::io::Write::write_all(&mut file, &bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| failed(&error))?;
    drop(file);
    std::fs::rename(&staged, path).map_err(|error| failed(&error))
}
