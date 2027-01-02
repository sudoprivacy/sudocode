//! Composition of a control-only session with its subsequently opened model.
use std::sync::{Arc, Mutex};

use crate::subagent_completion::CompletionState;
use crate::{DirectToolError, EngineDelegate, EngineHandle, EngineSession};
use engine_events::{ContentBlock, ImageInputPolicy, PermissionMode, TurnComplete};
use runtime::{
    HookAbortSignal, PermissionPrompter, QuestionPrompter, RuntimeError, RuntimeObserver,
};

/// A non-owning barrier for the previous completion state's field teardown.
/// A dead weak driver alone does not mean its engine has released storage.
#[derive(Clone)]
pub struct CompletionRetirement(Arc<RetirementState>);

struct RetirementState {
    retired: Mutex<bool>,
    changed: std::sync::Condvar,
}

impl CompletionRetirement {
    /// Wait for the state's storage fields to drop, without retaining them.
    #[must_use]
    pub fn wait(&self, timeout: std::time::Duration) -> bool {
        let retired = self
            .0
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Condvar releases the mutex while waiting: another session's
        // nonblocking retirement probe never queues behind this timeout.
        let (retired, _) = self
            .0
            .changed
            .wait_timeout_while(retired, timeout, |retired| !*retired)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *retired
    }
}

pub(crate) struct CompletionLifetime {
    retirement: CompletionRetirement,
}

impl Default for CompletionLifetime {
    fn default() -> Self {
        Self {
            retirement: CompletionRetirement(Arc::new(RetirementState {
                retired: Mutex::new(false),
                changed: std::sync::Condvar::new(),
            })),
        }
    }
}

impl Drop for CompletionLifetime {
    fn drop(&mut self) {
        *self
            .retirement
            .0
            .retired
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        self.retirement.0.changed.notify_all();
    }
}

impl CompletionLifetime {
    pub(crate) fn retirement(&self) -> CompletionRetirement {
        self.retirement.clone()
    }
}

/// Installs the engine at composition time. All subsequent interaction uses
/// the original `EngineHandle`, including cold replay followed by session/load.
pub struct EngineAttachment {
    delegate: Arc<DeferredDelegate>,
    completions: Arc<CompletionState>,
}

impl EngineAttachment {
    /// Composition bookkeeping only; this does not keep an idle engine alive.
    #[must_use]
    pub fn completion_retirement(&self) -> CompletionRetirement {
        self.completions.lifetime.retirement()
    }

    pub fn attach(&self, delegate: Arc<dyn EngineDelegate>) -> Result<(), String> {
        let mut current = self
            .delegate
            .inner
            .lock()
            .map_err(|_| "engine attachment poisoned")?;
        if let Some(previous) = current.as_ref() {
            if Arc::ptr_eq(previous, &delegate) {
                return Ok(());
            }
        }
        let (read, previous_observation) = {
            let mut observation = self
                .delegate
                .runtime_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (observation.read.clone(), observation.guard.take())
        };
        drop(previous_observation);
        if let Some(previous) = current.as_ref() {
            // Session/load can replace configuration while retaining its
            // handle. Reap the previous model before publishing its successor.
            previous.close();
        }
        delegate.attach_completions(&self.completions)?;
        if let Some(events) = self.delegate.lifecycle.get() {
            delegate.attach_lifecycle(events.clone());
        }
        let observation = read.and_then(|read| delegate.observe_runtime_status(read));
        *current = Some(delegate);
        self.delegate
            .runtime_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .guard = observation;
        self.completions.mark_live();
        Ok(())
    }

    pub fn attach_session(
        &self,
        session: &runtime::Session,
        cwd: &std::path::Path,
    ) -> Result<(), String> {
        self.completions.attach_session(session, cwd)
    }

    pub fn release(&self) {
        let (previous, observation) = {
            let mut current = self
                .delegate
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let observation = self
                .delegate
                .runtime_observation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .guard
                .take();
            (current.take(), observation)
        };
        drop(observation);
        drop(previous);
        self.completions.release();
    }
}

