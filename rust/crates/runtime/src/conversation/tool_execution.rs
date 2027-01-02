//! A single incremental scheduler for streamed and already-collected calls.
//! Hooks prepare independently. Admission stays ordered so a hook that changes
//! a read into a write fences every later call, including already-prepared ones.

use std::collections::VecDeque;
use std::sync::Arc;

use futures::{future::LocalBoxFuture, stream::FuturesUnordered, FutureExt, StreamExt};

use super::{
    format_hook_message, interrupted_tool_output, max_tool_use_concurrency, merge_hook_feedback,
    ConversationMessage, HookAbortSignal, HookProgressSink, HookRunResult, HookRunner,
    PermissionContext, PermissionOutcome, PermissionPolicy, PermissionPrompter, RuntimeError,
    SinkHookReporter, ToolDispatchContext, ToolError, ToolExecutor,
};
use crate::{
    hooks::HookEvent,
    image_input::{ToolContextAction, ToolOutput},
    permissions::{ToolApproval, ToolAuthorization},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Queued,
    Preparing,
    Prepared,
    Authorizing,
    Authorized,
    Running,
    Finishing,
    Complete,
}

struct Invocation {
    id: String,
    origin: Option<String>,
    name: String,
    input: String,
    parent: Option<ConversationMessage>,
    parallel: bool,
    phase: Phase,
    pre_hook: HookRunResult,
    output: Option<ToolOutput>,
    is_error: bool,
    result: Option<ConversationMessage>,
}

enum Stage {
    Prepared(HookRunResult),
    Authorized(ToolAuthorization),
    Executed(Result<ToolOutput, ToolError>),
    Finished(HookRunResult),
}

pub(super) enum ToolUpdate {
    Started {
        id: String,
        name: String,
        input: String,
    },
    Completed {
        index: usize,
        message: ConversationMessage,
        denial: Option<String>,
        input: String,
        context_action: Option<ToolContextAction>,
    },
}

/// Owns one assistant response's tool lifetimes. The runtime remains the only
/// owner of transcript mutation; completion is observable before durable commit.
pub(super) struct ToolScheduler<'a, T> {
    executor: &'a T,
    calls: Vec<Invocation>,
    active: FuturesUnordered<LocalBoxFuture<'a, (usize, Stage)>>,
    updates: VecDeque<ToolUpdate>,
    hooks: Arc<HookRunner>,
    policy: PermissionPolicy,
    abort: HookAbortSignal,
    progress: Option<HookProgressSink>,
    limit: usize,
    context: Option<ToolDispatchContext>,
    context_action: Option<ToolContextAction>,
    approval: Option<Box<ApprovedInvocation>>,
    pending: Option<Box<crate::session_interactions::Interaction>>,
}

pub(super) struct ApprovedInvocation {
    pub receipt: crate::turn_input::InteractionReceipt,
    pub request: crate::PermissionRequest,
    pub journal: Arc<crate::session_interactions::InteractionJournal>,
}

impl<'a, T: ToolExecutor> ToolScheduler<'a, T> {
    pub(super) fn new(
        executor: &'a T,
        hooks: HookRunner,
        policy: PermissionPolicy,
        abort: HookAbortSignal,
        progress: Option<HookProgressSink>,
    ) -> Self {
        Self {
            executor,
            calls: Vec::new(),
            active: FuturesUnordered::new(),
            updates: VecDeque::new(),
            hooks: Arc::new(hooks),
            policy,
            abort,
            progress,
            limit: max_tool_use_concurrency(),
            context: None,
            context_action: None,
            approval: None,
            pending: None,
        }
    }

    pub(super) fn with_approval(mut self, approval: ApprovedInvocation) -> Self {
        self.approval = Some(Box::new(approval));
        self
    }

    pub(super) fn pending_interaction(&self) -> Option<&crate::session_interactions::Interaction> {
        self.pending.as_deref()
    }

