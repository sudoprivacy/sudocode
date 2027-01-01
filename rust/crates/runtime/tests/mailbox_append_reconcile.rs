//! A framed append that returns an error may still have committed. `send`
//! looks for the exact envelope in the conversation before it reports, queues
//! a send it cannot confirm, and a retry of it reaches the receiver once. A
//! send stopped before its append was never written, and is queued the same.
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use kernel::kernel::conditional_content::ConditionalContentError;
use kernel::kernel::Kernel;
use runtime::agent_mailbox::MailboxEnvelope;
use runtime::fs_backend::{FsDirEntry, FsMetadata, StreamAppender};
use runtime::mailbox::{InboxConvention, Mailbox};
use runtime::send_outbox::{
    QueuedSend, SendOutbox, SendOutcome, SettledSend, MAX_AGE_SECS, MAX_ATTEMPTS,
};
use runtime::{FsBackend, KernelFsBackend};

#[path = "common/lease_fault.rs"]
#[expect(
    dead_code,
    reason = "Only the seat-renewal fault is used here; the rest is exercised by mailbox_nexus_live, receiver_retry_diagnostics and receiver_single_lease, which share this fixture."
)]
mod lease_fault;

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    /// The frame is written, then the caller is told the append timed out.
    CommitThenTimeOut,
    /// A live receiver passes the new frame before the sender gets its error.
    ConsumeThenTimeOut,
    /// Nothing is written and the append times out.
    TimeOut,
    /// The append is refused outright.
    Refuse,
    /// The replica no longer retains the original receipt.
    Expired,
    /// Nothing is written, and the backend says so.
    NotCommitted,
}

/// What a send does before its append.
#[derive(Clone, Copy, PartialEq)]
enum Step {
    /// Creating the conversation: its chat-list entries and transcript.
    Provision,
    /// Asking whether the transcript is a stream.
    Classify,
}

#[derive(PartialEq, Debug)]
struct Request {
    path: String,
    frame: Vec<u8>,
    id: Vec<u8>,
}

struct DelayedReply {
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<ConditionalContentError>,
}

struct Faulty {
    keyed: AtomicBool,
    delayed: Mutex<Option<DelayedReply>>,
    committed: AtomicBool,
    submitted: Mutex<Vec<Request>>,
    ordinary_appends: AtomicUsize,
    inner: Arc<dyn FsBackend>,
    fault: Mutex<Fault>,
    /// This step fails with this kind, as a replica that is behind or a node
    /// that is restarting would fail it.
    before_append: Mutex<Option<(Step, io::ErrorKind)>>,
    /// Cleared, the backend answers as one that keeps append logs as plain
    /// files.
    frames: AtomicBool,
    unreadable: AtomicBool,
    /// Every read returns one more frame from another sender: a stream that
    /// keeps growing for as long as anyone reads it.
    growing: AtomicBool,
    tail_reads: AtomicUsize,
    /// Holds each mailbox's queued sends, so no test writes under the real
    /// config home.
    outboxes: tempfile::TempDir,
}

impl Faulty {
    fn set(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    fn fail_before_append(&self, failure: Option<(Step, io::ErrorKind)>) {
        *self.before_append.lock().unwrap() = failure;
    }

    fn stopped_at(&self, step: Step) -> io::Result<()> {
        match *self.before_append.lock().unwrap() {
            Some((failing, kind)) if failing == step => Err(io::Error::new(
                kind,
                "this node has not applied its own writes yet",
            )),
            _ => Ok(()),
        }
    }

    fn outbox(&self, agent: &str) -> SendOutbox {
        SendOutbox::new(self.outboxes.path().join(agent))
    }

    fn advance_alice_reader(&self) {
        let reader = Mailbox::new(
            Arc::clone(&self.inner),
            "alice".into(),
            InboxConvention::new("/workspace/mail"),
        )
        .with_outbox(self.outbox("alice"));
        reader
            .read_unread("bob")
            .unwrap()
            .unwrap()
            .acknowledge()
            .unwrap();
        assert!(reader.read_position("bob").unwrap().unwrap() > 0);
    }
}

// One real kernel append and a lost reply. The second call must present
// exactly the original wire request before this fixture returns offset zero.
// The VFS transport suite exercises real server deduplication separately.
impl StreamAppender for Faulty {
    fn observed_tail(&self, path: &str) -> io::Result<u64> {
        self.stopped_at(Step::Classify)?;
        Ok(self.stat(path)?.len)
    }

    fn write_stream_once(
        &self,
        path: &str,
        data: &[u8],
        id: &[u8],
    ) -> Result<u64, ConditionalContentError> {
        // Fault injection starts *after* the handoff boundary. A hard exit
        // here must already leave the exact submitted frame recoverable.
        let saved = self.outbox("alice").list().unwrap();
        assert!(saved.iter().any(|entry| {
            entry.attempts > 0
                && entry.envelope.send_id.as_deref().map(str::as_bytes) == Some(id)
                && entry.envelope.to_bytes() == data
        }));
        let mut calls = self.submitted.lock().unwrap();
        let request = Request {
            path: path.to_owned(),
            frame: data.to_vec(),
            id: id.to_vec(),
        };
        if calls.first().is_some_and(|first| first != &request) {
            return Err(ConditionalContentError::Failed(
                kernel::kernel::KernelError::BackendError("payload changed".into()),
            ));
        }
        calls.push(request);
        let delayed = self.delayed.lock().unwrap().take();
        if let Some(reply) = delayed {
            drop(calls);
            reply.entered.send(()).unwrap();
            return Err(reply.release.recv_timeout(Duration::from_secs(20)).unwrap());
        }
        match *self.fault.lock().unwrap() {
            Fault::Refuse => Err(ConditionalContentError::Unsupported),
            Fault::Expired => Err(ConditionalContentError::Failed(
                kernel::kernel::KernelError::StreamReceiptExpired,
            )),
            Fault::CommitThenTimeOut => {
                assert_eq!(calls.len(), 1);
                self.inner.append(path, data).unwrap();
                self.committed.store(true, Ordering::SeqCst);
                Err(ConditionalContentError::Unknown("reply lost".into()))
            }
            Fault::TimeOut => Err(ConditionalContentError::Unknown("deadline".into())),
            Fault::None => {
                if !self.committed.load(Ordering::SeqCst) {
                    self.inner.append(path, data).unwrap();
                    self.committed.store(true, Ordering::SeqCst);
                }
                Ok(0)
            }
            Fault::NotCommitted | Fault::ConsumeThenTimeOut => {
                unreachable!("only used for legacy append")
            }
        }
    }
}

impl FsBackend for Faulty {
    fn stream_appender(&self) -> Option<&dyn StreamAppender> {
        self.keyed.load(Ordering::SeqCst).then_some(self)
    }
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.inner.read(path)
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.inner.write(path, data)
    }
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.ordinary_appends.fetch_add(1, Ordering::SeqCst);
        let timed_out =
            || io::Error::new(io::ErrorKind::TimedOut, "append did not commit: deadline");
        let fault = *self.fault.lock().unwrap();
        match fault {
            Fault::None => self.inner.append(path, data),
            Fault::CommitThenTimeOut | Fault::ConsumeThenTimeOut => {
                self.inner.append(path, data)?;
                if fault == Fault::ConsumeThenTimeOut {
                    self.advance_alice_reader();
                }
                Err(timed_out())
            }
            Fault::TimeOut => Err(timed_out()),
            Fault::Refuse => Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused")),
            Fault::Expired => panic!("a retired request must never reach ordinary append"),
            Fault::NotCommitted => Err(nexus_vfs_client::MutationOutcome::NotCommitted.error(
                io::ErrorKind::Other,
                "the append stopped before its frame was sent",
            )),
        }
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        self.inner.delete(path)
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        self.inner.stat(path)
    }
    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        self.inner.readdir(path)
    }
    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        self.stopped_at(Step::Provision)?;
        self.inner.create_dir_all(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn canonicalize(&self, path: &str) -> io::Result<String> {
        self.inner.canonicalize(path)
    }
    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        self.inner.symlink_metadata(path)
    }
    fn create_append_log(&self, path: &str, retention: u64) -> io::Result<()> {
        self.inner.create_append_log(path, retention)
    }
    fn is_append_stream(&self, path: &str) -> io::Result<bool> {
        self.stopped_at(Step::Classify)?;
        self.inner.is_append_stream(path)
    }
    fn frames_append_logs(&self) -> bool {
        self.frames.load(Ordering::SeqCst) && self.inner.frames_append_logs()
    }
    fn link(&self, alias: &str, target: &str) -> io::Result<()> {
        self.inner.link(alias, target)
    }
    fn read_link(&self, alias: &str) -> io::Result<String> {
        self.inner.read_link(alias)
    }
    fn tail_read(
        &self,
        path: &str,
        cursor: u64,
        block_ms: u64,
    ) -> io::Result<(Vec<u8>, u64, bool)> {
        self.tail_reads.fetch_add(1, Ordering::SeqCst);
        if self.unreadable.load(Ordering::SeqCst) {
            return Err(io::Error::other("link down"));
        }
        if self.growing.load(Ordering::SeqCst) {
            let mut other = message("someone else's words", 1);
            other.from = "carol".into();
            other.send_id = Some(format!("carol-{cursor}"));
            let frame = other.to_bytes();
            let next = cursor + frame.len() as u64;
            return Ok((frame, next, false));
        }
        self.inner.tail_read(path, cursor, block_ms)
    }
}

