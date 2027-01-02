//! Delivery receipts against the actual kernel and host filesystem adapters.
use kernel::core::agents::registry::AgentDescriptor;
use kernel::kernel::Kernel;
use runtime::mailbox::{CommitOutcome, CommitRefusalReason, Mailbox};
use runtime::zone_context::ENV_NEXUS_RESOURCE_SCOPE;
use runtime::FsBackend;
use runtime::KernelFsBackend;
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};

fn descriptor(name: &str) -> AgentDescriptor {
    AgentDescriptor {
        pid: format!("pid-{name}"),
        name: name.to_string(),
        owner_id: "owner".to_string(),
        zone_id: "root".to_string(),
        ..AgentDescriptor::default()
    }
}

/// The legacy fixture grants access only to the contact indexes and logs.
fn planted(name: &str) -> AgentDescriptor {
    let mut descriptor = descriptor(name);
    descriptor.labels.insert(
        ENV_NEXUS_RESOURCE_SCOPE.to_string(),
        serde_json::json!({
            "schema_version": 1,
            "zone_id": "root",
            "rules": [
                {"capability": "zone.data.read", "resource_prefixes": ["/agents", "/conversations"]},
                {"capability": "zone.data.write", "resource_prefixes": ["/agents", "/conversations"]}
            ]
        })
        .to_string(),
    );
    descriptor
}

fn mounted_kernel() -> Arc<Kernel> {
    let kernel = Arc::new(Kernel::new());
    kernel.vfs_router_arc().add_mount(
        "/",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    kernel
}

fn connection(kernel: &Arc<Kernel>, name: &str) -> Arc<dyn FsBackend> {
    Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(kernel),
        &planted(name),
        "/",
    ))
}

fn mailbox(kernel: &Arc<Kernel>, name: &str) -> Mailbox {
    Mailbox::daemon_absolute(connection(kernel, name), name.into())
}

fn note(body: &str) -> runtime::agent_mailbox::MailboxEnvelope {
    runtime::agent_mailbox::MailboxEnvelope {
        send_id: None,
        delivery: runtime::turn_input::InputDelivery::Steer,
        from: "sender".into(),
        to: "receiver".into(),
        body: body.into(),
        summary: None,
        timestamp: 0,
        color: None,
        kind: "message".into(),
        request_id: None,
    }
}

fn pair() -> (Mailbox, Mailbox) {
    let kernel = mounted_kernel();
    let sender = mailbox(&kernel, "sender");
    let receiver = mailbox(&kernel, "receiver");
    sender.send(note("durable delivery")).unwrap();
    (sender, receiver)
}

/// A receiver running over a mailbox, recording every body offered to its
/// consumer, in order. `accept` answers for the latest offer, given them all.
struct Receiver {
    offered: Arc<Mutex<Vec<String>>>,
    abort: runtime::HookAbortSignal,
    thread: std::thread::JoinHandle<()>,
}

impl Receiver {
    fn start(mailbox: Mailbox, accept: impl Fn(&[String]) -> bool + Send + Sync + 'static) -> Self {
        let offered = Arc::new(Mutex::new(Vec::new()));
        let abort = runtime::HookAbortSignal::new();
        let log = Arc::clone(&offered);
        let thread = runtime::mailbox::spawn_inbox_record_poller(
            Arc::new(mailbox),
            100,
            "delivery-test",
            abort.clone(),
            move |record| {
                let mut log = log.lock().unwrap();
                log.push(record.envelope().body.clone());
                accept(&log)
            },
        );
        Self {
            offered,
            abort,
            thread,
        }
    }

