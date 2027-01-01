//! The engine↔renderer seam, realized.
//!
//! # Where the cut is
//!
//! This module is the whole abstraction. There are exactly three public
//! artifacts, and every renderer / every engine goes through them — nothing
//! else crosses:
//!
//! ```text
//!            renderer side  (ABOVE the seam)          engine side (BELOW)
//!            ────────────────────────────────         ────────────────────
//!   REPL  ──▶ EngineHandle { commands, events } ──▶ EngineSession ──▶ EngineDelegate
//!   ACP   ──▶ (send EngineCommand, recv EngineEvent)   (the pump)      (engine-host)
//!  moss/…─▶                                                             wraps one runtime turn
//! ```
//!
//! * [`EngineCommand`] / [`EngineEvent`] — the only *data* that crosses (defined
//!   in `engine_events`).
//! * [`EngineHandle`] — the renderer holds this: `send` a [`EngineCommand`],
//!   `recv` a [`EngineEvent`]. To add a NEW renderer, consume an `EngineHandle`.
//!   That is the entire renderer-side contract.
//! * [`EngineDelegate`] — the engine holds this: one method per thing a turn can
//!   do (`run_turn`, `set_model`, …). To plug a NEW engine, implement
//!   `EngineDelegate`. That is the entire engine-side contract.
//!
//! [`EngineSession`] is the pump between the two. It is generic over
//! `dyn EngineDelegate`, so it contains **no** engine-specific and **no**
//! renderer-specific logic — it only routes commands to the delegate and the
//! delegate's callbacks back out as events. It is the generalization of the ACP
//! server's `run_acp_on_transport`, with the ACP wire swapped for the
//! [`EngineEvent`] channel.
//!
//! # Interactive requests
//!
//! Permissions and questions return owned reply futures. A turn-scoped input
//! queue serializes their presentation, while the engine keeps polling other
//! tools and the provider stream. A request lease removes the pending answer
//! on completion or cancellation. Synchronous compatibility callers use the
//! same bridge with `block_in_place`; the normal tool loop awaits replies.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::oneshot;

use engine_events::{
    ContentBlock, EngineCommand, EngineEvent, EngineState, InputAction, PermissionMode,
    PermissionPromptDecision, PermissionRequest, QuestionPromptAnswer, QuestionPromptRequest,
    TurnComplete,
};
use runtime::{
    HookAbortSignal, PermissionPrompter, QuestionPrompter, RuntimeError, RuntimeObserver,
    TokenUsage,
};

use crate::interaction_control::InteractionControls;
use crate::requests::{PendingAnswer, RequestTable};
use crate::subagent_completion::{CompletionState, EventSink};

/// The engine-side contract: one live session's worth of "things a turn can do".
///
/// Implement this to plug an engine into the seam. `engine-host` implements it
/// over its `ConversationRuntime`; CLI and ACP share the implementation. Held as
/// `Arc<dyn EngineDelegate>` so the pump and the blocking turn can share it
/// (methods take `&self` + interior mutability, mirroring the runtime's own
/// `&self` tool dispatch).
///
/// The driver never inspects engine internals — it only calls these methods and
/// forwards the results as [`EngineEvent`]s.
pub trait EngineDelegate: Send + Sync + 'static {
    fn history_page(
        &self,
        _session_id: &str,
        _offset: usize,
        _revision: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        Err("this engine has no persisted conversation reader".into())
    }
    /// Bind out-of-turn lifecycle changes to this pump's existing event route.
    fn attach_lifecycle(&self, _events: crate::LifecycleEvents) {}
    /// A host may configure delivery only when this workspace allows it.
    fn allows_nonblocking_interactions(&self) -> bool {
        runtime::session_interactions::environment_override() != Some(false)
    }
    /// Called at session composition, never while a turn owns the runtime lock.
    fn interaction_journal(
        &self,
    ) -> Result<Option<Arc<runtime::session_interactions::InteractionJournal>>, String> {
        Ok(None)
    }
    fn agent_directory(&self) -> Result<serde_json::Value, String> {
        Err("Agent directory is unavailable for this host".into())
    }

    fn bind_managed_mcp(&self, _turn: &Arc<runtime::managed_tools::Turn>) {}

    /// Whether this session requires fresh caller-owned context before each turn.
    fn requires_host_context(&self) -> bool {
        false
    }

    /// Lightweight turn label metadata, captured before execution takes a lock.
    fn model_name(&self) -> Option<String> {
        None
    }

    /// Optional presentation data. Requested only for session input consumers.
    fn display_snapshot(&self) -> Option<engine_events::SessionDisplay> {
        None
    }

    /// Replace only caller-owned appended context, retaining history and policy.
    fn apply_host_context(&self, _text: String) -> Result<(), RuntimeError> {
        Err(RuntimeError::new("host context is unsupported"))
    }
    /// Run exactly one turn to completion (or cancellation), driving the
    /// model/tool loop.
    ///
    /// The impl MUST:
    /// * forward every streaming event to `observer` (the runtime already does
    ///   this when you pass the observer into `run_turn_with_blocks`);
    /// * consult `prompter` for permission decisions (pass it into the runtime);
    /// * preserve the abort signal reset by the pump before input preparation;
    /// * run on a **multi-threaded Tokio runtime** (`rt.block_on(...)`), so the
    ///   `prompter`/question `block_in_place` bridge does not panic.
    ///
    /// Returns the end-of-turn aggregate, or a typed [`RuntimeError`] carrying
    /// the who-can-act classification (context-window / retryable) so surfaces
    /// above the seam can act on the bucket instead of string-matching text.
    fn run_turn(
        &self,
        blocks: Vec<ContentBlock>,
        observer: &mut dyn RuntimeObserver,
        prompter: &mut dyn PermissionPrompter,
    ) -> Result<TurnComplete, RuntimeError>;

    /// Persist accepted human input for editor recall, without starting a turn.
    /// Only a blocking finalizer or shutdown may wait for the session writer.
    fn record_prompt_history(&self, _prompts: Vec<String>) -> Result<(), String> {
        Ok(())
    }

    /// Prepare model-specific input after admission, before the model turn.
    fn prepare_prompt(
        &self,
        blocks: Vec<ContentBlock>,
        _image_policy: engine_events::ImageInputPolicy,
    ) -> Result<Vec<ContentBlock>, RuntimeError> {
        Ok(blocks)
    }

    /// Prepare a batch admitted by the session's common input queue.
    fn prepare_inputs(
        &self,
        inputs: Vec<engine_events::TurnInput>,
        image_policy: engine_events::ImageInputPolicy,
    ) -> Result<Vec<ContentBlock>, RuntimeError> {
        let mut blocks = Vec::new();
        for input in inputs {
            blocks.push(ContentBlock::Text { text: input.text });
            blocks.extend(input.attachments);
        }
        self.prepare_prompt(blocks, image_policy)
    }

    /// Execute session management under the same admission and commit boundary.
    fn run_management(
        &self,
        _line: &str,
        _build: &engine_events::ManagementContext,
        _observer: &mut dyn RuntimeObserver,
    ) -> Result<bool, RuntimeError> {
        Err(RuntimeError::new("session management is unsupported"))
    }

    /// Attach completion persistence during engine composition, before execution.
    fn attach_completions(&self, _state: &CompletionState) -> Result<(), String> {
        Ok(())
    }

    /// Run one tool by name outside any turn, through the hooks and permission
    /// policy a model's call passes, without writing to the conversation.
    /// Returns the tool's output and whether it failed.
    fn run_direct_tool(
        &self,
        _name: &str,
        _input: &str,
        _prompter: &mut dyn PermissionPrompter,
    ) -> Result<runtime::external_a2a::ExternalToolResult, DirectToolError> {
        Err(DirectToolError::Refused(
            "this engine does not run direct tool calls".into(),
        ))
    }

    fn continue_direct_interaction(
        &self,
        _receipt: engine_events::InteractionReceipt,
        _journal: Arc<runtime::session_interactions::InteractionJournal>,
        _prompter: &mut dyn PermissionPrompter,
    ) -> Result<(), DirectToolError> {
        Err(DirectToolError::Refused(
            "this engine does not resume direct interactions".into(),
        ))
    }

    /// Bind a host's trace identity after turn admission succeeds.
    fn set_trace_id(&self, _trace_id: &str) {}

    fn set_host_services(&self, _services: Option<Arc<dyn HostServices>>) {}

    /// Install the question prompter immediately before each turn.
    fn set_question_prompter(&self, prompter: Box<dyn QuestionPrompter>);

    /// A clone of the in-flight turn's abort signal. The pump fires it on
    /// [`EngineCommand::Cancel`] while `run_turn` is blocked. This accessor must
    /// not acquire the session mutex held by the work being cancelled.
    fn abort_signal(&self) -> HookAbortSignal;

    /// Must remain accessible while `run_turn` owns the session lock.
    fn turn_input_inbox(&self) -> Option<runtime::turn_input::TurnInputInbox> {
        None
    }

    fn managed_goal(&self) -> Option<Arc<crate::ManagedGoal>> {
        None
    }

    /// One registry owned by the engine session, shared by every turn driver.
    fn background_tasks(&self) -> Option<runtime::background_tasks::BackgroundTasks> {
        None
    }

    /// Read metadata without retaining task output or persistence ownership.
    fn runtime_status_background(&self) -> Option<runtime::runtime_status::BackgroundTaskSummary> {
        Some(self.background_tasks().map_or_else(
            runtime::runtime_status::BackgroundTaskSummary::default,
            |tasks| tasks.summary(),
        ))
    }

    /// Bind this engine's facts to its host. Network admission must stay off
    /// the engine startup path; dropping the guard retires only this binding.
    fn observe_runtime_status(
        &self,
        _read: runtime::runtime_status::RuntimeStatusReader,
    ) -> Option<Box<dyn Send>> {
        None
    }

    /// Fence every main and child tool before cancellation. The host waits for
    /// the turn and actual workers before acknowledging human ownership.
    fn begin_tool_pause(&self) -> Result<u64, String> {
        self.background_tasks()
            .map(|tasks| tasks.begin_pause())
            .ok_or_else(|| "This engine does not support tool pause".to_string())
    }

    fn wait_tool_pause(&self, epoch: u64, timeout: std::time::Duration) -> Result<(), String> {
        self.background_tasks()
            .ok_or_else(|| "This engine does not support tool pause".to_string())?
            .wait_paused(epoch, timeout)
    }

    fn resume_tool_operations(&self, epoch: u64) -> Result<(), String> {
        self.background_tasks()
            .ok_or_else(|| "This engine does not support tool pause".to_string())?
            .resume_operations(epoch)
    }

    fn tool_control(&self) -> (u64, bool) {
        self.background_tasks()
            .map_or((0, false), |tasks| tasks.tool_control())
    }

    /// Switch the active model. Returns `(display_model, available_models)`; the
    /// driver emits [`EngineEvent::ModelChanged`].
    fn set_model(&self, model: &str) -> Result<(String, Vec<String>), String>;

    /// Switch the active permission mode; the driver emits
    /// [`EngineEvent::PermissionModeChanged`].
    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), String>;

    /// Run a slash command, returning its text output (emitted as
    /// [`EngineEvent::Notice`]).
    fn handle_slash_command(&self, line: &str) -> Result<String, String>;

    /// Both host-driven and engine-driven input pumps use this admission.
    fn goal_continuation(&self) -> Result<Option<engine_events::TurnInput>, String> {
        Ok(None)
    }

    fn retire_goal(&self, _source: engine_events::InputSource, _failed: bool) {}

    /// Tear the session down (persist, drop). Called on [`EngineCommand::Close`].
    fn close(&self);
}