impl EngineSession {
    /// Start one handle for storage controls; attach a model without replacing it.
    pub fn deferred(completions: Arc<CompletionState>) -> (EngineHandle, EngineAttachment) {
        let delegate = Arc::new(DeferredDelegate {
            inner: Mutex::new(None),
            lifecycle: std::sync::OnceLock::new(),
            abort: HookAbortSignal::default(),
            runtime_observation: Arc::default(),
        });
        let handle = Self::spawn_with_completions(delegate.clone(), completions.clone());
        (
            handle,
            EngineAttachment {
                delegate,
                completions,
            },
        )
    }
}

struct DeferredDelegate {
    lifecycle: std::sync::OnceLock<crate::LifecycleEvents>,
    inner: Mutex<Option<Arc<dyn EngineDelegate>>>,
    abort: HookAbortSignal,
    runtime_observation: Arc<Mutex<DeferredRuntimeObservation>>,
}

#[derive(Default)]
struct DeferredRuntimeObservation {
    read: Option<runtime::runtime_status::RuntimeStatusReader>,
    guard: Option<Box<dyn Send>>,
}

struct RuntimeObservationLifetime(Arc<Mutex<DeferredRuntimeObservation>>);

impl Drop for RuntimeObservationLifetime {
    fn drop(&mut self) {
        let guard = {
            let mut observation = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            observation.read = None;
            observation.guard.take()
        };
        drop(guard);
    }
}

impl DeferredDelegate {
    fn get(&self) -> Result<Arc<dyn EngineDelegate>, String> {
        self.inner
            .lock()
            .map_err(|_| "engine attachment poisoned")?
            .clone()
            .ok_or_else(|| "session model is not loaded".into())
    }
}

impl EngineDelegate for DeferredDelegate {
    fn history_page(
        &self,
        session_id: &str,
        offset: usize,
        revision: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        self.get()?.history_page(session_id, offset, revision)
    }
    fn model_name(&self) -> Option<String> {
        self.get().ok().and_then(|delegate| delegate.model_name())
    }
    fn display_snapshot(&self) -> Option<engine_events::SessionDisplay> {
        self.get()
            .ok()
            .and_then(|delegate| delegate.display_snapshot())
    }

    fn attach_lifecycle(&self, events: crate::LifecycleEvents) {
        assert!(
            self.lifecycle.set(events).is_ok(),
            "deferred engine already has a pump"
        );
    }
    fn agent_directory(&self) -> Result<serde_json::Value, String> {
        self.get()?.agent_directory()
    }

    fn runtime_status_background(&self) -> Option<runtime::runtime_status::BackgroundTaskSummary> {
        // Model replacement may close its predecessor while holding `inner`.
        // Observation must neither wait for that close nor retain its storage.
        self.inner
            .try_lock()
            .ok()?
            .as_ref()?
            .runtime_status_background()
    }

    fn observe_runtime_status(
        &self,
        read: runtime::runtime_status::RuntimeStatusReader,
    ) -> Option<Box<dyn Send>> {
        let current = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut observation = self
            .runtime_observation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if observation.read.is_some() {
            return None;
        }
        observation.guard = current
            .as_ref()
            .and_then(|delegate| delegate.observe_runtime_status(read.clone()));
        observation.read = Some(read);
        Some(Box::new(RuntimeObservationLifetime(Arc::clone(
            &self.runtime_observation,
        ))))
    }

    fn bind_managed_mcp(&self, turn: &Arc<runtime::managed_tools::Turn>) {
        if let Ok(delegate) = self.get() {
            delegate.bind_managed_mcp(turn);
        }
    }

    fn requires_host_context(&self) -> bool {
        self.get()
            .is_ok_and(|delegate| delegate.requires_host_context())
    }
    fn apply_host_context(&self, text: String) -> Result<(), RuntimeError> {
        self.get()
            .map_err(RuntimeError::new)?
            .apply_host_context(text)
    }
    fn run_turn(
        &self,
        blocks: Vec<ContentBlock>,
        observer: &mut dyn RuntimeObserver,
        prompter: &mut dyn PermissionPrompter,
    ) -> Result<TurnComplete, RuntimeError> {
        self.get()
            .map_err(RuntimeError::new)?
            .run_turn(blocks, observer, prompter)
    }
    fn record_prompt_history(&self, prompts: Vec<String>) -> Result<(), String> {
        self.get()?.record_prompt_history(prompts)
    }

