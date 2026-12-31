//! The sole engine↔renderer seam for the sudocode (`scode`) engine.
//!
//! # Why this crate exists
//!
//! One engine (the sudocode Rust runtime) historically grew 3–4 mutually
//! incompatible translation layers because there was **no single internal
//! event abstraction**: turn progress was derived independently by three code
//! paths from three different internal representations
//! (`api::StreamEvent`, `runtime::AssistantEvent`, `runtime::TurnSummary`),
//! and each external consumer bolted on its own decoder.
//!
//! This crate defines that single abstraction. [`EngineEvent`] (engine →
//! renderer) and [`EngineCommand`] (renderer → engine) are the **only** types
//! that cross the seam. The seam genuinely bisects sudocode into
//! `[engine core = producer] | [renderers = consumers]`:
//!
//! * The in-process REPL consumes [`EngineEvent`] directly (it is NOT an ACP
//!   client).
//! * `engine-acp` serializes the same enum to Zed's Agent-Client-Protocol for
//!   the one place a process boundary exists (moss, sudowork over stdio/ws).
//!
//! There is exactly one way across the boundary, so no future "weird
//! integration point" can grow beside it.
//!
//! # Invariants
//!
//! * `engine-events` depends on `runtime` ONLY to re-export the value types
//!   that ride inside the seam (see re-exports below). `runtime` must never
//!   depend back on `engine-events` (cycle).
//! * Every callback / field of the pre-seam interfaces maps to exactly one
//!   variant here — see the doc comment on each variant for its origin.

// Payload value types re-exported from `runtime` so renderers get every
// field of an `EngineEvent` / `EngineCommand` without ever naming `runtime`
// (or the lower `api`) directly. These are plain data — no behaviour crosses
// the seam.
pub use runtime::attention::{AttentionRequest, AttentionState, RequestPhase};
pub use runtime::background_tasks::{
    BackgroundTask, BackgroundTaskEvent, BackgroundTaskKind, BackgroundTaskStatus,
};
pub use runtime::compaction_scope::{CompactionDetail, CompactionPhase};
pub use runtime::session_interactions::{
    Interaction, InteractionReply, InteractionRequest, InteractionSnapshot, InteractionStatus,
};
pub use runtime::turn_input::{
    InputDelivery, InputEcho, InputSource, InputView, InteractionReceipt, TurnInput,
};
pub use runtime::{
    // Prompt-cache + auto-compaction telemetry (AssistantEvent::PromptCache,
    // TurnSummary::auto_compaction).
    AutoCompactionEvent,
    CompactionOutcome,
    CompactionProgress,
    CompactionReport,
    CompactionStatus,
    // The content-block vocabulary a renderer sends back in an
    // `EngineCommand::Prompt` (text, images, …).
    ContentBlock,
    // Structured live plugin-hook progress (PreToolUse / PostToolUse /
    // PostToolUseFailure lifecycle). The renderer formats it — no ANSI crosses.
    HookProgressEvent,
    PermissionMode,
    PermissionPromptDecision,
    // Permission channel payloads (was `runtime::PermissionPrompter`).
    PermissionRequest,
    PromptCacheEvent,
    // Question channel payloads (was `runtime::QuestionPrompter`); the field /
    // option / kind types are re-exported too so a renderer can fully
    // destructure a `QuestionRequest` without naming `runtime`.
    QuestionField,
    QuestionKind,
    QuestionOption,
    QuestionPresentation,
    QuestionPromptAnswer,
    QuestionPromptRequest,
    // What the HTTP transport is doing while it retries a failed request.
    RetryEvent,
    // Live sub-agent activity (text / thinking / tool calls / lifecycle of a
    // spawned agent), forwarded only when the renderer asked for it.
    SubagentEvent,
    SubagentIdentity,
    SubagentLifecycle,
    SubagentPhase,
    SubagentStreamRef,
    SubagentUpdate,
    // Incremental + cumulative token usage (AssistantEvent::Usage,
    // TurnSummary::{turn_usage,session_usage}).
    TokenUsage,
    // Structured live tool-execution progress (streaming bash output, MCP
    // progress notifications). The renderer formats it — no ANSI crosses.
    ToolProgressEvent,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundTaskAction {
    /// Subscribe to the current session tasks and subsequent changes.
    Watch,
    /// The user opened task details; retain the result more recently.
    Inspect {
        id: String,
    },
    Stop {
        id: String,
    },
}

/// Monotonic identifier correlating a [`EngineEvent::PermissionRequest`] /
/// [`EngineEvent::QuestionRequest`] emitted by the engine with the matching
/// [`EngineCommand::PermissionAnswer`] / [`EngineCommand::QuestionAnswer`]
/// sent back by the renderer.
///
/// The engine allocates ids; renderers echo them verbatim. Ids are unique
/// within a single engine session, including across cancelled turns.
pub use runtime::attention::RequestId;

pub use runtime::subagent_completion::{ContextRef, TaskCompletion};

/// Explicit input policy, independent of the frontend driving the session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageInputPolicy {
    /// Preserve native blocks and the runtime's image validation.
    #[default]
    Native,
    /// Allow engine-side description for unsupported or oversized images.
    DescribeUnsupported,
}

