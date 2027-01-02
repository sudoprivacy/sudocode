//! ACP server implementation using the official `agent-client-protocol` SDK.
//!
//! This module provides an SDK-based ACP server with full ACP 1.0 compliance
//! including capabilities declaration, session cancel, permission-mode switching,
//! model switching, image input, and permission-prompt bridging (elicitation).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc as StdArc;
use std::sync::{Arc, Mutex};

use commands::AcpSlashCommandSpec;
use futures::FutureExt;

use agent_client_protocol::role::acp::{Agent, Client};
// NOTE: `ConnectTo` and `ConnectionTo` are different SDK concepts:
//   - `ConnectTo<R>`:    trait for wiring up a transport (Stdio, Lines, etc.)
//   - `ConnectionTo<R>`: runtime handle passed to handlers for sending messages
use agent_client_protocol::{
    on_receive_dispatch, on_receive_notification, on_receive_request, ConnectTo, ConnectionTo,
    Dispatch, Error, Handled, JsonRpcMessage, JsonRpcRequest, JsonRpcResponse, Responder,
};
use agent_client_protocol_schema::{
    AgentCapabilities, AgentNotification, AvailableCommand, AvailableCommandInput,
    AvailableCommandsUpdate, CancelNotification, ClientRequest, CloseSessionRequest,
    CloseSessionResponse, ContentBlock, ContentChunk, ExtNotification, ExtRequest, Implementation,
    InitializeRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse,
    LoadSessionRequest, LoadSessionResponse, McpCapabilities, McpServer, NewSessionRequest,
    NewSessionResponse, PermissionOption, PermissionOptionId, PermissionOptionKind,
    PromptCapabilities, PromptRequest, PromptResponse, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SessionCapabilities,
    SessionCloseCapabilities, SessionInfo, SessionListCapabilities, SessionNotification,
    SessionUpdate, SetSessionModelRequest, SetSessionModelResponse, StopReason, TextContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, UnstructuredCommandInput, Usage,
};
use engine_core::engine_events::CompletionAction;
use engine_core::{AuthMode, DirectToolError, EngineDelegate, EngineEvent};
use engine_host::config::AllowedToolSet;
use engine_host::{SessionEngine, SessionLifecycle};
use runtime::config::{
    ConfigSource, McpRemoteServerConfig, McpServerConfig, McpStdioServerConfig,
    ScopedMcpServerConfig,
};
use runtime::workspace_root::WorkspaceRootScope;
use runtime::HookAbortSignal;
use runtime::SystemPromptOverrides;
use runtime::UsageCostCurrency;
use runtime::{PermissionMode, PermissionPromptDecision, PermissionRequest, QuestionPromptAnswer};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::peer_input::{PeerInput, PEER_INPUT_OFFERS};
use crate::session_ops;
use crate::subagent_completions::{
    self, Delivery, ReplayRequest, ReplayResponse, TaskOperation, TaskPurgeRequest,
    TaskReplayRequest, TaskResponse, TaskSuppressRequest,
};

/// Error type returned by ACP agent implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpError {
    InvalidParams(String),
    Internal(String),
    /// `session/load` named a well-formed session id that this workspace never
    /// persisted. Carries the requested id; nothing was loaded or created.
    SessionNotFound(String),
    /// A prompt-turn failure that arrived already classified by the runtime
    /// (via [`runtime::RuntimeError`]'s typed bits). Carrying the classification
    /// here — instead of flattening to a bare `Internal(String)` and later
    /// re-guessing it by string-matching — is what lets the ACP surface pick
    /// the right user-facing message from the who-can-act taxonomy.
    Turn {
        message: String,
        /// The request exceeded the model's context window (taxonomy: Model,
        /// then Human once compaction is exhausted). Terminal for the turn.
        context_window: bool,
    },
}

/// What a client shows when context maintenance ends the run.
const COMPACTION_FAILED_MESSAGE: &str = "上下文压缩失败，本次对话已停止。已有对话历史已保留。";

/// Friendly guidance shown when a request exceeds the model's context window.
/// Single source so the typed (turn) path and the legacy string-sniff fallback
/// cannot drift apart.
const CONTEXT_WINDOW_EXCEEDED_MESSAGE: &str = "[context_window_exceeded] 请求超出了模型的上下文限制。\n\n建议解决方案：\n1. 压缩或清除对话历史后重新开始\n2. 使用较小的图片或简化输入内容\n3. 使用支持更大上下文的模型";

impl AcpError {
    #[must_use]
    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::InvalidParams(message.into())
    }

    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self::Internal(message.into())
    }

    #[must_use]
    pub fn session_not_found(session_id: impl Into<String>) -> Self {
        Self::SessionNotFound(session_id.into())
    }

    /// Build a turn error from a runtime error, capturing its typed
    /// classification so the ACP surface never has to re-derive behavior by
    /// string-matching the message.
    #[must_use]
    pub fn from_turn_error(error: &runtime::RuntimeError) -> Self {
        Self::Turn {
            message: error.to_string(),
            context_window: error.is_context_window_blocked(),
        }
    }

    /// Generate a user-friendly error message with actionable suggestions.
    #[must_use]
    pub fn user_friendly_message(&self) -> String {
        // A turn error carries its classification typed — decide from the
        // taxonomy bucket, not by string-matching the rendered message.
        let raw_message = match self {
            Self::Turn {
                message,
                context_window,
            } => {
                if *context_window {
                    return CONTEXT_WINDOW_EXCEEDED_MESSAGE.to_string();
                }
                message
            }
            Self::InvalidParams(msg) | Self::Internal(msg) => msg,
            Self::SessionNotFound(session_id) => return format!("session not found: {session_id}"),
        };

        if raw_message.contains(runtime::COMPACTION_FAILED) {
            return COMPACTION_FAILED_MESSAGE.to_string();
        }

        if raw_message.contains("[context_window_exceeded]") {
            return raw_message.clone();
        }

        // Check for specific error types and provide friendly messages.
        // A context-window rejection that reaches here was not classified by
        // the prompt path (which knows whether history was compactable), so
        // do not guess a sub-class: a long history and a single oversized
        // message are different problems with different fixes.
        if raw_message.contains("context_window_blocked")
            || raw_message.contains("Context window blocked")
        {
            return CONTEXT_WINDOW_EXCEEDED_MESSAGE.to_string();
        }

        if raw_message.contains("authentication")
            || raw_message.contains("认证失败")
            || raw_message.contains("AUTH")
        {
            return "认证失败，请检查您的账户配置。\n\n建议解决方案：\n1. 检查 API 密钥或订阅是否有效\n2. 重新登录账户\n3. 检查网络连接".to_string();
        }

        if raw_message.contains("timeout")
            || raw_message.contains("Timeout")
            || raw_message.contains("timed out")
        {
            return "请求超时，模型响应时间过长。\n\n建议解决方案：\n1. 简化输入内容\n2. 检查网络连接\n3. 稍后重试".to_string();
        }

        if raw_message.contains("rate limit")
            || raw_message.contains("RateLimit")
            || raw_message.contains("429")
        {
            return "请求频率过高，请稍后重试。\n\n建议解决方案：\n1. 等待几分钟后重试\n2. 减少请求频率".to_string();
        }

        if raw_message.contains("network")
            || raw_message.contains("connection")
            || raw_message.contains("Connection")
        {
            return "网络连接出现问题。\n\n建议解决方案：\n1. 检查网络连接\n2. 检查代理设置\n3. 稍后重试".to_string();
        }

        if raw_message.contains("permission") || raw_message.contains("Permission") {
            return "权限不足，无法执行此操作。\n\n建议解决方案：\n1. 检查文件或目录权限\n2. 检查账户权限配置".to_string();
        }

        // Default: return a simplified message
        if raw_message.len() > 200 {
            format!(
                "发生错误：{}\n\n请尝试简化输入或稍后重试。",
                raw_message.chars().take(100).collect::<String>()
            )
        } else {
            format!("发生错误：{raw_message}\n\n请尝试简化输入或稍后重试。")
        }
    }
}

impl std::fmt::Display for AcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams(message) | Self::Internal(message) | Self::Turn { message, .. } => {
                f.write_str(message)
            }
            Self::SessionNotFound(session_id) => write!(f, "session not found: {session_id}"),
        }
    }
}

impl std::error::Error for AcpError {}

/// Configuration for the SDK-based ACP server — everything needed to build a
/// [`SessionEngine`] per ACP session, plus the CLI build metadata `/doctor`
/// surfaces. Handed in by the composition root (`scode acp`), which owns the
/// resolved model / allowed-tools / auth / build constants.
#[derive(Debug, Clone)]
pub struct SdkAcpConfig {
    pub agent_version: String,
    pub model: String,
    pub model_flag_raw: Option<String>,
    pub permission_mode_override: Option<PermissionMode>,
    pub reasoning_effort: Option<String>,
    /// `--allowed-tools` restriction, threaded into every session's engine.
    pub allowed_tools: Option<AllowedToolSet>,
    /// `--auth` override (`None` = auto-resolve from model + config).
    pub auth_mode: Option<AuthMode>,
    /// `GIT_SHA` build constant, for the `/doctor` System check.
    pub git_sha: Option<String>,
    /// `TARGET` build constant, for the `/doctor` System check.
    pub build_target: Option<String>,
}

// ---------------------------------------------------------------------------
// Custom session extensions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "_sudocode/session/memory", response = MemoryResponse)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MemoryRequest {
    session_id: String,
    operation: runtime::memory::management::MemoryOperation,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcResponse)]
pub(crate) struct MemoryResponse {
    result: runtime::memory::management::MemoryResult,
}

/// Request to change the permission mode for a session.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "session/setPermissionMode", response = SetPermissionModeResponse)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SetPermissionModeRequest {
    pub session_id: String,
    pub permission_mode: String,
}

/// Response to a permission mode change.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcResponse)]
pub(crate) struct SetPermissionModeResponse {}

// ---------------------------------------------------------------------------
// Custom extension: _sudocode/agent/cancel (sub-agent events contract)
// ---------------------------------------------------------------------------

/// Stop one running sub-agent of a session that opted into sub-agent events.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "_sudocode/agent/cancel", response = CancelSubagentResponse)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CancelSubagentRequest {
    pub session_id: String,
    pub agent_id: String,
}

/// `cancelled: false` means the agent had already finished.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcResponse)]
pub(crate) struct CancelSubagentResponse {
    pub cancelled: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "_sudocode/session/pause_tools", response = PauseToolsResponse)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PauseToolsRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcResponse)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PauseToolsResponse {
    pub pause_epoch: u64,
    pub is_quiescent: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcRequest)]
#[request(method = "_sudocode/session/resume_tools", response = ResumeToolsResponse)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResumeToolsRequest {
    pub session_id: String,
    pub pause_epoch: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, JsonRpcResponse)]
pub(crate) struct ResumeToolsResponse {}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SessionObservationRequest {
    pub session_id: String,
}

// ---------------------------------------------------------------------------
// Custom extension: _sudocode/a2a/* (direct A2A requests)
// ---------------------------------------------------------------------------

// Served from the catch-all dispatch rather than as typed handlers: every typed
// handler nests the server's type one level deeper, and the chain is already at
// the depth the compiler lays out by default in every crate that runs it.
mod host_goal;
mod scheduled;
const TASKS_METHOD: &str = "_sudocode/session/tasks";
const RUNTIME_STATUS_METHOD: &str = "_sudocode/session/status";
const DIRECT_SEND_METHOD: &str = "_sudocode/a2a/send";
const DIRECT_AGENT_LIST_METHOD: &str = "_sudocode/a2a/agent_list";

/// The tool's own result, verbatim. `isError` reports a failed call; it does
/// not prove that nothing was sent.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectA2aResponse {
    content: String,
    is_error: bool,
    /// Present when the operation has not executed and awaits a durable decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_interaction: Option<engine_core::engine_events::InteractionReceipt>,
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    meta: Option<serde_json::Value>,
}

/// `_meta.sudocode` key a client sets in `clientCapabilities` (and scode
/// echoes in the `initialize` result) to opt into sub-agent events.
pub const SUBAGENT_EVENTS_META_KEY: &str = "subagentEvents";
/// The contract version this build speaks.
const SUBAGENT_EVENTS_VERSION: u64 = 1;

/// The sub-agent events version a client asked for in
/// `clientCapabilities._meta.sudocode.subagentEvents`, capped at ours.
/// Anything malformed is "not asked": an extension field never fails
/// `initialize`.
fn subagent_events_version(meta: Option<&agent_client_protocol_schema::Meta>) -> Option<u64> {
    let version = meta?
        .get("sudocode")?
        .get(SUBAGENT_EVENTS_META_KEY)?
        .get("version")?
        .as_u64()?;
    (version >= 1).then_some(version.min(SUBAGENT_EVENTS_VERSION))
}

pub use crate::peer_input::PEER_INPUT_META_KEY;

/// ACP presentation subscriptions and durable wire delivery. All lifecycle
/// observations originate from the session's shared engine event stream.
pub struct SessionSubagents {
    completion: Option<Arc<Delivery>>,
}

impl SessionSubagents {
    fn new(completion: Option<Arc<Delivery>>) -> Arc<Self> {
        Arc::new(Self { completion })
    }

    pub(crate) fn completion_delivery(&self) -> Option<Arc<Delivery>> {
        self.completion.clone()
    }

    async fn set_connection(&self, connection: ConnectionTo<Client>) -> Result<(), AcpError> {
        if let Some(delivery) = &self.completion {
            delivery
                .bind(connection)
                .await
                .map_err(AcpError::internal)?;
        }
        Ok(())
    }
}

impl Drop for SessionSubagents {
    fn drop(&mut self) {
        if let Some(delivery) = &self.completion {
            delivery.unbind();
        }
    }
}

/// Convert the ACP `mcp_servers` carried by `session/new` / `session/load`
/// into scode-internal scoped MCP configs, keyed by server name. The session
/// `cwd` becomes each stdio server's `current_dir` so relative `command`
/// paths resolve against the session working directory.
///
/// Remote servers use the same runtime transports as configured CLI servers.
/// This lets a managed session connect without spawning a host subprocess or
/// requiring its virtual workspace to exist in the host filesystem.
fn acp_mcp_servers_to_scoped(
    acp_servers: &[McpServer],
    cwd: &std::path::Path,
) -> BTreeMap<String, ScopedMcpServerConfig> {
    let mut out = BTreeMap::new();
    for server in acp_servers {
        match server {
            McpServer::Stdio(stdio) => {
                let env = stdio
                    .env
                    .iter()
                    .map(|variable| (variable.name.clone(), variable.value.clone()))
                    .collect();
                let config = McpServerConfig::Stdio(McpStdioServerConfig {
                    command: stdio.command.to_string_lossy().into_owned(),
                    args: stdio.args.clone(),
                    env,
                    current_dir: Some(cwd.to_path_buf()),
                    tool_call_timeout_ms: None,
                });
                out.insert(
                    stdio.name.clone(),
                    ScopedMcpServerConfig {
                        scope: ConfigSource::Local,
                        config,
                    },
                );
            }
            McpServer::Http(http) => {
                out.insert(
                    http.name.clone(),
                    ScopedMcpServerConfig {
                        scope: ConfigSource::Local,
                        config: McpServerConfig::Http(McpRemoteServerConfig {
                            url: http.url.clone(),
                            headers: http
                                .headers
                                .iter()
                                .map(|header| (header.name.clone(), header.value.clone()))
                                .collect(),
                            headers_helper: None,
                            oauth: None,
                        }),
                    },
                );
            }
            McpServer::Sse(sse) => {
                out.insert(
                    sse.name.clone(),
                    ScopedMcpServerConfig {
                        scope: ConfigSource::Local,
                        config: McpServerConfig::Sse(McpRemoteServerConfig {
                            url: sse.url.clone(),
                            headers: sse
                                .headers
                                .iter()
                                .map(|header| (header.name.clone(), header.value.clone()))
                                .collect(),
                            headers_helper: None,
                            oauth: None,
                        }),
                    },
                );
            }
            _ => {}
        }
    }
    out
}

/// Sniff the MIME type of a base64-encoded image from its leading bytes.
///
/// Inspects the first few characters of the base64 data to detect the format.
/// Falls back to `image/png` when the prefix is unrecognised.
pub(crate) fn sniff_image_mime(base64_data: &str) -> &'static str {
    if base64_data.starts_with("iVBOR") {
        "image/png"
    } else if base64_data.starts_with("/9j/") {
        "image/jpeg"
    } else if base64_data.starts_with("R0lGO") {
        "image/gif"
    } else if base64_data.starts_with("UklGR") {
        "image/webp"
    } else {
        "image/png"
    }
}

/// Extract plain text from a slice of ACP `ContentBlock`s. Image blocks are
/// tracked separately and returned as `(text, images)`.
pub(crate) fn extract_content_from_blocks(
    blocks: &[ContentBlock],
) -> Result<(String, Vec<(String, String)>), AcpError> {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(tc) => {
                let t = tc.text.trim();
                if !t.is_empty() {
                    texts.push(t.to_owned());
                }
            }
            ContentBlock::Image(ic) => {
                let mime = if ic.mime_type.is_empty() {
                    sniff_image_mime(&ic.data).to_owned()
                } else {
                    ic.mime_type.clone()
                };
                images.push((ic.data.clone(), mime));
            }
            _ => {}
        }
    }
    if texts.is_empty() && images.is_empty() {
        return Err(AcpError::invalid_params(
            "prompt must include at least one non-empty text or image content block",
        ));
    }
    Ok((texts.join("\n"), images))
}

/// Re-export `StopReason` so the CLI crate doesn't need a direct dep on
/// the schema crate.
pub use agent_client_protocol_schema::StopReason as AcpStopReason;

/// Token usage data returned by a prompt turn.
#[derive(Debug, Clone, Default)]
pub struct PromptUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub token_breakdown_complete: Option<bool>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub context_window_tokens: Option<u64>,
    pub estimated_session_tokens: Option<u64>,
    pub cost_units: Option<u64>,
    pub cost_currency: Option<UsageCostCurrency>,
    /// Cumulative usage for the entire session, exposed via _meta.sudocode.cumulativeUsage
    pub cumulative_usage: Option<CumulativeUsage>,
    /// `true` when the transcript was compacted automatically during this
    /// turn (pre-turn overflow protection or the in-turn threshold path),
    /// exposed via `_meta.sudocode.autoCompacted`.
    pub auto_compacted: bool,
}

/// Cumulative token usage for the entire session.
#[derive(Debug, Clone, Default)]
pub struct CumulativeUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
}

/// Translate a slash-command spec into the ACP `AvailableCommand` advertised in
/// `available_commands_update`. A free function (not a `From` impl) because
/// `AcpSlashCommandSpec` lives in `commands` and `AvailableCommand` in the ACP
/// SDK — neither is local to this crate, so the orphan rule forbids the impl.
fn available_command_from_spec(spec: &AcpSlashCommandSpec) -> AvailableCommand {
    AvailableCommand::new(spec.name, spec.description).input(
        spec.input_hint
            .map(|hint| AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(hint))),
    )
}

/// Extension routing stays on the existing dispatch lane, outside session execution locks.
async fn drive_input(
    req: crate::input_control::InputRequest,
    registry: SharedSessionRegistry,
    connection: ConnectionTo<Client>,
) -> Result<serde_json::Value, AcpError> {
    let driver = registry
        .driver(&req.session_id)
        .ok_or_else(|| AcpError::invalid_params("Unknown session"))?;
    let action = req.action.into_engine()?;
    driver.subscribe_input_updates();
    driver
        .input(action, connection)
        .await
        .map_err(AcpError::internal)
}

async fn recover_session(
    req: crate::recovery::RecoveryRequest,
    registry: SharedSessionRegistry,
    connection: ConnectionTo<Client>,
) -> Result<serde_json::Value, AcpError> {
    if req.offset != 0 && req.revision.is_none() {
        return Err(AcpError::invalid_params(
            "history pages after offset zero require a revision",
        ));
    }
    let driver = registry
        .driver(&req.session_id)
        .ok_or_else(|| AcpError::invalid_params("Unknown session"))?;
    // The control address survives native /clear, /resume and /session fork.
    // Bind this read to the current transcript, then let the engine validate
    // that binding again after storage has been read.
    let durable_session_id = driver.durable_session_id();
    driver
        .bind(connection.clone())
        .await
        .map_err(AcpError::internal)?;
    let history = driver
        .history_page(durable_session_id.clone(), req.offset, req.revision)
        .await
        .map_err(AcpError::internal)?;
    let current = if req.offset == 0 {
        let interactions = driver
            .replay_interactions()
            .await
            .map_err(AcpError::internal)?;
        let input = driver
            .input(
                engine_core::engine_events::InputAction::Snapshot,
                connection,
            )
            .await
            .map_err(AcpError::internal)?;
        let status = driver
            .observation(|request_id| engine_core::EngineCommand::RuntimeStatus { request_id })
            .await
            .map_err(AcpError::internal)?;
        Some(json!({"interactions":interactions,"input":input,"status":status}))
    } else {
        None
    };
    if driver.durable_session_id() != durable_session_id {
        return Err(AcpError::internal("session changed during recovery"));
    }
    Ok(
        json!({"history":history,"current":current,"display":"separate_snapshot",
        "livePrefixAvailable":false,"inputReplay":"never"}),
    )
}

