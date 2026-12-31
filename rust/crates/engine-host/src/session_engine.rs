//! The one live session's engine, below the seam.
//!
//! `SessionEngine` is the `engine_core::EngineDelegate` (turns) **and**
//! `SessionLifecycle` (non-turn ops: model/auth/permission switch, reset,
//! resume, fork, compaction, reads) impl for a single live session. It owns the
//! session's build → run-turn (+ auto-compact) → model-switch → persist
//! lifecycle and returns the seam's neutral report data — nothing renders here.
//! `AcpCliSession` is the per-session state it locks; `ModelSwitchReport` is the
//! report DATA a model switch returns (each renderer formats it its own way).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use engine_core::AuthMode;
use plugins::PluginLoadOutcome;
use runtime::{
    estimate_block_tokens, estimate_session_tokens, ApiClient, CompactionConfig, CompactionError,
    PermissionMode, RuntimeError, SystemPrompt,
};
use serde_json::{Map, Value};

use crate::config::{
    default_model, default_permission_mode, load_sudocode_config_for_current_dir,
    load_sudocode_config_for_cwd, require_sudocode_config_for_cwd, resolve_auth_mode,
    resolve_model_alias_with_config, resolve_model_switch_auth_mode, AllowedToolSet,
};
use crate::context_usage::{
    collect_context_occupancy, collect_context_usage, ContextOccupancy, ContextUsage,
};
use crate::runtime_build::{build_engine_runtime_with_denylist, BuiltRuntime, RuntimeConfig};
use crate::session::{
    canonical_session_cwd, context_overflow_user_message, create_managed_session_handle_for,
    load_session_reference, new_cli_session_for, SessionHandle,
};

fn session_effort(session: &AcpCliSession) -> (Option<String>, Option<String>) {
    let preference = session
        .runtime
        .api_client()
        .reasoning_effort()
        .map(str::to_string);
    let effective = runtime::effort::claude_effort(
        session
            .runtime
            .api_client()
            .wire_model_id()
            .unwrap_or_default(),
        preference.as_deref(),
    )
    .map(str::to_string);
    (preference, effective)
}

/// Resolve which model a session runs on, for a new session and a resumed one
/// alike — the Claude Code rule, where the config is the single source of
/// truth for the model.
///
/// - A `--model` that names a model always wins (`model_flag_raw` is `Some`);
///   `flag_model` is that flag, already alias-resolved by the caller.
/// - Otherwise the session runs [`default_model`], looked up now in this
///   session's workspace, so changing the configured model applies to the next
///   session and to resumed ones. `--model auto` names no model and arrives
///   here as no flag.
///
/// The persisted transcript's `session.model` is deliberately NOT consulted: it
/// is only a descriptive record of the model the transcript last ran on (shown
/// in the resume list / `/status`), never the selector. `/model` switches within
/// a session are runtime-only and do not survive resume. Auto-compaction sizes
/// the context window from the runtime's active model (this same config SSOT),
/// so it stays correct regardless of what the transcript records.
fn session_model(model_flag_raw: Option<&str>, flag_model: &str) -> String {
    match model_flag_raw {
        Some(_) => flag_model.to_string(),
        None => default_model(),
    }
}

// === moved from rusty-sudocode-cli/src/main.rs (CORE cluster extraction) ===

pub struct AcpCliSession {
    pub cwd: PathBuf,
    /// What this session's engine is hosted ON: its filesystem (a kernel of
    /// its own), its config root, its identity.
    ///
    /// Built once, at session start, and reused by every rebuild. Re-deriving
    /// it per rebuild would boot a second kernel for the same session — a
    /// second mount table and a second metastore — so a `/model` switch could
    /// silently change what the session can reach.
    pub host: crate::HostContext,
    pub handle: SessionHandle,
    pub runtime: BuiltRuntime,
    pub abort_signal: runtime::HookAbortSignal,
    /// Session start time for duration tracking.
    pub started_at: Instant,
    /// per-session injected MCP servers (from session/new or session/load),
    /// reused when the runtime is rebuilt (e.g. model switch) so they
    /// survive across the session's lifetime.
    pub session_mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
    /// Caller-supplied system-prompt adjustments (`_meta.sudocode.systemPrompt`
    /// / `appendSystemPrompt` on session/new or session/load). Kept on the
    /// session so a runtime rebuild (model switch) re-applies them.
    pub prompt_overrides: runtime::SystemPromptOverrides,
    /// Whether THIS session uses memory (`_meta.sudocode.memory` on
    /// session/new or session/load). One process serves many sessions, so
    /// the mode lives here rather than anywhere process-wide; kept on the
    /// session for the same reason as `prompt_overrides` — a runtime rebuild
    /// (model switch, compaction, fork) must re-apply it.
    pub memory: runtime::memory::MemoryMode,
}

impl AcpCliSession {
    /// Assemble the runtime after a host has selected its resources and transcript.
    /// New-session persistence and resume policy remain with the caller; every
    /// host retains exactly the resources used to build its runtime.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn assemble(
        host: crate::HostContext,
        handle: SessionHandle,
        session: runtime::Session,
        config: RuntimeConfig,
        mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        abort_signal: runtime::HookAbortSignal,
        disallowed_tools: Option<AllowedToolSet>,
        reasoning_effort: Option<String>,
    ) -> Result<Self, String> {
        let memory = config.memory;
        let runtime = build_engine_runtime_with_denylist(
            &host,
            session,
            &handle.id,
            config,
            &mcp_servers,
            abort_signal.clone(),
            reasoning_effort,
            disallowed_tools,
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            cwd: host.shell_root.clone(),
            host,
            handle,
            runtime,
            abort_signal,
            started_at: Instant::now(),
            session_mcp_servers: mcp_servers,
            prompt_overrides,
            memory,
        })
    }
}

/// The CLI's implementation of the seam's [`engine_core::EngineDelegate`] — one
/// live session's runtime, driven the same way for every renderer (the REPL via
/// `EngineSession`, ACP over stdio/ws). It owns one session's build →
/// run-turn (+ auto-compact) → model-switch → persist lifecycle, single-session,
/// returning the seam's neutral `TurnComplete`. Every renderer shares this one
/// core — nothing renders here.
///
/// The active model is the model the runtime was built with from the config
/// SSOT (see [`session_model`] and `ConversationRuntime`'s
/// `running_model`); `session.model` is only a descriptive record.
/// Outcome of a model switch, returned by [`SessionEngine::set_model_impl`] so
/// each seam consumer formats it its own way: the REPL renders a
/// `format_model_switch_report` / `format_model_report`; the pump/ACP path takes
/// `(resolved, available)`. Report DATA only — no formatting crosses the seam.
pub struct ModelSwitchReport {
    /// The model in effect before the switch.
    pub previous: String,
    /// The resolved target model (equal to `previous` when it was a no-op).
    pub resolved: String,
    /// Session message count at switch time (for the report lines).
    pub message_count: usize,
    /// Usage turns at switch time (for the no-op "current model" report).
    pub turns: u32,
    /// `false` when the target equalled the current model — no rebuild happened.
    pub changed: bool,
    /// Config keys ∪ discovery, current model pinned first (for `ModelChanged`).
    pub available: Vec<String>,
}

/// Report DATA from a cancellable `/compact` ([`SessionEngine::compact_cancellable`],
/// the ACP path). The renderer formats it (e.g. `format_acp_compact_report`);
/// no formatting crosses the seam.
pub struct CompactionOutcome {
    /// `true` when a `session/cancel` aborted the compaction mid-round-trip (or
    /// landed before commit): message history in memory and on disk is unchanged.
    pub cancelled: bool,
    /// Estimated session tokens before compaction.
    pub before_tokens: usize,
    /// Estimated session tokens after (equal to `before_tokens` when skipped).
    pub after_tokens: usize,
    /// Messages removed (0 when skipped or cancelled).
    pub removed: usize,
    /// Messages kept.
    pub kept: usize,
    /// `Some((method, summary_source))` when a validated candidate was installed;
    /// `None` when skipped or cancelled — matching the `method` argument shape
    /// of `commands::reports::format_acp_compact_report`.
    pub method: Option<(runtime::CompactionMethod, runtime::CompactionSummarySource)>,
    /// Final history/budget result for this run, including skips and cancellation.
    pub report: Option<runtime::CompactionReport>,
}

struct SessionSource {
    identity: runtime::runtime_status::RuntimeIdentity,
    reader: Option<std::sync::Arc<runtime::SessionSnapshotReader>>,
}

impl SessionSource {
    fn new(session: &AcpCliSession) -> Self {
        Self {
            identity: runtime::runtime_status::RuntimeIdentity {
                session_id: Some(session.handle.id.clone()),
                os_pid: Some(std::process::id()),
            },
            reader: session
                .runtime
                .session()
                .snapshot_reader()
                .map(std::sync::Arc::new),
        }
    }
}

pub struct SessionEngine {
    interaction_journal:
        std::sync::Mutex<Option<std::sync::Arc<runtime::session_interactions::InteractionJournal>>>,
    agent_directory: std::sync::RwLock<runtime::attention::AgentDirectoryReader>,
    /// Observation metadata stays readable while a turn owns the model mutex.
    /// The session handle remains its writer, through `rebuild_locked` below.
    runtime_identity: std::sync::Arc<std::sync::RwLock<SessionSource>>,
    runtime_observation:
        Option<std::sync::Arc<dyn runtime::runtime_status::RuntimeObservationHost>>,
    host_context_required: std::sync::atomic::AtomicBool,
    background_tasks: runtime::background_tasks::BackgroundTasks,
    /// A cancellation endpoint that stays accessible while compaction holds
    /// the session mutex for its model request and receipt finalization.
    compaction_abort_signal: runtime::HookAbortSignal,
    turn_inputs: runtime::turn_input::TurnInputInbox,
    session: std::sync::Mutex<AcpCliSession>,
    /// The session's blocking runtime for turn work. `Option` so `Drop` can take
    /// it and `shutdown_background()` it: the seam pump owns this delegate and
    /// drops it from inside its own async context (`rt.block_on(drive)`), and a
    /// plain `Runtime` drop there panics ("cannot drop a runtime in an async
    /// context"). `shutdown_background` tears down without blocking.
    tokio_runtime: Option<tokio::runtime::Runtime>,
    allowed_tools: Option<AllowedToolSet>,
    disallowed_tools: std::sync::Mutex<Option<AllowedToolSet>>,
    /// Effective permission mode — the engine's SSOT (the renderer no longer
    /// keeps a copy). Resolved once at build from the CLI override / default;
    /// `/permissions` mutates it in place and every runtime rebuild reads it.
    permission_mode: std::sync::Mutex<PermissionMode>,
    /// Session override; a model switch keeps the user's effort preference.
    reasoning_effort: std::sync::Mutex<Option<String>>,
    /// Auth-mode override — the engine's SSOT. `None` = auto-resolve from the
    /// model + config; `/auth` pins a concrete mode. Every rebuild reads it.
    auth_mode: std::sync::Mutex<Option<AuthMode>>,
    host_prompt_sections: Vec<String>,
    /// Whether this runtime can select a different durable transcript.
    allows_session_replacement: bool,
    lifetime_guard: std::sync::Mutex<Option<Box<dyn Send>>>,
    /// The final save made when the engine closed, reported by later saves
    /// instead of the closed writer's refusal.
    closing_save: std::sync::Mutex<Option<Result<(), String>>>,
    lifecycle_events: std::sync::OnceLock<engine_core::LifecycleEvents>,
}

