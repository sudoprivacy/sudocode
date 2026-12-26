//! Pluggable memory providers.
//!
//! Memory reaches the model through exactly one seam: a block of text
//! appended to the system prompt at build time. This module turns that seam
//! into a trait so backends other than the on-disk files in [`super::loader`]
//! can supply it.
//!
//! Two methods, split by *when* they run:
//!
//! - [`MemoryProvider::system_prompt_block`] is synchronous, because prompt
//!   building is. It runs once per prompt build.
//! - [`MemoryProvider::prefetch`] is async and query-scoped, meant to run in
//!   the turn loop *before* the prompt is rendered so a provider can recall
//!   against what the user just asked. Nothing calls it yet — it is declared
//!   here so the shape is fixed before backends start arriving.
//!
//! Note the asymmetry with MCP. An MCP server can expose memory as tools the
//! model chooses to call, but nothing on the MCP path writes into the system
//! prompt, so it cannot recall on the model's behalf before the model knows
//! to ask. Closing that gap is why this trait exists rather than leaving
//! memory to a well-known MCP server.

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use super::loader::{
    agent_memory_dir_for, agent_memory_dir_under, default_memory_dir_for, ensure_memory_dir_exists,
    legacy_memory_base_dir, MEMORY_DIR_ENV,
};
use super::{MemoryIndex, MemoryPromptVariant};
use crate::fs_backend::FsBackend;

/// Where a memory lookup is happening, resolved once at the call site.
///
/// Explicit and backend-owned roots are isolated. Native defaults layer project,
/// legacy project, and global memory, resolving directories once per prompt build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryContext {
    /// Working directory the session was started in, when known.
    pub cwd: Option<PathBuf>,
    /// Sub-agent type this lookup is scoped to, when the caller is a spawn.
    /// Previously this was smuggled in as a pre-computed directory; keeping
    /// it here lets a provider scope by agent without parsing a path.
    pub agent_type: Option<String>,
    /// Which edition of the auto-memory instructions the call site wants.
    pub variant: MemoryPromptVariant,
    /// Directory the fields above resolved to.
    pub memory_dir: PathBuf,
    /// Shared memory for native sessions; absent with an explicit/backend root.
    pub global_memory_dir: Option<PathBuf>,
    /// Resolve legacy disk state only inside the enabled provider.
    legacy_workspace: Option<PathBuf>,
}

impl MemoryContext {
    /// Prompt building and user-directed edits resolve exactly the same primary scope.
    #[must_use]
    pub fn for_session<'a>(
        fs: &'a dyn FsBackend,
        cwd: &Path,
        agent_type: Option<&str>,
        variant: MemoryPromptVariant,
    ) -> (Self, &'a dyn FsBackend) {
        let (memory_dir, memory_fs): (Option<PathBuf>, &dyn FsBackend) = match fs
            .managed_root(crate::fs_backend::ManagedRoot::Memory)
        {
            Some(root) => {
                let dir = match agent_type {
                    Some(agent) => crate::memory::agent_memory_dir_under(Path::new(&root), agent),
                    None => PathBuf::from(root),
                };
                (Some(dir), fs)
            }
            None => (None, crate::fs_backend::host_fs()),
        };
        let memory_ctx = Self::resolve(memory_dir.as_deref(), Some(cwd), agent_type, variant);
        (memory_ctx, memory_fs)
    }

    /// Resolve a context from the pieces a call site actually has.
    #[must_use]
    pub fn resolve(
        memory_dir: Option<&Path>,
        cwd: Option<&Path>,
        agent_type: Option<&str>,
        variant: MemoryPromptVariant,
    ) -> Self {
        let workspace = cwd.map_or_else(
            crate::workspace_root::current_workspace_root_or_default,
            Path::to_path_buf,
        );
        let dir = memory_dir.map_or_else(
            || {
                agent_type.map_or_else(
                    || default_memory_dir_for(&workspace),
                    |agent| agent_memory_dir_for(&workspace, agent),
                )
            },
            Path::to_path_buf,
        );
        let layered = memory_dir.is_none() && std::env::var_os(MEMORY_DIR_ENV).is_none();
        let scoped = |base: PathBuf| {
            agent_type.map_or_else(
                || base.join("memory"),
                |agent| agent_memory_dir_under(&base, agent),
            )
        };
        Self {
            cwd: cwd.map(Path::to_path_buf),
            agent_type: agent_type.map(str::to_string),
            variant,
            memory_dir: dir,
            global_memory_dir: layered.then(|| scoped(crate::config::default_config_home())),
            legacy_workspace: layered.then_some(workspace),
        }
    }

    #[must_use]
    pub fn memory_dir(&self) -> &Path {
        &self.memory_dir
    }
}