#[derive(Debug, Clone, Copy, Default)]
struct ManagedCapabilities {
    tools: bool,
    context: bool,
    evidence: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct SessionMethods {
    memory: bool,
    tasks: bool,
    cron: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ConnectionCapabilities {
    mcp: ManagedCapabilities,
    session: SessionMethods,
    vault_approval: bool,
}

impl ConnectionCapabilities {
    fn snapshot(shared: &Mutex<Self>) -> Self {
        *shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ordinary controller turns use the same session-bound notification and control routes.
async fn drive_prompt(
    req: PromptRequest,
    registry: SharedSessionRegistry,
    config: SdkAcpConfig,
    cx: ConnectionTo<Client>,
    capabilities: ConnectionCapabilities,
) -> Result<(PromptResponse, String), AcpError> {
    let (prompt_text, images) = extract_content_from_blocks(&req.prompt)?;
    let sid = req.session_id.to_string();
    let admitted_engine = registry
        .engine(&sid)
        .ok_or_else(|| AcpError::invalid_params(format!("unknown sessionId: {sid}")))?;
    let (admitted_epoch, is_paused) = admitted_engine.tool_control();
    if is_paused {
        return Err(AcpError::invalid_params(
            "Tool execution is paused by the user",
        ));
    }
    let is_slash_command = prompt_text.starts_with('/');
    // Bang mode skips host system reminders before looking for the command.
    let is_management =
        is_slash_command || commands::bash_mode::parse_bang_prompt(&prompt_text).is_some();
    let claim = host_goal::prompt(&req, registry.managed_root.is_some(), is_management)?;
    let driver = registry
        .driver(&sid)
        .ok_or_else(|| AcpError::invalid_params("Unknown session"))?;
    if driver.has_native_renderer() {
        if is_management {
            return Err(AcpError::invalid_params(
                "Use the terminal for native session settings and shell commands",
            ));
        }
        let _lane = registry.enter_lane(&sid).await;
        let engine = validate_prompt_admission(&registry, &sid, &admitted_engine, admitted_epoch)?;
        let context = prompt_context(&req, capabilities.mcp, is_management)?;
        return submit_native_prompt(prompt_text, images, context, &driver, &engine, cx, &sid)
            .await;
    }
    // Same-session ordering: wait (asynchronously) for this
    // session's lane; other sessions are unaffected.
    let _lane = registry.enter_lane(&sid).await;
    let lifecycle = driver
        .lifecycle(!is_management)
        .await
        .map_err(AcpError::invalid_params)?;
    let session_cwd = registry.cwd(&sid);
    let cwd_lease = registry.cwd_lease();
    let subagents = registry.subagents(&sid);
    if let Some(subagents) = &subagents {
        subagents.set_connection(cx.clone()).await?;
    }
    // Connection setup can yield. Stop or replacement during that wait must
    // still invalidate the original prompt admission.
    let engine = validate_prompt_admission(&registry, &sid, &admitted_engine, admitted_epoch)?;
    let mut context = prompt_context(&req, capabilities.mcp, is_management)?;
    context.host_managed_goal = claim;
    let evidence = context
        .knowledge
        .as_ref()
        .is_some_and(runtime::managed_tools::KnowledgeContext::evidence);
    let context = Some(context);
    let holds_cwd_lease =
        is_slash_command && session_ops::slash_command_holds_cwd_lease(&prompt_text);
    let mut watch = if capabilities.session.cron && !is_management {
        scheduled::Watch::open(&engine, &req).await?
    } else {
        None
    };
    let (_listener, mut events) = driver.listen(cx.clone(), capabilities.vault_approval);
    let _cwd_guard = if holds_cwd_lease {
        let cwd = session_cwd.clone().unwrap_or_else(|| PathBuf::from("."));
        Some(
            tokio::task::spawn_blocking(move || cwd_lease.acquire(&cwd))
                .await
                .map_err(|e| AcpError::internal(e.to_string()))?
                .map_err(|e| AcpError::internal(e.to_string()))?,
        )
    } else {
        None
    };
    let progress = {
        let command = prompt_engine_command(prompt_text, images, context, is_management, &config);
        driver.send(command).map_err(AcpError::internal)?;
        let mut progress = collect_prompt_events(
            &mut events,
            &engine,
            if is_management {
                PromptTarget::Management
            } else {
                PromptTarget::Conversation
            },
            &driver,
            &cx,
            &sid,
            &mut watch,
        )
        .await;
        if let Some(watch) = watch {
            drop(lifecycle);
            watch
                .finish(&mut progress, &mut events, &engine, &driver, &cx, &sid)
                .await?;
        }
        progress
    };
    progress.into_response(&cx, &sid, evidence)
}

impl PromptEventResult {
    fn into_response(
        self,
        cx: &ConnectionTo<Client>,
        sid: &str,
        evidence: bool,
    ) -> Result<(PromptResponse, String), AcpError> {
        let PromptEventResult {
            result,
            assistant_text,
            context,
            segments,
        } = self;
        match result {
            Ok((stop_reason, prompt_usage)) => {
                let response = complete_prompt_response(
                    stop_reason,
                    prompt_usage,
                    context,
                    evidence.then_some(segments),
                );
                Ok((response, assistant_text))
            }
            Err(error) => {
                if matches!(error, AcpError::InvalidParams(_)) {
                    return Err(error);
                }
                let user_message = error.user_friendly_message();
                let error_notification = SessionNotification::new(
                    sid.to_owned(),
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                        TextContent::new(&user_message),
                    ))),
                );
                let _ = cx.send_notification(error_notification);
                Err(error)
            }
        }
    }
}

/// Admit native ACP input through the same queue as the terminal and await its outcome.
async fn submit_native_prompt(
    prompt_text: String,
    images: Vec<(String, String)>,
    context: engine_core::PromptContext,
    driver: &Arc<crate::session_driver::SessionDriver>,
    engine: &SessionEngine,
    cx: ConnectionTo<Client>,
    sid: &str,
) -> Result<(PromptResponse, String), AcpError> {
    let (_listener, mut events) = driver.listen(cx.clone(), false);
    let image_policy = if images.is_empty() {
        engine_core::engine_events::ImageInputPolicy::Native
    } else {
        engine_core::engine_events::ImageInputPolicy::DescribeUnsupported
    };
    let receipt =
        driver
            .input(
                engine_core::engine_events::InputAction::Submit {
                    ack: engine_core::engine_events::InputAck::Commit,
                    client_id: format!("acp:{}", uuid_v4()),
                    draft: None,
                    input: engine_core::engine_events::TurnInput {
                        id: 0,
                        display: prompt_text.clone(),
                        pasted: Vec::new(),
                        text: prompt_text,
                        source: engine_core::engine_events::InputSource::Human,
                        peer_delivery: None,
                        attachments: images
                            .into_iter()
                            .map(|(data, mime_type)| {
                                engine_core::engine_events::ContentBlock::Image { data, mime_type }
                            })
                            .collect(),
                    },
                    delivery: engine_core::engine_events::InputDelivery::Queue,
                    context: Some(Box::new(engine_core::PromptContext {
                        image_policy,
                        ..context
                    })),
                },
                cx.clone(),
            )
            .await
            .map_err(AcpError::internal)?;
    let id = receipt["id"]
        .as_u64()
        .ok_or_else(|| AcpError::internal("Missing input receipt"))?;
    let result = collect_prompt_events(
        &mut events,
        engine,
        PromptTarget::NativeInput(id),
        driver,
        &cx,
        sid,
        &mut None,
    )
    .await;
    let (reason, usage) = result.result?;
    Ok((
        complete_prompt_response(reason, usage, result.context, None),
        result.assistant_text,
    ))
}

/// Recheck after asynchronous admission: a queued request must not cross a
/// pause/resume or session replacement performed while it waited for its lane.
fn validate_prompt_admission(
    registry: &SessionRegistry,
    sid: &str,
    admitted_engine: &Arc<SessionEngine>,
    admitted_epoch: u64,
) -> Result<Arc<SessionEngine>, AcpError> {
    let engine = registry
        .engine(sid)
        .ok_or_else(|| AcpError::invalid_params(format!("unknown sessionId: {sid}")))?;
    let (current_epoch, is_paused) = engine.tool_control();
    if is_paused || current_epoch != admitted_epoch || !Arc::ptr_eq(&engine, admitted_engine) {
        return Err(AcpError::invalid_params(
            "Session control changed while the prompt was queued",
        ));
    }
    Ok(engine)
}

fn prompt_context(
    req: &PromptRequest,
    managed: ManagedCapabilities,
    is_management: bool,
) -> Result<engine_core::PromptContext, AcpError> {
    let meta = req.meta.as_ref();
    let trace = meta.and_then(|m| m.get("traceId")?.as_str());
    let namespace = meta.and_then(|m| m.get("sudocode"));
    let expected_context = namespace
        .and_then(|m| m.get("expectedContext"))
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|e| AcpError::invalid_params(e.to_string()))?;
    let managed_mcp = namespace
        .filter(|_| !is_management && managed.tools)
        .and_then(|m| m.get("managedMcp"))
        .and_then(|v| runtime::managed_tools::Binding::parse(v.clone(), trace));
    let knowledge = namespace
        .filter(|_| !is_management && managed.context)
        .and_then(|m| m.get("knowledgeContext"))
        .map(|v| {
            runtime::managed_tools::KnowledgeContext::parse(
                v.clone(),
                trace,
                managed_mcp.as_ref(),
                managed.evidence,
            )
            .ok_or_else(|| AcpError::invalid_params("invalid managed knowledge context"))
        })
        .transpose()?;
    Ok(engine_core::PromptContext {
        host_managed_goal: None,
        knowledge,
        trace_id: trace.unwrap_or_default().to_owned(),
        expected_context,
        managed_mcp,
        image_policy: engine_core::engine_events::ImageInputPolicy::DescribeUnsupported,
        inputs: Vec::new(),
    })
}

fn prompt_engine_command(
    prompt_text: String,
    images: Vec<(String, String)>,
    context: Option<engine_core::PromptContext>,
    is_management: bool,
    config: &SdkAcpConfig,
) -> engine_core::EngineCommand {
    let mut blocks: Vec<_> = images
        .into_iter()
        .map(
            |(data, mime_type)| engine_core::engine_events::ContentBlock::Image { data, mime_type },
        )
        .collect();
    let prompt_text_for_management = prompt_text.clone();
    blocks.push(engine_core::engine_events::ContentBlock::Text { text: prompt_text });
    if is_management {
        engine_core::EngineCommand::Management {
            line: prompt_text_for_management,
            context,
            build: engine_core::engine_events::ManagementContext {
                agent_version: config.agent_version.clone(),
                git_sha: config.git_sha.clone(),
                build_target: config.build_target.clone(),
            },
        }
    } else {
        engine_core::EngineCommand::Prompt {
            blocks,
            context,
            shown: Vec::new(),
        }
    }
}

struct PromptEventResult {
    result: Result<(StopReason, Option<PromptUsage>), AcpError>,
    assistant_text: String,
    segments: Vec<serde_json::Value>,
    context: Option<engine_core::engine_events::ContextRef>,
}

#[derive(Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_sudocode/mcp/probe", response = ProbeResponse)]
struct ProbeRequest(serde_json::Value);

impl std::fmt::Debug for ProbeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeRequest([redacted])")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
struct ProbeResponse(serde_json::Value);

async fn managed_request(
    cx: ConnectionTo<Client>,
    operation: runtime::managed_tools::Operation,
    params: serde_json::Value,
) -> Option<runtime::managed_tools::Reply> {
    let method = match operation {
        runtime::managed_tools::Operation::Resolve => "_sudocode/mcp/resolve",
        runtime::managed_tools::Operation::Authorize => "_sudocode/mcp/authorize",
        runtime::managed_tools::Operation::Evidence => "_sudocode/mcp/evidence",
    };
    let request = ClientRequest::ExtMethodRequest(ExtRequest::new(
        method,
        StdArc::from(serde_json::value::to_raw_value(&params).ok()?),
    ));
    cx.send_request(request)
        .block_task()
        .await
        .ok()
        .map(runtime::managed_tools::Reply)
}

/// The terminal accounts for its own turns. Its ACP listener must wait for
/// the specific queued input, even when another turn is already running.
#[derive(Clone, Copy)]
enum PromptTarget {
    Conversation,
    Management,
    NativeInput(u64),
}

async fn collect_prompt_events(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<EngineEvent>,
    engine: &SessionEngine,
    target: PromptTarget,
    driver: &Arc<Delivery>,
    connection: &ConnectionTo<Client>,
    session_id: &str,
    cron: &mut Option<scheduled::Watch>,
) -> PromptEventResult {
    let target_input = match target {
        PromptTarget::NativeInput(id) => Some(id),
        PromptTarget::Conversation | PromptTarget::Management => None,
    };
    // Use only the connection that actually submitted this prompt. Rebinding
    // delivery for a hot session cannot redirect a credential request.
    let mut requests = tokio::task::JoinSet::new();
    let mut started = target_input.is_none();
    let mut pending_seen = false;
    let mut display = None;
    let mut assistant_text = String::new();
    let mut segments = Vec::new();
    let mut committed_context = None;
    let result = loop {
        tokio::select! {
            biased;
            event = events.recv() => match event {
                Some(EngineEvent::TurnStarted { inputs, .. }) if !started => {
                    started = target_input.is_some_and(|id| inputs.contains(&id));
                }
                Some(EngineEvent::PromptRejected { message, inputs })
                    if target_input.is_some_and(|id| inputs.contains(&id)) => break Err(AcpError::invalid_params(message)),
                Some(EngineEvent::InputCommitted(input)) if target_input == Some(input.id) => started = true,
                Some(EngineEvent::InputState(state)) if !started => {
                    let present = target_input.is_some_and(|id| state.pending.iter().any(|input| input.id == id));
                    if pending_seen && !present { break Err(AcpError::invalid_params("Prompt recalled before execution")); }
                    pending_seen |= present;
                }
                Some(_) if !started => {}
                Some(EngineEvent::SessionDisplay(view)) => display = Some(view),
                Some(EngineEvent::ManagedMcpRequest{id, operation,mut params}) => {
                    params["sessionId"] = json!(session_id);
                    let driver = Arc::clone(driver);
                    let connection = connection.clone();
                    requests.spawn(async move {
                        let reply = managed_request(connection,operation,params).await;
                        let _ = driver.send(engine_core::EngineCommand::ManagedMcpAnswer { id,reply });
                    });
                }
                Some(EngineEvent::InputCommitted(input)) => {
                    if let Some(watch) = cron { watch.committed(input.id); }
                }
                Some(EngineEvent::TextDelta { text, .. }) => assistant_text.push_str(&text),
                Some(EngineEvent::KnowledgeSegments(confirmed)) => segments.extend(confirmed),
                Some(EngineEvent::ContextCommitted(context)) => committed_context = Some(context),
                Some(EngineEvent::TurnComplete(complete)) => {
                    let auto_compacted = complete.auto_compaction.as_ref().is_some_and(|event| event.removed_message_count > 0 || event.report.as_ref().is_none_or(|report| report.outcome == runtime::CompactionOutcome::TargetMet));
                    if matches!(target, PromptTarget::Conversation) { session_ops::record_turn_usage(engine, &complete); }
                    let usage = if matches!(target, PromptTarget::Management) { None } else if let Some(view) = &display {
                        session_ops::build_prompt_usage_from_display(view, &complete, auto_compacted)
                    } else { session_ops::build_prompt_usage(engine, &complete, auto_compacted) };
                    break Ok((if complete.cancelled { StopReason::Cancelled } else { StopReason::EndTurn }, usage));
                }
                Some(EngineEvent::PromptRejected { message, .. }) => break Err(AcpError::invalid_params(message)),
                Some(EngineEvent::TurnFailed { message, context_window }) => break Err(AcpError::Turn { message, context_window }),
                Some(EngineEvent::Error { message }) => break Err(AcpError::internal(message)),
                Some(_) => {}
                None => break Err(AcpError::internal("engine session closed before turn completion")),
            },
            () = scheduled::deadline(cron.as_ref()), if cron.is_some() => {
                if let Some(watch) = cron { watch.deliver(driver, connection).await; }
            }
        }
    };
    PromptEventResult {
        result,
        assistant_text,
        context: committed_context,
        segments,
    }
}

fn complete_prompt_response(
    stop_reason: StopReason,
    prompt_usage: Option<PromptUsage>,
    context: Option<engine_core::engine_events::ContextRef>,
    segments: Option<Vec<serde_json::Value>>,
) -> PromptResponse {
    let segments = segments.filter(|_| stop_reason == StopReason::EndTurn);
    let mut response = PromptResponse::new(stop_reason);
    if let Some(u) = prompt_usage {
        let sudocode_meta = sudocode_meta_from_prompt_usage(&u);
        let mut meta = Map::new();
        meta.insert("sudocode".to_string(), json!(sudocode_meta));
        response = response
            .usage(
                Usage::new(u.total_tokens, u.input_tokens, u.output_tokens)
                    .cached_read_tokens(u.cache_read_tokens)
                    .cached_write_tokens(u.cache_write_tokens),
            )
            .meta(Some(meta));
    }
    if context.is_some() || segments.is_some() {
        let meta = response.meta.get_or_insert_with(Map::new);
        let ns = meta
            .entry("sudocode".to_string())
            .or_insert_with(|| json!({}));
        if let Some(context) = context {
            ns["contextRef"] = json!(context);
        }
        if let Some(segments) = segments {
            ns["managedMcpEvidence"] = json!({"version":1,"segments":segments});
        }
    }
    response
}

/// Deliver peer input through the same engine queue as human input.
/// The mailbox cursor advances at the durable input-commit boundary. The bound
/// controller receives streaming output, approval requests and questions.
///
/// One receiver per agent this process serves, not one per process: sessions
/// in different workspaces are different agents, and each hears only its own
/// peers. A message goes to a session of the agent it was sent to, never to a
/// session that merely happens to share the process.
async fn ensure_a2a_receiver(
    registry: &SharedSessionRegistry,
    cx: &ConnectionTo<Client>,
    session_id: &str,
    offers: &Arc<PeerConnection>,
) {
    let Some(agent) = registry.agent_of(session_id) else {
        return;
    };
    let Some(mailbox) = agent_mailbox(registry, &agent) else {
        return;
    };
    if !tools::cron_tools_disabled() {
        let firing = Arc::clone(&mailbox);
        runtime::cron_scheduler::start_once(|| runtime::cron_scheduler::Firing::new(firing));
    }
    let route = Arc::new(PeerRoute {
        connection: Arc::clone(offers),
        cx: cx.clone(),
        runtime: tokio::runtime::Handle::current(),
        mailbox,
    });
    {
        let mut sessions = registry.lock_sessions();
        let Some(entry) = sessions.get_mut(session_id) else {
            return;
        };
        if entry.agent != agent || offers.closed.load(Ordering::Acquire) {
            return;
        }
        entry.peer_route = Some(Arc::clone(&route));
    }
    start_bound_receiver(registry, agent, session_id, &route).await;
}

async fn start_bound_receiver(
    registry: &SharedSessionRegistry,
    agent: String,
    session_id: &str,
    route: &Arc<PeerRoute>,
) {
    let mailbox = &route.mailbox;
    if route.uses_offers() {
        let watcher = (
            Arc::clone(mailbox),
            Arc::clone(registry),
            agent.clone(),
            session_id.to_owned(),
        );
        admit_peer_worker(registry, &agent, session_id, mailbox, route, move |stop| {
            let (mailbox, registry, agent, session_id) = watcher;
            let owner = Arc::new(Mutex::new(OfferReceiver {
                mailbox: Arc::clone(&mailbox),
                session: session_id,
                route: std::sync::Weak::new(),
                thread: None,
                offered: std::collections::HashSet::new(),
                receiver: None,
                reported: None,
            }));
            let worker =
                spawn_peer_unread_watcher(mailbox, registry, agent, stop, Arc::clone(&owner));
            (worker, Some(owner))
        })
        .await;
        return;
    }
    let verified = mailbox.authenticates_senders();
    let Some((receiver, rx)) = admit_peer_receiver(registry, &agent, route, session_id).await
    else {
        return;
    };
    tokio::spawn(run_peer_receiver(
        receiver,
        rx,
        Arc::clone(registry),
        agent,
        session_id.to_owned(),
        verified,
    ));
}

type PeerDelivery = (
    runtime::mailbox::MailboxRecord,
    std::sync::mpsc::SyncSender<bool>,
);
type PeerInbox = tokio::sync::mpsc::UnboundedReceiver<PeerDelivery>;

/// The mailbox `agent`'s session tools send through: the hosted agent's,
/// else the peer namespace the session build attached this agent to.
fn agent_mailbox(
    registry: &SessionRegistry,
    agent: &str,
) -> Option<Arc<runtime::mailbox::Mailbox>> {
    match &registry.hosted_factory {
        Some(factory) => factory.mailbox(),
        None => Some(engine_host::peer::attach(agent).mailbox()),
    }
}

async fn admit_peer_receiver(
    registry: &SharedSessionRegistry,
    agent: &str,
    route: &Arc<PeerRoute>,
    session_id: &str,
) -> Option<(Arc<PeerReceiver>, PeerInbox)> {
    let mailbox = &route.mailbox;
    let mut inbox = None;
    let receiver = admit_peer_worker(registry, agent, session_id, mailbox, route, |stop| {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PeerDelivery>();
        inbox = Some(rx);
        let callback_stop = stop.clone();
        let worker = runtime::mailbox::spawn_inbox_record_poller(
            Arc::clone(mailbox),
            200,
            "acp-peer",
            stop,
            move |message| deliver_peer_envelope(message, &tx, &callback_stop),
        );
        (worker, None)
    })
    .await?;
    Some((
        receiver,
        inbox.expect("an admitted receiver started its worker"),
    ))
}

/// A Codex or Claude Code helper runs in an operator workspace. Its bridge
/// supplies the original project basename, the actor it expects this session
/// to own and, when it is not Codex, its frontend.
fn helper_attachment(
    mailbox: &runtime::mailbox::Mailbox,
    agent: &str,
    session: &str,
    stop: HookAbortSignal,
) -> Option<std::thread::JoinHandle<()>> {
    #[derive(serde::Deserialize)]
    struct Attachment {
        actor: String,
        workspace: String,
        frontend: Option<String>,
    }
    let raw = std::env::var("SUDOCODE_CODEX_PEER_ATTACHMENT").ok()?;
    let info: Attachment = serde_json::from_str(&raw).ok()?;
    if info.actor != agent || mailbox.self_id() != agent || !mailbox.authenticates_senders() {
        return None;
    }
    let frontend = info.frontend.as_deref().unwrap_or("Codex");
    mailbox.announce_attachment(session, frontend, &info.workspace, stop)
}

type StartedPeerWorker = (
    std::thread::JoinHandle<()>,
    Option<Arc<Mutex<OfferReceiver>>>,
);