/// Host interactions available only to the current turn's native dispatcher.
pub trait HostServices: Send + Sync {
    fn load_skill(&self, name: String) -> runtime::PromptReply<Result<String, String>>;
    fn approve_vault(&self, challenge: String) -> runtime::PromptReply<Result<String, String>>;
}

/// The renderer-side handle to a running engine session.
///
/// This is the *entire* renderer-side contract: `commands.send(cmd)` to drive
/// the engine, `events.recv()` to observe it. Both are plain
/// [`std::sync::mpsc`] endpoints so a tokio-free renderer (the REPL) can block
/// on `events.recv()` directly.
pub struct EngineHandle {
    /// Send [`EngineCommand`]s into the engine (prompt, cancel, answer, …).
    pub commands: std_mpsc::Sender<EngineCommand>,
    /// Receive [`EngineEvent`]s from the engine (deltas, requests, completion, …).
    pub events: std_mpsc::Receiver<EngineEvent>,
    stopped: std_mpsc::Receiver<()>,
    control: Arc<crate::control_observer::ControlObserver>,
    request_sequence: Arc<AtomicU64>,
}

impl EngineHandle {
    /// Correlate replies without assigning overlapping IDs to multiple frontends.
    #[must_use]
    pub fn command_requests(&self) -> crate::CommandRequests {
        crate::CommandRequests::new(Arc::clone(&self.request_sequence))
    }

    /// Subscribe the optional observer to output on the same ordered route.
    /// The primary renderer's receiver and execution path remain direct.
    pub fn observe_output(&self, enabled: bool) {
        if self.control.observe_output(enabled) {
            let _ = self
                .commands
                .send(EngineCommand::ReplayInteractions { request_id: None });
        }
    }

    /// Attach one management consumer to this running pump. It receives state
    /// transitions and command replies, while terminal input and streamed output
    /// retain their original direct path. This does not start another engine.
    /// A transport reconnect reuses this handle rather than attaching again.
    pub fn observe_control(&self) -> Result<Self, String> {
        let (events, stopped) = self.control.attach()?;
        Ok(Self {
            commands: self.commands.clone(),
            events,
            stopped,
            control: Arc::clone(&self.control),
            request_sequence: Arc::clone(&self.request_sequence),
        })
    }

    /// Close and await engine teardown, including delegate-owned resources.
    /// The caller must release any other lifecycle/delegate owners first.
    #[must_use]
    pub fn shutdown(self, timeout: std::time::Duration) -> bool {
        let _ = self.commands.send(EngineCommand::Close);
        drop(self.commands);
        self.stopped.recv_timeout(timeout).is_ok()
    }
}

/// The pump. Spawns a dedicated engine thread on the shared Tokio executor, routes
/// [`EngineCommand`]s to the [`EngineDelegate`], and streams the delegate's
/// callbacks back out as [`EngineEvent`]s. Contains no engine- or
/// renderer-specific logic.
pub struct EngineSession;

impl EngineSession {
    /// Start driving `delegate` on its own thread and return the renderer-side
    /// [`EngineHandle`]. The engine thread lives until an
    /// [`EngineCommand::Close`] is received or the command channel is dropped.
    #[must_use]
    pub fn spawn(delegate: Arc<dyn EngineDelegate>) -> EngineHandle {
        Self::spawn_with_completions(delegate, Arc::default())
    }

    /// Use the same driver with a durable completion journal supplied by the host.
    #[must_use]
    pub(crate) fn spawn_with_completions(
        delegate: Arc<dyn EngineDelegate>,
        completions: Arc<CompletionState>,
    ) -> EngineHandle {
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<EngineCommand>();
        let (evt_tx, evt_rx) = std_mpsc::channel::<EngineEvent>();
        let (stopped_tx, stopped_rx) = std_mpsc::channel();
        let control = Arc::new(crate::control_observer::ControlObserver::default());
        let running_control = crate::control_observer::RunningControl(Arc::clone(&control));
        let route = Arc::new(evt_tx);
        let sink = Arc::new(EventSink::new(&route, completions, Arc::clone(&control)));
        delegate.attach_lifecycle(crate::LifecycleEvents(Arc::downgrade(&sink)));

        std::thread::Builder::new()
            .name("engine-session".into())
            .spawn(move || {
                // One executor for every session, including multi-session ACP.
                // A new renderer must not multiply worker pools per conversation.
                static EXECUTOR: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
                let running_control = running_control;
                let runtime = EXECUTOR.get_or_init(|| {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                        .expect("engine-session tokio runtime")
                });
                runtime.block_on(drive(delegate, cmd_rx, (*sink).clone()));
                drop(sink);
                drop(route);
                let _ = stopped_tx.send(());
                drop(running_control);
            })
            .expect("spawn engine-session thread");

        EngineHandle {
            commands: cmd_tx,
            events: evt_rx,
            stopped: stopped_rx,
            control,
            request_sequence: Arc::new(AtomicU64::new(1)),
        }
    }
}

#[derive(Clone, Copy)]
enum ShutdownReason {
    ExplicitClose,
    Disconnected,
}

/// One command stream with a single lookahead slot across a turn boundary.
/// A command received just after the terminal event still belongs to the
/// next idle dispatch, even if the finalizer task has not returned yet.
struct SessionCommands {
    // Only the admission request waits. No management command has run yet.
    after_delivery: Option<(u64, u64)>,
    receiver: tokio_mpsc::UnboundedReceiver<EngineCommand>,
    pending: Option<EngineCommand>,
    /// A direct prompt or direct tool call that arrived while an interaction
    /// binding was in flight. The idle pump dispatches it once the binding is
    /// done.
    waiting: Option<EngineCommand>,
}

impl SessionCommands {
    // Turn completion wakes a delivery scan before the host receives its
    // reply. A following /compact may race that scan. Wait for just this
    // worker, then submit the original request to the full lifecycle fence.
    async fn next_idle(
        &mut self,
        delegate: &Arc<dyn EngineDelegate>,
        sink: &EventSink,
        controls: &mut InteractionControls,
    ) -> Option<EngineCommand> {
        let (id, token) = match self.after_delivery.take() {
            Some(waiting) => waiting,
            None => match next_session_command(delegate, self, sink, controls).await? {
                EngineCommand::Input {
                    id,
                    action:
                        InputAction::AcquireLifecycle {
                            token,
                            allow_inputs: false,
                            after_turn: false,
                        },
                } if controls.delivering_only() => (id, token),
                command => return Some(command),
            },
        };
        if controls.is_active() {
            tokio::select! {
                biased;
                cmd = self.recv() => {
                    // A timed-out host releases its token even without a reply.
                    let released = matches!(&cmd, Some(EngineCommand::Input {
                        action: InputAction::ReleaseLifecycle { token: released }, ..
                    }) if *released == token);
                    if released || matches!(cmd, None | Some(EngineCommand::Cancel | EngineCommand::Close)) {
                        let _ = sink.send(EngineEvent::CommandResult {
                            id, result: Err("Session operation cancelled before admission".into()),
                        });
                    } else {
                        self.after_delivery = Some((id, token));
                    }
                    return cmd;
                }
                () = controls.finished(sink) => {}
            }
        }
        Some(EngineCommand::Input {
            id,
            action: InputAction::AcquireLifecycle {
                token,
                allow_inputs: false,
                after_turn: false,
            },
        })
    }

    async fn recv(&mut self) -> Option<EngineCommand> {
        match self.pending.take() {
            Some(command) => Some(command),
            None => self.receiver.recv().await,
        }
    }

    fn try_recv(&mut self) -> Result<EngineCommand, tokio_mpsc::error::TryRecvError> {
        match self.pending.take() {
            Some(command) => Ok(command),
            None => self.receiver.try_recv(),
        }
    }
}