/// Optional identity and optimistic context check for a durable turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptContext {
    /// Transient, host-issued authorization, never derived from user input.
    pub host_managed_goal: Option<serde_json::Value>,
    pub trace_id: String,
    pub expected_context: Option<ContextRef>,
    pub image_policy: ImageInputPolicy,
    /// Explicitly scoped to this foreground prompt, never a session setting.
    pub managed_mcp: Option<runtime::managed_tools::Binding>,
    pub knowledge: Option<runtime::managed_tools::KnowledgeContext>,
    /// Inputs acknowledged only after the initial prompt has been persisted.
    pub inputs: Vec<TurnInput>,
}

/// When the transport may release an accepted input. A follow-up steered
/// into a running turn always transfers ownership at durable insertion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InputAck {
    #[default]
    Commit,
    /// Hold the initial delivery across failures until success or cancellation.
    TurnEnd,
}

/// Delivery control is independent of transport and never inferred from a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    /// Native commands wait in the same FIFO as model inputs.
    QueueCommand {
        client_id: String,
        command: QueuedCommand,
        delivery: InputDelivery,
    },
    /// Atomically claim the next native command and its idle lifecycle fence.
    TakeCommand {
        token: u64,
    },
    Submit {
        client_id: String,
        ack: InputAck,
        draft: Option<serde_json::Value>,
        input: TurnInput,
        delivery: InputDelivery,
        context: Option<Box<PromptContext>>,
    },
    Flush,
    FlushOrCancel,
    /// A second Esc can interrupt a tool for input already sent to it.
    /// ACP `flush_or_cancel` only cancels when no follow-up is pending.
    Escape,
    Recall,
    /// Recall editable text without discarding an ACP image attachment.
    RecallText,
    Snapshot,
    /// Check a specific engine admission after observing a queue change.
    /// This is an internal read. A wire client cannot assert consumption.
    ConfirmCommit {
        source: InputSource,
        client_id: String,
        id: u64,
    },
    /// Fence automatic turns while a host performs an idle lifecycle operation.
    AcquireLifecycle {
        token: u64,
        allow_inputs: bool,
        /// Reserve the next idle boundary without interrupting the current turn.
        after_turn: bool,
    },
    ReleaseLifecycle {
        token: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingInput {
    /// Owned by the current turn, including deliveries awaiting its outcome.
    pub active: bool,
    pub command: bool,
    pub id: u64,
    pub client_id: String,
    pub display: String,
    pub pasted: Vec<std::ops::Range<usize>>,
    pub source: InputSource,
    pub delivery: InputDelivery,
}

/// Track a delivery using its admission revision. An older projection can
/// lack the ID because the input hadn't arrived yet.
#[derive(Debug)]
pub struct InputAdmission {
    id: u64,
    revision: u64,
    source: InputSource,
    client_id: String,
}

impl InputAdmission {
    #[must_use]
    pub fn from_receipt(
        value: &serde_json::Value,
        source: InputSource,
        client_id: String,
    ) -> Option<Self> {
        Some(Self {
            id: value["id"].as_u64()?,
            revision: value["state"]["revision"].as_u64()?,
            source,
            client_id,
        })
    }

    /// A projection can wake the receiver. Only the engine can attest to
    /// the disposition of this particular admission.
    #[must_use]
    pub fn released_by(&self, state: &InputState) -> bool {
        state.revision >= self.revision && !state.pending.iter().any(|item| item.id == self.id)
    }

    #[must_use]
    pub fn confirmation(&self) -> InputAction {
        InputAction::ConfirmCommit {
            source: self.source,
            client_id: self.client_id.clone(),
            id: self.id,
        }
    }
}

/// Native command presentation handed back only after the engine grants ownership.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueuedCommand {
    pub text: String,
    pub display: String,
    pub pasted: Vec<std::ops::Range<usize>>,
}

