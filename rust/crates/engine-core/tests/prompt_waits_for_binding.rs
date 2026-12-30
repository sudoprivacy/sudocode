//! A direct prompt or direct tool call that arrives while an interaction
//! binding is in flight waits for it. The host here keeps the binding open
//! exactly as long as a test wants, which is what slow session storage does to
//! a real one.
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once};
use std::time::Duration;

use engine_core::{DirectToolError, EngineDelegate, EngineHandle, EngineSession};
use engine_events::{
    ContentBlock, EngineCommand, EngineEvent, EngineState, InputAction, InteractionAction,
    InteractionDeliveryOwner, ManagementContext, PermissionMode, TurnComplete,
};
use runtime::session_interactions::InteractionJournal;
use runtime::{
    HookAbortSignal, PermissionPrompter, QuestionPrompter, RuntimeError, RuntimeObserver,
};

const PATIENCE: Duration = Duration::from_secs(20);
const CONFIGURE: u64 = 1;
const BUSY: &str = "Interaction control is still changing the session; retry this operation";
const DIRECT: u64 = 50;
/// What this host's direct tool answers once a call has reached it.
const TOOL_ANSWER: &str = "the test tool ran and has nothing to return";

struct SlowStorage {
    journal: Arc<InteractionJournal>,
    /// Hold the next binding or manual compaction until the test releases it.
    hold: AtomicBool,
    entered: mpsc::Sender<()>,
    end: Mutex<mpsc::Receiver<Result<(), String>>>,
    ran: Mutex<Vec<String>>,
    abort: HookAbortSignal,
}

impl SlowStorage {
    fn wait_for_release(&self) -> Result<(), String> {
        self.entered.send(()).unwrap();
        self.end
            .lock()
            .unwrap()
            .recv_timeout(PATIENCE)
            .map_err(|error| format!("the test never released storage: {error}"))?
    }
}

impl EngineDelegate for SlowStorage {
    fn interaction_journal(&self) -> Result<Option<Arc<InteractionJournal>>, String> {
        if self.hold.swap(false, Ordering::SeqCst) {
            self.wait_for_release()?;
        }
        Ok(Some(self.journal.clone()))
    }

    fn run_turn(
        &self,
        blocks: Vec<ContentBlock>,
        observer: &mut dyn RuntimeObserver,
        _prompter: &mut dyn PermissionPrompter,
    ) -> Result<TurnComplete, RuntimeError> {
        observer.on_prompt_committed();
        let text = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        self.ran.lock().unwrap().push(text);
        Ok(TurnComplete {
            iterations: 0,
            turn_usage: runtime::TokenUsage::default(),
            session_usage: runtime::TokenUsage::default(),
            cancelled: false,
            response_model: None,
            auto_compaction: None,
        })
    }

    fn run_management(
        &self,
        line: &str,
        _build: &ManagementContext,
        observer: &mut dyn RuntimeObserver,
    ) -> Result<bool, RuntimeError> {
        self.ran.lock().unwrap().push(line.to_owned());
        if line == "/compact" && self.hold.swap(false, Ordering::SeqCst) {
            let mut report = runtime::CompactionProgress::started("manual", 576);
            report.status = runtime::CompactionStatus::Failed;
            observer.on_compaction(&report);
            self.wait_for_release().map_err(RuntimeError::new)?;
            return Err(RuntimeError::new("protected history"));
        }
        Ok(false)
    }

    fn run_direct_tool(
        &self,
        name: &str,
        _input: &str,
        _prompter: &mut dyn PermissionPrompter,
    ) -> Result<runtime::external_a2a::ExternalToolResult, DirectToolError> {
        self.ran.lock().unwrap().push(name.to_owned());
        Err(DirectToolError::Refused(TOOL_ANSWER.into()))
    }

    fn set_question_prompter(&self, _prompter: Box<dyn QuestionPrompter>) {}

    fn abort_signal(&self) -> HookAbortSignal {
        self.abort.clone()
    }

    fn set_model(&self, model: &str) -> Result<(String, Vec<String>), String> {
        Ok((model.to_owned(), Vec::new()))
    }

    fn set_permission_mode(&self, _mode: PermissionMode) -> Result<(), String> {
        Ok(())
    }

    fn handle_slash_command(&self, line: &str) -> Result<String, String> {
        Ok(line.to_owned())
    }

