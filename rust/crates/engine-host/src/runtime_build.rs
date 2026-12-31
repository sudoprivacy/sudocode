//! Runtime construction below the seam.
//!
//! Home of the `ConversationRuntime` wrapper (`BuiltRuntime`), the non-session
//! `RuntimeConfig` / `RuntimePluginState` inputs threaded through construction,
//! and the `build_runtime*` chain that assembles plugins, MCP, permission
//! policy, the system prompt, and the `EngineApiClient`. Both renderers build a
//! session through here. Live plugin-hook progress rides the engine↔renderer
//! seam as `EngineEvent::HookProgress` (installed per-turn from the observer),
//! so no renderer type is named below the seam.

use std::io;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use commands::cwd_prompt_sections;
use engine_core::{AuthMode, EngineApiClient};
use plugins::{PluginLoadOutcome, PluginManager, PluginRegistry};
use runtime::{ConfigLoader, ConversationRuntime, PermissionMode, Session, SystemPrompt};
use tools::GlobalToolRegistry;

use crate::config::AllowedToolSet;
use crate::mcp::{
    build_runtime_mcp_state, session_mcp_tool_names, shutdown_mcp_ref_best_effort,
    shutdown_mcp_state_best_effort, RuntimeMcpState,
};
use crate::tool_executor::{permission_policy, CliToolExecutor};

/// What the HOST supplies to the engine, in place of a working directory.
///
/// Two hosts run this engine: the `scode` CLI on a developer's machine, and a
/// co-hosted agent inside `nexusd-cluster`. They differ in where the agent's
/// files live and what the agent is called — not in any engine behaviour — so
/// those are values a host passes, not facts the engine infers from a path.
///
/// A co-host's process directory does not identify a session. Its descriptor
/// supplies the project and identity; resources are discovered in that project.
pub struct HostContext {
    /// Instance routing is supplied by the host; foreground facts stay in the seam.
    pub runtime_observation: Option<Arc<dyn runtime::runtime_status::RuntimeObservationHost>>,
    /// Co-hosted model traffic must use the session's Nexus filesystem.
    pub require_model_mount: bool,
    /// Filesystem the file tools read and write through, and the SSOT for the
    /// root relative tool paths resolve against ([`runtime::FsBackend::working_root`]).
    ///
    /// Kernel-backed for both hosts: a co-hosted agent reaches the daemon's
    /// kernel in-process, a CLI session its own
    /// ([`crate::local_kernel::boot_session_fs`]). Which kernel is the host's
    /// choice; that there is one is not, because a hook, a permission gate and
    /// an audit row that exist for one host have to exist for the other.
    pub fs: Arc<dyn runtime::FsBackend>,
    /// Where the host reads trusted configuration and credentials, and the
    /// directory a CLI session's agent name is derived from when unconfigured.
    ///
    /// Stays on the HOST disk for both hosts, deliberately: a daemon has to
    /// read its configuration before it can serve the VFS that configuration
    /// describes. This location never stands in for the execution workspace.
    pub config_root: PathBuf,
    /// The agent's name when the host knows it. `None` means "derive it",
    /// which is what a CLI session does from its directory and config.
    pub agent_name: Option<String>,
    /// The HOST directory this session's host-side execution runs in: `bash`,
    /// `git`, and every hook that resolves `current_workspace_root()`.
    ///
    /// A reference-backed project uses the same directory for native commands
    /// and kernel file tools. A VFS-only workspace has no native directory;
    /// that host supplies a separate shell directory and describes the split.
    ///
    /// The value matters because the alternative is not "no scope" but "the
    /// daemon's scope": `current_workspace_root()` falls through to the process
    /// working directory, which every co-hosted agent on that daemon shares and
    /// which is the daemon's own checkout.
    pub shell_root: PathBuf,
    /// Where this agent's messages are sent and received, when the host owns
    /// that. `None` means "resolve it", which is what a CLI session does.
    ///
    /// A co-hosted agent's mailbox IS its identity, so it is supplied rather
    /// than derived: a second one resolved here would give `send` a different
    /// address than the one the agent receives on, and neither side can see
    /// the other's answer.
    pub mailbox: Option<Arc<runtime::mailbox::Mailbox>>,
}