    fn wait_for(&self, done: impl Fn(&[String]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(&self.offered.lock().unwrap()) {
            assert!(
                Instant::now() < deadline,
                "the receiver was offered {:?}",
                self.offered.lock().unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn stop(self) -> Vec<String> {
        self.abort.abort();
        self.thread.join().unwrap();
        let offered = self.offered.lock().unwrap().clone();
        offered
    }
}

#[path = "common/peer_handover.rs"]
mod peer_handover;

#[test]
fn native_and_pulling_receivers_share_one_seat_and_consumed_prefix() {
    let kernel = mounted_kernel();
    let sender = mailbox(&kernel, "sender");
    peer_handover::exercise(&sender, note("same body"), || {
        Arc::new(mailbox(&kernel, "receiver"))
    });
}

#[test]
fn dropped_receipt_replays_and_acknowledged_receipt_does_not() {
    let (_sender, receiver) = pair();
    let pending = receiver.read_unread("sender").unwrap().unwrap();
    assert_eq!(pending.messages()[0].body, "durable delivery");
    assert_eq!(receiver.read_position("sender").unwrap(), Some(0));
    assert!(receiver.read_unread("sender").unwrap().is_none());
    drop(pending);
    let replay = receiver.read_unread("sender").unwrap().unwrap();
    assert_eq!(replay.messages().len(), 1);
    replay.acknowledge().unwrap();
    assert_eq!(
        receiver.read_unread("sender").unwrap().unwrap().messages(),
        []
    );
}

#[test]
fn simultaneous_kernel_readers_cannot_both_own_the_cursor() {
    let (_sender, receiver) = pair();
    let receiver = Arc::new(receiver);
    let barrier = Arc::new(Barrier::new(8));
    let release = Arc::new(Barrier::new(8));
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let receiver = Arc::clone(&receiver);
            let barrier = Arc::clone(&barrier);
            let release = Arc::clone(&release);
            std::thread::spawn(move || {
                barrier.wait();
                let pending = receiver.read_unread("sender").unwrap();
                let acquired = pending.is_some();
                release.wait();
                drop(pending);
                acquired
            })
        })
        .collect();
    assert_eq!(
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|acquired| *acquired)
            .count(),
        1
    );
}

#[test]
fn blocked_kernel_consumer_renews_ownership_past_the_lease() {
    let (_sender, receiver) = pair();
    let pending = receiver.read_unread("sender").unwrap().unwrap();
    std::thread::sleep(Duration::from_secs(35));
    assert!(
        receiver.read_unread("sender").unwrap().is_none(),
        "blocked consumer must renew independently"
    );
    assert_eq!(receiver.read_position("sender").unwrap(), Some(0));
    pending.acknowledge().unwrap();
    assert!(receiver.read_position("sender").unwrap().unwrap() > 0);
}

#[test]
fn frozen_legacy_pair_maps_real_native_and_pull_progress_without_replaying_a_retry() {
    use a2a::migration::{FrozenStream, Positions};
    use runtime::agent_operation_context;
    use runtime::send_outbox::SendOutbox;

    let kernel = mounted_kernel();
    kernel
        .bring_up_services(vec![a2a::service_decl(true)])
        .unwrap();
    let a = agent_operation_context("owner", "root", "sender");
    let b = agent_operation_context("owner", "root", "receiver");
    a2a::ensure_conversation(kernel.as_ref(), &a, "sender", "receiver").unwrap();
    let outboxes = tempfile::tempdir().unwrap();
    let open = |name: &str| {
        mailbox(&kernel, name)
            .with_authenticated_senders(true)
            .with_outbox(SendOutbox::new(outboxes.path().join(name)))
    };
    let sender = open("sender");
    let receiver = open("receiver");
    let path = sender.transcript_path("receiver");
    let mut first = note("already consumed");
    first.send_id = Some("same".into());
    first.timestamp = 123;
    sender.send(first.clone()).unwrap();
    let boundary = kernel.stream_tail(&path).unwrap();
    assert!(boundary > 1, "exercise a byte-addressed stream");

    // Let the actual native receiver write its position and recent send IDs.
    let native = Receiver::start(open("receiver"), |_| true);
    native.wait_for(|offered| offered == ["already consumed"]);
    let deadline = Instant::now() + Duration::from_secs(20);
    while receiver.read_position("sender").unwrap() != Some(boundary as u64) {
        assert!(Instant::now() < deadline, "native position did not advance");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(native.stop(), ["already consumed"]);

    let mut reply = first.clone();
    std::mem::swap(&mut reply.from, &mut reply.to);
    reply.body = "reply with the same ID".into();
    receiver.send(reply.clone()).unwrap();
    let pulled = sender.read_unread("receiver").unwrap().unwrap();
    assert_eq!(pulled.messages(), &[reply]);
    pulled.acknowledge().unwrap();
    let second = kernel.stream_tail(&path).unwrap();
    sender.send(first.clone()).unwrap();
    sender.send(note("still pending")).unwrap();
    let tail = kernel.stream_tail(&path).unwrap();
    assert!(tail > second);
    let (raw, end) = receiver.poll_conversation("sender", 0, 0).unwrap();
    assert_eq!(raw.len(), 3);
    assert_eq!(raw[0], first);
    assert_eq!(raw[1], first);
    assert_eq!(raw[2].body, "still pending");
    assert_eq!(end, tail as u64);
    // Reconstruct a staging copy of the original sender's pending records
    // from the two real frames whose replies we treat as lost. Close it
    // before capture and reopen it only on the isolated destination.
    #[cfg(a2a_restore)]
    let staged = outboxes.path().join("staged");
    #[cfg(a2a_restore)]
    {
        let copies = SendOutbox::new(&staged);
        copies.queue(&raw[0]).unwrap();
        copies.queue(&raw[2]).unwrap();
    }
    assert!(FrozenStream::capture(&kernel, [&a, &b], second).is_err());
    let snapshot = FrozenStream::capture(&kernel, [&a, &b], tail).unwrap();
    let left = sender.read_position("receiver").unwrap();
    let right = receiver.read_position("sender").unwrap();
    assert_eq!(left, Some(second as u64));
    assert_eq!(right, Some(boundary as u64));
    assert_eq!(kernel.stream_tail(&path).unwrap(), tail);
    #[cfg(a2a_restore)]
    let pending = receiver.unread_frames("sender").unwrap();
    drop((sender, receiver, kernel));
    let import = snapshot.prepare().unwrap();
    assert_eq!(
        import.positions(),
        Positions {
            frames: 3,
            next: [2, 1]
        }
    );
    #[cfg(a2a_restore)]
    {
        let last = pending.frames().last().unwrap();
        assert_eq!(last.end(), tail as u64);
        assert_eq!(last.records().len(), 1);
        assert_eq!(last.records()[0].envelope(), &raw[2]);
        restore_and_receive(&import, &last.records()[0], &staged);
    }
}

/// Feed the exact capture to an isolated Raft WAL. The first two positions
/// differ, and each receiver must retire its own echo without showing it.
#[cfg(a2a_restore)]
fn restore_and_receive(
    import: &a2a::migration::Import<'_>,
    pending: &runtime::mailbox::MailboxRecord,
    staged: &std::path::Path,
) {
    use kernel::kernel::OperationContext;
    use runtime::agent_operation_context;
    use runtime::send_outbox::SendOutbox;

    let root = tempfile::tempdir().unwrap();
    let manager = nexus_raft::ZoneManager::isolated(root.path().to_str().unwrap()).unwrap();
    let zone = manager.create_zone("root").unwrap();
    assert!(zone.wait_for_leader(Duration::from_secs(10)));
    manager.allow_storage_upgrade();
    let kernel = Arc::new(Kernel::new());
    let ops = Arc::new(transport::federation::FederationClient::new(
        kernel.runtime().handle().clone(),
        None,
    ));
    Arc::new(nexus_raft::distributed_coordinator::RaftDistributedCoordinator::new())
        .install_with_kernel(
            manager.clone(),
            manager.runtime_handle(),
            "127.0.0.1:0",
            &kernel,
            ops,
        );
    kernel.vfs_router_arc().add_mount("/", "root", None, false);
    kernel
        .bring_up_services(vec![a2a::service_decl(true)])
        .unwrap();
    let admin = OperationContext::new("owner", "root", true, None, true);
    a2a::ensure_durable_conversation(kernel.as_ref(), &admin, "sender", "receiver").unwrap();
    let a = agent_operation_context("owner", "root", "sender");
    let b = agent_operation_context("owner", "root", "receiver");
    let restore = || {
        let left = a2a::Receiver::claim(&kernel, &a, 60).unwrap().unwrap();
        let right = a2a::Receiver::claim(&kernel, &b, 60).unwrap().unwrap();
        let result = import.restore([&left, &right]);
        assert!(left.release().unwrap());
        assert!(right.release().unwrap());
        result
    };
    assert_eq!(restore().unwrap(), import.positions());
    assert_eq!(restore().unwrap(), import.positions());
    reconcile_frozen_outbox(&kernel, staged, pending);
    // Recheck the entire keyed history and both original reader positions.
    assert_eq!(restore().unwrap(), import.positions());

    let open = |actor: &str| {
        let desc = descriptor(actor);
        let backend = KernelFsBackend::for_agent_descriptor(Arc::clone(&kernel), &desc, "/");
        let storage = a2a::PeerStorage::VfsStreamV1;
        let streams = Mailbox::for_cohost(Arc::new(backend), actor.into(), true, storage)
            .unwrap()
            .with_outbox(SendOutbox::new(root.path().join(actor)));
        Arc::new(streams)
    };
    let sender = open("sender");
    let path = sender.transcript_path("receiver");
    sender.send(pending.envelope().clone()).unwrap();
    assert_eq!(kernel.stream_tail(&path).unwrap(), 3);
    let from = sender.try_receive().unwrap().unwrap();
    let sent = from.unread_frames("receiver").unwrap();
    assert_eq!(sent.start(), 3);
    assert!(sent.frames().is_empty());
    drop(from);

    let receive = || open("receiver").try_receive().unwrap().unwrap();
    let first = receive();
    assert_eq!(first.list_conversations().unwrap(), ["sender"]);
    let echo = first.unread_frames("sender").unwrap();
    assert_eq!(echo.start(), 2);
    assert!(echo.frames().is_empty());
    let check = |owner: &runtime::mailbox::MailboxReceiver| {
        let page = owner.unread_frames("sender").unwrap();
        assert_eq!(page.frames().len(), 1);
        let frame = &page.frames()[0];
        assert_eq!((frame.start(), frame.end()), (2, 3));
        assert_eq!(frame.records().len(), 1);
        assert_eq!(frame.records()[0].envelope(), pending.envelope());
        assert_eq!(frame.records()[0].delivery_id(), pending.delivery_id());
        frame.receipt().unwrap().clone()
    };
    let old = check(&first);
    drop(first);
    let resumed = receive();
    let refused = CommitOutcome::Refused(CommitRefusalReason::PositionMoved);
    let commit = |receipt| resumed.commit_through("sender", 2..3, receipt).unwrap();
    assert_eq!(commit(Some(&old)), refused);
    let fresh = check(&resumed);
    assert_ne!(old, fresh);
    assert_eq!(commit(Some(&old)), refused);
    assert_eq!(commit(None), refused);
    assert_eq!(check(&resumed), fresh);
    assert_eq!(commit(Some(&fresh)), CommitOutcome::Committed);
    drop(resumed);
    let Err(kernel::kernel::KernelError::NotCommitted(reason)) = restore() else {
        panic!("expected a clean refusal of the stale snapshot");
    };
    assert!(reason.contains("consumed beyond the snapshot"));
    let end = receive().unread_frames("sender").unwrap();
    assert_eq!(end.start(), 3);
    assert!(end.frames().is_empty());
    assert_eq!(kernel.stream_tail(&path).unwrap(), 3);
    println!("FROZEN_PAIR_RESTORE_OK mapped=2,1 retried=1 pending=2..3 resumed=1 committed=3");
}

#[cfg(a2a_restore)]
fn reconcile_frozen_outbox(
    kernel: &Arc<Kernel>,
    staged: &std::path::Path,
    pending: &runtime::mailbox::MailboxRecord,
) {
    use runtime::send_outbox::{SendOutbox, SendOutcome};

    let owner = |actor: &str| {
        KernelFsBackend::for_agent_descriptor(Arc::clone(kernel), &descriptor(actor), "/")
    };
    let writer = owner("sender");
    let queue = SendOutbox::new(staged);
    let original = queue.list().unwrap();
    assert_eq!(original.len(), 2);
    let last = pending.envelope();
    assert_eq!(&original[1].envelope, last);
    // "same" exists under both writers, at different positions.
    let wrong = owner("receiver");
    assert!(queue.reconcile_restored(&wrong, "receiver").is_err());
    let mut other = descriptor("sender");
    other.owner_id = "other-owner".into();
    let other = KernelFsBackend::for_agent_descriptor(Arc::clone(kernel), &other, "/");
    assert_eq!(queue.reconcile_restored(&other, "receiver").unwrap(), None);
    assert_eq!(queue.list().unwrap(), original);
    assert!(queue.take_settled().is_empty());

    let scratch = tempfile::tempdir().unwrap();
    let conflict = SendOutbox::new(scratch.path().join("conflict"));
    let mut altered = last.clone();
    altered.body.push('!');
    conflict.queue(&altered).unwrap();
    assert!(conflict.reconcile_restored(&writer, "receiver").is_err());
    assert_eq!(conflict.list().unwrap()[0].envelope, altered);
    assert!(conflict.take_settled().is_empty());

    let held = SendOutbox::new(scratch.path().join("held"));
    let mut absent = last.clone();
    absent.send_id = Some("absent".into());
    held.queue(&absent).unwrap();
    held.queue(last).unwrap();
    let blocked = held.list().unwrap();
    assert_eq!(blocked.len(), 2);
    assert_eq!(held.reconcile_restored(&writer, "receiver").unwrap(), None);
    assert_eq!(held.list().unwrap(), blocked);
    assert!(held.take_settled().is_empty());

    for entry in original {
        let reopened = SendOutbox::new(staged);
        let id = reopened.reconcile_restored(&writer, "receiver").unwrap();
        assert_eq!(id.as_deref(), Some(entry.send_id()));
        let reports = queue.take_settled();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].send_id, entry.send_id());
        assert_eq!(reports[0].outcome, SendOutcome::Delivered);
        assert_eq!(reports[0].attempts, 1);
    }
    assert!(queue.list().unwrap().is_empty());
    assert_eq!(queue.reconcile_restored(&writer, "receiver").unwrap(), None);
    assert!(queue.take_settled().is_empty());
    println!(
        "FROZEN_OUTBOX_OK confirmed=2 wrong_writer=1 wrong_owner=1 changed=1 held=2 retries=0"
    );
}

