use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use api::{InputContentBlock, MessageRequest, MessageResponse, OutputContentBlock, Usage};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;

pub const SCENARIO_PREFIX: &str = "PARITY_SCENARIO:";

/// The recipient the `unified_send_roundtrip` scenario addresses.
///
/// Exported because a test that reads the inbox this scenario writes to has
/// to name the same agent, and two copies of that name drift into a test that
/// passes while watching the wrong stream.
pub const UNIFIED_SEND_RECIPIENT: &str = "team-lead";

/// The body that scenario sends.
///
/// It carries a scenario marker of its own because a `scode` receiving this
/// envelope turns it into a prompt: the REPL surfaces a peer message and runs
/// a turn on it. Without a marker the receiving side would ask its mock to
/// answer an unrecognised prompt, and the mock refuses those — so a two-agent
/// test would be asserting a screen while the receiver showed an API error.
///
/// Exported for the same reason as the recipient: the test that reads this
/// body must not carry a second copy of it.
/// The name a local sender gives itself.
///
/// Without nexus there is exactly one mailbox identity — the coordinator the
/// REPL polls as — and `Mailbox::poll` skips envelopes whose `from` is its own
/// id, so that a shared read/write stream does not echo. A local peer must
/// therefore say who it is via the `sender` field, which is what that field is
/// for. Over nexus the session identity answers instead and this is unused.
pub const LOCAL_PEER_SENDER: &str = "peer-bot";

/// Who the `cohost_reply` scenario answers.
///
/// A co-host agent runs inside the daemon, so nothing on the test side picks
/// its reply for it — the scenario is the only place that decides, and the
/// harness watching for that reply has to be watching the same name.
pub const COHOST_REPLY_TO: &str = "operator";

/// What it answers with. Distinctive enough that finding it cannot be chance.
pub const COHOST_REPLY_BODY: &str = "PONG from the co-host";

pub const UNIFIED_SEND_BODY: &str = "hello from unified send PARITY_SCENARIO:single_turn_text";
pub const DEFAULT_MODEL: &str = "claude-sonnet-4-6";
pub const PROSE_PREVIEW_DOC: &str = "ProseStart 中文 e\u{301} 💻 ordinary text with **bold words**, `inline code`, and a [link](https://example.com). More ordinary prose wraps across several rows while the input stays available. ProseDone.";

/// Canned compaction summary returned by the `LlmCompactionRoundtrip`
/// scenario. Follows the CC `<analysis>` + `<summary>` format that
/// `format_compact_summary` expects.
pub const CANNED_COMPACTION_SUMMARY: &str = "\
<analysis>
The user asked the assistant to investigate parity test coverage.
The assistant read several files and identified gaps in compact output tests.
</analysis>

<summary>
1. Primary Request and Intent:
   User requested investigation of parity test coverage for compact output.

2. Key Technical Concepts:
   - Mock Anthropic service for integration testing
   - LLM-based session compaction with CC-verbatim prompts
   - Piped stdin compact mode

3. Files and Code Sections:
   - rust/crates/runtime/src/compact.rs
     - Core compaction logic with CC prompt constants

4. Errors and fixes:
   - No errors encountered

5. Problem Solving:
   Identified that compact output integration tests existed but lacked LLM compaction coverage.

6. All user messages:
   - \"Investigate parity test coverage for compact output\"

7. Pending Tasks:
   - Add LLM compaction mock scenario
   - Add piped stdin compact test

8. Current Work:
   Adding mock compaction scenario to the parity test harness.

9. Optional Next Step:
   Run the new tests to verify the compaction roundtrip works end-to-end.
</summary>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub scenario: String,
    pub stream: bool,
    pub raw_body: String,
}

pub struct MockAnthropicService {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    model_catalog: Arc<Mutex<Option<Value>>>,
    shutdown: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<()>,
}

impl MockAnthropicService {
    pub async fn spawn() -> io::Result<Self> {
        Self::spawn_on("127.0.0.1:0").await
    }

    pub async fn spawn_on(bind_addr: &str) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let address = listener.local_addr()?;
        let requests = Arc::new(Mutex::new(Vec::new()));
        let model_catalog = Arc::new(Mutex::new(None));
        let catalog_state = Arc::clone(&model_catalog);
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel();
        let request_state = Arc::clone(&requests);

        let join_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((socket, _)) = accepted else {
                            break;
                        };
                        let request_state = Arc::clone(&request_state);
                        let catalog_state = Arc::clone(&catalog_state);
                        tokio::spawn(async move {
                            let _ = handle_connection(socket, request_state, catalog_state).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            base_url: format!("http://{address}"),
            requests,
            model_catalog,
            shutdown: Some(shutdown_tx),
            join_handle,
        })
    }

    #[must_use]
    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    /// Serve discovery separately from captured inference requests.
    pub async fn set_model_catalog(&self, catalog: Value) {
        *self.model_catalog.lock().await = Some(catalog);
    }

    pub async fn captured_requests(&self) -> Vec<CapturedRequest> {
        self.requests.lock().await.clone()
    }
}

impl Drop for MockAnthropicService {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.join_handle.abort();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    ProsePreview,
    StreamingText,
    SpinnerActivity,
    BashRenderFixture,
    TranscriptSpacing,
    ToolConcurrency,
    /// A `thinking` block streamed as several `thinking_delta`s (one of them
    /// spanning a newline, one splitting mid-word) followed by a `signature_delta`
    /// and then a normal text block. The only scenario that exercises the
    /// renderer's reasoning path, and the split deltas are the point: the CLI
    /// writes thinking through on every delta, so a bug that clears the line or
    /// drops the margin between deltas only shows up when they do not align
    /// with line boundaries.
    ThinkingThenText,
    TextThinkingTransitions,
    ReadFileRoundtrip,
    SkillReadRoundtrip,
    ImageReadRoundtrip,
    BrowserImageRoundtrip,
    WebSearchRoundtrip,
    GrepChunkAssembly,
    WriteFileAllowed,
    WriteFileDenied,
    MultiToolTurnRoundtrip,
    StepBudget,
    BashStdoutRoundtrip,
    BashCompactResults,
    BashInterruptLongRunning,
    BashPermissionPromptApproved,
    BashPermissionPromptDenied,
    PluginToolRoundtrip,
    McpToolRoundtrip,
    AutoCompactTriggered,
    TokenCostReporting,
    SingleTurnText,
    MultiTurnContext,
    EditFileRoundtrip,
    GlobSearchRoundtrip,
    GlobSearchExactName,
    WritePlanRoundtrip,
    WritePlanReview,
    PlanExecutionRoundtrip,
    QuestionMarkdownMany,
    TodoWriteRoundtrip,
    TodoWriteEmptyRoundtrip,
    TodoWriteLifecycleRoundtrip,
    SleepShortRoundtrip,
    MarkdownRenderingShowcase,
    UnicodeRenderingShowcase,
    SyntaxHighlightShowcase,
    CodexColorsShowcase,
    CodexDiffShowcase,
    SyntaxHighlightLimits,
    CodexBashShowcase,
    SleepOverMaxRoundtrip,
    ForkSubagentRecursionGuardRoundtrip,
    LlmCompactionRoundtrip,
    AskUserQuestionRoundtrip,
    AskUserQuestionTwoFields,
    /// Streaming request without a compaction summary in its history is
    /// rejected with Anthropic's real `input length and max_tokens exceed
    /// context limit` 400; once the history carries a summary the request is
    /// answered. Exercises the runtime's compact-and-retry on the overflow
    /// error a long session actually gets.
    ContextLimitThenText,
    /// First request answers with a `read_file` tool use whose reported
    /// context is far above the auto-compact threshold; the follow-up
    /// request (carrying the tool result) is answered with text that says
    /// whether a compaction summary was in its history.
    ToolLoopContextGrowth,
    /// `streaming_text`, answered after [`DELAYED_TEXT_LATENCY`]. Gives a
    /// test a window to cancel a request in flight — including an LLM
    /// compaction request, since compaction requests are classified by the
    /// markers of the messages being summarised.
    DelayedText,
    /// First request answers 429, the next succeeds — the only way to exercise
    /// the transport's retry loop, and therefore the retry indicator, without
    /// waiting on a real provider to rate-limit us.
    RetryThenSucceed,
    DeferredToolRoundtrip,
    UnifiedSendRoundtrip,
    UnifiedSendFromNamedPeer,
    CohostReply,
    CohostReadThenReply,
    CohostDelegate,
    /// Parent spawns one foreground `Agent` whose child repeats a tool until
    /// its step budget withdraws the tools, then answers with the child's text.
    SubagentStepBudgetParent,
    CohostShellPwd,
    DeferredMcpToolRoundtrip,
    /// Parent turn of the subagent-delegation roundtrip. The parent emits
    /// three `Agent` `tool_use` blocks (run synchronously) whose prompts each
    /// carry a `PARITY_SCENARIO:subagent_calc_child` marker plus one
    /// addition. Each spawned child inherits the parent's `base_url` (so its
    /// `/v1/messages` call reaches this same mock) and its first user message
    /// is exactly that prompt — so [`detect_scenario`] routes the child call
    /// to [`Scenario::SubagentCalcChild`]. Once all three `tool_result`s are
    /// back the parent answers with the aggregated JSON. This is the
    /// deterministic counterpart to the live `live_subagent_smoke_stdio`
    /// test: it pins the subagent-over-ACP wire contract without depending on
    /// a real model choosing to delegate.
    SubagentDelegationParent,
    /// A spawned child of [`Scenario::SubagentDelegationParent`]. Detected via
    /// the marker embedded in the child's prompt; replies with only the sum of
    /// the two addends in that prompt so the parent's `tool_result` carries a
    /// clean number (203 / 403 / 603).
    SubagentCalcChild,
    /// Sub-agent events contract: a parent that spawns ONE synchronous
    /// `Agent` whose child ([`Scenario::SubagentToolChild`]) makes a tool call,
    /// so the forwarded stream has text, a tool call and its result.
    SubagentEventsSync,
    /// Interactive preset workflow with file-derived evidence and completion push.
    SubagentWorkflow,
    /// Worker for the interactive workflow.
    SubagentWorkflowChild,
    /// Synchronous delegation that exceeds a one-second auto-background threshold.
    SubagentEventsSyncSlow,
    /// Two `Agent` calls in one message, both `run_in_background: true`: the
    /// children run in parallel and finish after the parent's turn ended.
    SubagentEventsBackground,
    /// One synchronous `Agent` of the custom type `nester`
    /// ([`Scenario::SubagentNestChild`]), which itself spawns a synchronous
    /// grandchild — one level of nesting.
    SubagentEventsNested,
    /// One background `Agent` whose child is [`Scenario::DelayedText`], slow
    /// enough to be cancelled from the client.
    SubagentEventsCancel,
    /// A child that calls `read_file` once (tool id `toolu_child_read` in
    /// every child — the namespacing must keep them apart), then answers.
    SubagentToolChild,
    /// A child that spawns one synchronous grandchild via `agent_spawn`, then
    /// answers.
    SubagentNestChild,
    /// [`Scenario::SubagentToolChild`], but every request is held for
    /// [`SUBAGENT_SLOW_CHILD_LATENCY`]: background children outlive the
    /// parent's turn and overlap each other.
    SubagentSlowChild,
    /// One background `Agent` whose child ([`Scenario::SubagentSleepChild`])
    /// is cancelled while its `bash` call is still running.
    SubagentEventsCancelTool,
    /// A child that runs `bash` with [`SUBAGENT_SLEEP_COMMAND`], then answers.
    SubagentSleepChild,
}

/// What [`Scenario::SubagentSleepChild`] runs: long enough that a test sees
/// the difference between an interrupted tool and one left to finish.
pub const SUBAGENT_SLEEP_COMMAND: &str = "sleep 30";

/// How long [`Scenario::SubagentSlowChild`] holds each request.
pub const SUBAGENT_SLOW_CHILD_LATENCY: Duration = Duration::from_millis(1500);

/// The tool use id every [`Scenario::SubagentToolChild`] reuses.
pub const SUBAGENT_CHILD_TOOL_ID: &str = "toolu_child_read";
/// The workspace-relative file a [`Scenario::SubagentToolChild`] reads (the
/// test seeds it, so the tool result is the same on every run).
pub const SUBAGENT_CHILD_READ_PATH: &str = "subagent-notes.txt";
/// What a [`Scenario::SubagentToolChild`] answers after its tool call.
pub const SUBAGENT_CHILD_ANSWER: &str = "child saw the workspace";

/// How long [`Scenario::DelayedText`] holds a request before answering.
pub const DELAYED_TEXT_LATENCY: Duration = Duration::from_secs(3);

impl Scenario {
    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "prose_preview" => Some(Self::ProsePreview),
            "streaming_text" => Some(Self::StreamingText),
            "spinner_activity" => Some(Self::SpinnerActivity),
            "bash_render_fixture" => Some(Self::BashRenderFixture),
            "tool_concurrency" => Some(Self::ToolConcurrency),
            "transcript_spacing" => Some(Self::TranscriptSpacing),
            "thinking_then_text" => Some(Self::ThinkingThenText),
            "text_thinking_transitions" => Some(Self::TextThinkingTransitions),
            "read_file_roundtrip" => Some(Self::ReadFileRoundtrip),
            "skill_read_roundtrip" => Some(Self::SkillReadRoundtrip),
            "image_read_roundtrip" => Some(Self::ImageReadRoundtrip),
            "browser_image_roundtrip" => Some(Self::BrowserImageRoundtrip),
            "web_search_roundtrip" => Some(Self::WebSearchRoundtrip),
            "grep_chunk_assembly" => Some(Self::GrepChunkAssembly),
            "write_file_allowed" => Some(Self::WriteFileAllowed),
            "write_file_denied" => Some(Self::WriteFileDenied),
            "multi_tool_turn_roundtrip" => Some(Self::MultiToolTurnRoundtrip),
            "bash_compact_results" => Some(Self::BashCompactResults),
            "step_budget" => Some(Self::StepBudget),
            "bash_stdout_roundtrip" => Some(Self::BashStdoutRoundtrip),
            "bash_interrupt_long_running" => Some(Self::BashInterruptLongRunning),
            "bash_permission_prompt_approved" => Some(Self::BashPermissionPromptApproved),
            "bash_permission_prompt_denied" => Some(Self::BashPermissionPromptDenied),
            "plugin_tool_roundtrip" => Some(Self::PluginToolRoundtrip),
            "mcp_tool_roundtrip" => Some(Self::McpToolRoundtrip),
            "auto_compact_triggered" => Some(Self::AutoCompactTriggered),
            "token_cost_reporting" => Some(Self::TokenCostReporting),
            "single_turn_text" => Some(Self::SingleTurnText),
            "multi_turn_context" => Some(Self::MultiTurnContext),
            "edit_file_roundtrip" => Some(Self::EditFileRoundtrip),
            "glob_search_roundtrip" => Some(Self::GlobSearchRoundtrip),
            "glob_search_exact_name" => Some(Self::GlobSearchExactName),
            "write_plan_roundtrip" => Some(Self::WritePlanRoundtrip),
            "write_plan_review" => Some(Self::WritePlanReview),
            "plan_execution_roundtrip" => Some(Self::PlanExecutionRoundtrip),
            "question_markdown_many" => Some(Self::QuestionMarkdownMany),
            "todo_write_roundtrip" => Some(Self::TodoWriteRoundtrip),
            "todo_write_empty_roundtrip" => Some(Self::TodoWriteEmptyRoundtrip),
            "todo_write_lifecycle_roundtrip" => Some(Self::TodoWriteLifecycleRoundtrip),
            "sleep_short_roundtrip" => Some(Self::SleepShortRoundtrip),
            "markdown_rendering_showcase" => Some(Self::MarkdownRenderingShowcase),
            "unicode_rendering_showcase" => Some(Self::UnicodeRenderingShowcase),
            "syntax_highlight_showcase" => Some(Self::SyntaxHighlightShowcase),
            "codex_colors_showcase" => Some(Self::CodexColorsShowcase),
            "codex_diff_showcase" => Some(Self::CodexDiffShowcase),
            "syntax_highlight_limits" => Some(Self::SyntaxHighlightLimits),
            "codex_bash_showcase" => Some(Self::CodexBashShowcase),
            "sleep_over_max_roundtrip" => Some(Self::SleepOverMaxRoundtrip),
            "fork_subagent_recursion_guard_roundtrip" => {
                Some(Self::ForkSubagentRecursionGuardRoundtrip)
            }
            "llm_compaction_roundtrip" => Some(Self::LlmCompactionRoundtrip),
            "delayed_text" => Some(Self::DelayedText),
            "context_limit_then_text" => Some(Self::ContextLimitThenText),
            "tool_loop_context_growth" => Some(Self::ToolLoopContextGrowth),
            "ask_user_question_roundtrip" => Some(Self::AskUserQuestionRoundtrip),
            "ask_user_question_two_fields" => Some(Self::AskUserQuestionTwoFields),
            "retry_then_succeed" => Some(Self::RetryThenSucceed),
            "deferred_tool_roundtrip" => Some(Self::DeferredToolRoundtrip),
            "unified_send_roundtrip" => Some(Self::UnifiedSendRoundtrip),
            "unified_send_from_named_peer" => Some(Self::UnifiedSendFromNamedPeer),
            "cohost_reply" => Some(Self::CohostReply),
            "cohost_read_then_reply" => Some(Self::CohostReadThenReply),
            "cohost_delegate" => Some(Self::CohostDelegate),
            "subagent_step_budget_parent" => Some(Self::SubagentStepBudgetParent),
            "cohost_shell_pwd" => Some(Self::CohostShellPwd),
            "deferred_mcp_tool_roundtrip" => Some(Self::DeferredMcpToolRoundtrip),
            "subagent_delegation_parent" => Some(Self::SubagentDelegationParent),
            "subagent_calc_child" => Some(Self::SubagentCalcChild),
            "subagent_workflow" => Some(Self::SubagentWorkflow),
            "subagent_workflow_child" => Some(Self::SubagentWorkflowChild),
            "subagent_events_sync" => Some(Self::SubagentEventsSync),
            "subagent_events_sync_slow" => Some(Self::SubagentEventsSyncSlow),
            "subagent_events_background" => Some(Self::SubagentEventsBackground),
            "subagent_events_nested" => Some(Self::SubagentEventsNested),
            "subagent_events_cancel" => Some(Self::SubagentEventsCancel),
            "subagent_tool_child" => Some(Self::SubagentToolChild),
            "subagent_nest_child" => Some(Self::SubagentNestChild),
            "subagent_slow_child" => Some(Self::SubagentSlowChild),
            "subagent_events_cancel_tool" => Some(Self::SubagentEventsCancelTool),
            "subagent_sleep_child" => Some(Self::SubagentSleepChild),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::ProsePreview => "prose_preview",
            Self::StreamingText => "streaming_text",
            Self::SpinnerActivity => "spinner_activity",
            Self::BashRenderFixture => "bash_render_fixture",
            Self::ToolConcurrency => "tool_concurrency",
            Self::TranscriptSpacing => "transcript_spacing",
            Self::ThinkingThenText => "thinking_then_text",
            Self::TextThinkingTransitions => "text_thinking_transitions",
            Self::ReadFileRoundtrip => "read_file_roundtrip",
            Self::SkillReadRoundtrip => "skill_read_roundtrip",
            Self::ImageReadRoundtrip => "image_read_roundtrip",
            Self::BrowserImageRoundtrip => "browser_image_roundtrip",
            Self::WebSearchRoundtrip => "web_search_roundtrip",
            Self::GrepChunkAssembly => "grep_chunk_assembly",
            Self::WriteFileAllowed => "write_file_allowed",
            Self::WriteFileDenied => "write_file_denied",
            Self::MultiToolTurnRoundtrip => "multi_tool_turn_roundtrip",
            Self::BashCompactResults => "bash_compact_results",
            Self::StepBudget => "step_budget",
            Self::BashStdoutRoundtrip => "bash_stdout_roundtrip",
            Self::BashInterruptLongRunning => "bash_interrupt_long_running",
            Self::BashPermissionPromptApproved => "bash_permission_prompt_approved",
            Self::BashPermissionPromptDenied => "bash_permission_prompt_denied",
            Self::PluginToolRoundtrip => "plugin_tool_roundtrip",
            Self::McpToolRoundtrip => "mcp_tool_roundtrip",
            Self::AutoCompactTriggered => "auto_compact_triggered",
            Self::TokenCostReporting => "token_cost_reporting",
            Self::SingleTurnText => "single_turn_text",
            Self::MultiTurnContext => "multi_turn_context",
            Self::EditFileRoundtrip => "edit_file_roundtrip",
            Self::GlobSearchRoundtrip => "glob_search_roundtrip",
            Self::GlobSearchExactName => "glob_search_exact_name",
            Self::WritePlanRoundtrip => "write_plan_roundtrip",
            Self::WritePlanReview => "write_plan_review",
            Self::PlanExecutionRoundtrip => "plan_execution_roundtrip",
            Self::QuestionMarkdownMany => "question_markdown_many",
            Self::TodoWriteRoundtrip => "todo_write_roundtrip",
            Self::TodoWriteEmptyRoundtrip => "todo_write_empty_roundtrip",
            Self::TodoWriteLifecycleRoundtrip => "todo_write_lifecycle_roundtrip",
            Self::SleepShortRoundtrip => "sleep_short_roundtrip",
            Self::MarkdownRenderingShowcase => "markdown_rendering_showcase",
            Self::UnicodeRenderingShowcase => "unicode_rendering_showcase",
            Self::SyntaxHighlightShowcase => "syntax_highlight_showcase",
            Self::CodexColorsShowcase => "codex_colors_showcase",
            Self::CodexDiffShowcase => "codex_diff_showcase",
            Self::SyntaxHighlightLimits => "syntax_highlight_limits",
            Self::CodexBashShowcase => "codex_bash_showcase",
            Self::SleepOverMaxRoundtrip => "sleep_over_max_roundtrip",
            Self::ForkSubagentRecursionGuardRoundtrip => "fork_subagent_recursion_guard_roundtrip",
            Self::LlmCompactionRoundtrip => "llm_compaction_roundtrip",
            Self::DelayedText => "delayed_text",
            Self::AskUserQuestionRoundtrip => "ask_user_question_roundtrip",
            Self::AskUserQuestionTwoFields => "ask_user_question_two_fields",
            Self::RetryThenSucceed => "retry_then_succeed",
            Self::ContextLimitThenText => "context_limit_then_text",
            Self::ToolLoopContextGrowth => "tool_loop_context_growth",
            Self::DeferredToolRoundtrip => "deferred_tool_roundtrip",
            Self::UnifiedSendRoundtrip => "unified_send_roundtrip",
            Self::UnifiedSendFromNamedPeer => "unified_send_from_named_peer",
            Self::CohostReply => "cohost_reply",
            Self::CohostReadThenReply => "cohost_read_then_reply",
            Self::CohostDelegate => "cohost_delegate",
            Self::SubagentStepBudgetParent => "subagent_step_budget_parent",
            Self::CohostShellPwd => "cohost_shell_pwd",
            Self::DeferredMcpToolRoundtrip => "deferred_mcp_tool_roundtrip",
            Self::SubagentDelegationParent => "subagent_delegation_parent",
            Self::SubagentCalcChild => "subagent_calc_child",
            Self::SubagentWorkflow => "subagent_workflow",
            Self::SubagentWorkflowChild => "subagent_workflow_child",
            Self::SubagentEventsSync => "subagent_events_sync",
            Self::SubagentEventsSyncSlow => "subagent_events_sync_slow",
            Self::SubagentEventsBackground => "subagent_events_background",
            Self::SubagentEventsNested => "subagent_events_nested",
            Self::SubagentEventsCancel => "subagent_events_cancel",
            Self::SubagentToolChild => "subagent_tool_child",
            Self::SubagentNestChild => "subagent_nest_child",
            Self::SubagentSlowChild => "subagent_slow_child",
            Self::SubagentEventsCancelTool => "subagent_events_cancel_tool",
            Self::SubagentSleepChild => "subagent_sleep_child",
        }
    }
}

