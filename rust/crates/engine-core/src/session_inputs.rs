//! Session-owned input delivery behind the existing command/event boundary.
use std::collections::HashMap;
use std::sync::Mutex;

use engine_events::{
    ContentBlock, EngineCommand, EngineEvent, InputAction, InputState, PendingInput, PromptContext,
    TurnInput,
};
use runtime::turn_input::TurnInputInbox;
use serde_json::{json, Value};

use crate::input_queue::{QueuedInput, TurnInputCoordinator};

#[derive(Debug, Clone)]
struct Receipt {
    client_id: String,
    draft: Option<Value>,
    context: Option<PromptContext>,
}

impl Receipt {
    fn can_steer(&self) -> bool {
        // A context precondition belongs to new-turn admission. Image
        // preparation already runs at the runtime's steering boundary.
        self.context
            .as_ref()
            .is_none_or(|context| context.expected_context.is_none())
    }
}

struct State {
    queue: TurnInputCoordinator<Receipt>,
    accepted: HashMap<String, u64>,
    prompt_history: Vec<String>,
    revision: u64,
    enabled: bool,
    inbox: Option<TurnInputInbox>,
    background_watched: bool,
    background: crate::background_completion::Completions,
    lifecycle_held: Option<(u64, bool)>,
    active_inputs: Vec<u64>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            queue: TurnInputCoordinator::new(),
            accepted: HashMap::new(),
            prompt_history: Vec::new(),
            revision: 0,
            enabled: false,
            inbox: None,
            background_watched: false,
            background: crate::background_completion::Completions::default(),
            lifecycle_held: None,
            active_inputs: Vec::new(),
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionInputs(Mutex<State>, tokio::sync::Notify);

pub(crate) struct InputActionResult {
    pub receipt: Value,
    pub state: Option<InputState>,
    pub cancel: bool,
    pub prompt: Option<String>,
    pub lifecycle_released: bool,
}

impl State {
    #[inline]
    fn admit_action(
        &mut self,
        action: &InputAction,
        inbox: Option<&TurnInputInbox>,
    ) -> Result<(), String> {
        if let Some(inbox) = inbox {
            self.inbox = Some(inbox.clone());
        }
        if self
            .lifecycle_held
            .is_some_and(|(_, allow_inputs)| !allow_inputs)
            && matches!(
                action,
                InputAction::Submit { .. }
                    | InputAction::QueueCommand { .. }
                    | InputAction::Flush
                    | InputAction::FlushOrCancel
            )
        {
            return Err("Session control is changing; input was not admitted".into());
        }
        if !matches!(
            action,
            InputAction::AcquireLifecycle { .. } | InputAction::ReleaseLifecycle { .. }
        ) {
            self.enabled = true;
        }
        Ok(())
    }

    fn queue_command(
        &mut self,
        client_id: String,
        command: engine_events::QueuedCommand,
    ) -> Result<u64, String> {
        if client_id.is_empty() || command.text.trim().is_empty() {
            return Err("command and clientId must not be empty".into());
        }
        if let Some(id) = self.accepted.get(&client_id) {
            return Ok(*id);
        }
        let mut item =
            QueuedInput::command(command.text, command.display).with_pasted(command.pasted);
        item.receipt = Some(Receipt {
            client_id: client_id.clone(),
            draft: None,
            context: None,
        });
        let id = self.queue.enqueue(item).id;
        self.accepted.insert(client_id, id);
        Ok(id)
    }

    fn take_command(&mut self, token: u64) -> Option<engine_events::QueuedCommand> {
        let ready =
            self.lifecycle_held.is_none()
                && self.queue.can_start()
                && self.queue.entries().next().is_some_and(|(item, _)| {
                    item.is_command && item.input.text.trim() != "/compact"
                });
        if !ready {
            return None;
        }
        let input = self.queue.take_command().expect("checked command").input;
        self.lifecycle_held = Some((token, true));
        Some(engine_events::QueuedCommand {
            text: input.text,
            display: input.display,
            pasted: input.pasted,
        })
    }