#[test]
fn reconnect_checks_both_contacts_without_retaining_the_previous_backend() {
    // Two isolated mounts make any reliance on the old contact links visible.
    // No pending request or consumer position moves between the stores.
    let first = mounted_kernel();
    let second = mounted_kernel();
    let initial = connection(&first, "sender");
    let old = Arc::downgrade(&initial);
    let active = Arc::new(Mutex::new(initial));
    let source = Arc::clone(&active);
    let scratch = tempfile::tempdir().unwrap();
    let queue = runtime::send_outbox::SendOutbox::new(scratch.path());
    let sender = Mailbox::daemon_resolving("sender".into(), move || {
        Ok(Arc::clone(&source.lock().unwrap()))
    })
    .with_outbox(queue.clone());
    sender.send(note("before")).unwrap();
    *active.lock().unwrap() = connection(&second, "sender");
    assert!(old.upgrade().is_none());
    sender.send(note("after")).unwrap();
    assert_eq!(queue.list().unwrap().len(), 0);
    for (kernel, body) in [(&first, "before"), (&second, "after")] {
        let receiver = mailbox(kernel, "receiver");
        let writer = mailbox(kernel, "sender");
        assert_eq!(writer.list_conversations().unwrap(), ["receiver"]);
        assert_eq!(receiver.list_conversations().unwrap(), ["sender"]);
        let messages = receiver.read_conversation("sender").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, body);
    }
}