const SSE_RESPONSE_HEADERS: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";

async fn handle_connection(
    mut socket: tokio::net::TcpStream,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    model_catalog: Arc<Mutex<Option<Value>>>,
) -> io::Result<()> {
    let (method, path, headers, raw_body) = read_http_request(&mut socket).await?;
    if method == "GET" && path.split('?').next() == Some("/v1/models") {
        let catalog = model_catalog.lock().await.clone();
        let (status, body) = catalog.map_or_else(
            || ("404 Not Found", "{}".to_string()),
            |catalog| ("200 OK", catalog.to_string()),
        );
        let response = http_response(status, "application/json", &body, &[]);
        socket.write_all(response.as_bytes()).await?;
        return Ok(());
    }
    // Normalize the "system" field: when it arrives as an array of content
    // blocks (from cache-control-aware clients), flatten it back into a plain
    // string so that `MessageRequest` deserialization succeeds.
    let normalized_body = normalize_system_field(&raw_body);
    let request: MessageRequest = serde_json::from_str(&normalized_body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    // Refuse a tool result that mixes tool definitions with other content,
    // exactly as the real API does.
    //
    // Without this the mock is more permissive than production in the one way
    // that mattered: scode appended a `tool_reference` block beside a
    // ToolSearch result's text, every request after a search 400'd live, and
    // both `pty_deferred_tools` and a unit test asserting that very shape
    // stayed green. A mock that accepts what the server rejects turns its
    // suites into evidence of nothing.
    if let Some(offending) = tool_result_mixing_definitions(&request) {
        let body = format!(
            r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"Tool definitions/code execution functions cannot be mixed with other content (tool_use_id {offending})"}}}}"#
        );
        let response = http_response("400 Bad Request", "application/json", &body, &[]);
        socket.write_all(response.as_bytes()).await?;
        return Ok(());
    }
    // Cache-safe compaction sends the full conversation with a compaction
    // prompt appended. Reject it with a proper HTTP 400 so the runtime
    // falls back to the standard compaction path.
    if is_cache_safe_compaction(&request) {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"mock: cache-safe compaction not supported"}}"#;
        let response = http_response("400 Bad Request", "application/json", body, &[]);
        socket.write_all(response.as_bytes()).await?;
        return Ok(());
    }
    let Some(scenario) = detect_scenario(&request) else {
        // A malformed fixture is a non-retryable request error, not a dropped
        // connection that makes clients spend minutes retrying transport I/O.
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"missing parity scenario"}}"#;
        let response = http_response("400 Bad Request", "application/json", body, &[]);
        socket.write_all(response.as_bytes()).await?;
        return Ok(());
    };

    let path_for_count = path.clone();
    requests.lock().await.push(CapturedRequest {
        method,
        path,
        headers,
        scenario: scenario.name().to_string(),
        stream: request.stream,
        raw_body,
    });

    if scenario == Scenario::ToolConcurrency
        && pending_concurrency_calls(&request).is_empty()
        && request.messages.iter().flat_map(|m| &m.content).any(|block| {
            matches!(block, InputContentBlock::Text { text } if text.contains("FAIL_AFTER_TOOLS"))
        })
    {
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"mock: parent failed after tool handoff"}}"#;
        socket
            .write_all(http_response("400 Bad Request", "application/json", body, &[]).as_bytes())
            .await?;
        return Ok(());
    }

    if scenario == Scenario::ToolConcurrency && request.stream {
        let calls = pending_concurrency_calls(&request);
        if calls.iter().any(|call| call.stream_wait_for.is_some()) {
            return stream_gated_concurrency(&mut socket, &request, scenario, &calls).await;
        }
    }
    if scenario == Scenario::ProsePreview && request.stream {
        return stream_prose_preview_response(&mut socket, &request).await;
    }
    if scenario == Scenario::SpinnerActivity && request.stream {
        socket.write_all(SSE_RESPONSE_HEADERS).await?;
        for (delay, chunk) in spinner_activity_stream() {
            tokio::time::sleep(delay).await;
            socket.write_all(chunk.as_bytes()).await?;
        }
        return Ok(());
    }
    if scenario == Scenario::DelayedText {
        tokio::time::sleep(DELAYED_TEXT_LATENCY).await;
    }
    if scenario == Scenario::SubagentSlowChild {
        if let Some(release) = subagent_release_path(&request) {
            // Let each actual child stream its tool call first. Only its final
            // answer waits for the client to observe both active children.
            if current_turn_tool_result(&request).is_some() {
                wait_for_fixture_release(&release).await?;
            }
        } else {
            tokio::time::sleep(SUBAGENT_SLOW_CHILD_LATENCY).await;
        }
    }
    // How many times this scenario has already been served AT THIS PATH, so a
    // scenario can answer differently on a retry. Per-path because a turn is
    // not one request: the Anthropic provider also asks `/v1/messages/count_tokens`
    // to refine its preflight, best-effort, and swallows the failure. Counting
    // scenario-wide would let that call absorb the answer meant for the turn.
    let attempt = requests
        .lock()
        .await
        .iter()
        .filter(|captured| captured.scenario == scenario.name() && captured.path == path_for_count)
        .count()
        .saturating_sub(1);
    let response = build_http_response(&request, scenario, attempt);
    socket.write_all(response.as_bytes()).await?;
    Ok(())
}

/// Stream events at the file gates defined by each concurrency fixture.
async fn stream_gated_concurrency(
    socket: &mut tokio::net::TcpStream,
    request: &MessageRequest,
    scenario: Scenario,
    calls: &[ConcurrencyCall],
) -> io::Result<()> {
    socket.write_all(SSE_RESPONSE_HEADERS).await?;
    let body = build_stream_body(request, scenario);
    let thinking_count = calls.first().map_or(0, |call| call.stream_thinking.len());
    let tool_offset = thinking_count + usize::from(concurrency_prelude(calls).is_some());
    let postlude_index = tool_offset + calls.len();
    let mut text_waited = false;
    for chunk in body.split_inclusive("\n\n") {
        socket.write_all(chunk.as_bytes()).await?;
        let event = chunk
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .and_then(|data| serde_json::from_str::<Value>(data).ok());
        let index = event
            .as_ref()
            .and_then(|event| event["index"].as_u64())
            .and_then(|index| usize::try_from(index).ok());
        let event_type = event.as_ref().and_then(|event| event["type"].as_str());
        let delta_type = event
            .as_ref()
            .and_then(|event| event["delta"]["type"].as_str());
        let call = index
            .and_then(|index| index.checked_sub(tool_offset))
            .and_then(|index| calls.get(index));
        let waiting_call = if event_type == Some("content_block_delta")
            && delta_type == Some("text_delta")
            && index == Some(postlude_index)
            && !text_waited
        {
            text_waited = true;
            calls
                .iter()
                .find(|call| !call.stream_text_chunks.is_empty())
        } else if index == Some(0)
            && thinking_count > 0
            && matches!(
                event_type,
                Some("content_block_start" | "content_block_stop")
            )
        {
            let boundary = if event_type == Some("content_block_start") {
                "thinking_start"
            } else {
                "thinking"
            };
            calls
                .first()
                .filter(|call| call.stream_pause_at == boundary)
        } else if event_type == Some("content_block_delta")
            && delta_type == Some("input_json_delta")
        {
            call.filter(|call| call.stream_pause_at == "arguments")
        } else if event_type == Some("content_block_stop") {
            call.filter(|call| {
                call.stream_pause_at == "tool_stop" && call.stream_text_chunks.is_empty()
            })
        } else {
            None
        };
        if let Some(call) = waiting_call {
            if let Some(path) = &call.stream_wait_for {
                std::fs::write(format!("{path}.ready"), "ready")?;
                wait_for_fixture_release(path).await?;
                if call.stream_fail_after {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// Optional backpressure for a finite stream whose consumer measures each input.
/// Every window contains real deltas; the consumer cannot merely hold the EOF.
struct ProseWindows {
    directory: PathBuf,
    count: usize,
    chunks: usize,
}

impl ProseWindows {
    fn from_control(control: &Value, chunks: usize) -> io::Result<Option<Self>> {
        let Some(path) = control["window_plan"].as_str() else {
            return Ok(None);
        };
        let path = Path::new(path);
        let plan: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        let count = plan["windows"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok());
        let count = count
            .filter(|&n| (2..=chunks).contains(&n))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "stream windows must each contain deltas",
                )
            })?;
        Ok(Some(Self {
            directory: path.parent().unwrap_or_else(|| Path::new(".")).to_owned(),
            count,
            chunks,
        }))
    }

    fn window(&self, chunk: usize) -> usize {
        chunk * self.count / self.chunks
    }

    async fn before_chunk(&self, chunk: usize) -> io::Result<()> {
        let window = self.window(chunk);
        if chunk == 0 || window != self.window(chunk - 1) {
            wait_for_fixture_release(self.directory.join(format!("permit-{window}"))).await?;
        }
        Ok(())
    }

    fn after_chunk(&self, chunk: usize) -> io::Result<()> {
        let window = self.window(chunk);
        if chunk + 1 == self.chunks || window != self.window(chunk + 1) {
            let sent = self.directory.join(format!("sent-{window}"));
            let stage = sent.with_extension("stage");
            std::fs::write(&stage, (chunk + 1).to_string())?;
            std::fs::rename(stage, sent)?;
        }
        Ok(())
    }
}

async fn stream_prose_preview_response(
    socket: &mut tokio::net::TcpStream,
    request: &MessageRequest,
) -> io::Result<()> {
    let control = prose_preview_control(request);
    prose_gate(
        &control,
        "request_ready",
        "request_release",
        "request received",
    )
    .await?;
    let document = control["document"].as_str().unwrap_or(PROSE_PREVIEW_DOC);
    let chunk_chars =
        usize::try_from(control["chunk_chars"].as_u64().unwrap_or(12).clamp(1, 1024)).unwrap_or(12);
    let delay = Duration::from_millis(control["delay_ms"].as_u64().unwrap_or(20));
    let chars: Vec<_> = document.chars().collect();
    let windows = ProseWindows::from_control(&control, chars.len().div_ceil(chunk_chars))?;
    socket.write_all(SSE_RESPONSE_HEADERS).await?;
    let template = final_text_sse("");
    let (prefix, rest) = template.split_once("event: content_block_delta").unwrap();
    let (_, suffix) = rest.split_once("event: content_block_stop").unwrap();
    socket.write_all(prefix.as_bytes()).await?;
    prose_gate(&control, "start_ready", "start_release", "stream connected").await?;
    for (index, chunk) in chars.chunks(chunk_chars).enumerate() {
        if let Some(windows) = &windows {
            windows.before_chunk(index).await?;
        }
        let mut delta = String::new();
        append_sse(
            &mut delta,
            "content_block_delta",
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": chunk.iter().collect::<String>()}
            }),
        );
        socket.write_all(delta.as_bytes()).await?;
        tokio::time::sleep(delay).await;
        if let Some(windows) = &windows {
            windows.after_chunk(index)?;
        }
    }
    prose_gate(&control, "ready", "release", "all deltas sent").await?;
    socket
        .write_all(format!("event: content_block_stop{suffix}").as_bytes())
        .await?;
    Ok(())
}

async fn prose_gate(control: &Value, ready: &str, release: &str, notice: &str) -> io::Result<()> {
    if let Some(path) = control[ready].as_str() {
        std::fs::write(path, notice)?;
    }
    if let Some(path) = control[release].as_str() {
        wait_for_fixture_release(path).await?;
    }
    Ok(())
}

async fn read_http_request(
    socket: &mut tokio::net::TcpStream,
) -> io::Result<(String, String, HashMap<String, String>, String)> {
    let mut buffer = Vec::new();
    let mut header_end = None;

    loop {
        let mut chunk = [0_u8; 1024];
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = find_header_end(&buffer) {
            header_end = Some(position);
            break;
        }
    }

    let header_end = header_end
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "missing http headers"))?;
    let (header_bytes, remaining) = buffer.split_at(header_end);
    let header_text = String::from_utf8(header_bytes.to_vec())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let mut lines = header_text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing method"))?
        .to_string();
    let path = request_parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing path"))?
        .to_string();

    let mut headers = HashMap::new();
    let mut content_length = 0_usize;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "malformed http header line")
        })?;
        let value = value.trim().to_string();
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.parse().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid content-length: {error}"),
                )
            })?;
        }
        headers.insert(name.to_ascii_lowercase(), value);
    }

    let mut body = remaining[4..].to_vec();
    while body.len() < content_length {
        let mut chunk = vec![0_u8; content_length - body.len()];
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }

    let body = String::from_utf8(body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    Ok((method, path, headers, body))
}