impl HostContext {
    /// The CLI's shape: a session at `cwd`, on a kernel of its own.
    ///
    /// Booting a kernel here rather than handing the engine the host disk is
    /// what makes the two hosts one system: the same tools, over the same
    /// `FsBackend`, against the same VFS semantics, differing only in which
    /// kernel answers.
    ///
    /// What the session may reach is `cwd` plus the configured
    /// `additionalDirectories`, and is decided HERE rather than passed in:
    /// every path outside the mounts is refused, so a second caller with a
    /// second list would be a second answer to what a session is allowed to
    /// touch.
    pub fn for_cli_session(cwd: impl Into<PathBuf>) -> io::Result<Self> {
        let cwd = cwd.into();
        // Extra mounts beyond cwd (which boot_session_fs already covers via the
        // filesystem-root mount): `additionalDirectories` names extra working
        // dirs; `mountRoots` names extra filesystem roots (e.g. `D:\` on a
        // Windows machine with a second drive -- the cwd drive root is mounted
        // automatically, other drives are not). Both are per-machine and merge
        // into one mount list.
        let mut extra_roots = additional_directories(&cwd)?;
        extra_roots.extend(mount_roots(&cwd)?);
        // The name has to be known before the kernel is built: it is the
        // identity every syscall from this session carries, and resolving it
        // afterwards would leave the kernel's view of who is writing and the
        // prompt's claim about who this is free to disagree.
        let agent_name = agent_name_under(&cwd);
        if joins_automatically(&agent_name, &cwd) {
            crate::peer::allow_join(&agent_name);
        }
        let (fs, kernel) = crate::local_kernel::boot_session_host(&cwd, &extra_roots, &agent_name)?;
        let runtime_observation = match crate::peer::attach(&agent_name) {
            crate::peer::Peer::Disk(_) => Some(Arc::new(
                crate::local_runtime::LocalRuntimeHost::new(kernel, &agent_name)?,
            )
                as Arc<dyn runtime::runtime_status::RuntimeObservationHost>),
            crate::peer::Peer::Node(node) => Some(node.observation_host(kernel)),
        };
        Ok(Self {
            runtime_observation,
            fs,
            // The CLI's three roots are one directory: what it reads its config
            // from, what its tools address, and where its shell runs.
            shell_root: cwd.clone(),
            config_root: cwd,
            agent_name: Some(agent_name),
            mailbox: None,
            require_model_mount: false,
        })
    }

    /// A managed agent's shape: bound by its host registry, on the one backend
    /// its [`ManagedRuntimeContext`](crate::managed_context::ManagedRuntimeContext)
    /// resolved (the daemon's kernel when co-hosted).
    ///
    /// Deliberately adjacent to [`Self::for_cli_session`]: the difference between
    /// the hosts is the difference between these functions, and a reader who has
    /// to open two files to find it will not find it. Everything either host
    /// supplies is a VALUE here — no engine behaviour branches on which one is
    /// running.
    ///
    /// * `fs` — the context's backend, so the agent's writes pass the daemon's
    ///   hooks, audit trail and permission checks, and the model is reached only
    ///   through its mount (`require_model_mount`).
    /// * `config_root` — the host process's own directory. A daemon reads its
    ///   configuration before it can serve the VFS that configuration describes.
    /// * `agent_name` / `mailbox` — from the registry binding, which is the SSOT
    ///   for who this agent is. Deriving either here would let `send` address
    ///   one identity while the agent receives on another. The mailbox uses the
    ///   SAME backend as the file tools: an absolute A2A path bypasses the
    ///   workspace root, so sender and receiver are two views of one object.
    /// * `shell_root` — the native directory backing the workspace when there
    ///   is one; otherwise a per-agent host directory for VFS-only workspaces.
    pub fn for_managed(ctx: &crate::managed_context::ManagedRuntimeContext) -> io::Result<Self> {
        let name = &ctx.desc.name;
        let shell_root = ctx
            .shell_root
            .clone()
            .unwrap_or_else(|| cohost_shell_root(name));
        std::fs::create_dir_all(&shell_root)?;
        Ok(Self {
            runtime_observation: ctx.runtime_observation.clone(),
            fs: Arc::clone(&ctx.fs),
            shell_root,
            config_root: std::env::current_dir()?,
            agent_name: Some(name.clone()),
            mailbox: Some(ctx.mailbox()),
            require_model_mount: true,
        })
    }

    /// The name this agent answers to.
    ///
    /// One definition rather than the two identical blocks this replaces: the
    /// name feeds both the A2A prompt section and `send` routing, and a
    /// disagreement between them is an agent that describes itself as one peer
    /// and delivers as another.
    #[must_use]
    pub fn resolved_agent_name(&self) -> String {
        match &self.agent_name {
            Some(name) => name.clone(),
            None => agent_name_under(&self.config_root),
        }
    }
}

/// `<config home>/agents/<name>/shell` — a co-hosted agent's own host-side
/// directory.
///
/// Under the config home rather than a temp directory because it is the agent's,
/// not the run's: an agent respawned onto the same identity comes back to the
/// files it left. Per AGENT, not per pid, for the same reason.
fn cohost_shell_root(agent_name: &str) -> PathBuf {
    runtime::default_config_home()
        .join("agents")
        .join(agent_name)
        .join("shell")
}

/// Directories a session may reach beyond the cwd's drive root, from the
/// `additionalDirectories` configuration key. See [`string_list_config`] for
/// the parse contract.
#[inline]
fn additional_directories(root: &Path) -> io::Result<Vec<PathBuf>> {
    string_list_config(root, "additionalDirectories")
}

/// Filesystem roots to mount beyond the cwd's own drive root, from the
/// `mountRoots` configuration key. Per-machine: the cwd drive root is mounted
/// automatically, so this exists for the Windows case of a second drive
/// (`D:\`) a session also needs. Empty on the common single-root setup and on
/// unix, where the one `/` root already covers everything.
#[inline]
fn mount_roots(root: &Path) -> io::Result<Vec<PathBuf>> {
    string_list_config(root, "mountRoots")
}

