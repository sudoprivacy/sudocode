use std::collections::BTreeSet;
use std::fmt::{self, Write};

use crate::conversation::ApiClient;
use crate::session::{ContentBlock, ConversationMessage, MessageRole, Session};
use crate::usage::{TokenUsage, UsageAggregation};

const COMPACT_CONTINUATION_PREAMBLE: &str =
    "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n";
const COMPACT_RECENT_MESSAGES_NOTE: &str = "Recent messages are preserved verbatim.";
const COMPACT_DIRECT_RESUME_INSTRUCTION: &str = "Continue the conversation from where it left off without asking the user any further questions. Resume directly — do not acknowledge the summary, do not recap what was happening, and do not preface with continuation text.";

// ---------------------------------------------------------------------------
// Rolling checkpoint prompt
// ---------------------------------------------------------------------------

const NO_TOOLS_PREAMBLE: &str = "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\n\
- Do NOT use Read, Bash, Grep, Glob, Edit, Write, or ANY other tool.\n\
- You already have all the context you need in the conversation above.\n\
- Tool calls will be REJECTED and will waste your only turn — you will fail the task.\n\
- Your entire response must be plain text: a <summary> block.\n\n";

/// The prompt and observable section positions share a single outline.
pub(crate) const SUMMARY_SECTIONS: &[&str] = &[
    "1. Primary Request and Intent",
    "2. Key Technical Concepts",
    "3. Files and Code",
    "4. Errors and Fixes",
    "5. Pending Tasks",
    "6. Current Work",
    "7. Next Step",
    "8. Critical Context",
];

static BASE_COMPACT_PROMPT: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!("Create a concise checkpoint for continuing this coding task. Aim to keep the entire summary within 8,000 tokens while preserving the information needed to continue the task. Output only a <summary> block with these sections, using short bullets and (none) for empty sections:\n\n{}\n\nPreserve exact paths, commands, identifiers, important code fragments, user corrections, constraints and decisions with their rationale. Distinguish completed work from pending work. Keep the latest request and next action precise. If the conversation contains a previous summary, consolidate it with the newer history: retain still-valid facts, remove superseded details, and never copy the previous summary wholesale. Do not perform the task or call tools.", SUMMARY_SECTIONS.join("\n"))
});

const NO_TOOLS_TRAILER: &str =
    "\n\nREMINDER: Do NOT call any tools. Respond with plain text only — \
a <summary> block. \
Tool calls will be rejected and you will fail the task.";

const COMPACTION_SYSTEM_PROMPT: &str =
    "You are a helpful AI assistant tasked with summarizing conversations.";

/// Fixed compaction output ceiling, with room to finish an 8,000-token target
/// summary. Providers may impose a smaller output limit.
pub const COMPACT_MAX_OUTPUT_TOKENS: u32 = 12_000;

/// Base buffer subtracted from context window when computing the auto-compact
/// threshold. Scaled by [`autocompact_buffer_tokens`] for large context
/// windows — see CC's `getAutocompactBufferTokens()`.
pub const AUTOCOMPACT_BUFFER_TOKENS: u32 = 13_000;

/// Context-aware autocompact buffer. Larger context windows need more
/// headroom because a single turn can produce proportionally more tokens
/// (longer model outputs + larger tool results).
///
/// Matches CC's `getAutocompactBufferTokens()`:
/// - 800K+ context → 50K buffer
/// - 400K+ context → 30K buffer
/// - else → 13K (base constant)
#[must_use]
pub fn autocompact_buffer_tokens(model: &str) -> u32 {
    let context_window = crate::model_capabilities::context_window_or_default(model);
    if context_window >= 800_000 {
        50_000
    } else if context_window >= 400_000 {
        30_000
    } else {
        AUTOCOMPACT_BUFFER_TOKENS
    }
}

/// The numbers the context-window guard subtracts from the model's window,
/// and the arithmetic that turns them into a history budget.
///
/// Two signals get compared against this budget and they are in different
/// units: a local estimate of the conversation (history only —
/// [`Self::history_budget`]) and the context the provider reported for the
/// latest response (system prompt and tool definitions included —
/// [`Self::reported_context_budget`]). Keep them apart; mixing them
/// double-counts or drops the request overhead.
///
/// Two callers need this and they sit in different crates: the per-turn
/// preflight in the engine host (which knows the provider's output
/// reservation and the rendered tool definitions) and the in-turn check in
/// the runtime tool loop (which does not). Sharing the struct keeps one
/// formula while each layer supplies the inputs it actually has — see
/// [`ApiClient::context_budget`](crate::conversation::ApiClient::context_budget).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextBudget {
    /// The model's full context window.
    pub context_limit: usize,
    /// Output space reserved for the response that has not been generated yet.
    pub max_output_tokens: usize,
    /// Rendered system prompt + tool definitions: present on every request and
    /// not something compaction can shrink.
    pub overhead_tokens: usize,
    /// Headroom so a turn that grows while it runs does not land exactly on
    /// the limit. Zero when checking the hard limit rather than the trigger.
    pub buffer_tokens: usize,
}

impl ContextBudget {
    /// Tokens of history that still fit, buffer included.
    ///
    /// Compare this against a *local estimate* of the conversation — the
    /// estimate covers history only, so the overhead is subtracted here.
    #[must_use]
    pub fn history_budget(&self) -> usize {
        self.context_limit
            .saturating_sub(self.max_output_tokens + self.overhead_tokens + self.buffer_tokens)
    }

    /// Include the buffer and reject negative capacity instead of treating it as zero.
    #[must_use]
    pub fn fits_buffered(&self, history_tokens: usize) -> bool {
        history_tokens
            .checked_add(self.max_output_tokens)
            .and_then(|tokens| tokens.checked_add(self.overhead_tokens))
            .and_then(|tokens| tokens.checked_add(self.buffer_tokens))
            .is_some_and(|tokens| tokens <= self.context_limit)
    }

    /// Tokens of *provider-reported* context that still fit, buffer included.
    ///
    /// Compare this against a number that came back from the provider
    /// (`input_tokens` + cache reads + cache writes). That number already
    /// counts the system prompt and the tool definitions, so unlike
    /// [`Self::history_budget`] the overhead must not be subtracted again —
    /// doing so would trigger a compaction one overhead's worth of tokens
    /// early on every model.
    #[must_use]
    pub fn reported_context_budget(&self) -> usize {
        self.context_limit
            .saturating_sub(self.max_output_tokens + self.buffer_tokens)
    }

    /// Whether `estimated_tokens` of history fits under the hard limit. The
    /// buffer is deliberately not applied here: this is the question "would
    /// the provider accept this request", not "should we compact first".
    #[must_use]
    pub fn fits(&self, estimated_tokens: usize) -> bool {
        estimated_tokens + self.overhead_tokens + self.max_output_tokens <= self.context_limit
    }
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// The marker every terminal compaction failure carries, and the ONLY spelling
/// of it. Upper layers (the ACP renderer's user-facing message and JSON-RPC
/// mapping) recognize a compaction failure by this substring, so a copy that
/// drifts would silently stop matching.
pub const COMPACTION_FAILED: &str = "Context compaction failed";

/// Errors specific to the compaction subsystem.
#[derive(Debug)]
pub enum CompactionError {
    /// The API client does not support LLM-based compaction (default impl).
    NotSupported,
    /// The session is too small to compact.
    NothingToCompact,
    /// The LLM call failed.
    ApiError(String),
    /// Empty, incomplete, or non-shrinking replacement.
    InvalidSummary(String),
    /// A replacement could not be durably saved.
    Persistence(String),
    /// A failure the caller must treat as terminal for the turn. Carries the
    /// underlying error already rendered, so it is never re-decorated: the
    /// inner variant keeps its own class name and its single
    /// "history preserved" tail.
    Failed(String),
}

impl CompactionError {
    /// Mark a failure terminal without restating what it was. Idempotent: an
    /// error that already carries the marker is returned unchanged.
    #[must_use]
    pub fn into_terminal(self) -> Self {
        let rendered = self.to_string();
        if rendered.contains(COMPACTION_FAILED) {
            return self;
        }
        Self::Failed(rendered)
    }
}

impl fmt::Display for CompactionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported => write!(f, "compaction not supported by this API client"),
            Self::NothingToCompact => write!(f, "session too small to compact"),
            Self::ApiError(msg) => write!(f, "compaction API error: {msg}; history preserved"),
            Self::InvalidSummary(msg) => {
                write!(f, "invalid compaction summary: {msg}; history preserved")
            }
            Self::Persistence(msg) => {
                write!(f, "compaction persistence failed: {msg}; history preserved")
            }
            Self::Failed(msg) => write!(f, "{COMPACTION_FAILED}: {msg}"),
        }
    }
}

impl std::error::Error for CompactionError {}

// ---------------------------------------------------------------------------
// Compaction config & result
// ---------------------------------------------------------------------------

/// Thresholds controlling when and how a session is compacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionConfig {
    pub preserve_recent_messages: usize,
    pub max_estimated_tokens: usize,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            preserve_recent_messages: 4,
            max_estimated_tokens: 10_000,
        }
    }
}

impl CompactionConfig {
    /// Retain a token-priced suffix, with the configured message floor and
    /// complete tool exchanges. The checkpoint planner may relax this floor
    /// when retained image results leave no room for a useful summary. A
    /// single exchange is never split.
    #[must_use]
    pub fn with_token_retention(mut self, session: &Session, tokens: usize) -> Self {
        let mut accumulated = 0;
        let count = session
            .messages
            .iter()
            .rev()
            .take_while(|message| {
                if accumulated >= tokens {
                    return false;
                }
                accumulated += estimate_message_tokens(message);
                true
            })
            .count();
        self.preserve_recent_messages = self.preserve_recent_messages.max(count);
        self
    }
}

/// A failed or unnecessary attempt must return the original transcript intact.
#[must_use]
pub fn unchanged_compaction(session: &Session) -> CompactionResult {
    CompactionResult {
        summary: String::new(),
        formatted_summary: String::new(),
        compacted_session: session.clone(),
        removed_message_count: 0,
        summary_source: CompactionSummarySource::Llm,
        report: None,
        source_revision: None,
        agent_description: None,
    }
}

/// Trim only oversized tool text. The caller stages this on a clone and
/// archives the original before committing. Keep identifiers and error flags.
pub fn prune_tool_results(session: &mut Session) -> usize {
    let mut pruned = 0;
    for message in &mut session.messages {
        let before = pruned;
        for block in &mut message.blocks {
            if let ContentBlock::ToolResult {
                tool_name, output, ..
            } = block
            {
                // ToolSearch JSON is also consumed by deferred-schema routing.
                if matches!(tool_name.as_str(), "ToolSearch" | "tool_search") {
                    continue;
                }
                let chars: Vec<char> = output.chars().collect();
                if chars.len() > 8_192 {
                    *output = chars[..4_096].iter().collect::<String>()
                        + "\n\n[... tool result middle pruned; original retained in pre-compaction transcript ...]\n\n"
                        + &chars[chars.len() - 1_024..].iter().collect::<String>();
                    pruned += 1;
                }
            }
        }
        if pruned > before {
            if let Some(identity) = &mut message.history {
                std::sync::Arc::make_mut(identity).id = uuid::Uuid::new_v4().to_string();
            }
        }
    }
    if pruned > 0 {
        session.record_context_replacement();
    }
    pruned
}

/// Completion validity belongs to the checkpoint policy, not the transport.
pub(crate) fn validate_completion(
    response: crate::conversation::TextCompletion,
) -> Result<String, crate::conversation::RuntimeError> {
    use crate::conversation::RuntimeError;
    if matches!(
        response.stop_reason.as_deref(),
        Some("max_tokens" | "length" | "incomplete")
    ) && !crate::agent_description::cut_after_checkpoint(&response.text)
    {
        return Err(RuntimeError::invalid_compaction_summary(
            "compaction summary was truncated at the output limit",
        ));
    }
    if response.has_tool_calls {
        return Err(RuntimeError::invalid_compaction_summary(
            "compaction returned tool calls instead of a complete checkpoint",
        ));
    }
    if response.text.trim().is_empty() {
        return Err(RuntimeError::invalid_compaction_summary(
            "compaction returned no summary text",
        ));
    }
    Ok(response.text)
}

/// Validate the actual framed replacement, not just the raw model response.
fn validate_summary(summary: &str, removed: &[ConversationMessage]) -> Result<(), CompactionError> {
    let text = format_compact_summary(summary);
    if text.trim().is_empty() || text.trim() == "Summary:" {
        return Err(CompactionError::InvalidSummary("empty text".into()));
    }
    if summary.contains("<summary>") && !summary.contains("</summary>") {
        return Err(CompactionError::InvalidSummary("unclosed summary".into()));
    }
    let replacement =
        ConversationMessage::user_text(get_compact_continuation_message(summary, true, true, None));
    let before: usize = removed.iter().map(estimate_message_tokens).sum();
    if estimate_message_tokens(&replacement) >= before {
        return Err(CompactionError::InvalidSummary(
            "replacement does not reduce context".into(),
        ));
    }
    Ok(())
}