impl SessionEngine {
    /// Configure a caller-owned context provider while opening/loading a session.
    pub fn require_host_context(&self, is_required: bool) {
        self.host_context_required
            .store(is_required, std::sync::atomic::Ordering::SeqCst);
    }
    pub(crate) fn with_lifetime_guard(self, guard: impl Send + 'static) -> Self {
        *self
            .lifetime_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(guard));
        self
    }

    /// A native terminal can replace the transcript behind a stable ACP address.
    pub fn task_snapshot(&self) -> Result<Option<Value>, String> {
        self.read_snapshot(None, runtime::SessionSnapshotReader::task_snapshot)
    }

    /// Read outside both the turn and identity locks. A session switch during
    /// storage I/O invalidates the result, even if the old ID was resumed.
    fn read_snapshot(
        &self,
        expected_id: Option<&str>,
        read: impl FnOnce(&runtime::SessionSnapshotReader) -> Result<Value, String>,
    ) -> Result<Option<Value>, String> {
        let reader = {
            let source = self
                .runtime_identity
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if expected_id.is_some() && source.identity.session_id.as_deref() != expected_id {
                return Err("session changed before history recovery".into());
            }
            let Some(reader) = source.reader.as_ref() else {
                return Ok(None);
            };
            Arc::clone(reader)
        };
        let value = read(&reader)?;
        let source = self
            .runtime_identity
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !source
            .reader
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &reader))
        {
            return Err("session changed during snapshot read".into());
        }
        Ok(Some(value))
    }

    pub fn cron_store(&self) -> Result<runtime::session_cron::SessionCron, String> {
        self.lock_session().runtime.session().cron_store()
    }

    /// ACP multiplexes sessions in a shared process and workspace.
    pub fn bind_session_todos(&self) {
        self.lock_session()
            .runtime
            .session_mut()
            .bind_session_todos();
    }

    pub(crate) fn session_cwd(&self) -> PathBuf {
        self.lock_session().cwd.clone()
    }

    fn build_async_runtime() -> Result<tokio::runtime::Runtime, String> {
        // The caller drives the turn on its own thread. Network and transport
        // tasks need a bounded pool; one CPU-sized pool per hosted Session
        // otherwise multiplies the machine's core count by its Session count.
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("scode-engine")
            .enable_all()
            .build()
            .map_err(|error| format!("failed to create engine tokio runtime: {error}"))
    }

    /// Initialize engine-owned state after the host has prepared its session.
    /// Auth overrides and transcript replacement remain explicit host policy.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn from_session(
        session: AcpCliSession,
        allowed_tools: Option<AllowedToolSet>,
        disallowed_tools: Option<AllowedToolSet>,
        permission_mode: PermissionMode,
        reasoning_effort: Option<String>,
        auth_mode: Option<AuthMode>,
        host_prompt_sections: Vec<String>,
        allows_session_replacement: bool,
    ) -> Result<Self, String> {
        let runtime_identity = SessionSource::new(&session);
        Ok(Self {
            interaction_journal: std::sync::Mutex::default(),
            agent_directory: std::sync::RwLock::new(session.runtime.agent_directory.clone()),
            runtime_observation: session.host.runtime_observation.clone(),
            runtime_identity: std::sync::Arc::new(std::sync::RwLock::new(runtime_identity)),
            host_context_required: std::sync::atomic::AtomicBool::new(false),
            background_tasks: runtime::background_tasks::BackgroundTasks::default(),
            turn_inputs: runtime::turn_input::TurnInputInbox::default(),
            compaction_abort_signal: session.abort_signal.clone(),
            session: std::sync::Mutex::new(session),
            tokio_runtime: Some(Self::build_async_runtime()?),
            allowed_tools,
            disallowed_tools: std::sync::Mutex::new(disallowed_tools),
            permission_mode: std::sync::Mutex::new(permission_mode),
            reasoning_effort: std::sync::Mutex::new(reasoning_effort),
            auth_mode: std::sync::Mutex::new(auth_mode),
            host_prompt_sections,
            allows_session_replacement,
            lifetime_guard: std::sync::Mutex::default(),
            closing_save: std::sync::Mutex::default(),
            lifecycle_events: std::sync::OnceLock::new(),
        })
    }

    /// Adopt a session prepared by a host, retaining its filesystem and writer
    /// lease. This is the same engine used by the CLI and every ACP transport.
    #[allow(clippy::too_many_arguments)]
    pub fn for_host(
        host: crate::HostContext,
        session: runtime::Session,
        mut config: RuntimeConfig,
        mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        abort_signal: runtime::HookAbortSignal,
    ) -> Result<Self, String> {
        let handle = SessionHandle {
            id: session.session_id.clone(),
            path: session
                .persistence_path()
                .ok_or("hosted session has no persistence path")?
                .to_path_buf(),
        };
        let host_prompt_sections = config.system_prompt.dynamic_sections().to_vec();
        let mut prompt =
            crate::prompt::build_acp_prompt_for_host(&host, &prompt_overrides, config.memory)?;
        prompt.extend_dynamic_sections(host_prompt_sections.clone());
        config.system_prompt = prompt;
        let permission_mode = config.permission_mode;
        let allowed_tools = config.allowed_tools.clone();
        let auth_mode = config.auth_mode;
        let session = AcpCliSession::assemble(
            host,
            handle,
            session,
            config,
            mcp_servers,
            prompt_overrides,
            abort_signal,
            None,
            None,
        )
        .map_err(|e| format!("build hosted session engine: {e}"))?;
        Self::from_session(
            session,
            allowed_tools,
            None,
            permission_mode,
            None,
            Some(auth_mode),
            host_prompt_sections,
            false,
        )
    }

    /// Build a single-session engine for `cwd`. Ports `AcpCliAgent::build_session`.
    ///
    /// `system_prompt` is supplied by the caller (the REPL passes its own
    /// system prompt; the ACP path passes the ACP one) so this one engine core
    /// serves every renderer without baking in a prompt policy.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        cwd: &Path,
        mcp_servers: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
        system_prompt: SystemPrompt,
        model: &str,
        model_flag_raw: Option<&str>,
        allowed_tools: Option<AllowedToolSet>,
        permission_mode_override: Option<PermissionMode>,
        reasoning_effort: Option<String>,
        auth_mode: Option<AuthMode>,
    ) -> Result<Self, String> {
        Self::build_with_denylist(
            cwd,
            mcp_servers,
            prompt_overrides,
            memory,
            system_prompt,
            model,
            model_flag_raw,
            allowed_tools,
            None,
            permission_mode_override,
            reasoning_effort,
            auth_mode,
        )
    }

    /// Build a single-session engine for `cwd` with an optional session tool denylist.
    #[allow(clippy::too_many_arguments)]
    pub fn build_with_denylist(
        cwd: &Path,
        mcp_servers: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
        system_prompt: SystemPrompt,
        model: &str,
        model_flag_raw: Option<&str>,
        allowed_tools: Option<AllowedToolSet>,
        disallowed_tools: Option<AllowedToolSet>,
        permission_mode_override: Option<PermissionMode>,
        reasoning_effort: Option<String>,
        auth_mode: Option<AuthMode>,
    ) -> Result<Self, String> {
        let cwd = canonical_session_cwd(cwd)?;
        let _scope = runtime::WorkspaceRootScope::enter(&cwd);
        let resolved_model = session_model(model_flag_raw, model);
        let permission_mode = permission_mode_override.unwrap_or_else(default_permission_mode);
        let session_state =
            new_cli_session_for(&cwd).map_err(|e| format!("failed to create session: {e}"))?;
        let handle = create_managed_session_handle_for(&cwd, &session_state.session_id)
            .map_err(|e| format!("failed to create session handle: {e}"))?;
        let sudocode_config = require_sudocode_config_for_cwd(&cwd)?;
        let resolved_auth = resolve_auth_mode(&resolved_model, auth_mode, &sudocode_config)
            .map_err(|e| format!("failed to resolve auth mode: {e}"))?;
        let abort_signal = runtime::HookAbortSignal::new();
        let host = crate::HostContext::for_cli_session(cwd.clone())
            .map_err(|e| format!("failed to build the session filesystem: {e}"))?;
        let session_state = session_state.with_persistence_path(handle.path.clone());
        let session = AcpCliSession::assemble(
            host,
            handle,
            session_state,
            RuntimeConfig {
                model: resolved_model.clone(),
                system_prompt,
                enable_tools: true,
                allowed_tools: allowed_tools.clone(),
                permission_mode,
                auth_mode: resolved_auth,
                sudocode_config,
                memory,
            },
            mcp_servers.clone(),
            prompt_overrides,
            abort_signal,
            disallowed_tools.clone(),
            reasoning_effort.clone(),
        )
        .map_err(|e| format!("failed to build runtime: {e}"))?;
        session
            .runtime
            .session()
            .save_to_path(&session.handle.path)
            .map_err(|e| format!("failed to persist session: {e}"))?;
        Self::from_session(
            session,
            allowed_tools,
            disallowed_tools,
            permission_mode,
            reasoning_effort,
            auth_mode,
            Vec::new(),
            true,
        )
    }

    /// Build a single-session engine wrapping an **already-persisted**
    /// transcript (`session` under `handle`) — the ACP `session/load` and
    /// `session/new` fork paths, where the transcript already exists on disk and
    /// must be adopted as-is (not recreated, not re-saved here). Mirrors
    /// [`Self::build`]'s model / permission / auth resolution; the caller
    /// supplies the resolved `system_prompt` (the ACP one) exactly as for
    /// `build`. Ports `AcpSdkDelegate::open_persisted_session`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_persisted(
        cwd: &Path,
        handle: SessionHandle,
        session: runtime::Session,
        mcp_servers: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
        system_prompt: SystemPrompt,
        model: &str,
        model_flag_raw: Option<&str>,
        allowed_tools: Option<AllowedToolSet>,
        permission_mode_override: Option<PermissionMode>,
        reasoning_effort: Option<String>,
        auth_mode: Option<AuthMode>,
    ) -> Result<Self, String> {
        Self::open_persisted_with_denylist(
            cwd,
            handle,
            session,
            mcp_servers,
            prompt_overrides,
            memory,
            system_prompt,
            model,
            model_flag_raw,
            allowed_tools,
            None,
            permission_mode_override,
            reasoning_effort,
            auth_mode,
        )
    }

    /// Build a single-session engine wrapping an already-persisted transcript
    /// with an optional session tool denylist.
    #[allow(clippy::too_many_arguments)]
    pub fn open_persisted_with_denylist(
        cwd: &Path,
        handle: SessionHandle,
        mut session: runtime::Session,
        mcp_servers: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
        system_prompt: SystemPrompt,
        model: &str,
        model_flag_raw: Option<&str>,
        allowed_tools: Option<AllowedToolSet>,
        disallowed_tools: Option<AllowedToolSet>,
        permission_mode_override: Option<PermissionMode>,
        reasoning_effort: Option<String>,
        auth_mode: Option<AuthMode>,
    ) -> Result<Self, String> {
        let cwd = canonical_session_cwd(cwd)?;
        let _scope = runtime::WorkspaceRootScope::enter(&cwd);
        // Model resolution on resume follows Claude Code: the config is the
        // single source of truth. See [`session_model`].
        let resolved_model = session_model(model_flag_raw, model);
        session.model = Some(resolved_model.clone());
        let permission_mode = permission_mode_override.unwrap_or_else(default_permission_mode);
        let sudocode_config = require_sudocode_config_for_cwd(&cwd)?;
        let resolved_auth = resolve_auth_mode(&resolved_model, auth_mode, &sudocode_config)
            .map_err(|e| format!("failed to resolve auth mode: {e}"))?;
        let abort_signal = runtime::HookAbortSignal::new();
        // Adopt the persisted transcript verbatim — no `new_cli_session_for`, no
        // `save_to_path` (it is already on disk at `handle.path`; re-saving here
        // would rewrite a transcript the turn loop has not touched yet).
        let host = crate::HostContext::for_cli_session(cwd.clone())
            .map_err(|e| format!("failed to build the session filesystem: {e}"))?;
        let session = AcpCliSession::assemble(
            host,
            handle,
            session,
            RuntimeConfig {
                model: resolved_model,
                system_prompt,
                enable_tools: true,
                allowed_tools: allowed_tools.clone(),
                permission_mode,
                auth_mode: resolved_auth,
                sudocode_config,
                memory,
            },
            mcp_servers.clone(),
            prompt_overrides,
            abort_signal,
            disallowed_tools.clone(),
            reasoning_effort.clone(),
        )
        .map_err(|e| format!("failed to build runtime: {e}"))?;

        Self::from_session(
            session,
            allowed_tools,
            disallowed_tools,
            permission_mode,
            reasoning_effort,
            auth_mode,
            Vec::new(),
            true,
        )
    }

    /// Apply session/load options to this live context without acquiring a
    /// second writer. Model, permissions, auth and background work stay owned
    /// by this engine, as they do across its other runtime rebuilds.
    pub fn reconfigure(
        &self,
        mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
    ) -> Result<(), String> {
        let disallowed_tools = self
            .disallowed_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let reasoning_effort = self
            .reasoning_effort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        self.reconfigure_with_options(
            mcp_servers,
            prompt_overrides,
            memory,
            disallowed_tools,
            reasoning_effort,
        )
    }

    /// Apply session/load options including `disallowed_tools` and `reasoning_effort`
    /// to this live context, rolling back all options if rebuilding fails.
    pub fn reconfigure_with_options(
        &self,
        mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
        disallowed_tools: Option<AllowedToolSet>,
        reasoning_effort: Option<String>,
    ) -> Result<(), String> {
        if !self.allows_session_replacement {
            return Err("hosted sessions are configured through their controller".into());
        }
        if self.background_tasks.tool_control().1 {
            return Err("Return tool control before reloading the session".into());
        }
        let mut session = self.lock_session();
        let previous_servers = std::mem::replace(&mut session.session_mcp_servers, mcp_servers);
        let previous_prompt = std::mem::replace(&mut session.prompt_overrides, prompt_overrides);
        let previous_memory = std::mem::replace(&mut session.memory, memory);
        let previous_disallowed_tools = std::mem::replace(
            &mut *self
                .disallowed_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            disallowed_tools,
        );
        let previous_reasoning_effort = std::mem::replace(
            &mut *self
                .reasoning_effort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            reasoning_effort,
        );
        let snapshot = session.runtime.session().clone();
        let handle = session.handle.clone();
        if let Err(error) = self.rebuild_locked(&mut session, snapshot, handle) {
            session.session_mcp_servers = previous_servers;
            session.prompt_overrides = previous_prompt;
            session.memory = previous_memory;
            *self
                .disallowed_tools
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = previous_disallowed_tools;
            *self
                .reasoning_effort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = previous_reasoning_effort;
            return Err(error);
        }
        Ok(())
    }

    /// The session's blocking runtime, present for the delegate's whole life
    /// (only `Drop` takes it).
    fn rt(&self) -> &tokio::runtime::Runtime {
        self.tokio_runtime
            .as_ref()
            .expect("session engine tokio runtime present until drop")
    }

    fn lock_session(&self) -> std::sync::MutexGuard<'_, AcpCliSession> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// THE one runtime-rebuild primitive behind every session swap (model / auth
    /// / permission switch, `/clear`, `/resume`, `/session switch|fork`,
    /// plugin reload). Compaction only replaces history. Rebuilds the locked runtime for
    /// `new_session` under `handle`, reading the effective config straight from
    /// the engine's SSOT (`self.permission_mode` / `self.auth_mode` /
    /// `self.reasoning_effort`) and the model from `new_session.model` — the
    /// caller sets that field to the intended effective model, or leaves it
    /// `None` to inherit the current one. Abort signal + prompt overrides come
    /// from the live session. No model/permission/auth params: the engine, not
    /// the renderer, owns that config (audit finding B — one SSOT).
    fn rebuild_locked(
        &self,
        session: &mut AcpCliSession,
        mut new_session: runtime::Session,
        handle: SessionHandle,
    ) -> Result<(), String> {
        let cwd = session.cwd.clone();
        let _scope = runtime::WorkspaceRootScope::enter(&cwd);
        // The rebuilt runtime is stamped with today's date. Carry the outgoing
        // one's date forward instead: a session that started yesterday and is
        // rebuilt today (a `/model` switch, a fork, a compaction) would
        // otherwise have its known date silently advanced, suppressing the
        // date-rollover reminder (#128, issue #135). The *model* is deliberately
        // not carried — a rebuild is where it legitimately changes.
        let inherited_known_date = session.runtime.prompt_known_date().map(str::to_string);
        if session.runtime.session().session_todos_bound() {
            new_session.bind_session_todos();
        }
        if new_session.model.is_none() {
            new_session
                .model
                .clone_from(&session.runtime.session().model);
        }
        let model = new_session.model.clone().unwrap_or_default();
        let permission_mode = self.locked_permission_mode();
        let auth_override = self.auth_override();
        let sudocode_config = load_sudocode_config_for_cwd(&session.host.config_root);
        let auth_mode = resolve_model_switch_auth_mode(&model, auth_override, &sudocode_config)
            .map_err(|e| format!("failed to resolve auth mode: {e}"))?;
        // Pass the caller's base prompt, never the assembled snapshot. The
        // shared runtime builder checks explicit overrides before reusing it.
        let mut system_prompt = crate::prompt::build_acp_prompt_for_host(
            &session.host,
            &session.prompt_overrides,
            session.memory,
        )?;
        system_prompt.extend_dynamic_sections(self.host_prompt_sections.clone());
        let disallowed_tools = self
            .disallowed_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let runtime = build_engine_runtime_with_denylist(
            &session.host,
            new_session,
            &handle.id,
            RuntimeConfig {
                model,
                system_prompt,
                enable_tools: true,
                allowed_tools: self.allowed_tools.clone(),
                permission_mode,
                auth_mode,
                sudocode_config,
                memory: session.memory,
            },
            &session.session_mcp_servers,
            session.abort_signal.clone(),
            self.reasoning_effort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            disallowed_tools,
        )
        .map_err(|e| e.to_string())?;
        let runtime = match inherited_known_date {
            Some(known) => runtime.with_session_known_date(known),
            None => runtime,
        };
        *self
            .agent_directory
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime.agent_directory.clone();
        session.runtime = runtime;
        let changed = session.handle.id != handle.id;
        session.handle = handle;
        *self
            .runtime_identity
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SessionSource::new(session);
        if changed {
            if let Some(events) = self.lifecycle_events.get() {
                events.session_changed(session.handle.id.clone());
            }
        }
        Ok(())
    }

    /// Effective permission mode (engine SSOT). Private helper behind the
    /// `SessionLifecycle::current_permission_mode` read + every rebuild.
    fn locked_permission_mode(&self) -> PermissionMode {
        *self
            .permission_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The raw auth-mode override (`None` = auto-resolve). Internal — callers
    /// wanting the resolved mode use [`Self::resolved_auth_mode`].
    fn auth_override(&self) -> Option<AuthMode> {
        *self
            .auth_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The model in effect (engine SSOT = the session's own model).
    fn session_model(&self) -> String {
        self.lock_session()
            .runtime
            .session()
            .model
            .clone()
            .unwrap_or_default()
    }

    /// The resolved auth mode in effect: the pinned override, else the mode the
    /// current model + config auto-resolve to (what the runtime actually uses).
    fn resolved_auth_mode(&self) -> AuthMode {
        let model = self.session_model();
        let config = load_sudocode_config_for_current_dir();
        resolve_auth_mode(&model, self.auth_override(), &config).unwrap_or(AuthMode::ApiKey)
    }

    /// Config keys ∪ discovery ids, `current` pinned first — the model list the
    /// seam's `ModelChanged` carries and `/model` (no arg) shows.
    fn available_models(&self, current: &str) -> Vec<String> {
        if let Some(catalog) = self.lock_session().runtime.api_client().model_catalog() {
            catalog.refresh_in_background();
        }
        self.known_models(current)
    }

    /// [`Self::available_models`] from what is already known: config keys and
    /// the cached (or bundled) catalog, without starting a discovery refresh.
    /// Cheap enough for UI paths such as Tab completion; a refresh starts a
    /// thread with its own runtime and HTTP client.
    fn known_models(&self, current: &str) -> Vec<String> {
        let catalog = self.lock_session().runtime.api_client().model_catalog();
        Self::models_in_catalog(current, catalog.as_ref())
    }

    fn models_in_catalog(
        current: &str,
        catalog: Option<&runtime::model_discovery::ModelCatalog>,
    ) -> Vec<String> {
        let _catalog_scope = catalog.map(runtime::model_discovery::ModelCatalog::enter);
        let config = load_sudocode_config_for_current_dir();
        let config_keys: Vec<String> = config.models.keys().cloned().collect();
        let mut available = runtime::model_capabilities::merge_discovery_ids(&config_keys);
        if !available.iter().any(|m| m.eq_ignore_ascii_case(current)) {
            available.insert(0, current.to_string());
        }
        available
    }

    /// The one model-switch implementation, shared by the turn seam
    /// ([`engine_core::EngineDelegate::set_model`]) and the REPL lifecycle
    /// ([`SessionLifecycle::set_model`]) — audit finding A (was 4 copies).
    /// Resolves the alias, and when it differs from the current model rebuilds
    /// the runtime via [`Self::rebuild_locked`] (keeping `session.model` in sync
    /// so auto-compaction reads the right context window). Returns report DATA;
    /// neither caller formats here.
    fn set_model_impl(&self, new_model: &str) -> Result<ModelSwitchReport, String> {
        let resolved = resolve_model_alias_with_config(new_model);
        let (previous, message_count, turns, changed) = {
            let mut session = self.lock_session();
            let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
            let previous = session.runtime.session().model.clone().unwrap_or_default();
            let message_count = session.runtime.session().messages().len();
            let turns = session.runtime.usage().turns();
            if resolved == previous {
                (previous, message_count, turns, false)
            } else {
                session
                    .runtime
                    .ensure_session_persistence_allowed()
                    .map_err(|error| error.to_string())?;
                let mut new_session = session.runtime.session().clone();
                new_session.model = Some(resolved.clone());
                let handle = session.handle.clone();
                self.rebuild_locked(&mut session, new_session, handle)?;
                (previous, message_count, turns, true)
            }
        };
        let available = self.available_models(&resolved);
        Ok(ModelSwitchReport {
            previous,
            resolved,
            message_count,
            turns,
            changed,
            available,
        })
    }

    /// The one permission-mode implementation, shared by the seam and the REPL:
    /// update the engine SSOT, then flip the live policy's active mode in place
    /// (the lightweight mechanism the ACP path already trusts — no full rebuild).
    fn set_permission_mode_impl(&self, mode: PermissionMode) {
        *self
            .permission_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
        let mut session = self.lock_session();
        if let Some(rt) = session.runtime.runtime_mut() {
            rt.permission_policy_mut().set_active_mode(mode);
        }
    }

    /// Run an explicit `/compact` that concurrent cancellation can abort.
    /// Admitted native REPL and ACP management commands use `compact_admitted`
    /// after the engine pump resets cancellation. Synchronous lifecycle callers
    /// use [`SessionLifecycle::run_compaction`] and a signal guard. Compacts
    /// through the strict LLM path, installs + persists
    /// a validated compacted transcript, and records the same
    /// telemetry the ACP `/compact` always did. A cancel during the model
    /// round-trip — or one that lands before commit — leaves message history
    /// untouched and returns `cancelled`. Returns report DATA; the renderer
    /// formats it. Ports `AcpCliAgent::handle_acp_compact`.
    pub fn compact_cancellable(
        &self,
        observer: &mut dyn runtime::RuntimeObserver,
    ) -> Result<CompactionOutcome, String> {
        self.compaction_abort_signal.reset();
        self.compact_admitted(observer)
    }

    pub(crate) fn compact_admitted(
        &self,
        observer: &mut dyn runtime::RuntimeObserver,
    ) -> Result<CompactionOutcome, String> {
        let mut session = self.lock_session();
        session.runtime.set_compaction_pending_input_tokens(0);
        let before_tokens = estimate_session_tokens(session.runtime.session());
        let mut progress = runtime::CompactionProgress::started("manual", before_tokens);
        observer.on_compaction(&progress);
        let scope = runtime::compaction_scope::CompactionRequestScope::observed(
            &progress,
            observer.compaction_sink(),
        );
        let result = self.compact_cancellable_inner(&mut session, before_tokens, &scope);
        progress.report = session.runtime.last_compaction_report().cloned();
        progress.after_tokens = Some(estimate_session_tokens(session.runtime.session()));
        progress.status = match &result {
            Ok(outcome) if outcome.cancelled => runtime::CompactionStatus::Cancelled,
            Ok(outcome) => {
                progress.after_tokens = Some(outcome.after_tokens);
                runtime::CompactionStatus::Completed
            }
            Err(_) => runtime::CompactionStatus::Failed,
        };
        observer.on_compaction(&progress);
        // The inner error already names its own class and carries its single
        // "history preserved" tail — only add the marker upper layers match on.
        result.map_err(|error| format!("{}: {error}", runtime::COMPACTION_FAILED))
    }

    fn compact_cancellable_inner(
        &self,
        session: &mut AcpCliSession,
        before_tokens: usize,
        scope: &runtime::compaction_scope::CompactionRequestScope,
    ) -> Result<CompactionOutcome, String> {
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        let abort_signal = session.abort_signal.clone();
        let config = CompactionConfig {
            max_estimated_tokens: 0,
            ..CompactionConfig::default()
        };
        // The runtime owns cancellation and finalizes known usage receipts
        // before returning. Dropping its future here would lose that billing.
        let attempt = self
            .rt()
            .block_on(
                session
                    .runtime
                    .compact_with_method_for_scope(config, None, scope.clone()),
            );
        if abort_signal.is_aborted() {
            return Self::finalize_cancelled_compaction(session, before_tokens);
        }
        let (result, method) = match attempt {
            Ok(result) => result,
            Err(error) => {
                Self::persist_compaction_metadata(session);
                return Err(error.to_string());
            }
        };
        let removed = result.removed_message_count;
        let summary_source = result.summary_source.clone();
        let changed = result
            .report
            .as_ref()
            .is_some_and(|report| report.outcome == runtime::CompactionOutcome::TargetMet);
        if changed {
            scope.saving();
            Self::commit_compaction(session, &result)?;
        } else {
            if let Some(report) = result.report.clone() {
                session.runtime.set_compaction_report(report);
            }
            Self::persist_compaction_metadata(session);
            if let Some(error) = Self::compaction_finalization_error(session) {
                return Err(error);
            }
        }
        let kept = session.runtime.session().messages().len();
        let after_tokens = estimate_session_tokens(session.runtime.session());
        if let Some(tracer) = session.runtime.session_tracer() {
            tracer.record("slash_compact", {
                let mut attrs = Map::new();
                attrs.insert(
                    "method".to_string(),
                    Value::String(method.as_str().to_string()),
                );
                attrs.insert(
                    "removed_messages".to_string(),
                    Value::Number(removed.into()),
                );
                attrs.insert(
                    "tokens_before".to_string(),
                    Value::Number(before_tokens.into()),
                );
                attrs.insert(
                    "tokens_after".to_string(),
                    Value::Number(after_tokens.into()),
                );
                attrs
            });
        }
        Ok(CompactionOutcome {
            cancelled: false,
            before_tokens,
            after_tokens,
            removed,
            kept,
            method: changed.then_some((method, summary_source)),
            report: session
                .runtime
                .last_compaction_report()
                .cloned()
                .or(result.report),
        })
    }

    fn finalize_cancelled_compaction(
        session: &mut AcpCliSession,
        before_tokens: usize,
    ) -> Result<CompactionOutcome, String> {
        // A concurrent durable-source change takes precedence over a
        // cancellation label and must never restore the stale snapshot.
        if let Some(error) = Self::compaction_finalization_error(session).filter(|_| {
            session
                .runtime
                .last_compaction_report()
                .and_then(|report| report.reason.as_deref())
                .is_some_and(|reason| reason.starts_with("source_changed"))
        }) {
            return Err(error);
        }
        if let Some(mut report) = session.runtime.last_compaction_report().cloned() {
            report.outcome = runtime::CompactionOutcome::Cancelled;
            report.after_history = report.before_history;
            report.reason = Some(match report.reason.as_deref() {
                Some(reason) if reason.contains("maintenance metadata could not be saved") => {
                    format!("cancelled_before_commit; {reason}")
                }
                _ => "cancelled_before_commit".into(),
            });
            session.runtime.set_compaction_report(report);
        }
        Self::persist_compaction_metadata(session);
        if let Some(error) = Self::compaction_finalization_error(session) {
            return Err(error);
        }
        if let Some(tracer) = session.runtime.session_tracer() {
            tracer.record("slash_compact_cancelled", Map::new());
        }
        Ok(CompactionOutcome {
            cancelled: true,
            before_tokens,
            after_tokens: before_tokens,
            removed: 0,
            kept: session.runtime.session().messages().len(),
            method: None,
            report: session.runtime.last_compaction_report().cloned(),
        })
    }

    fn commit_compaction(
        session: &mut AcpCliSession,
        result: &runtime::CompactionResult,
    ) -> Result<(), String> {
        let path = session.handle.path.clone();
        if let Err(error) = result.compacted_session.save_compacted_to_path_checked(
            session.runtime.session(),
            &path,
            result.source_revision.as_deref(),
        ) {
            if matches!(&error, runtime::SessionError::SourceChanged) {
                let refresh = session.runtime.refresh_compaction_source();
                if let Some(mut report) = result.report.clone() {
                    report.outcome = runtime::CompactionOutcome::Failed;
                    report.after_history = estimate_session_tokens(session.runtime.session());
                    let mut reason = "source_changed".to_string();
                    if report.attempts > 0 {
                        reason.push_str("; maintenance receipts could not be saved");
                    }
                    if let Err(refresh_error) = &refresh {
                        use std::fmt::Write;
                        let _ = write!(
                            reason,
                            "; latest source could not be reloaded: {refresh_error}"
                        );
                    }
                    report.reason = Some(reason);
                    session.runtime.set_compaction_report(report);
                }
                // A stale metadata snapshot would overwrite the external
                // writer's history. The report stays in memory instead.
                return Err(match refresh {
                    Ok(()) => format!("{error}; newer history preserved"),
                    Err(refresh_error) => format!(
                        "{error}; durable history preserved; latest source could not be reloaded: {refresh_error}"
                    ),
                });
            }
            if let Some(mut report) = result.report.clone() {
                report.outcome = runtime::CompactionOutcome::Failed;
                report.after_history = report.before_history;
                report.reason = Some("persistence_failed".into());
                session.runtime.set_compaction_report(report);
            }
            Self::persist_compaction_metadata(session);
            return Err(format!(
                "failed to persist compacted session; history preserved: {error}"
            ));
        }
        // No await or cancellation check between durable commit and memory
        // installation: a cancellation after commit cannot undo success.
        session
            .runtime
            .install_compacted_session(result.compacted_session.clone());
        session.runtime.mark_compaction_committed(result);
        session
            .runtime
            .publish_agent_description(result.agent_description.as_ref());
        Ok(())
    }

    fn persist_compaction_metadata(session: &mut AcpCliSession) {
        session.runtime.persist_compaction_maintenance();
    }

    fn compaction_finalization_error(session: &AcpCliSession) -> Option<String> {
        session
            .runtime
            .last_compaction_report()
            .filter(|report| report.outcome == runtime::CompactionOutcome::Failed)
            .map(|report| {
                format!(
                    "compaction finalization failed; durable history preserved: {}",
                    report.reason.as_deref().unwrap_or("failed")
                )
            })
    }

    fn ensure_fresh_session_source(
        session: &mut AcpCliSession,
    ) -> Result<(), runtime::RuntimeError> {
        if session
            .runtime
            .ensure_session_persistence_allowed()
            .is_err()
        {
            session
                .runtime
                .refresh_compaction_source()
                .map_err(|error| runtime::RuntimeError::new(error.to_string()))?;
        }
        session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| runtime::RuntimeError::new(error.to_string()))?;
        Ok(())
    }

    fn record_pre_send_compaction_check(
        runtime: &BuiltRuntime,
        estimated_tokens: usize,
        prompt_tokens: usize,
        history_budget: usize,
        context_limit: usize,
    ) {
        if let Some(tracer) = runtime.session_tracer() {
            tracer.record("auto_compact_check", {
                let mut attrs = Map::new();
                attrs.insert(
                    "estimated_tokens".to_string(),
                    Value::Number(estimated_tokens.into()),
                );
                attrs.insert(
                    "prompt_tokens".to_string(),
                    Value::Number(prompt_tokens.into()),
                );
                attrs.insert(
                    "history_budget".to_string(),
                    Value::Number(history_budget.into()),
                );
                attrs.insert(
                    "context_limit".to_string(),
                    Value::Number(context_limit.into()),
                );
                attrs
            });
        }
    }

    /// Preserve legacy counts while reporting the latest run in this turn,
    /// including runs that skipped or ended with cancellation.
    fn turn_compaction_summary(
        runtime: &BuiltRuntime,
        previous_run_id: Option<&str>,
        preflight: Option<runtime::AutoCompactionEvent>,
        in_turn: Option<runtime::AutoCompactionEvent>,
    ) -> Option<runtime::AutoCompactionEvent> {
        let mut combined = match (preflight, in_turn) {
            (Some(first), Some(last)) => Some(runtime::AutoCompactionEvent {
                removed_message_count: first
                    .removed_message_count
                    .saturating_add(last.removed_message_count),
                report: last.report.or(first.report),
            }),
            (Some(event), None) | (None, Some(event)) => Some(event),
            (None, None) => None,
        };
        if let Some(report) = runtime
            .last_compaction_report()
            .filter(|report| previous_run_id != Some(report.run_id.as_str()))
        {
            combined
                .get_or_insert(runtime::AutoCompactionEvent {
                    removed_message_count: 0,
                    report: None,
                })
                .report = Some(report.clone());
        }
        combined
    }

    /// Set the trace id the next turn's requests carry (ACP `_meta.traceId`).
    pub fn set_trace_id(&self, trace_id: &str) {
        self.lock_session()
            .runtime
            .set_trace_id(trace_id.to_string());
    }

    /// Append user input prepared by a lifecycle operation or image preflight.
    pub fn push_user_blocks(&self, blocks: Vec<runtime::ContentBlock>) -> Result<(), String> {
        let mut session = self.lock_session();
        for block in blocks {
            let msg = runtime::ConversationMessage {
                history: None,
                role: runtime::MessageRole::User,
                blocks: vec![block],
                usage: None,
                model: None,
                duration_ms: None,
                inputs: Vec::new(),
            };
            session
                .runtime
                .session_mut()
                .push_message(msg)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

impl Drop for SessionEngine {
    fn drop(&mut self) {
        self.background_tasks.shutdown();
        // The seam pump (`EngineSession::spawn`) owns this delegate and, on a
        // one-shot exit, drops the last `Arc` from inside its own async context
        // (`rt.block_on(drive)`). Dropping a `tokio::runtime::Runtime` there
        // panics ("Cannot drop a runtime in a context where blocking is not
        // allowed"). `shutdown_background` tears the runtime down without
        // blocking, so it is safe in an async context; on the normal (main-
        // thread) drop no turn tasks remain in flight, so it is equivalent.
        if let Some(rt) = self.tokio_runtime.take() {
            rt.shutdown_background();
        }
    }
}

/// With `autoCompactEnabled = false`, a prompt that still fits is sent as
/// it is and one that does not is refused, leaving compaction to `/compact`.
fn require_fit_without_compaction(
    budget: &runtime::ContextBudget,
    tokens: usize,
) -> Result<(), runtime::RuntimeError> {
    if budget.fits_buffered(tokens) {
        Ok(())
    } else {
        Err(runtime::RuntimeError::auto_compaction_off())
    }
}

impl engine_core::EngineDelegate for SessionEngine {
    fn history_page(
        &self,
        session_id: &str,
        offset: usize,
        revision: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        self.read_snapshot(Some(session_id), |reader| reader.page(offset, revision))?
            .ok_or_else(|| "session has no persisted history".into())
    }

    fn model_name(&self) -> Option<String> {
        Some(self.session_model())
    }
    fn display_snapshot(&self) -> Option<engine_core::engine_events::SessionDisplay> {
        Some(SessionLifecycle::display_snapshot(self))
    }

    fn attach_lifecycle(&self, events: engine_core::LifecycleEvents) {
        assert!(
            self.lifecycle_events.set(events).is_ok(),
            "session engine already has a pump"
        );
    }

    fn interaction_journal(
        &self,
    ) -> Result<Option<std::sync::Arc<runtime::session_interactions::InteractionJournal>>, String>
    {
        let session = self.lock_session();
        let mut current = self
            .interaction_journal
            .lock()
            .map_err(|_| "interaction journal binding poisoned")?;
        if let Some(journal) = current.as_ref() {
            if journal.belongs_to(session.runtime.session(), &session.cwd)? {
                return Ok(Some(journal.clone()));
            }
        }
        let journal = runtime::session_interactions::InteractionJournal::open(
            session.runtime.session(),
            &session.cwd,
        )?;
        *current = Some(journal.clone());
        Ok(Some(journal))
    }
    fn agent_directory(&self) -> Result<serde_json::Value, String> {
        let read = self
            .agent_directory
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        read()
    }

    fn observe_runtime_status(
        &self,
        read: runtime::runtime_status::RuntimeStatusReader,
    ) -> Option<Box<dyn Send>> {
        let host = self.runtime_observation.as_ref()?;
        let identity = std::sync::Arc::downgrade(&self.runtime_identity);
        host.bind(std::sync::Arc::new(move || {
            let identity = identity.upgrade()?;
            let before = identity.try_read().ok()?.identity.clone();
            let status = read()?;
            // A reset can change SID while a turn owns the model mutex. Refuse
            // a torn snapshot without waiting for that turn or retaining it.
            if before != identity.try_read().ok()?.identity {
                return None;
            }
            Some(runtime::runtime_status::RuntimeFacts {
                identity: before,
                status,
            })
        }))
    }

    fn bind_managed_mcp(&self, turn: &std::sync::Arc<runtime::managed_tools::Turn>) {
        let mut session = self.lock_session();
        session.runtime.session_mut().restrict_history();
        let client = session.runtime.api_client();
        if let Some(tracer) = client.session_tracer() {
            tracer.restrict_content();
        }
        client.managed_mcp.bind(turn);
    }

    fn requires_host_context(&self) -> bool {
        self.host_context_required
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn apply_host_context(&self, text: String) -> Result<(), runtime::RuntimeError> {
        if text.trim().is_empty() {
            return Err(runtime::RuntimeError::new("host context must be non-empty"));
        }
        let mut session = self.lock_session();
        Self::ensure_fresh_session_source(&mut session)?;
        // Host-context v1 supersedes the initial append supplied on new/load.
        // Clear that legacy seed before model work, then keep this system
        // prefix fixed. Ordinary sessions without a provider never enter here.
        if let Some(previous) = session.prompt_overrides.append_system_prompt.take() {
            let mut snapshot = session.runtime.session().clone();
            // With no explicit override, the builder normally reuses its
            // persisted prompt. This deliberate removal must also invalidate
            // that assembled seed; subsequent context updates reuse it again.
            snapshot.clear_prompt_snapshot();
            let handle = session.handle.clone();
            if let Err(error) = self.rebuild_locked(&mut session, snapshot, handle) {
                session.prompt_overrides.append_system_prompt = Some(previous);
                return Err(runtime::RuntimeError::new(error));
            }
        }
        let current = session
            .runtime
            .session()
            .messages()
            .iter()
            .rev()
            .find_map(runtime::ConversationMessage::host_context_text);
        if current == Some(text.as_str()) {
            return Ok(());
        }
        session
            .runtime
            .session_mut()
            .push_message(runtime::ConversationMessage::host_context_snapshot(&text))
            .map_err(|error| runtime::RuntimeError::new(error.to_string()))
    }

    fn record_prompt_history(&self, prompts: Vec<String>) -> Result<(), String> {
        let mut session = self.lock_session();
        for prompt in prompts {
            session
                .runtime
                .session_mut()
                .push_prompt_entry(prompt)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    fn prepare_inputs(
        &self,
        inputs: Vec<engine_core::engine_events::TurnInput>,
        image_policy: engine_core::engine_events::ImageInputPolicy,
    ) -> Result<Vec<runtime::ContentBlock>, runtime::RuntimeError> {
        let mut blocks = Vec::new();
        {
            let session = self.lock_session();
            for input in inputs {
                blocks.extend(
                    runtime::image_input::turn_input_blocks(
                        &input,
                        session.runtime.session().fs_handle().as_ref(),
                    )
                    .map_err(|error| runtime::RuntimeError::new(error.to_string()))?,
                );
            }
        }
        self.prepare_prompt(blocks, image_policy)
    }

    fn prepare_prompt(
        &self,
        blocks: Vec<runtime::ContentBlock>,
        image_policy: engine_core::engine_events::ImageInputPolicy,
    ) -> Result<Vec<runtime::ContentBlock>, runtime::RuntimeError> {
        if image_policy == engine_core::engine_events::ImageInputPolicy::Native
            || !blocks
                .iter()
                .any(|block| matches!(block, runtime::ContentBlock::Image { .. }))
        {
            return Ok(blocks);
        }
        let mut images = Vec::new();
        let mut remaining = Vec::new();
        for block in blocks {
            match block {
                runtime::ContentBlock::Image { data, mime_type } => images.push((data, mime_type)),
                block => remaining.push(block),
            }
        }
        if !images.is_empty() {
            let cwd = self.lock_session().cwd.clone();
            crate::prompt_images::prepare_and_push_images(self, &images, &cwd)
                .map_err(runtime::RuntimeError::new)?;
        }
        Ok(remaining)
    }

    fn set_trace_id(&self, trace_id: &str) {
        SessionEngine::set_trace_id(self, trace_id);
    }

    fn run_turn(
        &self,
        blocks: Vec<runtime::ContentBlock>,
        observer: &mut dyn runtime::RuntimeObserver,
        prompter: &mut dyn runtime::PermissionPrompter,
    ) -> Result<engine_core::TurnComplete, runtime::RuntimeError> {
        let mut session = self.lock_session();
        if let Some(runtime) = session.runtime.runtime_mut() {
            runtime.set_turn_input_inbox(self.turn_inputs.clone());
        }
        Self::ensure_fresh_session_source(&mut session)?;
        let previous_compaction_run_id = session
            .runtime
            .last_compaction_report()
            .map(|report| report.run_id.clone());
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        session
            .runtime
            .session_mut()
            .repair_orphan_tool_uses()
            .map_err(|error| runtime::RuntimeError::new(error.to_string()))?;

        // Pre-send auto-compaction, budgeted the way the API preflight is
        // (context window minus max output, the fixed per-request overhead, and
        // the autocompact buffer) so a too-large request never reaches the
        // provider — the #545 wedge fix, on the engine turn path. Compacts
        // through the LLM path and rewrites the persisted transcript; the
        // runtime also compacts before every in-turn request and salvages
        // reactively inside run_turn if the provider still rejects.
        //
        // The budget comes from the API client rather than being rebuilt here:
        // the client is the only layer that knows the output reservation its
        // requests will carry and the tool definitions it attaches, and it is
        // the same call the runtime's in-turn guard makes. Two copies of this
        // arithmetic drifting apart is what makes the preflight pass a request
        // the in-turn guard then compacts, or the reverse.
        let budget = session.runtime.context_budget_for_next_request();
        let context_limit = budget.context_limit;
        let history_budget = budget.history_budget();
        let prompt_tokens: usize = blocks.iter().map(estimate_block_tokens).sum();
        session
            .runtime
            .set_compaction_pending_input_tokens(prompt_tokens);
        let estimated_tokens = estimate_session_tokens(session.runtime.session());
        let mut pre_send_compaction = None;
        let is_over_budget = estimated_tokens + prompt_tokens > history_budget;
        if is_over_budget && !session.runtime.is_auto_compaction_enabled() {
            require_fit_without_compaction(&budget, estimated_tokens + prompt_tokens)?;
        } else if is_over_budget {
            Self::record_pre_send_compaction_check(
                &session.runtime,
                estimated_tokens,
                prompt_tokens,
                history_budget,
                context_limit,
            );
            let attempt = self.rt().block_on(session.runtime.compact_in_place(
                CompactionConfig {
                    // Bypass the size heuristic: the budget check above is
                    // the decision, and `should_compact`'s coarser default
                    // gate would only be able to veto it.
                    max_estimated_tokens: 0,
                    ..CompactionConfig::default()
                },
                runtime::CompactionTrigger::Preflight,
                Some(observer),
            ));
            let cancelled = session.abort_signal.is_aborted();
            // A failed report also describes provider failures. Preserve the
            // runtime's error when an uncancelled attempt already returned one.
            if let Some(error) = Self::compaction_finalization_error(&session)
                .filter(|_| attempt.is_ok() || cancelled)
            {
                let error = CompactionError::Failed(error);
                return Err(RuntimeError::new(error.to_string()));
            }
            if cancelled {
                return Ok(engine_core::TurnComplete {
                    iterations: 0,
                    turn_usage: runtime::TokenUsage::default(),
                    session_usage: session.runtime.usage().cumulative_usage(),
                    cancelled: true,
                    response_model: None,
                    auto_compaction: Self::turn_compaction_summary(
                        &session.runtime,
                        previous_compaction_run_id.as_deref(),
                        attempt.ok().flatten(),
                        None,
                    ),
                });
            }
            pre_send_compaction =
                attempt.map_err(|error| runtime::RuntimeError::new(error.to_string()))?;
            // Re-estimate against the hard limit the preflight enforces. Still
            // over → classified error instead of a request that will be rejected.
            let new_estimated_tokens = estimate_session_tokens(session.runtime.session());
            let next_budget = session.runtime.context_budget_for_next_request();
            if !next_budget.fits_buffered(new_estimated_tokens.saturating_add(prompt_tokens)) {
                return Err(runtime::RuntimeError::context_window_blocked(
                    context_overflow_user_message(
                        session.runtime.session(),
                        new_estimated_tokens
                            + prompt_tokens
                            + next_budget.overhead_tokens
                            + next_budget.max_output_tokens,
                        next_budget.context_limit,
                    ),
                ));
            }
        }

        let turn_summary = self.rt().block_on(session.runtime.run_turn_with_blocks(
            blocks,
            Some(prompter),
            Some(observer),
        ))?;

        // No save here: `run_turn_with_blocks` persists a completed turn itself,
        // so every host gets it — which is the point, since the co-host is the
        // host that did not have this line.
        Ok(engine_core::TurnComplete {
            iterations: turn_summary.iterations,
            turn_usage: turn_summary.turn_usage,
            session_usage: turn_summary.session_usage,
            cancelled: turn_summary.cancelled,
            response_model: turn_summary.response_model,
            // Carry the latest run; each earlier run was already emitted separately.
            auto_compaction: Self::turn_compaction_summary(
                &session.runtime,
                previous_compaction_run_id.as_deref(),
                pre_send_compaction,
                turn_summary.auto_compaction,
            ),
        })
    }

    fn set_host_services(&self, services: Option<Arc<dyn engine_core::HostServices>>) {
        if let Some(rt) = self.lock_session().runtime.runtime_mut() {
            rt.tool_executor_mut().host_services = services;
        }
    }

    fn set_question_prompter(&self, prompter: Box<dyn runtime::QuestionPrompter>) {
        let mut session = self.lock_session();
        if let Some(rt) = session.runtime.runtime_mut() {
            rt.tool_executor_mut().set_question_prompter(prompter);
        }
    }

    fn run_direct_tool(
        &self,
        name: &str,
        input: &str,
        prompter: &mut dyn runtime::PermissionPrompter,
    ) -> Result<runtime::external_a2a::ExternalToolResult, engine_core::DirectToolError> {
        let mut session = self.lock_session();
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        let runtime = session.runtime.runtime_mut().ok_or_else(|| {
            engine_core::DirectToolError::Refused("the session runtime is not available".into())
        })?;
        self.rt()
            .block_on(runtime.run_tool_call(
                name,
                input,
                Some(prompter),
                self.background_tasks.clone(),
            ))
            .map_err(|error| engine_core::DirectToolError::Unknown(error.to_string()))
    }

    fn turn_input_inbox(&self) -> Option<runtime::turn_input::TurnInputInbox> {
        Some(self.turn_inputs.clone())
    }
    fn continue_direct_interaction(
        &self,
        receipt: engine_core::engine_events::InteractionReceipt,
        journal: Arc<runtime::session_interactions::InteractionJournal>,
        prompter: &mut dyn runtime::PermissionPrompter,
    ) -> Result<(), engine_core::DirectToolError> {
        let mut session = self.lock_session();
        if !journal
            .belongs_to(session.runtime.session(), &session.cwd)
            .map_err(engine_core::DirectToolError::Refused)?
        {
            return Err(engine_core::DirectToolError::Refused(
                "the approved direct call belongs to another session context".into(),
            ));
        }
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        let runtime = session.runtime.runtime_mut().ok_or_else(|| {
            engine_core::DirectToolError::Refused("the session runtime is not available".into())
        })?;
        self.rt()
            .block_on(runtime.continue_direct_interaction(
                receipt,
                journal,
                prompter,
                self.background_tasks.clone(),
            ))
            .map_err(|error| engine_core::DirectToolError::Unknown(error.to_string()))
    }

    fn abort_signal(&self) -> runtime::HookAbortSignal {
        self.compaction_abort_signal.clone()
    }

    fn set_model(&self, new_model: &str) -> Result<(String, Vec<String>), String> {
        let report = self.set_model_impl(new_model)?;
        Ok((report.resolved, report.available))
    }

    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), String> {
        self.set_permission_mode_impl(mode);
        Ok(())
    }

    fn goal_continuation(&self) -> Result<Option<engine_core::engine_events::TurnInput>, String> {
        let tasks = self.background_tasks.summary();
        if self.background_tasks.is_paused()
            || tasks.terminals + tasks.agents + tasks.execution_unconfirmed > 0
        {
            return Ok(None);
        }
        let store = self
            .lock_session()
            .runtime
            .session()
            .task_store_if_present()?;
        let Some(store) = store else { return Ok(None) };
        store.continuation()
    }

    fn retire_goal(&self, source: engine_core::engine_events::InputSource, failed: bool) {
        if let runtime::turn_input::InputSource::Goal(ticket) = source {
            if let Err(error) = self
                .lock_session()
                .runtime
                .session()
                .task_store()
                .and_then(|s| s.retire(ticket, failed))
            {
                tracing::warn!(%error, "failed to return unused goal continuation");
            }
        }
    }

    fn handle_slash_command(&self, line: &str) -> Result<String, String> {
        // `/model <name>` switches the model; other slash commands are handled by
        // the renderer locally (the REPL intercepts them before they reach the
        // engine). Kept minimal here; the seam only needs the model verb.
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("/goal")
            .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
        {
            return self.goal_command(rest);
        }
        if let Some(rest) = trimmed.strip_prefix("/model") {
            let arg = rest.trim();
            if arg.is_empty() {
                let current = self
                    .lock_session()
                    .runtime
                    .session()
                    .model
                    .clone()
                    .unwrap_or_default();
                return Ok(format!("current model: {current}"));
            }
            let resolved = self.set_model_impl(arg)?.resolved;
            return Ok(format!("switched model to {resolved}"));
        }
        Ok(String::new())
    }

    fn run_management(
        &self,
        line: &str,
        build: &engine_core::engine_events::ManagementContext,
        observer: &mut dyn runtime::RuntimeObserver,
    ) -> Result<bool, runtime::RuntimeError> {
        crate::management::execute(self, line, build, observer).map_err(runtime::RuntimeError::new)
    }

    fn attach_completions(
        &self,
        state: &engine_core::subagent_completion::CompletionState,
    ) -> Result<(), String> {
        let session = self.lock_session();
        state.attach_session(session.runtime.session(), &session.cwd)
    }

    fn background_tasks(&self) -> Option<runtime::background_tasks::BackgroundTasks> {
        Some(self.background_tasks.clone())
    }

    fn close(&self) {
        self.background_tasks.shutdown();
        // Observers can retain task handles after their work stops. Retire the
        // shared journal binding before releasing the session's writer.
        let _ = self.background_tasks.clone().with_completion(None);
        let session = self.lock_session();
        self.interaction_journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        session.runtime.api_client().flush_response_captures();
        let path = session.handle.path.clone();
        let saved = session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| error.to_string())
            .and_then(|()| {
                session
                    .runtime
                    .session()
                    .save_to_path(&path)
                    .map_err(|error| error.to_string())
            });
        session.runtime.session().close_persistence();
        *self
            .closing_save
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(saved);
        drop(session);
        self.lifetime_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

/// Who a session's requests are billed to.
///
/// A session spends someone's money, and until this crossed the seam nothing on
/// screen said whose. The account is resolved per request from layered config,
/// so it can be one the user never chose — an `auth_profile` inherited from a
/// parent directory, or simply the first account in the file. That is fine
/// right up until the bill arrives on the wrong account, which is why the rule
/// that chose it travels with the name rather than being left to be inferred.
#[derive(Debug, Clone)]
pub enum BillingAccount {
    /// A named account under `auth_modes.proxy`, and the rule that chose it.
    Proxy {
        name: String,
        source: engine_core::AccountSource,
    },
    /// The session is not on a proxy account — its auth mode bills no named
    /// account, so there is nothing to show.
    NotProxied,
    /// The selector refused to resolve one. Carries its message: this is the
    /// case worth showing, because the same refusal is what a request will hit.
    Unresolved(String),
}

impl BillingAccount {
    /// The account name, when one resolved — for the per-turn status line,
    /// which has room for the answer but not the reasoning.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Proxy { name, .. } => Some(name.as_str()),
            Self::NotProxied | Self::Unresolved(_) => None,
        }
    }

    /// A stable token for the deciding rule, for machine-readable reports.
    #[must_use]
    pub fn source_label(&self) -> &'static str {
        match self {
            Self::Proxy { source, .. } => source.describe(),
            Self::NotProxied => "not proxied",
            Self::Unresolved(_) => "unresolved",
        }
    }

    /// One line for `/status`: who pays, and what made it them.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Proxy { name, source } => format!("{name} (chosen by {})", source.describe()),
            Self::NotProxied => "none (this auth mode bills no named account)".to_string(),
            Self::Unresolved(err) => format!("unresolved — {err}"),
        }
    }
}

/// Every account configured under `auth_modes.proxy`, in config order.
#[must_use]
pub fn configured_proxy_accounts(config: &engine_core::SudoCodeConfig) -> Vec<String> {
    config
        .auth_modes
        .get("proxy")
        .map_or_default(|accounts| accounts.keys().cloned().collect())
}

/// Who a request for `model` from the current directory would be billed to.
///
/// The engine-side entry point for the question, so `/status` in a live REPL,
/// `scode status` with no engine at all, and the ACP `/status` all get the
/// answer from the one selector the request path uses. A report that re-derives
/// the decision can disagree with the code that spends the money — which is
/// exactly how an unhonored `auth_profile` stayed invisible while every request
/// billed a different account.
#[must_use]
pub fn billing_account_for_model(model: &str, auth_override: Option<AuthMode>) -> BillingAccount {
    let config = load_sudocode_config_for_current_dir();
    if resolve_auth_mode(model, auth_override, &config).unwrap_or(AuthMode::ApiKey)
        != AuthMode::Proxy
    {
        return BillingAccount::NotProxied;
    }
    match engine_core::proxy_account_for_model(&config, model) {
        Ok(selected) => BillingAccount::Proxy {
            name: selected.name.to_string(),
            source: selected.source,
        },
        Err(err) => BillingAccount::Unresolved(err.to_string()),
    }
}

/// Resolves a model name to its provider model id and the effort levels that
/// model accepts. It holds no session state, so it stays usable while a turn
/// holds the session.
pub type EffortResolver =
    std::sync::Arc<dyn Fn(&str) -> Result<(String, Vec<String>), String> + Send + Sync>;

/// The non-turn session-lifecycle contract the composition root (`LiveCli`) uses
/// to manage a live engine session **without being able to drive turns** — turns
/// go only through `EngineHandle`. Split from [`engine_core::EngineDelegate`]
/// (turn ops) so a renderer physically cannot bypass the seam: holding an
/// `Arc<dyn SessionLifecycle>` gives no access to `run_turn`. SRP: turn-driving
/// and session-management are two orthogonal responsibilities.
///
/// Methods are dyn-safe (no generics) and return owned snapshots — these are
/// rare, non-hot-path management ops (export / status / slash / undo), so the
/// clones cost nothing on the critical path.
pub trait SessionLifecycle: Send + Sync + 'static {
    fn goal_command(&self, args: &str) -> Result<String, String>;
    /// Manage this session's primary memory with an explicit client action.
    fn manage_memory(
        &self,
        operation: runtime::memory::management::MemoryOperation,
    ) -> runtime::memory::management::MemoryResult;
    /// File-tool root without cloning the conversation history.
    fn workspace_root(&self) -> Result<String, String>;
    /// A clone of the current session (for export / status / read inspection).
    fn session_snapshot(&self) -> runtime::Session;
    /// The active session's handle (id + persistence path). Owned clone so a
    /// slash-command handler can name the session without touching the runtime
    /// mid-turn.
    fn session_handle(&self) -> SessionHandle;
    /// Persist the session to its backing path.
    fn persist(&self) -> Result<(), String>;
    /// Mutate the session in place (undo, fork prep, …).
    fn with_session_mut(&self, f: &mut dyn FnMut(&mut runtime::Session));
    /// Snapshot of the runtime's cumulative/turn usage tracker (for
    /// `/status`, `/cost`, `/stats`, resume/model reports). Cloned, not
    /// borrowed, so it never pins the session lock.
    fn display_snapshot(&self) -> engine_core::engine_events::SessionDisplay;
    fn usage_snapshot(&self) -> runtime::UsageTracker;
    /// Estimated token footprint of the current session (for `/status`).
    fn estimated_tokens(&self) -> usize;

    /// What the next request would carry, by category — the data behind
    /// `/context`. See [`crate::context_usage`].
    fn context_usage(&self) -> ContextUsage;
    fn context_occupancy(&self) -> ContextOccupancy;
    /// A clone of the session tracer, if telemetry is active. Returned owned
    /// (the tracer is `Arc`-backed and cheap to clone) so callers record events
    /// without holding the session lock.
    fn session_tracer(&self) -> Option<telemetry::SessionTracer>;
    /// A snapshot of the plugin load outcome (for `/skills` resolution).
    fn plugin_load_outcome(&self) -> PluginLoadOutcome;
    /// The name this session answers to as an A2A peer.
    ///
    /// Asked of the session rather than re-derived, so the name the renderer
    /// listens on is the name the session announces and signs with. Deriving it
    /// a second time from the process directory is how a session ends up
    /// described as one peer and delivering as another.
    fn agent_name(&self) -> String;
    /// Run an `/mcp reconnect|enable|disable <server>` action against the live
    /// MCP state. `None` when no MCP servers are running in this session; else
    /// the action's `Ok(message)` / `Err(message)`.
    fn mcp_command(&self, action: &str, server: &str) -> Option<Result<String, String>>;

    // --- config reads (engine SSOT) ------------------------------------------
    /// The model in effect.
    fn current_model(&self) -> String;
    fn available_models(&self) -> Vec<String> {
        vec![self.current_model()]
    }
    /// The models known without starting discovery (see
    /// [`SessionEngine::known_models`]).
    fn known_models(&self) -> Vec<String> {
        vec![self.current_model()]
    }
    fn model_catalog(&self) -> Option<runtime::model_discovery::ModelCatalog> {
        None
    }
    /// The effective permission mode.
    fn current_permission_mode(&self) -> PermissionMode;
    /// The resolved auth mode in effect.
    fn current_auth_mode(&self) -> AuthMode;
    /// Who this session's requests are billed to, and why that account.
    fn current_billing_account(&self) -> BillingAccount;
    /// Every account configured under `auth_modes.proxy`, in config order —
    /// the set `set_billing_account` will accept.
    fn billing_accounts(&self) -> Vec<String>;
    /// Point this project at a named proxy account: persist the selection and
    /// rebuild so the live session bills it from the next turn on. Returns the
    /// account now in effect.
    ///
    /// The rebuild is the point. Persisting alone would leave the session
    /// spending the old account while every report named the new one — the
    /// same invisible divergence between what is reported and what is billed
    /// that [`BillingAccount`] exists to close.
    fn set_billing_account(&self, name: &str) -> Result<BillingAccount, String>;

    // --- semantic session ops (engine owns the rebuild; renderer only formats)-
    /// Switch the model. Returns report DATA (`previous` / `resolved` /
    /// `changed` / counts / `available`); the renderer formats it. Shares the
    /// one impl with [`engine_core::EngineDelegate::set_model`].
    fn set_model(&self, new_model: &str) -> Result<ModelSwitchReport, String>;
    /// User preference and model-specific effective value for the effort picker.
    fn current_effort(&self) -> (Option<String>, Option<String>);
    /// Resolve aliases through the active provider before offering model levels.
    fn effort_resolver(&self) -> EffortResolver;
    /// [`Self::effort_resolver`] for one model.
    fn effort_options(&self, model: &str) -> Result<(String, Vec<String>), String> {
        (self.effort_resolver())(model)
    }
    /// Apply effort without rebuilding the prompt or changing signed history.
    fn set_effort(&self, level: &str) -> Result<(), String>;
    /// Persist `autoCompactEnabled` and apply it from the next request.
    fn set_auto_compaction(&self, is_enabled: bool) -> Result<(), String>;
    /// Pin the auth mode (engine SSOT) and rebuild so it takes effect.
    fn set_auth(&self, mode: AuthMode) -> Result<(), String>;
    /// Switch the active permission mode (engine SSOT) in place.
    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), String>;
    /// Start a fresh session (`/clear`), preserving the current model. Returns
    /// the new session handle for the renderer to adopt + report.
    fn reset_session(&self) -> Result<SessionHandle, String>;
    /// Resume a session by reference (`/resume`, `/session switch`): the engine
    /// loads it and swaps it in, keeping the current effective model. Returns
    /// the new handle + its message count.
    fn resume_session(&self, reference: &str) -> Result<(SessionHandle, usize), String>;
    /// Fork the current session (`/session fork`). Returns the new handle, its
    /// message count, and the branch name (if any).
    fn fork_session(
        &self,
        branch: Option<String>,
    ) -> Result<(SessionHandle, usize, Option<String>), String>;
    /// Rebuild the runtime to pick up reloaded plugin / feature state, then
    /// persist (`/plugins` reload).
    fn reload_features(&self) -> Result<(), String>;
    /// Run LLM-based history compaction and swap the compacted session in.
    /// Returns structured report data for the renderer.
    fn run_compaction(&self) -> Result<CompactionOutcome, String>;
    /// Cancel an in-flight maintenance operation without waiting on its lock.
    /// The caller still waits for `run_compaction` to finalize and persist its
    /// report and known usage before returning.
    fn cancel_compaction(&self);
}