    /// Pure text responses never need a cloned tool history. Capture it once,
    /// immediately before checkpointing the first streamed call.
    pub(super) fn initialize_context(&mut self, context: ToolDispatchContext) {
        debug_assert!(self.context.is_none());
        self.context = Some(context);
    }

    pub(super) fn enqueue(
        &mut self,
        id: String,
        name: String,
        input: String,
        parent: Option<ConversationMessage>,
    ) -> Result<(), RuntimeError> {
        if self.calls.iter().any(|call| call.id == id) {
            return Err(RuntimeError::new(format!(
                "duplicate tool_use id in assistant response: {id}"
            )));
        }
        self.calls.push(Invocation {
            parallel: self.executor.is_concurrency_safe(&name, &input),
            origin: parent
                .as_ref()
                .and_then(|message| message.history.as_ref())
                .map(|identity| identity.id.clone()),
            id,
            name,
            input,
            parent,
            phase: Phase::Queued,
            pre_hook: HookRunResult::allow(Vec::new()),
            output: None,
            is_error: false,
            result: None,
        });
        Ok(())
    }

    pub(super) fn is_managed_mcp(&self, name: &str, input: &str) -> bool {
        self.executor.managed_mcp(name, input).is_some()
    }

    pub(super) fn can_read_tool_output(&self) -> bool {
        self.executor.is_tool_enabled("read_tool_output")
    }

    pub(super) fn is_finished(&self) -> bool {
        self.calls.iter().all(|call| call.phase == Phase::Complete) && self.updates.is_empty()
    }

    /// Taking this future out of a select does not lose work: all stage futures
    /// and state transitions live in the scheduler, never in the polling frame.
    pub(super) async fn next(
        &mut self,
        prompter: &mut Option<&mut dyn PermissionPrompter>,
    ) -> ToolUpdate {
        loop {
            if !self.abort.is_aborted() {
                self.admit(prompter);
            }
            if let Some(update) = self.updates.pop_front() {
                return update;
            }
            if self.active.is_empty() {
                std::future::pending::<()>().await;
            }
            if let Some((index, stage)) = self.active.next().await {
                self.advance(index, stage);
            }
        }
    }

    // Managed arguments and results must not enter plugin hooks or durable
    // approval prompts. The executor still requires the live host grant.
    fn managed_authorization(&self, index: usize) -> Option<bool> {
        let call = &self.calls[index];
        if crate::managed_dispatch::enabled() {
            return Some(
                crate::managed_dispatch::tool_allowed(&call.name)
                    && self.executor.is_tool_enabled(&call.name)
                    && self.policy.authorize(&call.name, &call.input, None)
                        == PermissionOutcome::Allow,
            );
        }
        self.executor
            .managed_mcp(&call.name, &call.input)
            .map(|turn| !turn.blocked_by(&self.policy, &call.name, &call.input))
    }