#[test]
fn legacy_record_identity_uses_committed_kernel_positions() {
    let kernel = Arc::new(Kernel::new());
    kernel.vfs_router_arc().add_mount(
        "/",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    let backend = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(&kernel),
        &planted("sender"),
        "/",
    ));
    let sender = Mailbox::daemon_absolute(backend.clone(), "sender".into());
    let receiver = Mailbox::daemon_absolute(backend.clone(), "receiver".into());
    let path = sender.transcript_path("receiver");
    backend
        .create_dir_all(
            std::path::Path::new(&path)
                .parent()
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
    kernel.create_stream(&path, 1 << 20).unwrap();
    sender.ensure_conversation("receiver").unwrap();
    assert!(
        backend.is_append_stream(&path).unwrap(),
        "exercise real DT_STREAM"
    );
    let raw = br#"{"from":"sender","to":"receiver","body":"identical legacy"}"#;
    backend.append(&path, raw).unwrap();
    let (first, cursor) = receiver.poll_conversation_records("sender", 0, 0).unwrap();
    assert_eq!(first.len(), 1);
    backend.append(&path, raw).unwrap();
    let (both, _) = receiver.poll_conversation_records("sender", 0, 0).unwrap();
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].envelope(), both[1].envelope());
    assert_eq!(first[0].delivery_id(), both[0].delivery_id());
    assert_ne!(both[0].delivery_id(), both[1].delivery_id());
    let (resumed, _) = receiver
        .poll_conversation_records("sender", cursor, 0)
        .unwrap();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].delivery_id(), both[1].delivery_id());
}

