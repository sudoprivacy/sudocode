use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use crate::config::RuntimePermissionRuleConfig;

/// Permission level assigned to a tool invocation or runtime session.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum PermissionMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
    Prompt,
    Allow,
}

impl PermissionMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
            Self::Prompt => "prompt",
            Self::Allow => "allow",
        }
    }
}

/// Hook-provided override applied before standard permission evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionOverride {
    Allow,
    Deny,
    Ask,
}

/// Additional permission context supplied by hooks or higher-level orchestration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionContext {
    override_decision: Option<PermissionOverride>,
    override_reason: Option<String>,
}

impl PermissionContext {
    #[must_use]
    pub fn new(
        override_decision: Option<PermissionOverride>,
        override_reason: Option<String>,
    ) -> Self {
        Self {
            override_decision,
            override_reason,
        }
    }

    #[must_use]
    pub fn override_decision(&self) -> Option<PermissionOverride> {
        self.override_decision
    }

    #[must_use]
    pub fn override_reason(&self) -> Option<&str> {
        self.override_reason.as_deref()
    }
}

/// Full authorization request presented to a permission prompt.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PermissionRequest {
    pub tool_name: String,
    pub input: String,
    pub current_mode: PermissionMode,
    pub required_mode: PermissionMode,
    pub reason: Option<String>,
}

/// User-facing decision returned by a [`PermissionPrompter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionPromptDecision {
    Allow,
    Deny { reason: String },
}

/// An owned reply future lets a prompt wait without borrowing the dispatcher.
pub type PromptReply<T> = futures::future::BoxFuture<'static, T>;

/// One input owner per session, shared by permissions and questions across hosts.
/// Queueing a prompt never holds a tool or provider polling thread.
#[derive(Clone, Default)]
pub struct PromptQueue(std::sync::Arc<tokio::sync::Mutex<()>>);

impl PromptQueue {
    pub fn enqueue<T, F, R>(&self, request: F) -> PromptReply<T>
    where
        T: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
        R: std::future::Future<Output = T> + Send + 'static,
    {
        let queue = self.0.clone();
        Box::pin(async move {
            let _input = queue.lock_owned().await;
            request().await
        })
    }
}

/// Prompting interface used when policy requires interactive approval.
pub trait PermissionPrompter {
    /// Persist a request independently of the current model turn. Only the
    /// scheduler supplies the stable source, after hooks have prepared input.
    fn submit_permission(
        &mut self,
        _source: &str,
        _request: &PermissionRequest,
        _origin: crate::session_interactions::InteractionOrigin,
    ) -> Result<Option<crate::session_interactions::Interaction>, String> {
        Ok(None)
    }

    /// Session-owned approval gates run before authorization and again before
    /// execution. A host cannot bypass a pending plan by changing its mode.
    fn check_session_gate(
        &self,
        _tool_name: &str,
        _required_mode: PermissionMode,
    ) -> Result<(), String> {
        Ok(())
    }

    fn decide(&mut self, request: &PermissionRequest) -> PermissionPromptDecision;

    fn begin_decision(
        &mut self,
        request: &PermissionRequest,
    ) -> PromptReply<PermissionPromptDecision> {
        let decision = self.decide(request);
        Box::pin(std::future::ready(decision))
    }

    /// An owned route to the same approval surface for spawned workers.
    /// Hosts without an interactive route leave this absent; children then
    /// retain the normal denial when their policy requires approval.
    fn delegation_sink(&self) -> Option<PermissionPromptSink> {
        None
    }
}

/// A child can await its parent's approval without borrowing the parent turn
/// or granting itself a broader permission mode.
#[derive(Clone)]
pub struct PermissionPromptOrigin {
    agent: crate::SubagentIdentity,
    background: std::sync::Arc<std::sync::atomic::AtomicBool>,
    parent: Option<std::sync::Arc<Self>>,
}

impl PermissionPromptOrigin {
    /// Follow actual handoffs, including a synchronous descendant whose
    /// parent subsequently moved to the background.
    #[must_use]
    pub fn is_detached(&self) -> bool {
        self.background.load(std::sync::atomic::Ordering::Acquire)
            || self
                .parent
                .as_ref()
                .is_some_and(|parent| parent.is_detached())
    }

    #[must_use]
    pub fn identity(&self) -> crate::SubagentIdentity {
        let mut agent = self.agent.clone();
        agent.background = self.background.load(std::sync::atomic::Ordering::Acquire);
        agent
    }
}

#[derive(Clone)]
pub struct PermissionPromptSink {
    session: Option<std::sync::Arc<WorkerPromptRoute>>,
    activity: Option<std::sync::Arc<dyn Fn(bool) + Send + Sync>>,
    request: std::sync::Arc<
        dyn Fn(
                PermissionRequest,
                Option<PermissionPromptOrigin>,
            ) -> PromptReply<PermissionPromptDecision>
            + Send
            + Sync,
    >,
    origin: Option<PermissionPromptOrigin>,
    attention:
        std::sync::Arc<dyn Fn() -> std::sync::Arc<crate::attention::AttentionState> + Send + Sync>,
    changed: std::sync::Arc<dyn Fn() + Send + Sync>,
}

type WorkerRequest = dyn Fn(
        String,
        crate::session_interactions::InteractionRequest,
    ) -> PromptReply<crate::session_interactions::InteractionReply>
    + Send
    + Sync;
type SessionGate = dyn Fn(&str, PermissionMode) -> Result<(), String> + Send + Sync;

struct WorkerPromptRoute {
    request: Box<WorkerRequest>,
    gate: Box<SessionGate>,
}

struct WorkerPromptActivity(Option<std::sync::Arc<dyn Fn(bool) + Send + Sync>>);

impl Drop for WorkerPromptActivity {
    fn drop(&mut self) {
        if let Some(activity) = &self.0 {
            activity(false);
        }
    }
}