    fn admit(&mut self, prompter: &mut Option<&mut dyn PermissionPrompter>) {
        let mut inflight = self
            .calls
            .iter()
            .filter(|call| !matches!(call.phase, Phase::Queued | Phase::Complete))
            .count();
        let mut earlier_pending = false;
        let mut earlier_unclassified = false;
        for index in 0..self.calls.len() {
            let call = &mut self.calls[index];
            if call.phase == Phase::Complete {
                continue;
            }
            if !call.parallel && earlier_pending {
                break;
            }
            if call.phase == Phase::Queued {
                if inflight >= self.limit {
                    break;
                }
                call.phase = Phase::Preparing;
                inflight += 1;
                if let Some(allowed) = self.managed_authorization(index) {
                    if !allowed {
                        self.complete(
                            index,
                            ToolOutput::text("policy_denied".to_owned()),
                            true,
                            None,
                        );
                        continue;
                    }
                    self.calls[index].phase = Phase::Authorized;
                } else {
                    let call = &self.calls[index];
                    let hook = run_hook(
                        self.hooks.clone(),
                        HookEvent::PreToolUse,
                        call.name.clone(),
                        call.input.clone(),
                        None,
                        self.abort.clone(),
                        self.progress.clone(),
                    );
                    self.active
                        .push(async move { (index, Stage::Prepared(hook.await)) }.boxed_local());
                }
            }
            let call = &self.calls[index];
            if matches!(call.phase, Phase::Queued | Phase::Preparing) {
                earlier_unclassified = true;
            } else if !earlier_unclassified {
                if matches!(call.phase, Phase::Prepared | Phase::Authorized) {
                    if self.approval.as_ref().is_some_and(|approval| {
                        approval.request.tool_name != call.name
                            || approval.request.input != call.input
                    }) {
                        let reason =
                            "Tool input changed after approval; the operation was not executed."
                                .to_owned();
                        self.complete(index, ToolOutput::text(reason.clone()), true, Some(reason));
                        continue;
                    }
                    if let Some(prompter) = prompter.as_deref() {
                        if let Err(reason) = prompter.check_session_gate(
                            &call.name,
                            self.policy.required_mode_for(&call.name),
                        ) {
                            self.complete(
                                index,
                                ToolOutput::text(reason.clone()),
                                true,
                                Some(reason),
                            );
                            continue;
                        }
                    }
                }
                if call.phase == Phase::Prepared {
                    self.authorize(index, prompter);
                } else if call.phase == Phase::Authorized {
                    if let Some(approval) = &self.approval {
                        if let Err(reason) = approval.journal.claim_permission(approval.receipt) {
                            self.complete(
                                index,
                                ToolOutput::text(reason.clone()),
                                true,
                                Some(reason),
                            );
                            continue;
                        }
                    }
                    self.execute(index);
                }
            }
            earlier_pending = true;
            if !self.calls[index].parallel {
                break;
            }
        }
    }

    fn authorize(&mut self, index: usize, prompter: &mut Option<&mut dyn PermissionPrompter>) {
        let call = &mut self.calls[index];
        let context = PermissionContext::new(
            call.pre_hook.permission_override(),
            call.pre_hook.permission_reason().map(ToOwned::to_owned),
        );
        let source = call
            .origin
            .as_ref()
            .map(|origin| format!("permission:{origin}:{}", call.id))
            .or_else(|| {
                self.context
                    .as_ref()?
                    .external_a2a
                    .as_ref()
                    .map(|external| format!("permission:{}", external.identity.command_id))
            });
        let origin = self
            .context
            .as_ref()
            .and_then(|context| context.external_a2a.as_ref())
            .map_or(
                crate::session_interactions::InteractionOrigin::Conversation,
                |external| crate::session_interactions::InteractionOrigin::Direct {
                    identity: external.identity.clone(),
                },
            );
        let reply = self.policy.begin_authorization(
            &call.name,
            &call.input,
            &context,
            ToolApproval {
                source: source.as_deref(),
                granted: self.approval.as_ref().map(|approval| &approval.request),
                origin,
            },
            prompter
                .as_mut()
                .map(|p| &mut **p as &mut dyn PermissionPrompter),
        );
        call.phase = Phase::Authorizing;
        self.active
            .push(async move { (index, Stage::Authorized(reply.await)) }.boxed_local());
    }

    fn execute(&mut self, index: usize) {
        let call = &mut self.calls[index];
        call.phase = Phase::Running;
        let executor = self.executor;
        let name = call.name.clone();
        let input = call.input.clone();
        // Only executing calls clone session history; queued calls
        // retain their assistant prefix, not another full session.
        let mut context = self
            .context
            .as_ref()
            .expect("context before first call")
            .clone();
        if name == "WebSearch" && !executor.is_tool_enabled("read_tool_output") {
            context.search_pages = None;
        }
        context.tool_use_id = Some(call.id.clone());
        // A call the host made directly has no assistant message:
        // its tool sees the session as it is, not a model turn.
        if let Some(parent) = call.parent.take() {
            context.parent_session_messages.push(parent.clone());
            context.parent_assistant_message = Some(parent);
        }
        self.updates.push_back(ToolUpdate::Started {
            id: call.id.clone(),
            name: name.clone(),
            input: input.clone(),
        });
        self.active.push(
            async move {
                (
                    index,
                    Stage::Executed(
                        executor
                            .execute_with_attachments(&name, &input, &context)
                            .await,
                    ),
                )
            }
            .boxed_local(),
        );
    }