/// `alice`'s mailbox over a faulty backend, and `bob`'s over the same store
/// without faults, with their conversation already a stream.
fn pair() -> (Mailbox, Mailbox, Arc<Faulty>) {
    let kernel = Arc::new(Kernel::new());
    kernel.vfs_router_arc().add_mount(
        "/",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    let fs: Arc<dyn FsBackend> = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(&kernel),
        &kernel::core::agents::registry::AgentDescriptor {
            name: "alice".into(),
            owner_id: "test-owner".into(),
            zone_id: "root".into(),
            ..Default::default()
        },
        "/workspace",
    ));
    let faulty = Arc::new(Faulty {
        keyed: AtomicBool::new(false),
        delayed: Mutex::new(None),
        committed: AtomicBool::new(false),
        submitted: Mutex::new(Vec::new()),
        ordinary_appends: AtomicUsize::new(0),
        inner: Arc::clone(&fs),
        fault: Mutex::new(Fault::None),
        before_append: Mutex::new(None),
        frames: AtomicBool::new(true),
        unreadable: AtomicBool::new(false),
        growing: AtomicBool::new(false),
        tail_reads: AtomicUsize::new(0),
        outboxes: tempfile::tempdir().unwrap(),
    });
    let root = "/workspace/mail".to_string();
    let alice = Mailbox::new(
        Arc::clone(&faulty) as Arc<dyn FsBackend>,
        "alice".into(),
        InboxConvention::new(root.clone()),
    )
    .with_outbox(faulty.outbox("alice"));
    let bob = Mailbox::new(fs, "bob".into(), InboxConvention::new(root))
        .with_outbox(faulty.outbox("bob"));
    let transcript = alice.transcript_path("bob");
    let parent = std::path::Path::new(&transcript).parent().unwrap();
    faulty.create_dir_all(parent.to_str().unwrap()).unwrap();
    kernel.create_stream(&transcript, 1 << 20).unwrap();
    assert!(faulty.is_append_stream(&transcript).unwrap());
    (alice, bob, faulty)
}

fn message(body: &str, timestamp: u64) -> MailboxEnvelope {
    MailboxEnvelope {
        send_id: None,
        delivery: runtime::turn_input::InputDelivery::Queue,
        from: "alice".into(),
        to: "bob".into(),
        body: body.into(),
        summary: None,
        timestamp,
        color: None,
        kind: "message".into(),
        request_id: None,
    }
}

fn bodies(bob: &Mailbox) -> Vec<String> {
    bob.read_conversation("alice")
        .unwrap()
        .into_iter()
        .map(|envelope| envelope.body)
        .collect()
}

/// Run `bob`'s receiver until it has handed over `last`, then stop it and
/// return every body it handed over, in order.
fn receive_through(bob: Mailbox, last: &str) -> Vec<String> {
    let delivered = Arc::new(Mutex::new(Vec::new()));
    let abort = runtime::HookAbortSignal::new();
    let sink = Arc::clone(&delivered);
    let receiver = runtime::mailbox::spawn_inbox_record_poller(
        Arc::new(bob),
        100,
        "reconcile-test",
        abort.clone(),
        move |record| {
            sink.lock().unwrap().push(record.envelope().body.clone());
            true
        },
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while delivered.lock().unwrap().last().map(String::as_str) != Some(last) {
        assert!(
            Instant::now() < deadline,
            "the receiver never handed over {last:?}: {:?}",
            delivered.lock().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    abort.abort();
    receiver.join().unwrap();
    let bodies = delivered.lock().unwrap().clone();
    bodies
}

#[test]
fn local_second_index_failure_recovers_from_the_other_end_without_losing_frames() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let alice = Mailbox::workspace_local(root, "alice".into());
    let bob = Mailbox::workspace_local(root, "bob".into());
    let blocked = root.join("agents/bob");
    std::fs::create_dir_all(root.join("agents")).unwrap();
    std::fs::write(&blocked, b"busy").unwrap();
    let transcript = alice.transcript_path("bob");
    assert_eq!(transcript, bob.transcript_path("alice"));
    let error = alice.send(message("interrupted", 100)).unwrap_err();
    assert!(error.contains("create chat list"), "{error}");
    assert!(std::fs::symlink_metadata(root.join("agents/alice/conversations/bob")).is_ok());
    assert!(!std::path::Path::new(&transcript).try_exists().unwrap());

    std::fs::rename(blocked, root.join("held")).unwrap();
    let mut first = message("from bob", 101);
    first.from = "bob".into();
    first.to = "alice".into();
    bob.send(first).unwrap();
    assert_eq!(alice.list_conversations().unwrap(), ["bob"]);
    assert_eq!(bob.list_conversations().unwrap(), ["alice"]);
    alice.send(message("from alice", 102)).unwrap();
    assert_eq!(bodies(&bob), ["from bob", "from alice"]);
    assert_eq!(std::fs::read(root.join("held")).unwrap(), b"busy");
}

#[test]
fn concurrent_local_log_creation_preserves_every_successful_append() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("conversation/transcript");
    let path = path.to_str().unwrap();
    let ready = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for n in 0..8u8 {
            let ready = &ready;
            scope.spawn(move || {
                let backend = runtime::fs_backend::StdFsBackend;
                ready.wait();
                backend.create_append_log(path, 0).unwrap();
                backend.append(path, &[n]).unwrap();
            });
        }
    });
    let mut bytes = std::fs::read(path).unwrap();
    bytes.sort_unstable();
    assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6, 7]);
}

#[test]
fn a_directory_cannot_stand_in_for_a_local_transcript() {
    let temp = tempfile::tempdir().unwrap();
    let alice = Mailbox::workspace_local(temp.path(), "alice".into());
    let transcript = alice.transcript_path("bob");
    std::fs::create_dir_all(&transcript).unwrap();
    assert!(alice.ensure_conversation("bob").is_err());
    assert!(std::path::Path::new(&transcript).is_dir());
}

#[test]
fn invalid_participants_cannot_create_indexes_or_enter_the_offline_queue() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("mail");
    let queue = temp.path().join("pending");
    let alice = Mailbox::workspace_local(&root, "alice".into());
    let offline = Mailbox::daemon_resolving("alice".into(), || Err("offline".into()))
        .with_outbox(SendOutbox::new(&queue));
    for bad in ["", ".", "..", "a/b", "a\\b", "a\nb"] {
        let malformed = Mailbox::workspace_local(&root, bad.into());
        assert!(malformed.ensure_conversation("bob").is_err());
        assert!(alice.ensure_conversation(bad).is_err());
        let mut envelope = message("bad address", 100);
        envelope.to = bad.into();
        assert!(offline.send(envelope).is_err());
    }
    assert!(!root.try_exists().unwrap());
    assert_eq!(SendOutbox::new(queue).list().unwrap().len(), 0);
}

