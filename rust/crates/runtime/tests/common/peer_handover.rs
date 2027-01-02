//! One transcript shared by a pulling client and the native background receiver.
use runtime::agent_mailbox::MailboxEnvelope;
use runtime::mailbox::{spawn_inbox_record_poller, CommitOutcome, Mailbox};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

struct Worker {
    stop: runtime::HookAbortSignal,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.abort();
        if let Some(thread) = self.thread.take() {
            let joined = thread.join();
            if !std::thread::panicking() {
                joined.unwrap();
            }
        }
    }
}

/// Start with an empty unread prefix. Observe actual deliveries, never a timer
/// or an empty channel as the only evidence that a commit took effect.
pub fn exercise(sender: &Mailbox, mut note: MailboxEnvelope, connect: impl Fn() -> Arc<Mailbox>) {
    let peer = sender.self_id();
    note.send_id = None;
    sender.send(note.clone()).unwrap();
    let pull = connect().try_receive().unwrap().expect("pull receiver");
    let deadline = Instant::now() + WAIT;
    let (initial_id, after_first) = loop {
        let page = pull.unread_frames(peer).unwrap();
        if let Some(frame) = page.frames().first() {
            assert_eq!(frame.records().len(), 1);
            let record = &frame.records()[0];
            assert_eq!(record.envelope().body, note.body);
            break (record.delivery_id().to_owned(), frame.end());
        }
        assert!(
            Instant::now() < deadline,
            "first frame never became visible"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    drop(pull); // No receipt. The native consumer must see the same record.

    let stop = runtime::HookAbortSignal::new();
    let (sent, offers) = mpsc::channel();
    let worker = Worker {
        stop: stop.clone(),
        thread: Some(spawn_inbox_record_poller(
            connect(),
            200,
            "peer-handover",
            stop.clone(),
            move |record| {
                let (answer, result) = mpsc::channel();
                sent.send((
                    record.delivery_id().to_owned(),
                    record.envelope().body.clone(),
                    answer,
                ))
                .is_ok()
                    && result.recv_timeout(WAIT).unwrap_or(false)
            },
        )),
    };
    let receive = || offers.recv_timeout(WAIT).expect("native delivery");
    let (id, body, refuse) = receive();
    assert_eq!(id, initial_id);
    assert_eq!(body, note.body);
    assert!(connect().try_receive().unwrap().is_none());
    refuse.send(false).unwrap();
    let (again, _, accept) = receive();
    assert_eq!(again, initial_id);
    accept.send(true).unwrap();

    // Identical content, independently issued by the same peer. Its arrival
    // proves the previous delivery completed. Stop with this one outstanding.
    sender.send(note.clone()).unwrap();
    let (second, body, interrupted) = receive();
    assert_ne!(second, initial_id);
    assert_eq!(body, note.body);
    assert!(connect().try_receive().unwrap().is_none());
    stop.abort();
    drop(interrupted);
    drop(worker);

    let pull = connect().try_receive().unwrap().expect("receiver released");
    let rest = pull.unread_frames(peer).unwrap();
    assert_eq!(rest.start(), after_first);
    assert_eq!(rest.frames().len(), 1);
    let frame = &rest.frames()[0];
    assert_eq!(frame.records().len(), 1);
    assert_eq!(frame.records()[0].delivery_id(), second);
    let interval = rest.start()..frame.end();
    let committed = pull.commit_through(peer, interval, frame.receipt());
    assert_eq!(committed.unwrap(), CommitOutcome::Committed);
    drop(pull);
    let reopened = connect().try_receive().unwrap().unwrap();
    let end = reopened.unread_frames(peer).unwrap();
    assert_eq!(end.start(), frame.end());
    assert!(end.frames().is_empty());
}