/// Parse a configuration key whose value is a list of paths, shared by
/// [`additional_directories`] and [`mount_roots`].
///
/// A malformed value is an error rather than an empty list: these keys exist to
/// widen what a session can reach, so silently ignoring one would present the
/// mount miss as if the directory were forbidden -- with the setting that was
/// meant to allow it sitting right there, apparently applied. A key that is
/// absent is a legitimate empty list; only a present-but-wrong-shape value is
/// the error.
#[inline]
fn string_list_config(root: &Path, key: &str) -> io::Result<Vec<PathBuf>> {
    let config = ConfigLoader::default_for(root)
        .load()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    let Some(value) = config.get(key).cloned() else {
        return Ok(Vec::new());
    };
    let malformed = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{key} must be a list of directory paths"),
        )
    };
    value
        .as_array()
        .ok_or_else(malformed)?
        .iter()
        .map(|entry| entry.as_str().map(PathBuf::from).ok_or_else(malformed))
        .collect()
}

/// The agent name a session under `root` answers to: what the configuration
/// there says, else what [`runtime::mailbox::local_agent_name`] derives from
/// the directory itself.
#[must_use]
pub fn agent_name_under(root: &Path) -> String {
    let loader = ConfigLoader::default_for(root);
    if let Some(name) = configured_agent_name(&loader) {
        return name;
    }
    // No configured name: mint one from the workspace and persist it, so this
    // identity is stable across restarts instead of being re-derived every boot
    // (a re-derivation drifts when the path spelling changes — e.g. Windows
    // `\\?\` vs plain — leaving a trail of stale presence dirs). This is the
    // native analog of nexus minting the name at auth. Best-effort: if the
    // write fails we still return the derived name for this boot.
    let minted = runtime::mailbox::local_agent_name(None, root);
    // Where the project settings are the user's own (the home directory, by
    // default), saving the name would hand it to every unconfigured workspace.
    if !settings_are_shared(root) {
        let _ = loader.set_agent_name(&minted);
    }
    minted
}

/// Whether the workspace under `root` keeps its settings in the user's own
/// settings files, which every workspace without its own inherits: the home
/// directory by default, or wherever the configuration directories point.
#[must_use]
pub fn settings_are_shared(root: &Path) -> bool {
    // Spell both sides from their nearest existing ancestor: the settings
    // directory may not exist yet, and a canonical root (`\\?\C:\...` on
    // Windows) must still match a plain home path.
    let located = |path: &Path| {
        let mut ancestor = path;
        let mut rest = Vec::new();
        loop {
            if let Ok(canonical) = std::fs::canonicalize(ancestor) {
                return rest
                    .iter()
                    .rev()
                    .fold(canonical, |path, part| path.join(part));
            }
            match (ancestor.parent(), ancestor.file_name()) {
                (Some(parent), Some(name)) => {
                    rest.push(name.to_os_string());
                    ancestor = parent;
                }
                _ => return path.to_path_buf(),
            }
        }
    };
    let entries = ConfigLoader::default_for(root).discover();
    let user: Vec<PathBuf> = entries
        .iter()
        .filter(|entry| entry.source == runtime::ConfigSource::User)
        .map(|entry| located(&entry.path))
        .collect();
    entries
        .iter()
        .filter(|entry| entry.source != runtime::ConfigSource::User)
        .any(|entry| user.contains(&located(&entry.path)))
}

/// Only the identity derived from this workspace's own path joins a node
/// without being asked. A configured `agentName` may come from the repository,
/// and a workspace whose settings are the user's own sets every unconfigured
/// workspace's defaults, so neither is claimed automatically.
fn joins_automatically(agent_name: &str, cwd: &Path) -> bool {
    agent_name == runtime::mailbox::local_agent_name(None, cwd) && !settings_are_shared(cwd)
}