fn forward_engine_commands(cmd_rx: std_mpsc::Receiver<EngineCommand>) -> SessionCommands {
    let (tcmd_tx, tcmd_rx) = tokio_mpsc::unbounded_channel::<EngineCommand>();
    std::thread::Builder::new()
        .name("engine-cmd-forward".into())
        .spawn(move || {
            while let Ok(cmd) = cmd_rx.recv() {
                if tcmd_tx.send(cmd).is_err() {
                    break;
                }
            }
        })
        .expect("spawn engine-cmd-forward thread");

    SessionCommands {
        after_delivery: None,
        receiver: tcmd_rx,
        pending: None,
        waiting: None,
    }
}

const CONTROL_BUSY: &str =
    "Interaction control is still changing the session; retry this operation";

/// Whether an interaction binding is requested or in flight. Until its storage
/// work is done, a binding holds model execution.
fn binding_holds_execution(controls: &InteractionControls, sink: &EventSink) -> bool {
    controls.binding_pending() || sink.inputs.interaction_binding_pending()
}

/// A cancel reaches a command that still waits for a binding: it never runs,
/// and its sender gets the answer a command that did not run always gets.
fn cancel_waiting(commands: &mut SessionCommands, sink: &EventSink) {
    if let Some(command) = commands.waiting.take() {
        refuse_before_start(
            command,
            sink,
            "Cancelled before it started; nothing was run",
        );
    }
}

fn refuse_while_binding(command: EngineCommand, sink: &EventSink) {
    let message = if matches!(command, EngineCommand::DirectTool { .. }) {
        crate::session_inputs::DIRECT_BUSY
    } else {
        CONTROL_BUSY
    };
    refuse_before_start(command, sink, message);
}

/// Reply on the command's own channel and preserve the caller's identifiers.
fn refuse_before_start(command: EngineCommand, sink: &EventSink, message: &str) {
    if let EngineCommand::DirectTool { request_id, .. } = command {
        refuse_direct(request_id, sink, message);
    } else {
        let _ = sink.reject_prompt(message.into(), TurnInput::from_command(command).ids());
    }
}

async fn next_session_command(
    delegate: &Arc<dyn EngineDelegate>,
    tcmd_rx: &mut SessionCommands,
    evt_tx: &EventSink,
    controls: &mut InteractionControls,
) -> Option<EngineCommand> {
    let tasks = delegate.background_tasks().unwrap_or_default();
    loop {
        // A control already in the channel precedes an automatically resumed batch.
        if let Ok(command) = tcmd_rx.try_recv() {
            return Some(command);
        }
        // The binding is done. The command it held back runs before the next
        // control starts, or a management command would be refused for
        // arriving beside that control.
        if tcmd_rx.waiting.is_some() && !binding_holds_execution(controls, evt_tx) {
            return tcmd_rx.waiting.take();
        }
        controls.start_next(delegate, evt_tx);
        // A host lifecycle keeps the binding from starting, and its holder
        // may be the sender of the waiting command: neither would end. The
        // command is refused, as it was before it could wait.
        if controls.binding_blocked() {
            if let Some(command) = tcmd_rx.waiting.take() {
                refuse_while_binding(command, evt_tx);
            }
        }
        if let Some((command, state)) = evt_tx.inputs.next_prompt() {
            let _ = evt_tx.send(EngineEvent::InputState(state));
            return Some(command);
        }
        if !delegate.tool_control().1 && evt_tx.inputs.can_start_direct() {
            if let Some(receipt) = controls.take_direct() {
                return Some(EngineCommand::ResumeDirectInteraction { receipt });
            }
        }
        if !controls.is_active() && evt_tx.inputs.can_start_goal() {
            match delegate.goal_continuation() {
                Ok(Some(input)) => {
                    if let Ok(command) = tcmd_rx.try_recv() {
                        delegate.retire_goal(input.source, false);
                        return Some(command);
                    }
                    if evt_tx.inputs.can_start_goal() {
                        return Some(EngineCommand::Prompt {
                            shown: vec![input.view().echo()],
                            blocks: vec![ContentBlock::Text { text: input.text }],
                            context: None,
                        });
                    }
                    delegate.retire_goal(input.source, false);
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    let _ =
                        evt_tx.reject_prompt(format!("Goal admission failed: {error}"), Vec::new());
                }
            }
        }
        tokio::select! {
            command = tcmd_rx.recv() => return command,
            () = tasks.control_changed() => controls.retry(),
            () = controls.finished(evt_tx), if controls.is_active() => {}
            () = evt_tx.completions.delivery_changed() => controls.deliver_completions(),
            () = evt_tx.inputs.changed() => {}
        }
    }
}

/// The command loop. Runs on the engine thread's Tokio runtime.
async fn drive(
    delegate: Arc<dyn EngineDelegate>,
    cmd_rx: std_mpsc::Receiver<EngineCommand>,
    evt_tx: EventSink,
) {
    let mut controls = InteractionControls::default();
    let _runtime_observation =
        delegate.observe_runtime_status(evt_tx.runtime_status_reader(Arc::downgrade(&delegate)));

    // A cancelled prompt can reply after the next turn starts. Never reuse
    // its id for a new question or permission request in this engine session.
    let requests = RequestTable::new(Arc::new(AtomicU64::new(0)));
    // Bridge the std command receiver into a Tokio channel so the per-turn pump
    // can `select!` on it. A tiny forwarder thread does the blocking `recv`.
    let mut tcmd_rx = forward_engine_commands(cmd_rx);

    let _ = evt_tx.send(EngineEvent::State(EngineState::Idle));

    let mut shutdown = ShutdownReason::Disconnected;
    while let Some(cmd) = tcmd_rx.next_idle(&delegate, &evt_tx, &mut controls).await {
        let tasks = delegate.background_tasks().unwrap_or_default();
        match cmd {
            EngineCommand::Interactions { id, action } => {
                controls.command(id, action, false, &evt_tx);
            }
            EngineCommand::RefreshAgents => refresh_agents(&delegate, &evt_tx),
            EngineCommand::Attention { request_id } => {
                handle_attention(request_id, &evt_tx);
            }
            command @ (EngineCommand::HistoryPage { .. }
            | EngineCommand::ReplayInteractions { .. }
            | EngineCommand::RuntimeStatus { .. }) => {
                read_session(command, &delegate, Some(&requests), &tasks, &evt_tx);
            }
            EngineCommand::Input { id, action } => {
                handle_input(delegate.as_ref(), id, action, &evt_tx, &mut controls);
            }
            EngineCommand::Steer { inputs } => {
                let _ = evt_tx.send(EngineEvent::InputDeferred(inputs));
            }
            EngineCommand::Completion { id, action } => controls.completion(id, action, &evt_tx),
            EngineCommand::CancelSubagent {
                request_id,
                agent_id,
            } => handle_subagent_cancel(request_id, &agent_id, &evt_tx),
            command @ (EngineCommand::Prompt { .. }
            | EngineCommand::Management { .. }
            | EngineCommand::DirectTool { .. }
            | EngineCommand::ResumeDirectInteraction { .. }) => {
                if let Some(reason) = run_foreground_command(
                    &delegate,
                    command,
                    &evt_tx,
                    &mut tcmd_rx,
                    &requests,
                    &tasks,
                    &mut controls,
                )
                .await
                {
                    shutdown = reason;
                    break;
                }
            }
            command @ (EngineCommand::SetModel { .. }
            | EngineCommand::SetPermissionMode { .. }
            | EngineCommand::SlashCommand { .. }) => {
                change_idle_setting(delegate.as_ref(), command, &evt_tx, &mut controls);
            }
            EngineCommand::BackgroundTask { action } => {
                handle_background_task(action, &tasks, &evt_tx);
            }
            // Cancellation also reaches a lifecycle operation, such as manual
            // compaction, that holds the session's shared abort signal.
            EngineCommand::Cancel => {
                cancel_waiting(&mut tcmd_rx, &evt_tx);
                cancel_input_queue(&evt_tx);
                delegate.abort_signal().abort();
            }
            command @ (EngineCommand::PermissionAnswer { .. }
            | EngineCommand::QuestionAnswer { .. }
            | EngineCommand::ManagedMcpAnswer { .. }
            | EngineCommand::HostContextAnswer { .. }) => requests.answer(command, &evt_tx),
            EngineCommand::Close => {
                shutdown = ShutdownReason::ExplicitClose;
                break;
            }
        }
    }
    if let Some(tasks) = delegate.background_tasks() {
        tasks.begin_shutdown();
    }
    delegate.abort_signal().abort();
    controls.close(&evt_tx).await;
    requests.cancel_all(&evt_tx);
    finish_engine_session(delegate.as_ref(), &evt_tx, shutdown);
}

/// A storage binding holds one new foreground command across all hosts.
async fn run_foreground_command(
    delegate: &Arc<dyn EngineDelegate>,
    command: EngineCommand,
    evt_tx: &EventSink,
    tcmd_rx: &mut SessionCommands,
    requests: &RequestTable,
    tasks: &runtime::background_tasks::BackgroundTasks,
    controls: &mut InteractionControls,
) -> Option<ShutdownReason> {
    // A resumed interaction already owns its place. It can unblock the
    // binding that a new call is waiting for.
    if !matches!(command, EngineCommand::ResumeDirectInteraction { .. }) {
        if tcmd_rx.waiting.is_some() {
            refuse_while_binding(command, evt_tx);
            return None;
        }
        if binding_holds_execution(controls, evt_tx) {
            tcmd_rx.waiting = Some(command);
            return None;
        }
    }
    match command {
        EngineCommand::DirectTool { .. } | EngineCommand::ResumeDirectInteraction { .. } => {
            let call = DirectCall::from_command(command);
            run_direct_tool(delegate, call, evt_tx, tcmd_rx, requests, tasks, controls).await
        }
        // A management command cannot run beside other interaction controls,
        // such as a scan for replies. Only a binding can hold it for later.
        EngineCommand::Management { .. } if evt_tx.inputs.has_interaction_controls() => {
            refuse_while_binding(command, evt_tx);
            None
        }
        _ => {
            let input = TurnInput::from_command(command);
            run_one_turn(delegate, input, evt_tx, tcmd_rx, requests, tasks, controls).await
        }
    }
}