/// When the `system` field is an array of content blocks (e.g. cache-control
/// structured prompts), flatten it into a single concatenated string so that
/// `MessageRequest` deserialization (which expects `Option<String>`) succeeds.
fn normalize_system_field(raw_body: &str) -> String {
    let Ok(mut body) = serde_json::from_str::<Value>(raw_body) else {
        return raw_body.to_string();
    };
    if let Some(Value::Array(blocks)) = body.get("system") {
        let text = blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n");
        body["system"] = Value::String(text);
        serde_json::to_string(&body).unwrap_or_else(|_| raw_body.to_string())
    } else {
        raw_body.to_string()
    }
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

struct ConcurrencyCall {
    stream_wait_for: Option<String>,
    stream_fail_after: bool,
    stream_pause_at: String,
    stream_thinking: Vec<(String, String)>,
    stream_prelude: Option<String>,
    // These chunks follow the tool-use blocks; introductory text uses prelude.
    stream_text_chunks: Vec<String>,
    id: String,
    name: String,
    input: Value,
}

// The PTY fixture supplies the provider's batch, then drives actual tools.
// It controls arrival order without substituting a fake executor or clock.
fn pending_concurrency_calls(request: &MessageRequest) -> Vec<ConcurrencyCall> {
    // A completion can steer a partially admitted stream. Resume its remaining
    // actions instead of issuing the already completed tool IDs a second time.
    let completed = current_turn_blocks(request)
        .filter_map(|block| match block {
            InputContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    request
        .messages
        .iter()
        .rev()
        .flat_map(|m| m.content.iter().rev())
        .find_map(|block| {
            let InputContentBlock::Text { text } = block else {
                return None;
            };
            if let Some((_, path)) = text.split_once("TOOL_BATCH_FILE:") {
                let path = serde_json::Deserializer::from_str(path)
                    .into_iter::<String>()
                    .next()?
                    .ok()?;
                return serde_json::from_str(
                    &std::fs::read_to_string(path).expect("tool batch file"),
                )
                .ok();
            }
            let (_, batch) = text.split_once("TOOL_BATCH:")?;
            let value = serde_json::Deserializer::from_str(batch)
                .into_iter::<Value>()
                .next()?
                .ok()?;
            if let Some(path) = value.get("calls_path").and_then(Value::as_str) {
                Some(
                    serde_json::from_str::<Vec<Value>>(
                        &std::fs::read_to_string(path).expect("tool batch fixture file"),
                    )
                    .expect("tool batch fixture JSON"),
                )
            } else {
                serde_json::from_value::<Vec<Value>>(value).ok()
            }
        })
        .expect("tool_concurrency requires TOOL_BATCH JSON")
        .into_iter()
        .filter(|call| !completed.contains(call["id"].as_str().expect("call id")))
        .map(|call| ConcurrencyCall {
            stream_wait_for: call["stream_wait_for"].as_str().map(str::to_string),
            stream_fail_after: call["stream_fail_after"].as_bool().unwrap_or(false),
            stream_pause_at: call["stream_pause_at"]
                .as_str()
                .unwrap_or("tool_stop")
                .into(),
            stream_thinking: call["stream_thinking"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|block| {
                    (
                        block["thinking"].as_str().unwrap().into(),
                        block["signature"].as_str().unwrap().into(),
                    )
                })
                .collect(),
            // Normalize the earlier fixture spelling at the boundary.
            stream_prelude: call["stream_prelude"]
                .as_str()
                .or_else(|| call["stream_text_prelude"].as_str())
                .map(str::to_owned),
            // File-backed chunks keep response markers out of the echoed prompt.
            stream_text_chunks: call["stream_text_chunks_path"].as_str().map_or_else(
                || {
                    call["stream_text_chunks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|text| text.as_str().expect("stream text chunk").to_string())
                        .collect()
                },
                |path| {
                    serde_json::from_str(
                        &std::fs::read_to_string(path).expect("stream text chunks file"),
                    )
                    .expect("stream text chunks JSON")
                },
            ),
            id: call["id"].as_str().expect("call id").to_string(),
            name: call["name"].as_str().expect("call name").to_string(),
            input: call["input"].clone(),
        })
        .collect()
}

#[inline]
fn concurrency_prelude(calls: &[ConcurrencyCall]) -> Option<&str> {
    calls.iter().find_map(|call| call.stream_prelude.as_deref())
}

fn detect_scenario(request: &MessageRequest) -> Option<Scenario> {
    // Check messages for explicit PARITY_SCENARIO markers first.
    let from_marker = request.messages.iter().rev().find_map(|message| {
        message.content.iter().rev().find_map(|block| match block {
            InputContentBlock::Text { text } => text
                .split_whitespace()
                .find_map(|token| token.strip_prefix(SCENARIO_PREFIX))
                .and_then(Scenario::parse),
            _ => None,
        })
    });
    // Keep the deliberate cancellation delay; otherwise a checkpoint request
    // must not replay a task scenario from the history it is summarizing.
    if from_marker != Some(Scenario::DelayedText)
        && request
            .system
            .as_ref()
            .is_some_and(|system| system.contains("summarizing conversations"))
    {
        return Some(Scenario::LlmCompactionRoundtrip);
    }
    if from_marker.is_some() {
        return from_marker;
    }
    // A context reset deliberately drops the original user scenario marker.
    // Continue this fixture from its retained tool exchange, like a provider.
    if request.messages.iter().flat_map(|message| &message.content).any(|block| {
        matches!(block, InputContentBlock::ToolUse { id, .. } if id.starts_with("toolu_plan_execution_"))
    }) {
        return Some(Scenario::PlanExecutionRoundtrip);
    }

    None
}

/// Optional file-backed controls keep response text out of the echoed prompt.
async fn wait_for_fixture_release(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if path.exists() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "fixture was not released before its deadline",
        ))
    }
}

fn subagent_release_path(request: &MessageRequest) -> Option<String> {
    request.messages.iter().rev().find_map(|message| {
        message.content.iter().rev().find_map(|block| {
            let InputContentBlock::Text { text } = block else {
                return None;
            };
            let (_, value) = text.split_once("SUBAGENT_RELEASE:")?;
            serde_json::Deserializer::from_str(value)
                .into_iter::<String>()
                .next()?
                .ok()
        })
    })
}

fn prose_preview_control(request: &MessageRequest) -> Value {
    request
        .messages
        .iter()
        .rev()
        .flat_map(|message| message.content.iter().rev())
        .find_map(|block| {
            let InputContentBlock::Text { text } = block else {
                return None;
            };
            let (_, json) = text.split_once("PROSE_CONTROL:")?;
            let control = serde_json::Deserializer::from_str(json)
                .into_iter::<Value>()
                .next()?
                .ok()?;
            let path = control["path"].as_str()?;
            serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
        })
        .unwrap_or(Value::Null)
}

fn is_cache_safe_compaction(request: &MessageRequest) -> bool {
    let is_standard_compaction = request
        .system
        .as_ref()
        .is_some_and(|s| s.contains("summarizing conversations"));
    if is_standard_compaction {
        return false;
    }
    request.messages.last().is_some_and(|msg| {
        msg.content.iter().any(|block| match block {
            InputContentBlock::Text { text } => {
                text.contains("Create a concise checkpoint for continuing this coding task")
            }
            _ => false,
        })
    })
}

// Shell commands exercised by the PTY regression; each status must survive
// the real executor, transcript persistence, and the next provider request.
fn compact_bash_step(request: &MessageRequest) -> Option<(String, &'static str, Value)> {
    let completed = request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter(|block| {
            matches!(block, InputContentBlock::ToolResult { tool_use_id, .. }
            if tool_use_id.starts_with("compact_bash_"))
        })
        .count();
    let steps = [
        json!({"command":"printf 'compact stdout'"}),
        json!({"command":"printf 'failure detail' >&2; exit 7"}),
        json!({"command":"sleep 1", "timeout":10}),
        json!({"command":"sleep 1", "run_in_background":true}),
        // Git Bash on Windows represents termination as an exit code, rather
        // than the Unix signal status; exercise an explicit exit there.
        json!({"command":if cfg!(unix) { "kill -TERM $$" } else { "exit 143" }}),
        json!({"command":"awk 'BEGIN { for (i=0;i<4000;i++) print \"large output line\" }'"}),
        json!({"command":":"}),
        json!({"command":"printf 'diagnostic only' >&2"}),
    ];
    if completed == steps.len() {
        let output = request.messages.iter().rev().find_map(|message| {
            message.content.iter().find_map(|block| match block {
                InputContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == "compact_bash_5" => Some(flatten_tool_result_content(content)),
                _ => None,
            })
        })?;
        let output_id = output.split_once("id=\"")?.1.split_once('"')?.0;
        return Some((
            format!("compact_bash_{completed}"),
            "read_tool_output",
            json!({"id":output_id, "offset":60000, "limit":1000}),
        ));
    }
    steps
        .get(completed)
        .cloned()
        .map(|input| (format!("compact_bash_{completed}"), "bash", input))
}

// A resumed session must run the new task rather than reuse an earlier result.
fn current_turn_blocks(request: &MessageRequest) -> impl Iterator<Item = &InputContentBlock> {
    request
        .messages
        .iter()
        .rev()
        .flat_map(|message| {
            message
                .content
                .iter()
                .rev()
                .map(move |block| (message.role.as_str(), block))
        })
        .take_while(|(role, block)| {
            !(*role == "user"
                && matches!(block,
            InputContentBlock::Text { text, .. } if text.contains(SCENARIO_PREFIX)))
        })
        .map(|(_, block)| block)
}

fn current_turn_tool_result(request: &MessageRequest) -> Option<(String, bool)> {
    current_turn_blocks(request).find_map(|block| match block {
        InputContentBlock::ToolResult {
            content, is_error, ..
        } => Some((flatten_tool_result_content(content), *is_error)),
        _ => None,
    })
}

fn latest_tool_result(request: &MessageRequest) -> Option<(String, bool)> {
    request.messages.iter().rev().find_map(|message| {
        message.content.iter().rev().find_map(|block| match block {
            InputContentBlock::ToolResult {
                content, is_error, ..
            } => Some((flatten_tool_result_content(content), *is_error)),
            _ => None,
        })
    })
}

fn tool_results_by_name(request: &MessageRequest) -> HashMap<String, (String, bool)> {
    let mut tool_names_by_id = HashMap::new();
    for message in &request.messages {
        for block in &message.content {
            if let InputContentBlock::ToolUse { id, name, .. } = block {
                tool_names_by_id.insert(id.clone(), name.clone());
            }
        }
    }

    let mut results = HashMap::new();
    for message in request.messages.iter().rev() {
        for block in message.content.iter().rev() {
            if let InputContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } = block
            {
                let tool_name = tool_names_by_id
                    .get(tool_use_id)
                    .cloned()
                    .unwrap_or_else(|| tool_use_id.clone());
                results
                    .entry(tool_name)
                    .or_insert_with(|| (flatten_tool_result_content(content), *is_error));
            }
        }
    }
    results
}

/// Count assistant `tool_use` blocks for `name` across the whole request —
/// how many times a given tool has already been called this turn chain. Lets
/// a multi-step scenario branch on which call it is up to.
fn count_tool_uses_by_name(request: &MessageRequest, name: &str) -> usize {
    request
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter(|block| matches!(block, InputContentBlock::ToolUse { name: n, .. } if n == name))
        .count()
}

/// The `tool_use_id` of the first tool result that puts a `tool_reference`
/// block in the same content array as anything else, if any.
///
/// A content array may carry tool definitions or other content, never both —
/// see [`api::ToolResultContentBlock::ToolReference`].
fn tool_result_mixing_definitions(request: &MessageRequest) -> Option<String> {
    request
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|block| match block {
            InputContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } => {
                let definitions = content
                    .iter()
                    .filter(|b| matches!(b, api::ToolResultContentBlock::ToolReference { .. }))
                    .count();
                (definitions > 0 && definitions != content.len()).then(|| tool_use_id.clone())
            }
            _ => None,
        })
}