#[test]
fn lost_keyed_reply_reopens_with_exact_bytes_without_scanning_or_downgrading() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.set(Fault::CommitThenTimeOut);
    let mut original = message("hello \"bob\"\n\u{1f642}", 100);
    original.send_id = Some("stable-id".into());
    let error = alice.send(original.clone()).unwrap_err();
    assert!(error.contains("delivery unknown"), "{error}");
    drop(alice);

    let outbox = faulty.outbox("alice");
    let record = faulty.outboxes.path().join("alice/stable-id.json");
    let saved = std::fs::read(&record).unwrap();
    let payload: serde_json::Value = serde_json::from_slice(&saved).unwrap();
    assert!(
        payload.get("envelope").is_none(),
        "legacy readers must skip this entry"
    );
    assert_eq!(
        payload["stream_once"]["frame"].as_str().unwrap().as_bytes(),
        original.to_bytes()
    );
    assert_eq!(outbox.list().unwrap()[0].envelope, original);

    let moved = Mailbox::new(
        faulty.clone(),
        "alice".into(),
        InboxConvention::new("/another-root"),
    )
    .with_outbox(faulty.outbox("alice"));
    moved.retry_outbox(None).unwrap();
    assert_eq!(std::fs::read(&record).unwrap(), saved);
    assert_eq!(faulty.submitted.lock().unwrap().len(), 1);

    let restored = Mailbox::new(
        faulty.clone(),
        "alice".into(),
        InboxConvention::new("/workspace/mail"),
    )
    .with_outbox(faulty.outbox("alice"));
    faulty.set(Fault::None);
    faulty.keyed.store(false, Ordering::SeqCst);
    restored.retry_outbox(None).unwrap();
    assert_eq!(std::fs::read(&record).unwrap(), saved);
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 0);
    faulty.keyed.store(true, Ordering::SeqCst);
    restored.retry_outbox(None).unwrap();
    let calls = faulty.submitted.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[0].id, b"stable-id");
    assert_eq!(calls[0].path, restored.transcript_path("bob"));
    assert_eq!(faulty.tail_reads.load(Ordering::SeqCst), 0);
    assert_eq!(outbox.list().unwrap().len(), 0);
    assert_eq!(
        restored.take_settled_outcomes()[0].outcome,
        SendOutcome::Delivered
    );
    assert_eq!(bodies(&bob), ["hello \"bob\"\n\u{1f642}"]);
}

#[test]
fn stale_retry_cannot_revive_or_supersede_a_settled_stream_request() {
    for expired in [false, true] {
        let (alice, bob, faulty) = pair();
        faulty.keyed.store(true, Ordering::SeqCst);
        faulty.set(Fault::CommitThenTimeOut);
        alice.send(message("once", 110)).unwrap_err();
        let queue = faulty.outbox("alice");
        let original = queue.list().unwrap().remove(0);
        let (entered, waiting) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        *faulty.delayed.lock().unwrap() = Some(DelayedReply { entered, release });
        let slow = std::thread::spawn(move || alice.retry_outbox(None));
        waiting.recv_timeout(Duration::from_secs(20)).unwrap();

        // A second session with the same local outbox gets the authoritative
        // offset while the first one's retry is still waiting for a reply.
        let next = Mailbox::new(
            faulty.clone(),
            "alice".into(),
            InboxConvention::new("/workspace/mail"),
        )
        .with_outbox(faulty.outbox("alice"));
        faulty.set(Fault::None);
        next.retry_outbox(None).unwrap();
        assert_eq!(queue.list().unwrap().len(), 0);
        let late = if expired {
            ConditionalContentError::Failed(kernel::kernel::KernelError::StreamReceiptExpired)
        } else {
            ConditionalContentError::Unknown("late timeout".into())
        };
        finish.send(late).unwrap();
        slow.join().unwrap().unwrap();
        assert_eq!(queue.list().unwrap().len(), 0);
        let reports = next.take_settled_outcomes();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].send_id, original.send_id());
        assert_eq!(reports[0].outcome, SendOutcome::Delivered);
        next.retry_outbox(None).unwrap();
        assert_eq!(faulty.submitted.lock().unwrap().len(), 3);
        assert_eq!(queue.take_settled().len(), 0);
        assert_eq!(bodies(&bob), ["once"]);

        // Reusing the local name for different input cannot give the earlier
        // process authority to remove or rewrite this new entry.
        let mut replacement = original.envelope.clone();
        replacement.body = "replacement".into();
        queue.queue(&replacement).unwrap();
        let saved = queue.list().unwrap();
        assert_eq!(saved.len(), 1);
        assert!(!queue.bump(&original, original.first_attempt_secs).unwrap());
        queue.settle(&original, SendOutcome::Unknown).unwrap();
        assert_eq!(queue.list().unwrap(), saved);
        assert_eq!(queue.take_settled().len(), 0);
    }
}

#[test]
fn a_terminal_report_left_in_place_is_recovered_once_without_another_append() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.set(Fault::CommitThenTimeOut);
    alice.send(message("interrupted", 120)).unwrap_err();
    let queue = faulty.outbox("alice");
    let pending = queue.list().unwrap().remove(0);
    // Refuse the housekeeping rename after the durable transition.
    let archive = faulty.outboxes.path().join("alice/settled");
    std::fs::write(&archive, b"not a directory").unwrap();
    faulty.set(Fault::None);
    alice.retry_outbox(None).unwrap();
    drop(alice);
    std::fs::remove_file(&archive).unwrap();
    let reopened = Mailbox::new(
        faulty.clone(),
        "alice".into(),
        InboxConvention::new("/workspace/mail"),
    )
    .with_outbox(faulty.outbox("alice"));
    assert_eq!(queue.list().unwrap().len(), 0);
    assert!(!queue.bump(&pending, pending.first_attempt_secs).unwrap());
    reopened.retry_outbox(None).unwrap();
    let reports = reopened.take_settled_outcomes();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, SendOutcome::Delivered);
    assert_eq!(reports[0].send_id, pending.send_id());
    assert_eq!(queue.take_settled().len(), 0);
    assert_eq!(faulty.submitted.lock().unwrap().len(), 2);
    assert_eq!(bodies(&bob), ["interrupted"]);
}

#[test]
fn keyed_preparation_failure_keeps_protocol_and_refusal_never_falls_back() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.fail_before_append(Some((Step::Provision, io::ErrorKind::Other)));
    assert!(alice
        .send(message("first", 100))
        .unwrap_err()
        .starts_with("not sent yet"));
    assert!(faulty.outbox("alice").list().unwrap()[0]
        .stream_once
        .is_some());
    assert!(faulty.submitted.lock().unwrap().is_empty());
    faulty.fail_before_append(None);
    alice.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["first"]);
    let mut changed = faulty
        .submitted
        .lock()
        .unwrap()
        .first()
        .map(|call| MailboxEnvelope::from_bytes(&call.frame).unwrap())
        .unwrap();
    changed.body = "different bytes".to_string();
    assert!(alice.send(changed).unwrap_err().contains("payload changed"));
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 0);
    assert_eq!(faulty.tail_reads.load(Ordering::SeqCst), 0);
}

#[test]
fn unresolved_send_binds_before_the_first_submission_and_reopens_keyed() {
    let (ready, bob, faulty) = pair();
    let waiting = Mailbox::daemon_resolving("alice".into(), || Err("offline".into()))
        .with_outbox(faulty.outbox("alice"));
    let mut first = message("no backend yet", 100);
    first.kind.clear();
    waiting.send(first).unwrap_err();
    let pending = faulty.outbox("alice").list().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].attempts, 0);
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.set(Fault::TimeOut);
    ready.retry_outbox(None).unwrap();
    let bound = faulty.outbox("alice").list().unwrap();
    assert_eq!(bound.len(), 1);
    assert!(bound[0].stream_once.is_some());
    assert_eq!(bound[0].attempts, 1);
    assert_eq!(bound[0].send_id(), pending[0].send_id());
    assert_eq!(faulty.submitted.lock().unwrap().len(), 1);
    assert_eq!(bodies(&bob).len(), 0);
    faulty.set(Fault::None);
    ready.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["no backend yet"]);
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
    assert_eq!(faulty.submitted.lock().unwrap().len(), 2);
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 0);
}