/// One stream append is one frame, however many records it holds: it is
/// offered whole, both records keep distinct identities, and one commit to the
/// frame's end acknowledges both.
#[test]
fn a_multi_record_stream_frame_is_offered_and_committed_whole() {
    let kernel = Arc::new(Kernel::new());
    kernel.vfs_router_arc().add_mount(
        "/",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    let backend = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(&kernel),
        &planted("sender"),
        "/",
    ));
    let sender = Mailbox::daemon_absolute(backend.clone(), "sender".into());
    let receiver = Mailbox::daemon_absolute(backend.clone(), "receiver".into());
    let path = sender.transcript_path("receiver");
    backend
        .create_dir_all(
            std::path::Path::new(&path)
                .parent()
                .unwrap()
                .to_str()
                .unwrap(),
        )
        .unwrap();
    kernel.create_stream(&path, 1 << 20).unwrap();
    sender.ensure_conversation("receiver").unwrap();
    assert!(
        backend.is_append_stream(&path).unwrap(),
        "exercise real DT_STREAM"
    );
    let two = b"{\"from\":\"sender\",\"to\":\"receiver\",\"body\":\"one\"}\n\
{\"from\":\"sender\",\"to\":\"receiver\",\"body\":\"two\"}\n";
    backend.append(&path, two).unwrap();
    let single = br#"{"from":"sender","to":"receiver","body":"three"}"#;
    backend.append(&path, single).unwrap();

    let unread = receiver.unread_frames("sender").unwrap();
    assert_eq!(unread.start(), 0);
    let frames = unread.frames();
    assert_eq!(frames.len(), 2);
    let bodies: Vec<_> = frames[0]
        .records()
        .iter()
        .map(|record| record.envelope().body.clone())
        .collect();
    assert_eq!(bodies, ["one", "two"]);
    assert_ne!(
        frames[0].records()[0].delivery_id(),
        frames[0].records()[1].delivery_id()
    );
    assert_eq!(frames[0].end(), frames[1].start());
    assert_eq!(frames[1].records().len(), 1);

    assert_eq!(
        receiver
            .commit_through("sender", unread.start(), frames[0].end())
            .unwrap(),
        CommitOutcome::Committed
    );
    let rest = receiver.unread_frames("sender").unwrap();
    assert_eq!(rest.start(), frames[0].end());
    assert_eq!(rest.frames().len(), 1);
    assert_eq!(rest.frames()[0].records()[0].envelope().body, "three");
    assert_eq!(
        receiver
            .commit_through("sender", unread.start(), frames[1].end())
            .unwrap(),
        CommitOutcome::Refused(CommitRefusalReason::PositionMoved)
    );
    assert_eq!(
        receiver
            .commit_through("sender", rest.start(), frames[1].end())
            .unwrap(),
        CommitOutcome::Committed
    );
    assert!(receiver
        .unread_frames("sender")
        .unwrap()
        .frames()
        .is_empty());
    assert_eq!(
        receiver
            .commit_through("sender", rest.start(), frames[1].end())
            .unwrap(),
        CommitOutcome::Already
    );
}