fn flatten_tool_result_content(content: &[api::ToolResultContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            api::ToolResultContentBlock::Text { text } => Some(text.clone()),
            api::ToolResultContentBlock::Json { value } => Some(value.to_string()),
            api::ToolResultContentBlock::ToolReference { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Collect the numeric results of every `Agent` `tool_result` in the request —
/// the `Scenario::SubagentDelegationParent` follow-up carries one per spawned
/// child. Each child answered with just a number (its addition sum), so the
/// `tool_result` content parses directly to an integer. Non-numeric or missing
/// results are skipped, so `len()` reflects how many children have returned a
/// clean answer.
fn subagent_calc_results(request: &MessageRequest) -> Vec<i64> {
    let mut agent_tool_ids = std::collections::HashSet::new();
    for message in &request.messages {
        for block in &message.content {
            if let InputContentBlock::ToolUse { id, name, .. } = block {
                if name == "Agent" {
                    agent_tool_ids.insert(id.clone());
                }
            }
        }
    }

    let mut sums = Vec::new();
    for message in &request.messages {
        for block in &message.content {
            if let InputContentBlock::ToolResult {
                tool_use_id,
                content,
                ..
            } = block
            {
                if !agent_tool_ids.contains(tool_use_id) {
                    continue;
                }
                let text = flatten_tool_result_content(content);
                if let Some(value) = first_integer_in(&text) {
                    sums.push(value);
                }
            }
        }
    }
    sums
}

/// One step of a sub-agent-events scenario: either the tool calls to make
/// now, or the final answer once their results are back. Shared by the
/// streaming and non-streaming responders so both say the same thing.
enum SubagentStep {
    Tools(Vec<(&'static str, &'static str, Value)>),
    Answer(String),
}

/// `description` doubles as the agent's name, and a spawn resumes the last
/// session of the same name — so every child here gets its own.
fn agent_call_input(
    description: &str,
    prompt: &str,
    subagent_type: &str,
    background: bool,
) -> Value {
    json!({
        "description": description,
        "subagent_type": subagent_type,
        "model": "claude-sonnet",
        "auth_mode": "api-key",
        "run_in_background": background,
        "prompt": prompt,
    })
}

/// Return actual tool evidence; a canned success marker cannot pass this workflow.
fn subagent_workflow_step(request: &MessageRequest, scenario: Scenario) -> SubagentStep {
    let last_text = request
        .messages
        .iter()
        .rev()
        .find_map(|message| {
            if message.role != "user" {
                return None;
            }
            let text = message
                .content
                .iter()
                .filter_map(|block| match block {
                    InputContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        })
        .unwrap_or_default();
    if last_text.contains("<task-notification>") {
        return SubagentStep::Answer(format!("Background result received: {last_text}"));
    }
    if last_text.contains("17 + 25") {
        return SubagentStep::Answer("42".into());
    }
    if last_text.contains("HOLD_PARENT") {
        if tool_results_by_name(request).contains_key("bash") {
            return SubagentStep::Answer("PARENT_WORK_FINISHED".into());
        }
        return SubagentStep::Tools(vec![(
            "workflow_parent_hold",
            "bash",
            json!({
                "command": "touch parent-ready; while [ ! -f parent-release ]; do sleep 0.2; done; echo PARENT_WORK_FINISHED"
            }),
        )]);
    }
    if scenario == Scenario::SubagentWorkflowChild {
        if let Some((result, _)) = latest_tool_result(request) {
            return SubagentStep::Answer(result);
        }
        return if last_text.contains("ci-ready") {
            SubagentStep::Tools(vec![(
                "workflow_child_tool",
                "bash",
                json!({
                    "command": "while [ ! -f ci-ready ]; do sleep 0.2; done; cat ci-result.txt"
                }),
            )])
        } else {
            SubagentStep::Tools(vec![(
                "workflow_child_tool",
                "read_file",
                json!({"path":"evidence.txt"}),
            )])
        };
    }
    if let Some((result, _)) = latest_tool_result(request) {
        if last_text.contains("COLLECT_RESULT")
            && !tool_results_by_name(request).contains_key("pid_output")
        {
            let manifest: Value = serde_json::from_str(&result).expect("spawn manifest");
            return SubagentStep::Tools(vec![(
                "workflow_collect",
                "pid_output",
                json!({"pid":manifest["agentId"], "block":true}),
            )]);
        }
        return SubagentStep::Answer(result);
    }
    let background = last_text.contains("run_in_background true");
    let verification = last_text.contains("ci-ready");
    let preset = if verification {
        "Verification"
    } else {
        "Explore"
    };
    let task = if verification {
        "wait for ci-ready and read ci-result.txt"
    } else {
        "read evidence.txt"
    };
    SubagentStep::Tools(vec![(
        "workflow_spawn",
        "agent_spawn",
        agent_call_input(
            "inspect fixture evidence",
            &format!("{SCENARIO_PREFIX}subagent_workflow_child {task}"),
            preset,
            background,
        ),
    )])
}

fn subagent_events_step(request: &MessageRequest, scenario: Scenario) -> SubagentStep {
    if matches!(
        scenario,
        Scenario::SubagentWorkflow | Scenario::SubagentWorkflowChild
    ) {
        return subagent_workflow_step(request, scenario);
    }
    if matches!(scenario, Scenario::CohostDelegate) {
        return cohost_delegate_step(request);
    }
    if matches!(scenario, Scenario::SubagentStepBudgetParent) {
        return subagent_step_budget_parent_step(request);
    }
    let done = current_turn_tool_result(request);
    let child = |marker: &str, rest: &str| format!("{SCENARIO_PREFIX}{marker} {rest}");
    let background_child =
        |rest: &str| with_subagent_release(request, child("subagent_slow_child", rest));
    match (scenario, done) {
        (Scenario::SubagentEventsSync | Scenario::SubagentEventsSyncSlow, None) => {
            subagent_sync_launch(scenario, child, subagent_model(request))
        }
        (Scenario::SubagentEventsBackground, None) => SubagentStep::Tools(vec![
            (
                "toolu_events_bg_1",
                "Agent",
                agent_call_input(
                    "background child one",
                    &background_child("first look"),
                    "general-purpose",
                    true,
                ),
            ),
            (
                "toolu_events_bg_2",
                "Agent",
                agent_call_input(
                    "background child two",
                    &background_child("second look"),
                    "general-purpose",
                    true,
                ),
            ),
        ]),
        (Scenario::SubagentEventsNested, None) => SubagentStep::Tools(vec![(
            "toolu_events_nest",
            "Agent",
            agent_call_input(
                "nesting child",
                &child("subagent_nest_child", "delegate once more"),
                "nester",
                false,
            ),
        )]),
        (Scenario::SubagentEventsCancel, None) => SubagentStep::Tools(vec![(
            "toolu_events_cancel",
            "Agent",
            agent_call_input(
                "slow child",
                &child("delayed_text", "take your time"),
                "general-purpose",
                true,
            ),
        )]),
        (Scenario::SubagentToolChild | Scenario::SubagentSlowChild, None) => {
            SubagentStep::Tools(vec![(
                SUBAGENT_CHILD_TOOL_ID,
                "read_file",
                json!({ "path": SUBAGENT_CHILD_READ_PATH }),
            )])
        }
        (Scenario::SubagentEventsCancelTool, None) => SubagentStep::Tools(vec![(
            "toolu_events_cancel_tool",
            "Agent",
            agent_call_input(
                "sleeping child",
                &child("subagent_sleep_child", "sleep a while"),
                "general-purpose",
                true,
            ),
        )]),
        (Scenario::SubagentSleepChild, None) => SubagentStep::Tools(vec![(
            "toolu_child_sleep",
            "bash",
            json!({ "command": SUBAGENT_SLEEP_COMMAND }),
        )]),
        (Scenario::SubagentNestChild, None) => SubagentStep::Tools(vec![(
            "toolu_nest_spawn",
            "agent_spawn",
            agent_call_input(
                "grandchild",
                &child("subagent_tool_child", "grandchild task"),
                "general-purpose",
                false,
            ),
        )]),
        (Scenario::SubagentToolChild | Scenario::SubagentSlowChild, Some(_)) => {
            SubagentStep::Answer(subagent_child_answer(request))
        }
        (scenario, Some(_)) => SubagentStep::Answer(format!("{} done", scenario.name())),
        (scenario, None) => SubagentStep::Answer(format!("{} has no plan", scenario.name())),
    }
}

fn subagent_child_answer(request: &MessageRequest) -> String {
    let empty_final = request.messages.iter().flat_map(|m| &m.content).any(|block| {
        matches!(block, InputContentBlock::Text { text } if text.contains("EMPTY_SUBAGENT_FINAL"))
    });
    if empty_final {
        String::new()
    } else {
        SUBAGENT_CHILD_ANSWER.to_string()
    }
}

/// The model a `SUBAGENT_MODEL:<name>` prompt token has the parent name for
/// its child, in place of the scenario's own.
fn subagent_model(request: &MessageRequest) -> Option<String> {
    request.messages.iter().rev().find_map(|message| {
        message.content.iter().rev().find_map(|block| match block {
            InputContentBlock::Text { text } => text
                .split_whitespace()
                .find_map(|token| token.strip_prefix("SUBAGENT_MODEL:"))
                .map(str::to_string),
            _ => None,
        })
    })
}

fn with_subagent_release(request: &MessageRequest, prompt: String) -> String {
    match subagent_release_path(request) {
        Some(path) => format!("{prompt} SUBAGENT_RELEASE:{}", json!(path)),
        None => prompt,
    }
}

fn subagent_step_budget_parent_step(request: &MessageRequest) -> SubagentStep {
    match tool_results_by_name(request).get("Agent") {
        Some((result, _)) => SubagentStep::Answer(format!("subagent returned: {result}")),
        None => SubagentStep::Tools(vec![(
            "toolu_step_budget_agent",
            "Agent",
            agent_call_input(
                "budgeted child",
                &format!(
                    "{SCENARIO_PREFIX}step_budget Repeatedly run echo step >> steps.txt. When the step budget is reached, summarize results and suggest next steps."
                ),
                "general-purpose",
                false,
            ),
        )]),
    }
}

fn cohost_delegate_step(request: &MessageRequest) -> SubagentStep {
    let results = tool_results_by_name(request);
    if results.contains_key("send") {
        SubagentStep::Answer("delegation delivered".to_string())
    } else if let Some((result, _)) = results.get("Agent") {
        SubagentStep::Tools(vec![(
            "toolu_delegate_reply",
            "send",
            json!({"to": COHOST_REPLY_TO, "message": result, "summary": "child result"}),
        )])
    } else {
        SubagentStep::Tools(vec![(
            "toolu_delegate",
            "Agent",
            json!({
                "description": "cohost calculation", "model": "inherit", "run_in_background": false,
                "prompt": "PARITY_SCENARIO:subagent_calc_child What is 101 + 102? Reply with ONLY the number."
            }),
        )])
    }
}

fn subagent_sync_launch(
    scenario: Scenario,
    child: impl FnOnce(&str, &str) -> String,
    model: Option<String>,
) -> SubagentStep {
    let mut input = agent_call_input(
        "sync child",
        &child(
            if scenario == Scenario::SubagentEventsSyncSlow {
                "subagent_slow_child"
            } else {
                "subagent_tool_child"
            },
            "list the workspace",
        ),
        "general-purpose",
        false,
    );
    if let Some(model) = model {
        input["model"] = json!(model);
    }
    SubagentStep::Tools(vec![("toolu_events_sync", "Agent", input)])
}

fn subagent_events_sse(request: &MessageRequest, scenario: Scenario) -> String {
    match subagent_events_step(request, scenario) {
        SubagentStep::Answer(text) => final_text_sse(&text),
        SubagentStep::Tools(calls) => {
            let inputs: Vec<String> = calls
                .iter()
                .map(|(_, _, input)| input.to_string())
                .collect();
            let chunks: Vec<[&str; 1]> = inputs.iter().map(|input| [input.as_str()]).collect();
            let uses: Vec<ToolUseSse<'_>> = calls
                .iter()
                .zip(&chunks)
                .map(|((tool_id, tool_name, _), chunk)| ToolUseSse {
                    tool_id,
                    tool_name,
                    partial_json_chunks: chunk,
                })
                .collect();
            tool_uses_sse(&uses)
        }
    }
}

fn subagent_events_response(request: &MessageRequest, scenario: Scenario) -> MessageResponse {
    let id = format!("msg_{}", scenario.name());
    match subagent_events_step(request, scenario) {
        SubagentStep::Answer(text) => text_message_response(&id, &text),
        SubagentStep::Tools(calls) => {
            let uses: Vec<ToolUseMessage<'_>> = calls
                .into_iter()
                .map(|(tool_id, tool_name, input)| ToolUseMessage {
                    tool_id,
                    tool_name,
                    input,
                })
                .collect();
            tool_message_response_many(&id, &uses)
        }
    }
}

/// Sum the two addends in a `SubagentCalcChild` prompt of the form
/// "What is <a> + <b>? Reply with ONLY the number." Falls back to 0 if the
/// expression can't be parsed (which would surface as a wrong assertion in
/// the test rather than a panic in the mock).
fn subagent_child_sum(request: &MessageRequest) -> i64 {
    let prompt = request
        .messages
        .iter()
        .find_map(|message| {
            message.content.iter().find_map(|block| match block {
                InputContentBlock::Text { text } if text.contains('+') => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default();

    // Grab the integers on either side of the first '+'.
    if let Some(plus) = prompt.find('+') {
        let left_val = last_integer_in(&prompt[..plus]);
        let right_val = first_integer_in(&prompt[plus + 1..]);
        if let (Some(a), Some(b)) = (left_val, right_val) {
            return a + b;
        }
    }
    0
}

/// First run of ASCII digits in `text`, parsed as an integer.
fn first_integer_in(text: &str) -> Option<i64> {
    let mut digits = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    digits.parse().ok()
}

/// Last run of ASCII digits in `text`, parsed as an integer.
fn last_integer_in(text: &str) -> Option<i64> {
    let mut digits = String::new();
    for ch in text.chars().rev() {
        if ch.is_ascii_digit() {
            digits.insert(0, ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    digits.parse().ok()
}

/// Text every compaction continuation message starts with (see
/// `runtime::compact::COMPACT_CONTINUATION_PREAMBLE`).
const COMPACTION_SUMMARY_MARKER: &str = "continued from a previous conversation";

/// Anthropic's verbatim rejection when `input + max_tokens` overflows the
/// window — the overflow a long agentic session sees first, well before
/// "prompt is too long".
const CONTEXT_LIMIT_ERROR_BODY: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 150000 + 64000 > 200000, decrease input length or `max_tokens` and try again"},"request_id":"req_context_limit_then_text"}"#;

fn history_carries_compaction_summary(request: &MessageRequest) -> bool {
    request.messages.iter().any(|message| {
        message.content.iter().any(|block| match block {
            InputContentBlock::Text { text } => text.contains(COMPACTION_SUMMARY_MARKER),
            _ => false,
        })
    })
}

#[allow(clippy::too_many_lines)]
fn build_http_response(request: &MessageRequest, scenario: Scenario, attempt: usize) -> String {
    if scenario == Scenario::RetryThenSucceed && attempt == 0 {
        return http_response(
            "429 Too Many Requests",
            "application/json",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#,
            &[("request-id", request_id_for(scenario))],
        );
    }
    if scenario == Scenario::ContextLimitThenText && !history_carries_compaction_summary(request) {
        return http_response(
            "400 Bad Request",
            "application/json",
            CONTEXT_LIMIT_ERROR_BODY,
            &[("request-id", request_id_for(scenario))],
        );
    }
    let response = if request.stream {
        let body = build_stream_body(request, scenario);
        return http_response(
            "200 OK",
            "text/event-stream",
            &body,
            &[("x-request-id", request_id_for(scenario))],
        );
    } else {
        build_message_response(request, scenario)
    };

    http_response(
        "200 OK",
        "application/json",
        &serde_json::to_string(&response).expect("message response should serialize"),
        &[("request-id", request_id_for(scenario))],
    )
}

#[allow(clippy::too_many_lines)]
fn read_roundtrip_input(scenario: Scenario) -> Value {
    let path = if scenario == Scenario::SkillReadRoundtrip {
        ".agents/skills/headless-probe/SKILL.md"
    } else {
        "fixture.txt"
    };
    json!({"path": path})
}

/// A complete document shared by rendering and approval-continuation PTYs.
pub const PLAN_REVIEW_MARKDOWN: &str = "# Review plan\n\n**Verify bold** and `src/main.rs`.\n\n1. Create `plan-executed.txt` containing `completed from approved plan`.\n2. Preserve 中文 and e\u{301}.\n\n```rust\nlet verified = true;\n```\n\n| Step | Result |\n| --- | --- |\n| Review | Ready |\n\n[Reference](https://example.com)";

fn plan_fixture_response(request: &MessageRequest, scenario: Scenario) -> MessageResponse {
    let results = tool_results_by_name(request);
    if scenario == Scenario::QuestionMarkdownMany {
        if results.contains_key("AskUserQuestion") {
            return text_message_response("msg_question_markdown_done", "Question answered.");
        }
        return tool_message_response(
            "msg_question_markdown",
            "toolu_question_markdown",
            "AskUserQuestion",
            json!({
                "title": "Markdown question", "description": PLAN_REVIEW_MARKDOWN,
                "questions": [{"id": "choice", "prompt": "Select an option", "kind": "single_select",
                    "options": (1..=12).map(|n| json!({"label": format!("Option {n}"), "value": n.to_string()})).collect::<Vec<_>>() }]
            }),
        );
    }
    if results.contains_key("write_file") {
        return text_message_response("msg_plan_execution_done", "Plan execution finished.");
    }
    if let Some((result, failed)) = results.get("write_plan") {
        if !failed && result.contains("The user APPROVED the plan") {
            return tool_message_response(
                "msg_plan_execution_write",
                "toolu_plan_execution_write",
                "write_file",
                json!({"path":"plan-executed.txt", "content":"completed from approved plan\n"}),
            );
        }
        return text_message_response("msg_plan_execution_draft", "Plan remains a draft.");
    }
    tool_message_response(
        "msg_plan_execution_review",
        "toolu_plan_execution_review",
        "write_plan",
        json!({
            "content": PLAN_REVIEW_MARKDOWN, "context":"Review context marker", "constraints":"Only write the approved artifact.",
            "acceptance":"The artifact contains the approved text."
        }),
    )
}

fn build_stream_body(request: &MessageRequest, scenario: Scenario) -> String {
    let render: fn(&MessageRequest, Scenario) -> String = match scenario {
        Scenario::PlanExecutionRoundtrip | Scenario::QuestionMarkdownMany => stream_plan_review,
        Scenario::ProsePreview => stream_prose_preview,
        Scenario::SpinnerActivity => stream_spinner_activity,
        Scenario::ToolConcurrency => stream_tool_concurrency,
        Scenario::TranscriptSpacing => stream_transcript_spacing,
        Scenario::BashRenderFixture => stream_bash_render_fixture,
        Scenario::StreamingText | Scenario::DelayedText | Scenario::RetryThenSucceed => stream_text,
        Scenario::MarkdownRenderingShowcase => stream_markdown_rendering_showcase,
        Scenario::UnicodeRenderingShowcase => stream_unicode_rendering_showcase,
        Scenario::SyntaxHighlightShowcase => stream_syntax_highlight_showcase,
        Scenario::CodexColorsShowcase => stream_codex_colors_showcase,
        Scenario::CodexBashShowcase => stream_codex_bash_showcase,
        Scenario::CodexDiffShowcase => stream_codex_diff_showcase,
        Scenario::SyntaxHighlightLimits => stream_syntax_highlight_limits,
        Scenario::ThinkingThenText => stream_thinking_then_text,
        Scenario::TextThinkingTransitions => stream_text_thinking_transitions,
        Scenario::WebSearchRoundtrip => stream_web_search_roundtrip,
        Scenario::BrowserImageRoundtrip => stream_browser_image_roundtrip,
        Scenario::ImageReadRoundtrip => stream_image_read_roundtrip,
        Scenario::ReadFileRoundtrip | Scenario::SkillReadRoundtrip => stream_file_read,
        Scenario::GrepChunkAssembly => stream_grep_chunk_assembly,
        Scenario::WriteFileAllowed => stream_write_file_allowed,
        Scenario::WriteFileDenied => stream_write_file_denied,
        Scenario::MultiToolTurnRoundtrip => stream_multi_tool_turn_roundtrip,
        Scenario::BashCompactResults => stream_bash_compact_results,
        Scenario::StepBudget => stream_step_budget,
        Scenario::BashStdoutRoundtrip => stream_bash_stdout_roundtrip,
        Scenario::BashInterruptLongRunning => stream_bash_interrupt_long_running,
        Scenario::BashPermissionPromptApproved => stream_bash_approval,
        Scenario::BashPermissionPromptDenied => stream_bash_denial,
        Scenario::PluginToolRoundtrip => stream_plugin_tool_roundtrip,
        Scenario::McpToolRoundtrip => stream_mcp_tool_roundtrip,
        Scenario::AutoCompactTriggered => stream_auto_compact_triggered,
        Scenario::ContextLimitThenText => stream_context_limit_then_text,
        Scenario::ToolLoopContextGrowth => stream_tool_loop_context_growth,
        Scenario::TokenCostReporting => stream_token_cost_reporting,
        Scenario::SingleTurnText => stream_single_turn_text,
        Scenario::MultiTurnContext => stream_multi_turn_context,
        Scenario::EditFileRoundtrip => stream_edit_file_roundtrip,
        Scenario::GlobSearchRoundtrip => stream_glob_search_roundtrip,
        Scenario::GlobSearchExactName => stream_glob_search_exact_name,
        Scenario::WritePlanRoundtrip | Scenario::WritePlanReview => stream_write_plan_roundtrip,
        Scenario::TodoWriteRoundtrip => stream_todo_write_roundtrip,
        Scenario::TodoWriteEmptyRoundtrip => stream_todo_write_empty_roundtrip,
        Scenario::TodoWriteLifecycleRoundtrip => stream_todo_write_lifecycle_roundtrip,
        Scenario::SleepShortRoundtrip => stream_sleep_short_roundtrip,
        Scenario::AskUserQuestionRoundtrip => stream_ask_user_question_roundtrip,
        Scenario::AskUserQuestionTwoFields => stream_ask_user_question_two_fields,
        Scenario::SleepOverMaxRoundtrip => stream_sleep_over_max_roundtrip,
        Scenario::ForkSubagentRecursionGuardRoundtrip => stream_fork_guard,
        Scenario::LlmCompactionRoundtrip => stream_llm_compaction_roundtrip,
        Scenario::DeferredToolRoundtrip => stream_deferred_tool_roundtrip,
        Scenario::UnifiedSendRoundtrip => stream_unified_send_roundtrip,
        Scenario::CohostReply => stream_cohost_reply,
        Scenario::CohostShellPwd => stream_cohost_shell_pwd,
        Scenario::CohostReadThenReply => stream_cohost_read_then_reply,
        Scenario::UnifiedSendFromNamedPeer => stream_unified_send_from_named_peer,
        Scenario::DeferredMcpToolRoundtrip => stream_deferred_mcp,
        Scenario::SubagentDelegationParent => stream_delegation,
        Scenario::SubagentCalcChild => stream_subagent_calc_child,
        Scenario::CohostDelegate
        | Scenario::SubagentStepBudgetParent
        | Scenario::SubagentWorkflow
        | Scenario::SubagentWorkflowChild
        | Scenario::SubagentEventsSync
        | Scenario::SubagentEventsSyncSlow
        | Scenario::SubagentEventsBackground
        | Scenario::SubagentEventsNested
        | Scenario::SubagentEventsCancel
        | Scenario::SubagentToolChild
        | Scenario::SubagentNestChild
        | Scenario::SubagentSlowChild
        | Scenario::SubagentEventsCancelTool
        | Scenario::SubagentSleepChild => subagent_events_sse,
    };
    render(request, scenario)
}

fn stream_plan_review(request: &MessageRequest, scenario: Scenario) -> String {
    let response = plan_fixture_response(request, scenario);
    match &response.content[0] {
        OutputContentBlock::ToolUse {
            id, name, input, ..
        } => tool_use_sse(id, name, &[&input.to_string()]),
        OutputContentBlock::Text { text } => final_text_sse(text),
        _ => unreachable!("plan fixture only emits text or a tool"),
    }
}

fn stream_prose_preview(_request: &MessageRequest, _scenario: Scenario) -> String {
    markdown_showcase_sse(PROSE_PREVIEW_DOC)
}

fn stream_spinner_activity(_request: &MessageRequest, _scenario: Scenario) -> String {
    spinner_activity_stream()
        .into_iter()
        .map(|(_, chunk)| chunk)
        .collect()
}

fn stream_tool_concurrency(request: &MessageRequest, _scenario: Scenario) -> String {
    let calls = pending_concurrency_calls(request);
    if calls.is_empty() {
        final_text_sse("Concurrency batch done.")
    } else {
        let inputs: Vec<_> = calls.iter().map(|call| call.input.to_string()).collect();
        let chunks: Vec<_> = inputs.iter().map(|input| [input.as_str()]).collect();
        let uses: Vec<_> = calls
            .iter()
            .zip(&chunks)
            .map(|(call, chunks)| ToolUseSse {
                tool_id: &call.id,
                tool_name: &call.name,
                partial_json_chunks: chunks,
            })
            .collect();
        let text_chunks: Vec<_> = calls
            .iter()
            .flat_map(|call| &call.stream_text_chunks)
            .map(String::as_str)
            .collect();
        tool_uses_sse_with_blocks(
            &uses,
            12,
            concurrency_prelude(&calls),
            &text_chunks,
            &calls[0].stream_thinking,
        )
    }
}

fn stream_transcript_spacing(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        None => tool_uses_sse_with_prelude(
            &[
                ToolUseSse {
                    tool_id: "toolu_spacing_1",
                    tool_name: "bash",
                    partial_json_chunks: &[r#"{"command":"cat spacing-one.txt"}"#],
                },
                ToolUseSse {
                    tool_id: "toolu_spacing_2",
                    tool_name: "bash",
                    partial_json_chunks: &[r#"{"command":"cat spacing-two.txt"}"#],
                },
            ],
            12,
            Some("Spacing intro.\n\n"),
        ),
        Some(_) => final_text_sse(SPACING_FINAL),
    }
}

fn stream_bash_render_fixture(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        None => tool_use_sse(
            "toolu_render_fixture",
            "bash",
            &[&json!({"command": "cat render-output.txt"}).to_string()],
        ),
        Some(_) => final_text_sse("Render fixture done."),
    }
}

fn stream_text(_request: &MessageRequest, _scenario: Scenario) -> String {
    streaming_text_sse()
}

fn stream_markdown_rendering_showcase(_request: &MessageRequest, _scenario: Scenario) -> String {
    markdown_showcase_sse(MARKDOWN_SHOWCASE_DOC)
}

fn stream_unicode_rendering_showcase(_request: &MessageRequest, _scenario: Scenario) -> String {
    markdown_showcase_sse(&format!(
        "{UNICODE_SHOWCASE_DOC}\n\n{LIST_WRAP_DOC}\n\nLists done."
    ))
}

fn stream_syntax_highlight_showcase(_request: &MessageRequest, _scenario: Scenario) -> String {
    markdown_showcase_sse(SYNTAX_SHOWCASE_DOC)
}

fn stream_codex_colors_showcase(_request: &MessageRequest, _scenario: Scenario) -> String {
    markdown_showcase_sse(CODEX_COLORS_SHOWCASE_DOC)
}

fn stream_codex_bash_showcase(request: &MessageRequest, _scenario: Scenario) -> String {
    match codex_bash_input(request) {
        Some((id, input)) => tool_use_sse(id, "bash", &[&input.to_string()]),
        None => final_text_sse("Color bash done."),
    }
}

fn stream_codex_diff_showcase(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some(_) => final_text_sse("Color diff done."),
        None => tool_use_sse(
            "toolu_color_diff",
            "edit_file",
            &[&json!({
                "path": "colors.rs", "old_string": CODEX_DIFF_OLD, "new_string": CODEX_DIFF_NEW
            })
            .to_string()],
        ),
    }
}

fn stream_syntax_highlight_limits(_request: &MessageRequest, _scenario: Scenario) -> String {
    markdown_showcase_sse(&syntax_limits_doc())
}

fn stream_thinking_then_text(_request: &MessageRequest, _scenario: Scenario) -> String {
    thinking_then_text_sse(None)
}

fn stream_text_thinking_transitions(_request: &MessageRequest, _scenario: Scenario) -> String {
    thinking_then_text_sse(Some("Boundary before.\ncard"))
}

fn stream_web_search_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    let request_search = |id| {
        tool_use_sse(
            id,
            "WebSearch",
            &[
                r#"{"query":"Rust official website","allowed_domains":["rust-lang.org"],"blocked_domains":["blocked.rust-lang.org"]}"#,
            ],
        )
    };
    let Some((output, is_error)) = latest_tool_result(request) else {
        return request_search("toolu_web_search");
    };
    if count_tool_uses_by_name(request, "WebSearch") == 1
        && request.messages.iter().flat_map(|m| &m.content).any(
            |b| matches!(b, InputContentBlock::Text { text } if text.contains("REPEAT_SEARCH")),
        )
    {
        return request_search("toolu_web_search_again");
    }
    if let Ok(result) = serde_json::from_str::<Value>(&output) {
        if let Some(id) = result["results"][1]["content"][0]["bodyRef"].as_str() {
            return tool_uses_sse(&[
                ToolUseSse {
                    tool_id: "page-window",
                    tool_name: "read_tool_output",
                    partial_json_chunks: &[&json!({"id":id,"limit":64}).to_string()],
                },
                ToolUseSse {
                    tool_id: "page-seek",
                    tool_name: "read_tool_output",
                    partial_json_chunks: &[&json!({"id":id,"pattern":"needle"}).to_string()],
                },
            ]);
        }
    }
    final_text_sse(&format!("search roundtrip error={is_error}: {output}"))
}

fn stream_browser_image_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    let results = tool_results_by_name(request);
    if results.contains_key("Read") || results.contains_key("read_file") {
        final_text_sse("browser image received")
    } else if results.contains_key("bash") {
        tool_use_sse("browser-read", "Read", &[r#"{"path":"screen.png"}"#])
    } else {
        tool_use_sse(
            "browser-capture",
            "bash",
            &[r#"{"command":"bash capture.sh"}"#],
        )
    }
}

fn stream_image_read_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some(_) => final_text_sse("image roundtrip complete"),
        None if request.messages.iter().flat_map(|m| &m.content).any(
            |b| matches!(b, InputContentBlock::Text { text } if text.contains("IMAGE_SINGLE")),
        ) =>
        {
            tool_use_sse("image-1", "Read", &[r#"{"path":"screen.png"}"#])
        }
        None => tool_uses_sse(&[
            ToolUseSse {
                tool_id: "image-1",
                tool_name: "Read",
                partial_json_chunks: &[r#"{"path":"screen.png"}"#],
            },
            ToolUseSse {
                tool_id: "text-2",
                tool_name: "read_file",
                partial_json_chunks: &[r#"{"path":"fixture.txt"}"#],
            },
        ]),
    }
}

fn stream_file_read(request: &MessageRequest, scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "read_file roundtrip complete: {}",
            extract_read_content(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_read_fixture",
            "read_file",
            &[&read_roundtrip_input(scenario).to_string()],
        ),
    }
}

fn stream_grep_chunk_assembly(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "grep_search matched {} occurrences",
            extract_num_matches(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_grep_fixture",
            "grep_search",
            &[
                "{\"pattern\":\"par",
                "ity\",\"path\":\"fixture.txt\"",
                ",\"output_mode\":\"count\"}",
            ],
        ),
    }
}

fn stream_write_file_allowed(request: &MessageRequest, _scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "write_file succeeded: {}",
            extract_file_path(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_write_allowed",
            "write_file",
            &[r#"{"path":"generated/output.txt","content":"created by mock service\n"}"#],
        ),
    }
}

fn stream_write_file_denied(request: &MessageRequest, _scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("write_file denied as expected: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_write_denied",
            "write_file",
            &[r#"{"path":"generated/denied.txt","content":"should not exist\n"}"#],
        ),
    }
}

fn stream_multi_tool_turn_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    let tool_results = tool_results_by_name(request);
    match (
        tool_results.get("read_file"),
        tool_results.get("grep_search"),
    ) {
        (Some((read_output, _)), Some((grep_output, _))) => final_text_sse(&format!(
            "multi-tool roundtrip complete: {} / {} occurrences",
            extract_read_content(read_output),
            extract_num_matches(grep_output)
        )),
        _ => tool_uses_sse(&[
            ToolUseSse {
                tool_id: "toolu_multi_read",
                tool_name: "read_file",
                partial_json_chunks: &[r#"{"path":"fixture.txt"}"#],
            },
            ToolUseSse {
                tool_id: "toolu_multi_grep",
                tool_name: "grep_search",
                partial_json_chunks: &[
                    "{\"pattern\":\"par",
                    "ity\",\"path\":\"fixture.txt\"",
                    ",\"output_mode\":\"count\"}",
                ],
            },
        ]),
    }
}

fn stream_bash_compact_results(request: &MessageRequest, _scenario: Scenario) -> String {
    match compact_bash_step(request) {
        Some((id, name, input)) => tool_use_sse(&id, name, &[&input.to_string()]),
        None => final_text_sse("compact bash results verified"),
    }
}

fn stream_step_budget(request: &MessageRequest, _scenario: Scenario) -> String {
    match step_budget_answer(request) {
        Some(text) => final_text_sse(&text),
        None => tool_use_sse(
            &step_budget_tool_id(request),
            "bash",
            &[r#"{"command":"echo step >> steps.txt"}"#],
        ),
    }
}

fn stream_bash_stdout_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "bash completed: {}",
            extract_bash_stdout(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_bash_stdout",
            "bash",
            &[r#"{"command":"printf 'alpha from bash'","timeout":30000}"#],
        ),
    }
}

fn stream_bash_interrupt_long_running(request: &MessageRequest, _scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "bash interrupt unexpectedly continued: {tool_output}"
        )),
        None => tool_use_sse(
            "toolu_bash_interrupt",
            "bash",
            &[
                r#"{"command":"printf 'ready' > cancel-ready; printf 'interrupt-start'; sleep 30; printf 'interrupt-done'","timeout":120000}"#,
            ],
        ),
    }
}

fn stream_bash_approval(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, is_error)) => {
            if is_error {
                final_text_sse(&format!("bash approval unexpectedly failed: {tool_output}"))
            } else {
                final_text_sse(&format!(
                    "bash approved and executed: {}",
                    extract_bash_stdout(&tool_output)
                ))
            }
        }
        None => tool_use_sse(
            "toolu_bash_prompt_allow",
            "bash",
            &[r#"{"command":"printf 'approved via prompt'","timeout":30000}"#],
        ),
    }
}

fn stream_bash_denial(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("bash denied as expected: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_bash_prompt_deny",
            "bash",
            &[r#"{"command":"printf 'should not run'","timeout":30000}"#],
        ),
    }
}

fn stream_plugin_tool_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "plugin tool completed: {}",
            extract_plugin_message(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_plugin_echo",
            "plugin_echo",
            &[r#"{"message":"hello from plugin parity"}"#],
        ),
    }
}

fn stream_mcp_tool_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, is_error)) => final_text_sse(&format!(
            "mcp tool roundtrip complete (is_error={is_error}): {}",
            mcp_echo_verdict(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_mcp_echo",
            "mcp__parity__echo",
            &[r#"{"text":"hello from mcp parity"}"#],
        ),
    }
}

fn stream_auto_compact_triggered(_request: &MessageRequest, _scenario: Scenario) -> String {
    final_text_sse_with_usage("auto compact parity complete.", 50_000, 200)
}

fn stream_context_limit_then_text(_request: &MessageRequest, _scenario: Scenario) -> String {
    final_text_sse("context limit recovery complete.")
}

fn stream_tool_loop_context_growth(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some(_) if history_carries_compaction_summary(request) => {
            final_text_sse("tool loop compacted before the next request.")
        }
        Some(_) => final_text_sse("tool loop continued without compaction."),
        None => tool_use_sse_with_context(
            "toolu_tool_loop_growth",
            "read_file",
            &[r#"{"path":"fixture.txt"}"#],
            TOOL_LOOP_GROWTH_CONTEXT_TOKENS,
        ),
    }
}

fn stream_token_cost_reporting(_request: &MessageRequest, _scenario: Scenario) -> String {
    final_text_sse_with_usage("token cost reporting parity complete.", 1_000, 500)
}

fn stream_single_turn_text(_request: &MessageRequest, _scenario: Scenario) -> String {
    final_text_sse("The answer is 4")
}

fn stream_multi_turn_context(request: &MessageRequest, _scenario: Scenario) -> String {
    let turn_count = request.messages.iter().filter(|m| m.role == "user").count();
    if turn_count <= 1 {
        final_text_sse("Hello, Alice! Nice to meet you.")
    } else {
        final_text_sse("Your name is Alice.")
    }
}

fn stream_edit_file_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "edit_file roundtrip complete: {}",
            extract_file_path(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_edit_fixture",
            "edit_file",
            &[r#"{"path":"fixture.txt","old_string":"alpha","new_string":"omega"}"#],
        ),
    }
}

fn stream_glob_search_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("glob_search roundtrip complete: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_glob_fixture",
            "glob_search",
            &[r#"{"pattern":"*.txt"}"#],
        ),
    }
}

/// Looks one file up by its exact name, with "." for the folder, as a model
/// does before it reads a file. The final text says whether the search failed.
fn stream_glob_search_exact_name(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, is_error)) => {
            final_text_sse(&glob_search_exact_name_text(&tool_output, is_error))
        }
        None => tool_use_sse(
            "toolu_glob_exact_name",
            "glob_search",
            &[r#"{"pattern":"fixture.txt","path":"."}"#],
        ),
    }
}

fn glob_search_exact_name_text(tool_output: &str, is_error: bool) -> String {
    let outcome = if is_error { "failed" } else { "complete" };
    format!("glob_search exact name {outcome}: {tool_output}")
}

fn stream_write_plan_roundtrip(request: &MessageRequest, scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("write_plan roundtrip complete: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_write_plan",
            "write_plan",
            &[&write_plan_fixture(scenario).to_string()],
        ),
    }
}