    fn advance(&mut self, index: usize, stage: Stage) {
        let call = &mut self.calls[index];
        match stage {
            Stage::Prepared(hook) => {
                if let Some(input) = hook.updated_input() {
                    call.input = input.into();
                }
                call.parallel = self.executor.is_concurrency_safe(&call.name, &call.input);
                call.phase = Phase::Prepared;
                let denial = if hook.is_cancelled() || hook.is_failed() || hook.is_denied() {
                    let action = if hook.is_cancelled() {
                        "cancelled"
                    } else if hook.is_failed() {
                        "failed for"
                    } else {
                        "denied"
                    };
                    Some(format_hook_message(
                        &hook,
                        &format!("PreToolUse hook {action} tool `{}`", call.name),
                    ))
                } else {
                    None
                };
                call.pre_hook = hook;
                if let Some(reason) = denial {
                    self.complete(index, ToolOutput::text(reason.clone()), true, Some(reason));
                }
            }
            Stage::Authorized(ToolAuthorization::Decision(PermissionOutcome::Allow)) => {
                call.phase = Phase::Authorized;
            }
            Stage::Authorized(ToolAuthorization::Decision(PermissionOutcome::Deny { reason })) => {
                self.complete(index, ToolOutput::text(reason.clone()), true, Some(reason));
            }
            Stage::Authorized(ToolAuthorization::Pending(interaction)) => {
                let output = ToolOutput::text(
                    serde_json::json!({
                        "status": "pending_approval",
                        "request_id": interaction.id,
                        "revision": interaction.revision,
                        "message": interaction.request.pending_message()
                    })
                    .to_string(),
                );
                self.pending = Some(interaction);
                self.complete(index, output, false, None);
            }
            Stage::Executed(result) => {
                let (mut output, is_error) = match result {
                    Ok(output) => (output, false),
                    Err(error) => (ToolOutput::text(error.to_string()), true),
                };
                if crate::managed_dispatch::enabled()
                    || self.executor.managed_mcp(&call.name, &call.input).is_some()
                {
                    self.complete(index, output, is_error, None);
                    return;
                }
                output.text = merge_hook_feedback(call.pre_hook.messages(), output.text, false);
                call.is_error = is_error || self.abort.is_aborted();
                let event = if is_error {
                    HookEvent::PostToolUseFailure
                } else {
                    HookEvent::PostToolUse
                };
                let hook = run_hook(
                    self.hooks.clone(),
                    event,
                    call.name.clone(),
                    call.input.clone(),
                    self.hooks
                        .has_tool_hooks(event)
                        .then(|| output.text.clone()),
                    self.abort.clone(),
                    self.progress.clone(),
                );
                call.output = Some(output);
                call.phase = Phase::Finishing;
                self.active
                    .push(async move { (index, Stage::Finished(hook.await)) }.boxed_local());
            }
            Stage::Finished(hook) => {
                let mut output = call.output.take().expect("executed output");
                let failed = hook.is_denied() || hook.is_failed() || hook.is_cancelled();
                output.text = merge_hook_feedback(hook.messages(), output.text, failed);
                let is_error = call.is_error || failed;
                self.complete(index, output, is_error, None);
            }
        }
    }