/// Register `agent`'s one peer worker for `session_id`, started by `start`
/// with the worker's stop signal. A live worker for the agent keeps serving;
/// a stopped one is joined first, so its receiver seat is released before
/// the new worker claims it.
async fn admit_peer_worker(
    registry: &SharedSessionRegistry,
    agent: &str,
    session_id: &str,
    mailbox: &runtime::mailbox::Mailbox,
    route: &Arc<PeerRoute>,
    start: impl FnOnce(HookAbortSignal) -> StartedPeerWorker,
) -> Option<Arc<PeerReceiver>> {
    let mut start = Some(start);
    loop {
        let admission = {
            // Closing the last session and admitting its replacement use this
            // same lock order. A stopped receiver stays registered until its
            // real worker has dropped its locks and finished its remote
            // unlock attempts. A failed unlock still relies on backend TTL.
            let sessions = registry.lock_sessions();
            let entry = sessions.get(session_id)?;
            // A disconnect or a reload may have won while we joined the old
            // worker. Never recreate a receiver on behalf of a retired route.
            if entry.agent != agent
                || !entry
                    .peer_route
                    .as_ref()
                    .is_some_and(|live| Arc::ptr_eq(live, route))
            {
                return None;
            }
            let mut receivers = registry.lock_peer_receivers();
            if let Some(previous) = receivers.get(agent) {
                if !previous.stop.is_aborted() {
                    if SessionRegistry::selected_route(
                        &sessions,
                        agent,
                        session_id,
                        previous.offers.is_some(),
                    )
                    .is_some()
                    {
                        return None;
                    }
                    previous.stop.abort();
                }
                Err(Arc::clone(previous))
            } else {
                let stop = HookAbortSignal::new();
                let start = start.take().expect("a worker starts once");
                let (worker, offers) = start(stop.clone());
                let announcement = helper_attachment(mailbox, agent, session_id, stop.clone());
                let receiver = Arc::new(PeerReceiver {
                    stop,
                    offers,
                    worker: Mutex::new(PeerReceiverWorker::Running(worker, announcement)),
                });
                receivers.insert(agent.to_owned(), Arc::clone(&receiver));
                Ok(receiver)
            }
        };
        match admission {
            Ok(started) => return Some(started),
            Err(previous) => {
                let joining = Arc::clone(&previous);
                match tokio::task::spawn_blocking(move || joining.stop_and_join()).await {
                    Ok(Ok(())) => {}
                    error => {
                        eprintln!("[acp-peer] previous receiver teardown failed: {error:?}");
                        return None;
                    }
                }
                let mut receivers = registry.lock_peer_receivers();
                if receivers
                    .get(agent)
                    .is_some_and(|entry| Arc::ptr_eq(entry, &previous))
                {
                    receivers.remove(agent);
                }
            }
        }
    }
}

fn deliver_peer_envelope(
    message: &runtime::mailbox::MailboxRecord,
    tx: &tokio::sync::mpsc::UnboundedSender<PeerDelivery>,
    callback_stop: &HookAbortSignal,
) -> bool {
    if message.envelope().body.trim().is_empty() {
        return true;
    }
    let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
    if tx.send((message.clone(), ack_tx)).is_err() {
        return false;
    }
    while !callback_stop.is_aborted() {
        match ack_rx.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(handled) => return handled,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
    false
}

async fn run_peer_receiver(
    receiver: Arc<PeerReceiver>,
    mut rx: PeerInbox,
    registry: SharedSessionRegistry,
    agent: String,
    mut bound: String,
    verified: bool,
) {
    let stop = receiver.stop.clone();
    loop {
        // A retried mailbox cursor must refer to the same still-pending input.

        let inbound = tokio::select! {
            () = stop.cancelled() => break,
            inbound = rx.recv() => inbound,
        };
        let Some((record, ack)) = inbound else {
            break;
        };
        let message = record.envelope();
        // The session this agent's messages go to: the one bound so far
        // while it lives, else another session of the same agent.
        // A refusal leaves the message unread; the mailbox receiver backs off
        // and hands it over again. The engine owns the operator's pause gate.
        let Some((session_id, route)) =
            SessionRegistry::selected_route(&registry.lock_sessions(), &agent, &bound, false)
        else {
            let _ = ack.send(false);
            continue;
        };
        bound.clone_from(&session_id);
        let client_owned = route.version();
        let cx = route.cx.clone();
        if client_owned >= 1 {
            // v2 advances the mailbox only after the owner durably accepts.
            // A lost response or disconnected client leaves this exact ID unread.
            let delivered = if client_owned >= 2 {
                let payload = peer_message_payload(&session_id, &record, verified);
                let response = tokio::select! {
                    () = stop.cancelled() => None,
                    response = tokio::time::timeout(std::time::Duration::from_secs(10),
                        cx.send_request(ClientRequest::ExtMethodRequest(ExtRequest::new(
                            "_sudocode/session/peer_message", payload.into(),
                        ))).block_task()) => Some(response),
                };
                matches!(response, Some(Ok(Ok(ref value)))
                    if value["accepted"] == true
                    && value["sessionId"] == session_id
                    && value["deliveryId"] == record.delivery_id())
            } else {
                cx.send_notification(peer_message_notification(&session_id, &record, verified))
                    .is_ok()
            };
            let _ = ack.send(delivered);
            if !delivered && client_owned < 2 {
                break;
            }
            continue;
        }
        let Some(driver) = registry.driver(&session_id) else {
            let _ = ack.send(false);
            continue;
        };
        let (action, text) = peer_input_action(&session_id, &record, verified);
        let accepted = tokio::select! {
            () = stop.cancelled() => { let _ = ack.send(false); break; },
            result = driver.submit_and_wait(action, Some(cx.clone())) => result.is_ok(),
        };
        let _ = ack.send(accepted);
        if !accepted {
            continue;
        }
        let mut a2a = json!({"from":message.from,"kind":message.kind,"verified":verified});
        if let Some(summary) = &message.summary {
            a2a["summary"] = json!(summary);
        }
        let notification = SessionNotification::new(
            session_id.clone(),
            SessionUpdate::UserMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(&text),
            ))),
        )
        .meta(Map::from_iter([(
            String::from("sudocode"),
            json!({"a2a":a2a}),
        )]));
        let _ = cx.send_notification(notification);
    }
    stop.abort();
    match tokio::task::spawn_blocking(move || receiver.stop_and_join()).await {
        Ok(Ok(())) => {}
        error => eprintln!("[acp-peer] receiver teardown failed: {error:?}"),
    }
}

/// A peer message for a client that owns peer input: the same wrapper a session
/// model would read, plus the sender fields a client routes and replies on.
fn peer_message_notification(
    session_id: &str,
    message: &runtime::mailbox::MailboxRecord,
    verified: bool,
) -> AgentNotification {
    AgentNotification::ExtNotification(ExtNotification::new(
        "_sudocode/session/peer_message",
        peer_message_payload(session_id, message, verified).into(),
    ))
}

fn peer_message_payload(
    session_id: &str,
    record: &runtime::mailbox::MailboxRecord,
    verified: bool,
) -> Box<serde_json::value::RawValue> {
    let message = record.envelope();
    let mut a2a = json!({"from": message.from, "kind": message.kind, "verified": verified, "sendId": message.send_id});
    if let Some(summary) = &message.summary {
        a2a["summary"] = json!(summary);
    }
    serde_json::value::to_raw_value(&json!({
        "sessionId": session_id, "deliveryId": record.delivery_id(),
        "text": runtime::agent_mailbox::to_prompt(message, verified), "body": message.body,
        "sudocode": {"a2a": a2a},
    }))
    .expect("peer message projection is serializable")
}

// ---------------------------------------------------------------------------
// peerInput version 3: offers read by the client
// ---------------------------------------------------------------------------

/// Negotiation belongs to a transport. The registry owns the live session
/// routes, including the connection on which to send each unread hint.
#[derive(Default)]
pub(crate) struct PeerConnection {
    input: std::sync::OnceLock<PeerInput>,
    closed: AtomicBool,
}

struct PeerRoute {
    connection: Arc<PeerConnection>,
    cx: ConnectionTo<Client>,
    runtime: tokio::runtime::Handle,
    mailbox: Arc<runtime::mailbox::Mailbox>,
}

impl PeerRoute {
    fn version(&self) -> u64 {
        self.connection.input.get().map_or(0, |input| input.version)
    }

    fn uses_offers(&self) -> bool {
        self.version() >= PEER_INPUT_OFFERS
    }

    fn input(&self) -> &PeerInput {
        self.connection.input.get().expect("v3 negotiated")
    }
}

/// WebSocket sessions can outlive their transport. Drop only its own routes,
/// including on error or cancellation. A later load has a different identity.
struct PeerTransportGuard(SharedSessionRegistry, Arc<PeerConnection>);

impl Drop for PeerTransportGuard {
    fn drop(&mut self) {
        let mut sessions = self.0.lock_sessions();
        self.1.closed.store(true, Ordering::Release);
        let mut affected = std::collections::HashSet::new();
        for entry in sessions.values_mut() {
            if entry
                .peer_route
                .as_ref()
                .is_some_and(|route| Arc::ptr_eq(&route.connection, &self.1))
            {
                entry.peer_route = None;
                affected.insert(entry.agent.clone());
            }
        }
        drop(sessions);
        for agent in affected {
            let _ = self.0.stop_unused_peer_receiver(&agent);
        }
    }
}

/// The count alone misses a new head when a commit and an arrival
/// cancel out between scans. This hint cache is never a read position.
#[derive(Default, PartialEq, Eq)]
struct UnreadHint {
    count: u64,
    heads: Vec<(String, u64)>,
}

/// The existing per-agent worker owns one delivery authority. Unread hints
/// and offers (including commits) serialize on this agent alone. No registry
/// mutex is held during mailbox I/O.
struct OfferReceiver {
    mailbox: Arc<runtime::mailbox::Mailbox>,
    session: String,
    route: std::sync::Weak<PeerRoute>,
    thread: Option<String>,
    offered: std::collections::HashSet<String>,
    receiver: Option<runtime::mailbox::MailboxReceiver>,
    reported: Option<UnreadHint>,
}

impl OfferReceiver {
    fn current(
        &self,
        registry: &SessionRegistry,
        route: &Arc<PeerRoute>,
        stop: &HookAbortSignal,
    ) -> bool {
        !stop.is_aborted()
            && (route.input().send_only()
                || self
                    .receiver
                    .as_ref()
                    .is_some_and(runtime::mailbox::MailboxReceiver::is_valid))
            && registry
                .lock_sessions()
                .get(&self.session)
                .and_then(|s| s.peer_route.as_ref())
                .is_some_and(|live| Arc::ptr_eq(live, route))
    }

    fn select(
        &mut self,
        registry: &SessionRegistry,
        agent: &str,
        stop: &HookAbortSignal,
    ) -> Option<Arc<PeerRoute>> {
        if stop.is_aborted() {
            return None;
        }
        let selected =
            SessionRegistry::selected_route(&registry.lock_sessions(), agent, &self.session, true);
        let Some((session, route)) = selected else {
            self.receiver = None;
            return None;
        };
        if !self.route.ptr_eq(&Arc::downgrade(&route)) {
            self.session = session;
            self.route = Arc::downgrade(&route);
            self.thread = None;
            self.offered.clear();
            self.reported = None;
            // The outgoing route can hold proofs for senders the successor
            // cannot read. Reclaim from durable positions on a new binding.
            self.receiver = None;
        }
        Some(route)
    }

    fn acquire(&mut self, input: &PeerInput) -> Result<bool, String> {
        if input.send_only()
            || self
                .receiver
                .as_ref()
                .is_some_and(runtime::mailbox::MailboxReceiver::is_valid)
        {
            return Ok(true);
        }
        // Release a lapsed lease before attempting a fresh one. An unchanged
        // count must still wake the selected client after recovery.
        self.reported = None;
        self.receiver = None;
        self.receiver = self.mailbox.try_receive()?;
        Ok(self.receiver.is_some())
    }

    fn notify(
        &mut self,
        registry: &SessionRegistry,
        agent: &str,
        stop: &HookAbortSignal,
    ) -> Result<runtime::mailbox::MailboxWait, String> {
        let Some(route) = self.select(registry, agent, stop) else {
            return Ok(runtime::mailbox::MailboxWait::default());
        };
        if !self.acquire(route.input())? {
            return Ok(runtime::mailbox::MailboxWait::default());
        }
        let mut hint = UnreadHint::default();
        let (scan, heads) =
            route
                .input()
                .scan_unread(self.receiver.as_mut(), |peer, _, frames, _| {
                    frames.first().map(|first| {
                        hint.count = hint
                            .count
                            .saturating_add(u64::try_from(frames.len()).unwrap_or(u64::MAX));
                        (peer, first.start())
                    })
                })?;
        hint.heads = heads.into_iter().flatten().collect();
        if self.reported.as_ref() != Some(&hint) && self.current(registry, &route, stop) {
            route
                .cx
                .send_notification(peer_unread_notification(&self.session, hint.count))
                .map_err(|_| "unread notification failed".to_owned())?;
            self.reported = Some(hint);
        }
        Ok(self
            .receiver
            .as_ref()
            .map_or_default(|seat| seat.prepare_wait(scan.contacts, scan.idle)))
    }

    fn serve(
        &mut self,
        registry: &SessionRegistry,
        caller: &Arc<PeerRoute>,
        binding: &crate::peer_offer::AckBinding,
        request: &crate::peer_offer::PeerOfferRequest,
        stop: &HookAbortSignal,
    ) -> Result<crate::peer_offer::PeerOfferResponse, Error> {
        use crate::peer_offer::PeerOfferError;
        let prepare = |e| peer_offer_error(&e, Some(OfferPhase::Prepare), &[]);
        let route = self
            .select(registry, &binding.actor, stop)
            .ok_or_else(|| prepare(PeerOfferError::BindingMismatch))?;
        if !Arc::ptr_eq(caller, &route)
            || self.session != binding.session
            || self
                .thread
                .as_ref()
                .is_some_and(|thread| thread != &binding.thread)
        {
            return Err(prepare(PeerOfferError::BindingMismatch));
        }
        let input = route.input();
        input
            .check_legacy(&request.legacy, &binding.session)
            .map_err(prepare)?;
        let unavailable = |e| {
            let phase = if request.ack.is_empty() {
                OfferPhase::Read
            } else {
                OfferPhase::Commit
            };
            peer_offer_error(&PeerOfferError::MailboxUnavailable(e), Some(phase), &[])
        };
        if !self.acquire(input).map_err(unavailable)? || !self.current(registry, &route, stop) {
            return Err(unavailable("receiver seat unavailable".into()));
        }
        let key = agent_ack_key(&binding.actor)
            .map_err(|e| prepare(PeerOfferError::MailboxUnavailable(e)))?;
        let response = offer_from_mailbox(
            self.receiver.as_mut(),
            &key,
            binding,
            request,
            &mut self.offered,
            input,
        )?;
        if !self.current(registry, &route, stop) {
            // Only conversation commits have happened. Legacy entries remain
            // the client's responsibility until a successful response.
            let mut commits = response.commits;
            commits.retain(|c| matches!(c, crate::peer_offer::CommitReport::Conversation(_)));
            return Err(peer_offer_error(
                &PeerOfferError::MailboxUnavailable("receiver lost during offer".into()),
                Some(OfferPhase::Refresh),
                &commits,
            ));
        }
        self.thread.get_or_insert_with(|| binding.thread.clone());
        self.offered
            .extend(response.frames.iter().map(|frame| frame.frame_id.clone()));
        Ok(response)
    }
}

/// Report the unread count on ownership changes and on a change in count
/// or unread heads. Each offer re-reads the authoritative mailbox.
fn spawn_peer_unread_watcher(
    mailbox: Arc<runtime::mailbox::Mailbox>,
    registry: SharedSessionRegistry,
    agent: String,
    stop: HookAbortSignal,
    owner: Arc<Mutex<OfferReceiver>>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("acp-peer-unread".into())
        .spawn(move || {
            // The native push poller does not run in offer mode.
            let retry_stop = HookAbortSignal::new();
            let retrier =
                runtime::mailbox::spawn_outbox_retrier(Arc::clone(&mailbox), retry_stop.clone());
            while !stop.is_aborted() {
                let Ok(mut receiver) = owner.lock() else {
                    break;
                };
                let wait = receiver
                    .notify(&registry, &agent, &stop)
                    .unwrap_or_else(|error| {
                        eprintln!("[acp-peer] unread count for {agent}: {error}");
                        receiver.reported = None;
                        runtime::mailbox::MailboxWait::default()
                    });
                drop(receiver);
                wait.wait(&stop);
            }
            stop.abort();
            // Wait out any in-flight offer and release before the registry
            // allows a replacement. Late requests see the stopped worker.
            owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .receiver = None;
            retry_stop.abort();
            let _ = retrier.join();
        })
        .expect("spawn the peer unread watcher")
}

fn peer_unread_notification(session_id: &str, unread: u64) -> AgentNotification {
    AgentNotification::ExtNotification(ExtNotification::new(
        "_sudocode/session/peer_unread",
        serde_json::value::to_raw_value(&json!({"sessionId": session_id, "unread": unread}))
            .expect("peer unread notification is serializable")
            .into(),
    ))
}

/// The Agent's acknowledgement key, created on first use as 32 random bytes
/// in the private config home (`peer-input/<sha256 of the agent>.ack-key`,
/// mode 0600) and cached for the process. It never leaves scode: tokens are
/// its only output.
fn agent_ack_key(agent: &str) -> Result<crate::peer_offer::AckKey, String> {
    static KEYS: std::sync::OnceLock<Mutex<HashMap<String, crate::peer_offer::AckKey>>> =
        std::sync::OnceLock::new();
    let keys = KEYS.get_or_init(Mutex::default);
    let mut keys = keys
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(key) = keys.get(agent) {
        return Ok(key.clone());
    }
    let directory = runtime::config::default_config_home().join("peer-input");
    let key = load_or_create_ack_key(&directory, agent)?;
    keys.insert(agent.to_owned(), key.clone());
    Ok(key)
}