    fn close(&self) {}
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An engine whose binding has reached storage and stays there.
struct Binding {
    host: Arc<SlowStorage>,
    engine: EngineHandle,
    entered: mpsc::Receiver<()>,
    end: mpsc::Sender<Result<(), String>>,
    _session: runtime::Session,
    _scratch: Scratch,
}

impl Binding {
    fn start(label: &str) -> Self {
        static EXPERIMENT: Once = Once::new();
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        EXPERIMENT.call_once(|| {
            std::env::set_var("SUDOCODE_EXPERIMENT_NONBLOCKING_INTERACTIONS", "1");
        });
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "engine-binding-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        )));
        std::fs::create_dir_all(&scratch.0).unwrap();
        let session =
            runtime::Session::new().with_persistence_path(scratch.0.join("session.jsonl"));
        let journal = InteractionJournal::open(&session, &scratch.0).unwrap();
        let (entered_tx, entered) = mpsc::channel();
        let (end, end_rx) = mpsc::channel();
        let host = Arc::new(SlowStorage {
            journal,
            hold: AtomicBool::new(false),
            entered: entered_tx,
            end: Mutex::new(end_rx),
            ran: Mutex::default(),
            abort: HookAbortSignal::default(),
        });
        let session = Self {
            engine: EngineSession::spawn(host.clone()),
            host,
            entered,
            end,
            _session: session,
            _scratch: scratch,
        };
        session.hold(configure(CONFIGURE));
        session
    }

    fn send(&self, command: EngineCommand) {
        self.engine.commands.send(command).unwrap();
    }

    fn queue_compact(&self) {
        self.send(EngineCommand::Input {
            id: 2,
            action: InputAction::QueueCommand {
                client_id: "compact".into(),
                command: engine_events::QueuedCommand {
                    text: "/compact".into(),
                    display: "/compact".into(),
                    pasted: Vec::new(),
                },
                delivery: engine_events::InputDelivery::Queue,
            },
        });
    }

    /// Send a command that stays in storage until the test releases it.
    fn hold(&self, command: EngineCommand) {
        self.host.hold.store(true, Ordering::SeqCst);
        self.send(command);
        self.entered
            .recv_timeout(PATIENCE)
            .expect("the command never reached storage");
    }

    /// End the first binding: the session is enabled and idle.
    fn enabled(self) -> Self {
        self.end.send(Ok(())).unwrap();
        self.events_until(|event| answers(event, CONFIGURE));
        self
    }

    /// Keep a settings rebind behind the same idle lifecycle a host holds.
    fn blocked_rebind(label: &str) -> Self {
        let session = Self::start(label).enabled();
        session.send(EngineCommand::Input {
            id: 2,
            action: InputAction::AcquireLifecycle {
                token: 7,
                allow_inputs: true,
                after_turn: false,
            },
        });
        session.send(EngineCommand::SetModel {
            model: "another".into(),
        });
        session
    }

    fn release_host(&self) -> Vec<EngineEvent> {
        self.send(EngineCommand::Input {
            id: 3,
            action: InputAction::ReleaseLifecycle { token: 7 },
        });
        self.events_until(|event| answers(event, 3))
    }

    /// Everything the engine reports up to the first event `last` accepts.
    fn events_until(&self, last: impl Fn(&EngineEvent) -> bool) -> Vec<EngineEvent> {
        let mut events = Vec::new();
        loop {
            let event = self
                .engine
                .events
                .recv_timeout(PATIENCE)
                .unwrap_or_else(|error| panic!("{error} after {events:#?}"));
            let done = last(&event);
            events.push(event);
            if done {
                return events;
            }
        }
    }

    /// The engine answers commands in order: once it has answered this status
    /// request, it has dealt with every command sent before it.
    fn settled(&self, request_id: u64) -> Vec<EngineEvent> {
        self.send(EngineCommand::RuntimeStatus { request_id });
        self.events_until(|event| answers(event, request_id))
    }