#[inline]
fn cancel_input_queue(sink: &EventSink) {
    if let Some(state) = sink.inputs.cancel() {
        let _ = sink.send(EngineEvent::InputState(state));
    }
}

// Never take the session writer from the command pump. Even while durable
// admission is blocked, the host must be able to check status and cancel.
fn flush_prompt_history(delegate: &dyn EngineDelegate, sink: &EventSink) {
    let prompts = sink.inputs.take_prompt_history();
    if !prompts.is_empty() {
        if let Err(error) = delegate.record_prompt_history(prompts) {
            let _ = sink.send(EngineEvent::Notice {
                text: format!("Could not save prompt history: {error}"),
            });
        }
    }
}

fn finish_engine_session(
    delegate: &dyn EngineDelegate,
    sink: &EventSink,
    shutdown: ShutdownReason,
) {
    flush_prompt_history(delegate, sink);
    if let Some(tasks) = delegate.background_tasks() {
        tasks.shutdown();
    }
    // Always reap owned work, but preserve the existing persistence contract:
    // dropping the handle after a read-only command or failed compaction must
    // not save a newly assembled prompt snapshot into its resumed transcript.
    if matches!(shutdown, ShutdownReason::ExplicitClose) {
        delegate.close();
    }
}

fn change_idle_setting(
    delegate: &dyn EngineDelegate,
    command: EngineCommand,
    evt_tx: &EventSink,
    controls: &mut InteractionControls,
) {
    if evt_tx.inputs.has_interaction_controls() {
        let _ = evt_tx.send(EngineEvent::Error {
            message: "Interaction control is still changing the session; retry this setting".into(),
        });
    } else {
        change_setting(delegate, command, evt_tx);
        controls.refresh(evt_tx);
    }
}

fn change_setting(delegate: &dyn EngineDelegate, command: EngineCommand, sink: &EventSink) {
    let result = match command {
        EngineCommand::SetModel { model } => delegate
            .set_model(&model)
            .map(|(model, available)| Some(EngineEvent::ModelChanged { model, available })),
        EngineCommand::SetPermissionMode { mode } => delegate
            .set_permission_mode(mode)
            .map(|()| Some(EngineEvent::PermissionModeChanged { mode })),
        EngineCommand::SlashCommand { line } => delegate
            .handle_slash_command(&line)
            .map(|text| (!text.is_empty()).then_some(EngineEvent::Notice { text })),
        _ => unreachable!("setting command"),
    };
    match result {
        Ok(Some(event)) => {
            let _ = sink.send(event);
        }
        Ok(None) => {}
        Err(message) => {
            let _ = sink.send(EngineEvent::Error { message });
        }
    }
}

fn read_session(
    command: EngineCommand,
    delegate: &Arc<dyn EngineDelegate>,
    table: Option<&RequestTable>,
    tasks: &runtime::background_tasks::BackgroundTasks,
    sink: &EventSink,
) {
    match command {
        EngineCommand::HistoryPage {
            request_id,
            session_id,
            offset,
            revision,
        } => history_page(delegate, request_id, session_id, offset, revision, sink),
        EngineCommand::ReplayInteractions { request_id } => {
            replay_interactions(request_id, table, sink);
        }
        EngineCommand::RuntimeStatus { request_id } => {
            handle_runtime_status(request_id, tasks, sink);
        }
        _ => unreachable!("only read commands enter the shared query route"),
    }
}

fn handle_attention(id: u64, sink: &EventSink) {
    let result = serde_json::to_value(sink.attention().as_ref()).map_err(|error| error.to_string());
    let _ = sink.send(EngineEvent::CommandResult { id, result });
}

fn handle_runtime_status(
    id: u64,
    tasks: &runtime::background_tasks::BackgroundTasks,
    sink: &EventSink,
) {
    let result =
        serde_json::to_value(sink.runtime_status(tasks)).map_err(|error| error.to_string());
    let _ = sink.send(EngineEvent::CommandResult { id, result });
}

fn replay_interactions(id: Option<u64>, table: Option<&RequestTable>, sink: &EventSink) {
    let pending = table.map_or_else(Vec::new, |table| table.replay(sink));
    if let Some(id) = id {
        let _ = sink.send(EngineEvent::CommandResult {
            id,
            result: Ok(serde_json::json!({"pending":pending})),
        });
    }
}

fn history_page(
    delegate: &Arc<dyn EngineDelegate>,
    id: u64,
    session_id: String,
    offset: usize,
    revision: Option<String>,
    sink: &EventSink,
) {
    let delegate = Arc::clone(delegate);
    let sink = sink.clone();
    tokio::task::spawn_blocking(move || {
        let result = delegate.history_page(&session_id, offset, revision.as_deref());
        let _ = sink.send(EngineEvent::CommandResult { id, result });
    });
}

fn handle_subagent_cancel(id: u64, agent_id: &str, sink: &EventSink) {
    let result = sink.completions.cancel_subagent(agent_id);
    let _ = sink.send(EngineEvent::CommandResult { id, result });
}

fn handle_background_task(
    action: engine_events::BackgroundTaskAction,
    tasks: &runtime::background_tasks::BackgroundTasks,
    tx: &EventSink,
) {
    match action {
        engine_events::BackgroundTaskAction::Watch => {
            let tx = tx.clone();
            tasks.set_sink(move |event| {
                let _ = tx.send(EngineEvent::BackgroundTask(event));
            });
        }
        engine_events::BackgroundTaskAction::Stop { id } => {
            if let Err(message) = tasks.stop(&id) {
                let _ = tx.send(EngineEvent::BackgroundTaskError { id, message });
            }
        }
        engine_events::BackgroundTaskAction::Inspect { id } => tasks.inspect(&id),
    }
}

/// Handle delivery without acquiring the execution/session mutex.
fn handle_input(
    delegate: &dyn EngineDelegate,
    id: u64,
    action: engine_events::InputAction,
    sink: &EventSink,
    controls: &mut InteractionControls,
) -> bool {
    let result = admit_input(delegate, action, sink);
    let (result, cancelled) = match result {
        Ok(crate::session_inputs::InputActionResult {
            receipt,
            state,
            cancel: cancelled,
            prompt,
            lifecycle_released,
        }) => {
            if cancelled {
                delegate.abort_signal().abort();
            }
            if let Some(text) = prompt {
                let _ = sink.send(EngineEvent::PromptAccepted { text });
            }
            if let Some(state) = state {
                let _ = sink.send(EngineEvent::InputState(state));
            }
            // A host may have changed settings or replaced its transcript
            // under this lease. Refresh presentation from the engine after
            // releasing ownership, before any queued turn can start.
            if lifecycle_released && sink.inputs.enabled() {
                if let Some(view) = delegate.display_snapshot() {
                    let _ = sink.send(EngineEvent::SessionDisplay(Box::new(view)));
                }
            }
            if sink.inputs.watch_background() {
                if let Some(tasks) = delegate.background_tasks() {
                    handle_background_task(
                        engine_events::BackgroundTaskAction::Watch,
                        &tasks,
                        sink,
                    );
                }
            }
            if lifecycle_released {
                controls.refresh(sink);
                controls.retry();
            }
            (Ok(receipt), cancelled)
        }
        Err(error) => (Err(error), false),
    };
    let _ = sink.send(EngineEvent::CommandResult { id, result });
    cancelled
}

/// Every engine-owned input, including an interaction reply, uses the same
/// pause and lifecycle admission checks before it can schedule model work.
pub(crate) fn admit_input(
    delegate: &dyn EngineDelegate,
    action: engine_events::InputAction,
    sink: &EventSink,
) -> Result<crate::session_inputs::InputActionResult, String> {
    if matches!(
        action,
        engine_events::InputAction::Submit { .. }
            | engine_events::InputAction::Flush
            | engine_events::InputAction::FlushOrCancel
            | engine_events::InputAction::Escape
    ) && delegate.tool_control().1
    {
        Err("Tool execution is paused by the user".to_owned())
    } else {
        sink.inputs
            .action(action, delegate.turn_input_inbox().as_ref())
    }
}

struct TurnInput {
    blocks: Vec<ContentBlock>,
    management: Option<(String, engine_events::ManagementContext)>,
    image_policy: engine_events::ImageInputPolicy,
    inputs: Vec<engine_events::TurnInput>,
    shown: Vec<engine_events::InputEcho>,
    context: Option<engine_events::PromptContext>,
}

impl TurnInput {
    fn goal_source(&self) -> Option<engine_events::InputSource> {
        self.shown
            .iter()
            .map(|echo| echo.source)
            .find(|source| matches!(source, engine_events::InputSource::Goal(_)))
    }

    fn label(&self) -> String {
        if self.goal_source().is_some() {
            return "Pursuing goal".into();
        }
        self.management.as_ref().map_or_else(
            || {
                self.inputs.first().map_or_else(
                    || turn_label(&self.blocks),
                    |input| input.display.chars().take(80).collect(),
                )
            },
            |(line, _)| line.chars().take(80).collect(),
        )
    }

    fn ids(&self) -> Vec<u64> {
        self.inputs.iter().map(|input| input.id).collect()
    }

    fn from_command(command: EngineCommand) -> Self {
        let (blocks, mut context, management, shown) = match command {
            EngineCommand::Prompt {
                blocks,
                context,
                shown,
            } => (blocks, context, None, shown),
            EngineCommand::Management {
                line,
                context,
                build,
            } => (Vec::new(), context, Some((line, build)), Vec::new()),
            _ => unreachable!(),
        };
        let image_policy = context
            .as_ref()
            .map_or(engine_events::ImageInputPolicy::Native, |context| {
                context.image_policy
            });
        Self {
            blocks,
            management,
            image_policy,
            inputs: context
                .as_mut()
                .map_or_else(Vec::new, |context| std::mem::take(&mut context.inputs)),
            shown,
            context,
        }
    }
}

