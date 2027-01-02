//! Core runtime primitives for the `scode` CLI and supporting crates.
//!
//! This crate owns session persistence, permission evaluation, prompt assembly,
//! MCP plumbing, tool-facing file operations, and the core conversation loop
//! that drives interactive and one-shot turns.

pub mod agent_color;
pub mod agent_description;
pub mod agent_mailbox;
pub mod agent_types;
pub mod attention;
pub mod background_tasks;
mod bash;
pub mod bash_validation;
mod bootstrap;
pub mod branch_lock;
mod compact;
pub mod compaction_scope;
pub mod config;
pub mod config_schema;
pub mod config_validate;
mod conversation;
pub mod coordinator_mode;
pub mod coordinator_notification;
pub mod cursor_fence;
pub mod custom_agents;
pub mod effort;
pub mod experiments;
pub mod external_a2a;
mod file_intent;
mod file_ops;
mod file_redirect;
mod file_tracker;
pub mod fs_backend;
mod git_context;
pub mod green_contract;
mod hooks;
pub mod image_input;
pub mod image_registry;
mod json;
mod kernel_context;
mod lane_events;
pub mod lsp_client;
pub mod mailbox;
pub mod managed_dispatch;
pub mod managed_mcp;
pub mod managed_tools;
mod mcp;
mod mcp_client;
mod mcp_connection;
mod mcp_http;
pub mod mcp_lifecycle_hardened;
mod mcp_ndjson_transport;
mod mcp_remote;
pub mod mcp_server;
mod mcp_server_manager;
mod mcp_sse;
mod mcp_stdio;
mod mcp_stdio_rpc;
pub mod mcp_tool_bridge;
mod mcp_ws;
pub mod memory;
pub mod model_capabilities;
mod model_defaults;
pub mod model_discovery;
pub mod nexus_mailbox;
mod oauth;
pub mod permission_enforcer;
mod permissions;
pub mod plugin_lifecycle;
mod policy_engine;
mod prompt;
pub mod recovery_recipes;
mod remote;
pub mod response_archive;
pub mod runtime_status;
pub mod sandbox;
pub mod send_outbox;
mod session;
mod session_backup;
mod session_cleanup;
pub mod session_control;
pub mod session_history;
pub mod session_interactions;
mod session_snapshot;
pub mod session_tasks;
pub use goal;
pub mod session_writer;
pub mod test_support;
pub mod turn_input;
pub mod verification_watcher;
pub use session::history;
pub use session_control::SessionStore;
pub mod cron_registry;
pub mod cron_schedule;
pub mod cron_scheduler;
pub mod cron_service;
pub mod plan_store;
pub mod session_cron;
pub mod spawn_task;
mod sse;
pub mod stale_base;
pub mod stale_branch;
pub mod subagent_completion;
pub mod subagent_events;
pub mod summary_compression;
pub mod task_packet;
mod time;
pub mod tips;
pub mod todo_store;
pub mod tool_concurrency;
pub mod tool_names;
#[cfg(test)]
mod trust_resolver;
mod usage;
pub mod user_paths;
pub mod worker_boot;
pub mod workspace_root;
pub mod zone_context;