#[test]
fn old_pending_requests_do_not_change_protocol_on_upgrade() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::TimeOut);
    alice.send(message("old", 100)).unwrap_err();
    let saved = faulty.outbox("alice").list().unwrap();
    assert_eq!(saved.len(), 1);
    assert!(saved[0].stream_once.is_none());
    faulty.set(Fault::None);
    faulty.keyed.store(true, Ordering::SeqCst);
    alice.retry_outbox(None).unwrap();
    assert_eq!(faulty.outbox("alice").list().unwrap(), saved);
    assert!(faulty.submitted.lock().unwrap().is_empty());
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 1);
    assert_eq!(bodies(&bob).len(), 0);
}

#[test]
fn a_keyed_send_cannot_cross_the_wire_if_the_outbox_cannot_store_it() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    let blocked = faulty.outboxes.path().join("cannot-be-a-directory");
    std::fs::write(&blocked, b"retained").unwrap();
    let sender = alice.with_outbox(SendOutbox::new(blocked.clone()));
    assert!(sender.send(message("not sent", 100)).is_err());
    assert_eq!(std::fs::read(blocked).unwrap(), b"retained");
    assert!(faulty.submitted.lock().unwrap().is_empty());
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 0);
    assert_eq!(bodies(&bob).len(), 0);
}

#[test]
fn retired_receipts_stop_immediately_even_after_reopening_a_lost_reply() {
    for lost_reply in [false, true] {
        let (alice, bob, faulty) = pair();
        faulty.keyed.store(true, Ordering::SeqCst);
        faulty.set(if lost_reply {
            Fault::CommitThenTimeOut
        } else {
            Fault::Expired
        });
        let error = alice.send(message("original", 100)).unwrap_err();
        assert!(error.contains("delivery unknown"), "{error}");
        assert!(error.contains("Do not resend"), "{error}");
        drop(alice);
        let reopened = Mailbox::new(
            faulty.clone(),
            "alice".into(),
            InboxConvention::new("/workspace/mail"),
        )
        .with_outbox(faulty.outbox("alice"));
        faulty.set(Fault::Expired);
        reopened.retry_outbox(None).unwrap();
        reopened.retry_outbox(None).unwrap();
        let calls = faulty.submitted.lock().unwrap();
        assert!(calls[0].id.starts_with(b"nxw1-0000000000000000-"));
        let reports = reopened.take_settled_outcomes();
        if lost_reply {
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0], calls[1]);
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].outcome, SendOutcome::Unknown);
            assert_eq!(reports[0].attempts, 2);
            assert_eq!(bodies(&bob), ["original"]);
        } else {
            assert!(error.contains("receipt expired"), "{error}");
            assert_eq!(calls.len(), 1);
            assert_eq!(reports.len(), 0);
            assert_eq!(bodies(&bob).len(), 0);
        }
        assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
        assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 0);
    }
}

#[test]
fn offline_reservation_binds_once_and_never_samples_a_new_tail_after_handoff() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.fail_before_append(Some((Step::Classify, io::ErrorKind::Other)));
    alice.send(message("offline", 110)).unwrap_err();
    let outbox = faulty.outbox("alice");
    let pending = outbox.list().unwrap().remove(0);
    assert_eq!(pending.attempts, 0);
    assert!(faulty.submitted.lock().unwrap().is_empty());
    faulty.fail_before_append(None);
    faulty.set(Fault::CommitThenTimeOut);
    alice.retry_outbox(None).unwrap();
    let bound = outbox.list().unwrap().remove(0);
    assert_eq!(bound.attempts, 1);
    assert_eq!(bound.send_id(), pending.send_id());
    assert_ne!(bound.envelope.send_id, pending.envelope.send_id);
    let nonce = uuid::Uuid::parse_str(pending.send_id()).unwrap().as_u128();
    let issued = kernel::kernel::stream_delivery::stream_ticket(0, nonce);
    assert_eq!(bound.envelope.send_id.as_deref(), Some(issued.as_str()));
    faulty.set(Fault::None);
    alice.retry_outbox(None).unwrap();
    let calls = faulty.submitted.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert_eq!(calls[0].id, issued.as_bytes());
    assert_eq!(outbox.list().unwrap().len(), 0);
    assert_eq!(bodies(&bob), ["offline"]);
}

#[test]
fn keyed_unknown_expires_without_instructing_a_fresh_resend() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.set(Fault::Refuse);
    alice.send(message("unsupported", 100)).unwrap_err();
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 0);
    faulty.submitted.lock().unwrap().clear();
    faulty.set(Fault::TimeOut);
    alice.send(message("uncertain", 100)).unwrap_err();
    let pending = faulty.outbox("alice").list().unwrap().remove(0);
    let record = faulty
        .outboxes
        .path()
        .join("alice")
        .join(format!("{}.json", pending.send_id()));
    let expired = QueuedSend {
        attempts: MAX_ATTEMPTS,
        ..pending
    };
    std::fs::write(record, serde_json::to_vec(&expired).unwrap()).unwrap();
    alice.retry_outbox(None).unwrap();
    let results = alice.take_settled_outcomes();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].outcome, SendOutcome::Unknown);
    assert!(!results[0].to_string().contains("resend if still needed"));
    assert_eq!(faulty.submitted.lock().unwrap().len(), 1);
    assert_eq!(bodies(&bob).len(), 0);
}

#[test]
fn a_successful_send_does_not_read_the_conversation() {
    let (alice, bob, faulty) = pair();
    alice.send(message("hello", 0)).unwrap();
    assert_eq!(faulty.tail_reads.load(Ordering::SeqCst), 0);
    assert_eq!(bodies(&bob), ["hello"]);
}

#[test]
fn an_append_that_committed_before_its_error_is_delivered() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::CommitThenTimeOut);
    alice.send(message("landed", 0)).unwrap();
    assert_eq!(bodies(&bob), ["landed"]);
}

#[test]
fn a_reader_passing_the_committed_frame_does_not_hide_it_from_the_sender() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::ConsumeThenTimeOut);
    alice.send(message("seen before reply", 0)).unwrap();
    assert_eq!(bodies(&bob), ["seen before reply"]);
    assert!(alice.read_position("bob").unwrap().unwrap() > 0);
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
}

#[test]
fn a_queued_retry_finds_the_original_commit_behind_the_reader() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::CommitThenTimeOut);
    faulty.unreadable.store(true, Ordering::SeqCst);
    let error = alice.send(message("already there", 0)).unwrap_err();
    assert!(error.contains("delivery unknown"), "{error}");
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 1);
    faulty.advance_alice_reader();
    faulty.unreadable.store(false, Ordering::SeqCst);
    faulty.set(Fault::None);
    alice.retry_outbox(None).unwrap();
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 1);
    assert_eq!(bodies(&bob), ["already there"]);
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
    let settled = alice.take_settled_outcomes();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].outcome, SendOutcome::Delivered);
    assert_eq!(settled[0].attempts, 1);
}

#[test]
fn a_missing_message_is_unconfirmed_not_undelivered() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::TimeOut);
    let error = alice.send(message("lost", 0)).unwrap_err();
    assert!(error.starts_with("delivery unconfirmed"), "{error}");
    assert!(error.contains("do not resend it yourself"), "{error}");
    assert_eq!(bodies(&bob), Vec::<String>::new());
}