fn load_or_create_ack_key(
    directory: &std::path::Path,
    agent: &str,
) -> Result<crate::peer_offer::AckKey, String> {
    use sha2::{Digest, Sha256};
    let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(agent.as_bytes()));
    let path = directory.join(format!("{digest}.ack-key"));
    let read = |path: &std::path::Path| -> Result<crate::peer_offer::AckKey, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read ack key: {e}"))?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| "ack key file is not 32 bytes".to_string())?;
        Ok(crate::peer_offer::AckKey::new(bytes))
    };
    if path.exists() {
        return read(&path);
    }
    create_private_dir(directory)?;
    let mut bytes = [0u8; 32];
    let mut nonce = [0u8; 8];
    getrandom::getrandom(&mut bytes)
        .and_then(|()| getrandom::getrandom(&mut nonce))
        .map_err(|e| format!("ack key randomness: {e}"))?;
    // Write a complete file under a unique name, then link it into place:
    // the link fails when another process won the race, and its key is read.
    let staged = directory.join(format!(".{}.tmp", data_encoding::HEXLOWER.encode(&nonce)));
    write_private_file(&staged, &bytes)?;
    let linked = std::fs::hard_link(&staged, &path);
    let _ = std::fs::remove_file(&staged);
    match linked {
        Ok(()) => Ok(crate::peer_offer::AckKey::new(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read(&path),
        Err(error) => Err(format!("install ack key: {error}")),
    }
}

fn create_private_dir(directory: &std::path::Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(directory)
        .map_err(|e| format!("create ack key directory: {e}"))
}

fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| format!("stage ack key: {e}"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write ack key: {e}"))
}

/// Serve one `_sudocode/session/peer_offer`: commit what `ack` covers, then
/// offer the next frames, or read the one `read` names.
async fn serve_peer_offer(
    registry: &SharedSessionRegistry,
    offers: &Arc<PeerConnection>,
    request: crate::peer_offer::PeerOfferRequest,
) -> Result<crate::peer_offer::PeerOfferResponse, Error> {
    use crate::peer_offer::PeerOfferError;
    let prepare = |e| peer_offer_error(&e, Some(OfferPhase::Prepare), &[]);
    request.validate().map_err(prepare)?;
    let (agent, caller) = {
        let sessions = registry.lock_sessions();
        let entry = sessions
            .get(&request.session_id)
            .ok_or_else(|| prepare(PeerOfferError::BindingMismatch))?;
        let route = entry
            .peer_route
            .as_ref()
            .filter(|r| r.uses_offers() && Arc::ptr_eq(&r.connection, offers))
            .ok_or_else(|| prepare(PeerOfferError::BindingMismatch))?;
        (entry.agent.clone(), Arc::clone(route))
    };
    let worker = registry
        .lock_peer_receivers()
        .get(&agent)
        .cloned()
        .ok_or_else(|| prepare(PeerOfferError::BindingMismatch))?;
    let registry = Arc::clone(registry);
    tokio::task::spawn_blocking(move || {
        let owner = worker
            .offers
            .as_ref()
            .ok_or_else(|| prepare(PeerOfferError::BindingMismatch))?;
        let mut receiver = owner.lock().map_err(|_| {
            prepare(PeerOfferError::MailboxUnavailable(
                "receiver stopped".into(),
            ))
        })?;
        let binding = crate::peer_offer::AckBinding {
            actor: agent,
            session: request.session_id.clone(),
            thread: request.thread_id.clone(),
        };
        receiver.serve(&registry, &caller, &binding, &request, &worker.stop)
    })
    .await
    .map_err(|e| {
        peer_offer_error(
            &PeerOfferError::MailboxUnavailable(e.to_string()),
            None,
            &[],
        )
    })?
}

/// Every conversation's unread frames, rendered as the session model reads
/// its records, with `redelivery` for frames this session was offered before.
fn unread_offer_frames(
    receiver: Option<&mut runtime::mailbox::MailboxReceiver>,
    offered: &std::collections::HashSet<String>,
    input: &PeerInput,
) -> Result<Vec<(String, u64, Vec<crate::peer_offer::OfferFrame>)>, String> {
    use runtime::agent_mailbox::to_prompt;
    use runtime::turn_input::InputDelivery;

    let (_, conversations) = input.scan_unread(receiver, |peer, start, frames, verified| {
        let frames = frames
            .iter()
            .map(|frame| {
                // A single queued record fences the entire indivisible frame.
                // Never infer intent from a rendered message or a local name.
                let delivery = verified.then(|| {
                    if !frame.records().is_empty()
                        && frame.records().iter().all(|record| {
                            record.envelope().from == peer && record.envelope().delivery.is_steer()
                        })
                    {
                        InputDelivery::Steer
                    } else {
                        InputDelivery::Queue
                    }
                });
                let mut offer = crate::peer_offer::OfferFrame {
                    conversation: peer.clone(),
                    receipt: frame.receipt().cloned(),
                    delivery,
                    start: frame.start(),
                    end: frame.end(),
                    delivery_ids: frame
                        .records()
                        .iter()
                        .map(|record| record.delivery_id().to_owned())
                        .collect(),
                    blocks: frame
                        .records()
                        .iter()
                        .map(|record| to_prompt(record.envelope(), verified))
                        .collect(),
                    redelivery: false,
                };
                offer.redelivery = offered.contains(&offer.frame_id());
                offer
            })
            .collect();
        (peer, start, frames)
    })?;
    Ok(conversations)
}

/// Commit, per conversation, the run of unread frames `acks` acknowledges.
fn commit_acknowledged(
    receiver: Option<&runtime::mailbox::MailboxReceiver>,
    key: &crate::peer_offer::AckKey,
    binding: &crate::peer_offer::AckBinding,
    conversations: &[(String, u64, Vec<crate::peer_offer::OfferFrame>)],
    acks: &std::collections::HashSet<String>,
) -> Result<Vec<crate::peer_offer::CommitReport>, Error> {
    use crate::peer_offer::{
        CommitReason, CommitReport, CommitStatus, ConversationCommit, PeerOfferError,
    };
    use runtime::mailbox::{CommitOutcome, CommitRefusalReason};
    let mut commits = Vec::new();
    if acks.is_empty() {
        return Ok(commits);
    }
    for (peer, start, frames) in conversations {
        let Some((from, to)) =
            crate::peer_offer::acknowledged_run(key, binding, *start, frames, acks)
        else {
            continue;
        };
        // A stream offers one head. Legacy registers can cover a whole prefix.
        let receipt = frames.first().and_then(|frame| frame.receipt.as_ref());
        let (status, reason) = match receiver
            .ok_or_else(|| "missing receiver".to_owned())
            .and_then(|owner| owner.commit_through(peer, from..to, receipt))
            .map_err(|e| {
                peer_offer_error(
                    &PeerOfferError::MailboxUnavailable(e),
                    Some(OfferPhase::Commit),
                    &commits,
                )
            })? {
            CommitOutcome::Committed => (CommitStatus::Committed, None),
            CommitOutcome::Already => (CommitStatus::Already, None),
            CommitOutcome::Refused(CommitRefusalReason::LeaseLost) => {
                (CommitStatus::Refused, Some(CommitReason::LeaseLost))
            }
            CommitOutcome::Refused(CommitRefusalReason::PositionMoved) => {
                (CommitStatus::Refused, Some(CommitReason::PositionMoved))
            }
        };
        commits.push(CommitReport::Conversation(ConversationCommit {
            conversation: peer.clone(),
            from,
            to,
            status,
            reason,
        }));
    }
    Ok(commits)
}

fn legacy_commit(legacy_event_id: String) -> crate::peer_offer::CommitReport {
    use crate::peer_offer::{CommitReport, CommitStatus, LegacyCommit};
    CommitReport::Legacy(LegacyCommit {
        legacy_event_id,
        status: CommitStatus::Committed,
        reason: None,
    })
}

fn offer_from_mailbox(
    mut receiver: Option<&mut runtime::mailbox::MailboxReceiver>,
    key: &crate::peer_offer::AckKey,
    binding: &crate::peer_offer::AckBinding,
    request: &crate::peer_offer::PeerOfferRequest,
    offered: &mut std::collections::HashSet<String>,
    input: &PeerInput,
) -> Result<crate::peer_offer::PeerOfferResponse, Error> {
    use crate::peer_offer::PeerOfferError;
    let acks: std::collections::HashSet<String> = request.ack.iter().cloned().collect();
    let before = unread_offer_frames(receiver.as_deref_mut(), offered, input).map_err(|e| {
        peer_offer_error(
            &PeerOfferError::MailboxUnavailable(e),
            Some(OfferPhase::Read),
            &[],
        )
    })?;
    let mut commits = commit_acknowledged(receiver.as_deref(), key, binding, &before, &acks)?;
    let committed_legacy =
        crate::peer_offer::acknowledged_legacy(key, binding, &request.legacy, &acks);
    let all_before: Vec<&crate::peer_offer::OfferFrame> = before
        .iter()
        .flat_map(|(_, _, frames)| frames.iter())
        .collect();
    let unmatched =
        crate::peer_offer::unmatched_acks(key, binding, &all_before, &request.legacy, &acks);

    let after = if acks.is_empty() {
        before
    } else {
        unread_offer_frames(receiver, offered, input).map_err(|e| {
            peer_offer_error(
                &PeerOfferError::MailboxUnavailable(e),
                Some(OfferPhase::Refresh),
                &commits,
            )
        })?
    };
    let mut positions = Vec::with_capacity(after.len());
    let mut frames: Vec<crate::peer_offer::OfferFrame> = Vec::new();
    for (peer, start, unread) in after {
        positions.push((peer, start));
        frames.extend(unread);
    }
    let unread = u64::try_from(frames.len()).unwrap_or(u64::MAX);
    let legacy: Vec<crate::peer_offer::LegacyEntry> = request
        .legacy
        .iter()
        .filter(|entry| !committed_legacy.contains(&entry.event_id))
        .cloned()
        .collect();
    let present = |e| peer_offer_error(&e, Some(OfferPhase::Present), &commits);
    let mut next_conversation = None;
    let presentation = match &request.read {
        Some(read) => crate::peer_offer::read_target(&read.frame_id, &frames, &legacy, &positions)
            .and_then(|target| {
                crate::peer_offer::read_window(
                    key,
                    binding,
                    &target,
                    read.window,
                    read.after.as_deref(),
                    unread,
                    request.max_bytes,
                )
            }),
        None if request.ack.is_empty() && request.legacy.is_empty() => {
            let (inventory, next) = crate::peer_offer::inventory(
                key,
                binding,
                &mut frames,
                unread,
                request.max_bytes,
                request.first_conversation.as_deref(),
            )
            .map_err(present)?;
            next_conversation = next;
            Ok(inventory)
        }
        None => crate::peer_offer::build_offer(
            key,
            binding,
            &legacy,
            &frames,
            unread,
            request.max_bytes,
        ),
    }
    .map_err(present)?;
    let presentation = crate::peer_offer::with_unmatched_notice(
        presentation,
        &unmatched,
        unread,
        request.max_bytes,
    );
    crate::peer_offer::retain_pending_offers(offered, &positions);
    commits.extend(committed_legacy.into_iter().map(legacy_commit));
    Ok(crate::peer_offer::PeerOfferResponse {
        text: presentation.text,
        commits,
        frames: presentation.frames,
        unread,
        next_conversation,
    })
}

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum OfferPhase {
    Prepare,
    Read,
    Commit,
    Refresh,
    Present,
}

/// Only a returned conversation receipt establishes a register outcome.
/// The client owns legacy receipts and settles them on a successful offer.
fn peer_offer_error(
    error: &crate::peer_offer::PeerOfferError,
    phase: Option<OfferPhase>,
    commits: &[crate::peer_offer::CommitReport],
) -> Error {
    let mut data = error.data();
    if let Some(phase) = phase {
        data["phase"] = json!(phase);
    }
    if !commits.is_empty() {
        data["commits"] = json!(commits);
    }
    if error.code() == -32603 {
        Error::internal_error().data(data)
    } else {
        Error::invalid_params().data(data)
    }
}

fn peer_input_action(
    session_id: &str,
    record: &runtime::mailbox::MailboxRecord,
    verified: bool,
) -> (engine_core::engine_events::InputAction, String) {
    let input = engine_core::engine_events::TurnInput::from_peer(session_id, record, verified);
    let text = input.text.clone();
    let action = engine_core::engine_events::InputAction::Submit {
        ack: engine_core::engine_events::InputAck::Commit,
        client_id: format!("peer:{}", record.delivery_id()),
        draft: None,
        input,
        delivery: record.envelope().delivery,
        context: None,
    };
    (action, text)
}

/// The `session/update` notification advertising `specs` to the client
/// (`sessionUpdate: "available_commands_update"`, `availableCommands: [...]`).
fn available_commands_notification(
    session_id: &str,
    specs: &[AcpSlashCommandSpec],
) -> SessionNotification {
    SessionNotification::new(
        session_id.to_string(),
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
            specs.iter().map(available_command_from_spec).collect(),
        )),
    )
}

/// Build the `_meta` map for the `initialize` response. Currently advertises
/// sudocode's image-handling capability under `_meta.sudocode.imageCapability`
/// so ACP clients (sudowork) can downsample / route around oversized + wrong-
/// model image cases without surfacing a user-visible error.
///
/// See [`runtime::image_registry::capability`] for the source of truth; design
/// rationale in `docs/design/image-handling-non-user-facing.html`.
fn initialize_meta(subagent_events: Option<u64>) -> Map<String, serde_json::Value> {
    let cap = runtime::image_registry::capability();
    let mut sudocode_ns = Map::new();
    sudocode_ns.insert(
        "imageCapability".to_string(),
        json!({
            "maxBytes": cap.max_bytes,
            "maxDimension": cap.max_dimension,
            "downsampleTargetBytes": cap.downsample_target_bytes,
            "autoHandlesOversized": cap.auto_handles_oversized,
            "autoHandlesWrongModel": cap.auto_handles_wrong_model,
        }),
    );
    // Feature flags for clients: `session/new` / `session/load` accept
    // `_meta.sudocode.systemPrompt` and `_meta.sudocode.appendSystemPrompt`
    // (see `system_prompt_overrides_from_meta`).
    sudocode_ns.insert("systemPromptOverride".to_string(), json!(true));
    sudocode_ns.insert("systemPromptAppend".to_string(), json!(true));
    sudocode_ns.insert("toolPause".to_string(), json!({ "version": 1 }));
    sudocode_ns.insert("inputDelivery".to_string(), json!({ "version": 1 }));
    sudocode_ns.insert("hostSkills".to_string(), json!({ "version": 1 }));
    sudocode_ns.insert("hostContext".to_string(), json!({ "version": 1 }));
    sudocode_ns.insert("runtimeStatus".to_string(), json!({ "version": 1 }));
    if runtime::experiments::is_enabled(runtime::experiments::Experiment::NonblockingInteractions) {
        sudocode_ns.insert(
            "interactions".to_string(),
            json!({ "version": 1, "experimental": true }),
        );
    }
    sudocode_ns.insert("attention".to_string(), json!({ "version": 1 }));
    // `_sudocode/a2a/send` and `_sudocode/a2a/agent_list`.
    sudocode_ns.insert(
        "directA2a".to_string(),
        json!({
            "version": 1, "errorOutcomes": 1, "hostAudit": 1, "delivery": 1,
            "nodeBinding": 1, "addressing": 2,
        }),
    );
    // `session/new` accepts `_meta.sudocode.forkFrom` (see
    // `fork_source_from_meta`): a client that forks a conversation into a
    // new directory gates on this instead of probing.
    sudocode_ns.insert("sessionFork".to_string(), json!(true));
    // `session/new` / `session/load` accept `_meta.sudocode.memory`
    // ("enabled" | "disabled"), the per-session memory switch (see
    // `memory_mode_from_meta`).
    sudocode_ns.insert("sessionMemory".to_string(), json!(true));
    // Only echoed to a client that asked: advertising it unasked would
    // change the `initialize` result every other client sees.
    if let Some(version) = subagent_events {
        sudocode_ns.insert(
            SUBAGENT_EVENTS_META_KEY.to_string(),
            json!({ "version": version, "cancel": true }),
        );
    }
    let mut meta = Map::new();
    meta.insert("sudocode".to_string(), json!(sudocode_ns));
    meta
}

/// Only an explicit session request pays for a Node credential check. The
/// caller cannot supply the actor or namespace of the proof.
fn wants_node_binding(meta: Option<&agent_client_protocol_schema::Meta>) -> bool {
    meta.and_then(|m| m.get("sudocode"))
        .and_then(|m| m.get("nodeBinding"))
        .is_some_and(|v| v == &json!({"version": 1}))
}

async fn register_client_session(
    registry: &SharedSessionRegistry,
    session_id: &str,
    engine: Arc<SessionEngine>,
    cwd: PathBuf,
    subagents: Option<Arc<SessionSubagents>>,
    verify_node: bool,
) -> Result<Map<String, serde_json::Value>, AcpError> {
    let registry = Arc::clone(registry);
    let session_id = session_id.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut meta = Map::new();
        if verify_node {
            // A failed probe must still return the real SID for recovery.
            // Validate the executor before publishing it to other requests.
            let proof = match engine.verified_node_binding() {
                Ok(binding) => json!({
                    "version": 1, "sessionId": session_id, "binding": binding,
                }),
                Err(error) => json!({
                    "version": 1, "sessionId": session_id, "error": error,
                }),
            };
            meta.insert("nodeBinding".into(), proof);
        }
        registry.register(session_id, engine, cwd, subagents)?;
        Ok(meta)
    })
    .await
    .unwrap_or_else(|error| Err(AcpError::internal(error.to_string())))
}

/// The running host owns both path spellings. Clients must not derive its
/// native directory from a control-plane or procfs path.
fn session_response_meta(
    registry: &SessionRegistry,
    session_id: &str,
    mut sudocode: Map<String, serde_json::Value>,
) -> Option<Map<String, serde_json::Value>> {
    if let Some(engine) = registry.engine(session_id) {
        if let (Ok(file_root), Some(shell_root)) =
            (engine.workspace_root(), registry.cwd(session_id))
        {
            sudocode.insert(
                "workspace".into(),
                json!({ "fileRoot": file_root, "shellRoot": shell_root }),
            );
        }
        // A hosted agent's mailbox is injected by its daemon, not attached.
        if let (None, Some(agent)) = (&registry.hosted_factory, registry.agent_of(session_id)) {
            sudocode.insert("peer".into(), json!(engine_host::peer::status(&agent)));
        }
    }
    (!sudocode.is_empty())
        .then(|| Map::from_iter([("sudocode".into(), serde_json::Value::Object(sudocode))]))
}

/// `_meta.sudocode` key: replace the built-in static system-prompt blocks.
pub const SYSTEM_PROMPT_META_KEY: &str = "systemPrompt";
/// `_meta.sudocode` key: append a trailing static system-prompt block.
pub const APPEND_SYSTEM_PROMPT_META_KEY: &str = "appendSystemPrompt";

fn host_context_from_meta(
    meta: Option<&agent_client_protocol_schema::Meta>,
) -> Result<bool, AcpError> {
    let Some(value) = meta
        .and_then(|meta| meta.get("sudocode"))
        .and_then(|ns| ns.get("hostContext"))
    else {
        return Ok(false);
    };
    if value == &json!({ "version": 1 }) {
        Ok(true)
    } else {
        Err(AcpError::invalid_params(
            "_meta.sudocode.hostContext must be {version:1}",
        ))
    }
}

/// Caller context is resolved at execution, never at input admission. A failed,
/// disconnected or malformed provider cannot fall back to an older snapshot.
pub(crate) async fn resolve_host_call(
    session_id: &str,
    call: engine_core::engine_events::HostCall,
    cx: ConnectionTo<Client>,
) -> Result<String, String> {
    use engine_core::engine_events::HostCall;
    let is_skill = matches!(call, HostCall::Skill(_));
    let (method, params, result_key) = match call {
        HostCall::VaultApproval(challenge) => {
            return review_vault_operation(session_id, challenge, cx).await;
        }
        HostCall::Skill(name)
            if !name.is_empty()
                && name.len() <= 160
                && !name.contains(['/', '\\'])
                && !name.chars().any(char::is_control) =>
        {
            (
                "_sudocode/session/skill",
                json!({"sessionId":session_id, "name":name}),
                "content",
            )
        }
        HostCall::Skill(_) => return Err("Invalid host skill ID".into()),
        HostCall::Context => (
            "_sudocode/session/host_context",
            json!({"sessionId":session_id}),
            "appendSystemPrompt",
        ),
    };
    let request = ClientRequest::ExtMethodRequest(ExtRequest::new(
        method,
        StdArc::from(serde_json::value::to_raw_value(&params).map_err(|error| error.to_string())?),
    ));
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        cx.send_request(request).block_task(),
    )
    .await
    .map_err(|_| "Host context resolution timed out".to_string())?
    .map_err(|error| {
        if is_skill {
            "Host skill unavailable".to_owned()
        } else {
            format!("Host context resolution failed: {error}")
        }
    })?;
    response
        .get(result_key)
        .and_then(|value| value.as_str())
        .filter(|text| !text.trim().is_empty() && (!is_skill || text.len() <= 256 * 1024))
        .map(str::to_owned)
        .ok_or_else(|| "Invalid host context response".into())
}

/// Read `_meta.sudocode.systemPrompt` / `_meta.sudocode.appendSystemPrompt`
/// from a `session/new` or `session/load` request.
///
/// Each key is optional and they compose. A present key must be a non-empty
/// string, otherwise `invalid_params` — a client that mistypes a value
/// learns about it instead of silently getting the default prompt. The
/// text is passed through verbatim: no truncation, no escaping, no size
/// cap (the model's context window is the real limit, and the API reports
/// that explicitly).
fn system_prompt_overrides_from_meta(
    meta: Option<&agent_client_protocol_schema::Meta>,
) -> Result<SystemPromptOverrides, AcpError> {
    let ns = meta.and_then(|m| m.get("sudocode"));
    Ok(SystemPromptOverrides {
        system_prompt: non_empty_string_meta(ns, SYSTEM_PROMPT_META_KEY)?,
        append_system_prompt: non_empty_string_meta(ns, APPEND_SYSTEM_PROMPT_META_KEY)?,
    })
}

/// `_meta.sudocode` key: whether this session uses memory.
pub const MEMORY_META_KEY: &str = "memory";
/// Accepted values of [`MEMORY_META_KEY`], in the order they are reported
/// back in an `invalid_params` message.
const MEMORY_META_VALUES: [(&str, runtime::memory::MemoryMode); 2] = [
    ("enabled", runtime::memory::MemoryMode::Enabled),
    ("disabled", runtime::memory::MemoryMode::Disabled),
];

/// Read `_meta.sudocode.memory` from a `session/new` / `session/load`
/// request.
///
/// Absent → [`runtime::memory::MemoryMode::Enabled`], which is exactly
/// today's behaviour: a client that never sends the key sees no change at
/// all. `"disabled"` stands memory down for **this session only** — the
/// process serves other sessions with their own modes, and nothing under the
/// memory directory is read, written or removed, so a later session that
/// omits the key finds the same entries.
///
/// A string outside the accepted set, or a non-string value, is
/// `invalid_params` rather than a silent default — same rule as the
/// system-prompt keys, and the one that matters most here, since silently
/// ignoring a mistyped `"disable"` would leave memory on while the caller
/// believed it off.
fn memory_mode_from_meta(
    meta: Option<&agent_client_protocol_schema::Meta>,
) -> Result<runtime::memory::MemoryMode, AcpError> {
    let ns = meta.and_then(|m| m.get("sudocode"));
    let Some(value) = ns.and_then(|ns| ns.get(MEMORY_META_KEY)) else {
        return Ok(runtime::memory::MemoryMode::Enabled);
    };
    let accepted = MEMORY_META_VALUES
        .iter()
        .map(|(name, _)| format!("\"{name}\""))
        .collect::<Vec<_>>()
        .join(" or ");
    let Some(text) = value.as_str() else {
        return Err(AcpError::invalid_params(format!(
            "_meta.sudocode.{MEMORY_META_KEY} must be a string ({accepted})"
        )));
    };
    MEMORY_META_VALUES
        .iter()
        .find(|(name, _)| *name == text.trim())
        .map(|(_, mode)| *mode)
        .ok_or_else(|| {
            AcpError::invalid_params(format!(
                "_meta.sudocode.{MEMORY_META_KEY} must be {accepted} (got {text:?})"
            ))
        })
}

/// `_meta.sudocode` key on `session/new`: start the new session from a copy
/// of another session's transcript.
pub const FORK_FROM_META_KEY: &str = "forkFrom";

/// Where a forked session's transcript comes from
/// (`_meta.sudocode.forkFrom` on `session/new`).
///
/// At least one of the two fields is present:
///
/// * `session_id` alone — the source must be open in this process;
/// * `cwd` alone — the most recently updated session persisted under that
///   directory's session store;
/// * both — the persisted session `session_id` under `cwd`'s store (or the
///   open session of that id, which must live in `cwd`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionForkSource {
    pub session_id: Option<String>,
    pub cwd: Option<PathBuf>,
}

/// Parse `_meta.sudocode.forkFrom` from a `session/new` request. Absent →
/// `None`; present but malformed → `invalid_params` (never silently ignored,
/// like the system-prompt keys).
fn fork_source_from_meta(
    meta: Option<&agent_client_protocol_schema::Meta>,
) -> Result<Option<SessionForkSource>, AcpError> {
    let ns = meta.and_then(|m| m.get("sudocode"));
    let Some(value) = ns.and_then(|ns| ns.get(FORK_FROM_META_KEY)) else {
        return Ok(None);
    };
    let Some(object) = value.as_object() else {
        return Err(AcpError::invalid_params(format!(
            "_meta.sudocode.{FORK_FROM_META_KEY} must be an object"
        )));
    };
    let field = |key: &str| -> Result<Option<String>, AcpError> {
        match object.get(key) {
            None => Ok(None),
            Some(v) => match v.as_str() {
                Some(text) if !text.trim().is_empty() => Ok(Some(text.to_string())),
                Some(_) => Err(AcpError::invalid_params(format!(
                    "_meta.sudocode.{FORK_FROM_META_KEY}.{key} must not be empty"
                ))),
                None => Err(AcpError::invalid_params(format!(
                    "_meta.sudocode.{FORK_FROM_META_KEY}.{key} must be a string"
                ))),
            },
        }
    };
    let session_id = field("sessionId")?;
    let cwd = field("cwd")?.map(PathBuf::from);
    if session_id.is_none() && cwd.is_none() {
        return Err(AcpError::invalid_params(format!(
            "_meta.sudocode.{FORK_FROM_META_KEY} needs sessionId and/or cwd"
        )));
    }
    Ok(Some(SessionForkSource { session_id, cwd }))
}

fn non_empty_string_meta(
    sudocode_ns: Option<&serde_json::Value>,
    key: &str,
) -> Result<Option<String>, AcpError> {
    let Some(value) = sudocode_ns.and_then(|ns| ns.get(key)) else {
        return Ok(None);
    };
    match value.as_str() {
        Some(text) if !text.trim().is_empty() => Ok(Some(text.to_string())),
        Some(_) => Err(AcpError::invalid_params(format!(
            "_meta.sudocode.{key} must not be empty"
        ))),
        None => Err(AcpError::invalid_params(format!(
            "_meta.sudocode.{key} must be a string"
        ))),
    }
}

fn sudocode_meta_from_prompt_usage(u: &PromptUsage) -> Map<String, serde_json::Value> {
    let mut sudocode_meta = Map::new();
    if let Some(is_complete) = u.token_breakdown_complete {
        sudocode_meta.insert("tokenBreakdownComplete".to_string(), json!(is_complete));
    }
    sudocode_meta.insert(
        "contextWindowTokens".to_string(),
        json!(u.context_window_tokens),
    );
    sudocode_meta.insert(
        "estimatedSessionTokens".to_string(),
        json!(u.estimated_session_tokens),
    );
    if let Some(cost_units) = u.cost_units {
        sudocode_meta.insert("costUnits".to_string(), json!(cost_units));
    }
    if let Some(cost_currency) = u.cost_currency {
        sudocode_meta.insert("costCurrency".to_string(), json!(cost_currency.as_str()));
    }
    if let Some(cumulative) = &u.cumulative_usage {
        sudocode_meta.insert(
            "cumulativeUsage".to_string(),
            json!({
                "inputTokens": cumulative.input_tokens,
                "outputTokens": cumulative.output_tokens,
                "totalTokens": cumulative.total_tokens,
                "cachedReadTokens": cumulative.cached_read_tokens,
                "cachedWriteTokens": cumulative.cached_write_tokens,
            }),
        );
    }
    if u.auto_compacted {
        sudocode_meta.insert("autoCompacted".to_string(), json!(true));
    }
    sudocode_meta
}