/// Every settings file that sets an `agentName` for the workspace under
/// `root`, lowest precedence first.
#[must_use]
pub fn agent_name_sources(root: &Path) -> Vec<PathBuf> {
    ConfigLoader::default_for(root)
        .discover()
        .into_iter()
        .filter(|entry| {
            std::fs::read(&entry.path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .is_some_and(|settings| {
                    settings["agentName"]
                        .as_str()
                        .is_some_and(|name| !name.trim().is_empty())
                })
        })
        .map(|entry| entry.path)
        .collect()
}

/// The name [`agent_name_under`] would answer to, without persisting it.
#[must_use]
pub fn peek_agent_name_under(root: &Path) -> String {
    configured_agent_name(&ConfigLoader::default_for(root))
        .unwrap_or_else(|| runtime::mailbox::local_agent_name(None, root))
}

fn configured_agent_name(loader: &ConfigLoader) -> Option<String> {
    let configured = loader.load().ok().and_then(|rc| {
        rc.get("agentName")
            .and_then(|v| v.as_str().map(str::to_string))
    })?;
    let name = configured.trim();
    (!name.is_empty()).then(|| name.to_string())
}

// === moved from rusty-sudocode-cli/src/main.rs (CORE cluster extraction) ===

pub struct RuntimePluginState {
    pub feature_config: runtime::RuntimeFeatureConfig,
    pub tool_registry: GlobalToolRegistry,
    pub plugin_registry: PluginRegistry,
    pub plugin_load_outcome: PluginLoadOutcome,
    pub mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
}

/// Groups the non-session parameters threaded through the `build_runtime*`
/// call chain so that adding a new knob only touches one struct instead of
/// 3-4 function signatures and 10+ call sites.
#[derive(Clone)]
pub struct RuntimeConfig {
    pub model: String,
    pub system_prompt: SystemPrompt,
    pub enable_tools: bool,
    pub allowed_tools: Option<AllowedToolSet>,
    pub permission_mode: PermissionMode,
    pub auth_mode: AuthMode,
    pub sudocode_config: engine_core::SudoCodeConfig,
    /// Whether this session uses memory at all. Set from
    /// `_meta.sudocode.memory` on an ACP session; `MemoryMode::Enabled`
    /// (the default) everywhere else. It reaches the permission policy here;
    /// the prompt side is applied by the caller's `system_prompt`.
    pub memory: runtime::memory::MemoryMode,
}

pub struct BuiltRuntime {
    pub(crate) agent_directory: runtime::attention::AgentDirectoryReader,
    runtime: Option<ConversationRuntime<EngineApiClient, CliToolExecutor>>,
    plugin_registry: PluginRegistry,
    plugin_load_outcome: PluginLoadOutcome,
    plugins_active: bool,
    mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    mcp_active: bool,
}

impl BuiltRuntime {
    /// Take the engine out, leaving the shell behind.
    ///
    /// For a host that drives the runtime itself rather than borrowing it per
    /// turn — the co-host hands it to the mailbox loop. The SHELL must outlive
    /// that loop: its `Drop` shuts down MCP servers and plugins, so dropping it
    /// at spawn time would tear those down under a still-running agent.
    pub fn take_runtime(
        &mut self,
    ) -> Option<ConversationRuntime<EngineApiClient, CliToolExecutor>> {
        self.runtime.take()
    }

    pub fn new(
        agent_directory: runtime::attention::AgentDirectoryReader,
        runtime: ConversationRuntime<EngineApiClient, CliToolExecutor>,
        plugin_registry: PluginRegistry,
        plugin_load_outcome: PluginLoadOutcome,
        mcp_state: Option<Arc<Mutex<RuntimeMcpState>>>,
    ) -> Self {
        Self {
            agent_directory,
            runtime: Some(runtime),
            plugin_registry,
            plugin_load_outcome,
            plugins_active: true,
            mcp_state,
            mcp_active: true,
        }
    }

    #[must_use]
    pub fn with_hook_abort_signal(mut self, hook_abort_signal: runtime::HookAbortSignal) -> Self {
        let runtime = self
            .runtime
            .take()
            .expect("runtime should exist before installing hook abort signal");
        self.runtime = Some(runtime.with_hook_abort_signal(hook_abort_signal));
        self
    }

    #[must_use]
    pub fn with_session_known_date(mut self, date: impl Into<String>) -> Self {
        let runtime = self
            .runtime
            .take()
            .expect("runtime should exist before overriding session known date");
        self.runtime = Some(runtime.with_session_known_date(date));
        self
    }

    #[must_use]
    pub fn with_session_known_model(mut self, model: impl Into<String>) -> Self {
        let runtime = self
            .runtime
            .take()
            .expect("runtime should exist before overriding session known model");
        self.runtime = Some(runtime.with_session_known_model(model));
        self
    }

    /// Set the trace ID for the next request.
    pub fn set_trace_id(&mut self, trace_id: impl Into<String>) {
        if let Some(ref mut runtime) = self.runtime {
            runtime.set_trace_id(trace_id);
        }
    }

    pub fn plugin_load_outcome(&self) -> &PluginLoadOutcome {
        &self.plugin_load_outcome
    }

    /// Mutable access to the wrapped `ConversationRuntime` (the `runtime` field
    /// stays private so `Drop` remains the sole owner of teardown). `None` only
    /// in the impossible window before construction / after a `take`.
    pub fn runtime_mut(
        &mut self,
    ) -> Option<&mut ConversationRuntime<EngineApiClient, CliToolExecutor>> {
        self.runtime.as_mut()
    }

    /// Shared access to the wrapped `ConversationRuntime`.
    pub fn runtime_ref(&self) -> Option<&ConversationRuntime<EngineApiClient, CliToolExecutor>> {
        self.runtime.as_ref()
    }

    /// The engine-side MCP state, if any MCP servers are running for this
    /// session. Backs the seam's `/mcp` action dispatch.
    pub fn mcp_state(&self) -> Option<&Arc<Mutex<RuntimeMcpState>>> {
        self.mcp_state.as_ref()
    }

    fn shutdown_plugins(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.plugins_active {
            self.plugin_registry.shutdown()?;
            self.plugins_active = false;
        }
        Ok(())
    }

    fn shutdown_mcp(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.mcp_active {
            if let Some(mcp_state) = &self.mcp_state {
                mcp_state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .shutdown()?;
            }
            self.mcp_active = false;
        }
        Ok(())
    }

    /// Returns a reference to the session tracer, if available.
    pub fn session_tracer(&self) -> Option<&telemetry::SessionTracer> {
        self.runtime
            .as_ref()
            .expect("runtime should exist while built runtime is alive")
            .api_client()
            .session_tracer()
    }
}

impl Deref for BuiltRuntime {
    type Target = ConversationRuntime<EngineApiClient, CliToolExecutor>;

    fn deref(&self) -> &Self::Target {
        self.runtime
            .as_ref()
            .expect("runtime should exist while built runtime is alive")
    }
}

impl DerefMut for BuiltRuntime {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.runtime
            .as_mut()
            .expect("runtime should exist while built runtime is alive")
    }
}