impl std::fmt::Debug for PermissionPromptSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PermissionPromptSink")
    }
}

impl PermissionPromptSink {
    #[must_use]
    pub fn new(
        request: impl Fn(
                PermissionRequest,
                Option<PermissionPromptOrigin>,
            ) -> PromptReply<PermissionPromptDecision>
            + Send
            + Sync
            + 'static,
        attention: impl Fn() -> std::sync::Arc<crate::attention::AttentionState> + Send + Sync + 'static,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            request: std::sync::Arc::new(request),
            session: None,
            activity: None,
            origin: None,
            attention: std::sync::Arc::new(attention),
            changed: std::sync::Arc::new(changed),
        }
    }

    /// Session-owned prompts keep the worker's execution in that worker. The
    /// parent can stop waiting for its result without cancelling the prompt.
    #[must_use]
    pub fn session_owned(
        mut self,
        request: impl Fn(
                String,
                crate::session_interactions::InteractionRequest,
            ) -> PromptReply<crate::session_interactions::InteractionReply>
            + Send
            + Sync
            + 'static,
        gate: impl Fn(&str, PermissionMode) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        self.session = Some(std::sync::Arc::new(WorkerPromptRoute {
            request: Box::new(request),
            gate: Box::new(gate),
        }));
        self
    }

    #[must_use]
    pub fn is_session_owned(&self) -> bool {
        self.session.is_some()
    }

    #[must_use]
    pub fn with_activity(mut self, activity: impl Fn(bool) + Send + Sync + 'static) -> Self {
        let parent = self.activity.take();
        self.activity = Some(std::sync::Arc::new(move |waiting| {
            activity(waiting);
            if let Some(parent) = &parent {
                parent(waiting);
            }
        }));
        self
    }

    fn begin_request(
        &self,
        request: crate::session_interactions::InteractionRequest,
    ) -> PromptReply<crate::session_interactions::InteractionReply> {
        let route = self.session.clone();
        let agent_id = self
            .origin
            .as_ref()
            .map(|origin| origin.identity().agent_id);
        let activity = self.activity.clone();
        Box::pin(async move {
            let (Some(route), Some(agent_id)) = (route, agent_id) else {
                return crate::session_interactions::InteractionReply::Cancelled {
                    reason: "worker has no session-owned human input route".into(),
                };
            };
            if let Some(activity) = &activity {
                activity(true);
            }
            let _activity = WorkerPromptActivity(activity);
            (route.request)(agent_id, request).await
        })
    }

    pub fn begin_question(
        &self,
        request: &QuestionPromptRequest,
    ) -> PromptReply<Result<Vec<QuestionPromptAnswer>, String>> {
        use crate::session_interactions::{InteractionReply, InteractionRequest};
        let reply = self.begin_request(InteractionRequest::Question(request.clone()));
        Box::pin(async move {
            match reply.await {
                InteractionReply::Answers { answers } => Ok(answers),
                InteractionReply::Cancelled { reason } => Err(reason),
                InteractionReply::Permission { .. } => {
                    Err("worker question received a permission reply".into())
                }
            }
        })
    }

    /// Identity comes from the spawning runtime, never from a message body.
    #[must_use]
    pub fn for_agent(&self, agent: crate::SubagentIdentity) -> Self {
        let background = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(agent.background));
        Self {
            request: self.request.clone(),
            session: self.session.clone(),
            activity: self.activity.clone(),
            origin: Some(PermissionPromptOrigin {
                agent,
                background,
                parent: self.origin.clone().map(std::sync::Arc::new),
            }),
            attention: self.attention.clone(),
            changed: self.changed.clone(),
        }
    }

    /// The spawning runtime calls this at its actual automatic handoff.
    /// Existing replies and future descendant replies share that ownership.
    pub fn detach(&self) {
        if let Some(origin) = &self.origin {
            if !origin
                .background
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                (self.changed)();
            }
        }
    }

    /// Read the same request owner used for approvals, without taking input.
    #[must_use]
    pub fn attention(&self) -> std::sync::Arc<crate::attention::AttentionState> {
        (self.attention)()
    }
}

impl PermissionPrompter for PermissionPromptSink {
    fn decide(&mut self, request: &PermissionRequest) -> PermissionPromptDecision {
        futures::executor::block_on(self.begin_decision(request))
    }

    fn begin_decision(
        &mut self,
        request: &PermissionRequest,
    ) -> PromptReply<PermissionPromptDecision> {
        use crate::session_interactions::{InteractionReply, InteractionRequest};
        if self.session.is_none() {
            return (self.request)(request.clone(), self.origin.clone());
        }
        let reply = self.begin_request(InteractionRequest::Permission(request.clone()));
        Box::pin(async move {
            match reply.await {
                InteractionReply::Permission { approved: true, .. } => {
                    PermissionPromptDecision::Allow
                }
                InteractionReply::Permission { reason, .. } => PermissionPromptDecision::Deny {
                    reason: reason.unwrap_or_else(|| "permission denied".into()),
                },
                InteractionReply::Cancelled { reason } => PermissionPromptDecision::Deny { reason },
                InteractionReply::Answers { .. } => PermissionPromptDecision::Deny {
                    reason: "worker permission received a question reply".into(),
                },
            }
        })
    }

    fn check_session_gate(&self, tool_name: &str, required: PermissionMode) -> Result<(), String> {
        match &self.session {
            Some(route) => (route.gate)(tool_name, required),
            None => Ok(()),
        }
    }