impl SessionLifecycle for SessionEngine {
    fn goal_command(&self, args: &str) -> Result<String, String> {
        self.lock_session()
            .runtime
            .session()
            .task_store()?
            .slash(args)
    }

    fn manage_memory(
        &self,
        operation: runtime::memory::management::MemoryOperation,
    ) -> runtime::memory::management::MemoryResult {
        use runtime::fs_backend::ManagedRoot;
        use runtime::memory::{management, MemoryContext, MemoryPromptVariant};
        if operation.is_write() && self.locked_permission_mode() == PermissionMode::ReadOnly {
            return management::MemoryResult::Unavailable;
        }
        let session = self.lock_session();
        if !session.memory.is_enabled() {
            return management::MemoryResult::Unavailable;
        }
        let backend = session.host.fs.as_ref();
        // A managed session without an agent scope must never expose daemon memory.
        if backend.managed_root(ManagedRoot::Sessions).is_some()
            && backend.managed_root(ManagedRoot::Memory).is_none()
        {
            return management::MemoryResult::Unavailable;
        }
        let Ok(root) = backend.working_root() else {
            return management::MemoryResult::Unavailable;
        };
        let (context, fs) = MemoryContext::for_session(
            backend,
            std::path::Path::new(&root),
            None,
            MemoryPromptVariant::Compact,
        );
        management::manage(&context, fs, operation)
    }