    /// What ran, once the engine has stopped. Two settled requests after the
    /// binding give a prompt that was wrongly kept the time to start.
    fn stop(self) -> Vec<String> {
        self.settled(98);
        self.settled(99);
        assert!(self.engine.shutdown(PATIENCE), "the engine did not stop");
        let ran = self.host.ran.lock().unwrap().clone();
        ran
    }
}

fn configure(id: u64) -> EngineCommand {
    EngineCommand::Interactions {
        id,
        action: InteractionAction::Configure {
            enabled: true,
            delivery: InteractionDeliveryOwner::Host,
        },
    }
}

fn answers(event: &EngineEvent, id: u64) -> bool {
    matches!(event, EngineEvent::CommandResult { id: answered, .. } if *answered == id)
}

fn prompt(text: &str) -> EngineCommand {
    EngineCommand::Prompt {
        blocks: vec![ContentBlock::Text { text: text.into() }],
        context: None,
        shown: Vec::new(),
    }
}

fn direct(request_id: u64) -> EngineCommand {
    EngineCommand::DirectTool {
        request_id,
        name: "direct".into(),
        input: "{}".into(),
    }
}

/// Why the direct call `id` was answered without a result, by the engine or
/// by the tool itself.
fn refused(events: &[EngineEvent], id: u64) -> Option<&str> {
    events.iter().find_map(|event| match event {
        EngineEvent::CommandResult {
            id: answered,
            result: Ok(value),
        } if *answered == id => value["refused"].as_str(),
        _ => None,
    })
}

fn rejections(events: &[EngineEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            EngineEvent::PromptRejected { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

/// The pump reports this itself when it hands a prompt to a turn, before it
/// answers the next command.
fn left_idle(event: &EngineEvent) -> bool {
    matches!(event, EngineEvent::State(EngineState::Running))
}

fn turn_started(event: &EngineEvent) -> bool {
    matches!(event, EngineEvent::TurnStarted { .. })
}

fn turn_complete(event: &EngineEvent) -> bool {
    matches!(event, EngineEvent::TurnComplete(_))
}

#[test]
fn a_prompt_sent_during_a_binding_waits_and_runs_when_it_is_done() {
    let session = Binding::start("waits");
    session.send(prompt("first"));
    let during = session.settled(90);
    assert_eq!(rejections(&during), Vec::<&str>::new(), "{during:#?}");
    assert!(!during.iter().any(left_idle), "{during:#?}");

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(turn_complete);
    let bound = after.iter().position(|event| answers(event, CONFIGURE));
    let started = after.iter().position(turn_started);
    assert!(
        bound.is_some() && bound < started,
        "the turn must start after the binding has answered: {after:#?}"
    );
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["first"]);
}

#[test]
fn a_cancel_reaches_a_prompt_that_waits_for_a_binding() {
    let session = Binding::start("cancel");
    session.send(prompt("first"));
    session.send(EngineCommand::Cancel);
    let during = session.settled(90);
    assert_eq!(
        rejections(&during),
        ["Cancelled before it started; nothing was run"],
        "{during:#?}"
    );

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| answers(event, CONFIGURE));
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), Vec::<String>::new());
}

#[test]
fn a_second_prompt_is_refused_while_one_waits_for_a_binding() {
    let session = Binding::start("second");
    session.send(prompt("first"));
    session.send(prompt("second"));
    let during = session.settled(90);
    assert_eq!(rejections(&during), [BUSY], "{during:#?}");
    assert!(!during.iter().any(left_idle), "{during:#?}");

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(turn_complete);
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["first"]);
}

#[test]
fn a_management_command_sent_during_a_binding_waits_and_runs() {
    // An enabled session scans for replies after each binding. The command
    // that waited runs first: it must not find that scan in its way.
    let session = Binding::start("management").enabled();
    session.hold(configure(2));
    session.send(EngineCommand::Management {
        line: "/compact".into(),
        context: None,
        build: ManagementContext::default(),
    });
    let during = session.settled(90);
    assert_eq!(rejections(&during), Vec::<&str>::new(), "{during:#?}");
    assert!(!during.iter().any(left_idle), "{during:#?}");

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| {
        turn_complete(event) || matches!(event, EngineEvent::PromptRejected { .. })
    });
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["/compact"]);
}

#[test]
fn a_queued_compact_waits_for_the_reply_scan_after_rebinding() {
    let session = Binding::start("queued-management").enabled();
    session.hold(configure(5));
    session.queue_compact();
    session.events_until(|event| answers(event, 2));
    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| {
        turn_complete(event) || matches!(event, EngineEvent::PromptRejected { .. })
    });
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["/compact"]);
}