enum TurnOutcome {
    Rejected(String),
    Finished(Result<Box<TurnComplete>, RuntimeError>),
}

fn report_turn_worker_result(evt_tx: &EventSink, result: TurnOutcome, input_ids: Vec<u64>) {
    match result {
        TurnOutcome::Rejected(message) => {
            let _ = evt_tx.reject_prompt(message, input_ids);
        }
        TurnOutcome::Finished(Ok(complete)) => {
            let _ = evt_tx.send(EngineEvent::TurnComplete(*complete));
        }
        TurnOutcome::Finished(Err(error)) => {
            let _ = evt_tx.send(EngineEvent::TurnFailed {
                message: error.to_string(),
                context_window: error.is_context_window_blocked(),
            });
        }
    }
}

fn execute_turn_worker(
    worker: &dyn EngineDelegate,
    mut input: TurnInput,
    turn_tx: &EventSink,
    turn_table: &RequestTable,
    turn_tasks: runtime::background_tasks::BackgroundTasks,
    admitted: &mut bool,
) -> TurnOutcome {
    if let Err(message) = turn_tx.completions.begin(input.context.as_ref()) {
        return TurnOutcome::Rejected(message);
    }
    *admitted = true;
    let result = (|| {
        if let Some(context) = &input.context {
            if !context.trace_id.is_empty() {
                worker.set_trace_id(&context.trace_id);
            }
        }
        let model = turn_tx
            .inputs
            .enabled()
            .then(|| worker.model_name())
            .flatten();
        let _ = turn_tx.send(EngineEvent::TurnStarted {
            label: input.label(),
            model,
            inputs: input.ids(),
        });
        let mut observer = ObserverAdapter::with_sink(turn_tx.clone())
            .with_subagent_relay(SubagentRelay::new(turn_tx.clone()))
            .with_background_tasks(turn_tasks);
        observer.initial_inputs = input
            .inputs
            .iter()
            .map(engine_events::TurnInput::view)
            .collect();
        observer.shown = std::mem::take(&mut input.shown);
        let mut prompter = PrompterAdapter {
            tx: turn_tx.clone(),
            table: turn_table.clone(),
        };
        if input.management.is_none() && worker.requires_host_context() {
            let context =
                futures::executor::block_on(prompter.host_call(engine_events::HostCall::Context))
                    .map_err(RuntimeError::new)?;
            worker.apply_host_context(context)?;
        }
        if let Some(context) = input
            .context
            .as_mut()
            .filter(|c| c.managed_mcp.is_some() || c.knowledge.is_some())
        {
            let turn = runtime::managed_tools::Turn::start(
                context.managed_mcp.take(),
                context.knowledge.take(),
                Arc::new(PrompterAdapter {
                    tx: turn_tx.clone(),
                    table: turn_table.clone(),
                }),
            );
            observer.managed_mcp = Some(turn);
        }
        execute_input(worker, input, &mut observer, &mut prompter)
    })();
    TurnOutcome::Finished(result.map(Box::new))
}

fn spawn_turn_worker(
    delegate: Arc<dyn EngineDelegate>,
    input: TurnInput,
    sink: EventSink,
    table: RequestTable,
    inbox: Option<runtime::turn_input::TurnInputInbox>,
    tasks: runtime::background_tasks::BackgroundTasks,
) -> tokio::task::JoinHandle<()> {
    // The same blocking worker owns admission, execution and durable completion.
    // The command pump remains available through all three stages.
    tokio::task::spawn_blocking(move || {
        let input_ids = input.ids();
        let goal = input.goal_source();
        let mut admitted = false;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute_turn_worker(
                delegate.as_ref(),
                input,
                &sink,
                &table,
                tasks,
                &mut admitted,
            )
        }))
        .unwrap_or_else(|panic| {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            if admitted {
                TurnOutcome::Finished(Err(RuntimeError::new(format!(
                    "engine turn panicked: {message}"
                ))))
            } else {
                TurnOutcome::Rejected(format!("engine admission panicked: {message}"))
            }
        });
        if let Some(source) = goal {
            if !matches!(&result, TurnOutcome::Finished(Ok(turn)) if !turn.cancelled) {
                delegate.retire_goal(source, true);
            }
        }
        table.close_turn(&sink);
        if let Some(inbox) = inbox {
            let unapplied = inbox.finish();
            if !unapplied.is_empty() {
                let _ = sink.send(EngineEvent::InputDeferred(unapplied));
            }
        }
        flush_prompt_history(delegate.as_ref(), &sink);
        if sink.inputs.enabled() {
            if let Some(view) = delegate.display_snapshot() {
                let _ = sink.send(EngineEvent::SessionDisplay(Box::new(view)));
            }
        }
        report_turn_worker_result(&sink, result, input_ids);
        let _ = sink.send(EngineEvent::State(EngineState::Idle));
    })
}

fn report_finalizer_result(result: Result<(), tokio::task::JoinError>, evt_tx: &EventSink) {
    if let Err(error) = result {
        // A panicked finalizer does not prove that its durable completion
        // failed. Preserve that uncertainty for recovery.
        let _ = evt_tx.reject_prompt(
            format!("engine completion failed: {error}; inspect the saved session before retrying"),
            Vec::new(),
        );
        let _ = evt_tx.send(EngineEvent::State(EngineState::Idle));
    }
}

/// Drive a single [`EngineCommand::Prompt`]: install the adapters, run the turn
/// on a blocking task, and concurrently service answer/cancel commands until it
/// finishes. Returns the shutdown reason if a close or disconnection arrived
/// mid-turn, so the caller tears the session down after the aborted turn drains.
async fn run_one_turn(
    delegate: &Arc<dyn EngineDelegate>,
    input: TurnInput,
    evt_tx: &EventSink,
    tcmd_rx: &mut SessionCommands,
    requests: &RequestTable,
    tasks: &runtime::background_tasks::BackgroundTasks,
    controls: &mut InteractionControls,
) -> Option<ShutdownReason> {
    let table = requests.turn();
    let abort = delegate.abort_signal();
    abort.reset();
    let inbox = delegate.turn_input_inbox();
    evt_tx.inputs.attach_inbox(inbox.clone());
    if let Some(inbox) = &inbox {
        inbox.begin();
    }
    if let Some(state) = evt_tx.inputs.reserve_turn() {
        let _ = evt_tx.send(EngineEvent::InputState(state));
    }
    let _ = evt_tx.send(EngineEvent::State(EngineState::Running));

    let mut handle = spawn_turn_worker(
        delegate.clone(),
        input,
        evt_tx.clone(),
        table.clone(),
        inbox.clone(),
        tasks.clone(),
    );

    let mut shutdown = None;
    let mut deferred = None;
    loop {
        if shutdown.is_none() {
            controls.start_next(delegate, evt_tx);
        }
        tokio::select! {
            biased;
            cmd = tcmd_rx.recv(), if shutdown.is_none() && deferred.is_none() => match cmd {
                Some(command) if !evt_tx.inputs.is_running() => {
                    // EventSink releases the shared input phase only after
                    // durable terminal processing, before notifying the host.
                    // Retain the first follow-up in FIFO order and let the
                    // finalizer return before dispatching it as idle work.
                    deferred = Some(command);
                }
                Some(EngineCommand::Interactions { id, action }) => {
                    controls.command(id, action, true, evt_tx);
                }
                Some(EngineCommand::Input { id, action }) => {
                    if handle_input(delegate.as_ref(), id, action, evt_tx, controls) {
                        table.close_turn(evt_tx);
                    }
                }
                Some(EngineCommand::Steer { inputs }) => {
                    let refused = match &inbox {
                        Some(inbox) => inbox.admit(inputs).err(),
                        None => Some(inputs),
                    };
                    if let Some(inputs) = refused {
                        let _ = evt_tx.send(EngineEvent::InputDeferred(inputs));
                    }
                }
                Some(command @ (EngineCommand::PermissionAnswer { .. }
                    | EngineCommand::QuestionAnswer { .. }
                    | EngineCommand::ManagedMcpAnswer { .. }
                    | EngineCommand::HostContextAnswer { .. })) => table.answer(command, evt_tx),
                Some(EngineCommand::BackgroundTask { action }) => handle_background_task(action, tasks, evt_tx),
                Some(command @ (EngineCommand::HistoryPage { .. } | EngineCommand::ReplayInteractions { .. } | EngineCommand::RuntimeStatus { .. })) => read_session(command, delegate, Some(&table), tasks, evt_tx),
                Some(EngineCommand::RefreshAgents) => refresh_agents(delegate, evt_tx),
                Some(EngineCommand::Attention { request_id }) => handle_attention(request_id, evt_tx),
                Some(EngineCommand::Completion { id, action }) => controls.completion(id, action, evt_tx),
                Some(EngineCommand::CancelSubagent { request_id, agent_id }) => handle_subagent_cancel(request_id, &agent_id, evt_tx),
                // Both paths abort and reap; only explicit Close persists.
                command @ (Some(EngineCommand::Close) | None) => {
                    evt_tx.interactions.begin_close();
                    shutdown = Some(if command.is_some() {
                        ShutdownReason::ExplicitClose
                    } else {
                        ShutdownReason::Disconnected
                    });
                    tasks.begin_shutdown();
                    abort.abort();
                    table.close_turn(evt_tx);
                }
                // Cancel aborts the in-flight turn; it then
                // finishes (cancelled) and we fall through to the `result` arm.
                Some(EngineCommand::Cancel) => {
                    cancel_input_queue(evt_tx);
                    abort.abort();
                    table.close_turn(evt_tx);
                }
                Some(EngineCommand::DirectTool { request_id, .. }) => refuse_busy(request_id, evt_tx),
                // A Prompt arriving mid-turn is a renderer bug (renderers serialize
                // turns). Ignore it rather than interleave.
                Some(_) => {}
            },
            () = evt_tx.completions.delivery_changed() => controls.deliver_completions(),
            () = tasks.control_changed(), if shutdown.is_none() => controls.retry(),
            () = controls.finished(evt_tx), if controls.is_active() => {}
            result = &mut handle => {
                report_finalizer_result(result, evt_tx);
                break;
            }
        }
    }
    if let Some(command) = deferred {
        debug_assert!(tcmd_rx.pending.is_none());
        tcmd_rx.pending = Some(command);
    }
    shutdown
}