#[test]
fn an_unreadable_conversation_leaves_the_outcome_unknown() {
    let (alice, _bob, faulty) = pair();
    faulty.set(Fault::TimeOut);
    faulty.unreadable.store(true, Ordering::SeqCst);
    let error = alice.send(message("unknown", 0)).unwrap_err();
    assert!(error.contains("delivery unknown"), "{error}");
    assert!(error.contains("link down"), "{error}");
}

#[test]
fn a_refusal_is_reported_without_checking() {
    let (alice, _bob, faulty) = pair();
    faulty.set(Fault::Refuse);
    let error = alice.send(message("refused", 0)).unwrap_err();
    assert!(error.contains("refused"), "{error}");
    assert!(!error.contains("delivery"), "{error}");
    assert_eq!(faulty.tail_reads.load(Ordering::SeqCst), 0);
}

/// Two sends of the same words in the same second are byte-identical apart
/// from their identity. Finding the first must not confirm the second, which
/// wrote nothing.
#[test]
fn an_identical_message_from_the_same_second_is_not_this_send() {
    let (alice, bob, faulty) = pair();
    alice.send(message("same words", 100)).unwrap();
    faulty.set(Fault::TimeOut);
    let error = alice.send(message("same words", 100)).unwrap_err();
    assert!(error.contains("delivery unconfirmed"), "{error}");
    assert_eq!(bodies(&bob), ["same words"]);
}

/// A retransmission of a send that already committed is that same send, so
/// finding it is delivery even though the retransmission itself wrote nothing.
#[test]
fn a_retransmission_of_a_committed_send_is_delivered() {
    let (alice, bob, faulty) = pair();
    let mut original = message("once only", 100);
    original.send_id = Some("logical-send-1".into());
    alice.send(original.clone()).unwrap();
    faulty.advance_alice_reader();
    faulty.set(Fault::TimeOut);
    alice.send(original.clone()).unwrap();
    let mut retry = original.clone();
    retry.timestamp = 0;
    alice.send(retry).unwrap();
    let mut changed_time = original.clone();
    changed_time.timestamp += 1;
    original.body = "a different operation".into();
    for conflict in [changed_time, original] {
        let error = alice.send(conflict).unwrap_err();
        assert!(
            error.contains("same send ID has different content"),
            "{error}"
        );
    }
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
    assert_eq!(bodies(&bob), ["once only"]);
}

#[test]
fn a_queued_id_collision_is_neither_delivered_nor_appended_again() {
    let (alice, bob, faulty) = pair();
    let mut original = message("original", 100);
    original.send_id = Some("collision".into());
    alice.send(original.clone()).unwrap();
    faulty.advance_alice_reader();
    original.summary = Some("different summary".into());
    faulty.outbox("alice").queue(&original).unwrap();
    alice.retry_outbox(None).unwrap();
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 1);
    assert_eq!(bodies(&bob), ["original"]);
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
    let settled = alice.take_settled_outcomes();
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].outcome, SendOutcome::Unknown);
}

/// The check is bounded: a stream that keeps growing ends it as unconfirmed.
#[test]
fn a_check_against_a_growing_stream_ends_unconfirmed() {
    let (alice, _bob, faulty) = pair();
    faulty.set(Fault::TimeOut);
    faulty.growing.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let error = alice.send(message("lost in the noise", 0)).unwrap_err();
    assert!(error.contains("delivery unconfirmed"), "{error}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the check must stop on its own: {:?}",
        started.elapsed()
    );
}

/// A retry whose append succeeds after the original also landed puts one send
/// in the conversation twice. The receiver hands it over once.
#[test]
fn a_retransmission_that_lands_is_delivered_once() {
    let (alice, bob, _faulty) = pair();
    let mut original = message("said once", 100);
    original.send_id = Some("logical-send-2".into());
    alice.send(original.clone()).unwrap();
    alice.send(original).unwrap();
    alice.send(message("after", 101)).unwrap();
    assert_eq!(bodies(&bob), ["said once", "said once", "after"]);
    assert_eq!(receive_through(bob, "after"), ["said once", "after"]);
}

/// An append that keeps failing past the check leaves the send queued, and
/// once the link is back a retry delivers it exactly once and says so, once.
#[test]
fn an_unconfirmed_send_is_queued_and_retried_once_the_link_is_back() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::TimeOut);
    let error = alice.send(message("queued", 0)).unwrap_err();
    let queued = faulty.outbox("alice").list().unwrap();
    assert_eq!(queued.len(), 1, "{queued:?}");
    let send_id = queued[0].send_id().to_string();
    assert!(error.starts_with("delivery unconfirmed"), "{error}");
    assert!(
        error.contains(&format!("queued as send {send_id}")),
        "{error}"
    );
    assert_eq!(bodies(&bob), Vec::<String>::new());

    faulty.set(Fault::None);
    alice.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["queued"]);
    assert!(
        faulty.outbox("alice").list().unwrap().is_empty(),
        "a delivered send leaves the queue"
    );
    let settled = alice.take_settled_outcomes();
    assert_eq!(
        settled,
        [SettledSend {
            to: "bob".into(),
            send_id: send_id.clone(),
            outcome: SendOutcome::Delivered,
            attempts: 2,
        }]
    );
    assert_eq!(
        settled[0].to_string(),
        format!("Earlier queued send {send_id} to bob: delivered after retry (2 attempts)")
    );
    alice.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["queued"], "a settled send is not retried");
    assert!(
        alice.take_settled_outcomes().is_empty(),
        "an outcome is reported once"
    );
}

/// A send that never gets through is abandoned at the attempt limit, and the
/// agent is told to resend it if it still matters.
#[test]
fn a_send_that_never_gets_through_is_abandoned_at_the_attempt_limit() {
    let (alice, _bob, faulty) = pair();
    faulty.set(Fault::TimeOut);
    // Every check fails at once instead of waiting out a late commit.
    faulty.unreadable.store(true, Ordering::SeqCst);
    let error = alice.send(message("never", 0)).unwrap_err();
    assert!(error.starts_with("delivery unknown"), "{error}");
    assert!(error.contains("queued as send"), "{error}");
    for attempts in 2..MAX_ATTEMPTS {
        alice.retry_outbox(None).unwrap();
        assert_eq!(faulty.outbox("alice").list().unwrap()[0].attempts, attempts);
        assert!(
            alice.take_settled_outcomes().is_empty(),
            "a send under its limits has not ended"
        );
    }
    alice.retry_outbox(None).unwrap();
    assert!(
        faulty.outbox("alice").list().unwrap().is_empty(),
        "an abandoned send leaves the queue"
    );
    let settled = alice.take_settled_outcomes();
    assert_eq!(settled.len(), 1, "{settled:?}");
    assert_eq!(settled[0].outcome, SendOutcome::Abandoned);
    assert_eq!(settled[0].attempts, MAX_ATTEMPTS);
    assert!(
        settled[0].to_string().ends_with(&format!(
            "abandoned after {MAX_ATTEMPTS} attempts — resend if still needed"
        )),
        "{}",
        settled[0]
    );
}

/// Envelopes without a send id are independent sends, however alike: the
/// receiver hands over every one.
#[test]
fn envelopes_without_a_send_id_are_never_taken_for_repeats() {
    let (alice, bob, faulty) = pair();
    let path = alice.transcript_path("bob");
    let legacy = br#"{"from":"alice","to":"bob","body":"no identity"}"#;
    faulty.append(&path, legacy).unwrap();
    faulty.append(&path, legacy).unwrap();
    alice.send(message("marker", 0)).unwrap();
    assert_eq!(
        receive_through(bob, "marker"),
        ["no identity", "no identity", "marker"]
    );
}