impl Drop for BuiltRuntime {
    fn drop(&mut self) {
        let _ = self.shutdown_mcp();
        let _ = self.shutdown_plugins();
    }
}

pub fn plugin_load_outcome_for_cwd(
    cwd: &Path,
) -> Result<PluginLoadOutcome, Box<dyn std::error::Error>> {
    let loader = ConfigLoader::default_for(cwd);
    let runtime_config = loader.load()?;
    let plugin_manager = build_plugin_manager(cwd, &loader, &runtime_config);
    Ok(plugin_manager.plugin_registry_report()?.load_outcome())
}

pub fn build_runtime_plugin_state_with_loader(
    cwd: &Path,
    loader: &ConfigLoader,
    runtime_config: &runtime::RuntimeConfig,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
) -> Result<RuntimePluginState, Box<dyn std::error::Error>> {
    // Surface the settings `experimental` section to the process-global
    // experiments registry BEFORE anything consults a flag (the MCP gate
    // below is one consumer). First call wins; ACP session rebuilds
    // against the same config are no-ops.
    runtime::experiments::init_config_flags(runtime_config.experiments().clone());
    let plugin_manager = build_plugin_manager(cwd, loader, runtime_config);
    let plugin_registry_report = plugin_manager.plugin_registry_report()?;
    let plugin_load_outcome = plugin_registry_report.load_outcome();
    let plugin_registry = plugin_registry_report.into_registry()?;
    let plugin_hook_config =
        runtime_hook_config_from_plugin_hooks(plugin_registry.projected_hooks()?);
    let feature_config = runtime_config
        .feature_config()
        .clone()
        .with_hooks(runtime_config.hooks().merged(&plugin_hook_config));
    let tool_registry = GlobalToolRegistry::with_plugin_tools(plugin_registry.aggregated_tools()?)?;
    let (mcp_state, mut runtime_tools) =
        build_runtime_mcp_state(runtime_config, &plugin_load_outcome, session_mcp)?;
    if crate::vault_available() {
        runtime_tools.extend(crate::vault::definitions());
    }
    let tool_registry = match tool_registry.with_runtime_tools(runtime_tools) {
        Ok(tool_registry) => tool_registry,
        Err(error) => {
            shutdown_mcp_state_best_effort(&mcp_state);
            return Err(Box::new(std::io::Error::other(error)));
        }
    };
    Ok(RuntimePluginState {
        feature_config,
        tool_registry,
        plugin_registry,
        plugin_load_outcome,
        mcp_state,
    })
}

#[must_use]
pub fn build_plugin_manager(
    cwd: &Path,
    loader: &ConfigLoader,
    runtime_config: &runtime::RuntimeConfig,
) -> PluginManager {
    let plugin_config = runtime_config
        .plugins()
        .to_plugin_manager_config(cwd, loader.config_home());
    PluginManager::new(plugin_config)
}

pub(crate) fn runtime_hook_config_from_plugin_hooks(
    hooks: plugins::ProjectedPluginHooks,
) -> runtime::RuntimeHookConfig {
    runtime::RuntimeHookConfig::new_with_sources(
        hooks
            .pre_tool_use
            .into_iter()
            .map(|entry| (entry.command, entry.plugin_id))
            .collect(),
        hooks
            .post_tool_use
            .into_iter()
            .map(|entry| (entry.command, entry.plugin_id))
            .collect(),
        hooks
            .post_tool_use_failure
            .into_iter()
            .map(|entry| (entry.command, entry.plugin_id))
            .collect(),
    )
}

