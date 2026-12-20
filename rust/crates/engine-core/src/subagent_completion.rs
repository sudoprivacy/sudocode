//! The engine event adapter for the shared completion qualification reducer.
use crate::EngineEvent;
use engine_events::{SubagentLifecycle, SubagentUpdate};

#[derive(Default)]
struct Completions(runtime::subagent_completion::Completions);

impl Completions {
    fn observe(&mut self, event: &EngineEvent) -> Vec<SubagentLifecycle> {
        match event {
            EngineEvent::TurnStarted { .. } => self.0.begin(),
            EngineEvent::TurnComplete(_) | EngineEvent::TurnFailed { .. } => self.0.close(),
            EngineEvent::Subagent(event) if event.stream.is_none() => {
                if let SubagentUpdate::Lifecycle(lifecycle) = &event.update {
                    self.0.lifecycle(lifecycle);
                }
            }
            EngineEvent::ToolResult {
                assistant_message_id,
                id,
                name,
                output,
                ..
            } => self
                .0
                .tool_result(assistant_message_id.as_deref(), id, name, output),
            _ => return Vec::new(),
        }
        self.0.drain()
    }
}

mod control;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use engine_events::PromptContext;
use runtime::subagent_completion::CompletionJournal;

/// Session-owned completion state. Transports exchange frozen payloads and raw
/// receipts; qualification, admission and receipt validation live in the engine.
#[derive(Default)]
pub struct CompletionState {
    journal: Mutex<Option<Arc<CompletionJournal>>>,
    binding: Option<control::StorageBinding>,
    live: std::sync::atomic::AtomicBool,
    wake: Arc<tokio::sync::Notify>,
    delivery: Mutex<control::DeliveryState>,
    inner: Mutex<CompletionTurn>,
    // Cancellation checks only the local ownership projection. Never make it
    // wait for the completion mutex while another worker persists an event.
    agents: Mutex<HashSet<String>>,
    // Error-only state must not reserve the reporter's map/strings in every
    // healthy session. Keep allocation lazy as well as initialization.
    persistence_diagnostics: std::sync::OnceLock<Box<telemetry::RetryDiagnostics>>,
    // Fields drop in declaration order. Keep this last so retirement follows
    // the journal/storage fields, including a worker's final state owner.
    pub(crate) lifetime: crate::attachment::CompletionLifetime,
}

#[derive(Default)]
struct CompletionTurn {
    volatile: Completions,
    trace: Option<String>,
    failure: Option<String>,
    terminal_retries: BTreeMap<String, SubagentLifecycle>,
}