#[test]
fn escape_after_a_compaction_report_survives_the_terminal_failure() {
    let session = Binding::start("compact-resume");
    // The binding keeps both inputs queued until the command pump has
    // accepted them in the same order as the terminal.
    session.queue_compact();
    session.send(EngineCommand::Input {
        id: 3,
        action: InputAction::Submit {
            ack: engine_core::engine_events::InputAck::Commit,
            client_id: "later".into(),
            draft: None,
            input: engine_core::input_queue::QueuedInput::<()>::human("later", "later").input,
            delivery: engine_events::InputDelivery::Queue,
            context: None,
        },
    });
    session.events_until(|event| answers(event, 3));
    session.host.hold.store(true, Ordering::SeqCst);
    session.end.send(Ok(())).unwrap();
    // Resume after the visible failure report while the worker is still
    // finalizing. Waiting for the command receipt fixes the event order.
    session.events_until(|event| matches!(event, EngineEvent::Compaction(_)));
    session.send(EngineCommand::Input {
        id: 4,
        action: InputAction::Escape,
    });
    let resumed = session.events_until(|event| answers(event, 4));
    session.end.send(Ok(())).unwrap();
    assert!(
        resumed.iter().any(|event| matches!(event,
            EngineEvent::InputState(state) if !state.paused && state.running
        )),
        "{resumed:#?}"
    );
    session.events_until(|event| matches!(event, EngineEvent::TurnFailed { .. }));
    let finished = session.events_until(|event| matches!(event, EngineEvent::InputState(_)));
    assert!(
        matches!(finished.last(), Some(EngineEvent::InputState(state))
        if !state.paused && state.pending.len() == 1),
        "{finished:#?}"
    );
    session.events_until(turn_complete);
    assert_eq!(session.stop(), ["/compact", "later"]);
}

#[test]
fn a_prompt_runs_after_a_binding_that_failed() {
    let session = Binding::start("failed");
    session.send(prompt("first"));
    session.settled(90);

    session.end.send(Err("storage offline".into())).unwrap();
    let after = session.events_until(turn_complete);
    assert!(
        after.iter().any(|event| matches!(
            event,
            EngineEvent::CommandResult { id: CONFIGURE, result: Err(message) }
                if message == "storage offline"
        )),
        "{after:#?}"
    );
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["first"]);
}

#[test]
fn a_prompt_sent_after_a_setting_change_waits_for_the_rebinding() {
    let session = Binding::start("setting").enabled();
    session.hold(EngineCommand::SetModel {
        model: "another".into(),
    });
    session.send(prompt("first"));
    let during = session.settled(90);
    assert_eq!(rejections(&during), Vec::<&str>::new(), "{during:#?}");
    assert!(!during.iter().any(left_idle), "{during:#?}");

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(turn_complete);
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["first"]);
}

#[test]
fn a_prompt_is_refused_when_a_host_lifecycle_keeps_the_binding_from_starting() {
    // The holder of the lifecycle may be the sender of the prompt. A prompt
    // that waited for this binding would wait for itself.
    let session = Binding::blocked_rebind("lifecycle");
    session.send(prompt("first"));
    let refused = session.events_until(|event| matches!(event, EngineEvent::PromptRejected { .. }));
    assert_eq!(rejections(&refused), [BUSY], "{refused:#?}");

    // The refused prompt is gone: once the lifecycle ends, the next one runs.
    let released = session.release_host();
    session.send(prompt("second"));
    let after = session.events_until(turn_complete);
    assert_eq!(rejections(&released), Vec::<&str>::new(), "{released:#?}");
    assert_eq!(rejections(&after), Vec::<&str>::new(), "{after:#?}");
    assert_eq!(session.stop(), ["second"]);
}

#[test]
fn a_direct_call_sent_during_a_binding_waits_and_runs_when_it_is_done() {
    let session = Binding::start("direct");
    session.send(direct(DIRECT));
    let during = session.settled(90);
    assert!(
        !during.iter().any(|event| answers(event, DIRECT)),
        "the call must wait for the binding: {during:#?}"
    );

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| answers(event, DIRECT));
    assert!(
        after.iter().any(|event| answers(event, CONFIGURE)),
        "the call must run after the binding has answered: {after:#?}"
    );
    assert_eq!(refused(&after, DIRECT), Some(TOOL_ANSWER), "{after:#?}");
    assert_eq!(session.stop(), ["direct"]);
}

#[test]
fn a_cancel_reaches_a_direct_call_that_waits_for_a_binding() {
    let session = Binding::start("direct-cancel");
    session.send(direct(DIRECT));
    session.send(EngineCommand::Cancel);
    let during = session.settled(90);
    assert_eq!(
        refused(&during, DIRECT),
        Some("Cancelled before it started; nothing was run"),
        "{during:#?}"
    );

    session.end.send(Ok(())).unwrap();
    session.events_until(|event| answers(event, CONFIGURE));
    assert_eq!(session.stop(), Vec::<String>::new());
}