fn stream_todo_write_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("todo_write roundtrip complete: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_todo_write",
            "TodoWrite",
            &[
                r#"{"todos":[{"content":"Write parser","status":"in_progress","activeForm":"Writing parser"},{"content":"Run tests","status":"pending","activeForm":"Running tests"}]}"#,
            ],
        ),
    }
}

fn stream_todo_write_empty_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "todo_write empty roundtrip complete: {tool_output}"
        )),
        None => tool_use_sse("toolu_todo_write_empty", "TodoWrite", &[r#"{"todos":[]}"#]),
    }
}

fn stream_todo_write_lifecycle_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    // Two TodoWrite calls: first opens the list, second marks all done.
    // The reply carries the last output so a test can assert the wipe.
    let write_count = count_tool_uses_by_name(request, "TodoWrite");
    match write_count {
        0 => tool_use_sse(
            "toolu_todo_write_open",
            "TodoWrite",
            &[
                r#"{"todos":[{"content":"implement A","status":"in_progress","activeForm":"Implementing A"},{"content":"implement B","status":"pending","activeForm":"Implementing B"}]}"#,
            ],
        ),
        1 => tool_use_sse(
            "toolu_todo_write_done",
            "TodoWrite",
            &[
                r#"{"todos":[{"content":"implement A","status":"completed","activeForm":"Implementing A"},{"content":"implement B","status":"completed","activeForm":"Implementing B"}]}"#,
            ],
        ),
        _ => match latest_tool_result(request) {
            Some((tool_output, _)) => final_text_sse(&format!(
                "todo_write lifecycle roundtrip complete: {tool_output}"
            )),
            None => final_text_sse("todo_write lifecycle roundtrip complete"),
        },
    }
}

fn stream_sleep_short_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("sleep short roundtrip complete: {tool_output}"))
        }
        None => tool_use_sse("toolu_sleep_short", "Sleep", &[r#"{"duration_ms":600}"#]),
    }
}

fn stream_ask_user_question_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("ask_user_question answered: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_ask_user_question",
            "AskUserQuestion",
            &[
                r#"{"questions":[{"id":"q1","prompt":"Which colour?","#,
                r#""options":[{"label":"red","value":"red"},{"label":"blue","value":"blue"}]}]}"#,
            ],
        ),
    }
}

/// Two questions in one call, so an answered one can be revisited.
fn stream_ask_user_question_two_fields(request: &MessageRequest, _scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("ask_user_question answered: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_ask_user_question_two_fields",
            "AskUserQuestion",
            &[
                r#"{"questions":[{"id":"fruit","prompt":"Pick a fruit?","options":[{"label":"apple","value":"apple"},{"label":"pear","value":"pear"},{"label":"plum","value":"plum"}]},"#,
                r#"{"id":"size","prompt":"Pick a size?","options":[{"label":"small","value":"small"},{"label":"large","value":"large"}]}]}"#,
            ],
        ),
    }
}

fn stream_sleep_over_max_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, is_error)) => final_text_sse(&format!(
            "sleep over-max roundtrip complete (is_error={is_error}): {tool_output}"
        )),
        None => tool_use_sse(
            "toolu_sleep_over_max",
            "Sleep",
            // 400_000 ms > MAX_SLEEP_DURATION_MS (300_000). The tool
            // must reject before sleeping — that's the invariant.
            &[r#"{"duration_ms":400000}"#],
        ),
    }
}

fn stream_fork_guard(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, is_error)) => final_text_sse(&format!(
            "fork recursion-guard roundtrip complete (is_error={is_error}): {tool_output}"
        )),
        // The user prompt (from the test harness) already contains
        // the `<fork-boilerplate>` tag, so the parent session's
        // history looks like a fork child. This tool_use MUST be
        // rejected by prepare_agent_job's recursion guard before
        // any subagent is spawned.
        None => tool_use_sse(
            "toolu_fork_recursion_guard",
            "Agent",
            &[
                r#"{"subagent_type":"fork","description":"nested probe","prompt":"read a.txt and report the first line"}"#,
            ],
        ),
    }
}

fn stream_llm_compaction_roundtrip(_request: &MessageRequest, _scenario: Scenario) -> String {
    // Non-streaming compaction response — return a canned summary.
    // The compaction path uses `send_message` (stream=false), so
    // this arm is hit via `build_message_response`. If it ever
    // switches to streaming, this SSE path serves as a fallback.
    final_text_sse(CANNED_COMPACTION_SUMMARY)
}

fn stream_deferred_tool_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!("roundtrip complete: {tool_output}")),
        None => tool_use_sse("toolu_deferred_cron", "CronList", &[r"{}"]),
    }
}

fn stream_unified_send_roundtrip(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("unified send roundtrip complete: {tool_output}"))
        }
        None => tool_use_sse(
            "toolu_unified_send",
            "send",
            &[&format!(
                r#"{{"to":"{UNIFIED_SEND_RECIPIENT}","message":"{UNIFIED_SEND_BODY}","summary":"greeting test"}}"#
            )],
        ),
    }
}

// A co-host agent answers a peer message by calling `send` back. The
// reply's recipient is fixed here because nothing outside the daemon
// chooses it: the agent runs in-process and this scenario is its mind.
fn stream_cohost_reply(request: &MessageRequest, _scenario: Scenario) -> String {
    match current_turn_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!("cohost replied: {tool_output}")),
        None => tool_use_sse(
            "toolu_cohost_reply",
            "send",
            &[&format!(
                r#"{{"to":"{COHOST_REPLY_TO}","message":"{COHOST_REPLY_BODY}","summary":"reply"}}"#
            )],
        ),
    }
}

// Where does a co-hosted agent's shell run? Ask it, then report
// the answer to the peer. The assertion is the test's; this only has to
// make the agent produce the fact.
fn cohost_shell_pwd_command() -> (&'static str, &'static str) {
    if cfg!(windows) {
        ("PowerShell", "(Get-Location).Path")
    } else {
        ("bash", "pwd")
    }
}

fn stream_cohost_shell_pwd(request: &MessageRequest, _scenario: Scenario) -> String {
    let results = tool_results_by_name(request);
    let (shell, command) = cohost_shell_pwd_command();
    match (results.get(shell), results.get("send")) {
        (Some(_), Some((send_output, _))) => {
            final_text_sse(&format!("cohost shell pwd complete: {send_output}"))
        }
        (Some((bash_output, _)), None) => {
            // Built through `json!` rather than a format string: a path is
            // the one payload guaranteed to carry separators, and a
            // hand-escaped one is a mock that breaks on the platform it
            // was not written on.
            let input = json!({
                "to": COHOST_REPLY_TO,
                "message": extract_bash_stdout(bash_output),
                "summary": "pwd",
            })
            .to_string();
            tool_use_sse("toolu_cohost_pwd_send", "send", &[&input])
        }
        _ => tool_use_sse(
            "toolu_cohost_pwd_bash",
            shell,
            &[&json!({ "command": command }).to_string()],
        ),
    }
}

fn stream_cohost_read_then_reply(request: &MessageRequest, _scenario: Scenario) -> String {
    let results = tool_results_by_name(request);
    match (results.get("read_file"), results.get("send")) {
        (Some(_), Some((send_output, _))) => {
            final_text_sse(&format!("cohost read-then-reply complete: {send_output}"))
        }
        // Read first, then answer the peer with what the workspace said.
        (Some((read_output, _)), None) => tool_use_sse(
            "toolu_cohost_read_reply_send",
            "send",
            &[&format!(
                r#"{{"to":"{COHOST_REPLY_TO}","message":"{}","summary":"reply"}}"#,
                extract_read_content(read_output)
            )],
        ),
        _ => tool_use_sse(
            "toolu_cohost_read_reply_read",
            "read_file",
            &[r#"{"path":"fixture.txt"}"#],
        ),
    }
}

fn stream_unified_send_from_named_peer(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => {
            final_text_sse(&format!("unified send roundtrip complete: {tool_output}"))
        }
        // `sender` supplied, which is how a local peer gets a name of its own.
        None => tool_use_sse(
            "toolu_unified_send_named",
            "send",
            &[&format!(
                r#"{{"to":"{UNIFIED_SEND_RECIPIENT}","message":"{UNIFIED_SEND_BODY}","summary":"greeting test","sender":"{LOCAL_PEER_SENDER}"}}"#
            )],
        ),
    }
}