#[cfg(test)]
mod tests {
    use super::{
        acp_mcp_servers_to_scoped, sudocode_meta_from_prompt_usage, AcpError, CumulativeUsage,
        PromptUsage, CONTEXT_WINDOW_EXCEEDED_MESSAGE,
    };
    use agent_client_protocol_schema::{
        EnvVariable, McpServer, McpServerHttp, McpServerSse, McpServerStdio,
    };
    use runtime::config::{ConfigSource, McpServerConfig};
    use runtime::UsageCostCurrency;
    use std::path::{Path, PathBuf};

    #[test]
    fn turn_error_classification_comes_from_typed_bits_not_strings() {
        // A context-window turn failure is recognized by the runtime's typed
        // bit — even when the rendered message contains none of the legacy
        // keyword strings — and maps to the context-window guidance.
        let cw = AcpError::from_turn_error(&runtime::RuntimeError::context_window_blocked(
            "the provider said no",
        ));
        assert!(matches!(
            cw,
            AcpError::Turn {
                context_window: true,
                ..
            }
        ));
        assert_eq!(cw.user_friendly_message(), CONTEXT_WINDOW_EXCEEDED_MESSAGE);

        // A generic (non-context-window) turn failure keeps its own message and
        // is NOT misclassified as a context-window error.
        let generic = AcpError::from_turn_error(&runtime::RuntimeError::new("upstream 503"));
        assert!(matches!(
            generic,
            AcpError::Turn {
                context_window: false,
                ..
            }
        ));
        assert_ne!(
            generic.user_friendly_message(),
            CONTEXT_WINDOW_EXCEEDED_MESSAGE
        );
        assert!(generic.user_friendly_message().contains("upstream 503"));
    }

    #[test]
    fn prompt_usage_meta_includes_cost_without_standard_usage_tokens() {
        let meta = sudocode_meta_from_prompt_usage(&PromptUsage {
            input_tokens: 10,
            output_tokens: 4,
            total_tokens: 14,
            token_breakdown_complete: None,
            cache_read_tokens: Some(3),
            cache_write_tokens: Some(0),
            context_window_tokens: Some(200_000),
            estimated_session_tokens: Some(42),
            cost_units: Some(43_700),
            cost_currency: Some(UsageCostCurrency::SudoPoint),
            cumulative_usage: Some(CumulativeUsage {
                input_tokens: 10,
                output_tokens: 4,
                total_tokens: 14,
                cached_read_tokens: Some(3),
                cached_write_tokens: Some(0),
            }),
            auto_compacted: false,
        });

        assert_eq!(meta["costUnits"], serde_json::json!(43_700));
        assert_eq!(meta["costCurrency"], serde_json::json!("sudo_point"));
        assert!(meta.get("totalTokens").is_none());
        assert_eq!(
            meta["cumulativeUsage"]["totalTokens"],
            serde_json::json!(14)
        );
    }

    #[test]
    fn acp_mcp_servers_empty() {
        let out = acp_mcp_servers_to_scoped(&[], Path::new("/tmp"));
        assert!(out.is_empty());
    }

    #[test]
    fn acp_mcp_servers_stdio() {
        let cwd = Path::new("/session/cwd");
        let server = McpServer::Stdio(
            McpServerStdio::new("srv", PathBuf::from("/bin/echo"))
                .args(vec!["a".to_string(), "b".to_string()])
                .env(vec![EnvVariable::new("K", "v")]),
        );
        let out = acp_mcp_servers_to_scoped(&[server], cwd);
        assert_eq!(out.len(), 1);
        let scoped = &out["srv"];
        assert_eq!(scoped.scope, ConfigSource::Local);
        let McpServerConfig::Stdio(stdio) = &scoped.config else {
            panic!("expected stdio config");
        };
        assert_eq!(stdio.command, "/bin/echo");
        assert_eq!(stdio.args, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(stdio.env.get("K"), Some(&"v".to_string()));
        assert_eq!(stdio.current_dir.as_deref(), Some(cwd));
        assert!(stdio.tool_call_timeout_ms.is_none());
    }

    #[test]
    fn acp_mcp_servers_env() {
        let server = McpServer::Stdio(McpServerStdio::new("srv", PathBuf::from("/bin/x")).env(
            vec![
                EnvVariable::new("A", "1"),
                EnvVariable::new("B", "2"),
                EnvVariable::new("C", "3"),
            ],
        ));
        let out = acp_mcp_servers_to_scoped(&[server], Path::new("/tmp"));
        let McpServerConfig::Stdio(stdio) = &out["srv"].config else {
            panic!("expected stdio");
        };
        assert_eq!(stdio.env.len(), 3);
        assert_eq!(stdio.env.get("A"), Some(&"1".to_string()));
        assert_eq!(stdio.env.get("B"), Some(&"2".to_string()));
        assert_eq!(stdio.env.get("C"), Some(&"3".to_string()));
    }

    #[test]
    fn acp_mcp_servers_preserves_http_sse() {
        let http = McpServer::Http(McpServerHttp::new("h", "https://e"));
        let sse = McpServer::Sse(McpServerSse::new("s", "https://e"));
        let out = acp_mcp_servers_to_scoped(&[http, sse], Path::new("/tmp"));
        assert!(
            matches!(&out["h"].config, McpServerConfig::Http(remote) if remote.url == "https://e")
        );
        assert!(
            matches!(&out["s"].config, McpServerConfig::Sse(remote) if remote.url == "https://e")
        );
    }

    #[test]
    fn acp_mcp_servers_mixed() {
        let stdio = McpServer::Stdio(McpServerStdio::new("keep", PathBuf::from("/bin/k")));
        let http = McpServer::Http(McpServerHttp::new("remote", "https://e"));
        let out = acp_mcp_servers_to_scoped(&[stdio, http], Path::new("/tmp"));
        assert_eq!(out.len(), 2);
        assert!(out.contains_key("keep"));
        assert!(out.contains_key("remote"));
    }
}

/// Shared handle to the [`SessionRegistry`].
pub type SharedSessionRegistry = Arc<SessionRegistry>;

/// Create a new empty session registry. Share this across connections so
/// that cancel notifications on a reconnected transport can still reach
/// sessions created on a previous connection, and so that per-session
/// ordering holds across connections too.
#[must_use]
pub fn new_session_registry() -> SharedSessionRegistry {
    Arc::new(SessionRegistry::default())
}

pub(crate) fn stdio_registry() -> std::io::Result<SharedSessionRegistry> {
    let managed_root = if runtime::managed_dispatch::enabled() {
        Some(std::env::current_dir()?.canonicalize()?)
    } else {
        None
    };
    Ok(Arc::new(SessionRegistry {
        managed_root,
        ..SessionRegistry::default()
    }))
}

/// Per-process registry of live ACP sessions.
///
/// It carries three things the server needs *outside* the delegate:
///
/// * the [`HookAbortSignal`] so `session/cancel` fires without touching any
///   session lock (a running turn must be cancellable);
/// * a per-session **lane** (an async mutex) that serializes every
///   session-scoped request — `session/prompt`, `session/setPermissionMode`,
///   `session/setModel`, `session/close` — for that session while leaving
///   other sessions free to run. Two prompts on one session interleaving
///   their JSON-RPC traffic would corrupt the protocol, so this ordering is a
///   hard invariant, not a performance choice;
/// * the working directory of each session: every turn runs with it as the
///   thread's [`runtime::workspace_root`] scope, and the runtime-construction
///   paths additionally take the [`WorkspaceCwdLease`] for it (see there).
#[derive(Default)]
pub struct SessionRegistry {
    managed_root: Option<PathBuf>,
    native_control: bool,
    sessions: Mutex<HashMap<String, SessionEntry>>,
    completion_routes: Mutex<HashMap<String, CompletionRoute>>,
    cwd_lease: Arc<WorkspaceCwdLease>,
    hosted_factory: Option<Arc<dyn HostedSessionFactory>>,
    /// Own the worker until it has stopped; an abort signal alone does not
    /// release its remote receiver seat.
    peer_receivers: Mutex<HashMap<String, Arc<PeerReceiver>>>,
    /// The first `close_all` outcome. Held for the whole teardown, so
    /// concurrent callers serialize, and latched, so a later call over the
    /// already-drained maps cannot report success after a failure.
    close_outcome: Mutex<Option<Result<(), String>>>,
}

struct PeerReceiver {
    stop: HookAbortSignal,
    offers: Option<Arc<Mutex<OfferReceiver>>>,
    worker: Mutex<PeerReceiverWorker>,
}

enum PeerReceiverWorker {
    Running(
        std::thread::JoinHandle<()>,
        Option<std::thread::JoinHandle<()>>,
    ),
    Joined(Result<(), String>),
}

impl PeerReceiver {
    /// Called on a blocking worker, never on the async executor. Keep the
    /// mutex until join completes so concurrent close/replacement callers
    /// cannot mistake a taken handle for a completed retirement.
    fn stop_and_join(&self) -> Result<(), String> {
        self.stop.abort();
        let mut worker = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match std::mem::replace(&mut *worker, PeerReceiverWorker::Joined(Ok(()))) {
            PeerReceiverWorker::Running(handle, announcement) => {
                if let Some(worker) = announcement {
                    let _ = worker.join();
                }
                handle
                    .join()
                    .map_err(|_| "peer receiver worker panicked".to_string())
            }
            PeerReceiverWorker::Joined(result) => result,
        };
        *worker = PeerReceiverWorker::Joined(result.clone());
        result
    }
}

/// The host chooses where a session lives; the ACP handlers and turn driver are
/// shared with stdio and WebSocket. A hosted run owns one durable transcript.
pub trait HostedSessionFactory: Send + Sync {
    fn mailbox(&self) -> Option<Arc<runtime::mailbox::Mailbox>> {
        None
    }
    fn close(&self) {}
    fn state_changed(&self, _state: engine_core::EngineState) {}
    fn open(
        &self,
        requested_id: Option<&str>,
        mcp_servers: BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
    ) -> Result<(Arc<SessionEngine>, PathBuf), AcpError>;
}

struct SessionEntry {
    peer_route: Option<Arc<PeerRoute>>,
    /// The single-session engine this ACP session wraps — `Arc` so a turn in
    /// flight keeps it alive across a concurrent `session/close`.
    engine: Arc<SessionEngine>,
    /// The agent this session answers as, read once at registration: the
    /// engine's own lock is held for a whole turn, so asking it later from
    /// under the registry lock would stall every session behind one turn.
    agent: String,
    driver: Arc<crate::session_driver::SessionDriver>,
    /// A clone of the engine's abort signal, held here so `session/cancel` fires
    /// without taking any session lock.
    abort: HookAbortSignal,
    lane: Arc<tokio::sync::Mutex<()>>,
    cwd: PathBuf,
    /// When the session was registered — for the `session/close` duration metric.
    started_at: std::time::Instant,
    /// Present when the client opted into sub-agent events.
    subagents: Option<Arc<SessionSubagents>>,
}

impl SessionEntry {
    #[inline]
    fn new(
        engine: Arc<SessionEngine>,
        driver: Arc<crate::session_driver::SessionDriver>,
        cwd: PathBuf,
        subagents: Option<Arc<SessionSubagents>>,
        lane: Arc<tokio::sync::Mutex<()>>,
    ) -> Self {
        Self {
            peer_route: None,
            agent: engine.agent_name(),
            abort: engine.abort_signal(),
            engine,
            driver,
            cwd,
            subagents,
            lane,
            started_at: std::time::Instant::now(),
        }
    }
}

/// Async guard for a session lane; drop it to let the next request on the
/// same session proceed.
pub type SessionLaneGuard = tokio::sync::OwnedMutexGuard<()>;

struct CompletionRoute {
    driver: std::sync::Weak<Delivery>,
    retirement: Option<engine_core::CompletionRetirement>,
}

struct CompletionRouteSlot<'a> {
    routes: std::sync::MutexGuard<'a, HashMap<String, CompletionRoute>>,
    driver: Option<Arc<Delivery>>,
}

impl CompletionRoute {
    fn new(driver: &Arc<Delivery>) -> Self {
        Self {
            driver: Arc::downgrade(driver),
            retirement: driver.completion_retirement(),
        }
    }

    fn retained(&self) -> bool {
        self.driver.strong_count() > 0
            || self
                .retirement
                .as_ref()
                .is_some_and(|retirement| !retirement.wait(std::time::Duration::ZERO))
    }
}

/// Resources retained until close telemetry and receiver shutdown finish.
type ClosedSession = (
    Arc<SessionEngine>,
    std::time::Instant,
    Arc<crate::session_driver::SessionDriver>,
    Option<Arc<PeerReceiver>>,
);

impl SessionRegistry {
    /// Register the native renderer's existing engine and filtered control
    /// handle. No model, transcript or turn driver is constructed here.
    pub(crate) fn for_native_control(
        engine: Arc<SessionEngine>,
        cwd: PathBuf,
        handle: engine_core::EngineHandle,
        observer: crate::session_driver::LifecycleObserver,
    ) -> Self {
        let session_id = engine.session_handle().id;
        let driver = crate::session_driver::SessionDriver::native_control(
            handle,
            &engine,
            session_id.clone(),
            observer,
        );
        let entry = SessionEntry::new(
            engine,
            driver,
            cwd,
            None,
            Arc::new(tokio::sync::Mutex::new(())),
        );
        Self {
            native_control: true,
            sessions: Mutex::new(HashMap::from([(session_id, entry)])),
            ..Self::default()
        }
    }

    fn bind_native(&self, connection: &ConnectionTo<Client>) {
        if self.native_control {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for entry in sessions.values() {
                entry.driver.bind_native(connection.clone());
            }
        }
    }