/// A send the node refuses before its append was never written. It is queued
/// with its identity, costs no attempt while the node keeps refusing, and
/// reaches the peer once when the node answers again.
#[test]
fn a_send_stopped_before_its_append_is_queued_and_delivered_once() {
    for step in [Step::Provision, Step::Classify] {
        let (alice, bob, faulty) = pair();
        faulty.fail_before_append(Some((step, io::ErrorKind::Other)));
        let error = alice.send(message("held", 0)).unwrap_err();
        let queued = faulty.outbox("alice").list().unwrap();
        assert_eq!(queued.len(), 1, "{queued:?}");
        let send_id = queued[0].send_id().to_string();
        assert!(error.starts_with("not sent yet: "), "{error}");
        assert!(
            error.contains(&format!("queued as send {send_id}"))
                && error.contains("do not resend it yourself"),
            "{error}"
        );
        assert_eq!(bodies(&bob), Vec::<String>::new());

        alice.retry_outbox(None).unwrap();
        let waiting = faulty.outbox("alice").list().unwrap();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(
            waiting[0].attempts, 1,
            "a retry that never reached its append is not an attempt"
        );
        assert_eq!(bodies(&bob), Vec::<String>::new());

        faulty.fail_before_append(None);
        alice.retry_outbox(None).unwrap();
        assert_eq!(bodies(&bob), ["held"]);
        assert_eq!(
            alice.take_settled_outcomes(),
            [SettledSend {
                to: "bob".into(),
                send_id,
                outcome: SendOutcome::Delivered,
                attempts: 2,
            }]
        );
        alice.retry_outbox(None).unwrap();
        assert_eq!(bodies(&bob), ["held"], "a settled send is not retried");
    }
}

/// An append the backend says wrote nothing is not looked for. It is queued as
/// a send that has not left yet, costs no attempt while the backend keeps saying
/// so, and reaches the peer once when the append goes through.
#[test]
fn an_append_that_wrote_nothing_is_queued_without_a_search_or_an_attempt() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::NotCommitted);
    let error = alice.send(message("held", 0)).unwrap_err();
    assert!(error.starts_with("not sent yet: "), "{error}");
    assert_eq!(
        faulty.tail_reads.load(Ordering::SeqCst),
        0,
        "nothing was written, so there is nothing to look for"
    );
    let queued = faulty.outbox("alice").list().unwrap();
    assert_eq!(queued.len(), 1, "{queued:?}");
    let send_id = queued[0].send_id().to_string();

    alice.retry_outbox(None).unwrap();
    let waiting = faulty.outbox("alice").list().unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(
        waiting[0].attempts, 1,
        "an append that wrote nothing is not an attempt"
    );
    assert_eq!(bodies(&bob), Vec::<String>::new());

    faulty.set(Fault::None);
    alice.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["held"]);
    assert_eq!(
        alice.take_settled_outcomes(),
        [SettledSend {
            to: "bob".into(),
            send_id,
            outcome: SendOutcome::Delivered,
            attempts: 2,
        }]
    );
}

/// The backend saying no is an answer, not an outage: nothing is queued.
#[test]
fn a_send_refused_before_its_append_is_reported_not_queued() {
    for kind in [io::ErrorKind::PermissionDenied, io::ErrorKind::InvalidInput] {
        let (alice, bob, faulty) = pair();
        faulty.fail_before_append(Some((Step::Provision, kind)));
        let error = alice.send(message("refused", 0)).unwrap_err();
        assert!(!error.contains("queued"), "{error}");
        assert!(error.starts_with("create chat list "), "{error}");
        assert!(
            faulty.outbox("alice").list().unwrap().is_empty(),
            "a refusal queues nothing"
        );
        assert_eq!(bodies(&bob), Vec::<String>::new());
    }
}

/// A backend that keeps its logs as plain files fails a send as before: its
/// errors are the disk's, and waiting does not change them.
#[test]
fn a_plain_file_backend_fails_a_send_instead_of_queueing_it() {
    let (alice, _bob, faulty) = pair();
    faulty.frames.store(false, Ordering::SeqCst);
    faulty.fail_before_append(Some((Step::Provision, io::ErrorKind::Other)));
    let error = alice.send(message("lost", 0)).unwrap_err();
    assert!(error.starts_with("create chat list "), "{error}");
    assert!(!error.contains("queued"), "{error}");
    assert!(
        faulty.outbox("alice").list().unwrap().is_empty(),
        "a plain-file backend queues nothing"
    );
}

/// A send that still cannot start a day later is abandoned, and the agent is
/// told once.
#[test]
fn a_send_that_can_never_start_is_abandoned_by_age() {
    let (alice, bob, faulty) = pair();
    faulty.fail_before_append(Some((Step::Provision, io::ErrorKind::Other)));
    alice.send(message("stale", 0)).unwrap_err();
    let queued = faulty.outbox("alice").list().unwrap().remove(0);
    let send_id = queued.send_id().to_string();
    let record = faulty
        .outboxes
        .path()
        .join("alice")
        .join(format!("{send_id}.json"));
    let aged = QueuedSend {
        first_attempt_secs: queued.first_attempt_secs - MAX_AGE_SECS,
        ..queued
    };
    std::fs::write(&record, serde_json::to_vec(&aged).unwrap()).unwrap();

    alice.retry_outbox(None).unwrap();
    assert!(
        faulty.outbox("alice").list().unwrap().is_empty(),
        "an abandoned send leaves the queue"
    );
    assert_eq!(bodies(&bob), Vec::<String>::new());
    let settled = alice.take_settled_outcomes();
    assert_eq!(settled.len(), 1, "{settled:?}");
    assert_eq!(settled[0].outcome, SendOutcome::Abandoned);
    assert_eq!(settled[0].send_id, send_id);
    assert!(
        alice.take_settled_outcomes().is_empty(),
        "an outcome is reported once"
    );
}

/// A first message to a peer has no conversation tail to retry it from, so
/// the receiver itself retries what is queued: no second send is needed.
#[test]
fn a_running_receiver_delivers_a_queued_first_message_on_its_own() {
    let (alice, bob, faulty) = pair();
    faulty.fail_before_append(Some((Step::Provision, io::ErrorKind::Other)));
    alice.send(message("first words", 0)).unwrap_err();
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 1);
    faulty.fail_before_append(None);

    // The same agent on the working backend, as after the node recovers.
    let alice = Mailbox::new(
        Arc::clone(&faulty.inner),
        "alice".into(),
        InboxConvention::new("/workspace/mail".to_string()),
    )
    .with_outbox(faulty.outbox("alice"));
    let abort = runtime::HookAbortSignal::new();
    let receiver = runtime::mailbox::spawn_inbox_record_poller(
        Arc::new(alice),
        100,
        "refused-send-test",
        abort.clone(),
        |_| true,
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while bodies(&bob) != ["first words"] {
        assert!(
            Instant::now() < deadline,
            "the receiver never sent what was queued: {:?}",
            faulty.outbox("alice").list().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    abort.abort();
    receiver.join().unwrap();
    assert!(
        faulty.outbox("alice").list().unwrap().is_empty(),
        "a delivered send leaves the queue"
    );
}

/// Queued sends are retried on a thread of their own, so a session with no
/// receiver at all still gets them out.
#[test]
fn the_retrier_delivers_a_queued_send_without_a_receiver() {
    let (alice, bob, faulty) = pair();
    let alice = Arc::new(alice.with_outbox_retry_interval(Duration::from_millis(50)));
    let abort = runtime::HookAbortSignal::new();
    let retrier = runtime::mailbox::spawn_outbox_retrier(Arc::clone(&alice), abort.clone());

    // Queued after the retrier started, so only one of its later passes can
    // send it.
    faulty.fail_before_append(Some((Step::Provision, io::ErrorKind::Other)));
    alice.send(message("first words", 0)).unwrap_err();
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 1);
    faulty.fail_before_append(None);

    let deadline = Instant::now() + Duration::from_secs(20);
    while bodies(&bob) != ["first words"] {
        assert!(
            Instant::now() < deadline,
            "the retrier never sent what was queued: {:?}",
            faulty.outbox("alice").list().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The record is removed after the append returns, so it can still be
    // there for a moment after bob sees the message.
    while !faulty.outbox("alice").list().unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "a delivered send leaves the queue"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    abort.abort();
    let asked = Instant::now();
    retrier.join().unwrap();
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "the retrier stops when told to, not at its next pass"
    );
}

/// Attempts that keep failing are spaced out: passes run every second, but
/// after the first retry, attempts fall due 1, 3 and 7 seconds after the
/// original.
#[test]
fn the_retrier_backs_off_a_send_that_keeps_failing() {
    let (alice, _bob, faulty) = pair();
    let alice = Arc::new(alice.with_outbox_retry_interval(Duration::from_secs(1)));
    faulty.set(Fault::TimeOut);
    // Every check fails at once instead of waiting out a late commit.
    faulty.unreadable.store(true, Ordering::SeqCst);
    alice.send(message("backed off", 0)).unwrap_err();
    let abort = runtime::HookAbortSignal::new();
    let retrier = runtime::mailbox::spawn_outbox_retrier(Arc::clone(&alice), abort.clone());
    std::thread::sleep(Duration::from_millis(5_500));
    abort.abort();
    retrier.join().unwrap();
    let attempts = faulty.outbox("alice").list().unwrap()[0].attempts;
    assert!(
        (3..=4).contains(&attempts),
        "{attempts} attempts in 5.5 s of one-second passes"
    );
}

#[test]
fn a_fresh_framed_send_waits_for_a_failed_retry_even_after_reopening() {
    let (alice, bob, faulty) = pair();
    faulty.set(Fault::NotCommitted);
    alice.send(message("first", 200)).unwrap_err();
    drop(alice);
    let reopened = Mailbox::new(
        faulty.clone(),
        "alice".into(),
        InboxConvention::new("/workspace/mail"),
    )
    .with_outbox(faulty.outbox("alice"));
    let error = reopened.send(message("second", 100)).unwrap_err();
    assert!(error.contains("delivery pending"), "{error}");
    // First submission and its retry. No submission for the follower.
    assert_eq!(faulty.ordinary_appends.load(Ordering::SeqCst), 2);
    let pending = faulty.outbox("alice").list().unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].envelope.body, "first");
    assert_eq!(pending[1].attempts, 0);
    faulty.set(Fault::None);
    reopened.retry_outbox(None).unwrap();
    reopened.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["first", "second"]);
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 0);
}