/// Which path produced a [`CompactionResult`]'s summary.
///
/// The local heuristic summary is much lossier than the LLM one, so callers
/// surface this to the user instead of reporting a silent downgrade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionSummarySource {
    /// Deterministic shortening of tool output, without a summary call.
    ToolPruning,
    /// The summary came from the LLM compaction call.
    Llm,
    /// The summary came from the local structural heuristic
    /// ([`compact_session_sync`]). `fallback_reason` is set when the LLM
    /// path was attempted first and failed.
    Local { fallback_reason: Option<String> },
}

impl fmt::Display for CompactionSummarySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolPruning => write!(f, "tool output pruning"),
            Self::Llm => write!(f, "llm"),
            Self::Local {
                fallback_reason: None,
            } => write!(f, "local"),
            Self::Local {
                fallback_reason: Some(reason),
            } => write!(f, "local (LLM compaction failed: {reason})"),
        }
    }
}

/// Strict compaction outcomes; every success reaches both the ratio and request budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionOutcome {
    TargetMet,
    Skipped,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CompactionReport {
    pub run_id: String,
    pub before_history: usize,
    pub after_history: usize,
    pub target_history: Option<usize>,
    pub ideal_history: Option<usize>,
    pub source_safe_history_budget: usize,
    pub safe_history_budget: usize,
    pub actual_fixed_overhead: usize,
    pub method: Option<String>,
    pub outcome: CompactionOutcome,
    pub reason: Option<String>,
    pub attempts: usize,
    pub completed_responses: usize,
    pub estimate_source: String,
    /// Elapsed time through candidate validation, before durable installation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

pub(crate) const COMPACTION_POLICY_VERSION: &str = "strict-history-v2-estimator-v1";
const MIN_SUMMARY_HEADROOM: usize = 512;

/// Immutable source, tail and Todo framing reused for all attempts of one run.
pub(crate) struct PreparedCompaction {
    source: Session,
    keep_from: usize,
    pub raw_summary_budget: usize,
    ideal_summary_budget: usize,
    description: Option<crate::agent_description::DescriptionSnapshot>,
}

#[derive(Clone, Copy)]
pub(crate) struct CompactionAttemptOptions<'a> {
    pub custom: Option<&'a str>,
    pub cache_safe: bool,
    pub visible_cap: usize,
    pub quality_retry: bool,
}

impl PreparedCompaction {
    pub fn new(source: &Session, config: CompactionConfig, target: usize, ideal: usize) -> Self {
        let mut keep_from = find_safe_compaction_boundary(
            source,
            source
                .messages
                .len()
                .saturating_sub(config.preserve_recent_messages),
            0,
        );
        let todo = render_todo_continuity_block(source);
        let fixed_cost = |boundary| {
            let framing =
                frozen_continuation("", todo.as_deref(), boundary < source.messages.len());
            estimate_message_tokens(&ConversationMessage::user_text(framing))
                + removed_host_context(source, boundary).map_or(0, estimate_message_tokens)
                + source.messages[boundary..]
                    .iter()
                    .map(estimate_message_tokens)
                    .sum::<usize>()
        };
        let mut fixed = fixed_cost(keep_from);
        // The configured recent-message floor can itself exceed the target
        // when it contains image tool results. Keep the latest complete
        // exchange so an in-flight image remains visible, but allow older
        // image exchanges into the summary when the floor leaves no room for
        // a useful checkpoint. Text-only protected tails retain their floor.
        let latest_exchange =
            find_safe_compaction_boundary(source, source.messages.len().saturating_sub(1), 0);
        let has_retained_image = source.messages[keep_from..].iter().any(|message| {
            message
                .blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::Image { .. }))
        });
        if has_retained_image && fixed.saturating_add(32 + MIN_SUMMARY_HEADROOM) >= target {
            for candidate in keep_from + 1..=latest_exchange {
                if find_safe_compaction_boundary(source, candidate, 0) != candidate {
                    continue;
                }
                keep_from = candidate;
                fixed = fixed_cost(candidate);
                if fixed.saturating_add(32 + MIN_SUMMARY_HEADROOM) < target {
                    break;
                }
            }
        }
        Self {
            source: source.clone(),
            keep_from,
            raw_summary_budget: target.saturating_sub(fixed + 32),
            ideal_summary_budget: ideal.saturating_sub(fixed + 32),
            description: None,
        }
    }

    pub fn with_description(
        mut self,
        description: Option<crate::agent_description::DescriptionSnapshot>,
    ) -> Self {
        self.description = description;
        self
    }

    /// Stop asking for the optional description. `false` when none was asked for.
    pub fn drop_description(&mut self) -> bool {
        self.description.take().is_some()
    }

    pub fn has_source(&self) -> bool {
        self.keep_from > 0
    }

    /// One request only. Retry and provider fallback share the caller's run scope.
    // Keep the preflight, single send and staged candidate in one auditable path.
    #[allow(clippy::too_many_lines)]
    pub async fn attempt<C: ApiClient>(
        &self,
        api: &mut C,
        model: &str,
        system: &crate::prompt::SystemPrompt,
        options: CompactionAttemptOptions<'_>,
    ) -> Result<CompactionResult, crate::conversation::RuntimeError> {
        use crate::conversation::{ApiRequest, RuntimeError};
        let CompactionAttemptOptions {
            custom,
            cache_safe,
            visible_cap: cap,
            quality_retry,
        } = options;
        let model_output_limit =
            crate::model_capabilities::max_output_tokens_or_default(model) as usize;
        let thinking = if cache_safe
            && api.thinking_enabled()
            && crate::model_capabilities::anthropic_thinking_mode(model)
                == crate::model_capabilities::AnthropicThinkingMode::Budgeted
            && crate::model_capabilities::request_max_output_tokens(model)
                > crate::model_capabilities::MIN_THINKING_BUDGET_TOKENS
        {
            crate::model_capabilities::thinking_budget_tokens(model) as usize
        } else {
            0
        };
        let visible_cap = cap
            .min(self.raw_summary_budget)
            .min(COMPACT_MAX_OUTPUT_TOKENS as usize)
            .min(model_output_limit.saturating_sub(thinking));
        if visible_cap == 0 {
            return Err(RuntimeError::new(
                "protected history leaves no summary budget",
            ));
        }
        let mut prompt = build_compaction_prompt_with_metadata(custom, self.description.is_some());
        let _ = write!(prompt, "\n\nThis run requires the entire summary to fit within {visible_cap} tokens. Aim for {} tokens. Preserve all task-critical facts; consolidate redundant history. This is a strict ceiling, including all eight sections and summary tags.", if self.ideal_summary_budget == 0 { visible_cap.min(8_000) } else { self.ideal_summary_budget.min(8_000).min(visible_cap) });
        if quality_retry {
            let _ = write!(prompt, "\nThe preceding checkpoint was rejected. Start again from the full original source above. Remove repetition and superseded details, keep every active constraint and pending action, and aim below {} tokens so the checkpoint closes completely. Do not copy the rejected checkpoint.", visible_cap.min(self.ideal_summary_budget.max(visible_cap * 3 / 4)));
        }
        if let Some(description) = &self.description {
            description.append_instruction(&mut prompt, &self.source.messages[self.keep_from..]);
        }
        let mut request = ApiRequest {
            system_prompt: if cache_safe {
                system.clone()
            } else {
                {
                    let mut p = crate::prompt::SystemPrompt::default();
                    p.append_static_section(COMPACTION_SYSTEM_PROMPT);
                    p
                }
            },
            messages: if cache_safe {
                crate::conversation::replayable_history(
                    &self.source.messages[..self.keep_from],
                    model,
                )
            } else {
                build_compaction_messages(&self.source.messages[..self.keep_from], &prompt)
            },
            trace_id: None,
            pre_compact_discovered_tools: extract_pre_compact_discovered_tools(&self.source),
        };
        let output = visible_cap.saturating_add(thinking);
        if output > model_output_limit {
            return Err(RuntimeError::context_window_blocked(
                "cache-safe summary output reservation exceeds routed model output limit",
            ));
        }
        // A tight summary limit must not also have to hold the description.
        let output = if self.description.is_some() {
            visible_cap
                .saturating_add(crate::agent_description::DESCRIPTION_OUTPUT_TOKENS)
                .min(COMPACT_MAX_OUTPUT_TOKENS as usize)
                .saturating_add(thinking)
                .min(model_output_limit)
        } else {
            output
        };
        if cache_safe {
            request
                .messages
                .push(ConversationMessage::user_text(&prompt));
        }
        let input: usize = request.messages.iter().map(estimate_message_tokens).sum();
        let budget = api.context_budget_for_completion(
            model,
            &request,
            crate::conversation::TextCompletionOptions {
                max_tokens: u32::try_from(output).unwrap_or(u32::MAX),
                include_tools: cache_safe,
                cache_prefix: cache_safe,
                thinking_enabled: cache_safe && api.thinking_enabled(),
            },
        );
        if !budget.fits_buffered(input) {
            return Err(RuntimeError::context_window_blocked(
                "summary request exceeds its context budget; no request sent",
            ));
        }
        let summary = if cache_safe {
            // The client appends the prompt itself.
            request.messages.pop();
            api.send_cache_safe_compaction(
                request,
                &prompt,
                u32::try_from(output).unwrap_or(u32::MAX),
            )
            .await?
        } else {
            api.send_compaction(
                model,
                COMPACTION_SYSTEM_PROMPT,
                request.messages,
                u32::try_from(output).unwrap_or(u32::MAX),
            )
            .await?
        };
        crate::compaction_scope::validating(summary.len());
        let (summary, agent_description) = match &self.description {
            Some(description) => description.split_response(summary),
            None => (summary, None),
        };
        validate_summary(&summary, &self.source.messages[..self.keep_from]).map_err(
            |e| match e {
                CompactionError::InvalidSummary(reason) => {
                    RuntimeError::invalid_compaction_summary(reason)
                }
                error => RuntimeError::invalid_compaction_summary(error.to_string()),
            },
        )?;
        if summary.len() / 4 + 1 > visible_cap {
            return Err(RuntimeError::invalid_compaction_summary(
                "summary exceeds visible output ceiling",
            ));
        }
        // The summary covers frozen history. Rebuild the independent progress
        // block at assembly time, before the caller prices the full candidate.
        let continuation = frozen_continuation(
            &summary,
            render_todo_continuity_block(&self.source).as_deref(),
            self.keep_from < self.source.messages.len(),
        );
        let mut session = self.source.clone();
        session.messages = compacted_messages(&self.source, self.keep_from, continuation);
        session.record_compaction_with_usage(
            summary.clone(),
            self.keep_from,
            aggregate_compaction_usage(
                self.source.compaction.as_ref().and_then(|c| c.usage),
                &self.source.messages[..self.keep_from],
            ),
            extract_pre_compact_discovered_tools(&self.source),
        );
        Ok(CompactionResult {
            formatted_summary: format_compact_summary(&summary),
            summary,
            compacted_session: session,
            removed_message_count: self.keep_from,
            summary_source: CompactionSummarySource::Llm,
            report: None,
            source_revision: None,
            agent_description,
        })
    }
}

/// Preserve the latest exact snapshot when compaction removes its original
/// record. Keeping the whole old prefix would prevent useful compaction.
fn removed_host_context(source: &Session, keep_from: usize) -> Option<&ConversationMessage> {
    source
        .messages
        .iter()
        .enumerate()
        .rev()
        .find(|(_, message)| message.host_context_text().is_some())
        .filter(|(index, _)| *index < keep_from)
        .map(|(_, message)| message)
}

fn compacted_messages(
    source: &Session,
    keep_from: usize,
    continuation: String,
) -> Vec<ConversationMessage> {
    let mut messages = vec![ConversationMessage {
        history: None,
        role: MessageRole::System,
        blocks: vec![ContentBlock::Text { text: continuation }],
        usage: None,
        model: None,
        duration_ms: None,
        inputs: Vec::new(),
    }];
    if let Some(context) = removed_host_context(source, keep_from) {
        // This is a new compacted history, so its writer assigns a new identity.
        let mut context = context.clone();
        context.history = None;
        messages.push(context);
    }
    messages.extend_from_slice(&source.messages[keep_from..]);
    messages
}

fn frozen_continuation(summary: &str, todo: Option<&str>, recent: bool) -> String {
    let mut text = get_compact_continuation_message(summary, false, false, None);
    if let Some(todo) = todo {
        text.push_str("\n\n");
        text.push_str(todo);
    }
    if recent {
        text.push_str("\n\n");
        text.push_str(COMPACT_RECENT_MESSAGES_NOTE);
    }
    text.push('\n');
    text.push_str(COMPACT_DIRECT_RESUME_INSTRUCTION);
    text
}

/// Result of compacting a session into a summary plus preserved tail messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionResult {
    pub summary: String,
    pub formatted_summary: String,
    pub compacted_session: Session,
    pub removed_message_count: usize,
    pub summary_source: CompactionSummarySource,
    pub report: Option<CompactionReport>,
    /// Durable source observed before this run; checked by the commit owner.
    pub source_revision: Option<String>,
    /// Optional peer metadata; published by the owning runtime after commit.
    pub agent_description: Option<crate::agent_description::DescriptionUpdate>,
}

// ---------------------------------------------------------------------------
// Token estimation (kept from original)
// ---------------------------------------------------------------------------

/// Roughly estimates the token footprint of the current session transcript.
#[must_use]
pub fn estimate_session_tokens(session: &Session) -> usize {
    session.messages.iter().map(estimate_message_tokens).sum()
}