    fn delegation_sink(&self) -> Option<PermissionPromptSink> {
        Some(self.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub value: String,
    pub description: Option<String>,
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuestionField {
    pub id: String,
    pub prompt: String,
    pub kind: QuestionKind,
    pub required: bool,
    pub allow_custom_input: bool,
    pub custom_input_hint: Option<String>,
    pub options: Vec<QuestionOption>,
}

#[cfg(test)]
mod numbered_choice_tests {
    use super::{QuestionField, QuestionKind, QuestionOption};

    #[test]
    fn option_numbers_choose_options_in_the_order_given() {
        let field = QuestionField {
            id: "q".into(),
            prompt: "Pick".into(),
            kind: QuestionKind::MultiSelect,
            required: true,
            allow_custom_input: false,
            custom_input_hint: None,
            options: ["a", "b", "c"]
                .map(|value| QuestionOption {
                    label: value.to_uppercase(),
                    value: value.into(),
                    description: None,
                    recommended: false,
                })
                .into(),
        };
        let values = |answer: &str| {
            field.numbered_choices(answer).map(|chosen| {
                chosen
                    .iter()
                    .map(|option| option.value.as_str())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(values("3,1"), Some(vec!["c", "a"]));
        assert_eq!(values(" 2  3 "), Some(vec!["b", "c"]));
        assert_eq!(values("1,1,2"), Some(vec!["a", "b"]), "each option once");
        assert_eq!(values("1,4"), None, "every number must name an option");
        assert_eq!(values("a"), None);
        assert_eq!(values(""), None);
    }
}

impl QuestionField {
    /// The options a typed list of option numbers such as `1,3` or `1 3`
    /// chooses, in that order and each once; `None` unless every entry names
    /// an option.
    #[must_use]
    pub fn numbered_choices(&self, answer: &str) -> Option<Vec<&QuestionOption>> {
        let chosen = answer
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|part| !part.is_empty())
            .map(|part| {
                part.parse::<usize>()
                    .ok()
                    .and_then(|number| number.checked_sub(1))
                    .and_then(|index| self.options.get(index))
            })
            .collect::<Option<Vec<&QuestionOption>>>()?;
        let mut unique: Vec<&QuestionOption> = Vec::with_capacity(chosen.len());
        for option in chosen {
            if !unique.iter().any(|kept| std::ptr::eq(*kept, option)) {
                unique.push(option);
            }
        }
        (!unique.is_empty()).then_some(unique)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum QuestionKind {
    SingleSelect,
    MultiSelect,
    Text,
    Boolean,
}

impl QuestionKind {
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            QuestionKind::SingleSelect => "single_select",
            QuestionKind::MultiSelect => "multi_select",
            QuestionKind::Text => "text",
            QuestionKind::Boolean => "boolean",
        }
    }
}

impl std::str::FromStr for QuestionKind {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "single_select" => Ok(Self::SingleSelect),
            "multi_select" => Ok(Self::MultiSelect),
            "text" => Ok(Self::Text),
            "boolean" => Ok(Self::Boolean),
            _ => Err(format!("unknown question kind: {value}")),
        }
    }
}

/// Human-facing prompt content. Formatting is explicit; shell commands and
/// paths must never be guessed to be Markdown. Clones share the immutable source.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PromptText {
    Plain(std::sync::Arc<str>),
    Markdown(std::sync::Arc<str>),
}

impl PromptText {
    #[must_use]
    pub fn format_name(&self) -> &'static str {
        match self {
            Self::Plain(_) => "plain",
            Self::Markdown(_) => "markdown",
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Plain(text) | Self::Markdown(text) => text,
        }
    }

    /// Constant-time identity for derived presentation caches. An edited source
    /// gets a new allocation; rendering never mutates the source itself.
    #[must_use]
    pub fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Plain(a), Self::Plain(b)) | (Self::Markdown(a), Self::Markdown(b)) => {
                std::sync::Arc::ptr_eq(a, b)
            }
            _ => false,
        }
    }
}

impl From<String> for PromptText {
    fn from(text: String) -> Self {
        Self::Plain(text.into())
    }
}

impl From<&str> for PromptText {
    fn from(text: &str) -> Self {
        Self::Plain(text.into())
    }
}

/// Presentation intent carried through the existing question boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum QuestionPresentation {
    #[default]
    Question,
    PlanReview {
        plan_file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<goal::Revision>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuestionPromptRequest {
    pub presentation: QuestionPresentation,
    pub title: Option<String>,
    pub description: Option<PromptText>,
    pub fields: Vec<QuestionField>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuestionPromptAnswer {
    pub id: String,
    pub value: String,
    pub label: Option<String>,
}

impl QuestionPromptRequest {
    /// Validate the declared fields before an answer may consume a live request.
    /// Labels are presentation only; option identity is the declared value.
    #[must_use]
    pub fn accepts_answers(&self, answers: &[QuestionPromptAnswer]) -> bool {
        answers
            .iter()
            .all(|answer| self.fields.iter().any(|field| field.id == answer.id))
            && self.fields.iter().all(|field| {
                field.accepts_selection(answers.iter().filter(|answer| answer.id == field.id))
            })
    }
}

impl QuestionField {
    /// Multi-select returns one answer per distinct choice, all bearing this field's ID.
    pub fn accepts_selection<'a>(
        &self,
        answers: impl IntoIterator<Item = &'a QuestionPromptAnswer>,
    ) -> bool {
        let mut values = std::collections::HashSet::new();
        for answer in answers {
            if (self.kind != QuestionKind::MultiSelect && !values.is_empty())
                || !self.accepts_value(&answer.value)
                || !values.insert(answer.value.as_str())
            {
                return false;
            }
        }
        !self.required || !values.is_empty()
    }

    /// The same field contract governs local editing and engine admission.
    #[must_use]
    pub fn accepts_value(&self, value: &str) -> bool {
        if value.trim().is_empty() {
            return !self.required;
        }
        self.allow_custom_input
            || self.options.is_empty()
            || !matches!(
                self.kind,
                QuestionKind::SingleSelect | QuestionKind::MultiSelect | QuestionKind::Boolean
            )
            || self.options.iter().any(|option| option.value == value)
    }
}

pub trait QuestionPrompter: Send {
    /// A host with session-owned interactions can publish without borrowing a
    /// turn until the human answers. Legacy and noninteractive hosts return None.
    fn submit_question(
        &mut self,
        _source: &str,
        _request: &QuestionPromptRequest,
    ) -> Result<Option<crate::session_interactions::Interaction>, String> {
        Ok(None)
    }

    fn cancel_pending(&mut self) {}
    fn ask(&mut self, request: &QuestionPromptRequest)
        -> Result<Vec<QuestionPromptAnswer>, String>;

    fn begin_question(
        &mut self,
        request: &QuestionPromptRequest,
    ) -> PromptReply<Result<Vec<QuestionPromptAnswer>, String>> {
        let answer = self.ask(request);
        Box::pin(std::future::ready(answer))
    }
}

/// Final authorization result after evaluating static rules and prompts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionOutcome {
    Allow,
    Deny { reason: String },
}