/// Why a direct tool call has no result. Only a refusal proves that nothing
/// ran; a caller must not resend after `Unknown` as if it had been refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectToolError {
    /// Refused before the tool could run.
    Refused(String),
    /// Admitted, then failed, cancelled or lost its result: the tool may have
    /// run.
    Unknown(String),
}

/// One [`EngineCommand::DirectTool`].
enum DirectCall {
    Immediate {
        request_id: u64,
        name: String,
        input: String,
    },
    Resolved {
        receipt: engine_events::InteractionReceipt,
    },
}

impl DirectCall {
    fn from_command(command: EngineCommand) -> Self {
        match command {
            EngineCommand::DirectTool {
                request_id,
                name,
                input,
            } => DirectCall::Immediate {
                request_id,
                name,
                input,
            },
            EngineCommand::ResumeDirectInteraction { receipt } => DirectCall::Resolved { receipt },
            _ => unreachable!(),
        }
    }
}

/// A direct call that arrives while other work holds the engine is refused, not
/// queued: nothing ran, so the caller has a definite answer.
fn refuse_busy(request_id: u64, sink: &EventSink) {
    refuse_direct(request_id, sink, "the session is busy; nothing was run");
}

fn refuse_direct(id: u64, sink: &EventSink, message: &str) {
    let _ = sink.send(EngineEvent::CommandResult {
        id,
        result: Ok(serde_json::json!({ "refused": message })),
    });
}

fn spawn_direct_worker(
    delegate: &Arc<dyn EngineDelegate>,
    call: DirectCall,
    receipt: Option<engine_events::InteractionReceipt>,
    table: &RequestTable,
    evt_tx: &EventSink,
) -> tokio::task::JoinHandle<
    Result<Option<runtime::external_a2a::ExternalToolResult>, DirectToolError>,
> {
    let worker = Arc::clone(delegate);
    let mut prompter = PrompterAdapter {
        tx: evt_tx.clone(),
        table: table.clone(),
    };
    let _ = evt_tx.send(EngineEvent::State(EngineState::Running));
    let direct_sink = evt_tx.clone();
    tokio::task::spawn_blocking(move || {
        let result = match call {
            DirectCall::Immediate { name, input, .. } => worker
                .run_direct_tool(&name, &input, &mut prompter)
                .map(Some),
            DirectCall::Resolved { receipt } => {
                let journal = prompter
                    .tx
                    .interactions
                    .journal()
                    .map_err(DirectToolError::Refused)?
                    .ok_or_else(|| {
                        DirectToolError::Refused("interactions are no longer configured".into())
                    })?;
                worker
                    .continue_direct_interaction(receipt, journal, &mut prompter)
                    .map(|()| None)
            }
        };
        if let Some(receipt) = receipt {
            if matches!(result, Ok(None)) {
                direct_sink.interactions.return_delivery(receipt);
            }
            if let Ok(Some(journal)) = direct_sink.interactions.journal() {
                if let Ok(snapshot) = journal.snapshot() {
                    let _ = direct_sink.send(EngineEvent::Interactions(snapshot));
                }
            }
        }
        result
    })
}

fn direct_result(
    result: Result<
        Result<Option<runtime::external_a2a::ExternalToolResult>, DirectToolError>,
        tokio::task::JoinError,
    >,
    has_request: bool,
) -> Result<serde_json::Value, String> {
    match result {
        Ok(Ok(Some(result))) => Ok(serde_json::json!({
            "content": result.content,
            "isError": result.is_error,
            "pendingInteraction": result.pending,
            "_meta": { "sudocode": { "directA2a": { "audit": result.audit } } },
        })),
        Ok(Ok(None)) => {
            // Completion and a foreign live claimant both return
            // the transient delivery lease. The journal determines
            // whether another attempt can run; errors wait for an
            // explicit retry instead of spinning the idle pump.
            Ok(serde_json::Value::Null)
        }
        Ok(Err(DirectToolError::Refused(reason))) => {
            if has_request {
                Ok(serde_json::json!({ "refused": reason }))
            } else {
                Err(reason)
            }
        }
        Ok(Err(DirectToolError::Unknown(detail))) => Err(detail),
        Err(join_error) => Err(format!("direct tool call panicked: {join_error}")),
    }
}

/// Run one [`EngineCommand::DirectTool`] on a blocking task while servicing its
/// permission prompts through the same request table a turn uses. Returns the
/// shutdown reason if a close or disconnection arrived meanwhile.
async fn run_direct_tool(
    delegate: &Arc<dyn EngineDelegate>,
    call: DirectCall,
    evt_tx: &EventSink,
    tcmd_rx: &mut SessionCommands,
    requests: &RequestTable,
    tasks: &runtime::background_tasks::BackgroundTasks,
    controls: &mut InteractionControls,
) -> Option<ShutdownReason> {
    let request_id = match &call {
        DirectCall::Immediate { request_id, .. } => Some(*request_id),
        DirectCall::Resolved { .. } => None,
    };
    let receipt = match &call {
        DirectCall::Resolved { receipt } => Some(*receipt),
        DirectCall::Immediate { .. } => None,
    };
    if let Err(message) = evt_tx.inputs.begin_direct() {
        if let Some(id) = request_id {
            refuse_direct(id, evt_tx, &message);
        } else {
            let _ = evt_tx.send(EngineEvent::InteractionError { message });
        }
        return None;
    }
    let table = requests.turn();
    let abort = delegate.abort_signal();
    abort.reset();
    let mut handle = spawn_direct_worker(delegate, call, receipt, &table, evt_tx);
    let mut shutdown = None;
    loop {
        if shutdown.is_none() {
            controls.start_next(delegate, evt_tx);
        }
        tokio::select! {
            biased;
            cmd = tcmd_rx.recv(), if shutdown.is_none() => match cmd {
                Some(EngineCommand::Input { id, action }) => {
                    if handle_input(delegate.as_ref(), id, action, evt_tx, controls) { table.close_turn(evt_tx); }
                }
                Some(command @ (EngineCommand::PermissionAnswer { .. }
                    | EngineCommand::QuestionAnswer { .. }
                    | EngineCommand::ManagedMcpAnswer { .. }
                    | EngineCommand::HostContextAnswer { .. })) => table.answer(command, evt_tx),
                Some(EngineCommand::Interactions { id, action }) => {
                    controls.command(id, action, true, evt_tx);
                }
                Some(EngineCommand::Steer { inputs }) => {
                    let _ = evt_tx.send(EngineEvent::InputDeferred(inputs));
                }
                Some(EngineCommand::DirectTool { request_id, .. }) => refuse_busy(request_id, evt_tx),
                Some(EngineCommand::BackgroundTask { action }) => handle_background_task(action, tasks, evt_tx),
                Some(command @ (EngineCommand::HistoryPage { .. } | EngineCommand::ReplayInteractions { .. } | EngineCommand::RuntimeStatus { .. })) => read_session(command, delegate, Some(&table), tasks, evt_tx),

                Some(EngineCommand::RefreshAgents) => refresh_agents(delegate, evt_tx),
                Some(EngineCommand::Attention { request_id }) => handle_attention(request_id, evt_tx),
                Some(EngineCommand::Completion { id, action }) => controls.completion(id, action, evt_tx),
                Some(EngineCommand::CancelSubagent { request_id, agent_id }) => handle_subagent_cancel(request_id, &agent_id, evt_tx),
                command @ (Some(EngineCommand::Close) | None) => {
                    evt_tx.interactions.begin_close();
                    shutdown = Some(if command.is_some() {
                        ShutdownReason::ExplicitClose
                    } else {
                        ShutdownReason::Disconnected
                    });
                    abort.abort();
                    table.close_turn(evt_tx);
                }
                Some(EngineCommand::Cancel) => {
                    cancel_input_queue(evt_tx);
                    abort.abort();
                    table.close_turn(evt_tx);
                }
                // The host serializes turns and direct calls on one lane, so a
                // prompt arriving here is a renderer bug. Ignore it, as a turn
                // does, rather than interleave.
                Some(_) => {}
            },
            () = tasks.control_changed(), if shutdown.is_none() => controls.retry(),
            () = controls.finished(evt_tx), if controls.is_active() => {}
            result = &mut handle => {
                table.close_turn(evt_tx);
                let result = direct_result(result, request_id.is_some());
                // A permission prompt moves the reported state; the session is
                // idle again either way. Say so before the reply, while the
                // caller still holds the session's event listener, so the next
                // turn cannot receive this call's state.
                let _ = evt_tx.send(EngineEvent::State(EngineState::Idle));
                evt_tx.inputs.finish_direct();
                controls.scan();
                if let Some(id) = request_id {
                    let _ = evt_tx.send(EngineEvent::CommandResult { id, result });
                } else if let Err(message) = result {
                    let _ = evt_tx.send(EngineEvent::InteractionError { message });
                }
                break;
            }
        }
    }
    shutdown
}