/// Terminal action for the current queue. The engine rechecks it on Esc.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EscapeAction {
    /// No follow-up is pending.
    #[default]
    Cancel,
    /// Offer queued messages to the running turn or resume an idle queue.
    Flush,
    /// Interrupt the running tool and resume with the held messages.
    Interrupt,
}

/// Authoritative projection. Clients render this instead of scheduling inputs.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputState {
    pub revision: u64,
    pub active_turn_id: Option<u64>,
    pub running: bool,
    pub paused: bool,
    /// Local hint only. `TakeCommand` atomically rechecks ownership.
    #[serde(skip)]
    pub native_command_ready: bool,
    #[serde(skip)]
    pub escape: EscapeAction,
    pub pending: Vec<PendingInput>,
}

/// Build metadata used by session management reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagementContext {
    pub agent_version: String,
    pub git_sha: Option<String>,
    pub build_target: Option<String>,
}

/// Completion delivery uses the same command/event boundary as model turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionAction {
    Configure {
        tasks: bool,
        connected: bool,
    },
    CheckBinding {
        session_id: String,
        cwd: std::path::PathBuf,
    },
    Status,
    Replay {
        storage_ref: Option<String>,
        after: Option<String>,
        legacy: bool,
    },
    Suppress {
        storage_ref: String,
        trace: String,
    },
    Purge {
        storage_ref: String,
        cleanup_id: String,
    },
    Receipt {
        attempt: u64,
        receipt: CompletionReceipt,
    },
}

/// Transport facts only. The engine validates identity and advances receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionReceipt {
    Ack {
        completion_id: Option<String>,
        disposition: Option<String>,
        reason: Option<String>,
    },
    ProtocolRejected,
    Unavailable,
    Retry,
}

// Keep the existing engine seam names while sharing one protocol definition
// with local and remote runtime hosts. Neither host defines a second state enum.
pub use runtime::runtime_status::{
    ForegroundState as EngineState, InputReason, RuntimeAvailability, RuntimeObservation,
    RuntimePresence, RuntimeStatus,
};

/// Context meter derived from the runtime's actual request budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContextOccupancy {
    pub tokens: u32,
    pub window: u32,
    pub estimated: bool,
}

/// Immutable session projection captured before the next turn can take its
/// execution lock. Renderers never query live execution to paint a footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDisplay {
    pub session_id: String,
    pub model: String,
    pub effort_preference: Option<String>,
    pub effort_effective: Option<String>,
    pub permission_mode: PermissionMode,
    pub usage: runtime::UsageTracker,
    pub context: ContextOccupancy,
    pub estimated_tokens: usize,
    pub account: Option<String>,
    pub catalog: Option<runtime::model_discovery::ModelCatalog>,
    pub known_models: Vec<String>,
}

/// End-of-turn aggregate — absorbs `runtime::TurnSummary` minus the message
/// vectors (which are streamed incrementally as [`EngineEvent::TextDelta`],
/// [`EngineEvent::ToolResult`], and [`EngineEvent::PromptCache`] and so need
/// not be re-sent here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnComplete {
    /// Number of model round-trips (assistant iterations) in this turn.
    pub iterations: usize,
    /// Token usage summed across every assistant message in this turn.
    pub turn_usage: TokenUsage,
    /// Cumulative token usage for the whole session so far.
    pub session_usage: TokenUsage,
    /// `true` when the turn ended because it was cancelled
    /// ([`EngineCommand::Cancel`] / abort signal) rather than completing.
    pub cancelled: bool,
    /// Wire model id from the API response (the last iteration's
    /// `message_start`). Use this — not the configured model — for context
    /// window / capability lookups, because the configured model may be an
    /// alias like "auto".
    pub response_model: Option<String>,
    /// Auto-compaction applied during the turn, if any.
    pub auto_compaction: Option<AutoCompactionEvent>,
}

/// Ephemeral host interactions. The response goes only to its pending caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCall {
    Context,
    Skill(String),
    VaultApproval(String),
}