/// A source of remembered context for the model.
#[async_trait]
pub trait MemoryProvider: Send + Sync {
    /// Stable identifier, used in diagnostics and configuration.
    fn name(&self) -> &str;

    /// Whether this provider can run right now. A provider that needs a
    /// network service or a missing binary reports `false` and is skipped,
    /// rather than failing the prompt build.
    fn is_available(&self) -> bool {
        true
    }

    /// Text to append to the system prompt. `None` means "contribute
    /// nothing" and must not be used to signal an error.
    fn system_prompt_block(&self, ctx: &MemoryContext) -> Option<String>;

    /// Recall scoped to a query, for the turn loop to await before the
    /// prompt is rendered. Providers that only inject static context leave
    /// this at the default.
    async fn prefetch(&self, _query: &str, _ctx: &MemoryContext) -> Option<String> {
        None
    }
}

/// Whether memory participates in a unit of work at all.
///
/// This is a per-*session* switch, not a process or user setting: one
/// `scode` process serves many ACP sessions and each carries its own mode,
/// so session A can remember while session B does not. `Disabled` only
/// stands memory down — nothing on disk is read, written or removed, so
/// re-enabling restores the same entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryMode {
    /// The default: the on-disk [`FileMemoryProvider`].
    #[default]
    Enabled,
    /// [`DisabledMemoryProvider`]: no prompt block, no directory touched.
    Disabled,
}

impl MemoryMode {
    /// The provider this mode selects, reading through `fs`. The one place the
    /// mapping lives, so a call site chooses a mode and never a provider.
    ///
    /// The filesystem is the provider's, not the context's: where memory lives
    /// is a value a caller resolves, but reading it is this provider's own
    /// behaviour, and a co-hosted agent's files are reachable only through the
    /// backend that serves its VFS.
    #[must_use]
    pub fn provider<'fs>(self, fs: &'fs dyn FsBackend) -> Box<dyn MemoryProvider + 'fs> {
        match self {
            Self::Enabled => Box::new(FileMemoryProvider::new(fs)),
            Self::Disabled => Box::new(DisabledMemoryProvider::new()),
        }
    }

    #[must_use]
    pub fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// The stored provider: `MEMORY.md` plus one file per entry, rendered whole.
///
/// "On disk" only for a host session — the files are wherever `fs` keeps them,
/// which for a co-hosted agent is its own subtree of the VFS.
#[derive(Clone, Copy)]
pub struct FileMemoryProvider<'fs> {
    fs: &'fs dyn FsBackend,
}

impl<'fs> FileMemoryProvider<'fs> {
    #[must_use]
    pub fn new(fs: &'fs dyn FsBackend) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl MemoryProvider for FileMemoryProvider<'_> {
    // The trait deliberately returns `&str` rather than `&'static str`: a
    // provider fronting an MCP server takes its name from configuration and
    // cannot hand back a literal. This impl happens to have one.
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "file"
    }

    fn system_prompt_block(&self, ctx: &MemoryContext) -> Option<String> {
        let dir = ctx.memory_dir();
        ensure_memory_dir_exists(dir, self.fs);
        // Always render, even with zero entries: the block carries the
        // auto-memory instructions telling the model where to write.
        let index = MemoryIndex::load(dir, self.fs).unwrap_or_else(|_| MemoryIndex {
            directory: dir.to_path_buf(),
            ..Default::default()
        });
        let legacy = ctx
            .legacy_workspace
            .as_deref()
            .and_then(legacy_memory_base_dir)
            .map(|base| {
                ctx.agent_type.as_deref().map_or_else(
                    || base.join("memory"),
                    |agent| agent_memory_dir_under(&base, agent),
                )
            });
        let mut fallbacks = Vec::new();
        for extra in [legacy.as_deref(), ctx.global_memory_dir.as_deref()]
            .into_iter()
            .flatten()
        {
            if extra != dir
                && !fallbacks
                    .iter()
                    .any(|index: &MemoryIndex| index.directory == extra)
            {
                if let Ok(index) = MemoryIndex::load(extra, self.fs) {
                    fallbacks.push(index);
                }
            }
        }
        Some(index.render_scoped_for_prompt_with(
            dir,
            ctx.variant,
            &fallbacks,
            ctx.global_memory_dir.as_deref(),
        ))
    }
}

/// The provider a session with memory switched off runs on: it contributes
/// nothing and touches nothing.
///
/// It exists so "this session does not use memory" is expressed once, at the
/// seam every backend already goes through, instead of as an `if` at each
/// call site that reads or writes memory.
///
/// On the `None` it returns from [`MemoryProvider::system_prompt_block`]: the
/// trait reserves `None` for "contribute nothing" and forbids using it to
/// signal an error, and "contribute nothing" is exactly — and only — what is
/// meant here, so the contract is honoured rather than stretched. The
/// neighbouring [`MemoryProvider::is_available`] would be the dishonest
/// choice: it reports that a backend *cannot* run (an unreachable service, a
/// missing binary), which is a different claim from a caller having asked for
/// silence.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisabledMemoryProvider;

impl DisabledMemoryProvider {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl MemoryProvider for DisabledMemoryProvider {
    #[allow(clippy::unnecessary_literal_bound)]
    fn name(&self) -> &str {
        "disabled"
    }