pub(crate) enum ToolAuthorization {
    Decision(PermissionOutcome),
    Pending(Box<crate::session_interactions::Interaction>),
}

pub(crate) struct ToolApproval<'a> {
    pub source: Option<&'a str>,
    pub granted: Option<&'a PermissionRequest>,
    pub origin: crate::session_interactions::InteractionOrigin,
}

enum PermissionEvaluation {
    Allow,
    Deny { reason: String },
    Prompt(PermissionRequest),
}

impl PermissionEvaluation {
    fn prompt(
        tool_name: &str,
        input: &str,
        current_mode: PermissionMode,
        required_mode: PermissionMode,
        reason: Option<String>,
    ) -> Self {
        Self::Prompt(PermissionRequest {
            tool_name: tool_name.into(),
            input: input.into(),
            current_mode,
            required_mode,
            reason,
        })
    }
}

fn resolve_permission(
    request: &PermissionRequest,
    decision: Option<PermissionPromptDecision>,
) -> PermissionOutcome {
    match decision {
        Some(PermissionPromptDecision::Allow) => PermissionOutcome::Allow,
        Some(PermissionPromptDecision::Deny { reason }) => PermissionOutcome::Deny { reason },
        None => PermissionOutcome::Deny {
            reason: request.reason.clone().unwrap_or_else(|| {
                format!(
                    "tool '{}' requires approval to run while mode is {}",
                    request.tool_name,
                    request.current_mode.as_str()
                )
            }),
        },
    }
}

/// Delegation carries restrictions, never another session's approvals. A
/// scoped rule must still advertise the tool for other arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolDenials(Arc<[PermissionRule]>);

impl ToolDenials {
    #[must_use]
    pub fn from_config(config: &RuntimePermissionRuleConfig) -> Self {
        let mut rules: Vec<_> = config
            .deny()
            .iter()
            .map(|rule| PermissionRule::parse(rule))
            .collect();
        // A host can add whole tools without replacing a project's deny array
        // or persisting host policy in user-owned settings.
        if let Ok(names) = std::env::var("SUDOCODE_DENIED_TOOLS") {
            rules.extend(
                names
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PermissionRule::parse),
            );
        }
        for rule in &mut rules {
            rule.tool_name = crate::tool_names::canonicalize_tool_name(&rule.tool_name);
        }
        Self(rules.into())
    }

    #[must_use]
    pub fn excludes(&self, name: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let canonical = crate::tool_names::canonicalize_tool_name(name);
        self.0
            .iter()
            .any(|rule| rule.matcher == PermissionRuleMatcher::Any && rule.tool_name == canonical)
    }

    fn matching(&self, name: &str, input: &str) -> Option<&PermissionRule> {
        if self.0.is_empty() {
            return None;
        }
        PermissionPolicy::find_matching_rule(
            &self.0,
            &crate::tool_names::canonicalize_tool_name(name),
            input,
        )
    }
}

/// Evaluates permission mode requirements plus allow/deny/ask rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionPolicy {
    active_mode: PermissionMode,
    tool_requirements: BTreeMap<String, PermissionMode>,
    executor_review: Option<String>,
    allow_rules: Vec<PermissionRule>,
    memory_allow_rules: Vec<PermissionRule>,
    deny_rules: ToolDenials,
    ask_rules: Vec<PermissionRule>,
}