    fn snapshot(&self) -> InputState {
        let mut pending: Vec<_> = self
            .queue
            .entries()
            .filter_map(|(item, delivery)| {
                item.receipt.as_ref().map(|receipt| PendingInput {
                    active: self.active_inputs.contains(&item.input.id),
                    command: item.is_command,
                    id: item.input.id,
                    client_id: receipt.client_id.clone(),
                    display: item.input.display.clone(),
                    pasted: item.input.pasted.clone(),
                    source: item.input.source,
                    delivery,
                })
            })
            .collect();
        pending.sort_unstable_by_key(|item| item.id);
        InputState {
            revision: self.revision,
            active_turn_id: self.active_inputs.first().copied(),
            running: self.queue.is_running(),
            paused: self.queue.is_paused(),
            pending,
        }
    }

    fn submit(
        &mut self,
        client_id: String,
        draft: Option<Value>,
        mut input: TurnInput,
        delivery: engine_events::InputDelivery,
        context: Option<PromptContext>,
        inbox: Option<&TurnInputInbox>,
    ) -> Result<(u64, Option<String>), String> {
        if client_id.is_empty() {
            return Err("clientId must not be empty".into());
        }
        if input.text.trim().is_empty() && input.attachments.is_empty() {
            return Err("input must contain text or an attachment".into());
        }
        if let Some(id) = self.accepted.get(&client_id) {
            Ok((*id, None))
        } else {
            // Prompt recall history records accepted human text once, even if
            // it is later recalled or remains queued when the session closes.
            let prompt =
                (input.source == engine_events::InputSource::Human).then(|| input.text.clone());
            self.prompt_history.extend(prompt.iter().cloned());
            // Identity is allocated by the session, never trusted from the wire.
            input.id = 0;
            let item = QueuedInput {
                input,
                receipt: Some(Receipt {
                    client_id: client_id.clone(),
                    draft,
                    context,
                }),
                is_command: false,
            };
            if item.input.source == engine_events::InputSource::Human && delivery.is_steer() {
                self.queue.resume();
            }
            let id = if delivery.is_steer()
                && self.queue.can_deliver()
                && item.receipt.as_ref().is_none_or(Receipt::can_steer)
            {
                let input = self.queue.steer(item);
                let id = input.id;
                self.admit(vec![input], inbox);
                id
            } else {
                self.queue.enqueue(item).id
            };
            self.accepted.insert(client_id, id);
            Ok((id, prompt))
        }
    }

    fn recall(&mut self, text_only: bool) -> Value {
        let items = self.queue.recall_human(text_only);
        let mut recalled = Vec::with_capacity(items.len());
        for item in items {
            let meta = item.receipt.expect("session input receipt");
            self.accepted.remove(&meta.client_id);
            let mut content = vec![json!({"type":"text", "text": item.input.text})];
            content.extend(
                item.input
                    .attachments
                    .into_iter()
                    .filter_map(|block| match block {
                        ContentBlock::Image { data, mime_type } => {
                            Some(json!({"type":"image", "data": data, "mimeType": mime_type}))
                        }
                        _ => None,
                    }),
            );
            recalled
                .push(json!({"clientId":meta.client_id, "content":content, "draft":meta.draft}));
        }
        json!(recalled)
    }

    fn observe_notification(&mut self, event: &EngineEvent) -> bool {
        let notification = match event {
            EngineEvent::BackgroundTask(event) if self.enabled => {
                self.background.observe(event).map(|finished| {
                    (
                        format!("background:{}", finished.id),
                        finished.prompt,
                        finished.display,
                        engine_events::InputSource::Background,
                    )
                })
            }
            EngineEvent::SubagentCompletionReady(finished) if self.enabled => {
                finished.completion_notification.clone().map(|prompt| {
                    (
                        format!("subagent:{}", finished.source_key()),
                        prompt,
                        format!(
                            "Sub-agent {}: {}",
                            finished.agent.description,
                            finished.status.as_deref().unwrap_or("finished")
                        ),
                        engine_events::InputSource::Subagent,
                    )
                })
            }
            _ => None,
        };
        if let Some((client_id, text, display, source)) = notification {
            if self.accepted.contains_key(&client_id) {
                return false;
            }
            let inbox = self.inbox.clone();
            // Task completion is ordinary steering while a turn can receive
            // input, or a queued follow-up while idle/cancelling. Use exactly
            // the same admission/recovery path as human and peer submissions.
            self.submit(
                client_id,
                None,
                TurnInput {
                    id: 0,
                    text,
                    display,
                    source,
                    pasted: Vec::new(),
                    attachments: Vec::new(),
                },
                engine_events::InputDelivery::Steer,
                None,
                inbox.as_ref(),
            )
            .expect("non-empty engine task completion");
            return true;
        }
        false
    }

