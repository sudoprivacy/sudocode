//! Hosting a `sudocode` agent loop inside `nexusd-cluster` — the co-host seam.
//!
//! This is a HOST, not a second engine. It builds the same
//! `ConversationRuntime` the CLI builds, through the same
//! [`crate::build_engine_runtime`], and differs only in the values it puts in
//! its [`HostContext`]: a kernel-backed filesystem instead of local disk, the
//! descriptor's project mounts, and a mailbox that
//! is the agent's own identity.
//!
//! It lives in `engine-host` because that is where hosts live, and because the
//! engine is here: a factory in a lower crate cannot reach it without inverting
//! the dependency between `tools` and this crate.

use std::sync::Arc;

use runtime::agent_mailbox::a2a_prompt_section;
use runtime::custom_agents::{parse_string_list, SessionProfileOverrides};
use runtime::mailbox::Mailbox;
use runtime::spawn_task::cohost_shell_prompt_section;
use runtime::{PermissionMode, SystemPrompt};

use crate::config::{require_sudocode_config_for_cwd, resolve_auth_mode, AllowedToolSet};
use crate::managed_context::ManagedRuntimeContext;
use crate::runtime_build::{HostContext, RuntimeConfig};

/// Label key where `ManagedAgentService` stores the model id in the
/// descriptor's `labels` map.
const MODEL_LABEL: &str = "model";
const PERSONA_PROMPT_LABEL: &str = "persona_prompt";
const PERMISSION_MODE_LABEL: &str = "permission_mode";
const REASONING_EFFORT_LABEL: &str = "reasoning_effort";
const ALLOWED_TOOLS_LABEL: &str = "allowed_tools";
const DISALLOWED_TOOLS_LABEL: &str = "disallowed_tools";
const SKILLS_LABEL: &str = "skills";

/// Extract structured coworker profile overrides from `AgentDescriptor.labels`.
#[must_use]
pub fn profile_from_descriptor_labels(
    desc: &runtime::spawn_task::AgentDescriptor,
) -> SessionProfileOverrides {
    let non_empty = |key: &str| {
        desc.labels
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    };
    let list = |key: &str| {
        desc.labels
            .get(key)
            .map(|raw| parse_string_list(raw))
            .filter(|items| !items.is_empty())
    };
    SessionProfileOverrides {
        persona_prompt: non_empty(PERSONA_PROMPT_LABEL),
        allowed_tools: list(ALLOWED_TOOLS_LABEL),
        disallowed_tools: list(DISALLOWED_TOOLS_LABEL),
        skills: list(SKILLS_LABEL),
        permission_mode: non_empty(PERMISSION_MODE_LABEL),
        reasoning_effort: non_empty(REASONING_EFFORT_LABEL),
    }
}

/// Merge a static persona prompt into `prompt_overrides.append_system_prompt`
/// so it lands in the cacheable prompt prefix and survives runtime rebuilds.
pub fn merge_persona_prompt(
    overrides: &mut runtime::SystemPromptOverrides,
    persona_prompt: Option<&str>,
) {
    let Some(persona) = persona_prompt.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    match &mut overrides.append_system_prompt {
        Some(existing) if !existing.trim().is_empty() => {
            existing.push_str("\n\n");
            existing.push_str(persona);
        }
        _ => {
            overrides.append_system_prompt = Some(persona.to_string());
        }
    }
}

/// Parse a profile permission mode override string.
pub fn parse_profile_permission_mode(raw: &str) -> Result<PermissionMode, String> {
    match raw.trim() {
        "read-only" => Ok(PermissionMode::ReadOnly),
        "workspace-write" => Ok(PermissionMode::WorkspaceWrite),
        "danger-full-access" => Ok(PermissionMode::DangerFullAccess),
        "prompt" => Ok(PermissionMode::Prompt),
        other => Err(format!(
            "unsupported permission_mode {other:?}; expected read-only, workspace-write, danger-full-access, or prompt"
        )),
    }
}