fn stream_deferred_mcp(request: &MessageRequest, _scenario: Scenario) -> String {
    match latest_tool_result(request) {
        Some((tool_output, _)) => final_text_sse(&format!(
            "deferred_mcp roundtrip complete: {}",
            mcp_echo_verdict(&tool_output)
        )),
        None => tool_use_sse(
            "toolu_deferred_mcp",
            "mcp__parity__echo",
            &[r#"{"text":"hello from deferred mcp"}"#],
        ),
    }
}

fn stream_delegation(request: &MessageRequest, _scenario: Scenario) -> String {
    let agent_results = subagent_calc_results(request);
    if agent_results.len() >= 3 {
        let mut sums = agent_results;
        sums.sort_unstable();
        final_text_sse(&format!(
            "{{\"results\": [{}, {}, {}]}}",
            sums[0], sums[1], sums[2]
        ))
    } else {
        tool_uses_sse(&[
            ToolUseSse {
                tool_id: "toolu_subagent_calc_1",
                tool_name: "Agent",
                partial_json_chunks: &[
                    r#"{"description":"add 101+102","model":"claude-sonnet","auth_mode":"api-key","run_in_background":false,"#,
                    r#""prompt":"PARITY_SCENARIO:subagent_calc_child What is 101 + 102? "#,
                    r#"Reply with ONLY the number."}"#,
                ],
            },
            ToolUseSse {
                tool_id: "toolu_subagent_calc_2",
                tool_name: "Agent",
                partial_json_chunks: &[
                    r#"{"description":"add 201+202","model":"claude-sonnet","auth_mode":"api-key","run_in_background":false,"#,
                    r#""prompt":"PARITY_SCENARIO:subagent_calc_child What is 201 + 202? "#,
                    r#"Reply with ONLY the number."}"#,
                ],
            },
            ToolUseSse {
                tool_id: "toolu_subagent_calc_3",
                tool_name: "Agent",
                partial_json_chunks: &[
                    r#"{"description":"add 301+302","model":"claude-sonnet","auth_mode":"api-key","run_in_background":false,"#,
                    r#""prompt":"PARITY_SCENARIO:subagent_calc_child What is 301 + 302? "#,
                    r#"Reply with ONLY the number."}"#,
                ],
            },
        ])
    }
}

fn stream_subagent_calc_child(request: &MessageRequest, _scenario: Scenario) -> String {
    let sum = subagent_child_sum(request);
    final_text_sse(&sum.to_string())
}

#[allow(clippy::too_many_lines)]
fn build_message_response(request: &MessageRequest, scenario: Scenario) -> MessageResponse {
    match scenario {
        Scenario::PlanExecutionRoundtrip | Scenario::QuestionMarkdownMany => {
            plan_fixture_response(request, scenario)
        }

        Scenario::ProsePreview => text_message_response("msg_prose_preview", PROSE_PREVIEW_DOC),
        Scenario::SpinnerActivity => text_message_response(
            "msg_activity",
            "progress progress progress progress progress resumed",
        ),
        Scenario::ToolConcurrency => {
            let calls = pending_concurrency_calls(request);
            if calls.is_empty() {
                text_message_response("msg_concurrency_done", "Concurrency batch done.")
            } else {
                let uses: Vec<_> = calls
                    .iter()
                    .map(|call| ToolUseMessage {
                        tool_id: &call.id,
                        tool_name: &call.name,
                        input: call.input.clone(),
                    })
                    .collect();
                tool_message_response_many("msg_concurrency", &uses)
            }
        }
        Scenario::TranscriptSpacing => match latest_tool_result(request) {
            None => {
                let mut response = tool_message_response_many(
                    "msg_spacing",
                    &[
                        ToolUseMessage {
                            tool_id: "toolu_spacing_1",
                            tool_name: "bash",
                            input: json!({"command":"cat spacing-one.txt"}),
                        },
                        ToolUseMessage {
                            tool_id: "toolu_spacing_2",
                            tool_name: "bash",
                            input: json!({"command":"cat spacing-two.txt"}),
                        },
                    ],
                );
                response.content.insert(
                    0,
                    OutputContentBlock::Text {
                        text: "Spacing intro.\n\n".into(),
                    },
                );
                response
            }
            Some(_) => text_message_response("msg_spacing_done", SPACING_FINAL),
        },
        Scenario::BashRenderFixture => match latest_tool_result(request) {
            None => tool_message_response(
                "msg_render_fixture",
                "toolu_render_fixture",
                "bash",
                json!({"command": "cat render-output.txt"}),
            ),
            Some(_) => text_message_response("msg_render_done", "Render fixture done."),
        },
        Scenario::ThinkingThenText | Scenario::TextThinkingTransitions => {
            // The non-streaming twin of `thinking_then_text_sse`, so the
            // mock-parity harness sees the same two blocks on both paths.
            let mut response = text_message_response(
                "msg_thinking_then_text",
                "The answer follows the reasoning.",
            );
            response.content.insert(
                0,
                OutputContentBlock::Thinking {
                    thinking: "Reasoning step one.\nReasoning step two continues the same line."
                        .to_string(),
                    signature: Some("sig_mock_thinking".to_string()),
                },
            );
            if scenario == Scenario::TextThinkingTransitions {
                response.content.insert(
                    0,
                    OutputContentBlock::Text {
                        text: "Boundary before.\ncard".into(),
                    },
                );
            }
            response
        }
        Scenario::MarkdownRenderingShowcase => {
            text_message_response("msg_markdown_showcase", MARKDOWN_SHOWCASE_DOC)
        }
        Scenario::UnicodeRenderingShowcase => text_message_response(
            "msg_unicode_showcase",
            &format!("{UNICODE_SHOWCASE_DOC}\n\n{LIST_WRAP_DOC}\n\nLists done."),
        ),
        Scenario::SyntaxHighlightShowcase => {
            text_message_response("msg_syntax_showcase", SYNTAX_SHOWCASE_DOC)
        }
        Scenario::CodexColorsShowcase => {
            text_message_response("msg_codex_colors", CODEX_COLORS_SHOWCASE_DOC)
        }
        Scenario::CodexBashShowcase => match codex_bash_input(request) {
            Some((id, input)) => tool_message_response("msg_color_bash", id, "bash", input),
            None => text_message_response("msg_color_bash_done", "Color bash done."),
        },
        Scenario::CodexDiffShowcase => match latest_tool_result(request) {
            Some(_) => text_message_response("msg_color_diff_done", "Color diff done."),
            None => tool_message_response(
                "msg_color_diff",
                "toolu_color_diff",
                "edit_file",
                json!({
                    "path": "colors.rs", "old_string": CODEX_DIFF_OLD, "new_string": CODEX_DIFF_NEW
                }),
            ),
        },
        Scenario::SyntaxHighlightLimits => {
            text_message_response("msg_syntax_limits", &syntax_limits_doc())
        }
        Scenario::StreamingText | Scenario::DelayedText | Scenario::RetryThenSucceed => {
            text_message_response(
                "msg_streaming_text",
                "Mock streaming says hello from the parity harness.",
            )
        }
        Scenario::WebSearchRoundtrip => match latest_tool_result(request) {
            Some((output, is_error)) => text_message_response(
                "msg_search_final",
                &format!("search roundtrip error={is_error}: {output}"),
            ),
            None => tool_message_response(
                "msg_search_tool",
                "toolu_web_search",
                "WebSearch",
                json!({"query":"Rust official website","allowed_domains":["rust-lang.org"],"blocked_domains":["blocked.rust-lang.org"]}),
            ),
        },
        Scenario::BrowserImageRoundtrip => {
            let results = tool_results_by_name(request);
            if results.contains_key("Read") || results.contains_key("read_file") {
                text_message_response("browser-done", "browser image received")
            } else if results.contains_key("bash") {
                tool_message_response(
                    "browser-read",
                    "browser-read",
                    "Read",
                    json!({"path":"screen.png"}),
                )
            } else {
                tool_message_response(
                    "browser-capture",
                    "browser-capture",
                    "bash",
                    json!({"command":"bash capture.sh"}),
                )
            }
        }
        Scenario::ImageReadRoundtrip => match latest_tool_result(request) {
            Some(_) => text_message_response("image-done", "image roundtrip complete"),
            None => tool_message_response_many(
                "image-read",
                &[
                    ToolUseMessage {
                        tool_id: "image-1",
                        tool_name: "Read",
                        input: json!({"path":"screen.png"}),
                    },
                    ToolUseMessage {
                        tool_id: "text-2",
                        tool_name: "read_file",
                        input: json!({"path":"fixture.txt"}),
                    },
                ],
            ),
        },
        Scenario::ReadFileRoundtrip | Scenario::SkillReadRoundtrip => {
            match current_turn_tool_result(request) {
                Some((tool_output, _)) => text_message_response(
                    "msg_read_file_final",
                    &format!(
                        "read_file roundtrip complete: {}",
                        extract_read_content(&tool_output)
                    ),
                ),
                None => tool_message_response(
                    "msg_read_file_tool",
                    "toolu_read_fixture",
                    "read_file",
                    read_roundtrip_input(scenario),
                ),
            }
        }
        Scenario::GrepChunkAssembly => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_grep_final",
                &format!(
                    "grep_search matched {} occurrences",
                    extract_num_matches(&tool_output)
                ),
            ),
            None => tool_message_response(
                "msg_grep_tool",
                "toolu_grep_fixture",
                "grep_search",
                json!({"pattern": "parity", "path": "fixture.txt", "output_mode": "count"}),
            ),
        },
        Scenario::WriteFileAllowed => match current_turn_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_write_allowed_final",
                &format!("write_file succeeded: {}", extract_file_path(&tool_output)),
            ),
            None => tool_message_response(
                "msg_write_allowed_tool",
                "toolu_write_allowed",
                "write_file",
                json!({"path": "generated/output.txt", "content": "created by mock service\n"}),
            ),
        },
        Scenario::WriteFileDenied => match current_turn_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_write_denied_final",
                &format!("write_file denied as expected: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_write_denied_tool",
                "toolu_write_denied",
                "write_file",
                json!({"path": "generated/denied.txt", "content": "should not exist\n"}),
            ),
        },
        Scenario::MultiToolTurnRoundtrip => {
            let tool_results = tool_results_by_name(request);
            match (
                tool_results.get("read_file"),
                tool_results.get("grep_search"),
            ) {
                (Some((read_output, _)), Some((grep_output, _))) => text_message_response(
                    "msg_multi_tool_final",
                    &format!(
                        "multi-tool roundtrip complete: {} / {} occurrences",
                        extract_read_content(read_output),
                        extract_num_matches(grep_output)
                    ),
                ),
                _ => tool_message_response_many(
                    "msg_multi_tool_start",
                    &[
                        ToolUseMessage {
                            tool_id: "toolu_multi_read",
                            tool_name: "read_file",
                            input: json!({"path": "fixture.txt"}),
                        },
                        ToolUseMessage {
                            tool_id: "toolu_multi_grep",
                            tool_name: "grep_search",
                            input: json!({"pattern": "parity", "path": "fixture.txt", "output_mode": "count"}),
                        },
                    ],
                ),
            }
        }
        Scenario::BashCompactResults => match compact_bash_step(request) {
            Some((id, name, input)) => tool_message_response("compact", &id, name, input),
            None => text_message_response("compact_done", "compact bash results verified"),
        },
        Scenario::StepBudget => match step_budget_answer(request) {
            Some(text) => text_message_response("msg_budget_final", &text),
            None => tool_message_response(
                "msg_budget_tool",
                &step_budget_tool_id(request),
                "bash",
                json!({"command": "echo step >> steps.txt"}),
            ),
        },
        Scenario::BashStdoutRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_bash_stdout_final",
                &format!("bash completed: {}", extract_bash_stdout(&tool_output)),
            ),
            None => tool_message_response(
                "msg_bash_stdout_tool",
                "toolu_bash_stdout",
                "bash",
                json!({"command": "printf 'alpha from bash'", "timeout": 30000}),
            ),
        },
        Scenario::BashInterruptLongRunning => match current_turn_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_bash_interrupt_unexpected_final",
                &format!("bash interrupt unexpectedly continued: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_bash_interrupt_tool",
                "toolu_bash_interrupt",
                "bash",
                json!({
                    "command": "printf 'ready' > cancel-ready; printf 'interrupt-start'; sleep 30; printf 'interrupt-done'",
                    "timeout": 120_000
                }),
            ),
        },
        Scenario::BashPermissionPromptApproved => match latest_tool_result(request) {
            Some((tool_output, is_error)) => {
                if is_error {
                    text_message_response(
                        "msg_bash_prompt_allow_error",
                        &format!("bash approval unexpectedly failed: {tool_output}"),
                    )
                } else {
                    text_message_response(
                        "msg_bash_prompt_allow_final",
                        &format!(
                            "bash approved and executed: {}",
                            extract_bash_stdout(&tool_output)
                        ),
                    )
                }
            }
            None => tool_message_response(
                "msg_bash_prompt_allow_tool",
                "toolu_bash_prompt_allow",
                "bash",
                json!({"command": "printf 'approved via prompt'", "timeout": 30000}),
            ),
        },
        Scenario::BashPermissionPromptDenied => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_bash_prompt_deny_final",
                &format!("bash denied as expected: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_bash_prompt_deny_tool",
                "toolu_bash_prompt_deny",
                "bash",
                json!({"command": "printf 'should not run'", "timeout": 30000}),
            ),
        },
        Scenario::PluginToolRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_plugin_tool_final",
                &format!(
                    "plugin tool completed: {}",
                    extract_plugin_message(&tool_output)
                ),
            ),
            None => tool_message_response(
                "msg_plugin_tool_start",
                "toolu_plugin_echo",
                "plugin_echo",
                json!({"message": "hello from plugin parity"}),
            ),
        },
        Scenario::McpToolRoundtrip => match latest_tool_result(request) {
            Some((tool_output, is_error)) => text_message_response(
                "msg_mcp_tool_final",
                &format!(
                    "mcp tool roundtrip complete (is_error={is_error}): {}",
                    mcp_echo_verdict(&tool_output)
                ),
            ),
            None => tool_message_response(
                "msg_mcp_tool_start",
                "toolu_mcp_echo",
                "mcp__parity__echo",
                json!({"text": "hello from mcp parity"}),
            ),
        },
        Scenario::AutoCompactTriggered => text_message_response_with_usage(
            "msg_auto_compact_triggered",
            "auto compact parity complete.",
            50_000,
            200,
        ),
        Scenario::ContextLimitThenText => text_message_response(
            "msg_context_limit_then_text",
            "context limit recovery complete.",
        ),
        Scenario::ToolLoopContextGrowth => match latest_tool_result(request) {
            Some(_) if history_carries_compaction_summary(request) => text_message_response(
                "msg_tool_loop_growth_final",
                "tool loop compacted before the next request.",
            ),
            Some(_) => text_message_response(
                "msg_tool_loop_growth_final",
                "tool loop continued without compaction.",
            ),
            None => tool_message_response(
                "msg_tool_loop_growth_tool",
                "toolu_tool_loop_growth",
                "read_file",
                json!({"path": "fixture.txt"}),
            ),
        },
        Scenario::TokenCostReporting => text_message_response_with_usage(
            "msg_token_cost_reporting",
            "token cost reporting parity complete.",
            1_000,
            500,
        ),
        Scenario::SingleTurnText => {
            text_message_response("msg_single_turn_text", "The answer is 4")
        }
        Scenario::MultiTurnContext => {
            let turn_count = request.messages.iter().filter(|m| m.role == "user").count();
            if turn_count <= 1 {
                text_message_response(
                    "msg_multi_turn_context_1",
                    "Hello, Alice! Nice to meet you.",
                )
            } else {
                text_message_response("msg_multi_turn_context_2", "Your name is Alice.")
            }
        }
        Scenario::EditFileRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_edit_file_final",
                &format!(
                    "edit_file roundtrip complete: {}",
                    extract_file_path(&tool_output)
                ),
            ),
            None => tool_message_response(
                "msg_edit_file_tool",
                "toolu_edit_fixture",
                "edit_file",
                json!({"path": "fixture.txt", "old_string": "alpha", "new_string": "omega"}),
            ),
        },
        Scenario::GlobSearchRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_glob_final",
                &format!("glob_search roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_glob_tool",
                "toolu_glob_fixture",
                "glob_search",
                json!({"pattern": "*.txt"}),
            ),
        },
        Scenario::GlobSearchExactName => match latest_tool_result(request) {
            Some((tool_output, is_error)) => text_message_response(
                "msg_glob_exact_name_final",
                &glob_search_exact_name_text(&tool_output, is_error),
            ),
            None => tool_message_response(
                "msg_glob_exact_name_tool",
                "toolu_glob_exact_name",
                "glob_search",
                json!({"pattern": "fixture.txt", "path": "."}),
            ),
        },
        Scenario::WritePlanRoundtrip | Scenario::WritePlanReview => {
            match latest_tool_result(request) {
                Some((tool_output, _)) => text_message_response(
                    "msg_write_plan_final",
                    &format!("write_plan roundtrip complete: {tool_output}"),
                ),
                None => tool_message_response(
                    "msg_write_plan_tool",
                    "toolu_write_plan",
                    "write_plan",
                    write_plan_fixture(scenario),
                ),
            }
        }
        Scenario::TodoWriteRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_todo_write_final",
                &format!("todo_write roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_todo_write_tool",
                "toolu_todo_write",
                "TodoWrite",
                json!({
                    "todos": [
                        { "content": "Write parser", "status": "in_progress", "activeForm": "Writing parser" },
                        { "content": "Run tests", "status": "pending", "activeForm": "Running tests" }
                    ]
                }),
            ),
        },
        Scenario::TodoWriteEmptyRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_todo_write_empty_final",
                &format!("todo_write empty roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_todo_write_empty_tool",
                "toolu_todo_write_empty",
                "TodoWrite",
                json!({ "todos": [] }),
            ),
        },
        Scenario::TodoWriteLifecycleRoundtrip => {
            match count_tool_uses_by_name(request, "TodoWrite") {
                0 => tool_message_response(
                    "msg_todo_write_open_tool",
                    "toolu_todo_write_open",
                    "TodoWrite",
                    json!({
                        "todos": [
                            { "content": "implement A", "status": "in_progress", "activeForm": "Implementing A" },
                            { "content": "implement B", "status": "pending", "activeForm": "Implementing B" }
                        ]
                    }),
                ),
                1 => tool_message_response(
                    "msg_todo_write_done_tool",
                    "toolu_todo_write_done",
                    "TodoWrite",
                    json!({
                        "todos": [
                            { "content": "implement A", "status": "completed", "activeForm": "Implementing A" },
                            { "content": "implement B", "status": "completed", "activeForm": "Implementing B" }
                        ]
                    }),
                ),
                _ => text_message_response(
                    "msg_todo_write_lifecycle_final",
                    &match latest_tool_result(request) {
                        Some((tool_output, _)) => {
                            format!("todo_write lifecycle roundtrip complete: {tool_output}")
                        }
                        None => "todo_write lifecycle roundtrip complete".to_string(),
                    },
                ),
            }
        }
        Scenario::SleepShortRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_sleep_short_final",
                &format!("sleep short roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_sleep_short_tool",
                "toolu_sleep_short",
                "Sleep",
                json!({"duration_ms": 600}),
            ),
        },
        Scenario::AskUserQuestionTwoFields => match current_turn_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_ask_user_question_two_fields_final",
                &format!("ask_user_question answered: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_ask_user_question_two_fields_tool",
                "toolu_ask_user_question_two_fields",
                "AskUserQuestion",
                json!({"questions": [
                    {"id": "fruit", "prompt": "Pick a fruit?", "options": [
                        {"label": "apple", "value": "apple"},
                        {"label": "pear", "value": "pear"},
                        {"label": "plum", "value": "plum"}
                    ]},
                    {"id": "size", "prompt": "Pick a size?", "options": [
                        {"label": "small", "value": "small"},
                        {"label": "large", "value": "large"}
                    ]}
                ]}),
            ),
        },
        Scenario::AskUserQuestionRoundtrip => match current_turn_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_ask_user_question_final",
                &format!("ask_user_question answered: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_ask_user_question_tool",
                "toolu_ask_user_question",
                "AskUserQuestion",
                json!({"questions": [{
                    "id": "q1",
                    "prompt": "Which colour?",
                    "options": [
                        {"label": "red", "value": "red"},
                        {"label": "blue", "value": "blue"}
                    ]
                }]}),
            ),
        },
        Scenario::SleepOverMaxRoundtrip => match latest_tool_result(request) {
            Some((tool_output, is_error)) => text_message_response(
                "msg_sleep_over_max_final",
                &format!("sleep over-max roundtrip complete (is_error={is_error}): {tool_output}"),
            ),
            None => tool_message_response(
                "msg_sleep_over_max_tool",
                "toolu_sleep_over_max",
                "Sleep",
                json!({"duration_ms": 400_000}),
            ),
        },
        Scenario::ForkSubagentRecursionGuardRoundtrip => match latest_tool_result(request) {
            Some((tool_output, is_error)) => text_message_response(
                "msg_fork_recursion_guard_final",
                &format!(
                    "fork recursion-guard roundtrip complete (is_error={is_error}): {tool_output}"
                ),
            ),
            None => tool_message_response(
                "msg_fork_recursion_guard_tool",
                "toolu_fork_recursion_guard",
                "Agent",
                json!({
                    "subagent_type": "fork",
                    "description": "nested probe",
                    "prompt": "read a.txt and report the first line"
                }),
            ),
        },
        Scenario::LlmCompactionRoundtrip => {
            text_message_response("msg_llm_compaction", CANNED_COMPACTION_SUMMARY)
        }
        Scenario::DeferredToolRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_deferred_final",
                &format!("roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_deferred_cron",
                "toolu_deferred_cron",
                "CronList",
                json!({}),
            ),
        },
        Scenario::UnifiedSendRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_unified_send_final",
                &format!("unified send roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_unified_send_tool",
                "toolu_unified_send",
                "send",
                json!({"to": UNIFIED_SEND_RECIPIENT, "message": UNIFIED_SEND_BODY, "summary": "greeting test"}),
            ),
        },
        Scenario::CohostShellPwd => {
            let results = tool_results_by_name(request);
            let (shell, command) = cohost_shell_pwd_command();
            match (results.get(shell), results.get("send")) {
                (Some(_), Some((send_output, _))) => text_message_response(
                    "msg_cohost_shell_pwd_final",
                    &format!("cohost shell pwd complete: {send_output}"),
                ),
                (Some((bash_output, _)), None) => tool_message_response(
                    "msg_cohost_shell_pwd_send",
                    "toolu_cohost_pwd_send",
                    "send",
                    json!({
                        "to": COHOST_REPLY_TO,
                        "message": extract_bash_stdout(bash_output),
                        "summary": "pwd",
                    }),
                ),
                _ => tool_message_response(
                    "msg_cohost_shell_pwd_bash",
                    "toolu_cohost_pwd_bash",
                    shell,
                    json!({"command": command}),
                ),
            }
        }
        Scenario::CohostReadThenReply => {
            let results = tool_results_by_name(request);
            match (results.get("read_file"), results.get("send")) {
                (Some(_), Some((send_output, _))) => text_message_response(
                    "msg_cohost_read_then_reply_final",
                    &format!("cohost read-then-reply complete: {send_output}"),
                ),
                (Some((read_output, _)), None) => tool_message_response(
                    "msg_cohost_read_then_reply_send",
                    "toolu_cohost_read_reply_send",
                    "send",
                    json!({
                        "to": COHOST_REPLY_TO,
                        "message": extract_read_content(read_output),
                        "summary": "reply",
                    }),
                ),
                _ => tool_message_response(
                    "msg_cohost_read_then_reply_read",
                    "toolu_cohost_read_reply_read",
                    "read_file",
                    json!({ "path": "fixture.txt" }),
                ),
            }
        }
        Scenario::CohostReply => match current_turn_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_cohost_reply_final",
                &format!("cohost replied: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_cohost_reply_tool",
                "toolu_cohost_reply",
                "send",
                json!({"to": COHOST_REPLY_TO, "message": COHOST_REPLY_BODY, "summary": "reply"}),
            ),
        },
        Scenario::UnifiedSendFromNamedPeer => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_unified_send_named_final",
                &format!("unified send roundtrip complete: {tool_output}"),
            ),
            None => tool_message_response(
                "msg_unified_send_named_tool",
                "toolu_unified_send_named",
                "send",
                json!({"to": UNIFIED_SEND_RECIPIENT, "message": UNIFIED_SEND_BODY, "summary": "greeting test", "sender": LOCAL_PEER_SENDER}),
            ),
        },
        Scenario::DeferredMcpToolRoundtrip => match latest_tool_result(request) {
            Some((tool_output, _)) => text_message_response(
                "msg_deferred_mcp_final",
                &format!(
                    "deferred_mcp roundtrip complete: {}",
                    mcp_echo_verdict(&tool_output)
                ),
            ),
            None => tool_message_response(
                "msg_deferred_mcp",
                "toolu_deferred_mcp",
                "mcp__parity__echo",
                json!({"text": "hello from deferred mcp"}),
            ),
        },
        Scenario::SubagentDelegationParent => {
            let agent_results = subagent_calc_results(request);
            if agent_results.len() >= 3 {
                let mut sums = agent_results;
                sums.sort_unstable();
                text_message_response(
                    "msg_subagent_delegation_final",
                    &format!("{{\"results\": [{}, {}, {}]}}", sums[0], sums[1], sums[2]),
                )
            } else {
                tool_message_response_many(
                    "msg_subagent_delegation",
                    &[
                        ToolUseMessage {
                            tool_id: "toolu_subagent_calc_1",
                            tool_name: "Agent",
                            input: json!({
                                "description": "add 101+102",
                                "model": "claude-sonnet",
                                "auth_mode": "api-key",
                                "run_in_background": false,
                                "prompt": "PARITY_SCENARIO:subagent_calc_child What is 101 + 102? Reply with ONLY the number."
                            }),
                        },
                        ToolUseMessage {
                            tool_id: "toolu_subagent_calc_2",
                            tool_name: "Agent",
                            input: json!({
                                "description": "add 201+202",
                                "model": "claude-sonnet",
                                "auth_mode": "api-key",
                                "run_in_background": false,
                                "prompt": "PARITY_SCENARIO:subagent_calc_child What is 201 + 202? Reply with ONLY the number."
                            }),
                        },
                        ToolUseMessage {
                            tool_id: "toolu_subagent_calc_3",
                            tool_name: "Agent",
                            input: json!({
                                "description": "add 301+302",
                                "model": "claude-sonnet",
                                "auth_mode": "api-key",
                                "run_in_background": false,
                                "prompt": "PARITY_SCENARIO:subagent_calc_child What is 301 + 302? Reply with ONLY the number."
                            }),
                        },
                    ],
                )
            }
        }
        Scenario::SubagentCalcChild => {
            let sum = subagent_child_sum(request);
            text_message_response("msg_subagent_calc_child", &sum.to_string())
        }
        Scenario::CohostDelegate
        | Scenario::SubagentStepBudgetParent
        | Scenario::SubagentWorkflow
        | Scenario::SubagentWorkflowChild
        | Scenario::SubagentEventsSync
        | Scenario::SubagentEventsSyncSlow
        | Scenario::SubagentEventsBackground
        | Scenario::SubagentEventsNested
        | Scenario::SubagentEventsCancel
        | Scenario::SubagentToolChild
        | Scenario::SubagentNestChild
        | Scenario::SubagentSlowChild
        | Scenario::SubagentEventsCancelTool
        | Scenario::SubagentSleepChild => subagent_events_response(request, scenario),
    }
}

