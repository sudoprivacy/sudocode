//! Session-owned input delivery behind the existing command/event boundary.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use engine_events::{
    ContentBlock, EngineCommand, EngineEvent, EscapeAction, InputAck, InputAction, InputSource,
    InputState, PendingInput, PromptContext, TurnInput,
};
use runtime::turn_input::TurnInputInbox;
use serde_json::{json, Value};

use crate::input_queue::{QueuedInput, TurnInputCoordinator};

#[derive(Debug, Clone, Default)]
struct Receipt {
    ack: InputAck,
    client_id: String,
    draft: Option<Value>,
    context: Option<PromptContext>,
    after_cancel: bool,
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

impl QueuedInput<Receipt> {
    fn is_host_command(&self) -> bool {
        self.is_command && self.input.text.trim() != "/compact"
    }
}

/// The original admission owns its commit proof even after leaving the queue.
struct Admission {
    id: u64,
    committed: bool,
}

impl Admission {
    fn pending(id: u64) -> Self {
        Self {
            id,
            committed: false,
        }
    }

    fn confirm(
        accepted: &mut HashMap<(InputSource, String), Self>,
        source: InputSource,
        client_id: String,
        id: u64,
    ) {
        if let Some(entry) = accepted
            .get_mut(&(source, client_id))
            .filter(|a| a.id == id)
        {
            entry.committed = true;
        }
    }
}

struct State {
    queue: TurnInputCoordinator<Receipt>,
    accepted: HashMap<(InputSource, String), Admission>,
    prompt_history: Vec<String>,
    revision: u64,
    enabled: bool,
    background_watched: bool,
    background: crate::background_completion::Completions,
    lifecycle_held: Option<Lifecycle>,
    active_turn_id: Option<u64>,
    /// The session's turn inbox, for steering a completion into the running turn.
    inbox: Option<TurnInputInbox>,
    interaction_controls: usize,
    interaction_bindings: usize,
}

#[derive(Clone, Copy)]
enum Lifecycle {
    Host { token: u64, allow_inputs: bool },
    Direct,
}

impl Default for State {
    fn default() -> Self {
        Self {
            queue: TurnInputCoordinator::new(),
            accepted: HashMap::new(),
            prompt_history: Vec::new(),
            revision: 0,
            enabled: false,
            background_watched: false,
            background: crate::background_completion::Completions::default(),
            lifecycle_held: None,
            active_turn_id: None,
            interaction_controls: 0,
            interaction_bindings: 0,
            inbox: None,
        }
    }
}

/// What a direct call is told when the session cannot start it now.
pub(crate) const DIRECT_BUSY: &str = "Session is busy; the direct call was not started";

#[derive(Default)]
pub(crate) struct SessionInputs(Mutex<State>, tokio::sync::Notify);

pub(crate) struct InteractionControlLease {
    inputs: Arc<SessionInputs>,
    binding: bool,
}

impl Drop for InteractionControlLease {
    fn drop(&mut self) {
        let mut state = self.inputs.lock();
        state.interaction_controls -= 1;
        state.interaction_bindings -= usize::from(self.binding);
        self.inputs.1.notify_one();
    }
}

pub(crate) struct InputActionResult {
    pub receipt: Value,
    pub state: Option<InputState>,
    pub cancel: bool,
    pub prompt: Option<String>,
    pub lifecycle_released: bool,
}

impl State {
    fn flush_or_cancel(
        &mut self,
        action: &InputAction,
        inbox: Option<&TurnInputInbox>,
    ) -> (bool, bool) {
        let decision = self.queue.escape();
        let interrupt =
            matches!(action, InputAction::Escape) && decision == EscapeAction::Interrupt;
        let flush = decision != EscapeAction::Cancel && !interrupt;
        let mut cancel = false;
        if flush {
            self.queue.resume();
            if self.queue.can_deliver() {
                let inputs = self.queue.flush_selected(|item| {
                    !item.is_command && item.receipt.as_ref().is_none_or(Receipt::can_steer)
                });
                self.admit(inputs, inbox);
            }
        } else if !matches!(action, InputAction::Flush) {
            cancel = self.queue.is_running();
            if cancel {
                self.queue.cancel_turn();
                if interrupt {
                    self.queue.resume();
                }
            }
        }
        (flush, cancel)
    }