/// Compute effective allow/deny tool sets from optional profile overrides.
#[must_use]
pub fn resolve_profile_tool_sets(
    base_allowed: Option<AllowedToolSet>,
    profile: &SessionProfileOverrides,
) -> (Option<AllowedToolSet>, Option<AllowedToolSet>) {
    let allowed = match &profile.allowed_tools {
        Some(list) if !list.is_empty() => {
            let requested: AllowedToolSet = list.iter().cloned().collect();
            Some(match base_allowed {
                Some(base) => base.intersection(&requested).cloned().collect(),
                None => requested,
            })
        }
        _ => base_allowed,
    };
    let disallowed = profile
        .disallowed_tools
        .as_ref()
        .filter(|list| !list.is_empty())
        .map(|list| list.iter().cloned().collect::<AllowedToolSet>());
    (allowed, disallowed)
}

/// Model used when the descriptor carries no `model` label.
const DEFAULT_MODEL: &str = "claude-sonnet-4-6";

/// The model a managed agent runs: its descriptor's `model` label, or the
/// default when it carries none. A label of `auto` names no model.
#[must_use]
pub fn managed_model(desc: &runtime::spawn_task::AgentDescriptor) -> String {
    desc.labels
        .get(MODEL_LABEL)
        .filter(|model| !model.is_empty() && !runtime::is_auto_model(model))
        .cloned()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

/// Why a managed session could not be prepared. The text is the host's
/// refusal message; the variants are what a protocol host must tell apart.
#[derive(Debug)]
pub enum PrepareError {
    /// A resume named a well-formed id its store confirmed was never
    /// persisted. Nothing was loaded or created.
    SessionNotFound(String),
    /// A resume named something that is not a durable session id.
    InvalidSessionId(String),
    /// Any other failure; its outcome is not a definite absence.
    Failed(String),
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SessionNotFound(message)
            | Self::InvalidSessionId(message)
            | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PrepareError {}

impl From<String> for PrepareError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Prepared transcript and host resources. A renderer supplies the initial
/// session options and adopts this into the shared `SessionEngine`.
pub struct PreparedManagedAgent {
    host: HostContext,
    session: runtime::Session,
    config: RuntimeConfig,
    profile: SessionProfileOverrides,
    abort: runtime::HookAbortSignal,
    lease: Option<crate::managed_session::SessionLease>,
}

impl PreparedManagedAgent {
    #[must_use]
    pub fn durable_session_id(&self) -> &str {
        &self.session.session_id
    }
    #[must_use]
    pub fn model(&self) -> &str {
        &self.config.model
    }
    /// Stop the host when its lifetime or durable-session admission ends.
    /// Turn cancellation uses the separate signal installed by `open`.
    #[must_use]
    pub fn abort_signal(&self) -> runtime::HookAbortSignal {
        self.abort.clone()
    }
    #[must_use]
    pub fn mailbox(&self) -> Option<Arc<Mailbox>> {
        self.host.mailbox.clone()
    }
    #[must_use]
    pub fn cwd(&self) -> std::path::PathBuf {
        self.host.shell_root.clone()
    }

    pub fn open(
        self,
        mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
    ) -> Result<crate::SessionEngine, String> {
        self.open_with_profile(
            mcp_servers,
            prompt_overrides,
            memory,
            SessionProfileOverrides::default(),
        )
    }

    pub fn open_with_profile(
        mut self,
        mcp_servers: std::collections::BTreeMap<String, runtime::ScopedMcpServerConfig>,
        mut prompt_overrides: runtime::SystemPromptOverrides,
        memory: runtime::memory::MemoryMode,
        session_profile: SessionProfileOverrides,
    ) -> Result<crate::SessionEngine, String> {
        self.config.memory = memory;
        let persona = session_profile
            .persona_prompt
            .as_deref()
            .or(self.profile.persona_prompt.as_deref());
        merge_persona_prompt(&mut prompt_overrides, persona);
        let merged = SessionProfileOverrides {
            persona_prompt: None,
            allowed_tools: session_profile.allowed_tools.or(self.profile.allowed_tools),
            disallowed_tools: match (
                self.profile.disallowed_tools,
                session_profile.disallowed_tools,
            ) {
                (Some(mut a), Some(b)) => {
                    for item in b {
                        if !a.contains(&item) {
                            a.push(item);
                        }
                    }
                    Some(a)
                }
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            },
            skills: session_profile.skills.or(self.profile.skills),
            permission_mode: session_profile
                .permission_mode
                .or(self.profile.permission_mode),
            reasoning_effort: session_profile
                .reasoning_effort
                .or(self.profile.reasoning_effort),
        };
        let (allowed, disallowed) =
            resolve_profile_tool_sets(self.config.allowed_tools.take(), &merged);
        self.config.allowed_tools = allowed;
        self.config.disallowed_tools = disallowed;
        if let Some(ref raw_mode) = merged.permission_mode {
            self.config.permission_mode = parse_profile_permission_mode(raw_mode)?;
        }
        let engine = crate::SessionEngine::for_host_with_effort(
            self.host,
            self.session,
            self.config,
            mcp_servers,
            prompt_overrides,
            runtime::HookAbortSignal::new(),
            merged.reasoning_effort,
        )?;
        Ok(match self.lease {
            Some(lease) => engine.with_lifetime_guard(lease),
            None => engine,
        })
    }
}

/// Prepare a new (`resume_id` = `None`) or resumed managed session in `ctx`.
/// No turn loop runs here: the session renderer drives the shared engine.
pub fn prepare_managed_agent(
    ctx: &ManagedRuntimeContext,
    resume_id: Option<&str>,
) -> Result<PreparedManagedAgent, PrepareError> {
    let desc = &ctx.desc;
    // Nothing in this daemon ticks `crons.json`: the scode scheduler is the
    // `scode cron daemon` / OS-cron path, which is a CLI process. A `CronCreate`
    // here would persist an entry that either never fires or — if a `scode cron`
    // ticker happens to share this machine's config home — fires later as a
    // standalone CLI run under a different identity, in a host directory. Both
    // are worse than a refusal, so the agent is not offered the tools; the fact
    // is declared once, on the same predicate an out-of-process host sets
    // `SUDOCODE_DISABLE_CRON_TOOLS` for.
    tools::declare_no_cron_ticker(
        "this host runs the agent inside nexusd, which does not fire scode crons          — schedule the work from the cluster instead",
    );

    let model = managed_model(desc);

    // Through the same named constructor family the CLI uses, for the same
    // reason the engine is shared: the hosts' shapes sit next to each other in
    // `runtime_build`, so the difference between them is readable in one place
    // instead of assembled here and inferred there.
    let host = HostContext::for_managed(ctx)
        .map_err(|e| format!("co-host: create the agent's host-side directory: {e}"))?;

    // Kernel authorization and a user's tool approval are separate checks.
    // The session driver supplies permission and question callbacks at each turn.
    let sudocode_config = require_sudocode_config_for_cwd(&host.config_root).map_err(|e| {
        format!(
            "co-host: no usable sudocode configuration for {}: {e} — a co-hosted agent              resolves its model and credentials the way the CLI does, from              SCODE_GLOBAL_CONFIG_DIR (or ~/.nexus/sudocode) plus this daemon's working              directory",
            host.config_root.display(),
        )
    })?;
    let auth_mode = resolve_auth_mode(&model, None, &sudocode_config)
        .map_err(|e| format!("co-host: resolve auth mode for model {model:?}: {e}"))?;

    // The same A2A section every host renders, plus the one thing only this
    // host has to explain: where its shell runs.
    let mut system_prompt = SystemPrompt::default();
    system_prompt.append_dynamic_section(a2a_prompt_section(&desc.name));
    let root = host.fs.working_root().map_err(|error| error.to_string())?;
    if let Some(section) = cohost_shell_prompt_section(
        runtime::fs_backend::prompt_workspace(host.fs.as_ref(), &root),
        &host.shell_root,
    ) {
        system_prompt.append_dynamic_section(section);
    }

    let profile = profile_from_descriptor_labels(desc);
    let config = RuntimeConfig {
        model,
        system_prompt,
        enable_tools: true,
        // No allow-list by default: the full tool set is the point. Descriptor
        // labels or session profile overrides narrow it when supplied.
        allowed_tools: None,
        disallowed_tools: None,
        permission_mode: PermissionMode::Prompt,
        auth_mode,
        sudocode_config,
        memory: runtime::memory::MemoryMode::default(),
    };

    let abort = runtime::HookAbortSignal::default();
    let settings = runtime::ConfigLoader::default_for(&host.config_root)
        .load()
        .map_err(|error| format!("co-host: load runtime settings: {error}"))?;
    runtime::experiments::init_config_flags(settings.experiments().clone());
    let (session, lease) =
        crate::managed_session::prepare_session(ctx, resume_id, &config.model, abort.clone())?;
    Ok(PreparedManagedAgent {
        host,
        session,
        config,
        profile,
        abort,
        lease,
    })
}