fn execute_input(
    delegate: &dyn EngineDelegate,
    input: TurnInput,
    observer: &mut ObserverAdapter,
    prompter: &mut PrompterAdapter,
) -> Result<TurnComplete, RuntimeError> {
    if let Some((line, build)) = input.management {
        let cancelled = delegate.run_management(&line, &build, observer)?;
        return Ok(TurnComplete {
            iterations: 0,
            turn_usage: TokenUsage::default(),
            session_usage: TokenUsage::default(),
            cancelled,
            response_model: None,
            auto_compaction: None,
        });
    }
    let blocks = if input.inputs.is_empty() {
        delegate.prepare_prompt(input.blocks, input.image_policy)?
    } else {
        delegate.prepare_inputs(input.inputs, input.image_policy)?
    };
    prompter
        .tx
        .interactions
        .refresh(delegate, &prompter.tx)
        .map_err(RuntimeError::new)?;
    // Host context and image preparation can rebuild the runtime. Install the
    // question bridge and catalog on the actual runtime selected to execute.
    if let Some(turn) = &observer.managed_mcp {
        delegate.bind_managed_mcp(turn);
    }
    delegate.set_host_services(delegate.requires_host_context().then(|| {
        Arc::new(PrompterAdapter {
            tx: prompter.tx.clone(),
            table: prompter.table.clone(),
        }) as Arc<dyn HostServices>
    }));
    delegate.set_question_prompter(Box::new(QuestionAdapter {
        tx: prompter.tx.clone(),
        table: prompter.table.clone(),
    }));
    match (
        delegate.managed_goal(),
        input.context.and_then(|c| c.host_managed_goal),
    ) {
        (None, None) => delegate.run_turn(blocks, observer, prompter),
        (Some(goal), Some(claim)) => {
            let [ContentBlock::Text { text }] = blocks.as_slice() else {
                return Err(RuntimeError::new(
                    "managed goals require a single text prompt",
                ));
            };
            let prompt = text.clone();
            goal.execute(claim, &prompt, &delegate.abort_signal(), || {
                delegate.run_turn(blocks, observer, prompter)
            })
        }
        _ => Err(RuntimeError::new("missing host-managed goal authorization")),
    }
}

/// Short human label for a turn (first non-empty line of the first text block).
fn turn_label(blocks: &[ContentBlock]) -> String {
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            if let Some(line) = text.lines().find(|l| !l.trim().is_empty()) {
                return line.chars().take(80).collect();
            }
        }
    }
    String::new()
}

/// `RuntimeObserver` → [`EngineEvent`] (fire-and-forget). All seven runtime
/// callbacks map straight to an event.
///
/// Only the shared driver constructs observers, for model and management work.
struct ObserverAdapter {
    managed_mcp: Option<Arc<runtime::managed_tools::Turn>>,
    managed_calls: std::collections::BTreeSet<String>,
    tx: EventSink,
    subagents: Option<SubagentRelay>,
    tasks: runtime::background_tasks::BackgroundTasks,
    initial_inputs: Vec<engine_events::InputView>,
    /// Drawn by the host already: saved with the prompt, never announced.
    shown: Vec<engine_events::InputEcho>,
}

#[async_trait::async_trait]
impl runtime::managed_tools::Host for PrompterAdapter {
    async fn request(
        &self,
        operation: runtime::managed_tools::Operation,
        params: serde_json::Value,
    ) -> Option<runtime::managed_tools::Reply> {
        let (tx, rx) = oneshot::channel();
        let _lease = self
            .table
            .begin_request(&self.tx, PendingAnswer::ManagedMcp(tx), |id| {
                EngineEvent::ManagedMcpRequest {
                    id,
                    operation,
                    params,
                }
            });
        rx.await.ok().flatten()
    }
}

impl ObserverAdapter {
    fn with_sink(tx: EventSink) -> Self {
        Self {
            tasks: runtime::background_tasks::BackgroundTasks::default(),
            tx,
            managed_mcp: None,
            managed_calls: std::collections::BTreeSet::new(),
            subagents: None,
            initial_inputs: Vec::new(),
            shown: Vec::new(),
        }
    }

    /// Reuse one registry across the whole session instead of one turn.
    #[must_use]
    fn with_background_tasks(mut self, tasks: runtime::background_tasks::BackgroundTasks) -> Self {
        self.tasks = tasks;
        self
    }

    /// Also report what spawned sub-agents do, as [`EngineEvent::Subagent`]
    /// through `relay`. Without this, sub-agents run unobserved.
    #[must_use]
    fn with_subagent_relay(mut self, relay: SubagentRelay) -> Self {
        self.subagents = Some(relay);
        self
    }
}

/// One session event route, retained by children that outlive their parent turn.
#[derive(Clone)]
struct SubagentRelay {
    tx: EventSink,
}

impl SubagentRelay {
    fn new(tx: EventSink) -> Self {
        Self { tx }
    }

    fn emit(&self, event: runtime::SubagentEvent) {
        let _ = self.tx.send(EngineEvent::Subagent(event));
    }
}

impl RuntimeObserver for ObserverAdapter {
    fn interaction_journal(
        &self,
    ) -> Result<Option<Arc<runtime::session_interactions::InteractionJournal>>, RuntimeError> {
        self.tx.interactions.journal().map_err(RuntimeError::new)
    }

    fn input_context_action(
        &self,
        inputs: &[runtime::turn_input::InputEcho],
    ) -> Result<Option<runtime::image_input::ToolContextAction>, RuntimeError> {
        self.tx
            .interactions
            .input_context_action(inputs)
            .map_err(RuntimeError::new)
    }
    fn validate_input_echoes(
        &self,
        inputs: &[runtime::turn_input::InputEcho],
    ) -> Result<(), RuntimeError> {
        self.tx
            .interactions
            .validate_inputs(inputs)
            .map_err(RuntimeError::new)
    }
    fn prompt_echoes(&self) -> Vec<runtime::turn_input::InputEcho> {
        self.shown
            .iter()
            .cloned()
            .chain(
                self.initial_inputs
                    .iter()
                    .map(engine_events::InputView::echo),
            )
            .collect()
    }
    fn on_prompt_committed(&mut self) {
        // Host-owned input queues have already echoed these inputs. Their
        // interaction receipts still retire only after this durable commit.
        for echo in &self.shown {
            if matches!(echo.source, engine_events::InputSource::Interaction(_)) {
                let _ = self.tx.commit_interaction(echo.source);
            }
        }
        for input in std::mem::take(&mut self.initial_inputs) {
            let _ = self.tx.send(EngineEvent::InputCommitted(input));
        }
    }
    fn on_input_committed(&mut self, input: &runtime::turn_input::InputView) {
        let _ = self.tx.send(EngineEvent::InputCommitted(input.clone()));
    }
    fn on_interaction_delivery_returned(&mut self, receipt: engine_events::InteractionReceipt) {
        self.initial_inputs
            .retain(|input| input.source != engine_events::InputSource::Interaction(receipt));
        self.shown
            .retain(|input| input.source != engine_events::InputSource::Interaction(receipt));
        let _ = self
            .tx
            .send(EngineEvent::InteractionDeliveryReturned(receipt));
    }
    fn compaction_sink(&self) -> Option<runtime::compaction_scope::CompactionSink> {
        let tx = self.tx.clone();
        Some(Arc::new(move |event| {
            let _ = tx.send(EngineEvent::Compaction(event));
        }))
    }

    fn on_compaction(&mut self, event: &runtime::CompactionProgress) {
        let _ = self.tx.send(EngineEvent::Compaction(event.clone()));
    }

    fn on_notice(&mut self, text: &str) {
        let _ = self.tx.send(EngineEvent::Notice { text: text.into() });
    }

    fn redact_assistant_history(&self, blocks: &mut [ContentBlock]) {
        if let Some(turn) = &self.managed_mcp {
            turn.redact_history(blocks);
        }
    }

    fn on_response_committed(&mut self) {
        if let Some(turn) = &self.managed_mcp {
            let segments = turn.commit_segments();
            if !segments.is_empty() {
                let _ = self.tx.send(EngineEvent::KnowledgeSegments(segments));
            }
        }
    }

    fn on_response_block_start(&mut self, thinking: bool) {
        if let Some(turn) = &self.managed_mcp {
            turn.begin_segment();
        }
        let _ = self.tx.send(EngineEvent::ResponseBlockStarted { thinking });
    }

    fn on_thinking_delta(&mut self, delta: &str) {
        let _ = self
            .tx
            .send(EngineEvent::ThinkingDelta { text: delta.into() });
    }

    fn on_text_delta(&mut self, delta: &str) {
        let origin = self
            .managed_mcp
            .as_ref()
            .and_then(|turn| turn.record_delta(delta));
        let _ = self.tx.send(EngineEvent::TextDelta {
            text: delta.into(),
            origin,
        });
    }

    fn on_tool_use(&mut self, id: &str, name: &str, input: &str) {
        if let Some(turn) = self
            .managed_mcp
            .as_ref()
            .filter(|t| t.intercepts(name, input))
        {
            self.managed_calls.insert(id.to_owned());
            if let Some(summary) = turn.started(id, name, input) {
                let _ = self.tx.send(EngineEvent::ManagedMcpUpdate {
                    id: id.into(),
                    summary,
                });
            }
            return;
        }
        let _ = self.tx.send(EngineEvent::ToolCall {
            id: id.into(),
            name: name.into(),
            input: input.into(),
        });
    }

    fn on_tool_started(&mut self, id: &str, name: &str, input: &str) {
        if self.managed_calls.contains(id) {
            return;
        }
        let _ = self.tx.send(EngineEvent::ToolStarted {
            id: id.into(),
            name: name.into(),
            input: input.into(),
        });
    }