fn write_plan_fixture(scenario: Scenario) -> serde_json::Value {
    let content = if matches!(scenario, Scenario::WritePlanReview) {
        (0..64)
            .map(|i| format!("- **ReviewStep{i:02}**: inspect the complete plan."))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        "# Plan\n1. First step\n2. Second step".to_string()
    };
    let framing_context = if matches!(scenario, Scenario::WritePlanReview) {
        "Review all labelled steps from ReviewStep00 through ReviewStep63."
    } else {
        "mock context"
    };
    let acceptance = if matches!(scenario, Scenario::WritePlanReview) {
        "The saved plan displays all 64 bullets (ReviewStep00 through ReviewStep63) verbatim in order, and the plan-review UI pages and resizes correctly across the terminal sizes."
    } else {
        "mock acceptance"
    };
    json!({"content": content, "context": framing_context, "constraints": "mock constraints", "acceptance": acceptance})
}

fn request_id_for(scenario: Scenario) -> &'static str {
    match scenario {
        Scenario::ProsePreview => "req_prose_preview",
        Scenario::StreamingText => "req_streaming_text",
        Scenario::SpinnerActivity => "req_spinner_activity",
        Scenario::BashRenderFixture => "req_bash_render_fixture",
        Scenario::ToolConcurrency => "req_tool_concurrency",
        Scenario::TranscriptSpacing => "req_transcript_spacing",
        Scenario::ThinkingThenText => "req_thinking_then_text",
        Scenario::TextThinkingTransitions => "req_text_thinking_transitions",
        Scenario::DelayedText => "req_delayed_text",
        Scenario::MarkdownRenderingShowcase => "req_markdown_showcase",
        Scenario::UnicodeRenderingShowcase => "req_unicode_showcase",
        Scenario::SyntaxHighlightShowcase => "req_syntax_showcase",
        Scenario::CodexColorsShowcase => "req_codex_colors",
        Scenario::CodexDiffShowcase => "req_codex_diff",
        Scenario::SyntaxHighlightLimits => "req_syntax_limits",
        Scenario::CodexBashShowcase => "req_codex_bash",
        Scenario::ReadFileRoundtrip => "req_read_file_roundtrip",
        Scenario::SkillReadRoundtrip => "req_skill_read_roundtrip",
        Scenario::ImageReadRoundtrip => "req_image_read_roundtrip",
        Scenario::BrowserImageRoundtrip => "req_browser_image_roundtrip",
        Scenario::WebSearchRoundtrip => "req_web_search_roundtrip",
        Scenario::GrepChunkAssembly => "req_grep_chunk_assembly",
        Scenario::WriteFileAllowed => "req_write_file_allowed",
        Scenario::WriteFileDenied => "req_write_file_denied",
        Scenario::MultiToolTurnRoundtrip => "req_multi_tool_turn_roundtrip",
        Scenario::BashCompactResults => "req_bash_compact_results",
        Scenario::StepBudget => "req_step_budget",
        Scenario::BashStdoutRoundtrip => "req_bash_stdout_roundtrip",
        Scenario::BashInterruptLongRunning => "req_bash_interrupt_long_running",
        Scenario::BashPermissionPromptApproved => "req_bash_permission_prompt_approved",
        Scenario::BashPermissionPromptDenied => "req_bash_permission_prompt_denied",
        Scenario::PluginToolRoundtrip => "req_plugin_tool_roundtrip",
        Scenario::McpToolRoundtrip => "req_mcp_tool_roundtrip",
        Scenario::AutoCompactTriggered => "req_auto_compact_triggered",
        Scenario::TokenCostReporting => "req_token_cost_reporting",
        Scenario::SingleTurnText => "req_single_turn_text",
        Scenario::MultiTurnContext => "req_multi_turn_context",
        Scenario::EditFileRoundtrip => "req_edit_file_roundtrip",
        Scenario::GlobSearchRoundtrip => "req_glob_search_roundtrip",
        Scenario::GlobSearchExactName => "req_glob_search_exact_name",
        Scenario::WritePlanRoundtrip => "req_write_plan_roundtrip",
        Scenario::WritePlanReview => "req_write_plan_review",
        Scenario::PlanExecutionRoundtrip => "req_plan_execution_roundtrip",
        Scenario::QuestionMarkdownMany => "req_question_markdown_many",
        Scenario::TodoWriteRoundtrip => "req_todo_write_roundtrip",
        Scenario::TodoWriteEmptyRoundtrip => "req_todo_write_empty_roundtrip",
        Scenario::TodoWriteLifecycleRoundtrip => "req_todo_write_lifecycle_roundtrip",
        Scenario::SleepShortRoundtrip => "req_sleep_short_roundtrip",
        Scenario::SleepOverMaxRoundtrip => "req_sleep_over_max_roundtrip",
        Scenario::ForkSubagentRecursionGuardRoundtrip => {
            "req_fork_subagent_recursion_guard_roundtrip"
        }
        Scenario::LlmCompactionRoundtrip => "req_llm_compaction_roundtrip",
        Scenario::AskUserQuestionRoundtrip => "req_ask_user_question_roundtrip",
        Scenario::AskUserQuestionTwoFields => "req_ask_user_question_two_fields",
        Scenario::RetryThenSucceed => "req_retry_then_succeed",
        Scenario::ContextLimitThenText => "req_context_limit_then_text",
        Scenario::ToolLoopContextGrowth => "req_tool_loop_context_growth",
        Scenario::DeferredToolRoundtrip => "req_deferred_tool_roundtrip",
        Scenario::UnifiedSendRoundtrip => "req_unified_send_roundtrip",
        Scenario::UnifiedSendFromNamedPeer => "req_unified_send_from_named_peer",
        Scenario::CohostReply => "req_cohost_reply",
        Scenario::CohostReadThenReply => "req_cohost_read_then_reply",
        Scenario::CohostDelegate => "req_cohost_delegate",
        Scenario::SubagentStepBudgetParent => "req_subagent_step_budget_parent",
        Scenario::CohostShellPwd => "req_cohost_shell_pwd",
        Scenario::DeferredMcpToolRoundtrip => "req_deferred_mcp_tool_roundtrip",
        Scenario::SubagentDelegationParent => "req_subagent_delegation_parent",
        Scenario::SubagentCalcChild => "req_subagent_calc_child",
        Scenario::SubagentWorkflow => "req_subagent_workflow",
        Scenario::SubagentWorkflowChild => "req_subagent_workflow_child",
        Scenario::SubagentEventsSync => "req_subagent_events_sync",
        Scenario::SubagentEventsSyncSlow => "req_subagent_events_sync_slow",
        Scenario::SubagentEventsBackground => "req_subagent_events_background",
        Scenario::SubagentEventsNested => "req_subagent_events_nested",
        Scenario::SubagentEventsCancel => "req_subagent_events_cancel",
        Scenario::SubagentToolChild => "req_subagent_tool_child",
        Scenario::SubagentNestChild => "req_subagent_nest_child",
        Scenario::SubagentSlowChild => "req_subagent_slow_child",
        Scenario::SubagentEventsCancelTool => "req_subagent_events_cancel_tool",
        Scenario::SubagentSleepChild => "req_subagent_sleep_child",
    }
}

fn http_response(status: &str, content_type: &str, body: &str, headers: &[(&str, &str)]) -> String {
    let mut extra_headers = String::new();
    for (name, value) in headers {
        use std::fmt::Write as _;
        write!(&mut extra_headers, "{name}: {value}\r\n").expect("header write should succeed");
    }
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn text_message_response(id: &str, text: &str) -> MessageResponse {
    MessageResponse {
        id: id.to_string(),
        kind: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![OutputContentBlock::Text {
            text: text.to_string(),
        }],
        model: DEFAULT_MODEL.to_string(),
        stop_reason: Some("end_turn".to_string()),
        stop_sequence: None,
        usage: Usage {
            input_tokens: 10,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            output_tokens: 6,
            ..Usage::default()
        },
        request_id: None,
        gateway_request_id: None,
    }
}

fn text_message_response_with_usage(
    id: &str,
    text: &str,
    input_tokens: u32,
    output_tokens: u32,
) -> MessageResponse {
    MessageResponse {
        id: id.to_string(),
        kind: "message".to_string(),
        role: "assistant".to_string(),
        content: vec![OutputContentBlock::Text {
            text: text.to_string(),
        }],
        model: DEFAULT_MODEL.to_string(),
        stop_reason: Some("end_turn".to_string()),
        stop_sequence: None,
        usage: Usage {
            input_tokens,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            output_tokens,
            ..Usage::default()
        },
        request_id: None,
        gateway_request_id: None,
    }
}

fn tool_message_response(
    id: &str,
    tool_id: &str,
    tool_name: &str,
    input: Value,
) -> MessageResponse {
    tool_message_response_many(
        id,
        &[ToolUseMessage {
            tool_id,
            tool_name,
            input,
        }],
    )
}

struct ToolUseMessage<'a> {
    tool_id: &'a str,
    tool_name: &'a str,
    input: Value,
}