    /// Contributes no block — and, unlike [`FileMemoryProvider`], does not
    /// call `ensure_memory_dir_exists`, so a disabled session leaves no trace
    /// on disk even when the directory does not exist yet.
    fn system_prompt_block(&self, _ctx: &MemoryContext) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_backend::StdFsBackend;
    use crate::memory::ENV_LOCK;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Same hand-rolled helper the sibling `loader` tests use; the crate has
    // no `tempfile` dev-dependency and this change does not add one.
    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("runtime-memory-provider-{prefix}-{nanos}"));
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn explicit_dir_wins_over_cwd_and_agent() {
        let dir = temp_dir("explicit");
        let ctx = MemoryContext::resolve(
            Some(&dir),
            Some(Path::new("/some/cwd")),
            Some("x"),
            MemoryPromptVariant::Compact,
        );
        assert_eq!(ctx.memory_dir(), dir.as_path());
        assert_eq!(ctx.agent_type.as_deref(), Some("x"));
    }

    #[test]
    fn agent_type_scopes_under_agent_memory() {
        // HOME is process-global and other tests move it; hold the lock
        // across both the resolve and the expectation.
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cwd = temp_dir("agent-cwd");
        let ctx =
            MemoryContext::resolve(None, Some(&cwd), Some("explore"), MemoryPromptVariant::Full);
        assert_eq!(ctx.memory_dir(), agent_memory_dir_for(&cwd, "explore"));
    }

    #[test]
    fn no_agent_type_uses_project_scoped_dir() {
        // HOME is process-global and other tests move it; hold the lock
        // across both the resolve and the expectation.
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cwd = temp_dir("project-cwd");
        let ctx = MemoryContext::resolve(None, Some(&cwd), None, MemoryPromptVariant::Compact);
        assert_eq!(ctx.memory_dir(), default_memory_dir_for(&cwd));
    }

    #[test]
    fn file_provider_renders_instructions_when_empty() {
        let dir = temp_dir("empty");
        let ctx = MemoryContext::resolve(Some(&dir), None, None, MemoryPromptVariant::Compact);
        let block = FileMemoryProvider::new(&StdFsBackend)
            .system_prompt_block(&ctx)
            .expect("file provider always contributes a block");
        assert!(block.contains("# auto memory"), "block was: {block}");
    }

    #[test]
    fn file_provider_honors_the_variant() {
        let dir = temp_dir("variant");
        let compact = MemoryContext::resolve(Some(&dir), None, None, MemoryPromptVariant::Compact);
        let full = MemoryContext::resolve(Some(&dir), None, None, MemoryPromptVariant::Full);
        let provider = FileMemoryProvider::new(&StdFsBackend);
        let compact_block = provider.system_prompt_block(&compact).expect("compact");
        let full_block = provider.system_prompt_block(&full).expect("full");
        assert!(
            full_block.len() > compact_block.len(),
            "full edition should be longer: {} vs {}",
            full_block.len(),
            compact_block.len()
        );
    }

    #[test]
    fn file_provider_renders_entries() {
        let dir = temp_dir("entries");
        fs::write(
            dir.join("thing.md"),
            "---\nname: thing\ndescription: a thing\nmetadata:\n  type: project\n---\n\nbody text\n",
        )
        .expect("write entry");
        let ctx = MemoryContext::resolve(Some(&dir), None, None, MemoryPromptVariant::Compact);
        let block = FileMemoryProvider::new(&StdFsBackend)
            .system_prompt_block(&ctx)
            .expect("file provider always contributes a block");
        assert!(block.contains("body text"), "block was: {block}");
    }
}