    fn complete(
        &mut self,
        index: usize,
        mut output: ToolOutput,
        is_error: bool,
        denial: Option<String>,
    ) {
        let call = &mut self.calls[index];
        output.text = if denial.is_some() {
            merge_hook_feedback(call.pre_hook.messages(), output.text, true)
        } else {
            output.text
        };
        let context_action = if is_error {
            None
        } else {
            output.context_action.take()
        };
        if context_action.is_some() {
            self.context_action = context_action;
        }
        let mut message = output.into_message(call.id.clone(), call.name.clone(), is_error);
        if let Some(origin) = &call.origin {
            let mut identity = crate::session_history::MessageIdentity::new(None);
            identity
                .tool_origins
                .insert(call.id.clone(), origin.clone());
            message.history = Some(std::sync::Arc::new(identity));
        }
        call.phase = Phase::Complete;
        call.parent = None;
        self.updates.push_back(ToolUpdate::Completed {
            index,
            message,
            denial,
            input: call.input.clone(),
            context_action,
        });
    }

    pub(super) fn result(&self, index: usize) -> Option<&ConversationMessage> {
        self.calls.get(index).and_then(|call| call.result.as_ref())
    }

    pub(super) fn store_result(&mut self, index: usize, message: ConversationMessage) {
        self.calls[index].result = Some(message);
    }

    /// Preserve completed outputs, and answer each unfinished id exactly once.
    /// Dropping stage futures releases network and interaction waits; latched
    /// cancellation also stops blocking hook/tool workers after stream failure.
    pub(super) fn cancel(&mut self) {
        self.active.clear();
        for index in 0..self.calls.len() {
            let call = &mut self.calls[index];
            if call.phase != Phase::Complete {
                // The command may have finished while its post hook was still
                // pending. Retain its output when cancelling that hook.
                let output = call
                    .output
                    .take()
                    .unwrap_or_else(|| ToolOutput::text(interrupted_tool_output(&call.name)));
                self.complete(index, output, true, None);
            }
        }
    }

    pub(super) fn take_update(&mut self) -> Option<ToolUpdate> {
        self.updates.pop_front()
    }
    pub(super) fn context_action(&self) -> Option<ToolContextAction> {
        self.context_action
    }
    pub(super) fn into_results(mut self) -> Vec<ConversationMessage> {
        std::mem::take(&mut self.calls)
            .into_iter()
            .map(|call| call.result.expect("every tool id has a result"))
            .collect()
    }
}

impl<T> Drop for ToolScheduler<'_, T> {
    fn drop(&mut self) {
        if self.calls.iter().any(|call| call.phase != Phase::Complete) {
            self.abort.abort();
        }
    }
}

async fn run_hook(
    hooks: Arc<HookRunner>,
    event: HookEvent,
    name: String,
    input: String,
    output: Option<String>,
    abort: HookAbortSignal,
    progress: Option<HookProgressSink>,
) -> HookRunResult {
    if !hooks.has_tool_hooks(event) {
        return HookRunResult::allow(Vec::new());
    }
    let workspace = crate::WorkspaceRootHandoff::capture();
    tokio::task::spawn_blocking(move || {
        let _workspace = workspace.enter();
        let mut reporter = progress.map(SinkHookReporter);
        let reporter = reporter
            .as_mut()
            .map(|r| r as &mut dyn super::HookProgressReporter);
        match event {
            HookEvent::PreToolUse => {
                hooks.run_pre_tool_use_with_context(&name, &input, Some(&abort), reporter)
            }
            HookEvent::PostToolUse => hooks.run_post_tool_use_with_context(
                &name,
                &input,
                output.as_deref().unwrap_or_default(),
                false,
                Some(&abort),
                reporter,
            ),
            HookEvent::PostToolUseFailure => hooks.run_post_tool_use_failure_with_context(
                &name,
                &input,
                output.as_deref().unwrap_or_default(),
                Some(&abort),
                reporter,
            ),
        }
    })
    .await
    .unwrap_or_else(|error| HookRunResult::failed(format!("hook worker failed: {error}")))
}