#[test]
fn a_waiting_prompt_keeps_its_place_when_a_direct_call_arrives() {
    let session = Binding::start("prompt-before-direct");
    session.send(prompt("first"));
    session.send(direct(DIRECT));
    let during = session.settled(90);
    assert_eq!(
        refused(&during, DIRECT),
        Some("Session is busy; the direct call was not started"),
        "{during:#?}"
    );
    assert!(rejections(&during).is_empty(), "{during:#?}");
    session.end.send(Ok(())).unwrap();
    session.events_until(turn_complete);
    assert_eq!(session.stop(), ["first"]);
}

#[test]
fn a_prompt_behind_a_direct_call_gets_its_own_input_ids_back() {
    let session = Binding::start("direct-before-prompt");
    session.send(direct(DIRECT));
    let inputs = [71, 72].map(|id| engine_events::TurnInput {
        id,
        text: id.to_string(),
        display: id.to_string(),
        source: engine_events::InputSource::Human,
        peer_delivery: None,
        pasted: Vec::new(),
        attachments: Vec::new(),
    });
    session.send(EngineCommand::Prompt {
        blocks: vec![ContentBlock::Text {
            text: "71 72".into(),
        }],
        context: Some(engine_events::PromptContext {
            inputs: inputs.into(),
            ..Default::default()
        }),
        shown: Vec::new(),
    });
    let during = session.settled(90);
    assert_eq!(rejections(&during), [BUSY], "{during:#?}");
    assert!(
        during.iter().any(|event| matches!(
            event, EngineEvent::PromptRejected { inputs, .. } if inputs.as_slice() == [71, 72]
        )),
        "{during:#?}"
    );
    assert!(!during.iter().any(|event| answers(event, DIRECT)));
    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| answers(event, DIRECT));
    assert_eq!(refused(&after, DIRECT), Some(TOOL_ANSWER), "{after:#?}");
    assert_eq!(session.stop(), ["direct"]);
}

#[test]
fn a_second_direct_call_is_refused_while_one_waits_for_a_binding() {
    let session = Binding::start("direct-second");
    session.send(direct(DIRECT));
    session.send(direct(DIRECT + 1));
    let during = session.settled(90);
    assert_eq!(
        refused(&during, DIRECT + 1),
        Some("Session is busy; the direct call was not started"),
        "{during:#?}"
    );
    assert!(
        !during.iter().any(|event| answers(event, DIRECT)),
        "the first call keeps its place: {during:#?}"
    );

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| answers(event, DIRECT));
    assert_eq!(refused(&after, DIRECT), Some(TOOL_ANSWER), "{after:#?}");
    assert_eq!(session.stop(), ["direct"]);
}

#[test]
fn a_direct_call_sent_right_after_a_setting_change_waits_for_the_rebinding() {
    // The change asks for a rebinding. Sent back to back, the call can reach
    // the engine before that rebinding has started: it must not run ahead.
    let session = Binding::start("direct-setting").enabled();
    session.settled(80);
    session.host.hold.store(true, Ordering::SeqCst);
    session.send(EngineCommand::SetModel {
        model: "another".into(),
    });
    session.send(direct(DIRECT));
    session
        .entered
        .recv_timeout(PATIENCE)
        .expect("the rebinding never reached storage");
    let during = session.settled(90);
    assert!(
        !during.iter().any(|event| answers(event, DIRECT)),
        "the call must wait for the rebinding: {during:#?}"
    );
    assert_eq!(
        *session.host.ran.lock().unwrap(),
        Vec::<String>::new(),
        "the call ran ahead of the rebinding"
    );

    session.end.send(Ok(())).unwrap();
    let after = session.events_until(|event| answers(event, DIRECT));
    assert_eq!(refused(&after, DIRECT), Some(TOOL_ANSWER), "{after:#?}");
    assert_eq!(session.stop(), ["direct"]);
}

#[test]
fn a_direct_call_is_refused_at_once_while_a_host_lifecycle_holds_the_session() {
    // The lifecycle keeps the requested binding from starting, and its holder
    // may be the caller. The call gets the refusal it got before it could
    // wait, and is not kept.
    let session = Binding::blocked_rebind("direct-lifecycle");
    session.send(direct(DIRECT));
    let during = session.events_until(|event| answers(event, DIRECT));
    assert_eq!(
        refused(&during, DIRECT),
        Some("Session is busy; the direct call was not started"),
        "{during:#?}"
    );

    session.release_host();
    assert_eq!(session.stop(), Vec::<String>::new());
}