    fn on_tool_result(
        &mut self,
        assistant_message_id: Option<&str>,
        tool_use_id: &str,
        tool_name: &str,
        output: &str,
        is_error: bool,
    ) {
        if self.managed_calls.remove(tool_use_id) {
            if let Some(summary) = self
                .managed_mcp
                .as_ref()
                .and_then(|turn| turn.finished(tool_use_id))
            {
                let _ = self.tx.send(EngineEvent::ManagedMcpUpdate {
                    id: tool_use_id.into(),
                    summary,
                });
            }
            return;
        }
        let _ = self.tx.send(EngineEvent::ToolResult {
            assistant_message_id: assistant_message_id.map(str::to_owned),
            id: tool_use_id.into(),
            name: tool_name.into(),
            output: output.into(),
            is_error,
        });
    }

    fn on_model(&mut self, wire_model: &str) {
        let _ = self.tx.send(EngineEvent::ModelResolved {
            wire_model: wire_model.into(),
        });
    }

    fn on_usage(&mut self, usage: &TokenUsage) {
        let _ = self.tx.send(EngineEvent::Usage(*usage));
    }

    fn on_prompt_cache(&mut self, event: &runtime::PromptCacheEvent) {
        let _ = self.tx.send(EngineEvent::PromptCache(event.clone()));
    }

    fn on_permission_denied(&mut self, id: &str, name: &str, input: &str, reason: &str) {
        if self.managed_calls.contains(id) {
            return;
        }
        let _ = self.tx.send(EngineEvent::PermissionDenied {
            id: id.into(),
            name: name.into(),
            input: input.into(),
            reason: reason.into(),
        });
    }

    fn on_message_stop(&mut self) {
        let _ = self.tx.send(EngineEvent::MessageComplete);
    }

    fn tool_progress_sink(&self) -> Option<runtime::ProgressSink> {
        // Live tool progress fires from deep inside tool execution, off this
        // thread, so it can't ride the `&mut self` hooks above. Hand the runtime
        // a `Send + Sync` sink that forwards to the same session event channel.
        // `std::sync::mpsc::Sender` is `Send` but not `Sync`, so wrap it so the
        // closure satisfies `ProgressSink`'s `Send + Sync` bound.
        let tx = Arc::new(Mutex::new(self.tx.clone()));
        Some(runtime::ProgressSink::new(move |event| {
            let _ = tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send(EngineEvent::ToolProgress(event));
        }))
    }

    fn hook_progress_sink(&self) -> Option<runtime::HookProgressSink> {
        // Plugin-hook progress fires from the pre/post-tool hook runners, which
        // the runtime forwards through a `Send + Sync` reporter — so, exactly as
        // for `tool_progress_sink`, hand it a sink wrapping the same session
        // event channel (`std::sync::mpsc::Sender` is `Send` but not `Sync`, so
        // wrap it to satisfy the `Send + Sync` bound).
        let tx = Arc::new(Mutex::new(self.tx.clone()));
        Some(runtime::HookProgressSink::new(move |event| {
            let _ = tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send(EngineEvent::HookProgress(event));
        }))
    }

    fn retry_sink(&self) -> Option<runtime::RetrySink> {
        // Same shape and same reason as `hook_progress_sink`: the emitter is
        // the HTTP transport on its own task, so the channel is wrapped to be
        // `Send + Sync`. Reporting retries through the seam is what stops the
        // transport writing to the terminal behind the renderer's back.
        let tx = Arc::new(Mutex::new(self.tx.clone()));
        Some(runtime::RetrySink::new(move |event| {
            let _ = tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .send(EngineEvent::Retry(event));
        }))
    }

    fn subagent_sink(&self) -> Option<runtime::SubagentSink> {
        let relay = self.subagents.clone()?;
        let journal = relay.tx.completions.journal();
        Some(
            runtime::SubagentSink::new(move |event| relay.emit(event))
                .with_completion_journal(journal),
        )
    }

    fn background_tasks(&self) -> Option<runtime::background_tasks::BackgroundTasks> {
        let journal = self
            .subagents
            .as_ref()
            .and_then(|relay| relay.tx.completions.journal());
        Some(self.tasks.clone().with_completion(journal))
    }
}

/// Emit [`EngineEvent::PermissionRequest`] and await a oneshot until the pump routes the matching
/// [`EngineCommand::PermissionAnswer`] back.
#[derive(Clone)]
struct PrompterAdapter {
    tx: EventSink,
    table: RequestTable,
}

impl PrompterAdapter {
    fn host_call(
        &self,
        call: engine_events::HostCall,
    ) -> runtime::PromptReply<Result<String, String>> {
        let (answer_tx, answer_rx) = oneshot::channel();
        let lease =
            self.table
                .begin_request(&self.tx, PendingAnswer::HostContext(answer_tx), |id| {
                    EngineEvent::HostContextRequest { id, call }
                });
        Box::pin(async move {
            let _lease = lease;
            answer_rx
                .await
                .unwrap_or_else(|_| Err("Host context resolution cancelled".into()))
        })
    }
}

impl HostServices for PrompterAdapter {
    fn load_skill(&self, name: String) -> runtime::PromptReply<Result<String, String>> {
        self.host_call(engine_events::HostCall::Skill(name))
    }
    fn approve_vault(&self, challenge: String) -> runtime::PromptReply<Result<String, String>> {
        self.host_call(engine_events::HostCall::VaultApproval(challenge))
    }
}

impl PermissionPrompter for PrompterAdapter {
    fn submit_permission(
        &mut self,
        source: &str,
        request: &PermissionRequest,
        origin: runtime::session_interactions::InteractionOrigin,
    ) -> Result<Option<runtime::session_interactions::Interaction>, String> {
        self.tx.interactions.submit_from(
            source,
            engine_events::InteractionRequest::Permission(request.clone()),
            origin,
            &self.tx,
        )
    }

    fn check_session_gate(&self, tool_name: &str, required: PermissionMode) -> Result<(), String> {
        self.tx.interactions.check_plan_gate(tool_name, required)
    }
    fn delegation_sink(&self) -> Option<runtime::PermissionPromptSink> {
        let bridge = self.clone();
        let attention = self.tx.clone();
        let changed = self.clone();
        let legacy = runtime::PermissionPromptSink::new(
            move |request, agent| bridge.permission(request, agent),
            move || attention.attention(),
            move || changed.table.refresh(&changed.tx),
        );
        match self
            .tx
            .interactions
            .worker_sink(self.tx.clone(), legacy.clone())
        {
            Ok(Some(sink)) => return Some(sink),
            Ok(None) => {}
            Err(reason) => {
                let attention = self.tx.clone();
                let changed = self.clone();
                return Some(runtime::PermissionPromptSink::new(
                    move |_, _| {
                        Box::pin(std::future::ready(PermissionPromptDecision::Deny {
                            reason: reason.clone(),
                        }))
                    },
                    move || attention.attention(),
                    move || changed.table.refresh(&changed.tx),
                ));
            }
        }
        Some(legacy)
    }

    fn decide(&mut self, request: &PermissionRequest) -> PermissionPromptDecision {
        let reply = self.begin_decision(request);
        tokio::task::block_in_place(|| futures::executor::block_on(reply))
    }

    fn begin_decision(
        &mut self,
        request: &PermissionRequest,
    ) -> runtime::PromptReply<PermissionPromptDecision> {
        self.permission(request.clone(), None)
    }
}

impl PrompterAdapter {
    fn permission(
        &self,
        request: PermissionRequest,
        agent: Option<runtime::PermissionPromptOrigin>,
    ) -> runtime::PromptReply<PermissionPromptDecision> {
        let (answer_tx, answer_rx) = oneshot::channel();
        self.table.enqueue(
            &self.tx,
            PendingAnswer::Permission(answer_tx),
            agent,
            |id| EngineEvent::PermissionRequest { id, request },
            async move {
                answer_rx
                    .await
                    .unwrap_or_else(|_| PermissionPromptDecision::Deny {
                        reason: "engine session closed before the permission prompt was answered"
                            .into(),
                    })
            },
        )
    }
}

/// Questions and permissions share one interaction queue. Waiting for a reply
/// yields to other tools; only ownership of the input surface is exclusive.
struct QuestionAdapter {
    tx: EventSink,
    table: RequestTable,
}

impl QuestionPrompter for QuestionAdapter {
    fn submit_question(
        &mut self,
        source: &str,
        request: &QuestionPromptRequest,
    ) -> Result<Option<runtime::session_interactions::Interaction>, String> {
        self.tx
            .interactions
            .submit_question(source, request, &self.tx)
    }

    fn ask(
        &mut self,
        request: &QuestionPromptRequest,
    ) -> Result<Vec<QuestionPromptAnswer>, String> {
        let reply = self.begin_question(request);
        tokio::task::block_in_place(|| futures::executor::block_on(reply))
    }

    fn begin_question(
        &mut self,
        request: &QuestionPromptRequest,
    ) -> runtime::PromptReply<Result<Vec<QuestionPromptAnswer>, String>> {
        let request = request.clone();
        let (answer_tx, answer_rx) = oneshot::channel();
        self.table.enqueue(
            &self.tx,
            PendingAnswer::Question(answer_tx),
            None,
            |id| EngineEvent::QuestionRequest { id, request },
            async move {
                answer_rx.await.unwrap_or_else(|_| {
                    Err("engine session closed before the question was answered".to_string())
                })
            },
        )
    }
}

/// One bounded discovery at a time, never on the command pump or render thread.
fn refresh_agents(delegate: &Arc<dyn EngineDelegate>, sink: &EventSink) {
    if sink.directory_inflight.swap(true, Ordering::AcqRel) {
        return;
    }
    let delegate = delegate.clone();
    let sink = sink.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || delegate.agent_directory())
            .await
            .unwrap_or_else(|error| Err(format!("Agent directory failed: {error}")));
        sink.directory_inflight.store(false, Ordering::Release);
        let _ = sink.send(EngineEvent::AgentDirectory(result));
    });
}