#[test]
fn a_keyed_retry_with_an_unknown_result_keeps_its_place_and_its_ticket() {
    let (alice, bob, faulty) = pair();
    faulty.keyed.store(true, Ordering::SeqCst);
    faulty.set(Fault::CommitThenTimeOut);
    alice.send(message("earlier", 200)).unwrap_err();
    let queue = faulty.outbox("alice");
    let head = queue.list().unwrap().remove(0);
    faulty.set(Fault::TimeOut);
    let error = alice.send(message("later", 100)).unwrap_err();
    assert!(error.contains("delivery pending"), "{error}");
    let pending = queue.list().unwrap();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[0].stream_once, head.stream_once);
    assert_eq!(pending[0].attempts, 2);
    assert_eq!(pending[1].attempts, 0);
    assert_eq!(pending[1].envelope.body, "later");
    assert_eq!(bodies(&bob), ["earlier"]);
    let calls = faulty.submitted.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
}

#[test]
fn a_later_backoff_does_not_stall_an_eligible_head() {
    let (alice, bob, faulty) = pair();
    let outbox = faulty.outbox("alice");
    for (id, time) in [("head", 1), ("later", 2)] {
        let mut envelope = message(id, time);
        envelope.send_id = Some(id.into());
        outbox.queue(&envelope).unwrap();
    }
    let later = outbox.list().unwrap().remove(1);
    assert_eq!(later.send_id(), "later");
    assert!(!outbox.bump(&later, later.first_attempt_secs).unwrap());
    let alice = Arc::new(alice.with_outbox_retry_interval(Duration::from_secs(60)));
    let abort = runtime::HookAbortSignal::new();
    let retrier = runtime::mailbox::spawn_outbox_retrier(alice, abort.clone());
    let deadline = Instant::now() + Duration::from_secs(20);
    while outbox.list().unwrap().len() == 2 {
        assert!(Instant::now() < deadline, "the eligible head never ran");
        std::thread::sleep(Duration::from_millis(20));
    }
    abort.abort();
    retrier.join().unwrap();
    assert_eq!(bodies(&bob), ["head"]);
    assert_eq!(outbox.list().unwrap()[0].send_id(), "later");
}

/// A send whose next attempt is not due holds back its peer's later sends,
/// even once the link is back, so they cannot overtake it.
#[test]
fn a_send_waiting_out_its_back_off_holds_back_later_sends() {
    let (alice, bob, faulty) = pair();
    let alice = Arc::new(alice.with_outbox_retry_interval(Duration::from_secs(2)));
    faulty.set(Fault::TimeOut);
    faulty.unreadable.store(true, Ordering::SeqCst);
    alice.send(message("one", 0)).unwrap_err();
    let abort = runtime::HookAbortSignal::new();
    let retrier = runtime::mailbox::spawn_outbox_retrier(Arc::clone(&alice), abort.clone());
    let deadline = Instant::now() + Duration::from_secs(20);
    while faulty.outbox("alice").list().unwrap()[0].attempts < 3 {
        assert!(Instant::now() < deadline, "the retrier never retried");
        std::thread::sleep(Duration::from_millis(50));
    }
    // This send retries "one" first (its fourth attempt, the next falls due
    // 14 s after the original) and is queued behind it.
    alice.send(message("two", 1)).unwrap_err();
    assert_eq!(faulty.outbox("alice").list().unwrap().len(), 2);
    faulty.set(Fault::None);
    // "two", on its first retry, would be due at the next pass.
    std::thread::sleep(Duration::from_secs(3));
    abort.abort();
    retrier.join().unwrap();
    faulty.unreadable.store(false, Ordering::SeqCst);
    assert_eq!(bodies(&bob), Vec::<String>::new());
    alice.retry_outbox(None).unwrap();
    assert_eq!(bodies(&bob), ["one", "two"]);
}

/// Alice receiving over a backend whose seat can be lost. Her consumer holds
/// a record whose body starts with "held" until the test answers it, and
/// accepts any other at once.
struct HeldReceiver {
    probe: Arc<lease_fault::Probe>,
    offered: Arc<Mutex<Vec<String>>>,
    answer: mpsc::Sender<bool>,
    abort: runtime::HookAbortSignal,
    thread: std::thread::JoinHandle<()>,
}

impl HeldReceiver {
    fn start(faulty: &Faulty) -> Self {
        let probe = lease_fault::Probe::new();
        let receiving = Mailbox::new(
            Arc::new(lease_fault::FaultyBackend::new(
                Arc::clone(&faulty.inner),
                Arc::clone(&probe),
            )),
            "alice".into(),
            InboxConvention::new("/workspace/mail".to_string()),
        )
        .with_outbox(faulty.outbox("alice"));
        let offered = Arc::new(Mutex::new(Vec::new()));
        let (answer, answers) = mpsc::channel();
        let (log, answers) = (Arc::clone(&offered), Mutex::new(answers));
        let abort = runtime::HookAbortSignal::new();
        let thread = runtime::mailbox::spawn_inbox_record_poller(
            Arc::new(receiving),
            100,
            "held-receiver-test",
            abort.clone(),
            move |record| {
                let body = record.envelope().body.clone();
                log.lock().unwrap().push(body.clone());
                !body.starts_with("held") || answers.lock().unwrap().recv().unwrap_or(false)
            },
        );
        Self {
            probe,
            offered,
            answer,
            abort,
            thread,
        }
    }

    fn offered(&self) -> Vec<String> {
        self.offered.lock().unwrap().clone()
    }