impl CompletionState {
    pub(crate) fn journal(&self) -> Option<Arc<CompletionJournal>> {
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn begin(&self, context: Option<&PromptContext>) -> Result<(), String> {
        let mut turn = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(journal) = self.journal() {
            let context = context.ok_or("completion prompt requires traceId")?;
            journal.begin(&context.trace_id, context.expected_context.as_ref())?;
            turn.trace = Some(context.trace_id.clone());
        }
        turn.failure = None;
        Ok(())
    }

    pub(crate) fn cancel_subagent(&self, agent_id: &str) -> Result<serde_json::Value, String> {
        if !self
            .agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(agent_id)
        {
            return Err(format!("agent {agent_id} was not spawned in this session"));
        }
        Ok(serde_json::Value::Bool(tools::abort_registered_agent(
            agent_id,
        )))
    }

    fn commit_locked(
        &self,
        turn: &mut CompletionTurn,
        trace: &str,
    ) -> Result<engine_events::ContextRef, String> {
        self.retry_locked(turn)?;
        if let Some(error) = turn.failure.take() {
            return Err(error);
        }
        self.journal()
            .as_ref()
            .ok_or("session has no durable completion journal")?
            .commit(trace)
    }

    /// Retry durable terminal observations without changing the turn boundary.
    pub(crate) fn retry_terminals(&self) -> Result<(), String> {
        let mut turn = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.retry_locked(&mut turn)
    }

    fn retry_locked(&self, turn: &mut CompletionTurn) -> Result<(), String> {
        if let Some(journal) = self.journal() {
            while let Some((id, event)) = turn.terminal_retries.first_key_value() {
                if let Err(error) = journal.lifecycle(event) {
                    self.persistence_diagnostics().failed(id, &error);
                    return Err(error);
                }
                self.persistence_diagnostics().succeeded(id);
                let id = id.clone();
                turn.terminal_retries.remove(&id);
            }
        }
        Ok(())
    }

    pub(crate) fn observe(&self, mut event: EngineEvent) -> Vec<EngineEvent> {
        if let EngineEvent::Subagent(event) = &event {
            if let SubagentUpdate::Lifecycle(lifecycle) = &event.update {
                if lifecycle.phase == engine_events::SubagentPhase::Started {
                    self.agents
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(lifecycle.agent.agent_id.clone());
                }
            }
        }
        let mut turn = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut output = Vec::new();
        if let Some(journal) = self.journal() {
            let observed = match &event {
                EngineEvent::Subagent(event) if event.stream.is_none() => {
                    if let SubagentUpdate::Lifecycle(lifecycle) = &event.update {
                        if let Err(error) = journal.lifecycle(lifecycle) {
                            let mut terminal = lifecycle.as_ref().clone();
                            terminal.raw_output = None;
                            let source = lifecycle.source_key();
                            turn.terminal_retries.insert(source.clone(), terminal);
                            self.persistence_diagnostics().failed(&source, &error);
                        }
                    }
                    Ok(())
                }
                EngineEvent::ToolResult {
                    assistant_message_id,
                    id,
                    name,
                    output,
                    ..
                } => journal.tool_result(assistant_message_id.as_deref(), id, name, output),
                _ => Ok(()),
            };
            if let Err(error) = observed {
                turn.failure = Some(error);
            }
            if matches!(
                event,
                EngineEvent::TurnComplete(_) | EngineEvent::TurnFailed { .. }
            ) {
                let trace = turn.trace.take().unwrap_or_default();
                if matches!(event, EngineEvent::TurnComplete(_)) {
                    let committed = self.commit_locked(&mut turn, &trace);
                    match committed {
                        Ok(context) => output.push(EngineEvent::ContextCommitted(context)),
                        Err(error) => {
                            let failure = journal.fail_turn(&trace).err();
                            event = EngineEvent::TurnFailed {
                                message: failure.map_or(error.clone(), |failure| {
                                    format!("{error}; completion rollback failed: {failure}")
                                }),
                                context_window: false,
                            };
                        }
                    }
                } else if let Err(error) = journal.fail_turn(&trace) {
                    event = EngineEvent::TurnFailed {
                        message: error,
                        context_window: false,
                    };
                }
            }
        } else {
            for completion in turn.volatile.observe(&event) {
                output.push(EngineEvent::SubagentCompletionReady(Box::new(completion)));
            }
        }
        // A terminal event is the barrier after every state observation and
        // context commit. Frontends can respond as soon as they receive it.
        if matches!(
            event,
            EngineEvent::TurnComplete(_) | EngineEvent::TurnFailed { .. }
        ) {
            output.push(event);
        } else {
            output.insert(0, event);
        }
        drop(turn);
        self.notify_delivery();
        output
    }
}

/// Serializes completion-affecting events before crossing the renderer seam.
/// Streaming deltas retain the direct channel path and take no state lock.
/// The pump owns the route; retained host callbacks cannot keep it alive.
#[derive(Clone)]
pub(crate) struct EventSink {
    pub(crate) directory_inflight: Arc<std::sync::atomic::AtomicBool>,
    tx: Weak<std::sync::mpsc::Sender<EngineEvent>>,
    order: Arc<Mutex<()>>,
    state: Arc<Mutex<engine_events::EngineState>>,
    attention: Arc<Mutex<Arc<engine_events::AttentionState>>>,
    pub(crate) completions: Arc<CompletionState>,
    pub(crate) inputs: Arc<crate::session_inputs::SessionInputs>,
    control: Arc<crate::control_observer::ControlObserver>,
    pub(crate) interactions: Arc<crate::interactions::SessionInteractions>,
}

fn snapshot_runtime_status(
    state: &Mutex<engine_events::EngineState>,
    background: runtime::runtime_status::BackgroundTaskSummary,
) -> engine_events::RuntimeStatus {
    let foreground = *state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    engine_events::RuntimeStatus {
        foreground,
        background,
    }
}

impl EventSink {
    pub(crate) fn replay_interaction(&self, event: EngineEvent) {
        if !self.control.replay(&event) {
            if let Ok(route) = self.route() {
                let _ = route.send(event);
            }
        }
    }
    pub(crate) fn new(
        tx: &Arc<std::sync::mpsc::Sender<EngineEvent>>,
        completions: Arc<CompletionState>,
        control: Arc<crate::control_observer::ControlObserver>,
    ) -> Self {
        Self {
            directory_inflight: Arc::default(),
            tx: Arc::downgrade(tx),
            completions,
            order: Arc::default(),
            state: Arc::new(Mutex::new(engine_events::EngineState::Idle)),
            attention: Arc::default(),
            inputs: Arc::default(),
            control,
            interactions: Arc::default(),
        }
    }

