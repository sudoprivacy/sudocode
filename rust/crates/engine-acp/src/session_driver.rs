//! ACP wire adaptation over one persistent engine command/event handle.
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use agent_client_protocol::role::acp::Client;
use agent_client_protocol::ConnectionTo;
use agent_client_protocol_schema::{AgentNotification, ClientRequest, ExtRequest};
use engine_core::engine_events::{CompletionAction, CompletionReceipt, InputAction};
use engine_core::{
    EngineAttachment, EngineCommand, EngineDelegate, EngineEvent, EngineHandle, EngineSession,
};
use engine_host::SessionEngine;
use serde_json::Value;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::acp_sdk_server::SessionSubagents;
use crate::session_ops;

pub(crate) type LifecycleObserver = Arc<dyn Fn(&EngineEvent) + Send + Sync>;

/// The terminal already receives every delta directly. Publishing each delta
/// separately can wake an authenticated ACP read for every update.
/// Bound both latency and work, even if the receiver never runs out of input.
fn bridge_events(
    events: std::sync::mpsc::Receiver<EngineEvent>,
    native: bool,
) -> impl Iterator<Item = EngineEvent> {
    const WINDOW: Duration = Duration::from_millis(110);
    const MAX_BYTES: usize = 4096;
    const MAX_DELTAS: usize = 4;
    let mut queued = None;
    let mut last_sent: Option<Instant> = None;
    std::iter::from_fn(move || {
        let mut event = queued.take().or_else(|| events.recv().ok())?;
        if !native {
            return Some(event);
        }
        let EngineEvent::TextDelta { text, origin: None } = &mut event else {
            last_sent = None;
            return Some(event);
        };
        let now = Instant::now();
        // Deliver the first fragment of each burst immediately. A subsequent
        // batch has one fixed deadline, never extended by later fragments.
        if last_sent.is_some_and(|last| now.duration_since(last) < WINDOW) {
            let deadline = now + WINDOW;
            for _ in 1..MAX_DELTAS {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if text.len() >= MAX_BYTES || remaining.is_zero() {
                    break;
                }
                match events.recv_timeout(remaining) {
                    Ok(EngineEvent::TextDelta {
                        text: more,
                        origin: None,
                    }) if text.len() + more.len() <= MAX_BYTES => text.push_str(&more),
                    Ok(next) => {
                        // Flush before any control, tool or attributed content.
                        queued = Some(next);
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
        last_sent = Some(Instant::now());
        Some(event)
    })
}

#[derive(Default)]
struct ConnectionState {
    connection: Option<ConnectionTo<Client>>,
    transport: Option<tokio::task::JoinHandle<()>>,
    keepalive: Option<Arc<SessionDriver>>,
    pending_configuration: Option<u64>,
    tasks: bool,
    input_updates: bool,
}

impl ConnectionState {
    fn abort_transport(&mut self) {
        if let Some(task) = self.transport.take() {
            task.abort();
        }
    }

    fn disconnect(&mut self) {
        self.abort_transport();
        self.connection = None;
        self.keepalive = None;
        self.pending_configuration = None;
        self.input_updates = false;
    }
}

struct InteractionTask {
    task: tokio::task::JoinHandle<()>,
    is_attention: bool,
}

struct PromptRoute {
    events: UnboundedSender<EngineEvent>,
    // Only the client that admitted this turn can review its signed preview.
    vault_reviewer: Option<ConnectionTo<Client>>,
}

pub(crate) struct SessionDriver {
    commands: std::sync::mpsc::Sender<EngineCommand>,
    handle: Mutex<Option<EngineHandle>>,
    /// ACP owns completion attachment only when it also owns the engine input.
    /// A native terminal observer must retain the direct CLI's storage policy.
    attachment: Option<EngineAttachment>,
    listener: Mutex<Option<PromptRoute>>,
    connection: Mutex<ConnectionState>,
    subagents: Mutex<Option<Weak<SessionSubagents>>>,
    requests: engine_core::CommandRequests,
    bridge_stopped: Mutex<std::sync::mpsc::Receiver<()>>,
    abort: Mutex<runtime::HookAbortSignal>,
    interactive: Mutex<HashMap<engine_core::RequestId, InteractionTask>>,
    native_input: AtomicBool,
    input_state: tokio::sync::watch::Sender<Option<engine_core::engine_events::InputState>>,
    lifecycle_observer: Mutex<Option<LifecycleObserver>>,
    durable_session_id: Mutex<String>,
    interaction_replay: Mutex<()>,
    replaying_interactions: AtomicBool,
    history_reads: Mutex<()>,
}

impl SessionDriver {
    pub(crate) fn durable_session_id(&self) -> String {
        self.durable_session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn completion_retirement(&self) -> Option<engine_core::CompletionRetirement> {
        self.attachment
            .as_ref()
            .map(EngineAttachment::completion_retirement)
    }

    fn new(source: (EngineHandle, EngineAttachment), session_id: String) -> Arc<Self> {
        Self::with_attachment(source.0, Some(source.1), session_id)
    }

    fn with_attachment(
        mut handle: EngineHandle,
        attachment: Option<EngineAttachment>,
        session_id: String,
    ) -> Arc<Self> {
        let (_, unused) = std::sync::mpsc::channel();
        let events = std::mem::replace(&mut handle.events, unused);
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let driver = Arc::new(Self {
            commands: handle.commands.clone(),
            requests: handle.command_requests(),
            handle: Mutex::new(Some(handle)),
            attachment,
            listener: Mutex::new(None),
            connection: Mutex::new(ConnectionState::default()),
            subagents: Mutex::new(None),
            bridge_stopped: Mutex::new(stopped_rx),
            abort: Mutex::new(runtime::HookAbortSignal::default()),
            interactive: Mutex::new(HashMap::new()),
            native_input: AtomicBool::new(false),
            input_state: tokio::sync::watch::channel(None).0,
            lifecycle_observer: Mutex::new(None),
            durable_session_id: Mutex::new(session_id.clone()),
            interaction_replay: Mutex::new(()),
            replaying_interactions: AtomicBool::new(false),
            history_reads: Mutex::new(()),
        });
        let runtime = tokio::runtime::Handle::current();
        let native = driver.has_native_renderer();
        let weak = Arc::downgrade(&driver);
        std::thread::Builder::new()
            .name("acp-engine-events".into())
            .spawn(move || {
                // Engine events arrive on a blocking receiver. Dispatch in order
                // here and let asynchronous replies use this session's runtime.
                let _entered = runtime.enter();
                for event in bridge_events(events, native) {
                    let Some(driver) = weak.upgrade() else {
                        break;
                    };
                    driver.on_event(&session_id, event);
                }
                // No reply can follow: wake every request still waiting for one.
                if let Some(driver) = weak.upgrade() {
                    driver.input_state.send_replace(None);
                    driver.requests.close();
                }
                let _ = stopped_tx.send(());
            })
            .expect("spawn ACP engine event bridge");
        driver
    }

    fn retain_interactions(&self, keep: impl Fn(engine_core::RequestId, &InteractionTask) -> bool) {
        self.interactive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|id, pending| {
                let retained = !pending.task.is_finished() && keep(*id, pending);
                if !retained {
                    pending.task.abort();
                }
                retained
            });
    }

    fn notify_client(&self, notification: AgentNotification) {
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection
            .clone();
        if let Some(connection) = connection {
            let _ = connection.send_notification(notification);
        }
    }

    fn on_event(self: &Arc<Self>, session_id: &str, event: EngineEvent) {
        if let EngineEvent::Attention(state) = &event {
            // Request removal, including cancellation, owns reply teardown.
            // A parent turn ending does not cancel detached-child questions.
            self.retain_interactions(|id, pending| {
                !pending.is_attention || state.requests.iter().any(|request| request.id == id)
            });
            self.notify_client(crate::attention_control::notification(session_id, state));
            return;
        }
        if let EngineEvent::SessionChanged { session_id } = &event {
            self.durable_session_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone_from(session_id);
        }
        if matches!(
            &event,
            EngineEvent::State(_) | EngineEvent::SessionChanged { .. }
        ) {
            if let Some(observer) = self
                .lifecycle_observer
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
            {
                observer(&event);
            }
        }
        if let EngineEvent::InteractionResolved { id } = &event {
            if let Some(task) = self
                .interactive
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(id)
            {
                task.task.abort();
            }
        }
        if self.answer_interaction(session_id, &event) {
            return;
        }
        if matches!(
            &event,
            EngineEvent::TurnComplete(_)
                | EngineEvent::TurnFailed { .. }
                | EngineEvent::PromptRejected { .. }
        ) {
            self.retain_interactions(|_, pending| pending.is_attention);
        }
        self.publish_input_update(session_id, &event);
        match event {
            EngineEvent::Interactions(snapshot) => {
                self.notify_client(crate::interaction_control::notification(
                    session_id, &snapshot,
                ));
                return;
            }
            EngineEvent::InteractionError { message } => {
                self.notify_client(crate::interaction_control::error_notification(
                    session_id, &message,
                ));
                return;
            }
            EngineEvent::CommandResult { id, result } => {
                self.finish_control_request(id, result);
                return;
            }
            EngineEvent::CompletionRequest {
                attempt,
                tasks,
                payload,
            } => {
                self.deliver(attempt, tasks, payload);
                return;
            }
            EngineEvent::CompletionIdle => {
                let mut state = self
                    .connection
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Previous connection/protocol events precede the configure
                // command's result. They cannot retire the current binding.
                if state.pending_configuration.is_none() {
                    state.abort_transport();
                    state.keepalive = None;
                }
                return;
            }
            _ => {}
        }
        self.route_event(session_id, event);
    }

    fn finish_control_request(&self, id: u64, result: Result<Value, String>) {
        {
            let mut state = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.pending_configuration == Some(id) {
                state.pending_configuration = None;
                if result.is_err() {
                    state.disconnect();
                }
            }
        }
        let _ = self.requests.resolve(id, result);
    }

    fn host_connection(
        &self,
        call: &engine_core::engine_events::HostCall,
    ) -> Option<ConnectionTo<Client>> {
        if matches!(call, engine_core::engine_events::HostCall::VaultApproval(_)) {
            self.listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(|route| route.vault_reviewer.clone())
        } else {
            self.connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .connection
                .clone()
        }
    }

    fn answer_interaction(self: &Arc<Self>, session_id: &str, event: &EngineEvent) -> bool {
        if let EngineEvent::HostContextRequest { id, call } = event {
            let call = call.clone();
            let id = *id;
            let connection = self.host_connection(&call);
            let driver = Arc::clone(self);
            let session_id = session_id.to_owned();
            let task = tokio::spawn(async move {
                let context = match connection {
                    Some(connection) => {
                        crate::acp_sdk_server::resolve_host_call(&session_id, call, connection)
                            .await
                    }
                    None => Err("No connected client can resolve session context".into()),
                };
                let _ = driver.send(EngineCommand::HostContextAnswer { id, context });
            });
            let mut interactive = self
                .interactive
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            interactive.retain(|_, pending| !pending.task.is_finished());
            interactive.insert(
                id,
                InteractionTask {
                    task,
                    is_attention: false,
                },
            );
            return true;
        }
        // Requests belong to the session, including automatically resumed queued turns.
        // A request/response listener must never own permission delivery.
        if matches!(
            &event,
            EngineEvent::PermissionRequest { .. } | EngineEvent::QuestionRequest { .. }
        ) {
            let connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .connection
                .clone();
            if let Some(connection) = connection {
                let answer = match &event {
                    EngineEvent::PermissionRequest { id, request } => {
                        crate::acp_sdk_server::answer_permission(
                            session_id, *id, request, self, connection,
                        )
                    }
                    EngineEvent::QuestionRequest { id, request } => {
                        crate::acp_sdk_server::answer_question(
                            session_id, *id, request, self, connection,
                        )
                    }
                    _ => unreachable!(),
                };
                let id = match event {
                    EngineEvent::PermissionRequest { id, .. }
                    | EngineEvent::QuestionRequest { id, .. } => *id,
                    _ => unreachable!(),
                };
                self.start_interaction(id, answer);
            } else if !self.has_native_renderer() {
                match event {
                    EngineEvent::PermissionRequest { id, .. } => {
                        let _ = self.send(EngineCommand::PermissionAnswer {
                            id: *id,
                            decision: runtime::PermissionPromptDecision::Deny {
                                reason: "No connected client can approve this request".into(),
                            },
                        });
                    }
                    EngineEvent::QuestionRequest { id, .. } => {
                        let _ = self.send(EngineCommand::QuestionAnswer {
                            id: *id,
                            answers: Err("No connected client can answer this request".into()),
                        });
                    }
                    _ => unreachable!(),
                }
            }
            return true;
        }
        false
    }

    /// Replace a client RPC only during explicit recovery of the same engine request.
    fn start_interaction(
        &self,
        id: engine_core::RequestId,
        answer: futures::future::BoxFuture<'static, ()>,
    ) {
        let mut interactive = self
            .interactive
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        interactive.retain(|_, pending| !pending.task.is_finished());
        if let Some(previous) = interactive.get(&id) {
            if !self.replaying_interactions.load(Ordering::Acquire) {
                return;
            }
            previous.task.abort();
        }
        interactive.insert(
            id,
            InteractionTask {
                task: tokio::spawn(answer),
                is_attention: true,
            },
        );
    }

    #[inline]
    fn publish_input_update(&self, session_id: &str, event: &EngineEvent) {
        // Internal prompt completion follows the engine projection even when
        // the client has never opted into the input-delivery wire extension.
        let projection_changed = if let EngineEvent::InputState(state) = event {
            if self
                .input_state
                .borrow()
                .as_ref()
                .is_some_and(|prev| prev.revision >= state.revision)
            {
                return;
            }
            let previous = self.input_state.send_replace(Some(state.clone()));
            // Internal phases still advance the watch and revision. The wire
            // sends a snapshot only when its projected contents change, using
            // that same watch rather than retaining another queue-state copy.
            previous.is_none_or(|mut previous| {
                previous.revision = state.revision;
                previous != *state
            })
        } else {
            true
        };
        let input_connection = (projection_changed
            && matches!(
                event,
                EngineEvent::InputState(_)
                    | EngineEvent::InputCommitted(_)
                    | EngineEvent::TurnComplete(_)
                    | EngineEvent::TurnFailed { .. }
                    | EngineEvent::PromptRejected { .. }
            ))
        .then(|| {
            let state = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .input_updates
                .then(|| state.connection.clone())
                .flatten()
        })
        .flatten();
        if let Some(connection) = input_connection {
            if let Some(update) = self.input_update(event) {
                let _ = connection
                    .send_notification(crate::input_control::notification(session_id, &update));
            }
        }
    }

    fn input_update(&self, event: &EngineEvent) -> Option<Value> {
        let active_turn = || {
            self.input_state
                .borrow()
                .as_ref()
                .and_then(|state| state.active_turn_id)
        };
        match event {
            EngineEvent::InputState(state) => {
                Some(serde_json::json!({"kind":"state", "state":state}))
            }
            EngineEvent::InputCommitted(input) => {
                let current = self.input_state.borrow();
                let pending = current.as_ref()?.pending.iter().find(|pending| {
                    pending.id == input.id
                        && pending.source == input.source
                        && pending.display == input.display
                })?;
                Some(serde_json::json!({
                    "kind": "committed", "clientId": pending.client_id,
                    "display": pending.display, "source": pending.source,
                }))
            }
            EngineEvent::TurnComplete(complete) => {
                let turn_id = active_turn()?;
                Some(serde_json::json!({
                    "kind":"turn_complete", "turnId":turn_id,
                    "stopReason": if complete.cancelled { "cancelled" } else { "end_turn" },
                    "usage":crate::input_control::usage(complete.turn_usage),
                    "cumulativeUsage":crate::input_control::usage(complete.session_usage),
                }))
            }
            EngineEvent::TurnFailed { message, .. }
            | EngineEvent::PromptRejected { message, .. }
                if active_turn().is_some() =>
            {
                Some(serde_json::json!({"kind":"error", "message":message}))
            }
            _ => None,
        }
    }

    fn route_event(&self, session_id: &str, event: EngineEvent) {
        let route = self
            .subagents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade);
        let listener = matches!(
            &event,
            EngineEvent::TextDelta { .. }
                | EngineEvent::TurnStarted { .. }
                | EngineEvent::SessionDisplay(_)
                | EngineEvent::InputState(_)
                | EngineEvent::InputCommitted(_)
                | EngineEvent::KnowledgeSegments(_)
                | EngineEvent::ManagedMcpRequest { .. }
                | EngineEvent::State(_)
                | EngineEvent::PermissionRequest { .. }
                | EngineEvent::QuestionRequest { .. }
                | EngineEvent::ContextCommitted(_)
                | EngineEvent::TurnComplete(_)
                | EngineEvent::TurnFailed { .. }
                | EngineEvent::PromptRejected { .. }
                | EngineEvent::Error { .. }
        )
        .then(|| {
            self.listener
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map(|route| route.events.clone())
        })
        .flatten();
        let turn_event = listener.map(|tx| (tx, event.clone()));
        if let Some(notification) =
            session_ops::engine_event_to_session_update(session_id, event, route.is_some())
        {
            let connection = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .connection
                .clone();
            if let Some(connection) = connection {
                let _ = connection.send_notification(notification);
            }
        }
        if let Some((listener, event)) = turn_event {
            let _ = listener.send(event);
        }
    }

    pub(crate) fn open(
        session: &runtime::Session,
        cwd: &Path,
        create: bool,
    ) -> Result<Arc<Self>, String> {
        Ok(Self::new(
            engine_host::session::completion_engine(session, cwd, create)?,
            session.session_id.clone(),
        ))
    }

    pub(crate) fn stored(session_id: &str, cwd: &Path) -> Result<Arc<Self>, String> {
        Ok(Self::new(
            engine_host::session::stored_completion_engine(session_id, cwd)?,
            session_id.into(),
        ))
    }

    pub(crate) fn start(
        engine: Arc<SessionEngine>,
        subagents: Option<&Arc<SessionSubagents>>,
        session_id: String,
        existing: Option<Arc<Self>>,
    ) -> Result<Arc<Self>, String> {
        let driver = subagents
            .and_then(|route| route.completion_delivery())
            .or(existing)
            .unwrap_or_else(|| Self::new(EngineSession::deferred(Arc::default()), session_id));
        driver.bind_engine(&engine);
        driver.owned_attachment()?.attach(engine)?;
        *driver
            .subagents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = subagents.map(Arc::downgrade);
        Ok(driver)
    }

    /// The native renderer already drives this engine. Attach only its filtered
    /// management handle; no second pump, turn listener or permission owner.
    pub(crate) fn native_control(
        handle: EngineHandle,
        engine: &SessionEngine,
        session_id: String,
        observer: LifecycleObserver,
    ) -> Arc<Self> {
        let driver = Self::with_attachment(handle, None, session_id);
        *driver
            .lifecycle_observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(observer);
        driver.bind_engine(engine);
        driver
    }

    /// Bind progress and cancellation before publishing either kind of ACP session.
    #[inline]
    fn bind_engine(&self, engine: &SessionEngine) {
        engine.bind_session_todos();
        *self
            .abort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = engine.abort_signal();
    }

    pub(crate) fn attach_session(
        &self,
        session: &runtime::Session,
        cwd: &Path,
    ) -> Result<(), String> {
        self.owned_attachment()?.attach_session(session, cwd)
    }

    fn owned_attachment(&self) -> Result<&EngineAttachment, String> {
        self.attachment
            .as_ref()
            .ok_or_else(|| "The native terminal owns this engine's attachment".into())
    }

    pub(crate) fn control(&self, action: CompletionAction) -> Result<Value, String> {
        self.request(|id| EngineCommand::Completion {
            id: Some(id),
            action,
        })
    }

    fn request(&self, command: impl FnOnce(u64) -> EngineCommand) -> Result<Value, String> {
        self.requests
            .begin(|id| self.send(command(id)))?
            .wait(Some(Duration::from_secs(30)))
    }

    pub(crate) async fn control_async(
        self: &Arc<Self>,
        action: CompletionAction,
    ) -> Result<Value, String> {
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || driver.control(action))
            .await
            .map_err(|e| e.to_string())?
    }

    pub(crate) fn bind_hosted_factory(
        &self,
        factory: Option<&Arc<dyn crate::acp_sdk_server::HostedSessionFactory>>,
    ) {
        *self
            .lifecycle_observer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = factory.map(|factory| {
            let factory = Arc::downgrade(factory);
            Arc::new(move |event: &EngineEvent| {
                if let EngineEvent::State(state) = event {
                    if let Some(factory) = factory.upgrade() {
                        factory.state_changed(*state);
                    }
                }
            }) as LifecycleObserver
        });
    }

    /// Wire opt-in belongs to the connection, not to the engine's input mode.
    /// Native terminal input and ordinary ACP prompts do not subscribe a client.
    pub(crate) fn subscribe_input_updates(&self) {
        self.connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .input_updates = true;
    }

    /// Atomically fence automatic input before host lifecycle operations.
    pub(crate) async fn lifecycle(
        self: &Arc<Self>,
        allow_inputs: bool,
    ) -> Result<engine_core::LifecycleGuard, String> {
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            driver.requests.lifecycle(&driver.commands, allow_inputs)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn input(
        self: &Arc<Self>,
        action: engine_core::engine_events::InputAction,
        connection: ConnectionTo<Client>,
    ) -> Result<Value, String> {
        {
            let mut state = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.connection = Some(connection);
            if !self.native_input.swap(true, Ordering::Relaxed) {
                // Native hosts consume completions through the same engine input queue.
                state.tasks = true;
                if !self.has_native_renderer() {
                    drop(self.configure_connection(&mut state));
                }
            }
        }
        self.request_input(action).await
    }

    async fn request_input(self: &Arc<Self>, action: InputAction) -> Result<Value, String> {
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            driver.request(|id| EngineCommand::Input { id, action })
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// A queue change only wakes the waiter. The same engine must positively
    /// confirm its durable callback for this source, client ID and admission.
    pub(crate) async fn submit_and_wait(
        self: &Arc<Self>,
        action: InputAction,
        connection: Option<ConnectionTo<Client>>,
    ) -> Result<(), String> {
        let InputAction::Submit {
            client_id, input, ..
        } = &action
        else {
            return Err("expected an input submission".into());
        };
        let source = input.source;
        let client_id = client_id.clone();
        let mut changes = self.input_state.subscribe();
        let receipt = match connection {
            Some(cx) => self.input(action, cx).await?,
            None => self.request_input(action).await?,
        };
        let admission =
            engine_core::engine_events::InputAdmission::from_receipt(&receipt, source, client_id)
                .ok_or("missing input receipt")?;
        loop {
            let check = {
                let current = changes.borrow_and_update();
                let state = current.as_ref().ok_or("input event stream closed")?;
                admission.released_by(state)
            };
            if check {
                break;
            }
            changes.changed().await.map_err(|error| error.to_string())?;
        }
        let confirmed = self.request_input(admission.confirmation()).await?;
        if confirmed != Value::Bool(true) {
            return Err("missing durable input confirmation".into());
        }
        Ok(())
    }

    pub(crate) async fn observation(
        self: &Arc<Self>,
        command: fn(u64) -> EngineCommand,
    ) -> Result<Value, String> {
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || driver.request(command))
            .await
            .map_err(|error| error.to_string())?
    }

    pub(crate) async fn replay_interactions(self: &Arc<Self>) -> Result<Value, String> {
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _replay = driver
                .interaction_replay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            driver.replaying_interactions.store(true, Ordering::Release);
            let result = driver.request(|id| EngineCommand::ReplayInteractions {
                request_id: Some(id),
            });
            driver
                .replaying_interactions
                .store(false, Ordering::Release);
            result
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn history_page(
        self: &Arc<Self>,
        session_id: String,
        offset: usize,
        revision: Option<String>,
    ) -> Result<Value, String> {
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _read = driver
                .history_reads
                .try_lock()
                .map_err(|_| "a history read is already in progress")?;
            driver.request(|request_id| EngineCommand::HistoryPage {
                request_id,
                session_id,
                offset,
                revision,
            })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn interactions(
        self: &Arc<Self>,
        action: engine_core::engine_events::InteractionAction,
        connection: ConnectionTo<Client>,
    ) -> Result<Value, String> {
        if matches!(
            action,
            engine_core::engine_events::InteractionAction::Configure {
                delivery: engine_core::engine_events::InteractionDeliveryOwner::Host,
                ..
            }
        ) {
            return Err("ACP sessions use the engine input coordinator".into());
        }
        self.connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection = Some(connection);
        let driver = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            driver.request(|id| EngineCommand::Interactions { id, action })
        })
        .await
        .map_err(|error| error.to_string())?
    }

    pub(crate) async fn cancel_subagent(
        self: &Arc<Self>,
        agent_id: String,
    ) -> Result<bool, String> {
        let driver = Arc::clone(self);
        let value = tokio::task::spawn_blocking(move || {
            driver.request(|request_id| EngineCommand::CancelSubagent {
                request_id,
                agent_id,
            })
        })
        .await
        .map_err(|e| e.to_string())??;
        serde_json::from_value(value).map_err(|e| e.to_string())
    }

    /// Run one tool for the client outside any turn and wait for its reply for
    /// as long as it takes. The call can wait on a permission prompt, so a
    /// fixed timeout would abandon a call that may still run. Only a command
    /// the engine never received is a refusal; once sent, a lost reply leaves
    /// the outcome unknown.
    pub(crate) async fn direct_tool(
        self: &Arc<Self>,
        name: &str,
        input: String,
    ) -> Result<Value, engine_core::DirectToolError> {
        let reply = self
            .requests
            .begin(|request_id| {
                self.send(EngineCommand::DirectTool {
                    request_id,
                    name: name.to_owned(),
                    input,
                })
            })
            .map_err(engine_core::DirectToolError::Refused)?;
        tokio::task::spawn_blocking(move || reply.wait(None))
            .await
            .map_err(|error| engine_core::DirectToolError::Unknown(error.to_string()))?
            .map_err(engine_core::DirectToolError::Unknown)
    }

    /// Publish connection/protocol state and its causal event barrier together.
    fn configure_connection(
        &self,
        state: &mut ConnectionState,
    ) -> Result<engine_core::CommandReply, String> {
        state.abort_transport();
        self.requests.begin(|id| {
            state.pending_configuration = Some(id);
            self.send(EngineCommand::Completion {
                id: Some(id),
                action: CompletionAction::Configure {
                    tasks: state.tasks,
                    connected: state.connection.is_some(),
                },
            })
            .inspect_err(|_| state.disconnect())
        })
    }

    pub(crate) fn set_task_protocol(&self, tasks: bool) {
        let mut state = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.tasks = tasks;
        if !self.has_native_renderer() {
            drop(self.configure_connection(&mut state));
        }
    }

    pub(crate) fn has_native_renderer(&self) -> bool {
        self.attachment.is_none()
    }

    pub(crate) fn bind_native(self: &Arc<Self>, connection: ConnectionTo<Client>) {
        debug_assert!(self.has_native_renderer());
        {
            let mut state = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.connection = Some(connection);
            state.keepalive = Some(Arc::clone(self));
        }
        if let Some(handle) = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            handle.observe_output(true);
        }
    }

    pub(crate) async fn bind(
        self: &Arc<Self>,
        connection: ConnectionTo<Client>,
    ) -> Result<(), String> {
        if self.has_native_renderer() {
            self.bind_native(connection);
            return Ok(());
        }
        let receiver = {
            let mut state = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.connection = Some(connection);
            state.keepalive = Some(Arc::clone(self));
            self.configure_connection(&mut state)?
        };
        // Setup is ordered with durable controls. Only this dependent host
        // operation waits; the engine pump keeps serving input/status/cancel.
        tokio::task::spawn_blocking(move || receiver.wait(Some(Duration::from_secs(30))))
            .await
            .map_err(|error| error.to_string())??;
        Ok(())
    }

    pub(crate) fn unbind(&self) {
        if self.has_native_renderer() {
            if let Some(handle) = self
                .handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                handle.observe_output(false);
            }
        }
        let mut state = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.disconnect();
        if !self.has_native_renderer() {
            drop(self.configure_connection(&mut state));
        }
    }

    fn deliver(
        self: &Arc<Self>,
        attempt: u64,
        tasks: bool,
        payload: engine_core::engine_events::TaskCompletion,
    ) {
        let mut state = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.pending_configuration.is_some() || state.connection.is_none() {
            return;
        }
        state.abort_transport();
        state.keepalive = Some(Arc::clone(self));
        let connection = state.connection.clone();
        let driver = Arc::clone(self);
        let is_native = self.native_input.load(Ordering::Relaxed);
        let task = tokio::spawn(async move {
            let receipt = if is_native {
                driver.admit_completion(payload).await
            } else {
                match (
                    connection,
                    payload.wire_value(tasks).and_then(|value| {
                        serde_json::value::to_raw_value(&value).map_err(|e| e.to_string())
                    }),
                ) {
                    (Some(connection), Ok(raw)) => {
                        let result = connection
                            .send_request(ClientRequest::ExtMethodRequest(ExtRequest::new(
                                if tasks {
                                    "_sudocode/task/completed"
                                } else {
                                    "_sudocode/subagent/completed"
                                },
                                Arc::from(raw),
                            )))
                            .block_task()
                            .await;
                        match result {
                            Ok(value) => CompletionReceipt::Ack {
                                completion_id: value
                                    .get("completionId")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                disposition: value
                                    .get("disposition")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                                reason: value
                                    .get("reason")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned),
                            },
                            Err(error) => match error.code {
                                agent_client_protocol_schema::ErrorCode::InvalidParams
                                | agent_client_protocol_schema::ErrorCode::InvalidRequest => {
                                    CompletionReceipt::ProtocolRejected
                                }
                                agent_client_protocol_schema::ErrorCode::MethodNotFound
                                | agent_client_protocol_schema::ErrorCode::AuthRequired => {
                                    CompletionReceipt::Unavailable
                                }
                                _ => CompletionReceipt::Retry,
                            },
                        }
                    }
                    _ => CompletionReceipt::Retry,
                }
            };
            let _ = driver.send(EngineCommand::Completion {
                id: None,
                action: CompletionAction::Receipt { attempt, receipt },
            });
        });
        state.transport = Some(task);
    }

    /// A completion is acknowledged only after its input enters durable history.
    async fn admit_completion(
        self: &Arc<Self>,
        payload: engine_core::engine_events::TaskCompletion,
    ) -> CompletionReceipt {
        use engine_core::engine_events::{InputDelivery, InputSource, TaskCompletion, TurnInput};
        let completion_id = payload.id().to_owned();
        let (source, text, display) = match payload {
            TaskCompletion::Subagent(value) => (
                InputSource::Subagent,
                value.message,
                format!("Sub-agent {}: {}", value.agent_id, value.status),
            ),
            TaskCompletion::Terminal(value) => (
                InputSource::Background,
                value.message,
                format!("Background task {}: {}", value.task_id, value.status),
            ),
        };
        let action = InputAction::Submit {
            ack: engine_core::engine_events::InputAck::Commit,
            client_id: format!("completion:{completion_id}"),
            draft: None,
            input: TurnInput {
                id: 0,
                text,
                display,
                source,
                peer_delivery: None,
                pasted: Vec::new(),
                attachments: Vec::new(),
            },
            delivery: InputDelivery::Queue,
            context: None,
        };
        if self.submit_and_wait(action, None).await.is_err() {
            return CompletionReceipt::Retry;
        }
        CompletionReceipt::Ack {
            completion_id: Some(completion_id),
            disposition: Some("stored".into()),
            reason: None,
        }
    }

    pub(crate) fn listen(
        self: &Arc<Self>,
        connection: ConnectionTo<Client>,
        vault_approval: bool,
    ) -> (TurnListener, UnboundedReceiver<EngineEvent>) {
        let vault_reviewer = vault_approval.then(|| connection.clone());
        // Ordinary turn traffic must not opt a client into durable delivery.
        self.connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection = Some(connection);
        let (tx, rx) = unbounded_channel();
        let mut listener = self
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(
            listener.is_none(),
            "session lane must serialize turn listeners"
        );
        *listener = Some(PromptRoute {
            events: tx,
            vault_reviewer,
        });
        (TurnListener(Arc::clone(self)), rx)
    }

    pub(crate) fn send(&self, command: EngineCommand) -> Result<(), String> {
        if self.attachment.is_none()
            && !matches!(
                command,
                EngineCommand::RuntimeStatus { .. }
                    | EngineCommand::Attention { .. }
                    | EngineCommand::HistoryPage { .. }
                    | EngineCommand::ReplayInteractions { .. }
                    | EngineCommand::Input { .. }
                    | EngineCommand::Cancel
                    | EngineCommand::Close
                    | EngineCommand::PermissionAnswer { .. }
                    | EngineCommand::QuestionAnswer { .. }
            )
        {
            return Err("Native sessions accept input through the shared engine queue".into());
        }
        self.commands
            .send(command)
            .map_err(|_| "engine session closed".into())
    }

    /// Release this host's owner and await the engine's final storage lifetime.
    /// Aborting a wire task schedules its drop; it does not release its owner yet.
    /// Every stage runs even after an earlier one failed, so a stalled engine
    /// cannot leave the completion retirement unawaited; the error names the
    /// first stage that did not finish.
    pub(crate) fn shutdown(self: Arc<Self>) -> Result<(), &'static str> {
        let retirement = self.completion_retirement();
        self.unbind();
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let reaped = handle.is_none_or(|handle| handle.shutdown(Duration::from_secs(30)));
        if let Some(attachment) = &self.attachment {
            attachment.release();
        }
        let stopped = self
            .bridge_stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .recv_timeout(Duration::from_secs(30))
            .is_ok();
        drop(self);
        let retired = retirement.is_none_or(|retirement| retirement.wait(Duration::from_secs(30)));
        if !reaped {
            Err("engine thread not reaped")
        } else if !stopped {
            Err("event bridge not stopped")
        } else if !retired {
            Err("completion retirement not finished")
        } else {
            Ok(())
        }
    }
}

impl Drop for SessionDriver {
    fn drop(&mut self) {
        self.connection
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abort_transport();
    }
}

pub(crate) struct TurnListener(Arc<SessionDriver>);
impl Drop for TurnListener {
    fn drop(&mut self) {
        self.0
            .listener
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}
