//! Peer-messaging health reaches the terminal as state, not raw errors. An
//! outage that heals within the grace period stays silent. A longer one shows
//! in the footer until receiving recovers. `/status` reports the current
//! health beside the historical last error, which survives recovery, and how
//! many sends wait for a retry.
//!
//! The receiving failures are real: the agent's conversation list is replaced
//! by a regular file, so the receiver's discovery `read_dir` fails on every
//! platform, or a directory takes the place of its receiver seat, so the seat
//! cannot be claimed.

mod common;
#[path = "support/status_command.rs"]
mod status_command;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::TestEnv;
use pty_expect::PtySession;
use runtime::mailbox::{local_pair_root_in, InboxConvention};
use runtime::send_outbox::{QueuedSend, SendOutbox, SendOutcome};

const AGENT: &str = "health-recipient";
/// Long enough that a blip observed and repaired at once stays inside it.
const GRACE: Duration = Duration::from_secs(10);
const SCOPE: &str = "conversation discovery";

/// The receiver's conversation list on disk, breakable and repairable.
struct ConversationList {
    dir: PathBuf,
    aside: PathBuf,
}

impl ConversationList {
    fn of(env: &TestEnv) -> Self {
        let root = local_pair_root_in(env.config_home());
        let dir = PathBuf::from(
            InboxConvention::new(root.to_string_lossy().into_owned()).chat_list_dir(AGENT),
        );
        Self {
            aside: dir.with_extension("aside"),
            dir,
        }
    }

    fn break_listing(&self) {
        if self.dir.is_dir() {
            std::fs::rename(&self.dir, &self.aside).unwrap();
        }
        std::fs::create_dir_all(self.dir.parent().unwrap()).unwrap();
        std::fs::write(&self.dir, b"not a directory").unwrap();
    }

    fn repair(&self) {
        std::fs::remove_file(&self.dir).unwrap();
        if self.aside.exists() {
            std::fs::rename(&self.aside, &self.dir).unwrap();
        }
    }
}

/// The agent's receiver seat on disk.
fn seat(env: &TestEnv) -> PathBuf {
    local_pair_root_in(env.config_home())
        .join("agents")
        .join(AGENT)
        .join("receiver.lock")
}

/// The agent's queued sends, where its session keeps them.
fn outbox(env: &TestEnv) -> SendOutbox {
    let root = local_pair_root_in(env.config_home());
    let namespace = InboxConvention::new(root.to_string_lossy().into_owned()).agents_dir();
    SendOutbox::in_config_home(env.config_home(), &namespace, AGENT)
}

fn start(env: &TestEnv) -> PtySession {
    let mut session = spawn(env);
    status_until(&mut session, "the receiver starts healthy", |status| {
        status.receiving && status.health == "ok"
    });
    session
}

fn spawn(env: &TestEnv) -> PtySession {
    let settings_path = env.config_home().join("settings.json");
    let mut settings: serde_json::Value = std::fs::read_to_string(&settings_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    settings["agentName"] = serde_json::json!(AGENT);
    std::fs::write(&settings_path, settings.to_string()).unwrap();
    let grace = GRACE.as_millis().to_string();
    let mut session = env.spawn_with_env(
        &["--permission-mode", "read-only"],
        &[
            // The default REPL; the harness otherwise selects the legacy one,
            // which has no footer.
            ("SUDOCODE_INTERRUPT_QUEUE_MODE", "queue"),
            ("SUDOCODE_A2A_DEGRADED_GRACE_MS", grace.as_str()),
        ],
    );
    session.resize(60, 160).unwrap();
    session
}

struct Status {
    receiving: bool,
    health: String,
    sending: String,
    failing_detail: bool,
    history: bool,
    footer: String,
}

fn status(session: &mut PtySession) -> Status {
    status_command::run(session, common::DEFAULT_TIMEOUT);
    let screen = common::expect_screen_settled(
        session,
        |screen| {
            screen.contains("Peers")
                && screen.contains("  Health ")
                && common::input_line_of(screen).is_empty()
        },
        common::DEFAULT_TIMEOUT,
        "status report returns to an empty prompt",
    );
    let last = |label: &str| {
        screen
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with(label))
            .map_or_default(|line| line.trim_start()[label.len()..].trim().to_string())
    };
    Status {
        receiving: last("Receiver").starts_with("receiving"),
        health: last("Health"),
        sending: last("Sending"),
        failing_detail: screen.contains(&format!("    {SCOPE}: list conversations at")),
        history: !last("Last RX error").is_empty(),
        footer: common::input_and_footer_of(&screen).unwrap_or_default(),
    }
}