/// Estimate tokens for a single message block.
/// This is useful for preflight checks before sending a request.
#[must_use]
pub fn estimate_block_tokens(block: &ContentBlock) -> usize {
    estimate_single_block_tokens(block)
}

fn estimate_single_block_tokens(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } => text.len() / 4 + 1,
        ContentBlock::Image { data, .. } => estimate_image_tokens(data.len()),
        ContentBlock::ToolUse { name, input, .. } => (name.len() + input.len()) / 4 + 1,
        ContentBlock::ToolResult {
            tool_name, output, ..
        } => (tool_name.len() + output.len()) / 4 + 1,
        ContentBlock::Thinking {
            thinking,
            signature,
        } => thinking.len() / 4 + signature.as_ref().map_or(0, |value| value.len() / 4 + 1),
        ContentBlock::RedactedThinking { data } => data.len() / 4 + 1,
    }
}

/// Estimate vision tokens from encoded image size without treating the base64
/// payload as text. Providers resize large images before tokenizing them.
#[must_use]
pub fn estimate_image_tokens(base64_len: usize) -> usize {
    if base64_len < 50_000 {
        85
    } else if base64_len < 200_000 {
        256
    } else if base64_len < 500_000 {
        512
    } else {
        1_000
    }
}

pub(crate) fn estimate_message_tokens(message: &ConversationMessage) -> usize {
    message
        .blocks
        .iter()
        .map(estimate_single_block_tokens)
        .sum()
}

// ---------------------------------------------------------------------------
// should_compact — simplified; caller decides threshold
// ---------------------------------------------------------------------------

/// Returns `true` when the session exceeds the configured compaction budget.
#[must_use]
pub fn should_compact(session: &Session, config: CompactionConfig) -> bool {
    let start = compacted_summary_prefix_len(session);
    let compactable = &session.messages[start..];

    compactable.len() > config.preserve_recent_messages
        && compactable
            .iter()
            .map(estimate_message_tokens)
            .sum::<usize>()
            >= config.max_estimated_tokens
}

// ---------------------------------------------------------------------------
// format / continuation helpers (kept from original — CC-compatible)
// ---------------------------------------------------------------------------

/// Normalizes a compaction summary into user-facing continuation text.
#[must_use]
pub fn format_compact_summary(summary: &str) -> String {
    let without_analysis = strip_tag_block(summary, "analysis");
    let formatted = if let Some(content) = extract_tag_block(&without_analysis, "summary") {
        without_analysis.replace(
            &format!("<summary>{content}</summary>"),
            &format!("Summary:\n{}", content.trim()),
        )
    } else {
        without_analysis
    };

    collapse_blank_lines(&formatted).trim().to_string()
}

/// Render the current todo list as a `<system-reminder>` block to carry across
/// a compaction boundary, or `None` when the list is empty.
///
/// `TodoWrite` is whole-list-replace with no read tool: the model relies on the
/// list being in its context. Compaction discards the old `TodoWrite` messages,
/// so without this the model would lose the exact list (content + status) and
/// could only recover a lossy prose paraphrase from the summary's "Pending
/// Tasks". Re-injecting the structured list keeps the next `TodoWrite` faithful.
/// Mirrors Claude Code's todo-continuity on compaction.
///
/// Shared: auto-compaction and the `write_plan` clear-context path both call this
/// so a manual "clear context & execute" carries the todo list forward the same
/// way an automatic compaction does.
#[inline]
#[must_use]
pub fn render_todo_continuity_block(session: &Session) -> Option<String> {
    format_todo_continuity_block(&session.current_todos())
}

pub(crate) fn append_todo_items<'a>(
    block: &mut String,
    todos: impl Iterator<Item = &'a crate::todo_store::Todo>,
) {
    for todo in todos {
        let _ = std::fmt::Write::write_fmt(
            block,
            format_args!("- [{}] {}\n", todo.status, todo.content),
        );
    }
}

/// Pure formatter for the todo-continuity block (testable without a store).
/// Returns `None` for an empty list so callers can skip the section entirely.
fn format_todo_continuity_block(todos: &[crate::todo_store::Todo]) -> Option<String> {
    if todos.is_empty() {
        return None;
    }
    let mut block = String::from(
        "<system-reminder>\nYour todo list survived the compaction above. It is the \
         authoritative working plan — the next TodoWrite must send this full list \
         (with any updates), since TodoWrite replaces the list wholesale.\n",
    );
    append_todo_items(&mut block, todos.iter());
    block.push_str("</system-reminder>");
    Some(block)
}

/// Text every todo-continuity block carries. A message holding it showed the
/// model the whole list, which is what the periodic reminder looks for.
pub(crate) const TODO_CONTINUITY_MARKER: &str = "Your todo list survived the compaction";

/// How the periodic todo reminder opens. Matched as a prefix, so only a block
/// that IS the reminder counts as the list having been shown, not a message
/// that quotes it.
pub(crate) const TODO_TURN_REMINDER_PREFIX: &str =
    "<system-reminder>\nYour todo list still has open items";

/// Pure formatter for the reminder `ConversationRuntime::inject_todo_context`
/// prepends once the list has been out of view for `quiet_turns` turns.
///
/// `None` when nothing is pending or in progress, so a finished list never
/// nags. Open items come first because they are what the model has to act on;
/// completed ones follow because `TodoWrite` replaces the list wholesale, and a
/// rewrite made without them would drop them from what the user sees. Counts
/// use the status words the list lines use. The text depends only on its
/// arguments, so the same list always yields the same bytes.
pub(crate) fn format_todo_turn_reminder(
    todos: &[crate::todo_store::Todo],
    quiet_turns: usize,
) -> Option<String> {
    use crate::todo_store::TodoStatus;
    let count = |status| todos.iter().filter(|todo| todo.status == status).count();
    let in_progress = count(TodoStatus::InProgress);
    let pending = count(TodoStatus::Pending);
    if in_progress + pending == 0 {
        return None;
    }
    let mut block = format!(
        "{TODO_TURN_REMINDER_PREFIX} ({in_progress} in progress, {pending} pending, {} completed) \
         and has not been shown in the last {quiet_turns} turns. The user may be looking at this \
         list, so keep it current: mark finished items completed and remove items that no longer \
         apply. The next TodoWrite must send the full list.\n",
        count(TodoStatus::Completed)
    );
    let is_open = |todo: &&crate::todo_store::Todo| todo.status != TodoStatus::Completed;
    let completed = todos.iter().filter(|todo| !is_open(todo));
    append_todo_items(&mut block, todos.iter().filter(is_open).chain(completed));
    block.push_str("</system-reminder>");
    Some(block)
}

/// Builds the synthetic system message used after session compaction.
#[must_use]
pub fn get_compact_continuation_message(
    summary: &str,
    suppress_follow_up_questions: bool,
    recent_messages_preserved: bool,
    // `None` means "do not read the todo list": the validator below builds a
    // candidate only to MEASURE it, and a measurement that depends on what is on
    // disk is a measurement that changes under it.
    session: Option<&Session>,
) -> String {
    let mut base = format!(
        "{COMPACT_CONTINUATION_PREAMBLE}{}",
        format_compact_summary(summary)
    );

    // Carry the structured todo list across the compaction boundary (CC parity):
    // TodoWrite has no read tool, so the model needs the exact list back in
    // context to re-send it faithfully.
    if let Some(todo_block) = session.and_then(render_todo_continuity_block) {
        base.push_str("\n\n");
        base.push_str(&todo_block);
    }

    if recent_messages_preserved {
        base.push_str("\n\n");
        base.push_str(COMPACT_RECENT_MESSAGES_NOTE);
    }

    if suppress_follow_up_questions {
        base.push('\n');
        base.push_str(COMPACT_DIRECT_RESUME_INSTRUCTION);
    }

    base
}

// ---------------------------------------------------------------------------
// LLM-based compaction (new async path)
// ---------------------------------------------------------------------------

/// Build the compaction prompt, optionally injecting custom instructions.
fn build_compaction_prompt(custom_instructions: Option<&str>) -> String {
    build_compaction_prompt_with_metadata(custom_instructions, false)
}

fn build_compaction_prompt_with_metadata(
    custom_instructions: Option<&str>,
    peer_metadata: bool,
) -> String {
    let mut prompt = String::with_capacity(
        NO_TOOLS_PREAMBLE.len()
            + BASE_COMPACT_PROMPT.len()
            + NO_TOOLS_TRAILER.len()
            + custom_instructions.map_or(0, |s| s.len() + 30),
    );
    if peer_metadata {
        // Only this uncached instruction changes; the production format and
        // custom instructions keep their original bytes and ordering.
        prompt.push_str(&NO_TOOLS_PREAMBLE.replace(
            "a <summary> block.",
            "a <summary> block followed by the peer-description metadata requested below.",
        ));
        prompt.push_str(&BASE_COMPACT_PROMPT.replacen(
            "Output only a <summary> block with these sections",
            "Output a <summary> block with these sections",
            1,
        ));
    } else {
        prompt.push_str(NO_TOOLS_PREAMBLE);
        prompt.push_str(&BASE_COMPACT_PROMPT);
    }
    if let Some(instructions) = custom_instructions {
        if !instructions.trim().is_empty() {
            prompt.push_str("\n\nAdditional Instructions:\n");
            prompt.push_str(instructions);
        }
    }
    if peer_metadata {
        prompt.push_str(&NO_TOOLS_TRAILER.replace(
            "a <summary> block.",
            "a <summary> block followed by the requested peer-description metadata.",
        ));
    } else {
        prompt.push_str(NO_TOOLS_TRAILER);
    }
    prompt
}

/// Format messages being removed into a transcript for the compaction LLM.
///
/// Images are stripped (replaced with `[image: <mime>]` placeholders) and
/// thinking blocks are omitted to save tokens. The resulting messages are
/// returned as `ConversationMessage`s suitable for passing to
/// [`ApiClient::send_compaction`].
fn build_compaction_messages(
    removed: &[ConversationMessage],
    compaction_prompt: &str,
) -> Vec<ConversationMessage> {
    let mut messages: Vec<ConversationMessage> = removed
        .iter()
        .filter_map(|msg| {
            let blocks: Vec<ContentBlock> = msg
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(ContentBlock::Text { text: text.clone() }),
                    ContentBlock::Image { mime_type, .. } => Some(ContentBlock::Text {
                        text: format!("[image: {mime_type}]"),
                    }),
                    ContentBlock::ToolUse {
                        id,
                        name,
                        input,
                        thought_signature,
                    } => Some(ContentBlock::ToolUse {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        thought_signature: thought_signature.clone(),
                    }),
                    ContentBlock::ToolResult {
                        tool_use_id,
                        tool_name,
                        output,
                        is_error,
                    } => Some(ContentBlock::ToolResult {
                        tool_use_id: tool_use_id.clone(),
                        tool_name: tool_name.clone(),
                        output: output.clone(),
                        is_error: *is_error,
                    }),
                    // Neither form of thinking goes into the summarization
                    // request: it asks for no thinking of its own, and reasoning
                    // from the turns being summarized is not part of what the
                    // summary has to preserve.
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => None,
                })
                .collect();

            if blocks.is_empty() {
                return None;
            }

            // Map System to User for the compaction conversation. Tool keeps
            // its role: the API client relies on it to merge consecutive
            // tool results into one user message, which Anthropic requires
            // for every `tool_use` in the preceding assistant message
            // (parallel tool calls otherwise fail with `tool_use ids were
            // found without tool_result blocks immediately after`).
            let role = match msg.role {
                MessageRole::System | MessageRole::User => MessageRole::User,
                MessageRole::Tool => MessageRole::Tool,
                MessageRole::Assistant => MessageRole::Assistant,
            };

            Some(ConversationMessage {
                history: None,
                role,
                blocks,
                usage: None,
                model: None,
                duration_ms: None,
                inputs: Vec::new(),
            })
        })
        .collect();

    // Append the compaction request as a final user message
    messages.push(ConversationMessage::user_text(compaction_prompt));
    messages
}

/// Maximum retries for the compaction streaming call.
/// Matches CC's `MAX_COMPACT_STREAMING_RETRIES`.
const MAX_COMPACT_RETRIES: u32 = 2;