/// The one place the post-build tail every engine-side runtime (re)build shares
/// lives: build the runtime for `session` under `handle_id`, install the hook
/// abort signal, then apply reasoning-effort + `thinking` config. Callers own
/// the `RuntimeConfig` assembly (their config sources differ) and the
/// surrounding save/tracer logic; this collapses the identical ~15-line tail
/// that had been copied across `SessionEngine::build` / `rebuild_locked` /
/// `set_model_impl` and `AcpCliAgent::build_session` / `handle_acp_model_switch`.
/// The workspace-root scope must already be active for `cwd`.
#[allow(clippy::too_many_arguments)]
pub fn build_engine_runtime(
    host: &HostContext,
    session: Session,
    handle_id: &str,
    config: RuntimeConfig,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
    abort_signal: runtime::HookAbortSignal,
    reasoning_effort: Option<String>,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    build_engine_runtime_with_denylist(
        host,
        session,
        handle_id,
        config,
        session_mcp,
        abort_signal,
        reasoning_effort,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_engine_runtime_with_denylist(
    host: &HostContext,
    session: Session,
    handle_id: &str,
    config: RuntimeConfig,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
    abort_signal: runtime::HookAbortSignal,
    reasoning_effort: Option<String>,
    disallowed_tools: Option<AllowedToolSet>,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    let mut runtime = build_runtime_for_host_with_denylist(
        host,
        session,
        handle_id,
        config,
        session_mcp,
        disallowed_tools,
    )?;
    runtime = runtime.with_hook_abort_signal(abort_signal);
    if let Some(rt) = runtime.runtime.as_mut() {
        let settings = ConfigLoader::default_for(&host.config_root).load()?;
        rt.api_client_mut().set_reasoning_effort(
            reasoning_effort.or_else(|| settings.effort_level().map(str::to_string)),
        );
        let thinking = settings.thinking();
        rt.api_client_mut().set_thinking_enabled(thinking);
        rt.set_auto_compaction(settings.auto_compact_enabled());
    }
    Ok(runtime)
}

pub fn build_runtime_for_host(
    host: &HostContext,
    session: Session,
    session_id: &str,
    config: RuntimeConfig,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    build_runtime_for_host_with_denylist(host, session, session_id, config, session_mcp, None)
}

pub fn build_runtime_for_host_with_denylist(
    host: &HostContext,
    mut session: Session,
    session_id: &str,
    config: RuntimeConfig,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
    disallowed_tools: Option<AllowedToolSet>,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    let loader = ConfigLoader::default_for(&host.config_root);
    let file_config = loader.load()?;
    runtime::experiments::init_config_flags(file_config.experiments().clone());
    session.activate_persistence()?;
    let runtime_plugin_state = build_runtime_plugin_state_with_loader(
        &host.config_root,
        &loader,
        &file_config,
        session_mcp,
    )?;
    build_runtime_with_plugin_state(
        host,
        session,
        session_id,
        config,
        runtime_plugin_state,
        session_mcp,
        disallowed_tools,
    )
}

fn runtime_prompt_snapshot(
    host: &HostContext,
    session: &Session,
    mut desired: runtime::SessionPromptSnapshot,
    deferred_section: String,
    plugin_load_outcome: &PluginLoadOutcome,
    peer: Option<&crate::peer::Peer>,
) -> runtime::SessionPromptSnapshot {
    let system_prompt = if let Some(snapshot) = session.prompt_snapshot().filter(|snapshot| {
        snapshot.compatible_with(
            &desired.prompt,
            desired.memory_enabled,
            &desired.workspace_root,
            &desired.agent_name,
        ) && snapshot
            .prompt
            .dynamic_sections()
            .iter()
            .find(|section| section.starts_with("<available-deferred-tools>"))
            .map(String::as_str)
            == (!deferred_section.is_empty()).then_some(deferred_section.as_str())
    }) {
        snapshot.resumed_prompt()
    } else {
        let mut system_prompt = desired.prompt.clone();
        // The cwd-derived sections — the skills listing (so the model can name and
        // load a skill without the user knowing it exists, plugin-provided roots
        // included via `plugin_load_outcome`) and the `<available-agent-types>`
        // catalog (so it knows what to pass as `agent_spawn`'s `agent`). Shared
        // with the `scode system-prompt` preview via `commands::cwd_prompt_sections`
        // so the two cannot drift.
        //
        // The catalog lives here and NOT in `agent_spawn`'s description because
        // that description sits in the cached tools block while this list changes
        // whenever a `.md` agent is added — see `runtime::agent_types` for the
        // cache measurement behind the split.
        //
        // This runs for the REPL, `--print`, and ACP sessions alike: they all land
        // in this function via `build_runtime_for_host`.
        //
        // Discover resources where commands and the Skill tool resolve them.
        // Trusted daemon credentials continue to use config_root; a project's
        // installed skills belong to the session's actual project directory.
        system_prompt.extend_dynamic_sections(cwd_prompt_sections(
            &host.shell_root,
            Some(plugin_load_outcome),
        ));
        // Deferred tools listing: inject `<available-deferred-tools>` so the
        // model knows which tools exist beyond the core set visible in the API
        // `tools` array. Discovery via ToolSearch, direct execution by name.
        if !deferred_section.is_empty() {
            system_prompt.append_dynamic_section(deferred_section);
        }
        // A2A: teach the model its identity and that only `send` reaches a peer.
        // A host that supplied its own mailbox adds the same section itself.
        if let Some(peer) = peer {
            system_prompt.append_dynamic_section(peer.prompt_section());
        }
        system_prompt
    };
    desired.prompt = system_prompt;
    desired
}

fn configure_response_archive(
    mut client: EngineApiClient,
    session: &Session,
    feature_config: &runtime::RuntimeFeatureConfig,
) -> EngineApiClient {
    // A restored model may replay protected tool results even if the new
    // prompt has no managed services. History never restores dispatch rights.
    if session.restricted_history() {
        if let Some(tracer) = client.session_tracer() {
            tracer.restrict_content();
        }
        return client;
    }
    match runtime::response_archive::SessionResponseArchive::for_session(
        session,
        feature_config.response_recording(),
    ) {
        Ok(Some(archive)) => client = client.with_response_archive(archive),
        Ok(None) => {}
        Err(error) => {
            if let Some(tracer) = client.session_tracer() {
                tracer.record(
                    "response_capture_unavailable",
                    serde_json::Map::from_iter([(
                        "reason".into(),
                        serde_json::Value::String(error.to_string()),
                    )]),
                );
            }
        }
    }
    client
}

fn extend_session_tools(
    config: &mut RuntimeConfig,
    mcp_state: Option<&Mutex<RuntimeMcpState>>,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
    peer: Option<&crate::peer::Peer>,
) {
    // per-session injected MCP tools bypass the global --allowed-tools gate:
    // they are explicitly requested for this session and their names are only
    // known at runtime, so add their qualified names to the allow-list when
    // one is active. The prefix uses `runtime::mcp_tool_prefix`, which
    // normalizes server names the same way the tool index does (e.g.
    // `github.com` -> `mcp__github_com__`), so non-alphanumeric server names
    // are matched correctly.
    if let Some(allowed) = config.allowed_tools.as_mut() {
        if let Some(mcp_state) = mcp_state {
            let tools = mcp_state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .tools_with_server();
            allowed.extend(session_mcp_tool_names(tools, session_mcp));
        }
    }
    // nexus A2A: when configured, keep the peer-reply tool available even under
    // an explicit --allowedTools restriction (absent a restriction it is
    // already advertised). Its network handler is the CliToolExecutor intercept
    // wired below; the co-host advertises the same tool the same way. The tool
    // exists either way — absent A2A it delivers to the workspace mailbox — so
    // this line controls reachability under a restriction, nothing more.
    if peer.is_some_and(crate::peer::Peer::is_node) {
        if let Some(allowed) = config.allowed_tools.as_mut() {
            allowed.extend(["send".to_string()]);
        }
    }
}

fn cleanup_mcp_on_error<T, E>(
    result: Result<T, E>,
    mcp_state: Option<&Mutex<RuntimeMcpState>>,
) -> Result<T, E> {
    result.inspect_err(|_| shutdown_mcp_ref_best_effort(mcp_state))
}

fn session_api_client(
    host: &HostContext,
    session_id: &str,
    config: &RuntimeConfig,
    tool_registry: &GlobalToolRegistry,
    peer: Option<&crate::peer::Peer>,
) -> Result<EngineApiClient, Box<dyn std::error::Error>> {
    EngineApiClient::new_with_access(
        session_id,
        &config.sudocode_config,
        &config.model,
        config.auth_mode,
        tool_registry.clone(),
        config.enable_tools,
        config.allowed_tools.clone(),
        |uses_mount| {
            Ok(engine_core::ModelAccess {
                fs: match (peer, uses_mount) {
                    (Some(crate::peer::Peer::Node(node)), true) => node.fs()?,
                    _ => Arc::clone(&host.fs),
                },
                require_mount: host.require_model_mount,
            })
        },
    )
}

fn prompt_inputs(
    host: &HostContext,
    config: &RuntimeConfig,
) -> std::io::Result<runtime::SessionPromptSnapshot> {
    let root = host.fs.working_root()?;
    Ok(runtime::SessionPromptSnapshot {
        prompt: config.system_prompt.clone(),
        memory_enabled: config.memory.is_enabled(),
        workspace_root: runtime::fs_backend::prompt_workspace(host.fs.as_ref(), &root).to_owned(),
        agent_name: host.resolved_agent_name(),
    })
}

fn compute_api_allowed_tools(
    base_allowed_tools: Option<&AllowedToolSet>,
    disallowed_tools: Option<&AllowedToolSet>,
    tool_registry: &GlobalToolRegistry,
) -> Option<AllowedToolSet> {
    let Some(denied) = disallowed_tools.filter(|denied| !denied.is_empty()) else {
        return base_allowed_tools.cloned();
    };
    let mut effective = base_allowed_tools
        .cloned()
        .unwrap_or_else(|| tool_registry.registered_tool_names());
    effective.retain(|entry| {
        let canonical = tools::canonicalize_tool_name(entry);
        !denied.contains(entry)
            && !denied.contains(&canonical)
            && !denied
                .iter()
                .any(|d| tools::canonicalize_tool_name(d) == canonical)
    });
    Some(effective)
}

pub(crate) fn build_runtime_with_plugin_state(
    host: &HostContext,
    mut session: Session,
    session_id: &str,
    mut config: RuntimeConfig,
    runtime_plugin_state: RuntimePluginState,
    session_mcp: &std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
    disallowed_tools: Option<AllowedToolSet>,
) -> Result<BuiltRuntime, Box<dyn std::error::Error>> {
    // Persist the model in session metadata so resumed sessions can report it.
    if session.model.is_none() {
        session.model = Some(config.model.clone());
    }
    let RuntimePluginState {
        feature_config,
        tool_registry,
        plugin_registry,
        plugin_load_outcome,
        mcp_state,
    } = runtime_plugin_state;
    // Point the built-in file tools at the host's filesystem. Everything
    // above this line is identical for both hosts; this is the line that
    // decides whether a write lands on local disk or in the kernel.
    let tool_registry = tool_registry.with_fs(Arc::clone(&host.fs));
    // Select one peer namespace. A configured but unavailable node keeps a
    // mailbox that reports its errors on A2A IO; it is never an empty scope
    // that could make tools deliver to disk. Cohost injects its own mailbox.
    let peer = if host.mailbox.is_some() {
        None
    } else {
        Some(crate::peer::attach(&host.resolved_agent_name()))
    };
    extend_session_tools(
        &mut config,
        mcp_state.as_deref(),
        session_mcp,
        peer.as_ref(),
    );
    let base_allowed_tools = config.allowed_tools.clone();
    config.allowed_tools = compute_api_allowed_tools(
        base_allowed_tools.as_ref(),
        disallowed_tools.as_ref(),
        &tool_registry,
    );
    let policy = cleanup_mcp_on_error(
        permission_policy(
            config.permission_mode,
            &feature_config,
            &tool_registry,
            &host.config_root,
            config.memory,
        ),
        mcp_state.as_deref(),
    )
    .map_err(std::io::Error::other)?;
    let snapshot = runtime_prompt_snapshot(
        host,
        &session,
        prompt_inputs(host, &config)?,
        tool_registry.deferred_tools_prompt_section_for(config.allowed_tools.as_ref()),
        &plugin_load_outcome,
        peer.as_ref(),
    );
    let system_prompt = snapshot.prompt.clone();
    session.set_prompt_snapshot(snapshot);
    let mut client = cleanup_mcp_on_error(
        session_api_client(host, session_id, &config, &tool_registry, peer.as_ref()),
        mcp_state.as_deref(),
    )?;
    client = configure_response_archive(client, &session, &feature_config);
    let mut tool_executor =
        CliToolExecutor::new(base_allowed_tools, tool_registry.clone(), mcp_state.clone())
            .with_disallowed_tools(disallowed_tools);
    #[cfg(unix)]
    tool_executor.bind_vault(session_id);
    tool_executor.managed_mcp = client.managed_mcp.clone();
    tool_executor.set_runtime_observation(host.runtime_observation.clone());
    // Hand the dispatcher this session's peer mailbox, so a recipient name means
    // the same destination to the `send` tool, to a sub-agent reporting back,
    // and to the receiver tailing its own inbox.
    let mailbox = host
        .mailbox
        .clone()
        .or_else(|| peer.as_ref().map(crate::peer::Peer::mailbox));
    let agent_directory = agent_directory_reader(host, mailbox.clone());
    let description_store = mailbox
        .as_ref()
        .map(|mailbox| mailbox.description_store(mailbox.self_id()));
    if let Some(mailbox) = mailbox {
        tool_executor.set_mailbox(mailbox);
    }
    let session_tracer = client.session_tracer().cloned();
    let mut runtime = ConversationRuntime::new_with_features(
        session,
        client,
        tool_executor,
        policy,
        system_prompt,
        &feature_config,
    )
    .with_session_known_date(runtime::today_local())
    .with_session_known_model(config.model.clone());
    match description_store {
        Some(Ok(store)) => runtime.set_agent_description_store(store),
        Some(Err(error)) => tracing::warn!(%error, "peer description store unavailable"),
        None => {}
    }
    // Runtime maintenance and provider requests must share the session's
    // existing local trace sink, including signed-history recovery notices.
    if let Some(tracer) = session_tracer {
        runtime = runtime.with_session_tracer(tracer);
    }
    // Live plugin-hook progress rides the seam: the observer (the seam's
    // `engine-core` adapter) installs its `HookProgressSink` as the runtime's
    // `hook_progress_reporter` at the start of each turn, so no reporter is
    // injected here.
    cleanup_mcp_on_error(plugin_registry.initialize(), mcp_state.as_deref())?;
    Ok(BuiltRuntime::new(
        agent_directory,
        runtime,
        plugin_registry,
        plugin_load_outcome,
        mcp_state,
    ))
}

/// Keep directory reads independent of the model lock while preserving the
/// tool dispatcher's filesystem, mailbox and runtime-observation authorities.
fn agent_directory_reader(
    host: &HostContext,
    mailbox: Option<Arc<runtime::mailbox::Mailbox>>,
) -> runtime::attention::AgentDirectoryReader {
    let fs = host.fs.clone();
    let observation = host.runtime_observation.clone();
    let root = host.shell_root.clone();
    Arc::new(move || {
        let _workspace = runtime::WorkspaceRootScope::enter(&root);
        let _mailbox = mailbox.clone().map(runtime::mailbox::MailboxScope::enter);
        tools::collect_agent_directory(false, fs.as_ref(), observation.as_deref(), None)
    })
}

#[cfg(test)]
mod join_tests {
    use super::joins_automatically;

    #[test]
    fn only_the_workspace_derived_name_joins_without_being_asked() {
        let workspace = tempfile::tempdir().unwrap();
        let derived = runtime::mailbox::local_agent_name(None, workspace.path());
        assert!(joins_automatically(&derived, workspace.path()));
        // A configured name, including one a repository ships, is never claimed.
        assert!(!joins_automatically("reviewer", workspace.path()));
        let elsewhere = tempfile::tempdir().unwrap();
        assert!(!joins_automatically(&derived, elsewhere.path()));
    }

    #[test]
    fn the_home_directory_never_joins_automatically() {
        // Overridden configuration directories make home an ordinary workspace.
        let overridden = [
            "SCODE_GLOBAL_CONFIG_DIR",
            "SUDO_CODE_CONFIG_HOME",
            "SCODE_PROJECT_CONFIG_DIR",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
        let Some(home) = runtime::user_paths::home_dir().filter(|_| !overridden) else {
            return;
        };
        let derived = runtime::mailbox::local_agent_name(None, &home);
        assert!(!joins_automatically(&derived, &home));
    }
}