    fn workspace_root(&self) -> Result<String, String> {
        self.lock_session()
            .host
            .fs
            .working_root()
            .map_err(|error| error.to_string())
    }

    fn model_catalog(&self) -> Option<runtime::model_discovery::ModelCatalog> {
        self.lock_session().runtime.api_client().model_catalog()
    }
    fn available_models(&self) -> Vec<String> {
        SessionEngine::available_models(self, &self.session_model())
    }
    fn known_models(&self) -> Vec<String> {
        SessionEngine::known_models(self, &self.session_model())
    }
    fn session_snapshot(&self) -> runtime::Session {
        self.lock_session().runtime.session().clone()
    }

    fn session_handle(&self) -> SessionHandle {
        self.lock_session().handle.clone()
    }

    fn persist(&self) -> Result<(), String> {
        let session = self.lock_session();
        // After close, the writer is released: report the close's own save.
        if let Some(saved) = self
            .closing_save
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return saved;
        }
        session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| error.to_string())?;
        let path = session.handle.path.clone();
        session
            .runtime
            .session()
            .save_to_path(&path)
            .map_err(|e| e.to_string())
    }

    fn with_session_mut(&self, f: &mut dyn FnMut(&mut runtime::Session)) {
        let mut session = self.lock_session();
        f(session.runtime.session_mut());
    }

    fn display_snapshot(&self) -> engine_core::engine_events::SessionDisplay {
        let permission_mode = self.locked_permission_mode();
        let session = self.lock_session();
        let model = session.runtime.session().model.clone().unwrap_or_default();
        let (effort_preference, effort_effective) = session_effort(&session);
        engine_core::engine_events::SessionDisplay {
            session_id: session.handle.id.clone(),
            permission_mode,
            effort_preference,
            effort_effective,
            account: billing_account_for_model(&model, self.auth_override())
                .name()
                .map(str::to_owned),
            known_models: Self::models_in_catalog(
                &model,
                session.runtime.api_client().model_catalog().as_ref(),
            ),
            model,
            usage: session.runtime.usage().clone(),
            context: collect_context_occupancy(&session.runtime),
            estimated_tokens: session.runtime.estimated_tokens(),
            catalog: session.runtime.api_client().model_catalog(),
        }
    }

    fn usage_snapshot(&self) -> runtime::UsageTracker {
        self.lock_session().runtime.usage().clone()
    }

    fn estimated_tokens(&self) -> usize {
        self.lock_session().runtime.estimated_tokens()
    }

    fn context_usage(&self) -> ContextUsage {
        let session = self.lock_session();
        collect_context_usage(&session.cwd, &session.runtime)
    }

    fn context_occupancy(&self) -> ContextOccupancy {
        collect_context_occupancy(&self.lock_session().runtime)
    }

    fn session_tracer(&self) -> Option<telemetry::SessionTracer> {
        self.lock_session().runtime.session_tracer().cloned()
    }

    fn plugin_load_outcome(&self) -> PluginLoadOutcome {
        self.lock_session().runtime.plugin_load_outcome().clone()
    }

    fn agent_name(&self) -> String {
        self.lock_session().host.resolved_agent_name()
    }

    fn mcp_command(&self, action: &str, server: &str) -> Option<Result<String, String>> {
        let session = self.lock_session();
        let mcp_state = session.runtime.mcp_state()?;
        let mut mcp = mcp_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = match action {
            "reconnect" => mcp.reconnect_server(server),
            "enable" => mcp.enable_server(server),
            "disable" => mcp.disable_server(server),
            other => return Some(Err(format!("unknown /mcp action: {other}"))),
        };
        Some(result.map_err(|e| e.to_string()))
    }

    fn current_model(&self) -> String {
        self.session_model()
    }

    fn current_permission_mode(&self) -> PermissionMode {
        self.locked_permission_mode()
    }

    fn current_auth_mode(&self) -> AuthMode {
        self.resolved_auth_mode()
    }

    fn current_billing_account(&self) -> BillingAccount {
        billing_account_for_model(&self.session_model(), self.auth_override())
    }

    fn billing_accounts(&self) -> Vec<String> {
        configured_proxy_accounts(&load_sudocode_config_for_current_dir())
    }

    fn set_billing_account(&self, name: &str) -> Result<BillingAccount, String> {
        self.lock_session()
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| error.to_string())?;
        let name = name.trim();
        // Refuse an account that is not configured rather than writing it and
        // letting the next request fail: the selector treats an unhonored
        // selection as fatal precisely so it never quietly bills another
        // account, and a `/account` that accepted a typo would just move that
        // failure to a place the user has stopped looking.
        let available = configured_proxy_accounts(&load_sudocode_config_for_current_dir());
        if !available.iter().any(|candidate| candidate == name) {
            return Err(if available.is_empty() {
                "no accounts are configured under auth_modes.proxy in sudocode.json".to_string()
            } else {
                format!(
                    "no account named '{name}' under auth_modes.proxy (configured: {})",
                    available.join(", ")
                )
            });
        }

        // The one scope-aware config writer `/config set` uses, so the
        // selection lands in the project's `settings.local.json` exactly as it
        // would by hand.
        tools::set_config_setting("auth_profile", name)?;

        {
            let mut session = self.lock_session();
            session
                .runtime
                .ensure_session_persistence_allowed()
                .map_err(|error| error.to_string())?;
            let new_session = session.runtime.session().clone();
            let handle = session.handle.clone();
            self.rebuild_locked(&mut session, new_session, handle)?;
        }
        Ok(self.current_billing_account())
    }

    fn set_model(&self, new_model: &str) -> Result<ModelSwitchReport, String> {
        self.set_model_impl(new_model)
    }

    fn current_effort(&self) -> (Option<String>, Option<String>) {
        session_effort(&self.lock_session())
    }

    fn effort_resolver(&self) -> EffortResolver {
        let cwd = self.session_cwd();
        let auth_override = self.auth_override();
        std::sync::Arc::new(move |model| {
            let _scope = runtime::WorkspaceRootScope::enter(&cwd);
            let config = load_sudocode_config_for_current_dir();
            let model = resolve_model_alias_with_config(model);
            let mode = resolve_model_switch_auth_mode(&model, auth_override, &config)?;
            let resolved = engine_core::resolve_provider_from_config(&model, Some(mode), &config)
                .map_err(|error| error.to_string())?;
            let levels = runtime::effort::claude_levels(&resolved.model_id)
                .iter()
                .map(|level| (*level).to_string())
                .collect();
            Ok((resolved.model_id, levels))
        })
    }

    fn set_effort(&self, level: &str) -> Result<(), String> {
        if level != "auto" && !runtime::effort::CLAUDE_LEVELS.contains(&level) {
            return Err("Effort must be auto, low, medium, high, xhigh, or max".into());
        }
        let mut session = self.lock_session();
        session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|e| e.to_string())?;
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        if level != "max" {
            tools::set_config_setting("effortLevel", level)?;
        }
        let preference = (level != "auto").then(|| level.to_string());
        if let Some(rt) = session.runtime.runtime_mut() {
            rt.api_client_mut().set_reasoning_effort(preference.clone());
        }
        *self
            .reasoning_effort
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = preference;
        Ok(())
    }

    fn set_auto_compaction(&self, is_enabled: bool) -> Result<(), String> {
        let mut session = self.lock_session();
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        tools::set_config_setting("autoCompactEnabled", &is_enabled.to_string())?;
        session.runtime.set_auto_compaction(is_enabled);
        Ok(())
    }

    fn set_auth(&self, mode: AuthMode) -> Result<(), String> {
        let mut session = self.lock_session();
        session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| error.to_string())?;
        *self
            .auth_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(mode);
        let new_session = session.runtime.session().clone();
        let handle = session.handle.clone();
        self.rebuild_locked(&mut session, new_session, handle)
    }

    fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), String> {
        self.set_permission_mode_impl(mode);
        Ok(())
    }

    fn reset_session(&self) -> Result<SessionHandle, String> {
        if !self.allows_session_replacement {
            return Err("managed session identity is fixed; use start_session to create or resume a session".into());
        }
        let mut session = self.lock_session();
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        let current_model = session.runtime.session().model.clone();
        let session_state = new_cli_session_for(&session.cwd).map_err(|e| e.to_string())?;
        let handle = create_managed_session_handle_for(&session.cwd, &session_state.session_id)
            .map_err(|e| e.to_string())?;
        let mut fresh = session_state.with_persistence_path(handle.path.clone());
        fresh.model = current_model;
        self.rebuild_locked(&mut session, fresh, handle.clone())?;
        Ok(handle)
    }

    fn resume_session(&self, reference: &str) -> Result<(SessionHandle, usize), String> {
        if !self.allows_session_replacement {
            return Err("managed session identity is fixed; use start_session to create or resume a session".into());
        }
        let mut session = self.lock_session();
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        let (handle, mut loaded) = load_session_reference(reference).map_err(|e| e.to_string())?;
        let message_count = loaded.messages().len();
        // Loading a one-shot transcript into the REPL promotes it to the
        // interactive `latest` lane once the resumed session is persisted.
        loaded.mode = runtime::SessionMode::Interactive;
        // Keep the current effective model (REPL parity: the runtime model is
        // config-driven, not adopted from the resumed session).
        loaded.model.clone_from(&session.runtime.session().model);
        self.rebuild_locked(&mut session, loaded, handle.clone())?;
        Ok((handle, message_count))
    }

    fn fork_session(
        &self,
        branch: Option<String>,
    ) -> Result<(SessionHandle, usize, Option<String>), String> {
        if !self.allows_session_replacement {
            return Err("fork requires a separate managed session".into());
        }
        let mut session = self.lock_session();
        session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| error.to_string())?;
        let _scope = runtime::WorkspaceRootScope::enter(&session.cwd);
        let forked = session.runtime.fork_session(branch);
        let handle = create_managed_session_handle_for(&session.cwd, &forked.session_id)
            .map_err(|e| e.to_string())?;
        let branch_name = forked
            .fork
            .as_ref()
            .and_then(|fork| fork.branch_name.clone());
        let forked = forked.with_persistence_path(handle.path.clone());
        let message_count = forked.messages().len();
        forked
            .save_fork_to_path(session.runtime.session(), &handle.path)
            .map_err(|e| e.to_string())?;
        self.rebuild_locked(&mut session, forked, handle.clone())?;
        Ok((handle, message_count, branch_name))
    }

    fn reload_features(&self) -> Result<(), String> {
        let mut session = self.lock_session();
        session
            .runtime
            .ensure_session_persistence_allowed()
            .map_err(|error| error.to_string())?;
        let mut new_session = session.runtime.session().clone();
        new_session.clear_prompt_snapshot();
        let handle = session.handle.clone();
        self.rebuild_locked(&mut session, new_session, handle)?;
        let path = session.handle.path.clone();
        session
            .runtime
            .session()
            .save_to_path(&path)
            .map_err(|e| e.to_string())
    }

    fn run_compaction(&self) -> Result<CompactionOutcome, String> {
        let mut session = self.lock_session();
        session.abort_signal.reset();
        session.runtime.set_compaction_pending_input_tokens(0);
        let before = estimate_session_tokens(session.runtime.session());
        let run_id = runtime::CompactionProgress::started("manual", before).id;
        self.compact_cancellable_inner(
            &mut session,
            before,
            &runtime::compaction_scope::CompactionRequestScope::new(run_id),
        )
    }

    fn cancel_compaction(&self) {
        self.compaction_abort_signal.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::session_model;

    #[test]
    fn resume_model_flag_wins_and_is_used_verbatim() {
        // An explicit --model flag (already alias-resolved by the caller) is
        // used as-is on resume, regardless of what the transcript recorded.
        let resolved = session_model(Some("claude-opus-4-8"), "claude-opus-4-8");
        assert_eq!(resolved, "claude-opus-4-8");
    }

    #[test]
    fn resume_never_consults_the_session_pin() {
        // Structural guarantee: the resolver takes only the flag and the
        // config-resolved default — it has no parameter for the persisted
        // `session.model`, so a stale transcript model can never drive
        // selection. This test documents that contract at the type level; if
        // someone re-adds a `session.model` argument, it will fail to compile
        // against this call and force a review of the SSOT rule.
        let with_flag = session_model(Some("m"), "m");
        assert_eq!(with_flag, "m");
    }
}