/// Compacts a session using an LLM to produce a high-quality summary.
///
/// Retries transient failures up to [`MAX_COMPACT_RETRIES`] times with
/// exponential backoff. Oversized inputs and invalid summaries return an
/// error without discarding source messages or installing a local fallback.
pub async fn compact_session<C: ApiClient>(
    session: &Session,
    config: CompactionConfig,
    api_client: &mut C,
    model: &str,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, CompactionError> {
    let catalog = api_client.model_catalog();
    let operation = compact_session_inner(session, config, api_client, model, custom_instructions);
    if let Some(catalog) = catalog {
        catalog.scope(operation).await
    } else {
        operation.await
    }
}

async fn compact_session_inner<C: ApiClient>(
    session: &Session,
    config: CompactionConfig,
    api_client: &mut C,
    model: &str,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, CompactionError> {
    if session.messages.len() <= config.preserve_recent_messages
        || estimate_session_tokens(session) < config.max_estimated_tokens
    {
        return Err(CompactionError::NothingToCompact);
    }

    let compacted_prefix_len = 0;

    let raw_keep_from = session
        .messages
        .len()
        .saturating_sub(config.preserve_recent_messages);

    // Protect tool-use / tool-result boundaries
    let keep_from = find_safe_compaction_boundary(session, raw_keep_from, compacted_prefix_len);

    let existing_usage = session.compaction.as_ref().and_then(|value| value.usage);
    let removed = &session.messages[compacted_prefix_len..keep_from];
    // The tail keeps its thinking blocks, even though the history in front of
    // them is about to be replaced by a summary and the blocks are therefore
    // stranded behind a prefix the server never produced. Stripping them looks
    // like the careful thing to do and is a measured regression: the prefix
    // cache is a byte hash, so a stranded block is inert, while removing one
    // the server *did* issue is exactly the root cause signed replay was added
    // to fix -- and after a compaction the removal is permanent, so every
    // later request pays it, not just one round-trip.
    //
    // Measured on a live route, three interleaved repetitions of each arm,
    // reading the third request of a post-compaction session
    // (`ladder/tools/cache_prefix_probe.py --pairs rewrite-keep-stale-block
    // rewrite-drop-stale-block`):
    //
    //   tail keeps the stranded block ... read 1148 / 1132 / 1135
    //   tail has it stripped ........... read    0 /    0 /    0
    //
    // The same probe showed the replay is accepted -- 200, not the 400 that the
    // "a block is only valid in its original position" reading predicts. Claude
    // Code agrees in shape: it strips only *reactively*, after the provider
    // returns one of the "signature in thinking block" / "invalid data in
    // redacted_thinking block" / "thinking.signature ... field required"
    // errors, and records a marker so it does not retry forever. A route that
    // starts rejecting stranded blocks needs that reactive path, not a
    // pre-emptive strip here.
    let preserved = session.messages[keep_from..].to_vec();

    if removed.is_empty() {
        return Err(CompactionError::NothingToCompact);
    }

    let compacted_usage = aggregate_compaction_usage(existing_usage, removed);

    // Build prompt and messages for the LLM
    let prompt = build_compaction_prompt(custom_instructions);
    let compaction_messages = build_compaction_messages(removed, &prompt);

    let max_tokens = std::cmp::min(
        COMPACT_MAX_OUTPUT_TOKENS,
        crate::model_capabilities::max_output_tokens_or_default(model),
    );

    // Retry transient failures without throwing away any source history.
    let mut attempt = 0;
    let llm_summary = loop {
        match api_client
            .send_compaction(
                model,
                COMPACTION_SYSTEM_PROMPT,
                compaction_messages.clone(),
                max_tokens,
            )
            .await
        {
            Ok(summary) => break summary,
            Err(error) => {
                // Use the typed classification the error already carries (set
                // once at the api→runtime boundary), not a re-derivation from
                // the rendered string. Retry only transport-transient failures;
                // a context-window rejection can never be fixed by resending the
                // same oversized compaction request, so it fails immediately.
                let retry = attempt < MAX_COMPACT_RETRIES
                    && error.is_retryable()
                    && !error.is_context_window_blocked();
                let message = error.to_string();
                if retry {
                    tokio::time::sleep(std::time::Duration::from_secs(1 << attempt)).await;
                    attempt += 1;
                } else {
                    return Err(CompactionError::ApiError(message));
                }
            }
        }
    };

    let discovered = extract_pre_compact_discovered_tools(session);

    validate_summary(&llm_summary, removed)?;
    let summary = llm_summary;
    let formatted_summary = format_compact_summary(&summary);
    let continuation =
        get_compact_continuation_message(&summary, true, !preserved.is_empty(), Some(session));

    let compacted_messages = compacted_messages(session, keep_from, continuation);

    let mut compacted_session = session.clone();
    compacted_session.messages = compacted_messages;
    compacted_session.record_compaction_with_usage(
        summary.clone(),
        removed.len(),
        compacted_usage,
        discovered,
    );

    Ok(CompactionResult {
        summary,
        formatted_summary,
        compacted_session,
        removed_message_count: removed.len(),
        summary_source: CompactionSummarySource::Llm,
        report: None,
        source_revision: None,
        agent_description: None,
    })
}

/// Cache-safe compaction: sends the compaction prompt over the same
/// system-prompt + message prefix the previous conversation turn used,
/// enabling prompt cache reuse. Falls back to [`CompactionError::ApiError`]
/// when the API client doesn't support it.
///
/// Matches CC's `streamCompactSummary` path with `tengu_compact_cache_prefix`.
#[cfg(test)]
pub async fn compact_session_cache_safe<C: ApiClient>(
    session: &Session,
    config: CompactionConfig,
    api_client: &mut C,
    model: &str,
    system_prompt: &crate::prompt::SystemPrompt,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, CompactionError> {
    let catalog = api_client.model_catalog();
    let operation = compact_session_cache_safe_inner(
        session,
        config,
        api_client,
        model,
        system_prompt,
        custom_instructions,
    );
    if let Some(catalog) = catalog {
        catalog.scope(operation).await
    } else {
        operation.await
    }
}

#[cfg(test)]
async fn compact_session_cache_safe_inner<C: ApiClient>(
    session: &Session,
    config: CompactionConfig,
    api_client: &mut C,
    model: &str,
    system_prompt: &crate::prompt::SystemPrompt,
    custom_instructions: Option<&str>,
) -> Result<CompactionResult, CompactionError> {
    if session.messages.len() <= config.preserve_recent_messages
        || estimate_session_tokens(session) < config.max_estimated_tokens
    {
        return Err(CompactionError::NothingToCompact);
    }

    let compacted_prefix_len = 0;

    let raw_keep_from = session
        .messages
        .len()
        .saturating_sub(config.preserve_recent_messages);
    let keep_from = find_safe_compaction_boundary(session, raw_keep_from, compacted_prefix_len);

    let existing_usage = session.compaction.as_ref().and_then(|value| value.usage);
    let removed = &session.messages[compacted_prefix_len..keep_from];
    // The tail keeps its thinking blocks on purpose; stripping them is a
    // measured regression. See the note above `preserved` in `compact_session`.
    let preserved = session.messages[keep_from..].to_vec();

    if removed.is_empty() {
        return Err(CompactionError::NothingToCompact);
    }

    let compacted_usage = aggregate_compaction_usage(existing_usage, removed);
    let prompt = build_compaction_prompt(custom_instructions);

    // A request that borrows a turn's cached prefix has to declare the same
    // `thinking` parameter, and Anthropic ties the thinking budget to the output
    // cap (`budget_tokens < max_tokens`). So ask for the summary's own allowance
    // *on top of* the model's thinking budget, rather than letting the provider
    // clamp the budget down to fit a 12K cap: clamping is what made this
    // request — the one request in the client whose entire purpose is reusing
    // the stream's prefix — declare `budget_tokens: 6000` against the turn's
    // 32000 and read nothing for it, at HTTP 200, with no symptom but the bill.
    let model_max_output = crate::model_capabilities::max_output_tokens_or_default(model);
    let summary_max_tokens = std::cmp::min(COMPACT_MAX_OUTPUT_TOKENS, model_max_output);
    // Adaptive mode has no manual budget to clamp; changing only max_tokens
    // must not change its thinking mode, display, or session effort.
    let max_tokens = if api_client.thinking_enabled()
        && crate::model_capabilities::anthropic_thinking_mode(model)
            == crate::model_capabilities::AnthropicThinkingMode::Budgeted
    {
        std::cmp::min(
            model_max_output,
            summary_max_tokens
                .saturating_add(crate::model_capabilities::thinking_budget_tokens(model)),
        )
    } else {
        summary_max_tokens
    };

    let request = crate::conversation::ApiRequest {
        system_prompt: system_prompt.clone(),
        messages: session.messages[..keep_from].to_vec(),
        trace_id: None,
        pre_compact_discovered_tools: extract_pre_compact_discovered_tools(session),
    };

    let llm_summary = match api_client
        .send_cache_safe_compaction(request.clone(), &prompt, max_tokens)
        .await
    {
        Ok(summary) => summary,
        // Correctness before cache efficiency. The larger cap is what keeps the
        // thinking budget — and so the cached prefix — identical to the turn's,
        // but `input + max_tokens` is also what the window admits, and this
        // function runs *after* a provider window rejection as well as from the
        // proactive threshold. In that band the reservation itself is what
        // fails, and failing is not an option: compaction is the only thing that
        // can shrink the history, and a window rejection here is terminal (see
        // the retry predicate in `compact_session`). Fall back to the summary's
        // own cap — the shape that shipped before, which costs the prefix read
        // and succeeds. The client's local preflight rejects an oversized
        // request without a round-trip, so the common path pays nothing for
        // having tried.
        Err(error) if error.is_context_window_blocked() && max_tokens > summary_max_tokens => {
            api_client
                .send_cache_safe_compaction(request, &prompt, summary_max_tokens)
                .await
                .map_err(|error| CompactionError::ApiError(error.to_string()))?
        }
        Err(error) => return Err(CompactionError::ApiError(error.to_string())),
    };

    let discovered = extract_pre_compact_discovered_tools(session);

    validate_summary(&llm_summary, removed)?;
    let summary = llm_summary;
    let formatted_summary = format_compact_summary(&summary);
    let continuation =
        get_compact_continuation_message(&summary, true, !preserved.is_empty(), Some(session));

    let compacted_messages = compacted_messages(session, keep_from, continuation);

    let mut compacted_session = session.clone();
    compacted_session.messages = compacted_messages;
    compacted_session.record_compaction_with_usage(
        summary.clone(),
        removed.len(),
        compacted_usage,
        discovered,
    );

    Ok(CompactionResult {
        summary,
        formatted_summary,
        compacted_session,
        removed_message_count: removed.len(),
        summary_source: CompactionSummarySource::Llm,
        report: None,
        source_revision: None,
        agent_description: None,
    })
}

/// Legacy compatibility helper: on LLM failure preserve all messages.
/// New callers should propagate the error rather than install a replacement.
#[must_use]
pub fn compact_session_sync_after_llm_failure(
    session: &Session,
    config: CompactionConfig,
    error: &CompactionError,
) -> CompactionResult {
    let _ = config;
    let mut result = unchanged_compaction(session);
    result.summary_source = CompactionSummarySource::Local {
        fallback_reason: Some(error.to_string()),
    };
    result
}

/// Legacy explicit structural compaction API. Production session paths use
/// validated LLM compaction; this must never be used for failure recovery.
#[must_use]
pub fn compact_session_sync(session: &Session, config: CompactionConfig) -> CompactionResult {
    if !should_compact(session, config) {
        return CompactionResult {
            summary: String::new(),
            formatted_summary: String::new(),
            compacted_session: session.clone(),
            removed_message_count: 0,
            summary_source: CompactionSummarySource::Local {
                fallback_reason: None,
            },
            report: None,
            source_revision: None,
            agent_description: None,
        };
    }

    let existing_summary = session
        .messages
        .first()
        .and_then(extract_existing_compacted_summary);
    let compacted_prefix_len = usize::from(existing_summary.is_some());
    let raw_keep_from = session
        .messages
        .len()
        .saturating_sub(config.preserve_recent_messages);

    let keep_from = find_safe_compaction_boundary(session, raw_keep_from, compacted_prefix_len);
    let existing_usage = session.compaction.as_ref().and_then(|value| value.usage);
    let removed = &session.messages[compacted_prefix_len..keep_from];
    // The tail keeps its thinking blocks on purpose; stripping them is a
    // measured regression. See the note above `preserved` in `compact_session`.
    let preserved = session.messages[keep_from..].to_vec();
    let compacted_usage = aggregate_compaction_usage(existing_usage, removed);
    let discovered = extract_pre_compact_discovered_tools(session);
    let summary = merge_compact_summaries(
        existing_summary.as_deref(),
        &summarize_messages_local(removed),
    );
    let formatted_summary = format_compact_summary(&summary);
    let continuation =
        get_compact_continuation_message(&summary, true, !preserved.is_empty(), Some(session));

    let compacted_messages = compacted_messages(session, keep_from, continuation);

    let mut compacted_session = session.clone();
    compacted_session.messages = compacted_messages;
    compacted_session.record_compaction_with_usage(
        summary.clone(),
        removed.len(),
        compacted_usage,
        discovered,
    );

    CompactionResult {
        summary,
        formatted_summary,
        compacted_session,
        removed_message_count: removed.len(),
        summary_source: CompactionSummarySource::Local {
            fallback_reason: None,
        },
        report: None,
        source_revision: None,
        agent_description: None,
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

/// Walk the compaction boundary back to avoid splitting a tool-use /
/// tool-result pair.
fn find_safe_compaction_boundary(
    session: &Session,
    raw_keep_from: usize,
    compacted_prefix_len: usize,
) -> usize {
    let mut boundary = raw_keep_from.min(session.messages.len());
    loop {
        let mut pending = std::collections::BTreeMap::new();
        for (index, message) in session.messages[..boundary].iter().enumerate() {
            for block in &message.blocks {
                match block {
                    ContentBlock::ToolUse { id, .. } => {
                        pending.insert(
                            (crate::session_history::tool_origin(message, id), id),
                            index,
                        );
                    }
                    ContentBlock::ToolResult { tool_use_id, .. } => {
                        pending.remove(&(
                            crate::session_history::tool_origin(message, tool_use_id),
                            tool_use_id,
                        ));
                    }
                    _ => {}
                }
            }
        }
        let Some(start) = pending.values().min().copied() else {
            return boundary;
        };
        if start <= compacted_prefix_len {
            return compacted_prefix_len;
        }
        boundary = start;
    }
}

pub(crate) fn aggregate_compaction_usage(
    existing_usage: Option<TokenUsage>,
    removed_messages: &[ConversationMessage],
) -> Option<TokenUsage> {
    let mut total = UsageAggregation::default();
    let mut found = false;
    if let Some(usage) = existing_usage {
        total.push(usage);
        found = true;
    }
    for message in removed_messages {
        if message.role != MessageRole::Assistant {
            continue;
        }
        if let Some(usage) = message.usage {
            total.push(usage);
            found = true;
        }
    }
    found.then(|| total.finish())
}

fn compacted_summary_prefix_len(session: &Session) -> usize {
    usize::from(
        session
            .messages
            .first()
            .and_then(extract_existing_compacted_summary)
            .is_some(),
    )
}

/// Simple local summary used as fallback when the LLM path is unavailable.
fn summarize_messages_local(messages: &[ConversationMessage]) -> String {
    let user_messages = messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .count();
    let assistant_messages = messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .count();
    let tool_messages = messages
        .iter()
        .filter(|message| message.role == MessageRole::Tool)
        .count();

    let mut tool_names = messages
        .iter()
        .flat_map(|message| message.blocks.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
            ContentBlock::ToolResult { tool_name, .. } => Some(tool_name.as_str()),
            ContentBlock::Text { .. }
            | ContentBlock::Image { .. }
            | ContentBlock::Thinking { .. }
            | ContentBlock::RedactedThinking { .. } => None,
        })
        .collect::<Vec<_>>();
    tool_names.sort_unstable();
    tool_names.dedup();

    let mut lines = vec![
        "<summary>".to_string(),
        "Conversation summary:".to_string(),
        format!(
            "- Scope: {} earlier messages compacted (user={}, assistant={}, tool={}).",
            messages.len(),
            user_messages,
            assistant_messages,
            tool_messages
        ),
    ];

    if !tool_names.is_empty() {
        lines.push(format!("- Tools mentioned: {}.", tool_names.join(", ")));
    }

    lines.push("</summary>".to_string());
    lines.join("\n")
}

/// Section headers emitted by [`merge_compact_summaries`]. Also recognized on
/// re-compaction so prior merge scaffolding can be unwrapped instead of
/// re-nested (see [`flatten_merged_highlights`]).
const MERGED_PREVIOUS_CONTEXT_HEADER: &str = "- Previously compacted context:";
const MERGED_NEW_CONTEXT_HEADER: &str = "- Newly compacted context:";

/// Unwrap highlights that were produced by an earlier
/// [`merge_compact_summaries`] pass: drop its section headers and the one
/// indentation level they added, keeping the content lines verbatim.
///
/// Without this, every re-compaction wraps the prior summary in another
/// "- Previously compacted context:" layer, so the summary gains a header
/// plus two spaces of indent on every line per compaction cycle — nesting
/// that compounds for the lifetime of a long session. Highlights that did
/// not come from a merged summary (no section header present) are returned
/// unchanged. The loop collapses summaries that already carry multiple
/// nesting layers (persisted by older builds) down to a single level.
fn flatten_merged_highlights(mut highlights: Vec<String>) -> Vec<String> {
    while highlights
        .iter()
        .any(|line| line == MERGED_PREVIOUS_CONTEXT_HEADER || line == MERGED_NEW_CONTEXT_HEADER)
    {
        highlights = highlights
            .into_iter()
            .filter(|line| {
                line != MERGED_PREVIOUS_CONTEXT_HEADER && line != MERGED_NEW_CONTEXT_HEADER
            })
            .map(|line| line.strip_prefix("  ").map_or(line.clone(), str::to_string))
            .collect();
    }
    highlights
}

fn merge_compact_summaries(existing_summary: Option<&str>, new_summary: &str) -> String {
    let Some(existing_summary) = existing_summary else {
        return new_summary.to_string();
    };

    // Flatten prior merge scaffolding before re-wrapping, so repeated
    // compaction keeps exactly one "Previously compacted context" section
    // instead of nesting a new layer per cycle.
    let previous_highlights =
        flatten_merged_highlights(extract_summary_highlights(existing_summary));
    let new_formatted_summary = format_compact_summary(new_summary);
    let new_highlights = extract_summary_highlights(&new_formatted_summary);
    let new_timeline = extract_summary_timeline(&new_formatted_summary);

    let mut lines = vec!["<summary>".to_string(), "Conversation summary:".to_string()];

    if !previous_highlights.is_empty() {
        lines.push(MERGED_PREVIOUS_CONTEXT_HEADER.to_string());
        lines.extend(
            previous_highlights
                .into_iter()
                .map(|line| format!("  {line}")),
        );
    }

    if !new_highlights.is_empty() {
        lines.push(MERGED_NEW_CONTEXT_HEADER.to_string());
        lines.extend(new_highlights.into_iter().map(|line| format!("  {line}")));
    }

    if !new_timeline.is_empty() {
        lines.push("- Key timeline:".to_string());
        lines.extend(new_timeline.into_iter().map(|line| format!("  {line}")));
    }

    lines.push("</summary>".to_string());
    lines.join("\n")
}

fn extract_tag_block(content: &str, tag: &str) -> Option<String> {
    let start = format!("<{tag}>");
    let end = format!("</{tag}>");
    let start_index = content.find(&start)? + start.len();
    let end_index = content[start_index..].find(&end)? + start_index;
    Some(content[start_index..end_index].to_string())
}

fn strip_tag_block(content: &str, tag: &str) -> String {
    let start = format!("<{tag}>");
    let end = format!("</{tag}>");
    if let (Some(start_index), Some(end_index_rel)) = (content.find(&start), content.find(&end)) {
        let end_index = end_index_rel + end.len();
        let mut stripped = String::new();
        stripped.push_str(&content[..start_index]);
        stripped.push_str(&content[end_index..]);
        stripped
    } else {
        content.to_string()
    }
}

fn collapse_blank_lines(content: &str) -> String {
    let mut result = String::new();
    let mut last_blank = false;
    for line in content.lines() {
        let is_blank = line.trim().is_empty();
        if is_blank && last_blank {
            continue;
        }
        result.push_str(line);
        result.push('\n');
        last_blank = is_blank;
    }
    result
}

fn extract_existing_compacted_summary(message: &ConversationMessage) -> Option<String> {
    if message.role != MessageRole::System {
        return None;
    }

    let text = first_text_block(message)?;
    let summary = text.strip_prefix(COMPACT_CONTINUATION_PREAMBLE)?;
    let summary = summary
        .split_once(&format!("\n\n{COMPACT_RECENT_MESSAGES_NOTE}"))
        .map_or(summary, |(value, _)| value);
    let summary = summary
        .split_once(&format!("\n{COMPACT_DIRECT_RESUME_INSTRUCTION}"))
        .map_or(summary, |(value, _)| value);
    Some(summary.trim().to_string())
}

fn first_text_block(message: &ConversationMessage) -> Option<&str> {
    message.blocks.iter().find_map(|block| match block {
        ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
        ContentBlock::ToolUse { .. }
        | ContentBlock::ToolResult { .. }
        | ContentBlock::Thinking { .. }
        | ContentBlock::RedactedThinking { .. }
        | ContentBlock::Text { .. }
        | ContentBlock::Image { .. } => None,
    })
}

fn extract_summary_highlights(summary: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut in_timeline = false;

    for line in format_compact_summary(summary).lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() || trimmed == "Summary:" || trimmed == "Conversation summary:" {
            continue;
        }
        if trimmed == "- Key timeline:" {
            in_timeline = true;
            continue;
        }
        if in_timeline {
            continue;
        }
        lines.push(trimmed.to_string());
    }

    lines
}

fn extract_summary_timeline(summary: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut in_timeline = false;

    for line in format_compact_summary(summary).lines() {
        let trimmed = line.trim_end();
        if trimmed == "- Key timeline:" {
            in_timeline = true;
            continue;
        }
        if !in_timeline {
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        lines.push(trimmed.to_string());
    }

    lines
}

/// Extract tool names previously discovered via `ToolSearch` from the
/// session's messages. Scans `ToolSearch` result blocks for the `matches`
/// array and collects the tool names. Also merges any names carried
/// forward from prior compactions (`pre_compact_discovered_tools`).
pub(crate) fn extract_pre_compact_discovered_tools(session: &Session) -> BTreeSet<String> {
    let mut discovered: BTreeSet<String> = session
        .compaction
        .as_ref()
        .map_or_default(|c| c.pre_compact_discovered_tools.clone());
    for message in &session.messages {
        for block in &message.blocks {
            if let ContentBlock::ToolResult {
                tool_name, output, ..
            } = block
            {
                if tool_name == "ToolSearch" {
                    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(output) {
                        if let Some(matches) = parsed.get("matches").and_then(|m| m.as_array()) {
                            for m in matches {
                                if let Some(name) = m.as_str() {
                                    discovered.insert(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    discovered
}

#[cfg(test)]
mod tests {
    use super::{
        compact_session_sync, format_compact_summary, format_todo_continuity_block,
        format_todo_turn_reminder, get_compact_continuation_message, should_compact,
        CompactionConfig, TODO_CONTINUITY_MARKER, TODO_TURN_REMINDER_PREFIX,
    };
    use crate::session::{ContentBlock, ConversationMessage, MessageRole, Session};
    use crate::todo_store::{Todo, TodoStatus};
    use crate::usage::{TokenUsage, UsageCostCurrency};

    #[test]
    fn todo_continuity_block_is_none_for_empty_list() {
        assert!(format_todo_continuity_block(&[]).is_none());
    }

    #[test]
    fn todo_continuity_block_lists_every_item_with_status() {
        let todos = vec![
            Todo {
                content: "Write parser".to_string(),
                status: TodoStatus::Completed,
                active_form: "Writing parser".to_string(),
            },
            Todo {
                content: "Run tests".to_string(),
                status: TodoStatus::InProgress,
                active_form: "Running tests".to_string(),
            },
            Todo {
                content: "Ship it".to_string(),
                status: TodoStatus::Pending,
                active_form: "Shipping it".to_string(),
            },
        ];
        let block = format_todo_continuity_block(&todos).expect("non-empty list yields a block");
        // Wrapped as a system-reminder so the model treats it as a systemic hint.
        assert!(block.starts_with("<system-reminder>"), "{block}");
        assert!(block.ends_with("</system-reminder>"), "{block}");
        // Every item survives verbatim, with its status.
        assert!(block.contains("- [completed] Write parser"), "{block}");
        assert!(block.contains("- [in_progress] Run tests"), "{block}");
        assert!(block.contains("- [pending] Ship it"), "{block}");
        // Names the whole-list-replace contract so the next TodoWrite is faithful.
        assert!(block.contains("TodoWrite"), "{block}");
        // The periodic reminder finds this block by its marker.
        assert!(block.contains(TODO_CONTINUITY_MARKER), "{block}");
    }

    fn todo(content: &str, status: TodoStatus) -> Todo {
        Todo {
            content: content.to_string(),
            status,
            active_form: content.to_string(),
        }
    }

    #[test]
    fn todo_turn_reminder_is_none_when_nothing_is_open() {
        assert!(format_todo_turn_reminder(&[], 10).is_none());
        let done = [todo("Write parser", TodoStatus::Completed)];
        assert!(format_todo_turn_reminder(&done, 10).is_none());
        // Work in progress is open too.
        let running = [todo("Run tests", TodoStatus::InProgress)];
        assert!(format_todo_turn_reminder(&running, 10).is_some());
    }

    #[test]
    fn todo_turn_reminder_lists_open_items_first_and_keeps_completed_ones() {
        let todos = [
            todo("Write parser", TodoStatus::Completed),
            todo("Run tests", TodoStatus::InProgress),
            todo("Review docs", TodoStatus::Completed),
            todo("Ship it", TodoStatus::Pending),
        ];
        let block = format_todo_turn_reminder(&todos, 10).expect("open items yield a reminder");
        // Hidden from users by the `<system-reminder>` prefix, and found again
        // in history by this exact opening.
        assert!(block.starts_with(TODO_TURN_REMINDER_PREFIX), "{block}");
        assert!(block.ends_with("</system-reminder>"), "{block}");
        assert!(
            block.contains("(1 in progress, 1 pending, 2 completed)"),
            "{block}"
        );
        assert!(block.contains("last 10 turns"), "{block}");
        assert!(
            block.contains("TodoWrite must send the full list"),
            "{block}"
        );
        let items: Vec<&str> = block
            .lines()
            .filter(|line| line.starts_with("- ["))
            .collect();
        assert_eq!(
            items,
            [
                "- [in_progress] Run tests",
                "- [pending] Ship it",
                "- [completed] Write parser",
                "- [completed] Review docs",
            ],
            "open items keep their order and come first: {block}"
        );
        // Same list, same bytes: the reminder never varies for one state.
        assert_eq!(
            format_todo_turn_reminder(&todos, 10).as_deref(),
            Some(block.as_str())
        );
    }

    #[test]
    fn autocompact_buffer_scales_with_context_window() {
        // Small model (200K context) → base 13K buffer
        let small = super::autocompact_buffer_tokens("claude-sonnet-4-6");
        assert_eq!(small, 13_000);

        // Medium model (400K context) → 30K buffer
        let medium = super::autocompact_buffer_tokens("gpt-5.4-mini");
        assert_eq!(medium, 30_000);

        // Large model (1M context) → 50K buffer
        let large = super::autocompact_buffer_tokens("claude-opus-4-8");
        assert_eq!(large, 50_000);

        // Unknown model falls back to SSOT default (1M) → 50K (large tier)
        let unknown = super::autocompact_buffer_tokens("unknown-model-xyz");
        assert_eq!(unknown, 50_000);
    }

    #[test]
    fn formats_compact_summary_like_upstream() {
        let summary = "<analysis>scratch</analysis>\n<summary>Kept work</summary>";
        assert_eq!(format_compact_summary(summary), "Summary:\nKept work");
    }

    #[test]
    fn leaves_small_sessions_unchanged() {
        let mut session = Session::new();
        session.messages = vec![ConversationMessage::user_text("hello")];

        let result = compact_session_sync(&session, CompactionConfig::default());
        assert_eq!(result.removed_message_count, 0);
        assert_eq!(result.compacted_session, session);
        assert_eq!(result.summary, "");
        assert_eq!(result.formatted_summary, "");
    }

    #[test]
    fn compacts_older_messages_into_a_system_summary() {
        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::tool_result("1", "bash", "ok ".repeat(200), false),
            ConversationMessage {
                history: None,
                role: MessageRole::Assistant,
                blocks: vec![ContentBlock::Text {
                    text: "recent".to_string(),
                }],
                usage: None,
                model: None,
                duration_ms: None,
                inputs: Vec::new(),
            },
        ];

        let result = compact_session_sync(
            &session,
            CompactionConfig {
                preserve_recent_messages: 2,
                max_estimated_tokens: 1,
            },
        );

        assert!(
            result.removed_message_count <= 2,
            "expected at most 2 removed, got {}",
            result.removed_message_count
        );
        assert_eq!(
            result.compacted_session.messages[0].role,
            MessageRole::System
        );
        assert!(matches!(
            &result.compacted_session.messages[0].blocks[0],
            ContentBlock::Text { text } if text.contains("Summary:")
        ));
        assert!(result.formatted_summary.contains("Scope:"));
        assert!(should_compact(
            &session,
            CompactionConfig {
                preserve_recent_messages: 2,
                max_estimated_tokens: 1,
            }
        ));
        assert!(
            result.removed_message_count > 0,
            "compaction must remove at least one message"
        );
    }

    #[test]
    fn compaction_records_usage_for_removed_assistant_messages() {
        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "two ".repeat(200),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 10,
                    output_tokens: 4,
                    cache_creation_input_tokens: 1,
                    cache_read_input_tokens: 2,
                    cost_units: Some(100),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
            ConversationMessage::user_text("three ".repeat(200)),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "four ".repeat(200),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 20,
                    output_tokens: 6,
                    cache_creation_input_tokens: 3,
                    cache_read_input_tokens: 5,
                    cost_units: Some(250),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let result = compact_session_sync(
            &session,
            CompactionConfig {
                preserve_recent_messages: 2,
                max_estimated_tokens: 1,
            },
        );

        let usage = result
            .compacted_session
            .compaction
            .expect("compaction")
            .usage
            .expect("compacted usage");
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 10);
        assert_eq!(usage.cache_creation_input_tokens, 4);
        assert_eq!(usage.cache_read_input_tokens, 7);
        assert_eq!(usage.cost_units, Some(350));
        assert_eq!(usage.cost_currency, Some(UsageCostCurrency::SudoPoint));
        assert_eq!(result.compacted_session.messages[0].usage, None);
    }

    #[test]
    fn keeps_previous_compacted_context_when_compacting_again() {
        let mut initial_session = Session::new();
        initial_session.messages = vec![
            ConversationMessage::user_text("Investigate rust/crates/runtime/src/compact.rs"),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "I will inspect the compact flow.".to_string(),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 10,
                    output_tokens: 4,
                    cache_creation_input_tokens: 1,
                    cache_read_input_tokens: 2,
                    cost_units: Some(100),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
            ConversationMessage::user_text("Also update rust/crates/runtime/src/conversation.rs"),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "Next: preserve prior summary context during auto compact.".to_string(),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 20,
                    output_tokens: 6,
                    cache_creation_input_tokens: 3,
                    cache_read_input_tokens: 5,
                    cost_units: Some(250),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
        ];
        let config = CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let first = compact_session_sync(&initial_session, config);
        let mut follow_up_messages = first.compacted_session.messages.clone();
        follow_up_messages.extend([
            ConversationMessage::user_text("Please add regression tests for compaction."),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "Working on regression coverage now.".to_string(),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 30,
                    output_tokens: 8,
                    cache_creation_input_tokens: 4,
                    cache_read_input_tokens: 7,
                    cost_units: Some(400),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
        ]);

        let mut second_session = Session::new();
        second_session.compaction = first.compacted_session.compaction.clone();
        second_session.messages = follow_up_messages;
        let second = compact_session_sync(&second_session, config);

        assert!(second
            .formatted_summary
            .contains("Previously compacted context:"));
        assert!(second
            .formatted_summary
            .contains("Scope: 2 earlier messages compacted"));
        assert!(second
            .formatted_summary
            .contains("Newly compacted context:"));
        assert!(matches!(
            &second.compacted_session.messages[0].blocks[0],
            ContentBlock::Text { text }
                if text.contains("Previously compacted context:")
                    && text.contains("Newly compacted context:")
        ));
        assert!(matches!(
            &second.compacted_session.messages[1].blocks[0],
            ContentBlock::Text { text } if text.contains("Please add regression tests for compaction.")
        ));
        let usage = second
            .compacted_session
            .compaction
            .expect("second compaction")
            .usage
            .expect("merged compaction usage");
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 10);
        assert_eq!(usage.cache_creation_input_tokens, 4);
        assert_eq!(usage.cache_read_input_tokens, 7);
        assert_eq!(usage.cost_units, Some(350));
    }

    /// Regression: repeated re-compaction must not nest the summary one
    /// level deeper per cycle. Before the fix, every merge re-wrapped the
    /// prior merged summary (headers included) under a fresh
    /// "- Previously compacted context:" line with two more spaces of
    /// indent, so the summary gained a nesting layer per compaction.
    #[test]
    fn repeated_merges_flatten_prior_context_instead_of_nesting() {
        let mut summary =
            "<summary>\nConversation summary:\n- Fact from round 0.\n</summary>".to_string();
        for round in 1..=5 {
            summary = super::merge_compact_summaries(
                Some(&summary),
                &format!(
                    "<summary>\nConversation summary:\n- Fact from round {round}.\n</summary>"
                ),
            );
        }

        assert_eq!(
            summary.matches("- Previously compacted context:").count(),
            1,
            "prior context must stay in exactly one flat section: {summary}"
        );
        assert_eq!(
            summary.matches("- Newly compacted context:").count(),
            1,
            "only the latest round is 'newly' compacted: {summary}"
        );
        assert!(
            !summary.contains("  - Previously compacted context:")
                && !summary.contains("  - Newly compacted context:"),
            "no indented (nested) section headers may remain: {summary}"
        );
        // Flattening must not drop information: every round's fact survives.
        for round in 0..=5 {
            assert!(
                summary.contains(&format!("Fact from round {round}.")),
                "fact from round {round} must survive re-compaction: {summary}"
            );
        }
        // Content lines sit at exactly one indent level under their section.
        assert!(
            summary.contains("  - Fact from round 0.") && !summary.contains("    - Fact"),
            "indentation must stay at one level: {summary}"
        );
    }

    /// Summaries persisted by builds that had the nesting bug collapse to a
    /// single flat level on the next compaction instead of nesting further.
    #[test]
    fn merge_flattens_legacy_nested_summaries() {
        let legacy = [
            "<summary>",
            "Conversation summary:",
            "- Previously compacted context:",
            "  - Previously compacted context:",
            "    - Old fact A.",
            "  - Newly compacted context:",
            "    - Mid fact B.",
            "- Newly compacted context:",
            "  - Recent fact C.",
            "</summary>",
        ]
        .join("\n");

        let merged = super::merge_compact_summaries(
            Some(&legacy),
            "<summary>\nConversation summary:\n- Fresh fact D.\n</summary>",
        );

        assert_eq!(
            merged.matches("- Previously compacted context:").count(),
            1,
            "legacy nesting must collapse to one section: {merged}"
        );
        assert_eq!(
            merged.matches("- Newly compacted context:").count(),
            1,
            "legacy nesting must collapse to one section: {merged}"
        );
        for fact in [
            "- Old fact A.",
            "- Mid fact B.",
            "- Recent fact C.",
            "- Fresh fact D.",
        ] {
            assert!(
                merged.contains(fact),
                "flattening must not drop {fact:?}: {merged}"
            );
        }
        assert!(
            !merged.contains("    -"),
            "no content may remain nested deeper than one level: {merged}"
        );
    }

    /// End-to-end regression through the real compaction pipeline: compact a
    /// session five times in a row and assert the stored summary stays flat
    /// (one "Previously compacted context" section) while context from the
    /// very first round is still present.
    #[test]
    fn repeated_sync_compaction_keeps_summary_flat_and_preserves_early_context() {
        let config = CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("start ".repeat(200)),
            // Distinctive tool name: the local summarizer records tool names
            // verbatim, so this marker proves round-0 context survives.
            ConversationMessage::tool_result("t0", "round-zero-tool", "x".repeat(800), false),
            ConversationMessage::user_text("recent 0"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept 0".to_string(),
            }]),
        ];

        let mut result = compact_session_sync(&session, config);
        assert!(result.removed_message_count > 0, "round 0 must compact");

        for round in 1..=4 {
            let mut next = result.compacted_session.clone();
            next.messages.extend([
                ConversationMessage::user_text(format!("bulk {round} ").repeat(200)),
                ConversationMessage::tool_result(
                    format!("t{round}"),
                    format!("round-{round}-tool"),
                    "y".repeat(800),
                    false,
                ),
                ConversationMessage::user_text(format!("recent {round}")),
                ConversationMessage::assistant(vec![ContentBlock::Text {
                    text: format!("kept {round}"),
                }]),
            ]);
            result = compact_session_sync(&next, config);
            assert!(
                result.removed_message_count > 0,
                "round {round} must compact"
            );
        }

        let ContentBlock::Text { text: summary } = &result.compacted_session.messages[0].blocks[0]
        else {
            panic!("first message must be the text summary");
        };

        assert_eq!(
            summary.matches("Previously compacted context:").count(),
            1,
            "summary must keep exactly one flat prior-context section: {summary}"
        );
        assert_eq!(
            summary.matches("Newly compacted context:").count(),
            1,
            "summary must keep exactly one newly-compacted section: {summary}"
        );
        assert!(
            summary.contains("round-zero-tool"),
            "round-0 context must survive five compaction cycles: {summary}"
        );
        assert!(
            summary.contains("round-4-tool"),
            "latest round context must be present: {summary}"
        );
    }

    #[test]
    fn ignores_existing_compacted_summary_when_deciding_to_recompact() {
        let summary = "<summary>Conversation summary:\n- Scope: earlier work preserved.\n- Key timeline:\n  - user: large preserved context\n</summary>";
        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage {
                history: None,
                role: MessageRole::System,
                blocks: vec![ContentBlock::Text {
                    text: get_compact_continuation_message(summary, true, true, None),
                }],
                usage: None,
                model: None,
                duration_ms: None,
                inputs: Vec::new(),
            },
            ConversationMessage::user_text("tiny"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "recent".to_string(),
            }]),
        ];

        assert!(!should_compact(
            &session,
            CompactionConfig {
                preserve_recent_messages: 2,
                max_estimated_tokens: 1,
            }
        ));
    }

    /// Regression: compaction must not split an assistant(ToolUse) /
    /// user(ToolResult) pair at the boundary.
    #[test]
    fn compaction_does_not_split_tool_use_tool_result_pair() {
        use crate::session::{ContentBlock, Session};

        let tool_id = "call_abc";
        let mut session = Session::default();
        session
            .push_message(ConversationMessage::user_text("Search for files"))
            .unwrap();
        session
            .push_message(ConversationMessage::assistant(vec![
                ContentBlock::ToolUse {
                    id: tool_id.to_string(),
                    name: "search".to_string(),
                    input: "{\"q\":\"*.rs\"}".to_string(),
                    thought_signature: None,
                },
            ]))
            .unwrap();
        session
            .push_message(ConversationMessage::tool_result(
                tool_id,
                "search",
                "found 5 files",
                false,
            ))
            .unwrap();
        session
            .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "Done.".to_string(),
            }]))
            .unwrap();

        let config = CompactionConfig {
            preserve_recent_messages: 1,
            ..CompactionConfig::default()
        };
        let result = compact_session_sync(&session, config);
        let messages = &result.compacted_session.messages;
        for i in 1..messages.len() {
            let curr_is_tool_result = messages[i]
                .blocks
                .first()
                .is_some_and(|b| matches!(b, ContentBlock::ToolResult { .. }));
            if curr_is_tool_result {
                let prev_has_tool_use = messages[i - 1]
                    .blocks
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
                assert!(
                    prev_has_tool_use,
                    "message[{}] is a ToolResult but message[{}] has no ToolUse: {:?}",
                    i,
                    i - 1,
                    messages[i - 1].blocks
                );
            }
        }
    }

    #[test]
    fn build_compaction_prompt_includes_cc_constants() {
        let prompt = super::build_compaction_prompt(None);
        assert!(prompt.contains("CRITICAL: Respond with TEXT ONLY"));
        assert!(prompt.contains("Create a concise checkpoint"));
        assert!(prompt.contains("REMINDER: Do NOT call any tools"));
    }

    #[test]
    fn build_compaction_prompt_appends_custom_instructions() {
        let prompt = super::build_compaction_prompt(Some("Focus on test changes"));
        assert!(prompt.contains("Additional Instructions:"));
        assert!(prompt.contains("Focus on test changes"));
    }

    #[test]
    fn build_compaction_messages_strips_images_and_thinking() {
        let messages = vec![
            ConversationMessage::user_text("hello"),
            ConversationMessage::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "hmm...".to_string(),
                    signature: None,
                },
                ContentBlock::Text {
                    text: "response".to_string(),
                },
            ]),
            ConversationMessage {
                history: None,
                role: MessageRole::User,
                blocks: vec![ContentBlock::Image {
                    data: "base64data".to_string(),
                    mime_type: "image/png".to_string(),
                }],
                usage: None,
                model: None,
                duration_ms: None,
                inputs: Vec::new(),
            },
        ];

        let result = super::build_compaction_messages(&messages, "summarize");

        // Should have 3 original messages + 1 compaction prompt
        assert_eq!(result.len(), 4);

        // Thinking block should be stripped
        assert_eq!(result[1].blocks.len(), 1);
        assert!(matches!(&result[1].blocks[0], ContentBlock::Text { text } if text == "response"));

        // Image should be replaced with placeholder
        assert!(matches!(
            &result[2].blocks[0],
            ContentBlock::Text { text } if text == "[image: image/png]"
        ));

        // Last message is the compaction prompt
        assert!(matches!(
            &result[3].blocks[0],
            ContentBlock::Text { text } if text == "summarize"
        ));
    }

    #[tokio::test]
    async fn async_compact_session_uses_llm_summary() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;

        struct MockCompactionClient;

        #[async_trait]
        impl ApiClient for MockCompactionClient {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used in this test"))
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                assert!(
                    system_prompt.contains("summarizing conversations"),
                    "compaction should use the correct system prompt"
                );
                Ok("<analysis>Mock analysis</analysis>\n<summary>\n1. Primary Request and Intent:\n   User asked to test compaction.\n\n7. Pending Tasks:\n   - Verify LLM compaction works\n</summary>".to_string())
            }
        }

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("three ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = MockCompactionClient;
        let result =
            super::compact_session(&session, config, &mut client, "claude-sonnet-4-6", None)
                .await
                .expect("LLM compaction should succeed");

        assert!(result.removed_message_count > 0);
        assert!(result
            .formatted_summary
            .contains("User asked to test compaction"));
        assert!(
            !result.formatted_summary.contains("Mock analysis"),
            "analysis block should be stripped"
        );
        assert_eq!(
            result.compacted_session.messages[0].role,
            MessageRole::System,
        );
    }

    #[tokio::test]
    async fn async_compact_session_falls_through_on_not_supported() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;

        // Use the default ApiClient impl which returns "not supported"
        struct NoCompactionClient;

        #[async_trait]
        impl ApiClient for NoCompactionClient {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }
        }

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = NoCompactionClient;
        let result =
            super::compact_session(&session, config, &mut client, "claude-sonnet-4-6", None).await;

        // Should fail with ApiError since default impl returns "not supported"
        assert!(result.is_err());
        assert!(matches!(result, Err(super::CompactionError::ApiError(_))));
    }

    #[test]
    fn terminal_failure_marks_without_restating_the_inner_error() {
        let inner = super::CompactionError::ApiError("summarizer unavailable".to_string());
        let rendered = inner.into_terminal().to_string();

        assert_eq!(
            rendered,
            "Context compaction failed: compaction API error: summarizer unavailable; \
             history preserved"
        );
        // What the user reads, not just what a substring grep accepts: the
        // marker and the reassurance each appear exactly once.
        assert_eq!(rendered.matches(super::COMPACTION_FAILED).count(), 1);
        assert_eq!(rendered.matches("history preserved").count(), 1);
    }

    #[test]
    fn terminal_failure_keeps_the_failing_stage_visible() {
        for (error, expected_class) in [
            (
                super::CompactionError::InvalidSummary("truncated".to_string()),
                "invalid compaction summary",
            ),
            (
                super::CompactionError::Persistence("disk full".to_string()),
                "compaction persistence failed",
            ),
        ] {
            let rendered = error.into_terminal().to_string();
            assert!(
                rendered.contains(expected_class),
                "a summary/persistence failure must not report itself as an API error: {rendered}"
            );
            assert_eq!(rendered.matches("history preserved").count(), 1);
        }
    }

    #[test]
    fn terminal_failure_is_idempotent() {
        let once = super::CompactionError::ApiError("boom".to_string()).into_terminal();
        let rendered = once.to_string();
        let twice = once.into_terminal().to_string();

        assert_eq!(rendered, twice);
    }

    #[tokio::test]
    async fn async_compact_nothing_to_compact_on_small_session() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;

        struct PanicIfCalled;

        #[async_trait]
        impl ApiClient for PanicIfCalled {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                panic!("stream should not be called");
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                panic!("send_compaction should not be called on a small session");
            }
        }

        let mut session = Session::new();
        session.messages = vec![ConversationMessage::user_text("hello")];

        let config = super::CompactionConfig::default();
        let mut client = PanicIfCalled;
        let result =
            super::compact_session(&session, config, &mut client, "claude-sonnet-4-6", None).await;

        assert!(matches!(
            result,
            Err(super::CompactionError::NothingToCompact)
        ));
    }

    #[tokio::test]
    async fn async_recompaction_merges_previous_and_new_summaries() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU8, Ordering};

        static CALL_COUNT: AtomicU8 = AtomicU8::new(0);

        struct RecompactionMock;

        #[async_trait]
        impl ApiClient for RecompactionMock {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                let call = CALL_COUNT.fetch_add(1, Ordering::Relaxed);
                if call == 0 {
                    Ok("<summary>\n1. Primary Request and Intent:\n   User investigated compaction flow.\n</summary>".to_string())
                } else {
                    Ok("<summary>\n1. Primary Request and Intent:\n   User added regression tests.\n</summary>".to_string())
                }
            }
        }

        CALL_COUNT.store(0, Ordering::Relaxed);

        // First compaction
        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("Investigate compact ".repeat(100)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "Inspecting the flow ".repeat(100),
            }]),
            ConversationMessage::user_text("recent turn 1"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept 1".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = RecompactionMock;
        let first = super::compact_session(&session, config, &mut client, "sonnet", None)
            .await
            .expect("first compaction");
        assert!(first.removed_message_count > 0);

        // Add new messages to compacted session
        let mut second_session = first.compacted_session.clone();
        second_session
            .push_user_text("Add regression tests ".repeat(100))
            .unwrap();
        second_session
            .push_message(ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "Working on coverage ".repeat(100),
            }]))
            .unwrap();
        second_session.compaction = first.compacted_session.compaction;

        // Second compaction — should merge
        let second = super::compact_session(&second_session, config, &mut client, "sonnet", None)
            .await
            .expect("second compaction");

        assert!(!second
            .formatted_summary
            .contains("Previously compacted context:"));
        assert!(!second
            .formatted_summary
            .contains("Newly compacted context:"));
        assert!(second.summary.contains("User added regression tests."));
        assert!(!second
            .summary
            .contains("User investigated compaction flow."));
    }

    #[tokio::test]
    async fn async_compact_passes_custom_instructions_to_llm() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicBool, Ordering};

        static SAW_INSTRUCTIONS: AtomicBool = AtomicBool::new(false);

        struct InstructionVerifyingMock;

        #[async_trait]
        impl ApiClient for InstructionVerifyingMock {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                // The last message is the compaction prompt — verify it
                // contains the custom instructions.
                let last = messages.last().expect("messages should not be empty");
                let ContentBlock::Text { text: prompt_text } = &last.blocks[0] else {
                    panic!("last message should be text")
                };
                if prompt_text.contains("Focus on TypeScript changes only") {
                    SAW_INSTRUCTIONS.store(true, Ordering::Relaxed);
                }
                Ok("<summary>\nCustom summary.\n</summary>".to_string())
            }
        }

        SAW_INSTRUCTIONS.store(false, Ordering::Relaxed);

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = InstructionVerifyingMock;
        let result = super::compact_session(
            &session,
            config,
            &mut client,
            "sonnet",
            Some("Focus on TypeScript changes only"),
        )
        .await
        .expect("compaction with custom instructions");

        assert!(result.removed_message_count > 0);
        assert!(
            SAW_INSTRUCTIONS.load(Ordering::Relaxed),
            "custom instructions must reach the LLM via the compaction prompt"
        );
    }

    #[test]
    fn build_compaction_messages_filters_thinking_only_messages() {
        // A message with ONLY thinking blocks should be filtered out entirely.
        let messages = vec![
            ConversationMessage::user_text("hello"),
            ConversationMessage::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "deep thought".to_string(),
                    signature: None,
                },
                ContentBlock::Thinking {
                    thinking: "more thought".to_string(),
                    signature: None,
                },
            ]),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "actual response".to_string(),
            }]),
        ];

        let result = super::build_compaction_messages(&messages, "summarize");

        // Original: 3 messages. After filter: user + text-only assistant = 2, plus prompt = 3.
        // The thinking-only assistant message should be dropped.
        assert_eq!(
            result.len(),
            3,
            "thinking-only message should be filtered out: got {:?}",
            result.iter().map(|m| m.blocks.len()).collect::<Vec<_>>()
        );

        // Verify the kept assistant message has the right text
        assert!(matches!(
            &result[1].blocks[0],
            ContentBlock::Text { text } if text == "actual response"
        ));
    }

    #[test]
    fn compaction_usage_aggregation_handles_partial_none() {
        // Some assistant messages have usage, some don't — should aggregate
        // only the ones with usage.
        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "two ".repeat(200),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_creation_input_tokens: 1,
                    cache_read_input_tokens: 0,
                    cost_units: Some(100),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
            ConversationMessage::user_text("three ".repeat(200)),
            // This assistant message has NO usage
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four ".repeat(200),
            }]),
            ConversationMessage::user_text("five ".repeat(200)),
            ConversationMessage::assistant_with_usage(
                vec![ContentBlock::Text {
                    text: "six ".repeat(200),
                }],
                Some(TokenUsage {
                    reported_total_tokens: None,
                    input_tokens: 20,
                    output_tokens: 8,
                    cache_creation_input_tokens: 3,
                    cache_read_input_tokens: 2,
                    cost_units: Some(200),
                    cost_currency: Some(UsageCostCurrency::SudoPoint),
                }),
            ),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let result = compact_session_sync(
            &session,
            CompactionConfig {
                preserve_recent_messages: 2,
                max_estimated_tokens: 1,
            },
        );

        let usage = result
            .compacted_session
            .compaction
            .expect("compaction")
            .usage
            .expect("compacted usage");

        // Should aggregate only the two messages WITH usage, skipping the None one
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 13);
        assert_eq!(usage.cache_creation_input_tokens, 4);
        assert_eq!(usage.cache_read_input_tokens, 2);
        assert_eq!(usage.cost_units, Some(300));
    }

    #[tokio::test]
    async fn compact_session_retries_transient_failures() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU8, Ordering};

        static ATTEMPT: AtomicU8 = AtomicU8::new(0);

        struct FailThenSucceedClient;

        #[async_trait]
        impl ApiClient for FailThenSucceedClient {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                let attempt = ATTEMPT.fetch_add(1, Ordering::Relaxed);
                if attempt < 2 {
                    // A real transport failure (503) arrives here already
                    // classified retryable by the api→runtime boundary.
                    Err(RuntimeError::new("503 server error: overloaded").retryable(true))
                } else {
                    Ok("<summary>Recovered after retry.</summary>".to_string())
                }
            }
        }

        ATTEMPT.store(0, Ordering::Relaxed);

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = FailThenSucceedClient;
        let result = super::compact_session(&session, config, &mut client, "sonnet", None)
            .await
            .expect("should succeed after retries");

        assert!(result.removed_message_count > 0);
        assert!(result.formatted_summary.contains("Recovered after retry"));
        assert!(
            ATTEMPT.load(Ordering::Relaxed) == 3,
            "should have made 3 attempts (2 failures + 1 success)"
        );
    }

    #[tokio::test]
    async fn compact_session_preserves_source_on_prompt_too_long() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU8, Ordering};

        static PTL_ATTEMPT: AtomicU8 = AtomicU8::new(0);

        struct PtlThenSucceedClient;

        #[async_trait]
        impl ApiClient for PtlThenSucceedClient {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                let attempt = PTL_ATTEMPT.fetch_add(1, Ordering::Relaxed);
                if attempt == 0 {
                    // A context-window rejection arrives here already classified
                    // by the api→runtime boundary (not by string-matching).
                    Err(RuntimeError::context_window_blocked(
                        "prompt_too_long: exceeds maximum context length",
                    ))
                } else {
                    // After truncation, message count should be smaller
                    Ok(format!(
                        "<summary>PTL recovered with {} messages.</summary>",
                        messages.len()
                    ))
                }
            }
        }

        PTL_ATTEMPT.store(0, Ordering::Relaxed);

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("three ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = PtlThenSucceedClient;
        let original = session.messages.clone();
        let result = super::compact_session(&session, config, &mut client, "sonnet", None).await;
        assert!(result.is_err());
        assert_eq!(PTL_ATTEMPT.load(Ordering::Relaxed), 1);
        assert_eq!(session.messages, original);
    }

    #[tokio::test]
    async fn compact_session_gives_up_on_permanent_failure() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;

        struct AlwaysFailClient;

        #[async_trait]
        impl ApiClient for AlwaysFailClient {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }

            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                Err(RuntimeError::new("authentication failed"))
            }
        }

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut client = AlwaysFailClient;
        let result = super::compact_session(&session, config, &mut client, "sonnet", None).await;

        assert!(result.is_err());
        match result {
            Err(super::CompactionError::ApiError(msg)) => {
                assert!(msg.contains("authentication failed"));
            }
            other => panic!("expected ApiError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cache_safe_compaction_uses_original_system_prompt() {
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicBool, Ordering};

        static CACHE_SAFE_CALLED: AtomicBool = AtomicBool::new(false);

        struct CacheSafeClient;

        #[async_trait]
        impl ApiClient for CacheSafeClient {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("not used"))
            }

            async fn send_cache_safe_compaction(
                &mut self,
                request: ApiRequest,
                compaction_prompt: &str,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                CACHE_SAFE_CALLED.store(true, Ordering::SeqCst);
                assert!(
                    request
                        .system_prompt
                        .render()
                        .contains("test system prompt"),
                    "cache-safe compaction must use the original system prompt"
                );
                assert!(
                    compaction_prompt.contains("CRITICAL: Respond with TEXT ONLY"),
                    "compaction prompt must include no-tools preamble"
                );
                Ok("<analysis>Cache-safe analysis</analysis>\n<summary>\n1. Primary Request and Intent:\n   Cache-safe compaction test.\n</summary>".to_string())
            }
        }

        CACHE_SAFE_CALLED.store(false, Ordering::SeqCst);

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("three ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];

        let config = super::CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };
        let mut system_prompt = crate::prompt::SystemPrompt::default();
        system_prompt.override_static_sections("test system prompt");

        let mut client = CacheSafeClient;
        let result = super::compact_session_cache_safe(
            &session,
            config,
            &mut client,
            "claude-sonnet-4-6",
            &system_prompt,
            None,
        )
        .await
        .expect("cache-safe compaction should succeed");

        assert!(CACHE_SAFE_CALLED.load(Ordering::SeqCst));
        assert!(result.removed_message_count > 0);
        assert!(result
            .formatted_summary
            .contains("Cache-safe compaction test"));
    }

    /// Mock that records the output cap of every cache-safe compaction request
    /// and can fail the first one the way a blocked context window does.
    struct CapRecorder {
        thinking: bool,
        caps: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
        block_first: bool,
    }

    #[async_trait::async_trait]
    impl crate::conversation::ApiClient for CapRecorder {
        async fn stream(
            &mut self,
            _request: crate::conversation::ApiRequest,
        ) -> Result<crate::conversation::AssistantEventStream, crate::conversation::RuntimeError>
        {
            Err(crate::conversation::RuntimeError::new("not used"))
        }

        fn thinking_enabled(&self) -> bool {
            self.thinking
        }

        async fn send_cache_safe_compaction(
            &mut self,
            _request: crate::conversation::ApiRequest,
            _compaction_prompt: &str,
            max_tokens: u32,
        ) -> Result<String, crate::conversation::RuntimeError> {
            let first = {
                let mut caps = self.caps.lock().expect("caps");
                caps.push(max_tokens);
                caps.len() == 1
            };
            if first && self.block_first {
                return Err(crate::conversation::RuntimeError::context_window_blocked(
                    "input length and `max_tokens` exceed context limit",
                ));
            }
            Ok("<summary>\n1. Primary Request and Intent:\n   cap test.\n</summary>".to_string())
        }
    }

    fn session_worth_compacting() -> Session {
        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("one ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "two ".repeat(200),
            }]),
            ConversationMessage::user_text("three ".repeat(200)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "four ".repeat(200),
            }]),
            ConversationMessage::user_text("recent"),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "kept".to_string(),
            }]),
        ];
        session
    }

    async fn caps_for_cache_safe_compaction(thinking: bool, block_first: bool) -> Vec<u32> {
        let caps = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut client = CapRecorder {
            thinking,
            caps: std::sync::Arc::clone(&caps),
            block_first,
        };
        super::compact_session_cache_safe(
            &session_worth_compacting(),
            super::CompactionConfig {
                preserve_recent_messages: 2,
                max_estimated_tokens: 1,
            },
            &mut client,
            "claude-sonnet-4-6",
            &crate::prompt::SystemPrompt::default(),
            None,
        )
        .await
        .expect("cache-safe compaction should succeed");
        drop(client);
        std::sync::Arc::try_unwrap(caps)
            .expect("the client is gone, so this is the last handle")
            .into_inner()
            .expect("caps")
    }

    #[tokio::test]
    async fn cache_safe_compaction_asks_for_a_cap_that_can_host_the_turns_thinking_budget() {
        // The value of `thinking` is part of Anthropic's cache key, and the API
        // ties the budget to the output cap (`budget_tokens < max_tokens`). With
        // a 12K cap the provider clamped the budget to 6000 while the turn whose
        // prefix this request replays byte-for-byte had declared 32000 — so the
        // one request built to reuse the cache read none of it, at HTTP 200.
        // Measured, three interleaved repetitions per arm
        // (`ladder/tools/cache_prefix_probe.py --pairs budget-changed-on-turn2
        // thinking-on-returned`): budget changed -> read 0 / write 3132, 3153;
        // budget unchanged -> read 3041 / 3026 / 3020.
        let budget = crate::model_capabilities::thinking_budget_tokens("claude-sonnet-4-6");
        let caps = caps_for_cache_safe_compaction(true, false).await;

        assert_eq!(caps, vec![super::COMPACT_MAX_OUTPUT_TOKENS + budget]);
        assert!(
            budget < caps[0],
            "the provider must not have to clamp the budget: {budget} vs cap {}",
            caps[0]
        );
    }

    #[tokio::test]
    async fn cache_safe_compaction_keeps_the_small_cap_when_thinking_is_off() {
        // Nothing to match, so do not reserve window headroom for it.
        assert_eq!(
            caps_for_cache_safe_compaction(false, false).await,
            vec![super::COMPACT_MAX_OUTPUT_TOKENS]
        );
    }

    #[tokio::test]
    async fn cache_safe_compaction_falls_back_to_the_small_cap_when_the_window_rejects_it() {
        // `input + max_tokens` is what the window admits, and this path also
        // runs *after* a provider window rejection, where the extra reservation
        // is exactly what fails. Compaction is the only thing that can shrink
        // the history and a window rejection here is terminal, so the prefix
        // read is what gives way — not the compaction.
        let budget = crate::model_capabilities::thinking_budget_tokens("claude-sonnet-4-6");
        assert_eq!(
            caps_for_cache_safe_compaction(true, true).await,
            vec![
                super::COMPACT_MAX_OUTPUT_TOKENS + budget,
                super::COMPACT_MAX_OUTPUT_TOKENS
            ],
        );
    }

    #[tokio::test]
    async fn compaction_retries_a_transport_error_then_succeeds() {
        // Phase 3: the retry loop keys off the typed `RuntimeError.is_retryable()`
        // bit, not a string match. A transport-transient failure (retryable=true)
        // must be retried within MAX_COMPACT_RETRIES and then succeed.
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU8, Ordering};

        static CALLS: AtomicU8 = AtomicU8::new(0);
        struct RetryMock;
        #[async_trait]
        impl ApiClient for RetryMock {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("unused"))
            }
            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                if CALLS.fetch_add(1, Ordering::Relaxed) == 0 {
                    // Transport error carrying a message that does NOT contain any
                    // legacy retry keyword — proving classification comes from the
                    // typed bit, not the string.
                    Err(RuntimeError::new("upstream hiccup").retryable(true))
                } else {
                    Ok("<summary>\n1. Primary Request and Intent:\n   ok.\n</summary>".to_string())
                }
            }
        }
        CALLS.store(0, Ordering::Relaxed);

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("Do work ".repeat(100)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "Working ".repeat(100),
            }]),
        ];
        let mut mock = RetryMock;
        let result = super::compact_session(
            &session,
            super::CompactionConfig {
                preserve_recent_messages: 0,
                max_estimated_tokens: 1,
            },
            &mut mock,
            "claude-sonnet-4-6",
            None,
        )
        .await;
        assert!(result.is_ok(), "should succeed after one retry: {result:?}");
        assert_eq!(CALLS.load(Ordering::Relaxed), 2, "expected one retry");
    }

    #[tokio::test]
    async fn compaction_does_not_retry_a_context_window_error() {
        // A context-window rejection can never be fixed by resending the same
        // oversized request, so it must fail on the first attempt — driven by
        // the typed `is_context_window_blocked()` bit, no string match.
        use crate::conversation::{ApiClient, ApiRequest, AssistantEventStream, RuntimeError};
        use async_trait::async_trait;
        use std::sync::atomic::{AtomicU8, Ordering};

        static CALLS: AtomicU8 = AtomicU8::new(0);
        struct OverflowMock;
        #[async_trait]
        impl ApiClient for OverflowMock {
            async fn stream(
                &mut self,
                _request: ApiRequest,
            ) -> Result<AssistantEventStream, RuntimeError> {
                Err(RuntimeError::new("unused"))
            }
            async fn send_compaction(
                &mut self,
                _model: &str,
                _system_prompt: &str,
                _messages: Vec<ConversationMessage>,
                _max_tokens: u32,
            ) -> Result<String, RuntimeError> {
                CALLS.fetch_add(1, Ordering::Relaxed);
                // A generic-looking message: only the typed bit marks it as a
                // context-window failure, so a string matcher would have missed
                // it and wrongly retried.
                Err(RuntimeError::context_window_blocked("request rejected"))
            }
        }
        CALLS.store(0, Ordering::Relaxed);

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("Do work ".repeat(100)),
            ConversationMessage::assistant(vec![ContentBlock::Text {
                text: "Working ".repeat(100),
            }]),
        ];
        let mut mock = OverflowMock;
        let result = super::compact_session(
            &session,
            super::CompactionConfig {
                preserve_recent_messages: 0,
                max_estimated_tokens: 1,
            },
            &mut mock,
            "claude-sonnet-4-6",
            None,
        )
        .await;
        assert!(result.is_err(), "context-window overflow must not succeed");
        assert_eq!(
            CALLS.load(Ordering::Relaxed),
            1,
            "context-window error must not be retried"
        );
    }

    #[test]
    fn compaction_keeps_the_thinking_blocks_in_the_preserved_tail() {
        // Guards against a plausible-looking regression. The tail's thinking
        // blocks end up stranded behind a summary that replaced the history
        // they were produced against, so stripping them reads as the careful
        // thing to do. Measured live over three interleaved repetitions, the
        // third request of a post-compaction session read 1148 / 1132 / 1135
        // with the blocks kept and 0 / 0 / 0 with them stripped: the prefix
        // cache is a byte hash, so a stranded block is inert, and removing a
        // block the server did issue is the root cause signed replay exists to
        // fix. Here the removal would be permanent, so every later request pays
        // it. Replaying them is also accepted — the probe measured 200, not the
        // 400 that "a block is only valid in its original position" predicts.
        let config = CompactionConfig {
            preserve_recent_messages: 2,
            max_estimated_tokens: 1,
        };

        let mut session = Session::new();
        session.messages = vec![
            ConversationMessage::user_text("start ".repeat(200)),
            ConversationMessage::tool_result("t0", "early-tool", "x".repeat(800), false),
            ConversationMessage::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "the tail's own reasoning".to_string(),
                    signature: Some("sig-tail".to_string()),
                },
                ContentBlock::Text {
                    text: "kept".to_string(),
                },
            ]),
            ConversationMessage::assistant(vec![
                ContentBlock::RedactedThinking {
                    data: "\"ciphertext\"".to_string(),
                },
                ContentBlock::Text {
                    text: "also kept".to_string(),
                },
            ]),
        ];

        let result = compact_session_sync(&session, config);
        assert!(result.removed_message_count > 0, "the session must compact");

        let signed = result
            .compacted_session
            .messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter(|block| matches!(block, ContentBlock::Thinking { .. }))
            .count();
        let redacted = result
            .compacted_session
            .messages
            .iter()
            .flat_map(|message| &message.blocks)
            .filter(|block| matches!(block, ContentBlock::RedactedThinking { .. }))
            .count();
        assert_eq!(
            (signed, redacted),
            (1, 1),
            "compaction must carry the tail's thinking blocks through untouched: {:#?}",
            result.compacted_session.messages
        );
    }
}