pub use bash::{
    clear_bash_progress_callback, execute_bash, execute_bash_with_abort,
    execute_bash_with_progress, execute_bash_with_tasks, launch_background_command,
    set_bash_progress_callback, shell_command_in, shell_process_group, BashCommandInput,
    BashCommandOutput, BashProgress, BashProgressCallback, ShellStatus,
    DEFAULT_TOOL_SUBPROCESS_TIMEOUT_MS,
};
pub use bootstrap::{BootstrapPhase, BootstrapPlan};
pub use branch_lock::{detect_branch_lock_collisions, BranchLockCollision, BranchLockIntent};
pub use compact::{
    autocompact_buffer_tokens, compact_session, compact_session_sync,
    compact_session_sync_after_llm_failure, estimate_block_tokens, estimate_image_tokens,
    estimate_session_tokens, format_compact_summary, get_compact_continuation_message,
    render_todo_continuity_block, should_compact, CompactionConfig, CompactionError,
    CompactionOutcome, CompactionReport, CompactionResult, CompactionSummarySource, ContextBudget,
    AUTOCOMPACT_BUFFER_TOKENS, COMPACTION_FAILED, COMPACT_MAX_OUTPUT_TOKENS,
};
pub use config::{
    default_config_home, is_auto_model, load_plugin_mcp_servers, ConfigEntry, ConfigError,
    ConfigLoader, ConfigMigration, ConfigScope, ConfigSource, McpConfigCollection,
    McpManagedProxyServerConfig, McpOAuthConfig, McpRemoteServerConfig, McpSdkServerConfig,
    McpServerConfig, McpStdioServerConfig, McpTransport, McpWebSocketServerConfig, MigrationScope,
    ModelConfigEntry, ModelProviderMapping, OAuthConfig, ProviderConnectionConfig,
    ProviderFallbackConfig, ResolvedPermissionMode, RuntimeConfig, RuntimeFeatureConfig,
    RuntimeHookConfig, RuntimePermissionRuleConfig, RuntimePluginConfig, ScopedMcpServerConfig,
    SudoCodeConfig, WebSearchConfig, PERMISSION_MODE_ACCEPTED, PERMISSION_MODE_OPTIONS,
    SAMPLE_SUDOCODE_JSON, SUDOCODE_SETTINGS_SCHEMA_NAME,
};
pub use config_schema::{
    resolve_input_kind, ConfigInputKind, FieldSchema, FieldType, SETTINGS_SCHEMA, SUDOCODE_SCHEMA,
};
pub use config_validate::{
    check_unsupported_format, format_diagnostics, validate_config_file, ConfigDiagnostic,
    DiagnosticKind, ValidationResult,
};
pub use conversation::{
    auto_compact_threshold_for_model, ApiClient, ApiRequest, AssistantEvent, AssistantEventStream,
    AutoCompactionEvent, CompactionMethod, CompactionProgress, CompactionStatus, CompactionTrigger,
    ConversationRuntime, HookProgressSink, ProgressSink, PromptCacheEvent, RetryEvent, RetrySink,
    RuntimeError, RuntimeObserver, StaticToolExecutor, TextCompletion, TextCompletionOptions,
    ToolDispatchContext, ToolError, ToolExecutor, ToolProgressEvent, TurnSummary,
    FORK_BOILERPLATE_TAG,
};
pub use file_intent::{detect_file_intent, FileIntent, FileOpKind, UserRequestIntent};
pub use file_ops::{
    edit_file, edit_file_with_intent, glob_search, grep_search, grep_search_with_abort, read_file,
    write_file, write_file_with_intent, EditFileOutput, FileOpResult, GlobSearchOutput,
    GrepSearchInput, GrepSearchOutput, ReadFileOutput, StructuredPatchHunk, TextFilePayload,
    WriteFileOutput,
};
pub use file_redirect::{get_drafts_dir, is_in_drafts, redirect_to_drafts, DRAFTS_DIR_NAME};
pub use file_tracker::{CleanupResult, CleanupStrategy, FileOp, TurnFileTracker};
pub use fs_backend::ManagedRoot;
pub use fs_backend::{
    host_fs, host_fs_arc, vfs_path_for_host_path, FsBackend, FsDirEntry, FsMetadata,
    KernelFsAccess, KernelFsBackend, NexusVfsFsBackend, StdFsBackend,
};
pub use git_context::{GitCommitEntry, GitContext};
pub use hooks::{
    HookAbortSignal, HookEvent, HookProgressEvent, HookProgressReporter, HookRunResult, HookRunner,
};
pub use image_registry::{ImageRegistry, RegisteredImage};
pub use kernel_context::agent_operation_context;
pub use lane_events::{
    compute_event_fingerprint, dedupe_superseded_commit_events, dedupe_terminal_events,
    is_terminal_event, BlockedSubphase, EventProvenance, LaneCommitProvenance, LaneEvent,
    LaneEventBlocker, LaneEventBuilder, LaneEventMetadata, LaneEventName, LaneEventStatus,
    LaneFailureClass, LaneOwnership, SessionIdentity, ShipMergeMethod, ShipProvenance,
    WatcherAction,
};
pub use mcp::{
    mcp_server_signature, mcp_tool_name, mcp_tool_prefix, normalize_name_for_mcp,
    scoped_mcp_config_hash, unwrap_ccr_proxy_url,
};
pub use mcp_client::{
    McpClientAuth, McpClientBootstrap, McpClientTransport, McpManagedProxyTransport,
    McpRemoteTransport, McpSdkTransport, McpStdioTransport,
};
pub use mcp_connection::McpConnection;
pub use mcp_lifecycle_hardened::{
    McpDegradedReport, McpErrorSurface, McpFailedServer, McpLifecyclePhase, McpLifecycleState,
    McpLifecycleValidator, McpPhaseResult,
};
pub use mcp_server::{McpServer, McpServerSpec, ToolCallHandler, MCP_SERVER_PROTOCOL_VERSION};
pub use mcp_server_manager::{
    clear_mcp_progress_callback, set_mcp_progress_callback, JsonRpcError, JsonRpcId,
    JsonRpcRequest, JsonRpcResponse, ManagedMcpTool, McpDiscoveryFailure, McpGetPromptParams,
    McpGetPromptResult, McpInitializeClientInfo, McpInitializeParams, McpInitializeResult,
    McpInitializeServerInfo, McpListPromptsParams, McpListPromptsResult, McpListResourcesParams,
    McpListResourcesResult, McpListToolsParams, McpListToolsResult, McpProgressCallback,
    McpProgressNotification, McpPrompt, McpPromptArgument, McpPromptContent, McpPromptMessage,
    McpReadResourceParams, McpReadResourceResult, McpResource, McpResourceContents,
    McpServerManager, McpServerManagerError, McpTool, McpToolCallContent, McpToolCallParams,
    McpToolCallResult, McpToolDiscoveryReport, PendingMcpToolCall, UnsupportedMcpServer,
};
pub use mcp_stdio::{spawn_mcp_stdio_process, McpStdioProcess};
pub use model_defaults::{claude_defaults, pricing_for_model, ClaudeDefaults, ModelPricing};
pub use oauth::{
    clear_oauth_credentials, clear_oauth_credentials_from_keyring, clear_oauth_credentials_with,
    code_challenge_s256, credentials_path, generate_pkce_pair, generate_state,
    load_oauth_credentials, load_oauth_credentials_with, loopback_redirect_uri,
    parse_oauth_callback_query, parse_oauth_callback_request_target, save_oauth_credentials,
    save_oauth_credentials_with, OAuthAuthorizationRequest, OAuthCallbackParams,
    OAuthRefreshRequest, OAuthTokenExchangeRequest, OAuthTokenSet, PkceChallengeMethod,
    PkceCodePair,
};
pub use permissions::{
    PermissionContext, PermissionMode, PermissionOutcome, PermissionOverride, PermissionPolicy,
    PermissionPromptDecision, PermissionPromptOrigin, PermissionPromptSink, PermissionPrompter,
    PermissionRequest, PromptQueue, PromptReply, PromptText, QuestionField, QuestionKind,
    QuestionOption, QuestionPresentation, QuestionPromptAnswer, QuestionPromptRequest,
    QuestionPrompter, ToolDenials,
};
pub use plugin_lifecycle::{
    DegradedMode, DiscoveryResult, PluginHealthcheck, PluginLifecycle, PluginLifecycleEvent,
    PluginState, ResourceInfo, ServerHealth, ServerStatus, ToolInfo,
};
pub use policy_engine::{
    evaluate, DiffScope, GreenLevel, LaneBlocker, LaneContext, PolicyAction, PolicyCondition,
    PolicyEngine, PolicyRule, ReconcileReason, ReviewStatus,
};
pub use prompt::{
    load_system_prompt, load_system_prompt_for_agent, load_system_prompt_for_agent_with,
    load_system_prompt_with, load_system_prompt_with_fs_and_memory, load_system_prompt_with_memory,
    prepend_bullets, ContextFile, ProjectContext, PromptBuildError, SessionPromptSnapshot,
    SystemPrompt, SystemPromptBuilder, SystemPromptOverrides, NEXUS_FILESYSTEM_PLATFORM,
    SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
};
pub use recovery_recipes::{
    attempt_recovery, recipe_for, EscalationPolicy, FailureScenario, RecoveryContext,
    RecoveryEvent, RecoveryRecipe, RecoveryResult, RecoveryStep,
};
pub use remote::{
    inherited_upstream_proxy_env, no_proxy_list, read_token, read_token_with,
    upstream_proxy_ws_url, RemoteSessionContext, UpstreamProxyBootstrap, UpstreamProxyState,
    DEFAULT_REMOTE_BASE_URL, DEFAULT_SESSION_TOKEN_PATH, DEFAULT_SYSTEM_CA_BUNDLE, NO_PROXY_HOSTS,
    UPSTREAM_PROXY_ENV_KEYS,
};
pub use sandbox::{
    build_linux_sandbox_command, detect_container_environment, detect_container_environment_from,
    resolve_sandbox_status, resolve_sandbox_status_for_request, ContainerEnvironment,
    FilesystemIsolationMode, LinuxSandboxCommand, SandboxConfig, SandboxDetectionInputs,
    SandboxRequest, SandboxStatus,
};
pub use session::{
    model_tool_history, ContentBlock, ConversationMessage, HostedSessionIdentity,
    MaintenanceUsageReceipt, MessageRole, SearchPages, Session, SessionCompaction, SessionError,
    SessionFork, SessionMode, SessionPromptEntry, SessionSnapshotReader,
};
pub use sse::{IncrementalSseParser, SseEvent};
pub use stale_base::{
    check_base_commit, format_stale_base_warning, read_sudocode_base_file,
    read_sudocode_base_file_with, resolve_expected_base, BaseCommitSource, BaseCommitState,
};
pub use stale_branch::{
    apply_policy, check_freshness, BranchFreshness, StaleBranchAction, StaleBranchEvent,
    StaleBranchPolicy,
};
pub use subagent_events::{
    SubagentEvent, SubagentIdentity, SubagentLifecycle, SubagentPhase, SubagentScope, SubagentSink,
    SubagentStreamRef, SubagentUpdate,
};
pub use task_packet::{validate_packet, TaskPacket, TaskPacketValidationError, ValidatedPacket};
pub use time::today_local;
pub use todo_store::{todo_store_path, Todo, TodoStatus, TodoStore};
#[cfg(test)]
pub use trust_resolver::{TrustConfig, TrustDecision, TrustEvent, TrustPolicy, TrustResolver};
pub use usage::{
    format_usd, parse_usage_cost_currency, TokenUsage, UsageCostCurrency, UsageCostEstimate,
    UsageTracker,
};
pub use worker_boot::{
    Worker, WorkerEvent, WorkerEventKind, WorkerEventPayload, WorkerFailure, WorkerFailureKind,
    WorkerPromptTarget, WorkerReadySnapshot, WorkerRegistry, WorkerStatus, WorkerTrustResolution,
};
pub use workspace_root::{
    current_workspace_root, current_workspace_root_or_default, scoped_workspace_root,
    WorkspaceRootHandoff, WorkspaceRootScope,
};

#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