    fn wait_for(&self, done: impl Fn(&[String]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(&self.offered()) {
            assert!(
                Instant::now() < deadline,
                "the consumer was offered {:?}",
                self.offered()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Fail one renewal of the seat, and return once the renewal worker hit it.
    fn lose_seat(&self) {
        let armed = Instant::now();
        self.probe.set(lease_fault::Fault::SeatRenewFails(1));
        while !self
            .probe
            .renewals()
            .iter()
            .any(|r| r.requested >= armed && r.outcome == lease_fault::Outcome::Injected)
        {
            assert!(
                armed.elapsed() < Duration::from_secs(40),
                "the seat was never renewed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Lose the seat, and return once the receiver has claimed it again.
    fn lose_and_reclaim_seat(&self) {
        let claims = self.probe.acquisitions().len();
        self.lose_seat();
        let lost = Instant::now();
        while self.probe.acquisitions().len() == claims {
            assert!(
                lost.elapsed() < Duration::from_secs(10),
                "the seat was not claimed again while the consumer held {:?}",
                self.offered()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Stop the receiver. A held record nobody answered is refused, so that a
    /// receiver that offered one too many ends instead of hanging the test.
    fn stop(self) -> Vec<String> {
        let Self {
            offered,
            answer,
            abort,
            thread,
            ..
        } = self;
        abort.abort();
        drop(answer);
        thread.join().unwrap();
        let offered = offered.lock().unwrap().clone();
        offered
    }
}

fn from_bob(body: &str) -> MailboxEnvelope {
    MailboxEnvelope {
        from: "bob".into(),
        to: "alice".into(),
        ..message(body, 0)
    }
}

/// A consumer that accepted a message is not handed it again when the seat was
/// lost before the commit: the next claim of the seat commits past it.
#[test]
fn a_message_accepted_after_the_seat_was_lost_is_handed_over_once() {
    let (_alice, bob, faulty) = pair();
    bob.send(from_bob("held while the seat is lost")).unwrap();
    let receiver = HeldReceiver::start(&faulty);
    receiver.wait_for(|offered| offered.len() == 1);
    receiver.lose_seat();
    receiver.answer.send(true).unwrap();
    bob.send(from_bob("after")).unwrap();
    receiver.wait_for(|offered| offered.last().is_some_and(|body| body == "after"));
    assert_eq!(receiver.stop(), ["held while the seat is lost", "after"]);

    // The stored position is past both: a receiver that starts afresh, as
    // after a restart, is offered neither.
    bob.send(from_bob("for the next receiver")).unwrap();
    let next = HeldReceiver::start(&faulty);
    next.wait_for(|offered| !offered.is_empty());
    assert_eq!(next.stop(), ["for the next receiver"]);
}

/// A receiver that lost its seat while its consumer holds a message claims the
/// seat again without waiting for the answer. Another peer's message is
/// delivered meanwhile; the held one reaches the consumer once, and what
/// follows it in its conversation comes after it.
#[test]
fn a_receiver_goes_on_receiving_while_a_message_is_held_past_a_lost_seat() {
    let (_alice, bob, faulty) = pair();
    let carol = Mailbox::new(
        Arc::clone(&faulty.inner),
        "carol".into(),
        InboxConvention::new("/workspace/mail".to_string()),
    )
    .with_outbox(faulty.outbox("carol"));
    bob.send(from_bob("held past the lost seat")).unwrap();
    let receiver = HeldReceiver::start(&faulty);
    receiver.wait_for(|offered| offered.len() == 1);
    receiver.lose_and_reclaim_seat();

    carol
        .send(MailboxEnvelope {
            from: "carol".into(),
            to: "alice".into(),
            ..message("from another peer", 0)
        })
        .unwrap();
    receiver.wait_for(|offered| {
        offered
            .last()
            .is_some_and(|body| body == "from another peer")
    });
    bob.send(from_bob("after the held one")).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        receiver.offered(),
        ["held past the lost seat", "from another peer"],
        "the held message is offered once, and its conversation waits for the answer"
    );

    receiver.answer.send(true).unwrap();
    receiver.wait_for(|offered| {
        offered
            .last()
            .is_some_and(|body| body == "after the held one")
    });
    assert_eq!(
        receiver.stop(),
        [
            "held past the lost seat",
            "from another peer",
            "after the held one"
        ]
    );
}

/// A message the consumer refuses after the seat was lost is not taken for
/// accepted: the next seat's tail offers it again.
#[test]
fn a_message_refused_after_the_seat_was_lost_is_offered_again() {
    let (_alice, bob, faulty) = pair();
    bob.send(from_bob("held, then refused once")).unwrap();
    let receiver = HeldReceiver::start(&faulty);
    receiver.wait_for(|offered| offered.len() == 1);
    receiver.lose_and_reclaim_seat();
    receiver.answer.send(false).unwrap();
    receiver.wait_for(|offered| offered.len() == 2);
    receiver.answer.send(true).unwrap();
    bob.send(from_bob("after")).unwrap();
    receiver.wait_for(|offered| offered.last().is_some_and(|body| body == "after"));
    assert_eq!(
        receiver.stop(),
        [
            "held, then refused once",
            "held, then refused once",
            "after"
        ]
    );
}

/// Stopping a receiver still means it has stopped: it does not return while a
/// tail of a seat it lost is inside the consumer.
#[test]
fn stopping_a_receiver_waits_for_a_message_held_past_a_lost_seat() {
    let (_alice, bob, faulty) = pair();
    bob.send(from_bob("held while stopping")).unwrap();
    let receiver = HeldReceiver::start(&faulty);
    receiver.wait_for(|offered| offered.len() == 1);
    receiver.lose_and_reclaim_seat();

    receiver.abort.abort();
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !receiver.thread.is_finished(),
        "the receiver ended while its consumer still held a message"
    );
    receiver.answer.send(false).unwrap();
    assert_eq!(receiver.stop(), ["held while stopping"]);
}

/// A tail waits for as long as the session holds a message: the one that
/// started its turn is held until the turn ends, also when the seat is lost
/// meanwhile. A send queued meanwhile must not wait with it.
#[test]
fn a_queued_send_leaves_while_a_message_is_held_past_a_lost_seat() {
    let (alice, bob, faulty) = pair();
    bob.send(MailboxEnvelope {
        from: "bob".into(),
        to: "alice".into(),
        ..message("hold this", 0)
    })
    .unwrap();

    // The same agent as a receiver, over a backend whose seat can be lost.
    let probe = lease_fault::Probe::new();
    let receiving = Mailbox::new(
        Arc::new(lease_fault::FaultyBackend::new(
            Arc::clone(&faulty.inner),
            Arc::clone(&probe),
        )),
        "alice".into(),
        InboxConvention::new("/workspace/mail".to_string()),
    )
    .with_outbox(faulty.outbox("alice"))
    .with_outbox_retry_interval(Duration::from_millis(100));
    let (held_tx, held_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (held_tx, release_rx) = (Mutex::new(held_tx), Mutex::new(release_rx));
    let abort = runtime::HookAbortSignal::new();
    let receiver = runtime::mailbox::spawn_inbox_record_poller(
        Arc::new(receiving),
        100,
        "lost-seat-test",
        abort.clone(),
        move |_| {
            let _ = held_tx.lock().unwrap().send(());
            // Held until the test lets go.
            let _ = release_rx.lock().unwrap().recv();
            true
        },
    );
    held_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the receiver hands bob's message over");

    let armed = Instant::now();
    probe.set(lease_fault::Fault::SeatRenewFails(1));
    while !probe
        .renewals()
        .iter()
        .any(|r| r.requested >= armed && r.outcome == lease_fault::Outcome::Injected)
    {
        assert!(
            armed.elapsed() < Duration::from_secs(40),
            "the seat was never renewed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // The receiver looks at its seat once a second. From here on the tail
    // that holds bob's message belongs to a seat that is lost.
    std::thread::sleep(Duration::from_secs(2));

    faulty.fail_before_append(Some((Step::Provision, io::ErrorKind::Other)));
    alice
        .send(message("after the seat was lost", 1))
        .unwrap_err();
    faulty.fail_before_append(None);

    let deadline = Instant::now() + Duration::from_secs(10);
    while !bodies(&bob).contains(&"after the seat was lost".to_string()) {
        assert!(
            Instant::now() < deadline,
            "the queued send waited for the held message: {:?}",
            faulty.outbox("alice").list().unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        held_rx.try_recv().is_err(),
        "bob's message is still held, handed over once"
    );

    drop(release_tx);
    abort.abort();
    receiver.join().unwrap();
}