    fn completion_route_slot(&self, session_id: &str) -> Result<CompletionRouteSlot<'_>, AcpError> {
        loop {
            let mut routes = self
                .completion_routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            routes.retain(|_, route| route.retained());
            let Some(route) = routes.get(session_id) else {
                return Ok(CompletionRouteSlot {
                    routes,
                    driver: None,
                });
            };
            if let Some(driver) = route.driver.upgrade() {
                return Ok(CompletionRouteSlot {
                    routes,
                    driver: Some(driver),
                });
            }
            // Weak::upgrade can fail before the detached engine drops its
            // journal/native writer. Await that exact lifetime outside the
            // registry lock, so other sessions can still be admitted.
            let retirement = route.retirement.clone();
            drop(routes);
            if retirement
                .is_some_and(|retirement| !retirement.wait(std::time::Duration::from_secs(30)))
            {
                return Err(AcpError::internal(
                    "completion engine teardown is not finished",
                ));
            }
            // Another caller may have installed the successor while we waited.
            // Recheck under the same lock rather than replace its ownership.
        }
    }

    pub fn with_hosted_factory(factory: Arc<dyn HostedSessionFactory>) -> Self {
        Self {
            hosted_factory: Some(factory),
            ..Self::default()
        }
    }

    fn completion_route(
        &self,
        session: &runtime::Session,
        cwd: &std::path::Path,
        create: bool,
    ) -> Result<Arc<Delivery>, AcpError> {
        let CompletionRouteSlot { mut routes, driver } =
            self.completion_route_slot(&session.session_id)?;
        if let Some(route) = driver {
            route
                .attach_session(session, cwd)
                .map_err(AcpError::internal)?;
            return Ok(route);
        }
        let route = Delivery::open(session, cwd, create).map_err(AcpError::internal)?;
        routes.insert(session.session_id.clone(), CompletionRoute::new(&route));
        Ok(route)
    }

    pub(crate) fn attach_completion_writer(
        &self,
        session: &runtime::Session,
        cwd: &std::path::Path,
    ) -> Result<(), AcpError> {
        let CompletionRouteSlot {
            routes: _routes,
            driver,
        } = self.completion_route_slot(&session.session_id)?;
        if let Some(route) = driver {
            route
                .attach_session(session, cwd)
                .map_err(AcpError::internal)?;
        }
        Ok(())
    }

    fn stored_completion_route(
        &self,
        session_id: &str,
        cwd: &std::path::Path,
    ) -> Result<Arc<Delivery>, AcpError> {
        let CompletionRouteSlot { mut routes, driver } = self.completion_route_slot(session_id)?;
        if let Some(route) = driver {
            route
                .control(CompletionAction::CheckBinding {
                    session_id: session_id.into(),
                    cwd: cwd.into(),
                })
                .map_err(AcpError::invalid_params)?;
            return Ok(route);
        }
        let route = Delivery::stored(session_id, cwd).map_err(AcpError::invalid_params)?;
        routes.insert(session_id.into(), CompletionRoute::new(&route));
        Ok(route)
    }

    fn task_control(
        &self,
        session_id: &str,
        cwd: &std::path::Path,
        storage_ref: Option<&str>,
        operation: TaskOperation,
    ) -> Result<(Option<Arc<Delivery>>, TaskResponse), AcpError> {
        let route = self.stored_completion_route(session_id, cwd)?;
        route.set_task_protocol(true);
        let is_probe = matches!(operation, TaskOperation::Replay(_)) && storage_ref.is_none();
        let is_purge = matches!(operation, TaskOperation::Purge(_));
        let required = || {
            storage_ref
                .map(str::to_owned)
                .ok_or_else(|| AcpError::invalid_params("storageRef required"))
        };
        let action = match operation {
            TaskOperation::Replay(after) => CompletionAction::Replay {
                storage_ref: storage_ref.map(str::to_owned),
                after,
                legacy: false,
            },
            TaskOperation::Suppress(trace) => CompletionAction::Suppress {
                storage_ref: required()?,
                trace,
            },
            TaskOperation::Purge(cleanup_id) => CompletionAction::Purge {
                storage_ref: required()?,
                cleanup_id,
            },
        };
        let value = route.control(action).map_err(AcpError::internal)?;
        let response =
            serde_json::from_value(value).map_err(|e| AcpError::internal(e.to_string()))?;
        Ok((
            if is_probe || is_purge {
                None
            } else {
                Some(route)
            },
            response,
        ))
    }

    pub fn cancel_all(&self) {
        self.stop_peer_receivers();
        for entry in self.lock_sessions().values() {
            let _ = entry.driver.send(engine_core::EngineCommand::Cancel);
            entry.abort.abort();
        }
    }

    /// Close every session and peer receiver and report whether all of them
    /// confirmed: each engine reaped, bridge stopped and completion retired,
    /// each receiver joined. Every one is driven even after a failure; the
    /// result names the first. The first call's result is latched and
    /// returned to every caller.
    pub fn close_all(&self) -> Result<(), String> {
        let mut outcome = self
            .close_outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(result) = outcome.as_ref() {
            return result.clone();
        }
        let mut first: Option<String> = None;
        self.stop_peer_receivers();
        let entries: Vec<_> = self.lock_sessions().drain().collect();
        for (session_id, entry) in entries {
            let _ = entry.driver.send(engine_core::EngineCommand::Cancel);
            entry.abort.abort();
            drop(entry.engine);
            drop(entry.subagents);
            if let Err(stage) = entry.driver.shutdown() {
                eprintln!("ACP session {session_id} teardown unconfirmed: {stage}");
                first.get_or_insert_with(|| format!("session {session_id}: {stage}"));
            }
        }
        let receivers: Vec<_> = self.lock_peer_receivers().drain().collect();
        for (agent, receiver) in receivers {
            if let Err(error) = receiver.stop_and_join() {
                eprintln!("ACP peer receiver {agent} teardown failed: {error}");
                first.get_or_insert_with(|| format!("peer receiver {agent}: {error}"));
            }
        }
        if let Some(factory) = &self.hosted_factory {
            factory.close();
        }
        let result = first.map_or(Ok(()), Err);
        *outcome = Some(result.clone());
        result
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionEntry>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_peer_receivers(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<PeerReceiver>>> {
        self.peer_receivers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn stop_peer_receivers(&self) {
        for receiver in self.lock_peer_receivers().values() {
            receiver.stop.abort();
        }
    }

    /// Reuse the worker while it can deliver. A change between push and
    /// offers joins the retired worker before starting the surviving route.
    fn stop_unused_peer_receiver(self: &Arc<Self>, agent: &str) -> Option<Arc<PeerReceiver>> {
        let (retired, successor) = {
            let sessions = self.lock_sessions();
            let receivers = self.lock_peer_receivers();
            let receiver = receivers.get(agent)?;
            let mode = receiver.offers.is_some();
            if Self::selected_route(&sessions, agent, "", mode).is_some() {
                return None;
            }
            receiver.stop.abort();
            (
                Arc::clone(receiver),
                Self::selected_route(&sessions, agent, "", !mode),
            )
        };
        if let Some((session_id, route)) = successor {
            let registry = Arc::clone(self);
            let agent = agent.to_owned();
            // Disconnect can drop the transport outside its runtime.
            route.runtime.clone().spawn(async move {
                start_bound_receiver(&registry, agent, &session_id, &route).await;
            });
        }
        Some(retired)
    }

    /// The agent `session_id` answers as.
    fn agent_of(&self, session_id: &str) -> Option<String> {
        // A private host has no peer identity. Advertising peer status or
        // starting the inbox receiver would attach a mailbox and enable cron.
        if self.managed_root.is_some() {
            return None;
        }
        self.lock_sessions()
            .get(session_id)
            .map(|entry| entry.agent.clone())
    }

    /// Prefer the bound live session, then the oldest eligible one. Never
    /// route a push through a v3 connection or a hint through a push client.
    fn selected_route(
        sessions: &HashMap<String, SessionEntry>,
        agent: &str,
        preferred: &str,
        offers: bool,
    ) -> Option<(String, Arc<PeerRoute>)> {
        let routes = || {
            sessions
                .iter()
                .filter(|(_, entry)| entry.agent == agent)
                .filter_map(|(id, entry)| Some((id, entry.started_at, entry.peer_route.as_ref()?)))
        };
        let (id, _, route) = routes()
            .filter(|(_, _, route)| route.uses_offers() == offers)
            .min_by_key(|(id, started, route)| {
                (
                    offers && route.input().send_only(),
                    id.as_str() != preferred,
                    *started,
                )
            })?;
        // A send-only v3 connection may run the outbox while alone, but
        // never blocks an arriving receiver that needs the push worker.
        if offers && route.input().send_only() && routes().any(|(_, _, r)| !r.uses_offers()) {
            return None;
        }
        Some((id.clone(), Arc::clone(route)))
    }

    /// Register (or re-register) a session's engine after `session/new` /
    /// `session/load`. The abort signal is taken from the engine so
    /// `session/cancel` needs no session lock.
    pub fn register(
        &self,
        session_id: String,
        engine: Arc<SessionEngine>,
        cwd: PathBuf,
        subagents: Option<Arc<SessionSubagents>>,
    ) -> Result<(), AcpError> {
        let (lane, existing) = {
            let sessions = self.lock_sessions();
            if sessions
                .get(&session_id)
                .is_some_and(|entry| entry.engine.tool_control().1)
            {
                return Err(AcpError::invalid_params(
                    "Return tool control before reloading the session",
                ));
            }
            let lane = sessions.get(&session_id).map_or_else(
                || Arc::new(tokio::sync::Mutex::new(())),
                |entry| Arc::clone(&entry.lane),
            );
            (
                lane,
                sessions
                    .get(&session_id)
                    .map(|entry| Arc::clone(&entry.driver)),
            )
        };
        let driver = crate::session_driver::SessionDriver::start(
            Arc::clone(&engine),
            subagents.as_ref(),
            session_id.clone(),
            existing,
        )
        .map_err(AcpError::internal)?;
        driver.bind_hosted_factory(self.hosted_factory.as_ref());
        let entry = SessionEntry::new(engine, driver, cwd, subagents, lane);
        self.lock_sessions().insert(session_id, entry);
        Ok(())
    }

    fn pause_tools(&self, session_id: &str) -> Result<(Arc<SessionEngine>, u64), AcpError> {
        let sessions = self.lock_sessions();
        let entry = sessions
            .get(session_id)
            .ok_or_else(|| AcpError::invalid_params("Unknown session"))?;
        let epoch = entry
            .engine
            .begin_tool_pause()
            .map_err(AcpError::internal)?;
        let _ = entry.driver.send(engine_core::EngineCommand::Cancel);
        entry.abort.abort();
        Ok((Arc::clone(&entry.engine), epoch))
    }

    /// The session's sub-agent event route, if its client opted in.
    #[must_use]
    pub fn subagents(&self, session_id: &str) -> Option<Arc<SessionSubagents>> {
        self.lock_sessions()
            .get(session_id)
            .and_then(|e| e.subagents.clone())
    }

    fn driver(&self, session_id: &str) -> Option<Arc<crate::session_driver::SessionDriver>> {
        self.lock_sessions()
            .get(session_id)
            .map(|entry| Arc::clone(&entry.driver))
    }

    /// The engine for a session; `None` for an unknown sessionId.
    #[must_use]
    pub fn engine(&self, session_id: &str) -> Option<Arc<SessionEngine>> {
        self.lock_sessions()
            .get(session_id)
            .map(|e| Arc::clone(&e.engine))
    }

    /// Remove a session after `session/close`, returning its engine + the time
    /// it was registered so the caller can record the close telemetry before the
    /// last `Arc` drops.
    fn take(self: &Arc<Self>, session_id: &str) -> Option<ClosedSession> {
        let taken = self.lock_sessions().remove(session_id)?;
        let receiver = self.stop_unused_peer_receiver(&taken.agent);
        Some((taken.engine, taken.started_at, taken.driver, receiver))
    }

    /// All live sessions as `(id, cwd)` — the `session/list` response.
    #[must_use]
    pub fn list(&self) -> Vec<(String, PathBuf)> {
        self.lock_sessions()
            .iter()
            .map(|(id, entry)| (id.clone(), entry.cwd.clone()))
            .collect()
    }

    /// Abort signal for `session/cancel`; `None` for unknown sessions.
    #[must_use]
    pub fn abort_signal(&self, session_id: &str) -> Option<HookAbortSignal> {
        self.lock_sessions()
            .get(session_id)
            .map(|e| e.abort.clone())
    }

    /// Working directory a session was created / loaded with.
    #[must_use]
    pub fn cwd(&self, session_id: &str) -> Option<PathBuf> {
        self.lock_sessions().get(session_id).map(|e| e.cwd.clone())
    }

    /// Wait for the session's lane. Requests on the same session are served
    /// in arrival order (tokio's mutex is FIFO-fair); requests on other
    /// sessions are unaffected. Unknown sessions get no lane — the delegate
    /// will reject them with `unknown sessionId` — so the caller does not
    /// have to special-case them.
    pub async fn enter_lane(&self, session_id: &str) -> Option<SessionLaneGuard> {
        let lane = self
            .lock_sessions()
            .get(session_id)
            .map(|e| Arc::clone(&e.lane))?;
        Some(lane.lock_owned().await)
    }

    /// The session's lane if nothing holds it now. `None` for unknown sessions
    /// and for sessions busy with a turn or another request.
    #[must_use]
    pub fn try_enter_lane(&self, session_id: &str) -> Option<SessionLaneGuard> {
        let lane = self
            .lock_sessions()
            .get(session_id)
            .map(|e| Arc::clone(&e.lane))?;
        lane.try_lock_owned().ok()
    }

    /// The process-wide working-directory lease.
    #[must_use]
    pub fn cwd_lease(&self) -> Arc<WorkspaceCwdLease> {
        Arc::clone(&self.cwd_lease)
    }
}

// ---------------------------------------------------------------------------
// Process working-directory lease
// ---------------------------------------------------------------------------

/// Arbiter for the *process* working directory.
///
/// Turns no longer touch the process cwd at all: everything a turn does —
/// the tool loop, hooks, config, the session store — resolves paths against
/// the session's [`runtime::workspace_root`] scope, so turns of sessions in
/// different directories run fully concurrently. What still resolves against
/// the process cwd is *runtime construction*: `session/new`, `session/load`,
/// `session/setModel` and the `/model` slash command rebuild a session's
/// runtime, which spawns config-declared MCP servers and plugin processes
/// that inherit the process cwd. Those paths are rare, short and never park
/// on user input, so they simply run under this lease:
///
/// * holders whose sessions share a cwd hold the lease **together** (it is
///   reference-counted) and run concurrently;
/// * a holder for a *different* cwd waits until the current holders are gone.
///
/// The lease only ever *sets* the cwd on acquisition; when the last holder
/// leaves, the cwd is left as is (nothing outside a lease may depend on it —
/// in particular no turn does).
#[derive(Default)]
pub struct WorkspaceCwdLease {
    state: Mutex<CwdLeaseState>,
    released: std::sync::Condvar,
}

#[derive(Default)]
struct CwdLeaseState {
    holder: Option<PathBuf>,
    holders: usize,
}

impl WorkspaceCwdLease {
    /// Block until the process cwd can be `cwd`, set it, and return a guard
    /// that gives the lease back on drop.
    ///
    /// # Errors
    ///
    /// Returns the `set_current_dir` error if `cwd` cannot be entered; the
    /// lease is left untouched in that case.
    pub fn acquire(self: &Arc<Self>, cwd: &std::path::Path) -> std::io::Result<CwdLeaseGuard> {
        self.enter(cwd)?;
        Ok(CwdLeaseGuard {
            lease: Arc::clone(self),
        })
    }

    fn enter(&self, cwd: &std::path::Path) -> std::io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.holder.as_deref().is_some_and(|held| held != cwd) {
            state = self
                .released
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if state.holder.is_none() {
            std::env::set_current_dir(cwd)?;
            state.holder = Some(cwd.to_path_buf());
        }
        state.holders += 1;
        Ok(())
    }

    fn leave(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.holders = state.holders.saturating_sub(1);
        if state.holders == 0 {
            state.holder = None;
            self.released.notify_all();
        }
    }
}

/// RAII holder of a [`WorkspaceCwdLease`] acquisition.
pub struct CwdLeaseGuard {
    lease: Arc<WorkspaceCwdLease>,
}

impl Drop for CwdLeaseGuard {
    fn drop(&mut self) {
        self.lease.leave();
    }
}

const ACP_ASK_USER_QUESTION_METHOD: &str = "_scode/ask_user_question";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpQuestionOptionPayload {
    label: String,
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(default)]
    recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpQuestionFieldPayload {
    id: String,
    prompt: String,
    kind: String,
    required: bool,
    allow_custom_input: bool,
    custom_input_hint: Option<String>,
    options: Vec<AcpQuestionOptionPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpAskUserQuestionRequestPayload {
    session_id: String,
    request_id: engine_core::RequestId,
    tool_call_id: String,
    title: Option<String>,
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description_format: Option<String>,
    questions: Vec<AcpQuestionFieldPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpAskUserQuestionAnswerPayload {
    id: String,
    value: String,
    label: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpAskUserQuestionResponsePayload {
    answers: Vec<AcpAskUserQuestionAnswerPayload>,
}

/// Dropping an interaction tells the client to dismiss that exact RPC. The
/// optional ACP protocol notification is safe for older clients to ignore;
/// late replies still cannot consume any newer engine request.
struct ClientInteraction {
    connection: ConnectionTo<Client>,
    request_id: Option<serde_json::Value>,
}

impl Drop for ClientInteraction {
    fn drop(&mut self) {
        if let Some(request_id) = self.request_id.take() {
            if let Ok(params) = serde_json::value::to_raw_value(&json!({"requestId": request_id})) {
                let _ =
                    self.connection
                        .send_notification(AgentNotification::ExtNotification(
                            ExtNotification::new("$/cancel_request", StdArc::from(params)),
                        ));
            }
        }
    }
}

async fn client_interaction<T: JsonRpcResponse>(
    request: agent_client_protocol::SentRequest<T>,
    connection: ConnectionTo<Client>,
) -> Result<T, Error> {
    let mut pending = ClientInteraction {
        connection,
        request_id: Some(request.id()),
    };
    let response = request.block_task().await;
    pending.request_id = None;
    response
}

/// Ask the client to decide one engine permission request, then hand the
/// decision back to the engine. Cancelling the session denies it.
pub(crate) fn answer_question(
    session_id: &str,
    id: engine_core::RequestId,
    question_req: &runtime::QuestionPromptRequest,
    driver: &Arc<crate::session_driver::SessionDriver>,
    cx_reply: ConnectionTo<Client>,
) -> futures::future::BoxFuture<'static, ()> {
    let payload = AcpAskUserQuestionRequestPayload {
        session_id: session_id.to_owned(),
        request_id: id,
        tool_call_id: format!("ask-{}", uuid_v4()),
        title: question_req.title.clone(),
        description: question_req
            .description
            .as_ref()
            .map(|text| text.as_str().to_owned()),
        description_format: question_req
            .description
            .as_ref()
            .map(|text| text.format_name().to_owned()),
        questions: question_req
            .fields
            .iter()
            .map(|field| AcpQuestionFieldPayload {
                id: field.id.clone(),
                prompt: field.prompt.clone(),
                kind: field.kind.as_str().to_string(),
                required: field.required,
                allow_custom_input: field.allow_custom_input,
                custom_input_hint: field.custom_input_hint.clone(),
                options: field
                    .options
                    .iter()
                    .map(|option| AcpQuestionOptionPayload {
                        label: option.label.clone(),
                        value: option.value.clone(),
                        description: option.description.clone(),
                        recommended: option.recommended,
                    })
                    .collect(),
            })
            .collect(),
    };
    let question = question_req.clone();
    let driver = Arc::clone(driver);
    async move {
        let outcome = match serde_json::value::to_raw_value(&payload) {
            Ok(raw) => {
                let answer = client_interaction(
                    cx_reply.send_request(ClientRequest::ExtMethodRequest(ExtRequest::new(
                        ACP_ASK_USER_QUESTION_METHOD,
                        StdArc::from(raw),
                    ))),
                    cx_reply,
                )
                .await;
                match answer {
                    Ok(resp) => serde_json::from_value::<AcpAskUserQuestionResponsePayload>(resp)
                        .map_err(|error| format!("deserialize: {error}"))
                        .map(|payload| {
                            payload
                                .answers
                                .into_iter()
                                .map(|answer| QuestionPromptAnswer {
                                    id: answer.id,
                                    value: answer.value,
                                    label: answer.label,
                                })
                                .collect::<Vec<_>>()
                        }),
                    Err(error) => Err(error.to_string()),
                }
            }
            Err(error) => Err(error.to_string()),
        };
        if driver.has_native_renderer()
            && outcome
                .as_ref()
                .is_ok_and(|answers| !question.accepts_answers(answers))
        {
            return;
        }
        if outcome.is_ok() || !driver.has_native_renderer() {
            let _ = driver.send(engine_core::EngineCommand::QuestionAnswer {
                id,
                answers: outcome,
            });
        }
    }
    .boxed()
}

pub(crate) fn answer_permission(
    session_id: &str,
    id: engine_core::RequestId,
    request: &PermissionRequest,
    driver: &Arc<crate::session_driver::SessionDriver>,
    cx: ConnectionTo<Client>,
) -> futures::future::BoxFuture<'static, ()> {
    let mut request =
        permission_request(session_id.to_string(), &request.tool_name, &request.input);
    request.tool_call.meta = Some(Map::from_iter([(
        "sudocode".into(),
        json!({"attention":{"requestId":id}}),
    )]));
    let driver = Arc::clone(driver);
    async move {
        let answer = client_interaction(cx.send_request(request), cx).await;
        let decision = match answer {
            Ok(response) => match map_permission_response(response) {
                Some(decision) => decision,
                None if driver.has_native_renderer() => return,
                None => PermissionPromptDecision::Deny {
                    reason: "Invalid ACP permission option".into(),
                },
            },
            _ if driver.has_native_renderer() => return,
            _ => PermissionPromptDecision::Deny {
                reason: "ACP permission request cancelled or failed".into(),
            },
        };
        let _ = driver.send(engine_core::EngineCommand::PermissionAnswer { id, decision });
    }
    .boxed()
}

#[inline]
fn is_session_observation(method: &str) -> bool {
    matches!(
        method,
        RUNTIME_STATUS_METHOD | crate::attention_control::METHOD | TASKS_METHOD
    )
}

/// Observe one engine without acquiring a turn listener or the session lock.
async fn read_session_observation(
    registry: Arc<SessionRegistry>,
    params: serde_json::Value,
    method: &str,
) -> Result<serde_json::Value, Error> {
    let request: SessionObservationRequest = serde_json::from_value(params)
        .map_err(|error| Error::invalid_params().data(error.to_string()))?;
    if method == TASKS_METHOD {
        let engine = registry
            .engine(&request.session_id)
            .ok_or_else(|| Error::invalid_params().data("Unknown session"))?;
        let snapshot = tokio::task::spawn_blocking(move || engine.task_snapshot())
            .await
            .map_err(|_| Error::internal_error())?
            .map_err(|_| Error::internal_error().data("Could not read session tasks"))?
            .ok_or_else(|| Error::invalid_params().data("Session is not persistent"))?;
        return Ok(json!({"sessionId":request.session_id,"snapshot":snapshot}));
    }
    let command: fn(u64) -> engine_core::EngineCommand =
        if method == crate::attention_control::METHOD {
            |request_id| engine_core::EngineCommand::Attention { request_id }
        } else {
            |request_id| engine_core::EngineCommand::RuntimeStatus { request_id }
        };
    let driver = registry
        .driver(&request.session_id)
        .ok_or_else(|| Error::invalid_params().data("Unknown session"))?;
    let mut status = driver
        .observation(command)
        .await
        .map_err(|error| Error::internal_error().data(error))?;
    if registry.native_control
        && matches!(command(0), engine_core::EngineCommand::RuntimeStatus { .. })
    {
        status["durableSessionId"] = serde_json::Value::String(driver.durable_session_id());
    }
    Ok(status)
}

fn direct_a2a_call(
    message: agent_client_protocol::UntypedMessage,
) -> Result<(String, &'static str, serde_json::Value), DirectToolError> {
    let (method, params) = message.into_parts();
    let serde_json::Value::Object(mut fields) = params else {
        return Err(DirectToolError::Refused(
            "expected named A2A parameters".into(),
        ));
    };
    let Some(serde_json::Value::String(session_id)) = fields.remove("sessionId") else {
        return Err(DirectToolError::Refused("expected a sessionId".into()));
    };
    // ACP owns the routing fields. Preserve the tool arguments exactly,
    // including the distinction between omitted and explicit delivery.
    fields.remove("_meta");
    let input = serde_json::Value::Object(fields);
    let name = if method == DIRECT_SEND_METHOD {
        tools::validate_direct_send(&input).map_err(DirectToolError::Refused)?;
        "send"
    } else {
        tools::validate_agent_list(&input).map_err(DirectToolError::Refused)?;
        "agent_list"
    };
    Ok((session_id, name, input))
}

/// A direct A2A failure on the wire, typed as `initialize` advertises with
/// `errorOutcomes: 1`. A refusal is invalid params whose outcome is
/// `not_submitted`: nothing ran, so the client may correct the request and
/// send it again. Anything after admission is an internal error whose outcome
/// is `unknown`: the message may have been sent, so the client must not resend
/// it blindly.
fn direct_a2a_error(error: &DirectToolError) -> Error {
    let typed = |outcome: &str| json!({ "directA2a": { "version": 1, "outcome": outcome } });
    match error {
        DirectToolError::Refused(reason) => Error::invalid_params().data(json!({
            "detail": reason,
            "sudocode": typed("not_submitted"),
        })),
        DirectToolError::Unknown(detail) => {
            let mut error = Error::internal_error().data(json!({
                "outcome": "unknown",
                "detail": detail,
                "sudocode": typed("unknown"),
            }));
            error.message = "The call may have run; its outcome is unknown".into();
            error
        }
    }
}

/// Run one of the session's own A2A tools for the client, outside any turn,
/// through the hooks and permission policy a model's call passes.
///
/// A direct call never waits behind a turn: a busy session is a definite
/// refusal before anything runs, so the caller never has to guess whether a
/// queued send went out after it stopped waiting.
async fn drive_direct_tool(
    registry: SharedSessionRegistry,
    session_id: String,
    name: &'static str,
    input: serde_json::Value,
    cx: ConnectionTo<Client>,
) -> Result<DirectA2aResponse, DirectToolError> {
    let refuse = |reason: &str| DirectToolError::Refused(reason.to_string());
    let admitted = registry
        .engine(&session_id)
        .ok_or_else(|| DirectToolError::Refused(format!("unknown sessionId: {session_id}")))?;
    let (admitted_epoch, is_paused) = admitted.tool_control();
    if is_paused {
        return Err(refuse("Tool execution is paused by the user"));
    }
    let Some(_lane) = registry.try_enter_lane(&session_id) else {
        return Err(refuse("The session is busy; nothing was sent"));
    };
    let unchanged = registry.engine(&session_id).is_some_and(|engine| {
        let (epoch, is_paused) = engine.tool_control();
        !is_paused && epoch == admitted_epoch && Arc::ptr_eq(&engine, &admitted)
    });
    if !unchanged {
        return Err(refuse(
            "Session control changed while the request was admitted",
        ));
    }
    let Some(driver) = registry.driver(&session_id) else {
        return Err(refuse("Unknown session"));
    };
    let (_listener, mut events) = driver.listen(cx.clone(), false);
    let reply = driver.direct_tool(name, input.to_string());
    tokio::pin!(reply);
    let value = loop {
        tokio::select! {
            biased;
            value = &mut reply => break value,
            event = events.recv() => match event {
                Some(_) => {}
                None => break Err(DirectToolError::Unknown(
                    "the engine session closed before replying".into(),
                )),
            },
        }
    };
    let value = value?;
    if let Some(reason) = value.get("refused").and_then(serde_json::Value::as_str) {
        return Err(refuse(reason));
    }
    serde_json::from_value(value).map_err(|e| DirectToolError::Unknown(e.to_string()))
}

/// Build an ACP `RequestPermissionRequest` from a runtime `PermissionRequest`.
fn permission_request(session_id: String, name: &str, input: &str) -> RequestPermissionRequest {
    let tool_call = ToolCallUpdate::new(
        format!("perm-{}", uuid_v4()),
        ToolCallUpdateFields::new()
            .title(name.to_owned())
            .status(ToolCallStatus::InProgress)
            .raw_input(serde_json::Value::String(input.to_owned())),
    );

    let options = vec![
        PermissionOption::new(
            PermissionOptionId::new("allow_once"),
            "Allow Once",
            PermissionOptionKind::AllowOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new("allow_always"),
            "Allow Always",
            PermissionOptionKind::AllowAlways,
        ),
        PermissionOption::new(
            PermissionOptionId::new("reject_once"),
            "Reject Once",
            PermissionOptionKind::RejectOnce,
        ),
        PermissionOption::new(
            PermissionOptionId::new("reject_always"),
            "Reject Always",
            PermissionOptionKind::RejectAlways,
        ),
    ];

    RequestPermissionRequest::new(session_id, tool_call, options)
}

/// Only the local executor verifies and consumes the proof. Never return it as
/// tool output or treat a generic permission decision as an executor receipt.
async fn review_vault_operation(
    session_id: &str,
    challenge: String,
    cx: ConnectionTo<Client>,
) -> Result<String, String> {
    let mut request = permission_request(session_id.to_owned(), "vault_use", "{}");
    request.options.retain(|o| {
        matches!(
            o.kind,
            PermissionOptionKind::AllowOnce | PermissionOptionKind::RejectOnce
        )
    });
    request.tool_call.meta = Some(Map::from_iter([(
        "sudocode".into(),
        json!({"vaultApproval":{"version":1,"challenge":challenge}}),
    )]));
    let response = cx
        .send_request(request)
        .block_task()
        .await
        .map_err(|_| "Vault approval unavailable")?;
    if !matches!(response.outcome, RequestPermissionOutcome::Selected(ref choice) if choice.option_id.0.as_ref() == "allow_once")
    {
        return Err("Vault approval declined".into());
    }
    response
        .meta
        .and_then(|m| {
            let proof = m.get("sudocode")?.get("vaultApproval")?;
            if proof.get("version")?.as_u64()? != 1 {
                return None;
            }
            proof
                .get("receipt")?
                .as_str()
                .filter(|s| !s.is_empty() && s.len() < 4096)
                .map(str::to_owned)
        })
        .ok_or_else(|| "Missing Vault approval".into())
}

/// Map an ACP permission response to a `PermissionPromptDecision`.
fn map_permission_response(
    response: RequestPermissionResponse,
) -> Option<PermissionPromptDecision> {
    match response.outcome {
        RequestPermissionOutcome::Selected(selected) => match selected.option_id.0.as_ref() {
            "allow_once" | "allow_always" => Some(PermissionPromptDecision::Allow),
            "reject_once" | "reject_always" => Some(PermissionPromptDecision::Deny {
                reason: format!("user selected: {}", selected.option_id.0),
            }),
            _ => None,
        },
        RequestPermissionOutcome::Cancelled => Some(PermissionPromptDecision::Deny {
            reason: "user cancelled permission prompt".into(),
        }),
        _ => None,
    }
}

/// Generate a pseudo-random UUID v4 string without pulling in the `uuid` crate.
fn uuid_v4() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{nanos:032x}")
}

// ---------------------------------------------------------------------------
// Shared handler chain
// ---------------------------------------------------------------------------

/// Run the ACP agent handler chain on an arbitrary transport.
///
/// This is the shared core used by both the stdio server and the WebSocket
/// server. The transport must implement `ConnectTo<Agent>` (e.g. `Stdio` or
/// `Lines`). Each ACP session wraps one [`SessionEngine`] (the seam) held in the
/// [`SessionRegistry`]. Each session owns one shared `EngineSession`; handlers
/// send commands and translate its events onto the ACP connection.
#[allow(clippy::too_many_lines)]
pub(crate) async fn run_acp_on_transport(
    config: &SdkAcpConfig,
    registry: SharedSessionRegistry,
    transport: impl ConnectTo<Agent>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut implementation = Implementation::new("scode", &config.agent_version);
    if let Some(revision) = config.git_sha.as_deref().filter(|sha| *sha != "unknown") {
        implementation = implementation.meta(Map::from_iter([(
            "sudocode".into(),
            json!({ "gitSha": revision }),
        )]));
    }
    let native_control = registry.native_control;
    let managed = registry.managed_root.is_some();
    let hosted = registry.hosted_factory.is_some() || native_control || managed;
    // Per connection: whether this client opted into sub-agent events at
    // `initialize`. Sessions it creates or loads get a sub-agent route.
    let subagent_events = Arc::new(AtomicBool::new(false));
    let peer_offers = Arc::new(PeerConnection::default());
    let _peer_transport = PeerTransportGuard(Arc::clone(&registry), Arc::clone(&peer_offers));
    let subagent_completions = Arc::new(AtomicBool::new(false));
    let task_completions = Arc::new(AtomicBool::new(false));
    let capabilities = Arc::new(Mutex::new(ConnectionCapabilities::default()));

    let ingress = Arc::clone(&capabilities);
    Agent
        .builder()
        .name("scode")
        // One input-ownership policy at ingress, before any handler can mutate
        // a native session. Standard ACP hosts pass through unchanged.
        .on_receive_dispatch(
            async move |dispatch: Dispatch, cx: ConnectionTo<Client>| {
                // Private initialization admits tasks v1 and hostManagedGoal v1
                // together, so tasks cannot be true before both have passed.
                if managed && matches!(&dispatch, Dispatch::Request(m, _) | Dispatch::Notification(m)
                    if !host_goal::permitted(m.method(), ConnectionCapabilities::snapshot(&ingress).session.tasks)) {
                    dispatch.respond_with_error(Error::invalid_params().data("private goal session requires host authorization"), cx)?;
                    return Ok(Handled::Yes);
                }
                let allowed = match &dispatch {
                    Dispatch::Request(message, _) | Dispatch::Notification(message) => matches!(
                        message.method(),
                        "initialize" | "session/list" | "session/cancel" | "session/close" | "session/prompt" | "_sudocode/session/input" | crate::recovery::METHOD
                    ) || is_session_observation(message.method()),
                    Dispatch::Response(..) => true,
                };
                if native_control && !allowed {
                    dispatch.respond_with_error(Error::invalid_params().data(
                        "This native session supports shared prompt input, answers, status, cancellation and close"
                    ), cx)?;
                    return Ok(Handled::Yes);
                }
                Ok(Handled::No { message: dispatch, retry: false })
            },
            on_receive_dispatch!(),
        )
        // --- initialize ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let capabilities = Arc::clone(&capabilities);
                let subagent_events = Arc::clone(&subagent_events);
                let subagent_completions = Arc::clone(&subagent_completions);
                let task_completions = Arc::clone(&task_completions);
                let peer_offers = Arc::clone(&peer_offers);
                async move |req: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            cx: ConnectionTo<Client>| {
                    if managed && ![host_goal::KEY, "tasks"].iter().all(|key|
                        subagent_completions::negotiated(req.client_capabilities.meta.as_ref(), key)
                    ) {
                        responder.respond_with_error(Error::invalid_params().data("hostManagedGoal and tasks v1 required"))?;
                        return Ok(());
                    }
                    let input = if hosted {
                        PeerInput::default()
                    } else {
                        match PeerInput::negotiate(req.client_capabilities.meta.as_ref()) {
                            Ok(input) => input,
                            Err(error) => {
                                responder.respond_with_error(error)?;
                                return Ok(());
                            }
                        }
                    };
                    if peer_offers
                        .input
                        .set(input)
                        .is_err_and(|requested| peer_offers.input.get() != Some(&requested))
                    {
                        responder.respond_with_error(Error::invalid_request())?;
                        return Ok(());
                    }
                    registry.bind_native(&cx);
                    let subagent_version =
                        subagent_events_version(req.client_capabilities.meta.as_ref()).filter(|_| !managed);
                    subagent_events.store(subagent_version.is_some(), Ordering::SeqCst);
                    let tasks = !hosted
                        && subagent_completions::negotiated(
                            req.client_capabilities.meta.as_ref(),
                            subagent_completions::TASK_META_KEY,
                        );
                    task_completions.store(tasks, Ordering::SeqCst);
                    let completion_version = tasks
                        || (!hosted
                            && subagent_completions::negotiated(
                                req.client_capabilities.meta.as_ref(),
                                subagent_completions::META_KEY,
                            ));
                    subagent_completions.store(completion_version, Ordering::SeqCst);
                    let mut meta = initialize_meta(subagent_version);
                    meta.get_mut("sudocode").unwrap()["sessionRecovery"] = json!({"version":1,"historyFormat":"sudocode-conversation-jsonl/1"});
                    let mut negotiate = |key: &str, supported: bool| {
                        let enabled = supported
                            && subagent_completions::negotiated(
                                req.client_capabilities.meta.as_ref(),
                                key,
                            );
                        if enabled {
                            meta.get_mut("sudocode").unwrap()[key] = json!({"version":1});
                        }
                        enabled
                    };
                    negotiate(host_goal::KEY, managed);
                    *capabilities
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        ConnectionCapabilities {
                            mcp: ManagedCapabilities {
                                tools: negotiate("managedMcp", !hosted),
                                context: negotiate("knowledgeContext", !hosted),
                                evidence: negotiate("managedMcpEvidence", !hosted),
                            },
                            session: SessionMethods {
                                tasks: negotiate("tasks", true),
                                // The native terminal owns settings and can replace the
                                // active transcript behind its stable control address.
                                cron: negotiate("sessionCron", !native_control && !managed),
                                memory: negotiate("memoryManagement", !native_control && !managed),
                            },
                            vault_approval: negotiate(
                                "vaultApproval",
                                !native_control && !managed && engine_host::vault_available(),
                            ),
                        };
                    // Hosted sessions have no client of their own to own peer
                    // input; their host already routes it.
                    let input = peer_offers.input.get().expect("initialized above");
                    if input.version >= 1 {
                        meta.get_mut("sudocode").unwrap()[PEER_INPUT_META_KEY] = json!(input);
                    }
                    if completion_version {
                        meta.get_mut("sudocode").unwrap()[if tasks {
                            subagent_completions::TASK_META_KEY
                        } else {
                            subagent_completions::META_KEY
                        }] = json!({"version": 1});
                    }
                    if hosted {
                        meta.get_mut("sudocode").unwrap()["sessionFork"] = json!(false);
                    }
                    if native_control {
                        let capabilities = meta.get_mut("sudocode").unwrap().as_object_mut().unwrap();
                        capabilities.retain(|name, _| matches!(name.as_str(),
                            "runtimeStatus" | "inputDelivery" | "sessionRecovery" | "tasks"
                        ));
                        capabilities.insert("nativeTerminalControl".into(),
                            json!({"version":1,"inputOwner":"shared","answers":"firstValid"}));
                    }
                    if managed {
                        meta.get_mut("sudocode").unwrap().as_object_mut().unwrap()
                            .retain(|key, _| matches!(key.as_str(), host_goal::KEY | "tasks"));
                    }
                    let resp = InitializeResponse::new(req.protocol_version)
                        .agent_info(implementation.clone())
                        .agent_capabilities(
                            AgentCapabilities::new()
                                .load_session(!native_control)
                                .mcp_capabilities(McpCapabilities::new().http(!native_control && !managed).sse(!native_control && !managed))
                                .prompt_capabilities(PromptCapabilities::new().image(!managed))
                                .session_capabilities(
                                    if managed {
                                        SessionCapabilities::new().close(SessionCloseCapabilities::new())
                                    } else {
                                        SessionCapabilities::new().close(SessionCloseCapabilities::new()).list(SessionListCapabilities::new())
                                    },
                                ),
                        )
                        .meta(meta);
                    responder.respond(resp)?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/new ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let config = config.clone();
                let subagent_events = Arc::clone(&subagent_events);
                let subagent_completions = Arc::clone(&subagent_completions);
                let task_completions = Arc::clone(&task_completions);
                let peer_offers = Arc::clone(&peer_offers);
                async move |req: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    if !host_goal::workspace(registry.managed_root.as_deref(), &req.cwd, !req.mcp_servers.is_empty(), req.meta.as_ref()) {
                        responder.respond_with_error(Error::invalid_params().data("expected private workspace"))?;
                        return Ok(());
                    }
                    let verify_node = wants_node_binding(req.meta.as_ref());
                    let host_context = match host_context_from_meta(req.meta.as_ref()) {
                        Ok(value) => value,
                        Err(error) => {
                            responder.respond_with_error(acp_error_to_sdk(&error))?;
                            return Ok(());
                        }
                    };
                    let prompt_overrides =
                        match system_prompt_overrides_from_meta(req.meta.as_ref()) {
                            Ok(v) => v,
                            Err(e) => {
                                responder.respond_with_error(acp_error_to_sdk(&e))?;
                                return Ok(());
                            }
                        };
                    let memory = match memory_mode_from_meta(req.meta.as_ref()) {
                        Ok(v) => v,
                        Err(e) => {
                            responder.respond_with_error(acp_error_to_sdk(&e))?;
                            return Ok(());
                        }
                    };
                    let fork_source = match fork_source_from_meta(req.meta.as_ref()) {
                        Ok(v) => v,
                        Err(e) => {
                            responder.respond_with_error(acp_error_to_sdk(&e))?;
                            return Ok(());
                        }
                    };
                    let registry = Arc::clone(&registry);
                    let config = config.clone();
                    let commands = if managed { &[] } else { session_ops::available_commands() };
                    let peer_offers = Arc::clone(&peer_offers);
                    let cx_notify = cx.clone();
                    let completions_enabled = subagent_completions.load(Ordering::SeqCst);
                    let tasks_enabled = task_completions.load(Ordering::SeqCst);
                    let subagent_events =
                        subagent_events.load(Ordering::SeqCst) || completions_enabled;
                    cx.spawn(async move {
                        let lease = registry.cwd_lease();
                        let build_registry = Arc::clone(&registry);
                        let result = tokio::task::spawn_blocking(move || {
                            if let Some(factory) = &build_registry.hosted_factory {
                                if fork_source.is_some() {
                                    return Err(AcpError::invalid_params(
                                        "fork requires a separate managed session",
                                    ));
                                }
                                let mcp_servers =
                                    acp_mcp_servers_to_scoped(&req.mcp_servers, &req.cwd);
                                let (engine, cwd) =
                                    factory.open(None, mcp_servers, prompt_overrides, memory)?;
                                let session_id = engine.session_handle().id;
                                return Ok((engine, session_id, cwd));
                            }
                            // Runtime construction: the engine resolves config /
                            // model / permission mode against the workspace-root
                            // scope, but the MCP servers + plugins it spawns
                            // inherit the process cwd, so it runs under the lease.
                            let lease_cwd = session_lease_cwd(&req.cwd);
                            let _cwd = lease.acquire(&lease_cwd).map_err(|e| {
                                AcpError::internal(format!("failed to enter cwd: {e}"))
                            })?;
                            let _scope = WorkspaceRootScope::enter(lease_cwd);
                            let mcp_servers = acp_mcp_servers_to_scoped(&req.mcp_servers, &req.cwd);
                            let (engine, cwd) = match fork_source {
                                Some(source) => session_ops::open_forked_session(
                                    &config,
                                    &source,
                                    &build_registry,
                                    &req.cwd,
                                    &mcp_servers,
                                    prompt_overrides,
                                    memory,
                                )?,
                                None => session_ops::build_new_session(
                                    &config,
                                    &req.cwd,
                                    &mcp_servers,
                                    prompt_overrides,
                                    memory,
                                )?,
                            };
                            if managed {
                                engine.open_managed_goal(true).map_err(AcpError::invalid_params)?;
                            }
                            let session_id = engine.session_handle().id;
                            Ok::<_, AcpError>((engine, session_id, cwd))
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));

                        match result {
                            Ok((engine, session_id, cwd)) => {
                                engine.require_host_context(host_context);
                                let completion = if completions_enabled {
                                    match registry.completion_route(
                                        &engine.session_snapshot(),
                                        &cwd,
                                        true,
                                    ) {
                                        Ok(route) => {
                                            route.set_task_protocol(tasks_enabled);
                                            Some(route)
                                        }
                                        Err(error) => {
                                            responder
                                                .respond_with_error(acp_error_to_sdk(&error))?;
                                            return Ok(());
                                        }
                                    }
                                } else {
                                    None
                                };
                                let storage_ref = match &completion {
                                    Some(route) => route
                                        .control_async(CompletionAction::Status)
                                        .await
                                        .ok()
                                        .and_then(|status| status.get("storageRef").cloned()),
                                    None => None,
                                };
                                let subagents =
                                    subagent_events.then(|| SessionSubagents::new(completion));
                                if let Some(route) = &subagents {
                                    if let Err(error) =
                                        route.set_connection(cx_notify.clone()).await
                                    {
                                        responder.respond_with_error(acp_error_to_sdk(&error))?;
                                        return Ok(());
                                    }
                                }
                                let mut sudocode = match register_client_session(
                                    &registry,
                                    &session_id,
                                    engine,
                                    cwd,
                                    subagents,
                                    verify_node,
                                )
                                .await
                                {
                                    Ok(meta) => meta,
                                    Err(error) => {
                                        responder.respond_with_error(acp_error_to_sdk(&error))?;
                                        return Ok(());
                                    }
                                };
                                if tasks_enabled {
                                    sudocode.insert("storageRef".into(), json!(storage_ref));
                                }
                                responder.respond(
                                    NewSessionResponse::new(session_id.clone()).meta(
                                        session_response_meta(&registry, &session_id, sudocode),
                                    ),
                                )?;
                                let _ = cx_notify.send_notification(
                                    available_commands_notification(&session_id, commands),
                                );
                                ensure_a2a_receiver(
                                    &registry,
                                    &cx_notify,
                                    &session_id,
                                    &peer_offers,
                                )
                                .await;
                            }
                            Err(e) => {
                                responder.respond_with_error(acp_error_to_sdk(&e))?;
                            }
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // A probe neither creates a session nor invokes the model.
        .on_receive_request(
            {
                let enabled = Arc::clone(&capabilities);
                async move |req: ProbeRequest,
                            responder: Responder<ProbeResponse>,
                            cx: ConnectionTo<Client>| {
                    if !ConnectionCapabilities::snapshot(&enabled).mcp.tools {
                        responder.respond_with_error(Error::method_not_found())?;
                        return Ok(());
                    }
                    cx.spawn(async move {
                        let result = runtime::managed_tools::probe(req.0).await;
                        responder.respond(ProbeResponse(result))?;
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/prompt (with permission-prompt bridging) ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let config = config.clone();
                let capabilities = Arc::clone(&capabilities);
                async move |req: PromptRequest,
                            responder: Responder<PromptResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    let config = config.clone();
                    let connection = cx.clone();
                    let negotiated = ConnectionCapabilities::snapshot(&capabilities);
                    cx.spawn(async move {
                        match drive_prompt(req, registry, config, connection, negotiated).await {
                            Ok((response, _)) => responder.respond(response)?,
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(&error))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/cancel (notification) ---
        .on_receive_notification(
            {
                let registry = Arc::clone(&registry);
                async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                    if let Some(driver) = registry.driver(&notif.session_id.to_string()) {
                        let _ = driver.send(engine_core::EngineCommand::Cancel);
                    }
                    Ok(())
                }
            },
            on_receive_notification!(),
        )
        // --- session/close ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |req: CloseSessionRequest,
                            responder: Responder<CloseSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    let sid = req.session_id.to_string();
                    cx.spawn(async move {
                        // Queue behind any in-flight turn on this session.
                        let _lane = registry.enter_lane(&sid).await;
                        let taken = registry.take(&sid);
                        let closed = tokio::task::spawn_blocking(move || {
                            if let Some((engine, started_at, driver, receiver)) = taken {
                                // Session-ended telemetry, then persist + drop.
                                let tracer = if native_control { None } else { engine.session_tracer() };
                                if let Some(tracer) = tracer {
                                    let usage = engine.usage_snapshot();
                                    let cumulative = usage.cumulative_usage();
                                    let duration_ms =
                                        u64::try_from(started_at.elapsed().as_millis())
                                            .unwrap_or(u64::MAX);
                                    tracer.record_usage(
                                        "session_summary".to_string(),
                                        cumulative.input_tokens,
                                        cumulative.output_tokens,
                                        cumulative.cache_creation_input_tokens,
                                        cumulative.cache_read_input_tokens,
                                    );
                                    tracer.record_session_ended(
                                        usage.turns(),
                                        u64::from(cumulative.input_tokens),
                                        u64::from(cumulative.output_tokens),
                                        duration_ms,
                                    );
                                }
                                drop(engine);
                                let driver_stopped = driver.shutdown();
                                let receiver_stopped =
                                    receiver.map_or(Ok(()), |receiver| receiver.stop_and_join());
                                if let Err(stage) = driver_stopped {
                                    return Err(AcpError::internal(format!(
                                        "session teardown timed out: {stage}"
                                    )));
                                }
                                receiver_stopped.map_err(AcpError::internal)?;
                            }
                            Ok(())
                        })
                        .await;
                        match closed {
                            Ok(Ok(())) => responder.respond(CloseSessionResponse::new())?,
                            Ok(Err(error)) => {
                                responder.respond_with_error(acp_error_to_sdk(&error))?;
                            }
                            Err(error) => responder.respond_with_error(
                                Error::internal_error().data(error.to_string()),
                            )?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/list ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |_req: ListSessionsRequest,
                            responder: Responder<ListSessionsResponse>,
                            _cx: ConnectionTo<Client>| {
                    let infos = registry
                        .list()
                        .into_iter()
                        .map(|(id, cwd)| SessionInfo::new(id, cwd))
                        .collect::<Vec<_>>();
                    responder.respond(ListSessionsResponse::new(infos))?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/setModel (unstable) ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |req: SetSessionModelRequest,
                            responder: Responder<SetSessionModelResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    let sid = req.session_id.to_string();
                    let model_id: String = req.model_id.0.to_string();
                    cx.spawn(async move {
                        let _lane = registry.enter_lane(&sid).await;
                        let _lifecycle = match registry.driver(&sid) {
                            Some(driver) => match driver.lifecycle(false).await {
                                Ok(guard) => Some(guard),
                                Err(error) => {
                                    responder.respond_with_error(acp_error_to_sdk(
                                        &AcpError::invalid_params(error),
                                    ))?;
                                    return Ok(());
                                }
                            },
                            None => None,
                        };
                        let session_cwd = registry.cwd(&sid);
                        let lease = registry.cwd_lease();
                        let Some(engine) = registry.engine(&sid) else {
                            responder.respond_with_error(acp_error_to_sdk(
                                &AcpError::invalid_params(format!("unknown sessionId: {sid}")),
                            ))?;
                            return Ok(());
                        };
                        let result = tokio::task::spawn_blocking(move || {
                            // The model switch rebuilds the session runtime
                            // (runtime construction — under the cwd lease).
                            let _scope = session_cwd.clone().map(WorkspaceRootScope::enter);
                            let _cwd = match session_cwd {
                                Some(cwd) => Some(lease.acquire(&cwd).map_err(|e| {
                                    AcpError::internal(format!("failed to enter session cwd: {e}"))
                                })?),
                                None => None,
                            };
                            EngineDelegate::set_model(&*engine, &model_id)
                                .map_err(AcpError::internal)
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));
                        match result {
                            Ok(_) => responder.respond(SetSessionModelResponse::new())?,
                            Err(e) => responder.respond_with_error(acp_error_to_sdk(&e))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/load ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let config = config.clone();
                let subagent_events = Arc::clone(&subagent_events);
                let subagent_completions = Arc::clone(&subagent_completions);
                let task_completions = Arc::clone(&task_completions);
                let peer_offers = Arc::clone(&peer_offers);
                async move |req: LoadSessionRequest,
                            responder: Responder<LoadSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    if !host_goal::workspace(registry.managed_root.as_deref(), &req.cwd, !req.mcp_servers.is_empty(), req.meta.as_ref()) {
                        responder.respond_with_error(Error::invalid_params().data("expected private workspace"))?;
                        return Ok(());
                    }
                    let verify_node = wants_node_binding(req.meta.as_ref());
                    let host_context = match host_context_from_meta(req.meta.as_ref()) {
                        Ok(value) => value,
                        Err(error) => {
                            responder.respond_with_error(acp_error_to_sdk(&error))?;
                            return Ok(());
                        }
                    };
                    let prompt_overrides =
                        match system_prompt_overrides_from_meta(req.meta.as_ref()) {
                            Ok(v) => v,
                            Err(e) => {
                                responder.respond_with_error(acp_error_to_sdk(&e))?;
                                return Ok(());
                            }
                        };
                    let memory = match memory_mode_from_meta(req.meta.as_ref()) {
                        Ok(v) => v,
                        Err(e) => {
                            responder.respond_with_error(acp_error_to_sdk(&e))?;
                            return Ok(());
                        }
                    };
                    let registry = Arc::clone(&registry);
                    let config = config.clone();
                    let commands = if managed { &[] } else { session_ops::available_commands() };
                    let peer_offers = Arc::clone(&peer_offers);
                    let cx_notify = cx.clone();
                    let sid = req.session_id.to_string();
                    let cwd = req.cwd;
                    let completions_enabled = subagent_completions.load(Ordering::SeqCst);
                    let tasks_enabled = task_completions.load(Ordering::SeqCst);
                    let subagent_events =
                        subagent_events.load(Ordering::SeqCst) || completions_enabled;
                    cx.spawn(async move {
                        let _lane = registry.enter_lane(&sid).await;
                        let _lifecycle = match registry.driver(&sid) {
                            Some(driver) => match driver.lifecycle(false).await {
                                Ok(guard) => Some(guard),
                                Err(error) => {
                                    responder.respond_with_error(acp_error_to_sdk(
                                        &AcpError::invalid_params(error),
                                    ))?;
                                    return Ok(());
                                }
                            },
                            None => None,
                        };
                        let lease = registry.cwd_lease();
                        let factory = registry.hosted_factory.clone();
                        let live = if completions_enabled {
                            registry.engine(&sid).zip(registry.cwd(&sid))
                        } else {
                            None
                        };
                        let load_registry = Arc::clone(&registry);
                        let load_sid = sid.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            if let Some((engine, live_cwd)) = live {
                                let cwd = engine_host::session::canonical_session_cwd(&cwd)
                                    .map_err(AcpError::invalid_params)?;
                                if live_cwd != cwd {
                                    return Err(AcpError::invalid_params("session cwd mismatch"));
                                }
                                // A live engine retains its prompt/memory snapshot and
                                // children. New settings apply on a true cold rebuild.
                                return Ok((engine, sid, cwd));
                            }
                            if let Some(factory) = factory {
                                let mcp_servers = acp_mcp_servers_to_scoped(&req.mcp_servers, &cwd);
                                let (engine, cwd) = factory.open(
                                    Some(&sid),
                                    mcp_servers,
                                    prompt_overrides,
                                    memory,
                                )?;
                                let session_id = engine.session_handle().id;
                                return Ok((engine, session_id, cwd));
                            }
                            let lease_cwd = session_lease_cwd(&cwd);
                            let _cwd = lease.acquire(&lease_cwd).map_err(|e| {
                                AcpError::internal(format!("failed to enter cwd: {e}"))
                            })?;
                            let _scope = WorkspaceRootScope::enter(lease_cwd);
                            let mcp_servers = acp_mcp_servers_to_scoped(&req.mcp_servers, &cwd);
                            if managed && load_registry.engine(&sid).is_some() {
                                return Err(AcpError::invalid_params("session already open"));
                            }
                            let (engine, cwd) = session_ops::open_loaded_session(
                                &config,
                                &load_registry,
                                &sid,
                                &cwd,
                                mcp_servers,
                                prompt_overrides,
                                memory,
                            )?;
                            if managed {
                                engine.open_managed_goal(false).map_err(AcpError::invalid_params)?;
                            }
                            let session_id = engine.session_handle().id;
                            Ok::<_, AcpError>((engine, session_id, cwd))
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));

                        match result {
                            Ok((engine, session_id, cwd)) => {
                                // A reload of a live session keeps its route, so
                                engine.require_host_context(host_context);
                                // background agents it already spawned still
                                // reach the client.
                                let completion = if completions_enabled {
                                    match registry.completion_route(
                                        &engine.session_snapshot(),
                                        &cwd,
                                        false,
                                    ) {
                                        Ok(route) => {
                                            route.set_task_protocol(tasks_enabled);
                                            Some(route)
                                        }
                                        Err(error) => {
                                            responder
                                                .respond_with_error(acp_error_to_sdk(&error))?;
                                            return Ok(());
                                        }
                                    }
                                } else {
                                    None
                                };
                                let (context, storage_ref) = match &completion {
                                    Some(route) => {
                                        match route.control_async(CompletionAction::Status).await {
                                            Ok(value) => (
                                                value
                                                    .get("contextRef")
                                                    .cloned()
                                                    .filter(|value| !value.is_null()),
                                                value.get("storageRef").cloned(),
                                            ),
                                            Err(error) => {
                                                responder.respond_with_error(acp_error_to_sdk(
                                                    &AcpError::internal(error),
                                                ))?;
                                                return Ok(());
                                            }
                                        }
                                    }
                                    None => (None, None),
                                };
                                let subagents = subagent_events.then(|| {
                                    registry
                                        .subagents(&session_id)
                                        .unwrap_or_else(|| SessionSubagents::new(completion))
                                });
                                if let Some(route) = &subagents {
                                    if let Err(error) =
                                        route.set_connection(cx_notify.clone()).await
                                    {
                                        responder.respond_with_error(acp_error_to_sdk(&error))?;
                                        return Ok(());
                                    }
                                }
                                let mut sudocode = match register_client_session(
                                    &registry,
                                    &session_id,
                                    engine,
                                    cwd,
                                    subagents,
                                    verify_node,
                                )
                                .await
                                {
                                    Ok(meta) => meta,
                                    Err(error) => {
                                        responder.respond_with_error(acp_error_to_sdk(&error))?;
                                        return Ok(());
                                    }
                                };
                                if completions_enabled {
                                    sudocode.insert("contextRef".into(), json!(context));
                                    sudocode.insert("storageRef".into(), json!(storage_ref));
                                }
                                responder.respond(LoadSessionResponse::new().meta(
                                    session_response_meta(&registry, &session_id, sudocode),
                                ))?;
                                let _ = cx_notify.send_notification(
                                    available_commands_notification(&session_id, commands),
                                );
                                ensure_a2a_receiver(
                                    &registry,
                                    &cx_notify,
                                    &session_id,
                                    &peer_offers,
                                )
                                .await;
                            }
                            Err(e) => {
                                session_ops::record_load_failure(&load_sid, &e);
                                responder.respond_with_error(acp_error_to_sdk(&e))?;
                            }
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- durable sub-agent journal replay (no engine construction) ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let enabled = Arc::clone(&subagent_completions);
                let task_enabled = Arc::clone(&task_completions);
                async move |req: ReplayRequest,
                            responder: Responder<ReplayResponse>,
                            cx: ConnectionTo<Client>| {
                    if !enabled.load(Ordering::SeqCst) || task_enabled.load(Ordering::SeqCst) {
                        responder.respond_with_error(Error::method_not_found())?;
                        return Ok(());
                    }
                    let registry = Arc::clone(&registry);
                    let sender = cx.clone();
                    cx.spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            let route =
                                registry.stored_completion_route(&req.session_id, &req.cwd)?;
                            let value = route
                                .control(CompletionAction::Replay {
                                    storage_ref: None,
                                    after: None,
                                    legacy: true,
                                })
                                .map_err(AcpError::internal)?;
                            let status: ReplayResponse = serde_json::from_value(value)
                                .map_err(|e| AcpError::internal(e.to_string()))?;
                            Ok((route, status))
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));
                        match result {
                            Ok((route, status)) => {
                                route.bind(sender).await.map_err(|message| {
                                    acp_error_to_sdk(&AcpError::internal(message))
                                })?;
                                responder.respond(status)?;
                            }
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(&error))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let enabled = Arc::clone(&task_completions);
                async move |req: TaskReplayRequest,
                            responder: Responder<TaskResponse>,
                            cx: ConnectionTo<Client>| {
                    if !enabled.load(Ordering::SeqCst) {
                        responder.respond_with_error(Error::method_not_found())?;
                        return Ok(());
                    }
                    let registry = Arc::clone(&registry);
                    let sender = cx.clone();
                    cx.spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            registry.task_control(
                                &req.session_id,
                                &req.cwd,
                                req.storage_ref.as_deref(),
                                TaskOperation::Replay(req.after_task_id),
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));
                        match result {
                            Ok((route, response)) => {
                                if let Some(route) = route {
                                    route.bind(sender).await.map_err(|message| {
                                        acp_error_to_sdk(&AcpError::internal(message))
                                    })?;
                                }
                                responder.respond(response)?;
                            }
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(&error))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let enabled = Arc::clone(&task_completions);
                async move |req: TaskSuppressRequest,
                            responder: Responder<TaskResponse>,
                            cx: ConnectionTo<Client>| {
                    if !enabled.load(Ordering::SeqCst) {
                        responder.respond_with_error(Error::method_not_found())?;
                        return Ok(());
                    }
                    let registry = Arc::clone(&registry);
                    let sender = cx.clone();
                    cx.spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            registry.task_control(
                                &req.session_id,
                                &req.cwd,
                                req.storage_ref.as_deref(),
                                TaskOperation::Suppress(req.origin_trace_id),
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));
                        match result {
                            Ok((route, response)) => {
                                if let Some(route) = route {
                                    route.bind(sender).await.map_err(|message| {
                                        acp_error_to_sdk(&AcpError::internal(message))
                                    })?;
                                }
                                responder.respond(response)?;
                            }
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(&error))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let enabled = Arc::clone(&task_completions);
                async move |req: TaskPurgeRequest,
                            responder: Responder<TaskResponse>,
                            cx: ConnectionTo<Client>| {
                    if !enabled.load(Ordering::SeqCst) {
                        responder.respond_with_error(Error::method_not_found())?;
                        return Ok(());
                    }
                    let registry = Arc::clone(&registry);
                    let sender = cx.clone();
                    cx.spawn(async move {
                        let result = tokio::task::spawn_blocking(move || {
                            registry.task_control(
                                &req.session_id,
                                &req.cwd,
                                req.storage_ref.as_deref(),
                                TaskOperation::Purge(req.cleanup_id),
                            )
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));
                        match result {
                            Ok((route, response)) => {
                                if let Some(route) = route {
                                    route.bind(sender).await.map_err(|message| {
                                        acp_error_to_sdk(&AcpError::internal(message))
                                    })?;
                                }
                                responder.respond(response)?;
                            }
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(&error))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let capabilities = Arc::clone(&capabilities);
                async move |req: MemoryRequest,
                            responder: Responder<MemoryResponse>,
                            cx: ConnectionTo<Client>| {
                    if !ConnectionCapabilities::snapshot(&capabilities)
                        .session
                        .memory
                    {
                        responder.respond_with_error(Error::invalid_request())?;
                        return Ok(());
                    }
                    let registry = Arc::clone(&registry);
                    cx.spawn(async move {
                        let Some(_lane) = registry.try_enter_lane(&req.session_id) else {
                            responder.respond_with_error(Error::invalid_request())?;
                            return Ok(());
                        };
                        let Some(driver) = registry.driver(&req.session_id) else {
                            responder.respond_with_error(Error::invalid_request())?;
                            return Ok(());
                        };
                        let Ok(_lifecycle) = driver.lifecycle(false).await else {
                            responder.respond_with_error(Error::invalid_request())?;
                            return Ok(());
                        };
                        let Some(engine) = registry.engine(&req.session_id) else {
                            responder.respond_with_error(Error::invalid_request())?;
                            return Ok(());
                        };
                        let result = tokio::task::spawn_blocking(move || {
                            engine.manage_memory(req.operation)
                        })
                        .await
                        .unwrap_or(runtime::memory::management::MemoryResult::Unavailable);
                        responder.respond(MemoryResponse { result })?;
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- session/setPermissionMode (custom extension) ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |req: SetPermissionModeRequest,
                            responder: Responder<SetPermissionModeResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    cx.spawn(async move {
                        let _lane = registry.enter_lane(&req.session_id).await;
                        let _lifecycle = match registry.driver(&req.session_id) {
                            Some(driver) => match driver.lifecycle(false).await {
                                Ok(guard) => Some(guard),
                                Err(error) => {
                                    responder.respond_with_error(acp_error_to_sdk(
                                        &AcpError::invalid_params(error),
                                    ))?;
                                    return Ok(());
                                }
                            },
                            None => None,
                        };
                        let Some(engine) = registry.engine(&req.session_id) else {
                            responder.respond_with_error(acp_error_to_sdk(
                                &AcpError::invalid_params(format!(
                                    "unknown sessionId: {}",
                                    req.session_id
                                )),
                            ))?;
                            return Ok(());
                        };
                        let result = tokio::task::spawn_blocking(move || {
                            let mode = match req.permission_mode.as_str() {
                                "read-only" => Ok(PermissionMode::ReadOnly),
                                "workspace-write" => Ok(PermissionMode::WorkspaceWrite),
                                "danger-full-access" => Ok(PermissionMode::DangerFullAccess),
                                "prompt" => Ok(PermissionMode::Prompt),
                                "allow" => Ok(PermissionMode::Allow),
                                other => Err(AcpError::invalid_params(format!(
                                    "unknown permission mode: {other}"
                                ))),
                            };
                            match mode {
                                Ok(m) => EngineDelegate::set_permission_mode(&*engine, m)
                                    .map_err(AcpError::internal),
                                Err(e) => Err(e),
                            }
                        })
                        .await
                        .unwrap_or_else(|e| Err(AcpError::internal(e.to_string())));
                        match result {
                            Ok(()) => responder.respond(SetPermissionModeResponse {})?,
                            Err(e) => responder.respond_with_error(acp_error_to_sdk(&e))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // Pause acknowledges only after the main lane and actual child/tool work drain.
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |req: PauseToolsRequest,
                            responder: Responder<PauseToolsResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    cx.spawn(async move {
                        let (engine, epoch) = match registry.pause_tools(&req.session_id) {
                            Ok(paused) => paused,
                            Err(error) => {
                                responder.respond_with_error(acp_error_to_sdk(&error))?;
                                return Ok(());
                            }
                        };
                        let duration = std::time::Duration::from_secs(30);
                        let drained = tokio::time::timeout(duration, async {
                            let _lane = registry.enter_lane(&req.session_id).await;
                            if !registry
                                .engine(&req.session_id)
                                .is_some_and(|current| Arc::ptr_eq(&current, &engine))
                            {
                                return Err(
                                    "Session closed or changed while tool operations were stopping"
                                        .to_string(),
                                );
                            }
                            let engine = Arc::clone(&engine);
                            tokio::task::spawn_blocking(move || {
                                engine.wait_tool_pause(epoch, duration)
                            })
                            .await
                            .map_err(|error| error.to_string())?
                        })
                        .await;
                        match drained {
                            Ok(Ok(())) => responder.respond(PauseToolsResponse {
                                pause_epoch: epoch,
                                is_quiescent: true,
                            })?,
                            Ok(Err(error)) => responder
                                .respond_with_error(acp_error_to_sdk(&AcpError::internal(error)))?,
                            Err(_) => {
                                responder
                                    .respond_with_error(acp_error_to_sdk(&AcpError::internal(
                                    "Tool operations are still stopping; control remains fenced",
                                )))?;
                            }
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |req: ResumeToolsRequest,
                            responder: Responder<ResumeToolsResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    cx.spawn(async move {
                        let _lane = registry.enter_lane(&req.session_id).await;
                        let Some(engine) = registry.engine(&req.session_id) else {
                            responder.respond_with_error(acp_error_to_sdk(
                                &AcpError::invalid_params("Unknown session"),
                            ))?;
                            return Ok(());
                        };
                        match engine.resume_tool_operations(req.pause_epoch) {
                            Ok(()) => {
                                if let Some(abort) = registry.abort_signal(&req.session_id) {
                                    abort.reset();
                                }
                                responder.respond(ResumeToolsResponse {})?;
                            }
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(
                                &AcpError::invalid_params(error),
                            ))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- _sudocode/session/peer_offer (peerInput version 3) ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                let peer_offers = Arc::clone(&peer_offers);
                async move |req: crate::peer_offer::PeerOfferRequest,
                            responder: Responder<crate::peer_offer::PeerOfferResponse>,
                            cx: ConnectionTo<Client>| {
                    let registry = Arc::clone(&registry);
                    let peer_offers = Arc::clone(&peer_offers);
                    cx.spawn(async move {
                        match serve_peer_offer(&registry, &peer_offers, req).await {
                            Ok(response) => responder.respond(response)?,
                            Err(error) => responder.respond_with_error(error)?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // --- _sudocode/agent/cancel (sub-agent events extension) ---
        .on_receive_request(
            {
                let registry = Arc::clone(&registry);
                async move |req: CancelSubagentRequest,
                            responder: Responder<CancelSubagentResponse>,
                            cx: ConnectionTo<Client>| {
                    let Some(_subagents) = registry.subagents(&req.session_id) else {
                        responder.respond_with_error(acp_error_to_sdk(
                            &AcpError::invalid_params(format!(
                                "session {} is unknown or did not opt into sub-agent events",
                                req.session_id
                            )),
                        ))?;
                        return Ok(());
                    };
                    let Some(driver) = registry.driver(&req.session_id) else {
                        responder.respond_with_error(acp_error_to_sdk(
                            &AcpError::invalid_params("Unknown session"),
                        ))?;
                        return Ok(());
                    };
                    cx.spawn(async move {
                        match driver.cancel_subagent(req.agent_id).await {
                            Ok(cancelled) => {
                                responder.respond(CancelSubagentResponse { cancelled })?;
                            }
                            Err(error) => responder.respond_with_error(acp_error_to_sdk(
                                &AcpError::invalid_params(error),
                            ))?,
                        }
                        Ok(())
                    })?;
                    Ok(())
                }
            },
            on_receive_request!(),
        )
        // Extensions share the existing dispatch to keep the SDK handler type bounded.
        .on_receive_dispatch(
            {
                let registry = Arc::clone(&registry);
                // A client that manages cron gets change notifications from
                // its first cron request on; one watcher per connection.
                let cron_watching = Arc::new(std::sync::atomic::AtomicBool::new(false));
                async move |dispatch: Dispatch, cx: ConnectionTo<Client>| match dispatch {
                    Dispatch::Request(message, responder) if managed && matches!(message.method(), host_goal::METHOD | TASKS_METHOD) => {
                        let registry = Arc::clone(&registry);
                        let (method, params) = message.into_parts();
                        cx.spawn(async move {
                            responder.respond_with_result(host_goal::control(&registry, params, method == TASKS_METHOD).await)?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder) if crate::recovery::RecoveryRequest::matches_method(message.method()) => {
                        let registry = Arc::clone(&registry);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            let (method, params) = message.into_parts();
                            let result = match crate::recovery::RecoveryRequest::parse_message(&method, &params) {
                                Ok(request) => recover_session(request, registry, connection).await.map_err(|error| acp_error_to_sdk(&error)),
                                Err(error) => Err(error),
                            };
                            responder.respond_with_result(result)?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder)
                        if is_session_observation(message.method())
                            && (message.method() != TASKS_METHOD || ConnectionCapabilities::snapshot(&capabilities).session.tasks) =>
                    {
                        let registry = Arc::clone(&registry);
                        let (method, params) = message.into_parts();
                        cx.spawn(async move {
                            responder.respond_with_result(
                                read_session_observation(registry, params, &method).await,
                            )?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder)
                        if crate::input_control::InputRequest::matches_method(message.method()) =>
                    {
                        let registry = Arc::clone(&registry);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            let (method, params) = message.into_parts();
                            let result = match crate::input_control::InputRequest::parse_message(
                                &method, &params,
                            ) {
                                Ok(request) => drive_input(request, registry, connection)
                                    .await
                                    .map_err(|error| acp_error_to_sdk(&error)),
                                Err(error) => Err(error),
                            };
                            responder.respond_with_result(result)?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder)
                        if crate::interaction_control::InteractionRequest::matches_method(
                            message.method(),
                        ) =>
                    {
                        let registry = Arc::clone(&registry);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            let (method, params) = message.into_parts();
                            let result = async {
                                let request =
                                    crate::interaction_control::InteractionRequest::parse_message(
                                        &method, &params,
                                    )?;
                                let driver =
                                    registry.driver(&request.session_id).ok_or_else(|| {
                                        acp_error_to_sdk(&AcpError::invalid_params(
                                            "Unknown session",
                                        ))
                                    })?;
                                driver
                                    .interactions(request.action, connection)
                                    .await
                                    .map_err(|error| acp_error_to_sdk(&AcpError::internal(error)))
                            }
                            .await;
                            responder.respond_with_result(result)?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder)
                        if message.method() == scheduled::METHOD
                            && ConnectionCapabilities::snapshot(&capabilities).session.cron =>
                    {
                        let registry = Arc::clone(&registry);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            let (_, params) = message.into_parts();
                            responder.respond_with_result(
                                scheduled::serve(registry, connection, params).await,
                            )?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder)
                        if crate::cron_control::matches(message.method())
                            && !hosted
                            && !ConnectionCapabilities::snapshot(&capabilities).session.cron =>
                    {
                        if !cron_watching.swap(true, std::sync::atomic::Ordering::SeqCst) {
                            let watcher = cx.clone();
                            cx.spawn(async move {
                                crate::cron_control::watch(watcher).await;
                                Ok(())
                            })?;
                        }
                        let (method, params) = message.into_parts();
                        responder
                            .respond_with_result(crate::cron_control::call(&method, params))?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Request(message, responder)
                        if matches!(
                            message.method(),
                            DIRECT_SEND_METHOD | DIRECT_AGENT_LIST_METHOD
                        ) =>
                    {
                        let registry = Arc::clone(&registry);
                        let connection = cx.clone();
                        cx.spawn(async move {
                            let result = match direct_a2a_call(message) {
                                Ok((session_id, name, input)) => {
                                    drive_direct_tool(registry, session_id, name, input, connection)
                                        .await
                                }
                                Err(error) => Err(error),
                            };
                            responder.respond_with_result(
                                result
                                    .and_then(|response| {
                                        serde_json::to_value(response)
                                            .map_err(|e| DirectToolError::Unknown(e.to_string()))
                                    })
                                    .map_err(|error| direct_a2a_error(&error)),
                            )?;
                            Ok(())
                        })?;
                        Ok(Handled::Yes)
                    }
                    message @ (Dispatch::Request(_, _) | Dispatch::Notification(_)) => {
                        message.respond_with_error(Error::method_not_found(), cx)?;
                        Ok(Handled::Yes)
                    }
                    Dispatch::Response(result, router) => {
                        // A cancelled turn drops its wire waiter. The SDK's default
                        // router treats a late reply to that waiter as a connection
                        // error; consume it without closing unrelated live turns.
                        let _ = router.respond_with_result(result);
                        Ok(Handled::Yes)
                    }
                }
            },
            on_receive_dispatch!(),
        )
        .connect_to(transport)
        // Erase the nested SDK handler type at the connection boundary so
        // transport callers do not instantiate the whole chain in their future.
        .boxed()
        .await?;

    Ok(())
}

/// Key the cwd lease by the canonical directory so that two sessions
/// naming the same directory differently (`./x` vs `/abs/x`, symlinks) share
/// one lease instead of serializing against each other. Falls back to the
/// path as given when it cannot be canonicalized (the delegate then rejects
/// the request with a proper `params.cwd` error).
fn session_lease_cwd(cwd: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf())
}

/// Map our `AcpError` to the SDK's `Error` type.
pub(crate) fn acp_error_to_sdk(e: &AcpError) -> Error {
    match e {
        AcpError::InvalidParams(msg) => {
            Error::invalid_params().data(serde_json::Value::String(msg.clone()))
        }
        AcpError::SessionNotFound(session_id) => {
            Error::resource_not_found(None).data(json!({ "sessionId": session_id }))
        }
        AcpError::Internal(message) | AcpError::Turn { message, .. } => {
            let mut error =
                Error::internal_error().data(serde_json::Value::String(message.clone()));
            // Clients display the RPC message as the terminal banner. Both
            // manual (Internal) and automatic (Turn) compaction failures need
            // the same guidance. Preserve the typed context-window decision;
            // other failures retain generic RPC text and full diagnostics.
            if message.contains(runtime::COMPACTION_FAILED)
                || matches!(
                    e,
                    AcpError::Turn {
                        context_window: true,
                        ..
                    }
                )
            {
                error.message = e.user_friendly_message();
            }
            error
        }
    }
}