    fn admit(&mut self, inputs: Vec<TurnInput>, inbox: Option<&TurnInputInbox>) {
        let refused = match inbox {
            Some(inbox) => inbox.admit(inputs).err(),
            None => Some(inputs),
        };
        if let Some(inputs) = refused {
            for input in inputs {
                self.queue.defer(input.id);
            }
        }
    }
}

impl SessionInputs {
    pub(crate) fn enabled(&self) -> bool {
        self.lock().enabled
    }

    /// Called only outside an engine worker. An external lifecycle holder may
    /// still own execution, so defer storage until that holder releases it.
    pub(crate) fn take_prompt_history(&self) -> Vec<String> {
        let mut state = self.lock();
        if state.lifecycle_held.is_some() {
            return Vec::new();
        }
        std::mem::take(&mut state.prompt_history)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// An action returns a receipt and, only for an empty flush-or-cancel, cancellation.
    pub(crate) fn action(
        &self,
        action: InputAction,
        inbox: Option<&TurnInputInbox>,
    ) -> Result<InputActionResult, String> {
        let mut state = self.lock();
        state.admit_action(&action, inbox)?;
        let mut changed = true;
        let mut cancel = false;
        let mut prompt = None;
        let mut lifecycle_released = false;
        let mut receipt = json!({});
        match action {
            InputAction::QueueCommand { client_id, command } => {
                receipt["id"] = json!(state.queue_command(client_id, command)?);
            }
            InputAction::TakeCommand { token } => {
                let command = state.take_command(token);
                changed = command.is_some();
                if let Some(command) = command {
                    receipt["command"] = json!(command);
                }
            }
            InputAction::Submit {
                client_id,
                draft,
                input,
                delivery,
                context,
            } => {
                let (id, accepted) = state.submit(
                    client_id,
                    draft,
                    input,
                    delivery,
                    context.map(|context| *context),
                    inbox,
                )?;
                receipt["id"] = json!(id);
                prompt = accepted;
            }
            InputAction::Flush | InputAction::FlushOrCancel => {
                let pending = state
                    .queue
                    .entries()
                    .any(|(item, _)| !state.active_inputs.contains(&item.input.id));
                receipt["flushed"] = json!(pending);
                if pending {
                    state.queue.resume();
                    if state.queue.can_deliver() {
                        let inputs = state.queue.flush_selected(|item| {
                            !item.is_command && item.receipt.as_ref().is_none_or(Receipt::can_steer)
                        });
                        state.admit(inputs, inbox);
                    }
                } else if matches!(action, InputAction::FlushOrCancel) {
                    cancel = state.queue.is_running();
                    if cancel {
                        state.queue.cancel_turn();
                    }
                }
                receipt["cancelled"] = json!(cancel);
            }
            InputAction::Recall | InputAction::RecallText => {
                receipt["recalled"] = state.recall(matches!(action, InputAction::RecallText));
            }
            InputAction::Snapshot => {}
            InputAction::AcquireLifecycle {
                token,
                allow_inputs,
                after_turn,
            } => {
                if state.lifecycle_held.is_some() || (!after_turn && state.queue.is_running()) {
                    return Err(
                        "Session is busy; wait for the current turn or cancel it first".into(),
                    );
                }
                state.lifecycle_held = Some((token, allow_inputs));
            }
            InputAction::ReleaseLifecycle { token } => {
                if state.lifecycle_held.is_some_and(|(held, _)| held == token) {
                    state.lifecycle_held = None;
                    lifecycle_released = true;
                } else {
                    changed = false;
                }
            }
        }
        state.revision += u64::from(changed);
        let snapshot = state.snapshot();
        receipt["state"] = json!(snapshot);
        Ok(InputActionResult {
            receipt,
            state: (state.enabled && changed).then_some(snapshot),
            cancel,
            prompt,
            lifecycle_released,
        })
    }

    pub(crate) async fn changed(&self) {
        self.1.notified().await;
    }

    /// The session's turn inbox. A completion that arrives while a turn is
    /// running is steered into it.
    pub(crate) fn attach_inbox(&self, inbox: Option<TurnInputInbox>) {
        self.lock().inbox = inbox;
    }

    pub(crate) fn watch_background(&self) -> bool {
        let mut state = self.lock();
        if !state.enabled || state.background_watched {
            return false;
        }
        state.background_watched = true;
        true
    }

    pub(crate) fn cancel(&self) -> Option<InputState> {
        let mut state = self.lock();
        if state.queue.is_running() {
            state.queue.cancel_turn();
        } else if state.queue.has_pending_input() {
            // Cancel can arrive after admission but before the first worker starts.
            state.queue.cancel_turn();
            state.queue.finish_turn();
        }
        state.revision += 1;
        state.enabled.then(|| state.snapshot())
    }

    pub(crate) fn observe(&self, event: &EngineEvent) -> Option<InputState> {
        if !matches!(
            event,
            EngineEvent::TurnStarted { .. }
                | EngineEvent::TurnComplete(_)
                | EngineEvent::TurnFailed { .. }
                | EngineEvent::PromptRejected { .. }
                | EngineEvent::InputCommitted(_)
                | EngineEvent::InputDeferred(_)
                | EngineEvent::BackgroundTask(_)
                | EngineEvent::SubagentCompletionReady(_)
        ) {
            return None;
        }
        let mut state = self.lock();
        if matches!(
            event,
            EngineEvent::BackgroundTask(_) | EngineEvent::SubagentCompletionReady(_)
        ) {
            // Output chunks are not queue changes. Publish only a newly admitted completion.
            if !state.observe_notification(event) {
                return None;
            }
            self.1.notify_one();
        }
        match event {
            EngineEvent::BackgroundTask(_) | EngineEvent::SubagentCompletionReady(_) => {}
            EngineEvent::TurnStarted { inputs, .. } => {
                state.active_inputs.clone_from(inputs);
                if state.queue.can_start() {
                    state.queue.start_turn();
                }
                let _ = state.queue.turn_started();
            }
            EngineEvent::InputCommitted(input) => {
                state.queue.committed(input.id);
            }
            EngineEvent::InputDeferred(inputs) => {
                for input in inputs {
                    state.queue.defer(input.id);
                }
            }
            EngineEvent::TurnComplete(complete) => {
                state.active_inputs.clear();
                if complete.cancelled {
                    state.queue.finish_interrupted_turn();
                } else {
                    state.queue.finish_turn();
                }
            }
            EngineEvent::TurnFailed { .. } | EngineEvent::PromptRejected { .. } => {
                state.active_inputs.clear();
                state.queue.finish_interrupted_turn();
            }
            _ => unreachable!(),
        }
        state.revision += 1;
        state.enabled.then(|| state.snapshot())
    }

    /// Lease one FIFO batch; keep ownership until the runtime's durable callback.
    pub(crate) fn next_prompt(&self) -> Option<(EngineCommand, InputState)> {
        let mut state = self.lock();
        if state.lifecycle_held.is_some()
            || !state.queue.can_start()
            || !state.queue.has_idle_queue()
        {
            return None;
        }
        if state
            .queue
            .entries()
            .next()
            .is_some_and(|(item, _)| item.is_command)
        {
            if state
                .queue
                .entries()
                .next()
                .is_none_or(|(item, _)| item.input.text.trim() != "/compact")
            {
                return None;
            }
            let queued = state.queue.take_command().expect("checked command");
            let trace_id = queued.receipt.expect("command receipt").client_id;
            let input = queued.input;
            state.active_inputs = vec![input.id];
            state.queue.start_turn();
            state.revision += 1;
            return Some((
                EngineCommand::Management {
                    line: input.text.clone(),
                    context: Some(PromptContext {
                        trace_id,
                        inputs: vec![input],
                        ..PromptContext::default()
                    }),
                    build: engine_events::ManagementContext::default(),
                },
                state.snapshot(),
            ));
        }
        let mut context = state
            .queue
            .entries()
            .next()
            .and_then(|(item, _)| item.receipt.as_ref())
            .map_or_default(|receipt| {
                receipt.context.clone().unwrap_or_else(|| PromptContext {
                    trace_id: receipt.client_id.clone(),
                    ..PromptContext::default()
                })
            });
        let inputs = state.queue.flush_matching(|item| {
            let next = item
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.context.as_ref());
            let expected = next.and_then(|context| context.expected_context.as_ref());
            let policy = next.map_or(engine_events::ImageInputPolicy::Native, |context| {
                context.image_policy
            });
            !item.is_command
                && expected == context.expected_context.as_ref()
                && policy == context.image_policy
        });
        state.active_inputs = inputs.iter().map(|input| input.id).collect();
        context.inputs = inputs;
        state.queue.start_turn();
        state.revision += 1;
        Some((
            EngineCommand::Prompt {
                blocks: Vec::new(),
                context: Some(context),
                shown: Vec::new(),
            },
            state.snapshot(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_events::{BackgroundTaskEvent, InputDelivery};
    use runtime::background_tasks::{BackgroundTask, BackgroundTaskKind, BackgroundTaskStatus};

    fn finished_shell(id: &str) -> EngineEvent {
        let mut task = BackgroundTask::new(id.into(), BackgroundTaskKind::Terminal, "sleep".into());
        task.status = BackgroundTaskStatus::Completed;
        task.exit_code = Some(0);
        EngineEvent::BackgroundTask(BackgroundTaskEvent::Updated(task))
    }

    fn native_session() -> SessionInputs {
        let inputs = SessionInputs::default();
        inputs.action(InputAction::Snapshot, None).unwrap();
        inputs
    }

    fn running(inputs: &SessionInputs, inbox: &TurnInputInbox) {
        inputs.attach_inbox(Some(inbox.clone()));
        inbox.begin();
        inputs.observe(&EngineEvent::TurnStarted {
            label: "turn".into(),
            model: None,
            inputs: Vec::new(),
        });
    }

    fn delivery(state: &InputState) -> Vec<InputDelivery> {
        state.pending.iter().map(|item| item.delivery).collect()
    }

    /// While a turn runs, a finished background shell reaches it at the next
    /// model boundary instead of waiting for the turn to end.
    #[test]
    fn a_completion_during_a_turn_is_steered_into_it() {
        let inputs = native_session();
        let inbox = TurnInputInbox::default();
        running(&inputs, &inbox);
        let state = inputs.observe(&finished_shell("shell-1")).unwrap();
        assert!(inbox.has_pending(), "the running turn's inbox holds it");
        assert_eq!(delivery(&state), [InputDelivery::Steer], "{state:?}");
    }

    /// With no turn running there is nothing to steer into: it is queued, and
    /// starts the next turn as before.
    #[test]
    fn a_completion_while_idle_is_queued() {
        let inputs = native_session();
        let inbox = TurnInputInbox::default();
        inputs.attach_inbox(Some(inbox.clone()));
        let state = inputs.observe(&finished_shell("shell-1")).unwrap();
        assert!(!inbox.has_pending());
        assert_eq!(delivery(&state), [InputDelivery::Queue], "{state:?}");
    }

    /// A turn that closed before the completion reached it refuses the admit;
    /// the completion goes back to the queue rather than being lost.
    #[test]
    fn a_completion_refused_by_a_closing_turn_is_queued() {
        let inputs = native_session();
        let inbox = TurnInputInbox::default();
        running(&inputs, &inbox);
        let _ = inbox.finish();
        let state = inputs.observe(&finished_shell("shell-1")).unwrap();
        assert!(!inbox.has_pending());
        assert_eq!(delivery(&state), [InputDelivery::Queue], "{state:?}");
    }
}