fn status_until(session: &mut PtySession, what: &str, done: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + GRACE * 4;
    loop {
        let status = status(session);
        if done(&status) {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: last status health={:?} footer={:?}\n{}",
            status.health,
            status.footer,
            session.render(common::screen_contents)
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn finish(mut session: PtySession) {
    session.send("/exit\r").unwrap();
    assert_eq!(session.expect_eof().unwrap(), 0);
}

#[test]
fn outage_shorter_than_the_grace_period_stays_silent() {
    let env = TestEnv::new_mock("a2a-health-blip");
    let mut session = start(&env);
    let list = ConversationList::of(&env);
    let broken = Instant::now();
    list.break_listing();
    // Observed, not merely assumed: the report names the failing scope while
    // health stays ok, because the outage is younger than the grace period.
    let seen = status_until(
        &mut session,
        "the receiver observes the failure",
        |status| status.health.starts_with("ok; retrying") && status.health.contains(SCOPE),
    );
    assert!(
        broken.elapsed() < GRACE,
        "the blip outlasted the grace period, so this run proves nothing"
    );
    assert!(!seen.footer.contains("A2A:"), "footer: {}", seen.footer);
    list.repair();
    let healed = status_until(&mut session, "receiving recovers", |status| {
        status.health == "ok"
    });
    assert!(!healed.footer.contains("A2A:"), "footer: {}", healed.footer);
    finish(session);
}

#[test]
fn persistent_outage_is_shown_until_receiving_recovers() {
    let env = TestEnv::new_mock("a2a-health-persistent");
    let mut session = start(&env);
    let list = ConversationList::of(&env);
    list.break_listing();
    let degraded = status_until(
        &mut session,
        "health degrades after the grace period",
        |status| status.health.starts_with("degraded:") && status.footer.contains("A2A:"),
    );
    assert!(
        degraded.health.contains(SCOPE),
        "health: {}",
        degraded.health
    );
    assert!(
        degraded.failing_detail,
        "the failing scope's detail is listed"
    );
    assert!(
        degraded.footer.contains(&format!("A2A: {SCOPE} failing")),
        "footer: {}",
        degraded.footer
    );
    list.repair();
    // No restart: the footer clears itself and the report returns to ok, while
    // the historical last error stays inspectable.
    let healed = status_until(
        &mut session,
        "health recovers without a restart",
        |status| status.health == "ok" && !status.footer.contains("A2A:"),
    );
    assert!(healed.history, "the last receiver error is kept as history");
    finish(session);
}

#[test]
fn a_receiver_seat_that_cannot_be_claimed_is_shown_until_it_can() {
    let env = TestEnv::new_mock("a2a-health-seat");
    let seat = seat(&env);
    std::fs::create_dir_all(&seat).unwrap();
    let mut session = spawn(&env);
    let degraded = status_until(
        &mut session,
        "an unclaimable seat degrades after the grace period",
        |status| {
            status.health.starts_with("degraded:")
                && status.footer.contains("A2A: receiver seat failing")
        },
    );
    assert!(!degraded.receiving, "nothing receives without the seat");
    std::fs::remove_dir(&seat).unwrap();
    let healed = status_until(
        &mut session,
        "the seat is claimed once it can be",
        |status| status.receiving && status.health == "ok" && !status.footer.contains("A2A:"),
    );
    assert_eq!(healed.sending, "ok");
    finish(session);
}

#[test]
fn queued_sends_are_shown_until_the_queue_empties() {
    let env = TestEnv::new_mock("a2a-health-sending");
    let mut session = start(&env);
    // Planted rather than provoked: this test is about what the terminal shows.
    // A send over the same-machine disk mailbox is never queued or retried, so
    // the record stays until the test settles it.
    let outbox = outbox(&env);
    outbox
        .queue(&runtime::agent_mailbox::MailboxEnvelope {
            send_id: Some("planted-send".into()),
            delivery: runtime::turn_input::InputDelivery::Steer,
            from: AGENT.into(),
            to: "away-peer".into(),
            body: "hello".into(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: runtime::agent_mailbox::kinds::MESSAGE.into(),
            request_id: None,
        })
        .unwrap();
    let queued = outbox.list().unwrap().remove(0);
    let waited = QueuedSend {
        first_attempt_secs: queued.first_attempt_secs - 600,
        ..queued
    };
    // Seed the age in the fixture itself. A retry cannot change the original
    // enqueue time by supplying a different snapshot to bump().
    let record = std::fs::read_dir(env.config_home().join("a2a-outbox"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join(AGENT)
        .join("planted-send.json");
    assert!(record.is_file());
    std::fs::write(&record, serde_json::to_vec(&waited).unwrap()).unwrap();
    outbox.bump(&waited, waited.first_attempt_secs).unwrap();
    let degraded = status_until(&mut session, "the waiting send is shown", |status| {
        status.sending.starts_with("degraded: 1 queued for retry")
            && status.footer.contains("A2A: 1 send queued for 10m")
    });
    assert_eq!(degraded.health, "ok", "receiving is unaffected");
    let invalid = record.with_file_name("unreadable.json");
    std::fs::create_dir(&invalid).unwrap();
    let unavailable = status_until(&mut session, "the outbox error is visible", |status| {
        status.sending == "failing: outbox unreadable"
            && status.footer.contains("A2A: outbox unreadable")
    });
    assert_eq!(unavailable.health, "ok");
    std::fs::remove_dir(&invalid).unwrap();
    status_until(
        &mut session,
        "the original send is visible again",
        |status| {
            status.sending.starts_with("degraded: 1 queued for retry")
                && status.footer.contains("A2A: 1 send queued for")
        },
    );
    let left = outbox.list().unwrap().remove(0);
    outbox.settle(&left, SendOutcome::Delivered).unwrap();
    status_until(
        &mut session,
        "the tip clears once the queue empties",
        |status| status.sending == "ok" && !status.footer.contains("A2A:"),
    );
    finish(session);
}