impl PermissionPolicy {
    #[must_use]
    pub fn new(active_mode: PermissionMode) -> Self {
        Self {
            active_mode,
            tool_requirements: BTreeMap::new(),
            executor_review: None,
            allow_rules: Vec::new(),
            memory_allow_rules: Vec::new(),
            deny_rules: ToolDenials::default(),
            ask_rules: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_tool_requirement(
        mut self,
        tool_name: impl Into<String>,
        required_mode: PermissionMode,
    ) -> Self {
        self.tool_requirements
            .insert(tool_name.into(), required_mode);
        self
    }

    /// The trusted executor will present its canonical, signed preview. Keep
    /// explicit deny/ask rules, hooks, plan restrictions and read-only mode.
    #[must_use]
    pub fn with_executor_review(mut self, name: &str) -> Self {
        self.executor_review = Some(name.to_owned());
        self
    }

    #[must_use]
    pub fn with_permission_rules(mut self, config: &RuntimePermissionRuleConfig) -> Self {
        self.allow_rules = config
            .allow()
            .iter()
            .map(|rule| PermissionRule::parse(rule))
            .collect();
        self.deny_rules = ToolDenials::from_config(config);
        self.ask_rules = config
            .ask()
            .iter()
            .map(|rule| PermissionRule::parse(rule))
            .collect();
        self
    }

    #[must_use]
    pub fn denials(&self) -> &ToolDenials {
        &self.deny_rules
    }

    #[must_use]
    pub fn with_denials(mut self, denials: ToolDenials) -> Self {
        self.deny_rules = denials;
        self
    }

    /// Apply a host capability restriction to both the session and its workers.
    #[must_use]
    pub fn deny_tool(mut self, name: &str) -> Self {
        if !self.deny_rules.excludes(name) {
            let mut rules = self.deny_rules.0.to_vec();
            rules.push(PermissionRule::parse(
                &crate::tool_names::canonicalize_tool_name(name),
            ));
            self.deny_rules = ToolDenials(rules.into());
        }
        self
    }

    /// Inject synthetic allow rules for the auto-memory directory.
    /// Writes to configured memory roots are auto-allowed regardless of
    /// permission mode (except `ReadOnly` and deny rules).
    #[must_use]
    pub fn with_memory_allow_rules(mut self, memory_dir: &std::path::Path) -> Self {
        let mut native = memory_dir.join("").to_string_lossy().into_owned();
        let portable = format!("{}/", memory_dir.to_string_lossy().trim_end_matches('/'));
        if native.is_empty() {
            native.clone_from(&portable);
        }
        for prefix in std::iter::once(&native).chain((native != portable).then_some(&portable)) {
            for tool in ["write_file", "edit_file"] {
                self.memory_allow_rules.push(PermissionRule {
                    raw: format!("{tool}({prefix}:*)"),
                    tool_name: tool.to_string(),
                    matcher: PermissionRuleMatcher::Prefix(prefix.clone()),
                });
            }
        }
        self
    }

    #[must_use]
    pub fn active_mode(&self) -> PermissionMode {
        self.active_mode
    }

    /// Change the active permission mode at runtime.
    pub fn set_active_mode(&mut self, mode: PermissionMode) {
        self.active_mode = mode;
    }

    /// The permission a tool needs, defaulting to the strictest when the tool
    /// is unknown.
    ///
    /// The table is keyed by SPEC name while `tool_name` is whatever the model
    /// spelled, so an unresolved CC spelling does not read as "unknown tool" —
    /// it reads as `DangerFullAccess`, and the call is refused under any mode
    /// short of full access. That is how a `--allowedTools <alias>` for a name
    /// that is no longer a spec of its own comes to dispatch nothing at all:
    /// the gate lets it through and the permission layer, one lookup later,
    /// silently requires more than the session had. Try the name as given
    /// first — a plugin may register a literal name that also happens to be an
    /// alias key — then the canonical tool it names.
    #[must_use]
    pub fn required_mode_for(&self, tool_name: &str) -> PermissionMode {
        self.tool_requirements
            .get(tool_name)
            .or_else(|| {
                self.tool_requirements
                    .get(&crate::tool_names::canonicalize_tool_name(tool_name))
            })
            .copied()
            .unwrap_or(PermissionMode::DangerFullAccess)
    }

    #[must_use]
    pub fn authorize(
        &self,
        tool_name: &str,
        input: &str,
        prompter: Option<&mut dyn PermissionPrompter>,
    ) -> PermissionOutcome {
        self.authorize_with_context(tool_name, input, &PermissionContext::default(), prompter)
    }

    #[must_use]
    pub fn authorize_with_context(
        &self,
        tool_name: &str,
        input: &str,
        context: &PermissionContext,
        prompter: Option<&mut dyn PermissionPrompter>,
    ) -> PermissionOutcome {
        match self.evaluate(tool_name, input, context) {
            PermissionEvaluation::Allow => PermissionOutcome::Allow,
            PermissionEvaluation::Deny { reason } => PermissionOutcome::Deny { reason },
            PermissionEvaluation::Prompt(request) => {
                resolve_permission(&request, prompter.map(|p| p.decide(&request)))
            }
        }
    }

    pub(crate) fn begin_authorization(
        &self,
        tool_name: &str,
        input: &str,
        context: &PermissionContext,
        approval: ToolApproval<'_>,
        prompter: Option<&mut dyn PermissionPrompter>,
    ) -> PromptReply<ToolAuthorization> {
        match self.evaluate(tool_name, input, context) {
            PermissionEvaluation::Allow => Box::pin(std::future::ready(
                ToolAuthorization::Decision(PermissionOutcome::Allow),
            )),
            PermissionEvaluation::Deny { reason } => Box::pin(std::future::ready(
                ToolAuthorization::Decision(PermissionOutcome::Deny { reason }),
            )),
            PermissionEvaluation::Prompt(request) => {
                if let Some(granted) = approval.granted {
                    let outcome = if granted == &request {
                        PermissionOutcome::Allow
                    } else {
                        PermissionOutcome::Deny { reason: "The tool, hooks or permission policy changed after approval; request a new decision.".into() }
                    };
                    return Box::pin(std::future::ready(ToolAuthorization::Decision(outcome)));
                }
                let mut prompter = prompter;
                if let (Some(source), Some(prompter)) = (approval.source, prompter.as_deref_mut()) {
                    match prompter.submit_permission(source, &request, approval.origin) {
                        Ok(Some(interaction)) => {
                            return Box::pin(std::future::ready(ToolAuthorization::Pending(
                                Box::new(interaction),
                            )))
                        }
                        Err(reason) => {
                            return Box::pin(std::future::ready(ToolAuthorization::Decision(
                                PermissionOutcome::Deny { reason },
                            )))
                        }
                        Ok(None) => {}
                    }
                }
                let reply = prompter.map(|p| p.begin_decision(&request));
                Box::pin(async move {
                    let decision = match reply {
                        Some(reply) => Some(reply.await),
                        None => None,
                    };
                    ToolAuthorization::Decision(resolve_permission(&request, decision))
                })
            }
        }
    }

    /// A managed tool cannot use interactive approval. An explicit local
    /// refusal or mandatory human review disallows automatic dispatch.
    pub(crate) fn blocks_automatic_tool(&self, name: &str, input: &str) -> bool {
        self.deny_rules.matching(name, input).is_some()
            || Self::find_matching_rule(&self.ask_rules, name, input).is_some()
    }

    #[allow(clippy::too_many_lines)]
    fn evaluate(
        &self,
        tool_name: &str,
        input: &str,
        context: &PermissionContext,
    ) -> PermissionEvaluation {
        if let Some(rule) = self.deny_rules.matching(tool_name, input) {
            return PermissionEvaluation::Deny {
                reason: format!(
                    "Permission to use {tool_name} has been denied by rule '{}'",
                    rule.raw
                ),
            };
        }

        let current_mode = self.active_mode();
        let required_mode = self.required_mode_for(tool_name);
        let executor_review = self.executor_review.as_deref() == Some(tool_name);
        if executor_review && current_mode == PermissionMode::ReadOnly {
            return PermissionEvaluation::Deny {
                reason: format!("{tool_name} requires write access"),
            };
        }
        let ask_rule = Self::find_matching_rule(&self.ask_rules, tool_name, input);
        let allow_rule =
            Self::find_matching_rule(&self.allow_rules, tool_name, input).or_else(|| {
                // Synthetic memory access must follow live mode switches; user rules
                // retain their explicit semantics and deny/ask still take precedence.
                if current_mode == PermissionMode::ReadOnly {
                    None
                } else {
                    Self::find_matching_rule(&self.memory_allow_rules, tool_name, input)
                }
            });

        match context.override_decision() {
            Some(PermissionOverride::Deny) => {
                return PermissionEvaluation::Deny {
                    reason: context.override_reason().map_or_else(
                        || format!("tool '{tool_name}' denied by hook"),
                        ToOwned::to_owned,
                    ),
                };
            }
            Some(PermissionOverride::Ask) => {
                let reason = context.override_reason().map_or_else(
                    || format!("tool '{tool_name}' requires approval due to hook guidance"),
                    ToOwned::to_owned,
                );
                return PermissionEvaluation::prompt(
                    tool_name,
                    input,
                    current_mode,
                    required_mode,
                    Some(reason),
                );
            }
            Some(PermissionOverride::Allow) => {
                if let Some(rule) = ask_rule {
                    let reason = format!(
                        "tool '{tool_name}' requires approval due to ask rule '{}'",
                        rule.raw
                    );
                    return PermissionEvaluation::prompt(
                        tool_name,
                        input,
                        current_mode,
                        required_mode,
                        Some(reason),
                    );
                }
                if allow_rule.is_some()
                    || current_mode == PermissionMode::Allow
                    || (current_mode != PermissionMode::Prompt && current_mode >= required_mode)
                {
                    return PermissionEvaluation::Allow;
                }
            }
            None => {}
        }

        if let Some(rule) = ask_rule {
            let reason = format!(
                "tool '{tool_name}' requires approval due to ask rule '{}'",
                rule.raw
            );
            return PermissionEvaluation::prompt(
                tool_name,
                input,
                current_mode,
                required_mode,
                Some(reason),
            );
        }

        if allow_rule.is_some()
            || current_mode == PermissionMode::Allow
            || (current_mode != PermissionMode::Prompt && current_mode >= required_mode)
        {
            return PermissionEvaluation::Allow;
        }

        if executor_review
            && matches!(
                current_mode,
                PermissionMode::Prompt | PermissionMode::WorkspaceWrite
            )
        {
            return PermissionEvaluation::Allow;
        }

        if current_mode == PermissionMode::Prompt
            || (current_mode == PermissionMode::WorkspaceWrite
                && required_mode == PermissionMode::DangerFullAccess)
        {
            let reason = Some(format!(
                "tool '{tool_name}' requires approval to escalate from {} to {}",
                current_mode.as_str(),
                required_mode.as_str()
            ));
            return PermissionEvaluation::prompt(
                tool_name,
                input,
                current_mode,
                required_mode,
                reason,
            );
        }

        PermissionEvaluation::Deny {
            reason: format!(
                "tool '{tool_name}' requires {} permission; current mode is {}",
                required_mode.as_str(),
                current_mode.as_str()
            ),
        }
    }

    fn find_matching_rule<'a>(
        rules: &'a [PermissionRule],
        tool_name: &str,
        input: &str,
    ) -> Option<&'a PermissionRule> {
        rules.iter().find(|rule| rule.matches(tool_name, input))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionRule {
    pub(crate) raw: String,
    pub(crate) tool_name: String,
    pub(crate) matcher: PermissionRuleMatcher,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PermissionRuleMatcher {
    Any,
    Exact(String),
    Prefix(String),
}

impl PermissionRule {
    fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        let open = find_first_unescaped(trimmed, '(');
        let close = find_last_unescaped(trimmed, ')');

        if let (Some(open), Some(close)) = (open, close) {
            if close == trimmed.len() - 1 && open < close {
                let tool_name = trimmed[..open].trim();
                let content = &trimmed[open + 1..close];
                if !tool_name.is_empty() {
                    let matcher = parse_rule_matcher(content);
                    return Self {
                        raw: trimmed.to_string(),
                        tool_name: tool_name.to_string(),
                        matcher,
                    };
                }
            }
        }

        Self {
            raw: trimmed.to_string(),
            tool_name: trimmed.to_string(),
            matcher: PermissionRuleMatcher::Any,
        }
    }

    fn matches(&self, tool_name: &str, input: &str) -> bool {
        if self.tool_name != tool_name {
            return false;
        }

        match &self.matcher {
            PermissionRuleMatcher::Any => true,
            PermissionRuleMatcher::Exact(expected) => {
                extract_permission_subject(input).is_some_and(|candidate| candidate == *expected)
            }
            PermissionRuleMatcher::Prefix(prefix) => extract_permission_subject(input)
                .is_some_and(|candidate| candidate.starts_with(prefix)),
        }
    }
}

fn parse_rule_matcher(content: &str) -> PermissionRuleMatcher {
    let unescaped = unescape_rule_content(content.trim());
    if unescaped.is_empty() || unescaped == "*" {
        PermissionRuleMatcher::Any
    } else if let Some(prefix) = unescaped.strip_suffix(":*") {
        PermissionRuleMatcher::Prefix(prefix.to_string())
    } else {
        PermissionRuleMatcher::Exact(unescaped)
    }
}

fn unescape_rule_content(content: &str) -> String {
    content
        .replace(r"\(", "(")
        .replace(r"\)", ")")
        .replace(r"\\", r"\")
}

fn find_first_unescaped(value: &str, needle: char) -> Option<usize> {
    let mut escaped = false;
    for (idx, ch) in value.char_indices() {
        if ch == '\\' {
            escaped = !escaped;
            continue;
        }
        if ch == needle && !escaped {
            return Some(idx);
        }
        escaped = false;
    }
    None
}

fn find_last_unescaped(value: &str, needle: char) -> Option<usize> {
    let chars = value.char_indices().collect::<Vec<_>>();
    for (pos, (idx, ch)) in chars.iter().enumerate().rev() {
        if *ch != needle {
            continue;
        }
        let mut backslashes = 0;
        for (_, prev) in chars[..pos].iter().rev() {
            if *prev == '\\' {
                backslashes += 1;
            } else {
                break;
            }
        }
        if backslashes % 2 == 0 {
            return Some(*idx);
        }
    }
    None
}

fn extract_permission_subject(input: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(input).ok();
    if let Some(Value::Object(object)) = parsed {
        for key in [
            "command",
            "path",
            "file_path",
            "filePath",
            "notebook_path",
            "notebookPath",
            "url",
            "pattern",
            "code",
            "message",
        ] {
            if let Some(value) = object.get(key).and_then(Value::as_str) {
                return Some(value.to_string());
            }
        }
    }

    (!input.trim().is_empty()).then(|| input.to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        PermissionContext, PermissionMode, PermissionOutcome, PermissionOverride, PermissionPolicy,
        PermissionPromptDecision, PermissionPrompter, PermissionRequest,
    };
    use crate::config::RuntimePermissionRuleConfig;

    struct RecordingPrompter {
        seen: Vec<PermissionRequest>,
        allow: bool,
    }

    impl PermissionPrompter for RecordingPrompter {
        fn decide(&mut self, request: &PermissionRequest) -> PermissionPromptDecision {
            self.seen.push(request.clone());
            if self.allow {
                PermissionPromptDecision::Allow
            } else {
                PermissionPromptDecision::Deny {
                    reason: "not now".to_string(),
                }
            }
        }
    }

    /// The requirement table is keyed by SPEC name; the model spells tools its
    /// own way. Resolving one against the other is not a nicety — an unmatched
    /// name falls through to `DangerFullAccess`, so a CC-spelled call is not
    /// "unknown", it is REFUSED under every mode below full access, and the
    /// refusal names a permission problem rather than a spelling one.
    #[test]
    fn cc_spelled_tools_resolve_to_their_canonical_requirement() {
        let policy = PermissionPolicy::new(PermissionMode::WorkspaceWrite)
            .with_tool_requirement("pid_status", PermissionMode::ReadOnly)
            .with_tool_requirement("send", PermissionMode::WorkspaceWrite)
            .with_tool_requirement("TodoWrite", PermissionMode::WorkspaceWrite);

        // TodoWrite is a write (whole-list replace of the to-do checklist).
        assert_eq!(
            policy.required_mode_for("TodoWrite"),
            PermissionMode::WorkspaceWrite,
            "`TodoWrite` should require WorkspaceWrite"
        );
        assert_eq!(
            policy.required_mode_for("pid_status"),
            PermissionMode::ReadOnly,
            "`pid_status` should be ReadOnly"
        );
        assert_eq!(
            policy.required_mode_for("SendMessage"),
            PermissionMode::WorkspaceWrite
        );
        // A genuinely unknown tool still gets the strictest default — the
        // fallback resolves spelling, it must not become a way in.
        assert_eq!(
            policy.required_mode_for("MadeUpTool"),
            PermissionMode::DangerFullAccess
        );
    }

    #[test]
    fn allows_tools_when_active_mode_meets_requirement() {
        let policy = PermissionPolicy::new(PermissionMode::WorkspaceWrite)
            .with_tool_requirement("read_file", PermissionMode::ReadOnly)
            .with_tool_requirement("write_file", PermissionMode::WorkspaceWrite);

        assert_eq!(
            policy.authorize("read_file", "{}", None),
            PermissionOutcome::Allow
        );
        assert_eq!(
            policy.authorize("write_file", "{}", None),
            PermissionOutcome::Allow
        );
    }

    #[test]
    fn denies_read_only_escalations_without_prompt() {
        let policy = PermissionPolicy::new(PermissionMode::ReadOnly)
            .with_tool_requirement("write_file", PermissionMode::WorkspaceWrite)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess);

        assert!(matches!(
            policy.authorize("write_file", "{}", None),
            PermissionOutcome::Deny { reason } if reason.contains("requires workspace-write permission")
        ));
        assert!(matches!(
            policy.authorize("bash", "{}", None),
            PermissionOutcome::Deny { reason } if reason.contains("requires danger-full-access permission")
        ));
    }

    #[test]
    fn prompt_mode_requires_a_decision_at_every_tool_level() {
        for required in [
            PermissionMode::ReadOnly,
            PermissionMode::WorkspaceWrite,
            PermissionMode::DangerFullAccess,
        ] {
            let policy = PermissionPolicy::new(PermissionMode::Prompt)
                .with_tool_requirement("test_tool", required);
            for hook in [None, Some(PermissionOverride::Allow)] {
                let context = PermissionContext::new(hook, None);
                for allow in [true, false] {
                    let mut prompter = RecordingPrompter {
                        seen: Vec::new(),
                        allow,
                    };
                    let outcome = policy.authorize_with_context(
                        "test_tool",
                        "{}",
                        &context,
                        Some(&mut prompter),
                    );
                    assert_eq!(prompter.seen.len(), 1, "{required:?}, hook={hook:?}");
                    assert_eq!(
                        outcome,
                        if allow {
                            PermissionOutcome::Allow
                        } else {
                            PermissionOutcome::Deny {
                                reason: "not now".into(),
                            }
                        }
                    );
                }
                assert!(
                    matches!(
                        policy.authorize_with_context("test_tool", "{}", &context, None),
                        PermissionOutcome::Deny { .. }
                    ),
                    "missing approver must fail closed"
                );
            }
        }
    }

    #[test]
    fn prompts_for_workspace_write_to_danger_full_access_escalation() {
        let policy = PermissionPolicy::new(PermissionMode::WorkspaceWrite)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess);
        let mut prompter = RecordingPrompter {
            seen: Vec::new(),
            allow: true,
        };

        let outcome = policy.authorize("bash", "echo hi", Some(&mut prompter));

        assert_eq!(outcome, PermissionOutcome::Allow);
        assert_eq!(prompter.seen.len(), 1);
        assert_eq!(prompter.seen[0].tool_name, "bash");
        assert_eq!(
            prompter.seen[0].current_mode,
            PermissionMode::WorkspaceWrite
        );
        assert_eq!(
            prompter.seen[0].required_mode,
            PermissionMode::DangerFullAccess
        );
    }

    #[test]
    fn honors_prompt_rejection_reason() {
        let policy = PermissionPolicy::new(PermissionMode::WorkspaceWrite)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess);
        let mut prompter = RecordingPrompter {
            seen: Vec::new(),
            allow: false,
        };

        assert!(matches!(
            policy.authorize("bash", "echo hi", Some(&mut prompter)),
            PermissionOutcome::Deny { reason } if reason == "not now"
        ));
    }