/// Engine → renderer. The sole outward type crossing the seam.
///
/// Every variant documents the pre-seam callback / field it subsumes so the
/// bisection is auditable: nothing reaches a renderer except through one of
/// these.
///
/// `Eq` is intentionally NOT derived: [`EngineEvent::ToolProgress`] carries
/// floating-point MCP progress values, and events are never used as hash keys
/// — `PartialEq` is all any consumer (tests included) needs.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    /// Durable pending requests are independent of the active turn's state.
    Interactions(InteractionSnapshot),
    /// A resolved interaction for a host that owns the session's input queue.
    /// Preserve its source receipt until the runtime commits the input.
    InteractionInput(TurnInput),
    InteractionError {
        message: String,
    },
    /// Resolve caller-owned context at execution time, including queued turns.
    HostContextRequest {
        id: RequestId,
        call: HostCall,
    },
    ManagedMcpRequest {
        id: RequestId,
        operation: runtime::managed_tools::Operation,
        params: serde_json::Value,
    },
    /// Only the projected summary reaches the renderer.
    ManagedMcpUpdate {
        id: String,
        summary: serde_json::Value,
    },
    InputState(InputState),
    /// New human input accepted once, in session admission order. Editors
    /// project recall history from this event; peer and task inputs omit it.
    PromptAccepted {
        text: String,
    },
    /// One request-derived projection for every frontend; no transcript parsing.
    Attention(std::sync::Arc<AttentionState>),
    /// On-demand directory result. This is a snapshot, not a liveness lease.
    AgentDirectory(Result<serde_json::Value, String>),
    /// Persisted into this turn, rather than merely accepted by its input channel.
    InputCommitted(InputView),
    /// Not consumed: return ownership to the submitting surface.
    InputDeferred(Vec<runtime::turn_input::TurnInput>),
    /// The engine retired this question/permission request after one answer or
    /// cancellation. All surfaces dismiss this ID; late answers have no effect.
    InteractionResolved {
        id: RequestId,
    },
    /// Return a decision's transient input lease to its durable journal. This
    /// is neither transcript commitment nor acknowledgement of the decision.
    InteractionDeliveryReturned(InteractionReceipt),
    CommandResult {
        id: u64,
        result: Result<serde_json::Value, String>,
    },
    CompletionRequest {
        attempt: u64,
        tasks: bool,
        payload: runtime::subagent_completion::TaskCompletion,
    },
    CompletionIdle,
    /// A new turn has begun. `label` is a short human description (e.g. the
    /// first line of the prompt) for progress display.
    TurnStarted {
        label: String,
        model: Option<String>,
        /// Initial input identities, including every item in a queued batch.
        inputs: Vec<u64>,
    },
    /// Snapshot for an input-driven frontend, captured at the turn boundary.
    SessionDisplay(Box<SessionDisplay>),
    /// Lifecycle transition. See [`EngineState`].
    State(EngineState),
    /// The host selected a different durable transcript. The engine/control
    /// handle remains the same; consumers update their identity projection.
    SessionChanged {
        session_id: String,
    },
    /// Wire model id resolved from the API response's `message_start`
    /// (was `AssistantEvent::Model`, previously only reaching `TurnSummary`).
    ModelResolved {
        wire_model: String,
    },
    /// A public content block opened. A thinking block can have an empty summary.
    ResponseBlockStarted {
        thinking: bool,
    },
    /// Incremental thinking/reasoning text (was
    /// `RuntimeObserver::on_thinking_delta`).
    ThinkingDelta {
        text: String,
    },
    /// Incremental assistant text (was `RuntimeObserver::on_text_delta`).
    TextDelta {
        text: String,
        origin: Option<runtime::managed_tools::Origin>,
    },
    /// Only checkpointed foreground model responses can confirm evidence.
    KnowledgeSegments(Vec<serde_json::Value>),
    /// End of one provider assistant message, before tool execution.
    MessageComplete,
    /// The model requested a tool call (was `RuntimeObserver::on_tool_use`).
    /// `input` is the raw JSON arguments string.
    ToolCall {
        id: String,
        name: String,
        input: String,
    },
    /// An authorized invocation acquired an execution slot. Input includes
    /// any hook rewrite; merely receiving `ToolCall` does not mean it is running.
    ToolStarted {
        id: String,
        name: String,
        input: String,
    },
    /// An invocation was denied by policy, a hook, or the renderer's answer.
    PermissionDenied {
        id: String,
        name: String,
        input: String,
        reason: String,
    },
    /// A tool finished (was `RuntimeObserver::on_tool_result`). `output` is the
    /// tool's textual result; `is_error` distinguishes failures.
    ToolResult {
        assistant_message_id: Option<String>,
        id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    /// Live progress from a still-running tool (streaming `bash` output, MCP
    /// progress notifications) — was the `emit_output`-gated terminal write in
    /// the CLI `ToolExecutor`'s progress callbacks. Structured; the renderer
    /// formats it.
    ToolProgress(ToolProgressEvent),
    /// Live progress from a running plugin hook (the `PreToolUse` / `PostToolUse` /
    /// `PostToolUseFailure` lifecycle) — was the build-time
    /// `CliHookProgressReporter` stderr sink in the REPL, now surfaced through
    /// the seam. Structured; the renderer formats it.
    HookProgress(HookProgressEvent),
    /// The HTTP transport is retrying a failed request (provider 429/5xx).
    /// Without it a backoff is indistinguishable from a slow model: seconds of
    /// nothing, repeatedly. Structured; the renderer formats it.
    Retry(RetryEvent),
    /// Incremental token usage for the in-flight assistant message (was
    /// `AssistantEvent::Usage`, previously only reaching `TurnSummary`).
    Usage(TokenUsage),
    /// Prompt-cache telemetry (was `AssistantEvent::PromptCache`).
    PromptCache(PromptCacheEvent),
    /// Automatic session compaction happened mid-turn.
    AutoCompaction(AutoCompactionEvent),
    /// Live context-maintenance lifecycle.
    Compaction(CompactionProgress),
    /// The engine needs the renderer to approve/deny a tool invocation (was
    /// the synchronous `PermissionPrompter::decide` callback). Emitting this
    /// moves the engine into [`EngineState::AwaitingInput`]; the renderer
    /// replies with [`EngineCommand::PermissionAnswer`] carrying the same
    /// [`RequestId`].
    PermissionRequest {
        id: RequestId,
        request: PermissionRequest,
    },
    /// The engine needs the renderer to answer a structured question (was the
    /// synchronous `QuestionPrompter::ask` callback / the non-standard
    /// `_scode/ask_user_question` ACP extension). Also enters
    /// [`EngineState::AwaitingInput`]; answered with
    /// [`EngineCommand::QuestionAnswer`].
    QuestionRequest {
        id: RequestId,
        request: QuestionPromptRequest,
    },
    /// The active model changed (in response to [`EngineCommand::SetModel`]).
    /// `available` lists the models the renderer may switch to.
    ModelChanged {
        model: String,
        available: Vec<String>,
    },
    /// The active permission mode changed (in response to
    /// [`EngineCommand::SetPermissionMode`]).
    PermissionModeChanged {
        mode: PermissionMode,
    },
    /// What a spawned sub-agent is doing. Always routed by the engine session;
    /// may arrive after the spawning turn ended.
    Subagent(SubagentEvent),
    /// A background child result qualified by the engine for parent delivery.
    /// Renderers enqueue the frozen notification; they do not infer readiness.
    SubagentCompletionReady(Box<SubagentLifecycle>),
    /// The durable parent transcript has committed at this revision.
    ContextCommitted(ContextRef),
    /// The prompt was rejected before a turn began; existing state is intact.
    PromptRejected {
        message: String,
        inputs: Vec<u64>,
    },
    /// A model turn failed with its runtime classification preserved.
    TurnFailed {
        message: String,
        context_window: bool,
    },
    /// Session-owned shells and child tasks, including updates while idle.
    BackgroundTask(BackgroundTaskEvent),
    BackgroundTaskError {
        id: String,
        message: String,
    },
    /// The turn finished (or was cancelled). Absorbs `runtime::TurnSummary`.
    TurnComplete(TurnComplete),
    /// A turn or command failed. `message` is renderer-facing text.
    Error {
        message: String,
    },
    /// Free-form informational text: slash-command output, a compaction
    /// notice, or a friendly (non-fatal) message.
    Notice {
        text: String,
    },
}