    pub(crate) fn attention(&self) -> Arc<engine_events::AttentionState> {
        self.attention
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn publish_attention(&self, requests: Vec<engine_events::AttentionRequest>) {
        let mut current = self
            .attention
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current.requests == requests {
            return;
        }
        *current = Arc::new(engine_events::AttentionState {
            revision: current.revision + 1,
            requests,
        });
        let _ = self.send(EngineEvent::Attention(current.clone()));
    }

    pub(crate) fn reject_prompt(
        &self,
        message: String,
        inputs: Vec<u64>,
    ) -> Result<(), std::sync::mpsc::SendError<()>> {
        self.send(EngineEvent::PromptRejected { message, inputs })?;
        self.send(EngineEvent::State(engine_events::EngineState::Idle))
    }

    pub(crate) fn runtime_status(
        &self,
        tasks: &runtime::background_tasks::BackgroundTasks,
    ) -> engine_events::RuntimeStatus {
        snapshot_runtime_status(&self.state, tasks.summary())
    }

    pub(crate) fn runtime_status_reader(
        &self,
        delegate: Weak<dyn crate::EngineDelegate>,
    ) -> runtime::runtime_status::RuntimeStatusReader {
        let state = Arc::downgrade(&self.state);
        Arc::new(move || {
            let background = delegate.upgrade()?.runtime_status_background()?;
            let state = state.upgrade()?;
            Some(snapshot_runtime_status(&state, background))
        })
    }

    pub(crate) fn send(&self, event: EngineEvent) -> Result<(), std::sync::mpsc::SendError<()>> {
        let tx = self.route()?;
        if let EngineEvent::State(state) = event {
            // Keep query observations in the same order as lifecycle events.
            // Provider output and elapsed time never mutate this projection.
            let mut current = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *current = state;
            self.control.send(&EngineEvent::State(state));
            return tx
                .send(EngineEvent::State(state))
                .map_err(|_| std::sync::mpsc::SendError(()));
        }
        if matches!(
            event,
            EngineEvent::TurnStarted { .. }
                | EngineEvent::TurnComplete(_)
                | EngineEvent::TurnFailed { .. }
                | EngineEvent::PromptRejected { .. }
                | EngineEvent::InputCommitted(_)
                | EngineEvent::InputDeferred(_)
                | EngineEvent::InteractionDeliveryReturned(_)
                | EngineEvent::BackgroundTask(_)
                | EngineEvent::ToolResult { .. }
        ) || matches!(&event, EngineEvent::Subagent(event) if matches!(event.update, SubagentUpdate::Lifecycle(_)))
        {
            let _order = self
                .order
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let events = if matches!(event, EngineEvent::BackgroundTask(_)) {
                vec![event]
            } else {
                self.completions.observe(event)
            };
            for event in events {
                if let EngineEvent::InputCommitted(input) = &event {
                    self.commit_interaction(input.source)?;
                }
                if let EngineEvent::InteractionDeliveryReturned(receipt) = &event {
                    self.interactions.return_delivery(*receipt);
                }
                let input_state = if matches!(event, EngineEvent::BackgroundTask(_))
                    && self.completions.journal().is_some()
                {
                    None
                } else {
                    self.inputs.observe(&event)
                };
                self.control.send(&event);
                tx.send(event).map_err(|_| std::sync::mpsc::SendError(()))?;
                if let Some(state) = input_state {
                    let event = EngineEvent::InputState(state);
                    self.control.send(&event);
                    tx.send(event).map_err(|_| std::sync::mpsc::SendError(()))?;
                }
            }
            Ok(())
        } else {
            self.control.send(&event);
            tx.send(event).map_err(|_| std::sync::mpsc::SendError(()))
        }
    }

    pub(crate) fn commit_interaction(
        &self,
        source: engine_events::InputSource,
    ) -> Result<(), std::sync::mpsc::SendError<()>> {
        match self.interactions.committed(source) {
            Ok(Some(snapshot)) => self.send(EngineEvent::Interactions(snapshot)),
            Ok(None) => Ok(()),
            Err(message) => self.send(EngineEvent::InteractionError { message }),
        }
    }

    fn route(
        &self,
    ) -> Result<Arc<std::sync::mpsc::Sender<EngineEvent>>, std::sync::mpsc::SendError<()>> {
        self.tx.upgrade().ok_or(std::sync::mpsc::SendError(()))
    }
}