    #[test]
    fn applies_rule_based_denials_and_allows() {
        let rules = RuntimePermissionRuleConfig::new(
            vec!["bash(git:*)".to_string()],
            vec!["bash(rm -rf:*)".to_string()],
            Vec::new(),
        );
        let policy = PermissionPolicy::new(PermissionMode::ReadOnly)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess)
            .with_permission_rules(&rules);

        assert_eq!(
            policy.authorize("bash", r#"{"command":"git status"}"#, None),
            PermissionOutcome::Allow
        );
        assert!(matches!(
            policy.authorize("bash", r#"{"command":"rm -rf /tmp/x"}"#, None),
            PermissionOutcome::Deny { reason } if reason.contains("denied by rule")
        ));
    }

    #[test]
    fn ask_rules_force_prompt_even_when_mode_allows() {
        let rules = RuntimePermissionRuleConfig::new(
            Vec::new(),
            Vec::new(),
            vec!["bash(git:*)".to_string()],
        );
        let policy = PermissionPolicy::new(PermissionMode::DangerFullAccess)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess)
            .with_permission_rules(&rules);
        let mut prompter = RecordingPrompter {
            seen: Vec::new(),
            allow: true,
        };

        let outcome = policy.authorize("bash", r#"{"command":"git status"}"#, Some(&mut prompter));

        assert_eq!(outcome, PermissionOutcome::Allow);
        assert_eq!(prompter.seen.len(), 1);
        assert!(prompter.seen[0]
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains("ask rule")));
    }