fn tool_message_response_many(id: &str, tool_uses: &[ToolUseMessage<'_>]) -> MessageResponse {
    MessageResponse {
        id: id.to_string(),
        kind: "message".to_string(),
        role: "assistant".to_string(),
        content: tool_uses
            .iter()
            .map(|tool_use| OutputContentBlock::ToolUse {
                id: tool_use.tool_id.to_string(),
                name: tool_use.tool_name.to_string(),
                input: tool_use.input.clone(),
                thought_signature: None,
            })
            .collect(),
        model: DEFAULT_MODEL.to_string(),
        stop_reason: Some("tool_use".to_string()),
        stop_sequence: None,
        usage: Usage {
            input_tokens: 10,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            output_tokens: 3,
            ..Usage::default()
        },
        request_id: None,
        gateway_request_id: None,
    }
}

/// Completed answer with intentional empty code rows for spacing acceptance.
pub const SPACING_FINAL: &str =
    "Spacing done.\n\n```text\nCODE_START\n\n\nCODE_END\n```\n\nSpacing end.";

/// Markdown document exercising the terminal renderer's block-spacing and
/// list-marker rules: an adjacent label+list (must bind), a heading (exactly
/// one blank line before it), an author-written blank line before a list
/// (must survive), a bullet nested under an ordered item (must align under
/// the parent's text), and a nested list with a following sibling (no blank
/// hole). Consumed by `pty_raw_mode_line_endings.rs`.
pub const MARKDOWN_SHOWCASE_DOC: &str = "Intro:\n- alpha\n- beta\n\n## Section\n\nAfter blank:\n\n- gamma\n\n1. parent\n   - child\n\n- outer\n  - inner\n- second\n\nDone.";

/// Deterministic terminal-column and semantic-style fixture for PTY acceptance.
pub const UNICODE_SHOWCASE_DOC: &str = "CJK:界界界界界界界界界界界界界界界界界界界界界界界界界界界界界界\n\nEmoji:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa👩🏽‍💻END\n\nCombining:aaaaaaaaaaaaaaaaaaaaaaaaaaaae\u{301}END\n\n| Key | Value |\n| --- | --- |\n| 中文 | 通过 |\n| ASCII | ok |\n\n[LINK](https://example.com) and `CODE`\n\nUnicode done.";

/// Long styled lists shared by streamed and resumed terminal acceptance.
pub const LIST_WRAP_DOC: &str = "9. ListWrap: `ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz界界界界👩🏽‍💻END`\n   - NestedWrap: **ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyzEND**\n10. NextWrap: `ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyzEND`";

/// Source samples also rendered by the pinned Codex highlighter for PTY comparison.
pub const CODEX_BASH_SINGLE: &str = r#"echo "CODEX_SINGLE_LINE_OUTPUT""#;
pub const CODEX_BASH_MULTI: &str =
    "# Shell colors\necho \"CODEX_SHELL_OUTPUT\"\necho \"MULTILINE\nCONTINUATION\"";

fn codex_bash_input(request: &MessageRequest) -> Option<(&'static str, Value)> {
    let (id, command) = match latest_tool_result(request) {
        None => ("toolu_color_bash_single", CODEX_BASH_SINGLE),
        Some((output, false)) if output.contains("CODEX_SINGLE_LINE_OUTPUT") => {
            ("toolu_color_bash_multi", CODEX_BASH_MULTI)
        }
        Some(_) => return None,
    };
    Some((id, json!({"command": command})))
}

/// Source samples also rendered by the pinned Codex highlighter for PTY comparison.
pub const CODEX_COLORS_SHOWCASE_DOC: &str = include_str!("fixtures/codex-colors.md");

/// Repeated highlighted turns for release process measurements.
pub const SYNTAX_SHOWCASE_DOC: &str = r#"Theme prose.

# ThemeHeadingOne
## ThemeHeadingTwo **ThemeHeadingStrong**
### ThemeHeadingThree
#### ThemeHeadingFour
##### ThemeHeadingFive
###### ThemeHeadingSix

**ThemeStrong** *ThemeEmphasis* ~~ThemeStrike~~

**OuterStrong *ThemeStrongEmphasis* ThemeStrongAfter**

*OuterEmphasis **ThemeEmphasisStrong** ThemeEmphasisAfter*

- ThemeUnordered
- `~/.zshrc.bak-20261001`
- `~/.config/scode/credentials.bak`

Inline `ThemeInline` and **`ThemeBoldCode`**.

[ThemeWeb](https://example.com/reference)

**[ThemeStrongLink](https://example.com/strong)**

[**ThemeLinkStrong**](https://example.com/link-strong)

[ThemePath](./src/main.rs:42) and [src/lib.rs](./src/lib.rs)

**[./src/strong.rs](./src/strong.rs)**

1. ThemeOrdered

> ThemeQuote **ThemeQuoteStrong** *ThemeQuoteEmphasis* `ThemeQuoteCode`

```rust,no_run
// ThemeComment
struct ThemeType;
fn palette_probe(count: usize) -> bool {
    let message = "ThemeString";
    count >= 42 && !message.is_empty()
}
```

```python3
# PythonComment
def python_probe(count):
    return "PythonString" if count > 7 else None
```

```json
{"theme_key": "JsonString", "count": 42, "ready": true}
```

```typescript
const typed_probe: string = "TypedString";
```

```unknown-language
plain_identifier <opaque> 42
```

```diff
@@ -1 +1 @@
-removed_value
+added_value
```

Highlight done."#;

fn syntax_limits_doc() -> String {
    format!(
        "Limit probe.\n\n```rust\n{}\nfn limit_probe() {{}}\n```\n\nLimit done.",
        "x".repeat(4097)
    )
}

/// Stream `MARKDOWN_SHOWCASE_DOC` as several text deltas with boundaries that
/// deliberately fall mid-line, so the CLI's blank-line chunker — not the
/// delta framing — decides how the renderer sees the text.
fn markdown_showcase_sse(document: &str) -> String {
    let mut body = String::new();
    append_sse(
        &mut body,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_markdown_showcase",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": DEFAULT_MODEL,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": usage_json(11, 0)
            }
        }),
    );
    append_sse(
        &mut body,
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""}
        }),
    );
    // Cut roughly every 25 bytes at char boundaries — mid-word, mid-line.
    let mut rest = document;
    while !rest.is_empty() {
        let mut cut = rest.len().min(25);
        while !rest.is_char_boundary(cut) {
            cut += 1;
        }
        let (delta, tail) = rest.split_at(cut);
        rest = tail;
        append_sse(
            &mut body,
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": delta}
            }),
        );
    }
    append_sse(
        &mut body,
        "content_block_stop",
        json!({
            "type": "content_block_stop",
            "index": 0
        }),
    );
    append_sse(
        &mut body,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": usage_json(11, 60)
        }),
    );
    append_sse(&mut body, "message_stop", json!({"type": "message_stop"}));
    body
}

fn streaming_text_sse() -> String {
    let mut body = String::new();
    append_sse(
        &mut body,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_streaming_text",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": DEFAULT_MODEL,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": usage_json(11, 0)
            }
        }),
    );
    append_sse(
        &mut body,
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""}
        }),
    );
    append_sse(
        &mut body,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "Mock streaming "}
        }),
    );
    append_sse(
        &mut body,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "says hello from the parity harness."}
        }),
    );
    append_sse(
        &mut body,
        "content_block_stop",
        json!({
            "type": "content_block_stop",
            "index": 0
        }),
    );
    append_sse(
        &mut body,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": usage_json(11, 8)
        }),
    );
    append_sse(&mut body, "message_stop", json!({"type": "message_stop"}));
    body
}

/// A `thinking` block followed by a text block.
///
/// The thinking deltas are deliberately not line-aligned: one carries an
/// embedded newline and the next resumes mid-sentence, because the renderer
/// writes reasoning to the terminal on every delta and the failures worth
/// catching (a spinner clear landing mid-line, a lost margin, a dim run left
/// open) only appear at those boundaries. A `signature_delta` closes the block,
/// matching what the real API sends.
fn thinking_then_text_sse(intro: Option<&str>) -> String {
    let mut body = String::new();
    append_sse(
        &mut body,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_thinking_then_text",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": DEFAULT_MODEL,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": usage_json(12, 0)
            }
        }),
    );
    let index = usize::from(intro.is_some());
    if let Some(text) = intro {
        append_text_sse(&mut body, 0, &[text]);
    }
    append_sse(
        &mut body,
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "thinking", "thinking": "", "signature": null}
        }),
    );
    for chunk in [
        "Reasoning step one.\nReasoning ",
        "step two continues the same line.",
    ] {
        append_sse(
            &mut body,
            "content_block_delta",
            json!({
                "type": "content_block_delta",
                "index": index,
                "delta": {"type": "thinking_delta", "thinking": chunk}
            }),
        );
    }
    append_sse(
        &mut body,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "signature_delta", "signature": "sig_mock_thinking"}
        }),
    );
    append_sse(
        &mut body,
        "content_block_stop",
        json!({"type": "content_block_stop", "index": index}),
    );
    append_text_sse(&mut body, index + 1, &["The answer follows the reasoning."]);
    append_sse(
        &mut body,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": usage_json(12, 9)
        }),
    );
    append_sse(&mut body, "message_stop", json!({"type": "message_stop"}));
    body
}

fn tool_use_sse(tool_id: &str, tool_name: &str, partial_json_chunks: &[&str]) -> String {
    tool_uses_sse_with_context(
        &[ToolUseSse {
            tool_id,
            tool_name,
            partial_json_chunks,
        }],
        12,
    )
}

/// Context (`input_tokens`) reported by the [`Scenario::ToolLoopContextGrowth`]
/// tool-use response: above the runtime's auto-compact threshold for the
/// mock's 200K / 64K model (`200K - 64K - 13K = 123K`), below the window.
pub const TOOL_LOOP_GROWTH_CONTEXT_TOKENS: u32 = 150_000;

/// [`tool_use_sse`] with an explicit reported context size, for scenarios
/// that drive the runtime's usage-based auto-compaction.
fn tool_use_sse_with_context(
    tool_id: &str,
    tool_name: &str,
    partial_json_chunks: &[&str],
    input_tokens: u32,
) -> String {
    tool_uses_sse_with_context(
        &[ToolUseSse {
            tool_id,
            tool_name,
            partial_json_chunks,
        }],
        input_tokens,
    )
}

struct ToolUseSse<'a> {
    tool_id: &'a str,
    tool_name: &'a str,
    partial_json_chunks: &'a [&'a str],
}

fn tool_uses_sse(tool_uses: &[ToolUseSse<'_>]) -> String {
    tool_uses_sse_with_context(tool_uses, 12)
}

fn tool_uses_sse_with_context(tool_uses: &[ToolUseSse<'_>], input_tokens: u32) -> String {
    tool_uses_sse_with_prelude(tool_uses, input_tokens, None)
}

fn tool_uses_sse_with_prelude(
    tool_uses: &[ToolUseSse<'_>],
    input_tokens: u32,
    prelude: Option<&str>,
) -> String {
    tool_uses_sse_with_text(tool_uses, input_tokens, prelude, &[])
}

fn tool_uses_sse_with_text(
    tool_uses: &[ToolUseSse<'_>],
    input_tokens: u32,
    prelude: Option<&str>,
    postlude: &[&str],
) -> String {
    tool_uses_sse_with_blocks(tool_uses, input_tokens, prelude, postlude, &[])
}

fn tool_uses_sse_with_blocks(
    tool_uses: &[ToolUseSse<'_>],
    input_tokens: u32,
    prelude: Option<&str>,
    postlude: &[&str],
    thinking: &[(String, String)],
) -> String {
    let mut body = String::new();
    let message_id = tool_uses.first().map_or_else(
        || "msg_tool_use".to_string(),
        |tool_use| format!("msg_{}", tool_use.tool_id),
    );
    append_sse(
        &mut body,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": message_id,
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": DEFAULT_MODEL,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": usage_json(input_tokens, 0)
            }
        }),
    );
    append_thinking_sse(&mut body, thinking);
    if let Some(text) = prelude {
        append_text_sse(&mut body, thinking.len(), &[text]);
    }
    for (index, tool_use) in tool_uses.iter().enumerate() {
        let index = index + thinking.len() + usize::from(prelude.is_some());
        append_sse(
            &mut body,
            "content_block_start",
            json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": tool_use.tool_id,
                    "name": tool_use.tool_name,
                    "input": {}
                }
            }),
        );
        for chunk in tool_use.partial_json_chunks {
            append_sse(
                &mut body,
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": {"type": "input_json_delta", "partial_json": chunk}
                }),
            );
        }
        append_sse(
            &mut body,
            "content_block_stop",
            json!({
                "type": "content_block_stop",
                "index": index
            }),
        );
    }
    if !postlude.is_empty() {
        append_text_sse(
            &mut body,
            tool_uses.len() + thinking.len() + usize::from(prelude.is_some()),
            postlude,
        );
    }
    append_sse(
        &mut body,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": "tool_use", "stop_sequence": null},
            "usage": usage_json(input_tokens, 4)
        }),
    );
    append_sse(&mut body, "message_stop", json!({"type": "message_stop"}));
    body
}

fn append_thinking_sse(body: &mut String, thinking: &[(String, String)]) {
    for (index, (text, signature)) in thinking.iter().enumerate() {
        append_sse(
            body,
            "content_block_start",
            json!({
                "type":"content_block_start", "index":index,
                "content_block":{"type":"thinking", "thinking":"", "signature":null}
            }),
        );
        append_sse(
            body,
            "content_block_delta",
            json!({
                "type":"content_block_delta", "index":index,
                "delta":{"type":"thinking_delta", "thinking":text}
            }),
        );
        append_sse(
            body,
            "content_block_delta",
            json!({
                "type":"content_block_delta", "index":index,
                "delta":{"type":"signature_delta", "signature":signature}
            }),
        );
        append_sse(
            body,
            "content_block_stop",
            json!({"type":"content_block_stop", "index":index}),
        );
    }
}

fn append_text_sse(body: &mut String, index: usize, chunks: &[&str]) {
    append_sse(
        body,
        "content_block_start",
        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
    );
    for text in chunks {
        append_sse(
            body,
            "content_block_delta",
            json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
        );
    }
    append_sse(
        body,
        "content_block_stop",
        json!({"type":"content_block_stop","index":index}),
    );
}

/// Exercise a real HTTP stream: initial wait, steady progress beyond three
/// seconds, a pause beyond the stall threshold, then a new delta and completion.
fn spinner_activity_stream() -> Vec<(Duration, String)> {
    let template = final_text_sse("");
    let (prefix, rest) = template.split_once("event: content_block_delta").unwrap();
    let (_, suffix) = rest.split_once("event: content_block_stop").unwrap();
    let mut chunks = vec![(Duration::ZERO, prefix.to_string())];
    for index in 0..6 {
        let mut delta = String::new();
        append_sse(
            &mut delta,
            "content_block_delta",
            json!({
                "type": "content_block_delta", "index": 0,
                "delta": {"type": "text_delta", "text": if index == 5 { "resumed" } else { "progress " }}
            }),
        );
        let millis = match index {
            0 => 4000,
            5 => 4500,
            _ => 1000,
        };
        chunks.push((Duration::from_millis(millis), delta));
    }
    chunks.push((
        Duration::from_secs(2),
        format!("event: content_block_stop{suffix}"),
    ));
    chunks
}

fn final_text_sse(text: &str) -> String {
    let mut body = String::new();
    append_sse(
        &mut body,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": unique_message_id(),
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": DEFAULT_MODEL,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": usage_json(14, 0)
            }
        }),
    );
    append_sse(
        &mut body,
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""}
        }),
    );
    append_sse(
        &mut body,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text}
        }),
    );
    append_sse(
        &mut body,
        "content_block_stop",
        json!({
            "type": "content_block_stop",
            "index": 0
        }),
    );
    append_sse(
        &mut body,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": usage_json(14, 7)
        }),
    );
    append_sse(&mut body, "message_stop", json!({"type": "message_stop"}));
    body
}

fn final_text_sse_with_usage(text: &str, input_tokens: u32, output_tokens: u32) -> String {
    let mut body = String::new();
    append_sse(
        &mut body,
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": unique_message_id(),
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": DEFAULT_MODEL,
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {
                    "input_tokens": input_tokens,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 0,
                    "output_tokens": 0
                }
            }
        }),
    );
    append_sse(
        &mut body,
        "content_block_start",
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {"type": "text", "text": ""}
        }),
    );
    append_sse(
        &mut body,
        "content_block_delta",
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": text}
        }),
    );
    append_sse(
        &mut body,
        "content_block_stop",
        json!({
            "type": "content_block_stop",
            "index": 0
        }),
    );
    append_sse(
        &mut body,
        "message_delta",
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn", "stop_sequence": null},
            "usage": {
                "input_tokens": input_tokens,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": output_tokens
            }
        }),
    );
    append_sse(&mut body, "message_stop", json!({"type": "message_stop"}));
    body
}

/// Append one JSON SSE event for the mock service and external protocol fixtures.
pub fn append_sse(buffer: &mut String, event: &str, payload: impl std::borrow::Borrow<Value>) {
    use std::fmt::Write as _;
    let payload = payload.borrow();
    writeln!(buffer, "event: {event}").expect("event write should succeed");
    writeln!(buffer, "data: {payload}").expect("payload write should succeed");
    buffer.push('\n');
}

fn usage_json(input_tokens: u32, output_tokens: u32) -> Value {
    json!({
        "input_tokens": input_tokens,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "output_tokens": output_tokens
    })
}

fn unique_message_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    format!("msg_{nanos}")
}

fn extract_read_content(tool_output: &str) -> String {
    serde_json::from_str::<Value>(tool_output)
        .ok()
        .and_then(|value| {
            value
                .get("file")
                .and_then(|file| file.get("content"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| tool_output.trim().to_string())
}

#[allow(clippy::cast_possible_truncation)]
fn extract_num_matches(tool_output: &str) -> usize {
    serde_json::from_str::<Value>(tool_output)
        .ok()
        .and_then(|value| value.get("numMatches").and_then(Value::as_u64))
        .unwrap_or(0) as usize
}

fn extract_file_path(tool_output: &str) -> String {
    serde_json::from_str::<Value>(tool_output)
        .ok()
        .and_then(|value| {
            value
                .get("filePath")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| tool_output.trim().to_string())
}

fn extract_bash_stdout(tool_output: &str) -> String {
    serde_json::from_str::<Value>(tool_output)
        .ok()
        .and_then(|value| {
            value
                .get("stdout")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| tool_output.trim().to_string())
}

fn extract_plugin_message(tool_output: &str) -> String {
    serde_json::from_str::<Value>(tool_output)
        .ok()
        .and_then(|value| {
            value
                .get("input")
                .and_then(|input| input.get("message"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| tool_output.trim().to_string())
}

/// Confirms the MCP `echo` tool's output round-tripped back through the
/// NDJSON stdio transport and the nested-runtime `block_on_isolated`
/// bridge. The mock MCP server echoes `echo:{text}`, so a successful
/// roundtrip carries `echo:hello from mcp parity` in the tool-result JSON
/// (`call_tool` pretty-prints the JSON-RPC `result`, whose first content
/// block holds the echoed text).
fn mcp_echo_verdict(tool_output: &str) -> String {
    serde_json::from_str::<Value>(tool_output)
        .ok()
        .and_then(|value| {
            value
                .get("content")
                .and_then(Value::as_array)
                .and_then(|blocks| blocks.first())
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "echo MISSING".to_string())
}

/// Long source rows exercise both syntax and wrapped diff backgrounds.
pub const CODEX_DIFF_OLD: &str = r#"    let old_message = "OLD_MARKER source text stays selectable across the wrapped diff continuation, including punctuation: $HOME and ~/.zshrc";"#;
pub const CODEX_DIFF_NEW: &str = r#"    let new_message = "NEW_MARKER source text stays selectable across the wrapped diff continuation, including punctuation: $HOME and ~/.zshrc";"#;
// The marker is returned only when the runtime supplies both the instruction and
// a tool-free wire request. Without either, the PTY regression cannot pass.
fn step_budget_answer(request: &MessageRequest) -> Option<String> {
    let messages =
        serde_json::to_string(&request.messages.last()).expect("serialize mock messages");
    if serde_json::to_string(&request.messages)
        .unwrap()
        .contains("STEP_BUDGET_VIOLATION")
    {
        return None;
    }
    if messages.contains("The computation step limit (") {
        let valid = request.tools.as_ref().is_none_or(Vec::is_empty)
            && request.tool_choice.is_none()
            && messages.contains("suggest concrete next steps")
            && latest_tool_result(request).is_some();
        Some(if valid { "Step budget reached. Existing results retained. Next steps: discuss continuing with the user." } else { "Invalid step budget finalization request" }.into())
    } else {
        None
    }
}

fn step_budget_tool_id(request: &MessageRequest) -> String {
    let count = request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| matches!(block, InputContentBlock::ToolUse { .. }))
        .count();
    format!("toolu_budget_{count}")
}