    fn prepare_inputs(
        &self,
        inputs: Vec<engine_events::TurnInput>,
        policy: engine_events::ImageInputPolicy,
    ) -> Result<Vec<runtime::ContentBlock>, runtime::RuntimeError> {
        self.get()
            .map_err(RuntimeError::new)?
            .prepare_inputs(inputs, policy)
    }

    fn prepare_prompt(
        &self,
        blocks: Vec<ContentBlock>,
        policy: ImageInputPolicy,
    ) -> Result<Vec<ContentBlock>, RuntimeError> {
        self.get()
            .map_err(RuntimeError::new)?
            .prepare_prompt(blocks, policy)
    }
    fn run_management(
        &self,
        line: &str,
        build: &engine_events::ManagementContext,
        observer: &mut dyn RuntimeObserver,
    ) -> Result<bool, RuntimeError> {
        self.get()
            .map_err(RuntimeError::new)?
            .run_management(line, build, observer)
    }
    fn run_direct_tool(
        &self,
        name: &str,
        input: &str,
        prompter: &mut dyn PermissionPrompter,
    ) -> Result<runtime::external_a2a::ExternalToolResult, DirectToolError> {
        self.get()
            .map_err(DirectToolError::Refused)?
            .run_direct_tool(name, input, prompter)
    }
    fn set_trace_id(&self, trace: &str) {
        if let Ok(delegate) = self.get() {
            delegate.set_trace_id(trace);
        }
    }
    fn continue_direct_interaction(
        &self,
        receipt: engine_events::InteractionReceipt,
        journal: Arc<runtime::session_interactions::InteractionJournal>,
        prompter: &mut dyn PermissionPrompter,
    ) -> Result<(), DirectToolError> {
        self.get()
            .map_err(DirectToolError::Refused)?
            .continue_direct_interaction(receipt, journal, prompter)
    }
    fn set_host_services(&self, services: Option<Arc<dyn crate::HostServices>>) {
        if let Ok(delegate) = self.get() {
            delegate.set_host_services(services);
        }
    }
    fn set_question_prompter(&self, prompter: Box<dyn QuestionPrompter>) {
        if let Ok(delegate) = self.get() {
            delegate.set_question_prompter(prompter);
        }
    }
    fn allows_nonblocking_interactions(&self) -> bool {
        self.get()
            .is_ok_and(|delegate| delegate.allows_nonblocking_interactions())
    }
    fn interaction_journal(
        &self,
    ) -> Result<Option<Arc<runtime::session_interactions::InteractionJournal>>, String> {
        self.get()?.interaction_journal()
    }
    fn abort_signal(&self) -> HookAbortSignal {
        self.get()
            .map_or_else(|_| self.abort.clone(), |delegate| delegate.abort_signal())
    }
    fn managed_goal(&self) -> Option<Arc<crate::ManagedGoal>> {
        self.get().ok()?.managed_goal()
    }
    fn background_tasks(&self) -> Option<runtime::background_tasks::BackgroundTasks> {
        self.get().ok()?.background_tasks()
    }

    fn turn_input_inbox(&self) -> Option<runtime::turn_input::TurnInputInbox> {
        self.get().ok()?.turn_input_inbox()
    }
    fn set_model(&self, model: &str) -> Result<(String, Vec<String>), String> {
        self.get()?.set_model(model)
    }
    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), String> {
        self.get()?.set_permission_mode(mode)
    }
    fn handle_slash_command(&self, line: &str) -> Result<String, String> {
        self.get()?.handle_slash_command(line)
    }
    fn goal_continuation(&self) -> Result<Option<engine_events::TurnInput>, String> {
        // An unattached session has no runtime that can own an execution ticket.
        let attached = self
            .inner
            .lock()
            .map_err(|_| "engine attachment poisoned")?
            .clone();
        match attached {
            Some(delegate) => delegate.goal_continuation(),
            None => Ok(None),
        }
    }
    fn retire_goal(&self, source: engine_events::InputSource, failed: bool) {
        if let Ok(delegate) = self.get() {
            delegate.retire_goal(source, failed);
        }
    }
    fn close(&self) {
        if let Ok(delegate) = self.get() {
            delegate.close();
        }
    }
}