    #[inline]
    fn admit_action(
        &mut self,
        action: &InputAction,
        inbox: Option<&TurnInputInbox>,
    ) -> Result<(), String> {
        if let Some(inbox) = inbox {
            self.inbox = Some(inbox.clone());
        }
        if self.lifecycle_held.is_some_and(|owner| {
            matches!(
                owner,
                Lifecycle::Host {
                    allow_inputs: false,
                    ..
                }
            )
        }) && matches!(
            action,
            InputAction::Submit { .. }
                | InputAction::QueueCommand { .. }
                | InputAction::Flush
                | InputAction::FlushOrCancel
                | InputAction::Escape
        ) {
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

    fn acquire_lifecycle(
        &mut self,
        token: u64,
        allow_inputs: bool,
        after_turn: bool,
    ) -> Result<(), String> {
        // Ordinary host prompts share the same admission rule as the
        // native input queue: receipt work may overlap, binding changes
        // may not. Destructive management retains the full fence.
        let controls = if allow_inputs {
            self.interaction_bindings
        } else {
            self.interaction_controls
        };
        if self.lifecycle_held.is_some()
            || (!after_turn && self.queue.is_running())
            || controls != 0
        {
            return Err("Session is busy; wait for the current turn or cancel it first".into());
        }
        self.lifecycle_held = Some(Lifecycle::Host {
            token,
            allow_inputs,
        });
        Ok(())
    }

    fn release_lifecycle(&mut self, token: u64) -> bool {
        if matches!(self.lifecycle_held, Some(Lifecycle::Host { token: held, .. }) if held == token)
        {
            self.lifecycle_held = None;
            true
        } else {
            false
        }
    }

    fn queue_command(
        &mut self,
        client_id: String,
        command: engine_events::QueuedCommand,
        delivery: engine_events::InputDelivery,
    ) -> Result<u64, String> {
        if client_id.is_empty() || command.text.trim().is_empty() {
            return Err("command and clientId must not be empty".into());
        }
        let key = (InputSource::Human, client_id);
        if let Some(prior) = self.accepted.get(&key) {
            return Ok(prior.id);
        }
        let mut item =
            QueuedInput::command(command.text, command.display).with_pasted(command.pasted);
        item.receipt = Some(Receipt {
            client_id: key.1.clone(),
            after_cancel: delivery.is_steer() && self.queue.is_paused(),
            ..Receipt::default()
        });
        let id = self.queue.enqueue(item).id;
        self.accepted.insert(key, Admission::pending(id));
        Ok(id)
    }

    /// An Enter command sent after cancellation may run once the worker exits.
    /// Older inputs and Tab submissions stay paused until an explicit resume.
    fn native_command_index(&self) -> Option<usize> {
        if self.queue.is_running() {
            return None;
        }
        let mut entries = self.queue.entries();
        if self.queue.is_paused() {
            entries.position(|(item, _)| {
                item.is_host_command() && item.receipt.as_ref().is_some_and(|r| r.after_cancel)
            })
        } else {
            entries.next()?.0.is_host_command().then_some(0)
        }
    }

    fn take_command(&mut self, token: u64) -> Option<engine_events::QueuedCommand> {
        if self.lifecycle_held.is_some() || self.interaction_controls != 0 {
            return None;
        }
        let index = self.native_command_index()?;
        let input = self.queue.take_command_at(index)?.input;
        if !self.queue.has_pending_input() {
            self.queue.resume();
        }
        self.lifecycle_held = Some(Lifecycle::Host {
            token,
            allow_inputs: true,
        });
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
                    active: self.queue.is_initial(item.input.id),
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
            active_turn_id: self.active_turn_id,
            running: self.queue.is_running(),
            paused: self.queue.is_paused(),
            native_command_ready: self.native_command_index().is_some(),
            escape: self.queue.escape(),
            pending,
        }
    }

    fn submit(
        &mut self,
        receipt: Receipt,
        mut input: TurnInput,
        delivery: engine_events::InputDelivery,
        inbox: Option<&TurnInputInbox>,
    ) -> Result<(u64, Option<String>), String> {
        if receipt.client_id.is_empty() {
            return Err("clientId must not be empty".into());
        }
        if input.text.trim().is_empty() && input.attachments.is_empty() {
            return Err("input must contain text or an attachment".into());
        }
        let key = (input.source, receipt.client_id.clone());
        if let Some(prior) = self.accepted.get(&key) {
            Ok((prior.id, None))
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
                receipt: Some(receipt),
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
            self.accepted.insert(key, Admission::pending(id));
            Ok((id, prompt))
        }
    }

    fn recall(&mut self, text_only: bool) -> Value {
        let items = self.queue.recall_human(text_only);
        let mut recalled = Vec::with_capacity(items.len());
        for item in items {
            let meta = item.receipt.expect("session input receipt");
            self.accepted
                .remove(&(InputSource::Human, meta.client_id.clone()));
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
            if self.accepted.contains_key(&(source, client_id.clone())) {
                return false;
            }
            let inbox = self.inbox.clone();
            // Task completion is ordinary steering while a turn can receive
            // input, or a queued follow-up while idle/cancelling. Use exactly
            // the same admission/recovery path as human and peer submissions.
            self.submit(
                Receipt {
                    client_id,
                    ..Receipt::default()
                },
                TurnInput {
                    id: 0,
                    text,
                    display,
                    source,
                    peer_delivery: None,
                    pasted: Vec::new(),
                    attachments: Vec::new(),
                },
                engine_events::InputDelivery::Steer,
                inbox.as_ref(),
            )
            .expect("non-empty engine task completion");
            return true;
        }
        false
    }

    fn commit(&mut self, input: &engine_events::InputView) {
        let receipt = self
            .queue
            .commit_for_turn(input, |receipt| receipt.ack == InputAck::TurnEnd);
        if let Some(receipt) = receipt {
            Admission::confirm(
                &mut self.accepted,
                input.source,
                receipt.client_id,
                input.id,
            );
        }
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

    /// Finalization may overlap an external lifecycle lease. Leave that
    /// history for the next finalizer or shutdown while the host owns it.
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

    /// Decide admission, queue changes and cancellation under the same lock.
    pub(crate) fn action(
        &self,
        action: InputAction,
        inbox: Option<&TurnInputInbox>,
    ) -> Result<InputActionResult, String> {
        let mut state = self.lock();
        if let InputAction::ConfirmCommit {
            source,
            client_id,
            id,
        } = &action
        {
            let committed = state
                .accepted
                .get(&(*source, client_id.clone()))
                .is_some_and(|entry| entry.id == *id && entry.committed);
            return Ok(InputActionResult {
                receipt: Value::Bool(committed),
                state: None,
                cancel: false,
                prompt: None,
                lifecycle_released: false,
            });
        }
        state.admit_action(&action, inbox)?;
        let mut changed = true;
        let mut cancel = false;
        let mut prompt = None;
        let mut lifecycle_released = false;
        let mut receipt = json!({});
        match action {
            InputAction::QueueCommand {
                client_id,
                command,
                delivery,
            } => {
                receipt["id"] = json!(state.queue_command(client_id, command, delivery)?);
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
                ack,
                draft,
                input,
                delivery,
                context,
            } => {
                let (id, accepted) = state.submit(
                    Receipt {
                        client_id,
                        ack,
                        draft,
                        context: context.map(|context| *context),
                        after_cancel: false,
                    },
                    input,
                    delivery,
                    inbox,
                )?;
                receipt["id"] = json!(id);
                prompt = accepted;
            }
            InputAction::Flush | InputAction::FlushOrCancel | InputAction::Escape => {
                let (flushed, cancelled) = state.flush_or_cancel(&action, inbox);
                cancel = cancelled;
                receipt["flushed"] = json!(flushed);
                receipt["cancelled"] = json!(cancelled);
            }
            InputAction::Recall | InputAction::RecallText => {
                receipt["recalled"] = state.recall(matches!(action, InputAction::RecallText));
            }
            InputAction::ConfirmCommit { .. } => unreachable!("read handled before admission"),
            InputAction::Snapshot => {}
            InputAction::AcquireLifecycle {
                token,
                allow_inputs,
                after_turn,
            } => {
                state.acquire_lifecycle(token, allow_inputs, after_turn)?;
            }
            InputAction::ReleaseLifecycle { token } => {
                lifecycle_released = state.release_lifecycle(token);
                changed = lifecycle_released;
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

    pub(crate) fn can_start_goal(&self) -> bool {
        let state = self.lock();
        state.enabled
            && state.lifecycle_held.is_none()
            && state.interaction_controls == 0
            && state.queue.can_start_goal()
    }

    pub(crate) fn can_start_direct(&self) -> bool {
        let state = self.lock();
        state.lifecycle_held.is_none() && state.interaction_bindings == 0 && state.queue.can_start()
    }

    /// The shared foreground phase ends at the durable terminal event, which
    /// can precede the finalizer task's return to the command pump.
    pub(crate) fn is_running(&self) -> bool {
        self.lock().queue.is_running()
    }

    pub(crate) fn has_interaction_controls(&self) -> bool {
        self.lock().interaction_controls != 0
    }

    pub(crate) fn interaction_binding_pending(&self) -> bool {
        self.lock().interaction_bindings != 0
    }

    /// Reserve foreground ownership before fallible turn admission touches
    /// storage. The real `TurnStarted` event still opens steering afterward.
    pub(crate) fn reserve_turn(&self) -> Option<InputState> {
        let mut state = self.lock();
        if state.queue.can_start() {
            state.queue.start_turn();
            state.revision += 1;
        }
        state.enabled.then(|| state.snapshot())
    }

    pub(crate) fn begin_interaction_control(
        self: &Arc<Self>,
        binding: bool,
    ) -> Result<InteractionControlLease, String> {
        let mut state = self.lock();
        if matches!(
            state.lifecycle_held,
            Some(Lifecycle::Host {
                allow_inputs: false,
                ..
            })
        ) || (binding && (state.lifecycle_held.is_some() || state.queue.is_running()))
        {
            return Err("Session control is changing; retry the interaction request".into());
        }
        state.interaction_controls += 1;
        state.interaction_bindings += usize::from(binding);
        Ok(InteractionControlLease {
            inputs: self.clone(),
            binding,
        })
    }

    /// Completion controls refer to this engine's immutable completion binding.
    /// A current host lifecycle may configure its connection; later lifecycle
    /// operations still wait for the admitted work to finish.
    pub(crate) fn begin_completion_control(
        self: &Arc<Self>,
        binding: bool,
    ) -> InteractionControlLease {
        let mut state = self.lock();
        state.interaction_controls += 1;
        state.interaction_bindings += usize::from(binding);
        InteractionControlLease {
            inputs: self.clone(),
            binding,
        }
    }

    /// Share the lifecycle guard with host management. Input can still queue,
    /// but no model turn or session replacement starts until this call ends.
    pub(crate) fn begin_direct(&self) -> Result<(), String> {
        let mut state = self.lock();
        if state.lifecycle_held.is_some()
            || state.interaction_bindings != 0
            || !state.queue.can_start()
        {
            return Err(DIRECT_BUSY.into());
        }
        state.lifecycle_held = Some(Lifecycle::Direct);
        Ok(())
    }

    pub(crate) fn finish_direct(&self) {
        let mut state = self.lock();
        if matches!(state.lifecycle_held, Some(Lifecycle::Direct)) {
            state.lifecycle_held = None;
            self.1.notify_one();
        }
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

    /// The sink orders these events before exposing them to either frontend.
    #[inline]
    pub(crate) fn observes(event: &EngineEvent) -> bool {
        matches!(
            event,
            EngineEvent::TurnStarted { .. }
                | EngineEvent::TurnComplete(_)
                | EngineEvent::TurnFailed { .. }
                | EngineEvent::PromptRejected { .. }
                | EngineEvent::InputCommitted(_)
                | EngineEvent::InputDeferred(_)
                | EngineEvent::InteractionDeliveryReturned(_)
                | EngineEvent::BackgroundTask(_)
                | EngineEvent::SubagentCompletionReady(_)
        ) || matches!(event, EngineEvent::Compaction(progress)
            if progress.trigger == "manual" && progress.status == engine_events::CompactionStatus::Failed)
    }

    pub(crate) fn observe(&self, event: &EngineEvent) -> Option<InputState> {
        if !Self::observes(event) {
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
            EngineEvent::Compaction(_) => {
                // The failure report precedes TurnFailed. An explicit resume
                // between them must survive the worker's finalization.
                if !state.queue.is_running() {
                    return None;
                }
                state.queue.turn_failing();
            }
            EngineEvent::TurnStarted { inputs, .. } => {
                state.active_turn_id = inputs.first().copied();
                if state.queue.can_start() {
                    state.queue.start_turn();
                }
                let _ = state.queue.turn_started();
            }
            EngineEvent::InputCommitted(input) => state.commit(input),
            EngineEvent::InteractionDeliveryReturned(receipt) => {
                for (view, receipt) in state.queue.return_interaction(*receipt) {
                    if let Some(receipt) = receipt {
                        state.accepted.remove(&(view.source, receipt.client_id));
                    }
                }
            }
            EngineEvent::InputDeferred(inputs) => {
                for input in inputs {
                    state.queue.defer(input.id);
                }
            }
            EngineEvent::TurnComplete(complete) => {
                state.active_turn_id = None;
                let State {
                    queue, accepted, ..
                } = &mut *state;
                for (id, source, receipt) in queue.complete_initial_deliveries() {
                    Admission::confirm(accepted, source, receipt.client_id, id);
                }
                if complete.cancelled {
                    state.queue.finish_failed_turn();
                } else {
                    state.queue.finish_turn();
                }
            }
            EngineEvent::TurnFailed { .. } | EngineEvent::PromptRejected { .. } => {
                state.active_turn_id = None;
                state.queue.finish_failed_turn();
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
            || state.interaction_bindings != 0
            || !state.queue.can_start()
            || !state.queue.has_idle_queue()
        {
            return None;
        }
        let (first, _) = state.queue.entries().next()?;
        if first.is_command {
            // Management cannot overlap a reply scan. Leave the command in
            // the FIFO until the last control lease wakes the pump.
            if first.is_host_command() || state.interaction_controls != 0 {
                return None;
            }
            let queued = state.queue.take_command().expect("checked command");
            let trace_id = queued.receipt.expect("command receipt").client_id;
            let input = queued.input;
            state.active_turn_id = Some(input.id);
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
        let mut context = first.receipt.as_ref().map_or_default(|receipt| {
            receipt.context.clone().unwrap_or_else(|| PromptContext {
                trace_id: receipt.client_id.clone(),
                ..PromptContext::default()
            })
        });
        let inputs = state.queue.drain_matching(|item| {
            let next = item
                .receipt
                .as_ref()
                .and_then(|receipt| receipt.context.as_ref());
            let expected = next.and_then(|context| context.expected_context.as_ref());
            let policy = next.map_or(engine_events::ImageInputPolicy::Native, |context| {
                context.image_policy
            });
            expected == context.expected_context.as_ref() && policy == context.image_policy
        })?;
        state.active_turn_id = inputs.first().map(|input| input.id);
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
    use engine_events::{BackgroundTaskEvent, InputDelivery, TokenUsage};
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

    fn initial_peer(
        inputs: &SessionInputs,
        ack: InputAck,
    ) -> (engine_events::InputAdmission, engine_events::InputView) {
        let client_id = "shared".to_owned();
        let result = inputs
            .action(
                InputAction::Submit {
                    client_id: client_id.clone(),
                    ack,
                    draft: None,
                    input: QueuedInput::<()>::peer("hello", "hello").input,
                    delivery: InputDelivery::Queue,
                    context: None,
                },
                None,
            )
            .unwrap();
        let admission = engine_events::InputAdmission::from_receipt(
            &result.receipt,
            InputSource::Peer,
            client_id,
        )
        .unwrap();
        let (command, _) = inputs.next_prompt().unwrap();
        let EngineCommand::Prompt {
            context: Some(context),
            ..
        } = command
        else {
            panic!("expected peer prompt");
        };
        (admission, context.inputs[0].view())
    }

    fn confirmed(inputs: &SessionInputs, admission: &engine_events::InputAdmission) -> bool {
        let result = inputs.action(admission.confirmation(), None).unwrap();
        assert!(result.state.is_none());
        result.receipt.as_bool().unwrap()
    }

    #[test]
    fn only_the_exact_peer_commit_releases_the_acp_admission() {
        let inputs = native_session();
        let (admission, view) = initial_peer(&inputs, InputAck::Commit);
        let mut wrong = view.clone();
        wrong.source = InputSource::Human;
        inputs.observe(&EngineEvent::InputCommitted(wrong));
        assert!(!confirmed(&inputs, &admission));
        let mut changed = view.clone();
        changed.display.push('!');
        inputs.observe(&EngineEvent::InputCommitted(changed));
        assert!(!confirmed(&inputs, &admission));
        let id = view.id;
        let state = inputs.observe(&EngineEvent::InputCommitted(view)).unwrap();
        assert!(admission.released_by(&state));
        assert!(confirmed(&inputs, &admission));
        for (source, client_id, id) in [
            (InputSource::Human, "shared", id),
            (InputSource::Peer, "other", id),
            (InputSource::Peer, "shared", id + 1),
        ] {
            let query = InputAction::ConfirmCommit {
                source,
                client_id: client_id.to_owned(),
                id,
            };
            assert_eq!(inputs.action(query, None).unwrap().receipt, false);
        }
    }

    #[test]
    fn terminal_peer_waits_for_the_turn_and_never_confirms_a_failed_attempt() {
        for fails in [false, true] {
            let inputs = native_session();
            let (admission, view) = initial_peer(&inputs, InputAck::TurnEnd);
            let pending = inputs.observe(&EngineEvent::InputCommitted(view)).unwrap();
            assert!(!admission.released_by(&pending));
            assert!(!confirmed(&inputs, &admission));
            let outcome = if fails {
                EngineEvent::TurnFailed {
                    message: "lost reply".into(),
                    context_window: false,
                }
            } else {
                EngineEvent::TurnComplete(engine_events::TurnComplete {
                    iterations: 1,
                    turn_usage: TokenUsage::default(),
                    session_usage: TokenUsage::default(),
                    cancelled: false,
                    response_model: None,
                    auto_compaction: None,
                })
            };
            let state = inputs.observe(&outcome).unwrap();
            assert_eq!(admission.released_by(&state), !fails);
            assert_eq!(confirmed(&inputs, &admission), !fails);
        }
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