    #[test]
    fn hook_allow_still_respects_ask_rules() {
        let rules = RuntimePermissionRuleConfig::new(
            Vec::new(),
            Vec::new(),
            vec!["bash(git:*)".to_string()],
        );
        let policy = PermissionPolicy::new(PermissionMode::ReadOnly)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess)
            .with_permission_rules(&rules);
        let context = PermissionContext::new(
            Some(PermissionOverride::Allow),
            Some("hook approved".to_string()),
        );
        let mut prompter = RecordingPrompter {
            seen: Vec::new(),
            allow: true,
        };

        let outcome = policy.authorize_with_context(
            "bash",
            r#"{"command":"git status"}"#,
            &context,
            Some(&mut prompter),
        );

        assert_eq!(outcome, PermissionOutcome::Allow);
        assert_eq!(prompter.seen.len(), 1);
    }

    #[test]
    fn hook_deny_short_circuits_permission_flow() {
        let policy = PermissionPolicy::new(PermissionMode::DangerFullAccess)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess);
        let context = PermissionContext::new(
            Some(PermissionOverride::Deny),
            Some("blocked by hook".to_string()),
        );

        assert_eq!(
            policy.authorize_with_context("bash", "{}", &context, None),
            PermissionOutcome::Deny {
                reason: "blocked by hook".to_string(),
            }
        );
    }

    #[test]
    fn hook_ask_forces_prompt() {
        let policy = PermissionPolicy::new(PermissionMode::DangerFullAccess)
            .with_tool_requirement("bash", PermissionMode::DangerFullAccess);
        let context = PermissionContext::new(
            Some(PermissionOverride::Ask),
            Some("hook requested confirmation".to_string()),
        );
        let mut prompter = RecordingPrompter {
            seen: Vec::new(),
            allow: true,
        };

        let outcome = policy.authorize_with_context("bash", "{}", &context, Some(&mut prompter));

        assert_eq!(outcome, PermissionOutcome::Allow);
        assert_eq!(prompter.seen.len(), 1);
        assert_eq!(
            prompter.seen[0].reason.as_deref(),
            Some("hook requested confirmation")
        );
    }
}