/// On the kernel backend too, a held reader refuses a commit.
#[test]
fn a_kernel_commit_is_refused_while_the_reader_is_held() {
    let (_sender, receiver) = pair();
    let end = receiver.unread_frames("sender").unwrap().frames()[0].end();
    let held = receiver.read_unread("sender").unwrap().unwrap();
    assert_eq!(
        receiver.commit_through("sender", 0, end).unwrap(),
        CommitOutcome::Refused(CommitRefusalReason::LeaseLost)
    );
    drop(held);
    assert_eq!(
        receiver.commit_through("sender", 0, end).unwrap(),
        CommitOutcome::Committed
    );
    assert_eq!(receiver.read_position("sender").unwrap(), Some(end));
}

/// One send appended at two positions, as a retry of an unconfirmed append
/// can leave it, is handed to the consumer once.
#[test]
fn one_send_at_two_positions_is_delivered_once() {
    let (sender, receiver) = pair();
    let receiver = Receiver::start(receiver, |_| true);
    receiver.wait_for(|offered| offered == ["durable delivery"]);
    let mut retried = note("retried");
    retried.send_id = Some("retried-send".into());
    sender.send(retried.clone()).unwrap();
    receiver.wait_for(|offered| offered.len() == 2);
    sender.send(note("between")).unwrap();
    sender.send(retried).unwrap();
    sender.send(note("last")).unwrap();
    receiver.wait_for(|offered| offered.last().is_some_and(|body| body == "last"));
    assert_eq!(
        receiver.stop(),
        ["durable delivery", "retried", "between", "last"]
    );
}