/// Control of durable requests; approval never changes the session's policy.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InteractionAction {
    Configure {
        enabled: bool,
        #[serde(default)]
        delivery: InteractionDeliveryOwner,
    },
    Snapshot,
    Result {
        interaction_id: String,
    },
    Reply {
        interaction_id: String,
        revision: u64,
        reply: InteractionReply,
    },
}

/// Exactly one existing input coordinator owns reply admission per attachment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionDeliveryOwner {
    #[default]
    Engine,
    Host,
}

/// Renderer → engine. The sole inward type crossing the seam.
///
/// Input was historically the worst source of "weird access points" — moss's
/// `control_request → set_model`, the `_scode/ask_user_question` round-trip,
/// each renderer's ad-hoc prompt path. They all collapse into these variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineCommand {
    /// Read a page of persisted conversation content on demand. This does not
    /// replay old prompts, approvals, or historical provider streaming chunks.
    HistoryPage {
        request_id: u64,
        session_id: String,
        offset: usize,
        revision: Option<String>,
    },
    /// Reissue only unanswered interactions from the engine's current request
    /// table. This is a view refresh, never a new tool or input admission.
    ReplayInteractions {
        request_id: Option<u64>,
    },
    /// Internal continuation for an approved host operation; never model input.
    ResumeDirectInteraction {
        receipt: InteractionReceipt,
    },
    Interactions {
        id: u64,
        action: InteractionAction,
    },
    /// Refresh navigation without running a model or blocking cancellation.
    RefreshAgents,
    /// Answer the matching host-context request. Failure forbids a stale turn.
    HostContextAnswer {
        id: RequestId,
        context: Result<String, String>,
    },
    ManagedMcpAnswer {
        id: RequestId,
        reply: Option<runtime::managed_tools::Reply>,
    },
    /// Read current runtime metadata without starting or interrupting a turn.
    /// The reply is a [`EngineEvent::CommandResult`] with this request ID.
    RuntimeStatus {
        request_id: u64,
    },
    /// Read the same outstanding-request projection emitted by `Attention`.
    Attention {
        request_id: u64,
    },
    Input {
        id: u64,
        action: InputAction,
    },
    /// Soft steering; never cancels a tool or adds interruption guidance.
    Steer {
        inputs: Vec<runtime::turn_input::TurnInput>,
    },
    CancelSubagent {
        request_id: u64,
        agent_id: String,
    },
    Management {
        line: String,
        context: Option<PromptContext>,
        build: ManagementContext,
    },
    Completion {
        id: Option<u64>,
        action: CompletionAction,
    },
    /// Start a turn with the given content blocks (was
    /// `run_turn_with_blocks`).
    Prompt {
        blocks: Vec<ContentBlock>,
        context: Option<PromptContext>,
        /// How the host already drew this prompt. Saved with it so a restored
        /// session draws it the same way; unlike `context.inputs`, it is
        /// not announced again.
        shown: Vec<InputEcho>,
    },
    /// Cancel the in-flight turn (was `abort_signal.abort()`).
    Cancel,
    /// Inspect or stop session-owned background work without interrupting a turn.
    BackgroundTask {
        action: BackgroundTaskAction,
    },
    /// Switch the active model; the engine replies with
    /// [`EngineEvent::ModelChanged`].
    SetModel {
        model: String,
    },
    /// Switch the active permission mode; the engine replies with
    /// [`EngineEvent::PermissionModeChanged`].
    SetPermissionMode {
        mode: PermissionMode,
    },
    /// Answer to a prior [`EngineEvent::PermissionRequest`] with a matching
    /// [`RequestId`].
    PermissionAnswer {
        id: RequestId,
        decision: PermissionPromptDecision,
    },
    /// Answer to a prior [`EngineEvent::QuestionRequest`] with a matching
    /// [`RequestId`]. A dismissed prompt is an error, never an empty answer.
    QuestionAnswer {
        id: RequestId,
        answers: Result<Vec<QuestionPromptAnswer>, String>,
    },
    /// Run one tool by name for the host, outside any turn, through the same
    /// hooks and permission policy a model's call passes. Nothing is written
    /// to the conversation. The engine replies with
    /// [`EngineEvent::CommandResult`]: `{"content", "isError"}` when the tool
    /// produced a result, `{"refused": reason}` when nothing ran, and an error
    /// when the call was admitted but its outcome is unknown.
    DirectTool {
        request_id: u64,
        name: String,
        input: String,
    },
    /// Run a slash command (`/model`, `/compact`, …); the engine replies with
    /// [`EngineEvent::Notice`] (or a more specific event).
    SlashCommand {
        line: String,
    },
    /// Tear down the session. No further events follow.
    Close,
}