/// A batch the consumer refuses part of is read again, and only what it
/// refused is offered again: what it accepted the first time it already has.
#[test]
fn a_refused_batch_is_read_again_without_repeating_what_was_accepted() {
    let (sender, receiver) = pair();
    sender.send(note("accepted")).unwrap();
    sender.send(note("refused once")).unwrap();
    let receiver = Receiver::start(receiver, |offered| {
        offered.last().map(String::as_str) != Some("refused once")
            || offered
                .iter()
                .filter(|body| *body == "refused once")
                .count()
                > 1
    });
    receiver.wait_for(|offered| offered.len() == 4);
    sender.send(note("after the batch")).unwrap();
    receiver.wait_for(|offered| offered.last().is_some_and(|body| body == "after the batch"));
    assert_eq!(
        receiver.stop(),
        [
            "durable delivery",
            "accepted",
            "refused once",
            "refused once",
            "after the batch"
        ]
    );
}

/// The sends a receiver delivered and committed are remembered across its
/// restart, so a retry of one that lands afterwards is not offered again.
#[test]
fn delivered_sends_are_remembered_across_a_receiver_restart() {
    let kernel = mounted_kernel();
    let sender = mailbox(&kernel, "sender");
    let mut retried = note("before the restart");
    retried.send_id = Some("restart-send".into());
    sender.send(retried.clone()).unwrap();
    let first = Receiver::start(mailbox(&kernel, "receiver"), |_| true);
    first.wait_for(|offered| offered == ["before the restart"]);
    assert_eq!(first.stop(), ["before the restart"]);

    sender.send(retried).unwrap();
    sender.send(note("after the restart")).unwrap();
    let second = Receiver::start(mailbox(&kernel, "receiver"), |_| true);
    second.wait_for(|offered| {
        offered
            .last()
            .is_some_and(|body| body == "after the restart")
    });
    assert_eq!(second.stop(), ["after the restart"]);
}
