#![allow(
    clippy::doc_markdown,
    clippy::manual_string_new,
    clippy::match_same_arms,
    clippy::result_large_err,
    clippy::too_many_lines,
    clippy::uninlined_format_args,
    clippy::unneeded_struct_pattern,
    clippy::unnecessary_wraps,
    clippy::unused_self
)]
mod background_completion;
mod bash_mode;
mod cancel;
mod cli;
mod clipboard_image;
mod init;
mod input_queue;
mod render;
mod render_engine;
mod repl_prompts;
mod repl_ui;
mod startup;
mod stderr_capture;
mod vault;
mod windows_console;

use crate::render::TextRole;
use engine_core::{
    EngineCommand, EngineDelegate, EngineEvent, EngineHandle, EngineSession, TurnComplete,
};
use render_engine::{EngineEventRenderer, RenderOutcome};
use repl_prompts::{
    cancel_pending_question_answer, consume_pending_question_answer, PendingQuestionAnswer,
    SessionPrompts,
};

use std::env;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use engine_core::AuthMode;

use cli::args::{
    default_permission_mode, format_unknown_slash_command, load_sudocode_config_for_current_dir,
    parse_args_with_prompt_overrides, permission_mode_from_label, require_sudocode_config_for_cwd,
    AllowedToolSet, CliAction, CliOutputFormat, LocalHelpTopic,
};
use cli::export::{
    collect_session_prompt_history, parse_history_count, render_export_text,
    render_prompt_history_report, resolve_export_path, run_export, truncate_for_prompt,
};
use cli::format::{
    format_account_report, format_account_switch_report, format_auth_report,
    format_auth_switch_report, format_auto_compaction_notice, format_bughunter_report,
    format_commit_preflight_report, format_commit_skipped_report, format_compact_report,
    format_compaction_notice, format_context_report, format_cost_report, format_issue_report,
    format_model_report, format_model_switch_report, format_permission_prompt_box,
    format_permissions_report, format_permissions_switch_report, format_pr_report,
    format_resume_report, format_sandbox_report, format_ultraplan_report, render_version_report,
    turn_status_line, turn_status_line_with_context_estimate, TurnStatus,
};
use cli::git::{
    enforce_broad_cwd_policy, git_output, parse_git_status_branch, parse_git_workspace_summary,
    resolve_git_branch_for, resolve_git_position_for, GitWorkspaceSummary,
};
use cli::help::{
    print_help, print_help_topic, render_config_json, render_config_report, render_diff_json_for,
    render_diff_report, render_diff_report_for, render_last_tool_debug_report, render_memory_json,
    render_memory_report, render_repl_help, render_teleport_report, validate_no_args,
};
use cli::pager::print_with_pager;
use cli::session::{
    confirm_session_deletion, format_session_picker_entry, list_managed_sessions,
    render_session_list,
};
use cli::status::{
    format_status_report, print_sandbox_status_snapshot, print_status_snapshot, print_version,
    sandbox_json_value, status_context, status_json_value, version_json_value, StatusUsage,
};
use commands::{
    classify_skills_slash_command, cwd_prompt_sections, handle_agents_slash_command,
    handle_agents_slash_command_json, handle_mcp_slash_command_json_with_plugins,
    handle_mcp_slash_command_with_plugins, handle_plugins_slash_command,
    handle_skills_slash_command_json_with_plugins, handle_skills_slash_command_with_plugins,
    resolve_skill_invocation_with_plugins, slash_command_turn_policy, SkillSlashDispatch,
    SlashCommand, TurnPolicy,
};
use compat_harness::{extract_manifest, UpstreamPaths};
use dialoguer::{FuzzySelect, Select};
use engine_host::config::resolve_auth_mode;
use engine_host::prompt::{
    apply_cli_prompt_overrides, build_system_prompt_for, set_cli_prompt_overrides,
};
use engine_host::session::{
    create_managed_session_handle, delete_managed_session, load_session_reference, new_cli_session,
    resolve_session_reference, write_session_clear_backup, SessionHandle,
};
// The engine CORE cluster now lives below the seam in `engine-host`
// (`runtime_build` + `session_engine`, re-exported at the crate root). The
// renderer names these to build a session (`SessionEngine`), drive its non-turn
// lifecycle (`SessionLifecycle`), and — on the ACP path only — construct/hold a
// runtime directly (`BuiltRuntime` / `RuntimeConfig` / `AcpCliSession` + the
// `build_*` helpers). `RuntimeConfig` is the engine-side config struct; it does
// not shadow `runtime::RuntimeConfig` (always named fully-qualified).
use engine_host::{
    build_plugin_manager, plugin_load_outcome_for_cwd, SessionEngine, SessionLifecycle,
};
use init::initialize_repo;
use plugins::PluginLoadOutcome;
use render::{theme, SpinnerHandle, TerminalRenderer, DIM, RESET};
use runtime::{
    check_base_commit, format_stale_base_warning, format_usd, load_system_prompt,
    pricing_for_model, resolve_expected_base, resolve_sandbox_status, ConfigLoader, ConfigScope,
    McpServer, McpServerSpec, McpTool, MigrationScope, PermissionMode, ProjectContext, Session,
    SystemPrompt, UsageTracker,
};
use serde_json::{json, Value};
use tools::{execute_tool, mvp_tool_specs};

// The config / model / permission web moved below the seam into
// `engine_host::config`. Re-export the handful the CLI names by their bare
// (`crate::`) path so the renderer keeps one import surface for them; the
// resolution logic itself is the engine's input, not the renderer's concern.
pub(crate) use engine_host::config::{
    lookup_default_model, normalize_permission_mode, ModelSource, DEFAULT_MODEL,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModelProvenance {
    /// Resolved model string (after alias expansion).
    pub(crate) resolved: String,
    /// Raw user input before alias resolution. None when source is Default.
    pub(crate) raw: Option<String>,
    /// Where the resolved model string originated.
    pub(crate) source: ModelSource,
}

impl ModelProvenance {
    fn default_fallback() -> Self {
        Self {
            resolved: DEFAULT_MODEL.to_string(),
            raw: None,
            source: ModelSource::Default,
        }
    }

    /// Look up the default model from env, then cwd config, then the compiled-in
    /// fallback. Called when no `--model` flag named a model. Shares its primitive
    /// (`lookup_default_model`) with `default_model`, so the splash, the
    /// one-shot Prompt action, and the status banner all agree on the active
    /// model.
    fn from_default_lookup() -> Self {
        lookup_default_model().map_or_else(Self::default_fallback, |(resolved, raw, source)| Self {
            resolved,
            raw: Some(raw),
            source,
        })
    }

    /// A borrowed, renderer-neutral view for the shared `commands::reports`
    /// status formatter (whose `provenance` parameter is crate-agnostic).
    pub(crate) fn view(&self) -> commands::reports::ProvenanceView<'_> {
        commands::reports::ProvenanceView {
            resolved: &self.resolved,
            raw: self.raw.as_deref(),
            source: self.source.as_str(),
        }
    }
}

// Build-time constants injected by build.rs (fall back to static values when
// build.rs hasn't run, e.g. in doc-test or unusual toolchain environments).
pub(crate) const DEFAULT_DATE: &str = match option_env!("BUILD_DATE") {
    Some(d) => d,
    None => "unknown",
};
pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const BUILD_TARGET: Option<&str> = option_env!("TARGET");
pub(crate) const GIT_SHA: Option<&str> = option_env!("GIT_SHA");
/// Where REPL turns auto-save, as the help texts name it.
pub(crate) const SESSION_AUTO_SAVE_PATH: &str =
    ".scode/sessions/<workspace>/<session-id>/transcript.jsonl";
/// This crate's build metadata, packaged for the shared `commands::reports`
/// doctor report (which is crate-agnostic and takes it as a parameter).
pub(crate) fn build_info() -> commands::reports::BuildInfo<'static> {
    commands::reports::BuildInfo {
        version: VERSION,
        git_sha: GIT_SHA,
        build_target: BUILD_TARGET,
    }
}

/// Enable ANSI/VT escape-sequence processing on the Windows console.
///
/// Environment variable that suppresses the startup config migration.
const SKIP_CONFIG_MIGRATION_ENV: &str = "SCODE_SKIP_CONFIG_MIGRATION";

/// How long a one-shot turn may run before the first "still waiting" line.
/// Long enough that an ordinary turn never prints one, short enough that a
/// person does not start doubting the process.
const WAIT_NOTICE_FIRST: Duration = Duration::from_secs(15);
/// Cadence after the first line. Slow: this is reassurance, not telemetry.
const WAIT_NOTICE_REPEAT: Duration = Duration::from_secs(30);

/// Tells the user, on stderr, that a one-shot turn is still waiting — and on
/// what — when it takes long enough to look like a hang.
///
/// The one-shot path renders nothing until the model answers, and the default
/// read timeout allows a stalled connection five minutes of silence. Those two
/// facts together make a slow upstream indistinguishable from a hung process.
/// It is not a hypothetical confusion: it sent one debugging session down six
/// rounds of bisecting and three throwaway builds looking for a regression that
/// did not exist, because "no output at all" reads as "broken", never as
/// "waiting".
///
/// Writes to stderr, never stdout — stdout carries `--output-format json`, and
/// one stray line there would turn a working run into a parse error.
struct WaitNotice {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl WaitNotice {
    /// Start announcing on stderr once a turn passes [`WAIT_NOTICE_FIRST`].
    ///
    /// The upstream is described lazily, inside the thread, on the first line it
    /// actually prints. Resolving it up front would load the whole config on
    /// every run — including the overwhelming majority that never wait long
    /// enough to say anything — and that load warms the model-capabilities SSOT
    /// as a side effect. Pulling an initialization earlier than it would
    /// otherwise happen is how a previous change quietly broke an unrelated
    /// test; a feature that only speaks in the slow case should also only do its
    /// work there.
    fn start(model: String) -> Self {
        let cwd = env::current_dir().unwrap_or_default();
        Self::start_lazily(
            move || commands::reports::describe_upstream_for(&cwd, &model),
            WAIT_NOTICE_FIRST,
            WAIT_NOTICE_REPEAT,
            |line| eprintln!("{line}"),
        )
    }

    /// Seam for tests: injectable description, clock intervals, and sink.
    ///
    /// `describe` runs at most once, and only if the wait lasts long enough to
    /// report — a turn that finishes normally never calls it.
    fn start_lazily(
        describe: impl FnOnce() -> String + Send + 'static,
        first: Duration,
        repeat: Duration,
        emit: impl Fn(String) + Send + 'static,
    ) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let mut interval = first;
            let mut waited = Duration::ZERO;
            let mut target: Option<String> = None;
            // `FnOnce` in an `Option` so the loop can take it exactly once and
            // the compiler enforces that, rather than a comment promising it.
            let mut describe = Some(describe);
            loop {
                match stopped.recv_timeout(interval) {
                    // Turn finished, or the guard was dropped: say nothing more.
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
                    Err(RecvTimeoutError::Timeout) => {
                        waited += interval;
                        let described = if let Some(known) = &target {
                            known.clone()
                        } else {
                            let described = describe
                                .take()
                                .map_or_else(String::new, |describe| describe());
                            target = Some(described.clone());
                            described
                        };
                        emit(format!(
                            "scode: still waiting on {described} ({}s)",
                            waited.as_secs()
                        ));
                        interval = repeat;
                    }
                }
            }
        });
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for WaitNotice {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One-time repair of the legacy config shape, run before any command.
///
/// **Temporary shim — added 2026-09, delete once installs have turned over.**
/// `scode config migrate` stays the explicit entry point; this exists because
/// the shape it repairs costs every user money silently. A stale `api` override
/// keeps prompt caching off, and the only evidence is a bill, so expecting each
/// user to learn about a command they have no reason to run would leave most
/// configs wrong indefinitely.
///
/// Three properties make it safe to run unattended, and all three are load
/// bearing:
///
/// * **Non-fatal.** Any failure leaves the config untouched and the command
///   proceeds. A migration that can block startup is worse than the shape it
///   repairs.
/// * **Quiet unless it acts**, and never on stdout — that carries
///   `--output-format json`, which a stray line would corrupt.
/// * **Visible when it acts.** It writes a backup and says what it changed. A
///   silent fixer would reproduce exactly the invisibility that let the original
///   problem run for months.
///
/// The migration itself holds a lock across its whole read-modify-write, so
/// several agents starting at once converge instead of clobbering each other.
fn auto_migrate_legacy_config() {
    if env::var_os(SKIP_CONFIG_MIGRATION_ENV).is_some() {
        return;
    }
    let Ok(cwd) = env::current_dir() else {
        return;
    };
    // The narrow scope, not `Full`. Two reasons pointing the same way: dropping
    // `provider` produces a file older builds refuse to load, which is not
    // something to do to someone unasked; and deciding about `api` in general
    // reads the capabilities SSOT, a `OnceLock` that freezes empty if touched
    // before the program loads the real file. What is left is safe for other
    // builds, answerable from the model id — and is the half with a running cost.
    match ConfigLoader::default_for(&cwd)
        .migrate_legacy_config_shape(MigrationScope::CacheDisablingApiOverrides)
    {
        Ok(report) if report.changed() => {
            eprintln!(
                "scode: removed {} api override(s) from {} that were disabling prompt caching",
                report.cleared_apis.len(),
                report.path.display()
            );
            eprintln!("  affected: {}", report.cleared_apis.join(", "));
            if let Some(backup) = &report.backup {
                eprintln!("  previous version: {}", backup.display());
            }
            eprintln!("  run `scode config migrate` to also collapse the per-model account copies");
        }
        Ok(_) => {}
        Err(error) => {
            eprintln!(
                "scode: left the config alone ({error}) — run `scode config migrate` for detail, \
                 or set {SKIP_CONFIG_MIGRATION_ENV}=1 to stop trying"
            );
        }
    }
}

/// `scode config migrate` — drop the per-model copies of the account and wire
/// format, leaving each fact stated once.
///
/// Prints exactly what changed and where the backup went. A fixer that edits
/// config silently would reproduce the problem it is fixing: config drift is
/// invisible, which is why it went unnoticed long enough to misroute a whole
/// session's spending.
fn run_config_migrate(output_format: CliOutputFormat) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let report =
        ConfigLoader::default_for(&cwd).migrate_legacy_config_shape(MigrationScope::Full)?;
    match output_format {
        CliOutputFormat::Text => {
            if !report.changed() {
                println!(
                    "nothing to migrate — {} already states each fact once",
                    report.path.display()
                );
                return Ok(());
            }
            println!("migrated {}", report.path.display());
            if let Some(account) = &report.wrote_auth_profile {
                println!(
                    "  auth_profile = {account}  (recorded before dropping the pins, so routing never lapses)"
                );
            }
            if !report.cleared_providers.is_empty() {
                println!(
                    "  dropped pinned provider from {} model(s): {}",
                    report.cleared_providers.len(),
                    report.cleared_providers.join(", ")
                );
            }
            if !report.cleared_apis.is_empty() {
                println!(
                    "  dropped redundant api override from {} model(s): {}",
                    report.cleared_apis.len(),
                    report.cleared_apis.join(", ")
                );
                println!(
                    "  (wire format now comes from the model capabilities SSOT — this is what re-enables prompt caching)"
                );
            }
            if let Some(backup) = &report.backup {
                println!("  backup      {}", backup.display());
            }
            if !report.cleared_providers.is_empty() {
                // Dropping `provider` is the irreversible half: builds predating
                // the optional-`provider` parser refuse to load a file without
                // it. That is why it happens here, where someone asked for it,
                // and never on the startup path — and why it is said out loud
                // rather than left to surface as an unattributable boot error on
                // whichever other scode build shares this config.
                println!(
                    "  note        scode builds older than this one cannot read the result; \
                     restore the backup above if you need one to run"
                );
            }
        }
        CliOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "kind": "config-migrate",
                "changed": report.changed(),
                "path": report.path.display().to_string(),
                "auth_profile": report.wrote_auth_profile,
                "cleared_providers": report.cleared_providers,
                "cleared_apis": report.cleared_apis,
                "backup": report.backup.map(|path| path.display().to_string()),
            }))?
        ),
    }
    Ok(())
}

/// `scode config account [<name>] [--global]` — show, or set, the account that
/// requests are billed to.
///
/// Writing goes through `ConfigLoader::set_auth_profile`, the same entry point
/// the interactive picker uses, so "record which account pays" has one
/// implementation rather than one per surface — the drift this whole area is
/// being repaired for.
///
/// An unknown name is rejected here rather than written: a typo that reaches the
/// config file turns into a refusal at the next request, far from the command
/// that caused it.
fn run_config_account(
    account: Option<&str>,
    global: bool,
    output_format: CliOutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let loader = ConfigLoader::default_for(&cwd);
    let config = loader.load_sudocode_config()?;
    let known: Vec<&str> = config
        .auth_modes
        .get("proxy")
        .map_or_default(|accounts| accounts.keys().map(String::as_str).collect());
    let candidates = || {
        if known.is_empty() {
            "<none configured under auth_modes.proxy>".to_string()
        } else {
            known.join(", ")
        }
    };

    let Some(account) = account else {
        let (global_path, project_path) = loader.auth_profile_paths();
        match output_format {
            CliOutputFormat::Text => {
                println!(
                    "account   {}",
                    config
                        .selected_account
                        .as_deref()
                        .unwrap_or("<none selected>")
                );
                println!("available {}", candidates());
                println!(
                    "set here  scode config account <name>            → {}",
                    project_path.display()
                );
                println!(
                    "machine   scode config account <name> --global   → {}",
                    global_path.display()
                );
                for conflict in &config.auth_profile_conflicts {
                    println!(
                        "warning   auth_profile in {} is ignored — remove it",
                        conflict.display()
                    );
                }
            }
            CliOutputFormat::Json => println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "kind": "config-account",
                    "account": config.selected_account,
                    "available": known,
                    "project_path": project_path.display().to_string(),
                    "global_path": global_path.display().to_string(),
                    "ignored": config
                        .auth_profile_conflicts
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>(),
                }))?
            ),
        }
        return Ok(());
    };

    if !known.contains(&account) {
        return Err(format!("unknown account '{account}'. Available: {}", candidates()).into());
    }
    let scope = if global {
        ConfigScope::Global
    } else {
        ConfigScope::Project
    };
    let written = loader.set_auth_profile(account, scope)?;
    match output_format {
        CliOutputFormat::Text => println!("account = {account}  ({})", written.display()),
        CliOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "kind": "config-account",
                "account": account,
                "scope": if global { "global" } else { "project" },
                "path": written.display().to_string(),
            }))?
        ),
    }
    Ok(())
}

fn main() {
    // The builtin vault plugin's tools answer before anything else runs: argument
    // parsing and config loading can write to stderr, and a tool never may.
    if let Some(tool) = vault::requested_tool(&env::args().skip(1).collect::<Vec<_>>()) {
        vault::run(tool);
        return;
    }
    startup::initialize();
    // Must run before any output so early raw ANSI escapes render correctly on
    // the Windows console, and so the color-tier detection that reads the same
    // VT state sees it already enabled (see `windows_console`).
    startup::measure("console", windows_console::enable_vt_processing);
    render::grapheme_probe::assume_from_environment();

    if let Err(error) = run() {
        // (error handling below — success path returns from main normally)
        if let Some(exit) = error.downcast_ref::<cli::headless::ReportedExit>() {
            std::process::exit(exit.0);
        }
        let argv: Vec<String> = std::env::args().skip(1).collect();
        if cli::headless::requested(&argv) {
            cli::headless::report_argument_error(&argv, &error.to_string());
            std::process::exit(2);
        }
        let message = error.to_string();
        // When --output-format json is active, emit errors as JSON so downstream
        // tools can parse failures the same way they parse successes (ROADMAP #42).
        let argv: Vec<String> = std::env::args().collect();
        let json_output = argv
            .windows(2)
            .any(|w| w[0] == "--output-format" && w[1] == "json")
            || argv.iter().any(|a| a == "--output-format=json");
        if json_output {
            // #77: classify error by prefix so downstream consumers can route without
            // regex-scraping the prose. Split short-reason from hint-runbook.
            // #64: emit to stdout (not stderr) so JSON-mode consumers capturing only
            // stdout receive errors with the same envelope as success responses.
            let kind = classify_error_kind(&message);
            let (short_reason, hint) = split_error_hint(&message);
            let mut envelope = serde_json::json!({
                "type": "error",
                "error": short_reason,
                "kind": kind,
                "hint": hint,
            });
            add_compaction_error_reports(&mut envelope, error.as_ref());
            println!("{envelope}");
        } else {
            if let Some(failure) = error.downcast_ref::<CompactionReportedError>() {
                for report in &failure.reports {
                    eprintln!("{}", format_compaction_notice(report));
                }
            }
            // #156: Add machine-readable error kind to text output so stderr observers
            // don't need to regex-scrape the prose.
            let kind = classify_error_kind(&message);
            if message.contains("`scode --help`") {
                eprintln!(
                    "[error-kind: {kind}]
error: {message}"
                );
            } else {
                eprintln!(
                    "[error-kind: {kind}]
error: {message}

Run `scode --help` for usage."
                );
            }
        }
        std::process::exit(1);
    }
    // NOTE: `run_repl_iocraft_dispatch` calls `process::exit(0)` itself
    // because the iocraft render loop thread cannot be joined portably.
    // All other paths (single-turn prompt, doctor, etc.) return here and
    // exit naturally via `main` returning.
}

/// #77: Classify a stringified error message into a machine-readable kind.
///
/// Returns a snake_case token that downstream consumers can switch on instead
/// of regex-scraping the prose. The classification is best-effort prefix/keyword
/// matching against the error messages produced throughout the CLI surface.
fn classify_error_kind(message: &str) -> &'static str {
    // Check specific patterns first (more specific before generic)
    if message.contains("missing sudocode.json") {
        "missing_config"
    } else if message.contains("missing Anthropic credentials") {
        "missing_credentials"
    } else if message.contains("Manifest source files are missing") {
        "missing_manifests"
    } else if message.contains("no worker state file found") {
        "missing_worker_state"
    } else if message.contains("session not found") {
        "session_not_found"
    } else if message.contains("failed to restore session") {
        "session_load_failed"
    } else if message.contains("no managed sessions found") {
        "no_managed_sessions"
    } else if message.contains("unrecognized argument") || message.contains("unknown option") {
        "cli_parse"
    } else if message.contains("invalid model syntax") {
        "invalid_model_syntax"
    } else if message.contains("is not yet implemented") {
        "unsupported_command"
    } else if message.contains("unsupported resumed command") {
        "unsupported_resumed_command"
    } else if message.contains("confirmation required") {
        "confirmation_required"
    } else if message.contains("provider refused the request") {
        "provider_refusal"
    } else if message.contains("api failed") || message.contains("api returned") {
        "api_http_error"
    } else {
        "unknown"
    }
}

/// #77: Split a multi-line error message into (short_reason, optional_hint).
///
/// The short_reason is the first line (up to the first newline), and the hint
/// is the remaining text or `None` if there's no newline. This prevents the
/// runbook prose from being stuffed into the `error` field that downstream
/// parsers expect to be the short reason alone.
fn split_error_hint(message: &str) -> (String, Option<String>) {
    match message.split_once('\n') {
        Some((short, hint)) => (short.to_string(), Some(hint.trim().to_string())),
        None => (message.to_string(), None),
    }
}

/// How long to wait for the *first byte* of piped stdin before giving up.
///
/// Matches Claude Code (`main.tsx` `getInputPrompt` -> `peekForStdinData`),
/// including its reasoning: 3s covers slow producers — curl, jq on a large
/// file, python paying import cost — while bounding the case that otherwise
/// hangs forever.
const STDIN_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(3);

/// Windows: peek the pipe via `stdin-peek`, the one crate that may call
/// `PeekNamedPipe`.
///
/// That crate exists so the workspace's `unsafe_code = "forbid"` stays absolute
/// in every other crate; its docs carry the rationale. An indeterminate answer
/// — stdin is not a pipe, or the peek failed inconclusively — must fall through
/// to the read. Reporting it as "not ready" would silently drop piped input
/// that was really there, which is worse than the blocking read this replaces.
#[cfg(windows)]
fn stdin_is_readable(timeout: Duration) -> bool {
    !matches!(
        stdin_peek::stdin_is_readable(timeout),
        stdin_peek::Readiness::NotReady
    )
}

/// Wait up to `timeout` for stdin to become readable, consuming nothing.
#[cfg(unix)]
fn stdin_is_readable(timeout: Duration) -> bool {
    use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd;

    let stdin = io::stdin();
    let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
    let timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::from(3_000u16));
    // An error here is not evidence that nothing is coming, so do not treat it
    // as such: fall through to the read.
    !matches!(poll(&mut fds, timeout), Ok(0))
}

/// Anything that is neither Unix nor Windows: no readiness primitive is wired
/// up, so read as before. Without this arm the CLI does not compile at all off
/// those two platforms — a worse outcome than the blocking read it falls back
/// to, and one the previous `#[cfg(windows)]`/`#[cfg(unix)]` pair caused.
#[cfg(not(any(unix, windows)))]
fn stdin_is_readable(_timeout: Duration) -> bool {
    true
}

/// Read piped stdin content when stdin is not a terminal.
///
/// Returns `None` when stdin is attached to a terminal (interactive REPL use),
/// when nothing arrives before the deadline, or when the piped content is
/// empty after trimming. Returns `Some(raw_content)` when a pipe delivered
/// non-empty content.
fn read_piped_stdin() -> Option<String> {
    if io::stdin().is_terminal() {
        return None;
    }
    read_piped_input(io::stdin(), STDIN_FIRST_BYTE_TIMEOUT, stdin_is_readable)
}

/// Read `reader` to EOF, but only once `is_readable` says something is there.
///
/// The deadline covers **only the first byte**. Once a producer has started
/// writing we wait as long as it needs, because that is the difference
/// between "this pipe is slow" (wait) and "nobody is on the other end"
/// (proceed). A total deadline would truncate `cat huge-file | scode -p ...`.
///
/// Checking readability first, rather than starting a read and abandoning it,
/// is the whole point: a blocking read on a pipe cannot be interrupted, and a
/// read left parked does not merely leak a thread — measured here, `--print`
/// against a pipe that stayed open served its deadline, printed its warning,
/// issued its API request, and then never saw the response, until the pipe
/// finally closed 75s later. With the read never started, the same command
/// finishes in 5s.
fn read_piped_input<R>(
    mut reader: R,
    first_byte_timeout: Duration,
    is_readable: impl Fn(Duration) -> bool,
) -> Option<String>
where
    R: Read,
{
    if !is_readable(first_byte_timeout) {
        // Warn rather than fail: the run is still valid without the piped
        // context, but silent data loss would not be.
        eprintln!(
            "warning: no stdin data received in {}s, proceeding without it. \
             If you are piping from a slow command, redirect stdin explicitly \
             (`< /dev/null` to skip it).",
            first_byte_timeout.as_secs()
        );
        return None;
    }

    let mut buffer = String::new();
    if reader.read_to_string(&mut buffer).is_err() {
        return None;
    }
    if buffer.trim().is_empty() {
        return None;
    }
    Some(buffer)
}

/// Merge a piped stdin payload into a prompt argument.
///
/// When `stdin_content` is `None` or empty after trimming, the prompt is
/// returned unchanged. Otherwise the trimmed stdin content is appended to the
/// prompt separated by a blank line so the model sees the prompt first and the
/// piped context immediately after it.
fn merge_prompt_with_stdin(prompt: &str, stdin_content: Option<&str>) -> String {
    let Some(raw) = stdin_content else {
        return prompt.to_string();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return prompt.to_string();
    }
    if prompt.is_empty() {
        return trimmed.to_string();
    }
    format!("{prompt}\n\n{trimmed}")
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    let (action, prompt_overrides) =
        startup::measure("arguments", || parse_args_with_prompt_overrides(&args))?;
    // Only writer in the process; a second `set` cannot happen.
    set_cli_prompt_overrides(prompt_overrides);
    startup::measure("legacy_config", auto_migrate_legacy_config);
    let is_interactive_session = matches!(&action, CliAction::Repl { .. })
        || matches!(&action, CliAction::ResumeSession { commands, output_format: CliOutputFormat::Text, .. } if commands.is_empty());
    if is_interactive_session {
        cli::setup::startup_prompt()?;
        cli::update::startup_prompt()?;
    } else if matches!(&action, CliAction::Acp { .. }) {
        cli::setup::prepare_selected_runtime()?;
    }
    // Informational commands (help, version, config, login, logout) are
    // dispatched immediately and must never block on a credential check.
    // If an ensure_authenticated() call is ever added below this point it
    // MUST be guarded by `if !action.is_informational()`.
    match action {
        CliAction::Setup {
            mode,
            owner_root,
            check,
            output_format,
        } => cli::setup::run(mode, owner_root, check, output_format)?,
        CliAction::Service { action } => {
            use cli::args::ServiceSub;
            let result = match action {
                ServiceSub::Daemon => service_host::run_daemon(),
                ServiceSub::Stdio => service_host::run_stdio(),
                ServiceSub::RegisterLocalBox { config, owner_root } => {
                    service_host::register_local_box(&config, owner_root.as_deref())
                        .map(|result| println!("{result}"))
                }
                ServiceSub::StopLocalBox {
                    node_id,
                    binary_sha256,
                    owner_root,
                    acknowledge_shared_outage: true,
                } => {
                    let owner_root = match owner_root {
                        Some(root) => Some(root),
                        None => cli::setup::selected_owner_root()?,
                    };
                    service_host::stop_local_box(&node_id, &binary_sha256, owner_root.as_deref())
                        .map(|result| println!("{result}"))
                }
                ServiceSub::StopLocalBox { .. } => {
                    return Err("A shared Box stop requires explicit outage acknowledgement".into());
                }
            };
            result.map_err(|error| error as Box<dyn std::error::Error>)?;
        }
        CliAction::Headless(options) => cli::headless::run(options)?,
        CliAction::DumpManifests {
            output_format,
            manifests_dir,
        } => dump_manifests(manifests_dir.as_deref(), output_format)?,
        CliAction::BootstrapPlan { output_format } => print_bootstrap_plan(output_format)?,
        CliAction::Agents {
            args,
            output_format,
        } => LiveCli::print_agents(args.as_deref(), output_format)?,
        CliAction::Mcp {
            args,
            output_format,
        } => LiveCli::print_mcp(args.as_deref(), output_format)?,
        CliAction::Skills {
            args,
            output_format,
        } => LiveCli::print_skills(args.as_deref(), output_format)?,
        CliAction::Plugins {
            action,
            target,
            output_format,
        } => LiveCli::print_plugins(action.as_deref(), target.as_deref(), output_format)?,
        CliAction::Cron {
            args,
            output_format,
        } => cli::cron::run(&args, output_format)?,
        CliAction::PrintSystemPrompt {
            cwd,
            date,
            output_format,
        } => print_system_prompt(&cwd, date, output_format)?,
        CliAction::Version { output_format } => {
            startup::measure("version_output", || print_version(output_format))?;
        }
        CliAction::ResumeSession {
            session_path,
            commands,
            output_format,
            model,
            permission_mode,
            auth_mode,
            reasoning_effort,
        } => run_resume(
            &session_path,
            &commands,
            output_format,
            &model,
            permission_mode,
            auth_mode,
            reasoning_effort,
        )?,
        CliAction::ListSessions { output_format } => {
            list_sessions_cli(output_format)?;
        }
        CliAction::Status {
            model,
            model_flag_raw,
            permission_mode,
            output_format,
        } => print_status_snapshot(
            &model,
            model_flag_raw.as_deref(),
            permission_mode,
            output_format,
        )?,
        CliAction::Sandbox { output_format } => print_sandbox_status_snapshot(output_format)?,
        CliAction::Prompt {
            prompt,
            model,
            output_format,
            allowed_tools,
            permission_mode,
            compact,
            base_commit,
            reasoning_effort,
            allow_broad_cwd,
            auth_mode,
        } => {
            enforce_broad_cwd_policy(allow_broad_cwd, output_format)?;
            run_stale_base_preflight(base_commit.as_deref());
            // Only consume piped stdin as prompt context when the permission
            // mode is fully unattended. In modes where the permission
            // prompter may invoke CliPermissionPrompter::decide(), stdin
            // must remain available for interactive approval; otherwise the
            // prompter's read_line() would hit EOF and deny every request.
            let stdin_context = if matches!(permission_mode, PermissionMode::DangerFullAccess) {
                read_piped_stdin()
            } else {
                None
            };
            let effective_prompt = merge_prompt_with_stdin(&prompt, stdin_context.as_deref());
            let session_start = Instant::now();
            let wait_model = model.clone();
            let mut cli = LiveCli::new(
                &model,
                allowed_tools,
                permission_mode,
                reasoning_effort,
                auth_mode,
                None,
            )?;
            // Non-interactive one-shot: SIGINT / Ctrl-C must gracefully cancel
            // the turn across the seam (the running tool returns interrupted and
            // the turn ends cancelled) rather than hard-kill the process. The
            // REPL wires this through its input path; the one-shot path has no
            // key reader, so install a scoped signal→Cancel monitor here.
            let _cancel_guard = SignalCancelGuard::install(cli.engine_handle.commands.clone());
            // Nothing renders until the model answers, so a slow upstream looks
            // exactly like a hang. Say what is being waited on instead.
            let wait_notice = WaitNotice::start(wait_model);
            cli.run_turn_with_output(&effective_prompt, output_format, compact)?;
            drop(wait_notice);

            // Record token usage and session ended event for non-interactive prompt mode
            let duration_ms =
                u64::try_from(session_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            let usage_tracker = cli.lifecycle.usage_snapshot();
            let usage = usage_tracker.cumulative_usage();
            let total_turns = usage_tracker.turns();
            if let Some(tracer) = cli.session_tracer() {
                tracer.record_usage(
                    "session_summary".to_string(),
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_creation_input_tokens,
                    usage.cache_read_input_tokens,
                );
                tracer.record_session_ended(
                    total_turns,
                    u64::from(usage.input_tokens),
                    u64::from(usage.output_tokens),
                    duration_ms,
                );
            }
            // The engine owns its tokio runtime and tears it down on Close /
            // drop; the renderer keeps none, so there is nothing to shut down
            // here.
        }
        CliAction::A2aSetup(args) => {
            // The command as typed, so the "next" steps it prints can be run as they are.
            let typed: Vec<String> = env::args().collect();
            let code = cli::a2a::run_setup(&args, &typed);
            if code != 0 {
                std::process::exit(code);
            }
        }
        CliAction::A2aUpdate(args) => {
            let typed: Vec<String> = env::args().collect();
            let code = cli::a2a::run_update(&args, &typed);
            if code != 0 {
                std::process::exit(code);
            }
        }
        CliAction::Doctor { fix, output_format } => {
            // Repair before reporting, so the report a user reads is the state
            // they are actually left in rather than the one just replaced.
            if fix {
                run_config_migrate(output_format)?;
            }
            run_doctor(output_format)?;
        }
        CliAction::Acp {
            model,
            model_flag_raw,
            allowed_tools,
            permission_mode_override,
            reasoning_effort,
            auth_mode,
            ws_port,
        } => {
            run_acp_server(
                model,
                model_flag_raw,
                allowed_tools,
                permission_mode_override,
                reasoning_effort,
                auth_mode,
                ws_port,
            )?;
        }
        CliAction::AcpManaged => run_acp_managed()?,
        CliAction::CacheStats { output_format } => run_cache_stats(output_format)?,
        CliAction::State { output_format } => run_worker_state(output_format)?,
        CliAction::Init { output_format } => run_init(output_format)?,
        // #146: dispatch pure-local introspection. Text mode uses existing
        // render_config_report/render_diff_report; JSON mode uses the
        // corresponding _json helpers already exposed for resume sessions.
        CliAction::Config {
            section,
            value,
            global,
            output_format,
        } if section.as_deref() == Some("account") => {
            run_config_account(value.as_deref(), global, output_format)?;
        }
        CliAction::Config {
            section,
            output_format,
            ..
        } if section.as_deref() == Some("migrate") => {
            run_config_migrate(output_format)?;
        }
        CliAction::Config {
            section,
            output_format,
            ..
        } => match output_format {
            CliOutputFormat::Text => {
                println!("{}", render_config_report(section.as_deref())?);
            }
            CliOutputFormat::Json => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&render_config_json(section.as_deref())?)?
                );
            }
        },
        CliAction::Diff { output_format } => match output_format {
            CliOutputFormat::Text => {
                println!("{}", render_diff_report()?);
            }
            CliOutputFormat::Json => {
                let cwd = env::current_dir()?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&render_diff_json_for(&cwd)?)?
                );
            }
        },
        CliAction::Export {
            session_reference,
            output_path,
            output_format,
        } => run_export(&session_reference, output_path.as_deref(), output_format)?,
        CliAction::Repl {
            model,
            allowed_tools,
            permission_mode,
            base_commit,
            reasoning_effort,
            allow_broad_cwd,
            auth_mode,
        } => run_repl(
            model,
            allowed_tools,
            permission_mode,
            base_commit,
            reasoning_effort,
            allow_broad_cwd,
            auth_mode,
        )?,
        CliAction::HelpTopic {
            topic,
            output_format,
        } => print_help_topic(topic, output_format)?,
        CliAction::Help { output_format } => print_help(output_format)?,
        CliAction::Login => run_login()?,
        CliAction::Logout => run_logout()?,
        CliAction::Update {
            version,
            check,
            yes,
        } => cli::update::run(version.as_deref(), check, yes)?,
    }
    Ok(())
}

fn run_login() -> Result<(), Box<dyn std::error::Error>> {
    eprintln!(
        "Login via Claude Code credential import is no longer supported. Use ANTHROPIC_API_KEY or PROXY_AUTH_TOKEN instead."
    );
    Ok(())
}

fn run_logout() -> Result<(), Box<dyn std::error::Error>> {
    runtime::clear_oauth_credentials()?;
    eprintln!("Logged out. Credentials cleared from keychain and file.");
    Ok(())
}

use cli::doctor::{render_doctor_report, run_doctor};

/// Starts a minimal Model Context Protocol server that exposes scode's
/// built-in tools over stdio.
///
/// Tool descriptors come from [`tools::mvp_tool_specs`] and calls are
/// dispatched through [`tools::execute_tool`], so this server exposes exactly
/// Read `.nexus/sudocode/worker-state.json` from the current working directory and print it.
/// This is the file-based worker observability surface: `push_event()` in `worker_boot.rs`
/// atomically writes state transitions here so external observers (sudocodehip, orchestrators)
/// can poll current `WorkerStatus` without needing an HTTP route on the opencode binary.
/// Summarise what the provider's prompt cache did, across recorded sessions.
///
/// The live `⚡`/`✎` indicators on the status line answer "is it working right
/// now"; this answers "what has it been doing", which is the question you have
/// after changing something that touches the cached prefix.
fn run_cache_stats(output_format: CliOutputFormat) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    let settings = ConfigLoader::default_for(&cwd).load()?;
    runtime::experiments::init_config_flags(settings.experiments().clone());
    let root = engine_core::cache_root();
    let mut sessions: Vec<(String, engine_core::PromptCacheStats)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let stats_path = entry.path().join("stats.json");
            let Ok(text) = std::fs::read_to_string(&stats_path) else {
                continue;
            };
            if let Ok(stats) = serde_json::from_str::<engine_core::PromptCacheStats>(&text) {
                sessions.push((entry.file_name().to_string_lossy().into_owned(), stats));
            }
        }
    }
    if sessions.is_empty() {
        // Say which of the two reasons this is, because they need opposite
        // fixes: nothing recorded yet, versus a provider that never records.
        return Err(format!(
            "no prompt-cache records under {root}\n  Hint: only the Anthropic provider records cache behaviour; sessions on an OpenAI-compatible, Gemini or Codex model leave nothing here.\n  Run:   scode prompt <text>   # one turn on an Anthropic model\n  Then rerun: scode cache stats [--output-format json]",
            root = root.display()
        )
        .into());
    }
    sessions.sort_by_key(|entry| std::cmp::Reverse(entry.1.tracked_requests));

    let reads: u64 = sessions
        .iter()
        .map(|(_, s)| s.total_cache_read_input_tokens)
        .sum();
    let writes: u64 = sessions
        .iter()
        .map(|(_, s)| s.total_cache_creation_input_tokens)
        .sum();
    let requests: u64 = sessions.iter().map(|(_, s)| s.tracked_requests).sum();
    let unexpected: u64 = sessions
        .iter()
        .map(|(_, s)| s.unexpected_cache_breaks)
        .sum();
    let expected: u64 = sessions.iter().map(|(_, s)| s.expected_invalidations).sum();
    let mut by_cause: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for (_, stats) in &sessions {
        for (cause, count) in &stats.breaks_by_cause {
            *by_cause.entry(cause.clone()).or_insert(0) += count;
        }
    }
    let uncached: u64 = sessions.iter().map(|(_, s)| s.total_input_tokens).sum();
    let inputs_observed: u64 = sessions
        .iter()
        .map(|(_, s)| s.input_tokens_observed_requests)
        .sum();
    let mut efficiency = engine_core::cache_metrics::cache_efficiency(reads, writes, uncached);
    if inputs_observed != requests {
        efficiency.read_share_pct = None;
        efficiency.write_share_pct = None;
    }
    let hit_rate = efficiency.reuse_pct;

    if matches!(output_format, CliOutputFormat::Json) {
        let payload = serde_json::json!({
            "sessions": sessions.len(),
            "tracked_requests": requests,
            "cache_read_input_tokens": reads,
            "cache_creation_input_tokens": writes,
            "hit_rate_percent": hit_rate,
            "unexpected_cache_breaks": unexpected,
            "expected_invalidations": expected,
            "breaks_by_cause": by_cause,
            "root": root.display().to_string(),
            "ttl_default": engine_core::cache_ttl::learned_default(),
            "coverage": "anthropic-provider only",
            "cache_metrics_schema_version": engine_core::cache_metrics::CACHE_METRICS_SCHEMA_VERSION,
            "cache_metrics_spec_sha256": engine_core::cache_metrics::CACHE_METRICS_SPEC_SHA256,
            "cache_efficiency": efficiency,
            "input_tokens_observed_requests": inputs_observed,
            "uncached_input_tokens": (inputs_observed == requests).then_some(uncached),
            "per_session": sessions.iter().enumerate().map(|(index, (name, stats))| {
                let mut metrics = engine_core::cache_metrics::cache_efficiency(
                    stats.total_cache_read_input_tokens, stats.total_cache_creation_input_tokens,
                    stats.total_input_tokens,
                );
                if stats.input_tokens_observed_requests != stats.tracked_requests {
                    metrics.read_share_pct = None;
                    metrics.write_share_pct = None;
                }
                let mut report = engine_core::cache_report::session_report(&root.join(name));
                report["session"] = serde_json::json!(index + 1);
                report["tracked_requests"] = serde_json::json!(stats.tracked_requests);
                report["cache_efficiency"] = serde_json::json!(metrics);
                report
            }).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!(
        "prompt cache — {} sessions, {requests} requests",
        sessions.len()
    );
    println!("  cache read      {reads}");
    println!("  cache written   {writes}");
    match hit_rate {
        Some(rate) => println!("  cache reuse     {rate:.1}%  (read / (read + written))"),
        None => println!("  cache reuse     n/a"),
    }
    match efficiency.read_share_pct {
        Some(share) => println!("  prompt read     {share:.1}%  (same denominator as status ⚡)"),
        None => println!("  prompt read     unknown (legacy input-token coverage)"),
    }
    println!("  interval data   per-session in JSON; response completion, expiry unconfirmed");
    println!(
        "  TTL advice      unpinned sessions follow it (cache_ttl_1h pins); decisions and forward scenarios in JSON"
    );
    println!("  TTL default     {}", ttl_default_label());
    println!("  breaks          {unexpected} unexpected, {expected} expected");
    if !by_cause.is_empty() {
        // The counts that tell you what to go fix. "Expected" only means the
        // request explains the break, not that it was supposed to happen: a
        // mid-session `tools` or `system` change is explained *and* throws the
        // whole prefix away, which is the shape of every cache bug found here
        // so far.
        let tallied: u64 = by_cause.values().sum();
        // Sessions recorded before cause tracking counted their breaks but not
        // what caused them. Without this row the breakdown appears to contradict
        // the total above it, and the reader has no way to tell which of the two
        // numbers to trust.
        let untracked_label = "(cause not recorded)";
        let widest = by_cause
            .keys()
            .map(String::len)
            .chain(std::iter::once(untracked_label.len()))
            .max()
            .unwrap_or(0);
        println!("  by cause");
        for (cause, count) in &by_cause {
            println!("    {cause:<widest$}  {count}");
        }
        if let Some(untracked) = (unexpected + expected).checked_sub(tallied) {
            if untracked > 0 {
                println!(
                    "    {untracked_label:<widest$}  {untracked}  (sessions older than cause tracking)"
                );
            }
        }
    } else if unexpected + expected > 0 {
        // Otherwise the breakdown's absence reads as "no causes found", when it
        // means "these rows are older than cause tracking". Working that out
        // from the reason strings cost an afternoon once already.
        println!("  by cause        not recorded — these sessions predate cause tracking");
    }
    if unexpected > 0 {
        println!("  note            an unexpected break means cache reads dropped while the");
        println!("                  request fingerprint held steady — the prefix went cold for");
        println!("                  a reason the request itself does not explain.");
    }
    println!("\n  busiest sessions:");
    for (name, stats) in sessions.iter().take(5) {
        let last = stats.last_break_reason.as_deref().unwrap_or("-");
        println!(
            "    {name}  {} req  read {} / written {}  last break: {last}",
            stats.tracked_requests,
            stats.total_cache_read_input_tokens,
            stats.total_cache_creation_input_tokens
        );
    }
    println!("\n  records under {}", root.display());
    println!("  only the Anthropic provider records here; other providers leave nothing.");
    Ok(())
}

fn run_worker_state(output_format: CliOutputFormat) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let state_path = runtime::config::project_config_dir(&cwd).join("worker-state.json");
    if !state_path.exists() {
        // #139: this error used to say "run a worker first" without telling
        // callers how to run one. "worker" is an internal concept (there is
        // no `scode worker` subcommand), so consumers/CI had no discoverable path
        // from the error to a fix. Emit an actionable, structured error that
        // names the two concrete commands that produce worker state.
        //
        // Format in both text and JSON modes is stable so scripts can match:
        //   error: no worker state file found at <path>
        //     Hint: worker state is written by the interactive REPL or a non-interactive prompt.
        //     Run:   scode               # start the REPL (writes state on first turn)
        //     Or:    scode prompt <text> # run one non-interactive turn
        //     Then rerun: scode state [--output-format json]
        return Err(format!(
            "no worker state file found at {path}\n  Hint: worker state is written by the interactive REPL or a non-interactive prompt.\n  Run:   scode               # start the REPL (writes state on first turn)\n  Or:    scode prompt <text> # run one non-interactive turn\n  Then rerun: scode state [--output-format json]",
            path = state_path.display()
        )
        .into());
    }
    let raw = std::fs::read_to_string(&state_path)?;
    match output_format {
        CliOutputFormat::Text => println!("{raw}"),
        CliOutputFormat::Json => {
            // Validate it parses as JSON before re-emitting
            let _: serde_json::Value = serde_json::from_str(&raw)?;
            println!("{raw}");
        }
    }
    Ok(())
}

/// the same surface the in-process agent loop uses.
fn run_mcp_serve() -> Result<(), Box<dyn std::error::Error>> {
    let tools = mvp_tool_specs()
        .into_iter()
        .map(|spec| McpTool {
            name: spec.name.to_string(),
            description: Some(spec.description.to_string()),
            input_schema: Some(spec.input_schema),
            annotations: None,
            meta: None,
        })
        .collect();

    let spec = McpServerSpec {
        server_name: "scode".to_string(),
        server_version: VERSION.to_string(),
        tools,
        tool_handler: Box::new(execute_tool),
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let mut server = McpServer::new(spec);
        server.run().await
    })?;
    Ok(())
}

fn dump_manifests(
    manifests_dir: Option<&Path>,
    output_format: CliOutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let workspace_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    dump_manifests_at_path(&workspace_dir, manifests_dir, output_format)
}

const DUMP_MANIFESTS_OVERRIDE_HINT: &str = "Hint: set CLAUDE_CODE_UPSTREAM=/path/to/upstream or pass `scode dump-manifests --manifests-dir /path/to/upstream`.";

// Internal function for testing that accepts a workspace directory path.
fn dump_manifests_at_path(
    workspace_dir: &std::path::Path,
    manifests_dir: Option<&Path>,
    output_format: CliOutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let paths = if let Some(dir) = manifests_dir {
        let resolved = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        UpstreamPaths::from_repo_root(resolved)
    } else {
        // Surface the resolved path in the error so users can diagnose missing
        // manifest files without guessing what path the binary expected.
        let resolved = workspace_dir
            .canonicalize()
            .unwrap_or_else(|_| workspace_dir.to_path_buf());
        UpstreamPaths::from_workspace_dir(&resolved)
    };

    let source_root = paths.repo_root();
    if !source_root.exists() {
        return Err(format!(
            "Manifest source directory does not exist.\n  looked in: {}\n  {DUMP_MANIFESTS_OVERRIDE_HINT}",
            source_root.display(),
        )
        .into());
    }

    let required_paths = [
        ("src/commands.ts", paths.commands_path()),
        ("src/tools.ts", paths.tools_path()),
        ("src/entrypoints/cli.tsx", paths.cli_path()),
    ];
    let missing = required_paths
        .iter()
        .filter_map(|(label, path)| (!path.is_file()).then_some(*label))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(format!(
            "Manifest source files are missing.\n  repo root: {}\n  missing: {}\n  {DUMP_MANIFESTS_OVERRIDE_HINT}",
            source_root.display(),
            missing.join(", "),
        )
        .into());
    }

    match extract_manifest(&paths) {
        Ok(manifest) => {
            match output_format {
                CliOutputFormat::Text => {
                    println!("commands: {}", manifest.commands.entries().len());
                    println!("tools: {}", manifest.tools.entries().len());
                    println!("bootstrap phases: {}", manifest.bootstrap.phases().len());
                }
                CliOutputFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "kind": "dump-manifests",
                        "commands": manifest.commands.entries().len(),
                        "tools": manifest.tools.entries().len(),
                        "bootstrap_phases": manifest.bootstrap.phases().len(),
                    }))?
                ),
            }
            Ok(())
        }
        Err(error) => Err(format!(
            "failed to extract manifests: {error}\n  looked in: {path}\n  {DUMP_MANIFESTS_OVERRIDE_HINT}",
            path = paths.repo_root().display()
        )
        .into()),
    }
}

fn print_bootstrap_plan(output_format: CliOutputFormat) -> Result<(), Box<dyn std::error::Error>> {
    let phases = runtime::BootstrapPlan::default_plan()
        .phases()
        .iter()
        .map(|phase| format!("{phase:?}"))
        .collect::<Vec<_>>();
    match output_format {
        CliOutputFormat::Text => {
            for phase in &phases {
                println!("- {phase}");
            }
        }
        CliOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "kind": "bootstrap-plan",
                "phases": phases,
            }))?
        ),
    }
    Ok(())
}

fn print_system_prompt(
    cwd: &std::path::Path,
    date: String,
    output_format: CliOutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut prompt = load_system_prompt(cwd.to_path_buf(), date, env::consts::OS, "unknown")?;
    // Coordinator mode: when SUDOCODE_COORDINATOR_MODE is set,
    // prepend the CC-fork coordinator role prompt so `scode
    // print-system-prompt` reflects what the runtime would send.
    runtime::coordinator_mode::apply_coordinator_prompt_if_enabled(&mut prompt);
    // Same order as a live session (`build_system_prompt_for` →
    // `build_runtime_with_plugin_state`): CLI prompt flags first, then the
    // cwd-derived sections.
    apply_cli_prompt_overrides(&mut prompt);
    // `commands::cwd_prompt_sections` is the SAME list the live runtime
    // extends, so this preview cannot claim a prompt a session does not send.
    // It is a subset by design: the deferred-tool listing needs a tool registry
    // and the A2A identity needs a dialed session, neither of which a preview
    // has.
    //
    // Load failures captured inside PluginLoadOutcome are excluded naturally;
    // Result errors propagate, so a broken plugin install fails this preview
    // exactly as it fails a live session.
    let outcome = plugin_load_outcome_for_cwd(cwd)?;
    prompt.extend_dynamic_sections(cwd_prompt_sections(cwd, Some(&outcome)));
    let message = prompt.render();
    match output_format {
        CliOutputFormat::Text => println!("{message}"),
        CliOutputFormat::Json => {
            let mut all_sections = prompt.static_sections().to_vec();
            all_sections.extend(prompt.dynamic_sections().iter().cloned());
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "kind": "system-prompt",
                    "message": message,
                    "sections": all_sections,
                }))?
            );
        }
    }
    Ok(())
}

/// The `--resume list` session browser: prints available sessions with id,
/// age, message count, and branch — enough context to pick a specific older
/// session. (Bare `--resume` resumes the latest session directly.)
fn list_sessions_cli(output_format: CliOutputFormat) -> Result<(), Box<dyn std::error::Error>> {
    use cli::session::list_managed_sessions;

    let sessions = list_managed_sessions()?;
    if sessions.is_empty() {
        if output_format == CliOutputFormat::Json {
            println!("{}", serde_json::json!({ "sessions": [] }));
        } else {
            println!("No saved sessions found.");
            println!(
                "Start a session first, then use `scode --resume latest` or `scode --resume <id>`."
            );
        }
        return Ok(());
    }

    if output_format == CliOutputFormat::Json {
        let entries: Vec<serde_json::Value> = sessions
            .iter()
            .map(|s| {
                serde_json::json!({
                    "id": s.id,
                    "messages": s.message_count,
                    "modified_ms": u64::try_from(s.modified_epoch_millis).unwrap_or(u64::MAX),
                    "branch": s.branch_name,
                    "summary": s.summary.as_deref().map(cli::session::format_session_summary),
                    "path": s.path.display().to_string(),
                })
            })
            .collect();
        println!("{}", serde_json::json!({ "sessions": entries }));
        return Ok(());
    }

    println!("Available sessions (`scode --resume <id>`, or `scode --resume` for the latest):\n");
    for (i, session) in sessions.iter().enumerate() {
        let age = cli::session::format_session_modified_age(session.modified_epoch_millis);
        let branch = session
            .branch_name
            .as_deref()
            .map_or_default(|b| format!("  branch={b}"));
        let latest = if i == 0 { "  (latest)" } else { "" };
        let summary = session
            .summary
            .as_deref()
            .map(cli::session::format_session_summary)
            .filter(|summary| !summary.is_empty())
            .map_or_default(|summary| format!("  summary={summary}"));
        println!(
            "  {id}  {msgs} msgs  {age}{branch}{summary}{latest}",
            id = session.id,
            msgs = session.message_count,
        );
    }
    println!();
    println!("Tip: `scode --resume` (no id) resumes the most recent session.");
    Ok(())
}

#[allow(clippy::too_many_lines)]
/// CLI entry point for `--resume <id> [commands...]`.
///
/// - With commands: load session, run commands, exit (non-interactive).
/// - Without commands: load session, enter REPL with messages rendered.
///
/// This is the CLI dispatch function; `LiveCli::load_session` handles the
/// data-only operation (no I/O side effects). Display is the caller's job.
fn run_resume(
    session_path: &Path,
    commands: &[String],
    output_format: CliOutputFormat,
    model: &str,
    permission_mode: PermissionMode,
    auth_mode: Option<AuthMode>,
    reasoning_effort: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let session_reference = session_path.display().to_string();
    let (handle, session) = match load_session_reference(&session_reference) {
        Ok(loaded) => loaded,
        Err(error) => {
            if output_format == CliOutputFormat::Json {
                // #77: classify session load errors for downstream consumers
                let full_message = format!("failed to restore session: {error}");
                let kind = classify_error_kind(&full_message);
                let (short_reason, hint) = split_error_hint(&full_message);
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "type": "error",
                        "error": short_reason,
                        "kind": kind,
                        "hint": hint,
                    })
                );
            } else {
                eprintln!("failed to restore session: {error}");
            }
            std::process::exit(1);
        }
    };
    let resolved_path = handle.path.clone();

    if commands.is_empty() {
        if output_format == CliOutputFormat::Json {
            println!(
                "{}",
                serde_json::json!({
                    "kind": "restored",
                    "session_id": session.session_id,
                    "path": handle.path.display().to_string(),
                    "message_count": session.messages().len(),
                })
            );
            return Ok(());
        }
        // No commands — enter the interactive REPL with the restored session.
        let cli = match LiveCli::new(
            model,
            None,
            permission_mode,
            reasoning_effort,
            auth_mode,
            Some((handle, session)),
        ) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("failed to initialize: {e}");
                std::process::exit(1);
            }
        };
        // Enter the REPL loop (it renders banner + any existing messages).
        // Propagate terminal/save errors to the same top-level handler used
        // by a new REPL, after the loop has cleaned up its receiver/editor.
        return dispatch_repl(cli);
    }

    let mut session = session;
    let mut resolved_path = resolved_path;
    for raw_command in commands {
        // Intercept spec commands that have no parse arm before calling
        // SlashCommand::parse — they return Err(SlashCommandParseError) which
        // formats as the confusing circular "Did you mean /X?" message.
        // STUB_COMMANDS covers both completions-filtered stubs and parse-less
        // spec entries; treat both as unsupported in resume mode.
        {
            let cmd_root = raw_command
                .trim_start_matches('/')
                .split_whitespace()
                .next()
                .unwrap_or("");
            if STUB_COMMANDS.contains(&cmd_root) {
                if output_format == CliOutputFormat::Json {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "type": "error",
                            "error": format!("/{cmd_root} is not yet implemented in this build"),
                            "kind": "unsupported_command",
                            "command": raw_command,
                        })
                    );
                } else {
                    eprintln!("/{cmd_root} is not yet implemented in this build");
                }
                std::process::exit(2);
            }
        }
        let command = match SlashCommand::parse(raw_command) {
            Ok(Some(command)) => command,
            Ok(None) => {
                if output_format == CliOutputFormat::Json {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "type": "error",
                            "error": format!("unsupported resumed command: {raw_command}"),
                            "kind": "unsupported_resumed_command",
                            "command": raw_command,
                        })
                    );
                } else {
                    eprintln!("unsupported resumed command: {raw_command}");
                }
                std::process::exit(2);
            }
            Err(error) => {
                if output_format == CliOutputFormat::Json {
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "type": "error",
                            "error": error.to_string(),
                            "command": raw_command,
                        })
                    );
                } else {
                    eprintln!("{error}");
                }
                std::process::exit(2);
            }
        };
        let outcome = if matches!(command, SlashCommand::Compact) {
            run_resumed_compaction(
                &resolved_path,
                model,
                permission_mode,
                auth_mode,
                reasoning_effort.clone(),
            )
        } else {
            run_resume_command(&resolved_path, &session, &command)
        };
        match outcome {
            Ok(ResumeCommandOutcome {
                session: next_session,
                message,
                json,
            }) => {
                if let Some(path) = next_session.persistence_path() {
                    resolved_path = path.to_path_buf();
                }
                session = next_session;
                if output_format == CliOutputFormat::Json {
                    if let Some(value) = json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&value)
                                .expect("resume command json output")
                        );
                    } else if let Some(message) = message {
                        println!("{message}");
                    }
                } else if let Some(message) = message {
                    println!("{message}");
                }
            }
            Err(error) => {
                if output_format == CliOutputFormat::Json {
                    let mut envelope = serde_json::json!({
                        "type": "error",
                        "error": error.to_string(),
                        "command": raw_command,
                    });
                    add_compaction_error_reports(&mut envelope, error.as_ref());
                    eprintln!("{envelope}");
                } else {
                    if let Some(failure) = error.downcast_ref::<CompactionReportedError>() {
                        for report in &failure.reports {
                            eprintln!("{}", format_compaction_notice(report));
                        }
                    }
                    eprintln!("{error}");
                }
                std::process::exit(2);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct ResumeCommandOutcome {
    session: Session,
    message: Option<String>,
    json: Option<serde_json::Value>,
}

/// Resumed /compact uses the same model-backed lifecycle as the REPL.
fn run_resumed_compaction(
    path: &Path,
    model: &str,
    permission_mode: PermissionMode,
    auth_mode: Option<AuthMode>,
    reasoning_effort: Option<String>,
) -> Result<ResumeCommandOutcome, Box<dyn std::error::Error>> {
    let persisted = load_session_reference(&path.display().to_string())?;
    let cli = LiveCli::new(
        model,
        None,
        permission_mode,
        reasoning_effort,
        auth_mode,
        Some(persisted),
    )?;
    // Maintenance runs through the lifecycle port while the turn pump is
    // idle. Keep SIGINT alive until its receipts and final report are saved.
    let _cancel_guard = SignalCancelGuard::install_compaction(cli.lifecycle.clone());
    let outcome = cli.lifecycle.run_compaction().map_err(|message| {
        Box::new(CompactionReportedError {
            message,
            reports: cli
                .lifecycle
                .session_snapshot()
                .last_compaction_report
                .into_iter()
                .collect(),
        }) as Box<dyn std::error::Error>
    })?;
    let skipped = outcome.method.is_none();
    Ok(ResumeCommandOutcome {
        session: cli.lifecycle.session_snapshot(),
        message: Some(format_lifecycle_compaction(&outcome)),
        json: Some(serde_json::json!({
            "kind": "compact", "skipped": skipped,
            "removed_messages": outcome.removed, "kept_messages": outcome.kept,
            "summary_source": outcome.method.as_ref().map(|(_, source)| source.to_string()),
            "report": outcome.report,
        })),
    })
}

fn format_lifecycle_compaction(outcome: &engine_host::session_engine::CompactionOutcome) -> String {
    format_compact_report(
        outcome.removed,
        outcome.kept,
        outcome.method.is_none(),
        outcome
            .method
            .as_ref()
            .map_or(&runtime::CompactionSummarySource::Llm, |(_, source)| source),
        outcome.report.as_ref(),
    )
}

#[allow(clippy::too_many_lines)]
fn run_resume_command(
    session_path: &Path,
    session: &Session,
    command: &SlashCommand,
) -> Result<ResumeCommandOutcome, Box<dyn std::error::Error>> {
    match command {
        SlashCommand::Goal { args } => {
            let store = session.task_store()?;
            let message = store.slash(args.as_deref().unwrap_or_default())?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
                json: Some(store.command(runtime::goal::Command::Get)?),
            })
        }
        SlashCommand::Help => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_repl_help()),
            json: Some(serde_json::json!({ "kind": "help", "text": render_repl_help() })),
        }),
        SlashCommand::Compact => {
            Err("Compaction requires a model-backed session; history preserved".into())
        }
        SlashCommand::Clear { confirm } => {
            if !confirm {
                return Ok(ResumeCommandOutcome {
                    session: session.clone(),
                    message: Some(
                        "clear: confirmation required; rerun with /clear --confirm".to_string(),
                    ),
                    json: Some(serde_json::json!({
                        "kind": "error",
                        "error": "confirmation required",
                        "hint": "rerun with /clear --confirm",
                    })),
                });
            }
            let backup_path = write_session_clear_backup(session, session_path)?;
            let previous_session_id = session.session_id.clone();
            let mut cleared = new_cli_session()?;
            cleared.model.clone_from(&session.model);
            let new_session_id = cleared.session_id.clone();
            let handle = create_managed_session_handle(&new_session_id)?;
            let cleared = cleared.with_persistence_path(handle.path.clone());
            cleared.save_to_path(&handle.path)?;
            Ok(ResumeCommandOutcome {
                session: cleared,
                message: Some(format!(
                    "Session cleared\n  Mode             fresh session\n  Previous session {previous_session_id}\n  Backup           {}\n  Resume previous  scode --resume {}\n  New session      {new_session_id}\n  Session file     {}",
                    backup_path.display(),
                    backup_path.display(),
                    handle.path.display()
                )),
                json: Some(serde_json::json!({
                    "kind": "clear",
                    "previous_session_id": previous_session_id,
                    "new_session_id": new_session_id,
                    "backup": backup_path.display().to_string(),
                    "session_file": handle.path.display().to_string(),
                })),
            })
        }
        SlashCommand::Status => {
            let tracker = UsageTracker::from_session(session);
            let usage = tracker.cumulative_usage();
            let context = status_context(Some(session_path))?;
            let model = session.model.as_deref().unwrap_or("restored-session");
            // Resolved for the model the session was restored with: a resumed
            // session bills whoever the current config says, which need not be
            // whoever paid for the turns already in the transcript.
            let account = engine_host::billing_account_for_model(model, None);
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_status_report(
                    model,
                    StatusUsage {
                        message_count: session.messages().len(),
                        turns: tracker.turns(),
                        latest: tracker.current_turn_usage(),
                        cumulative: usage,
                        estimated_tokens: 0,
                    },
                    default_permission_mode().as_str(),
                    &context,
                    None, // #148: resumed sessions don't have flag provenance
                    &account.describe(),
                )),
                json: Some(status_json_value(
                    session.model.as_deref(),
                    StatusUsage {
                        message_count: session.messages().len(),
                        turns: tracker.turns(),
                        latest: tracker.current_turn_usage(),
                        cumulative: usage,
                        estimated_tokens: 0,
                    },
                    default_permission_mode().as_str(),
                    &context,
                    None, // #148: resumed sessions don't have flag provenance
                    &account,
                )),
            })
        }
        SlashCommand::Sandbox => {
            let cwd = env::current_dir()?;
            let loader = ConfigLoader::default_for(&cwd);
            let runtime_config = loader.load()?;
            let status = resolve_sandbox_status(runtime_config.sandbox(), &cwd);
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_sandbox_report(&status)),
                json: Some(sandbox_json_value(&status)),
            })
        }
        SlashCommand::Cost => {
            let usage = UsageTracker::from_session(session).cumulative_usage();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_cost_report(usage)),
                json: Some(serde_json::json!({
                    "kind": "cost",
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "cache_creation_input_tokens": usage.cache_creation_input_tokens,
                    "cache_read_input_tokens": usage.cache_read_input_tokens,
                    "total_tokens": usage.total_tokens(),
                })),
            })
        }
        SlashCommand::Config { section } => {
            let message = render_config_report(section.as_deref())?;
            let json = render_config_json(section.as_deref())?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
                json: Some(json),
            })
        }
        SlashCommand::ConfigSet { .. } => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some("/config set is only available in interactive REPL mode".to_string()),
            json: None,
        }),
        SlashCommand::Mcp { action, target } => {
            let cwd = env::current_dir()?;
            let args = match (action.as_deref(), target.as_deref()) {
                (None, None) => None,
                (Some(action), None) => Some(action.to_string()),
                (Some(action), Some(target)) => Some(format!("{action} {target}")),
                (None, Some(target)) => Some(target.to_string()),
            };
            let plugin_load_outcome = plugin_load_outcome_for_cwd(&cwd).ok();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(handle_mcp_slash_command_with_plugins(
                    args.as_deref(),
                    &cwd,
                    plugin_load_outcome.as_ref(),
                )?),
                json: Some(handle_mcp_slash_command_json_with_plugins(
                    args.as_deref(),
                    &cwd,
                    plugin_load_outcome.as_ref(),
                )?),
            })
        }
        SlashCommand::Memory => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_memory_report()?),
            json: Some(render_memory_json()?),
        }),
        SlashCommand::Init => {
            // #142: run the init once, then render both text + structured JSON
            // from the same InitReport so both surfaces stay in sync.
            let cwd = env::current_dir()?;
            let report = crate::init::initialize_repo(&cwd)?;
            let message = report.render();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message.clone()),
                json: Some(init_json_value(&report, &message)),
            })
        }
        SlashCommand::Diff => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            let message = render_diff_report_for(&cwd)?;
            let json = render_diff_json_for(&cwd)?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
                json: Some(json),
            })
        }
        SlashCommand::Undo => {
            let already_undone = std::collections::HashSet::new();
            match crate::cli::undo::find_last_undoable_edit(session.messages(), &already_undone) {
                None => Ok(ResumeCommandOutcome {
                    session: session.clone(),
                    message: Some(
                        "Nothing to undo in this session. /undo only restores edit_file and write_file results recorded in the loaded session.".to_string(),
                    ),
                    json: Some(serde_json::json!({
                        "kind": "undo",
                        "applied": false,
                        "reason": "no eligible tool result",
                    })),
                }),
                Some(edit) => {
                    let summary = crate::cli::undo::apply_undo(&edit)?;
                    Ok(ResumeCommandOutcome {
                        session: session.clone(),
                        message: Some(summary),
                        json: Some(serde_json::json!({
                            "kind": "undo",
                            "applied": true,
                            "tool_name": edit.tool_name,
                            "tool_use_id": edit.tool_use_id,
                            "file_path": edit.file_path,
                            "deleted": edit.original_file.is_none(),
                        })),
                    })
                }
            }
        }
        SlashCommand::Version => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(render_version_report()),
            json: Some(version_json_value()),
        }),
        SlashCommand::Export { path } => {
            let export_path = resolve_export_path(path.as_deref(), session)?;
            fs::write(&export_path, render_export_text(session))?;
            let msg_count = session.messages().len();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format!(
                    "Export\n  Result           wrote transcript\n  File             {}\n  Messages         {}",
                    export_path.display(),
                    msg_count,
                )),
                json: Some(serde_json::json!({
                    "kind": "export",
                    "file": export_path.display().to_string(),
                    "message_count": msg_count,
                })),
            })
        }
        SlashCommand::Agents { args } => {
            let cwd = env::current_dir()?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(handle_agents_slash_command(args.as_deref(), &cwd)?),
                json: Some(
                    serde_json::to_value(handle_agents_slash_command_json(args.as_deref(), &cwd)?)
                        .unwrap_or(serde_json::Value::Null),
                ),
            })
        }
        SlashCommand::Cron { args } => Ok(ResumeCommandOutcome {
            session: session.clone(),
            message: Some(cli::cron::run_slash(args.as_deref()).map_err(std::io::Error::other)?),
            json: None,
        }),
        SlashCommand::Skills { args } => {
            if let SkillSlashDispatch::Invoke(_) = classify_skills_slash_command(args.as_deref()) {
                return Err(
                    "resumed /skills invocations are interactive-only; start `scode` and run `/skills <skill>` in the REPL".into(),
                );
            }
            let cwd = env::current_dir()?;
            let plugin_load_outcome = plugin_load_outcome_for_cwd(&cwd)?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(handle_skills_slash_command_with_plugins(
                    args.as_deref(),
                    &cwd,
                    Some(&plugin_load_outcome),
                )?),
                json: Some(handle_skills_slash_command_json_with_plugins(
                    args.as_deref(),
                    &cwd,
                    Some(&plugin_load_outcome),
                )?),
            })
        }
        SlashCommand::Doctor => {
            let report = render_doctor_report(&build_info())?;
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(report.render()),
                json: Some(report.json_value()),
            })
        }
        SlashCommand::Stats => {
            let usage = UsageTracker::from_session(session).cumulative_usage();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(format_cost_report(usage)),
                json: Some(serde_json::json!({
                    "kind": "stats",
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "cache_creation_input_tokens": usage.cache_creation_input_tokens,
                    "cache_read_input_tokens": usage.cache_read_input_tokens,
                    "total_tokens": usage.total_tokens(),
                })),
            })
        }
        SlashCommand::CacheTtl { value, .. } => {
            // No live client here: a value can only become the saved default.
            let message = match value.as_deref() {
                Some(value) => {
                    let pinned = match value {
                        "1h" => Some(true),
                        "5m" => Some(false),
                        _ => None,
                    };
                    runtime::ConfigLoader::default_for(env::current_dir().unwrap_or_default())
                        .save_cache_ttl_1h(pinned)?;
                    format!("Saved · {value} as the prompt cache TTL for new sessions")
                }
                None => "The prompt cache TTL is shown in a running session: /cache ttl".to_owned(),
            };
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(message),
                json: None,
            })
        }
        SlashCommand::History { count } => {
            let limit = parse_history_count(count.as_deref())
                .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
            let entries = collect_session_prompt_history(session);
            let shown: Vec<_> = entries.iter().rev().take(limit).rev().collect();
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(render_prompt_history_report(&entries, limit)),
                json: Some(serde_json::json!({
                    "kind": "history",
                    "total": entries.len(),
                    "showing": shown.len(),
                    "entries": shown.iter().map(|e| serde_json::json!({
                        "timestamp_ms": e.timestamp_ms,
                        "text": e.text,
                    })).collect::<Vec<_>>(),
                })),
            })
        }
        SlashCommand::Unknown(name) => Err(format_unknown_slash_command(name).into()),
        // /session list can be served from the sessions directory without a live session.
        SlashCommand::Session {
            action: Some(ref act),
            ..
        } if act == "list" => {
            let sessions = list_managed_sessions().unwrap_or_default();
            let session_ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
            let session_details: Vec<serde_json::Value> = sessions
                .iter()
                .map(|session| {
                    serde_json::json!({
                        "id": session.id,
                        "path": session.path.display().to_string(),
                        "message_count": session.message_count,
                        "updated_at_ms": session.updated_at_ms,
                        "lifecycle": session.lifecycle.json_value(),
                    })
                })
                .collect();
            let active_id = session.session_id.clone();
            let text = render_session_list(&active_id).unwrap_or_else(|e| format!("error: {e}"));
            Ok(ResumeCommandOutcome {
                session: session.clone(),
                message: Some(text),
                json: Some(serde_json::json!({
                    "kind": "session_list",
                    "sessions": session_ids,
                    "session_details": session_details,
                    "active": active_id,
                })),
            })
        }
        SlashCommand::Questions { .. }
        | SlashCommand::Bughunter { .. }
        | SlashCommand::Commit { .. }
        | SlashCommand::Pr { .. }
        | SlashCommand::Issue { .. }
        | SlashCommand::Ultraplan { .. }
        | SlashCommand::Teleport { .. }
        | SlashCommand::DebugToolCall { .. }
        | SlashCommand::Resume { .. }
        | SlashCommand::Model { .. }
        | SlashCommand::Permissions { .. }
        | SlashCommand::Auth { .. }
        | SlashCommand::Account { .. }
        | SlashCommand::Session { .. }
        | SlashCommand::Plugins { .. }
        | SlashCommand::Login
        | SlashCommand::Logout
        | SlashCommand::Vim
        | SlashCommand::Upgrade
        | SlashCommand::Share
        | SlashCommand::Feedback
        | SlashCommand::Files
        | SlashCommand::Fast
        | SlashCommand::Exit
        | SlashCommand::Summary
        | SlashCommand::Desktop
        | SlashCommand::Brief
        | SlashCommand::Advisor
        | SlashCommand::Stickers
        | SlashCommand::Insights
        | SlashCommand::Thinkback
        | SlashCommand::ReleaseNotes
        | SlashCommand::SecurityReview
        | SlashCommand::Keybindings
        | SlashCommand::PrivacySettings
        | SlashCommand::Plan { .. }
        | SlashCommand::Review { .. }
        | SlashCommand::Tasks { .. }
        | SlashCommand::Theme { .. }
        | SlashCommand::Voice { .. }
        | SlashCommand::Usage { .. }
        | SlashCommand::Rename { .. }
        | SlashCommand::Copy { .. }
        | SlashCommand::Hooks { .. }
        | SlashCommand::Context { .. }
        | SlashCommand::Color { .. }
        | SlashCommand::Effort { .. }
        | SlashCommand::Branch { .. }
        | SlashCommand::Rewind { .. }
        | SlashCommand::Ide { .. }
        | SlashCommand::Tag { .. }
        | SlashCommand::OutputStyle { .. }
        | SlashCommand::AddDir { .. } => Err("unsupported resumed slash command".into()),
    }
}

fn run_stale_base_preflight(flag_value: Option<&str>) {
    let Ok(cwd) = env::current_dir() else {
        return;
    };
    let source = resolve_expected_base(flag_value, &cwd);
    let state = check_base_commit(&cwd, source.as_ref());
    if let Some(warning) = format_stale_base_warning(&state) {
        eprintln!("{warning}");
    }
}

#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
fn run_repl(
    model: String,
    allowed_tools: Option<AllowedToolSet>,
    permission_mode: PermissionMode,
    base_commit: Option<String>,
    reasoning_effort: Option<String>,
    allow_broad_cwd: bool,
    auth_mode: Option<AuthMode>,
) -> Result<(), Box<dyn std::error::Error>> {
    enforce_broad_cwd_policy(allow_broad_cwd, CliOutputFormat::Text)?;
    run_stale_base_preflight(base_commit.as_deref());
    let cli = LiveCli::new(
        &model,
        allowed_tools,
        permission_mode,
        reasoning_effort,
        auth_mode,
        None,
    )?;

    dispatch_repl(cli)
}

/// New and resumed sessions share renderer selection and error propagation.
#[inline]
fn dispatch_repl(cli: LiveCli) -> Result<(), Box<dyn std::error::Error>> {
    // One input owner for both entry paths; its returned error reaches main's
    // normal diagnostic and nonzero-exit handling. Startup `off` only starts
    // the queue disabled, like `/config set queue off`.
    run_repl_iocraft_dispatch(cli, input_queue::QueueMode::from_env())
}

/// Resolves when the OS delivers Ctrl-Break; on non-Windows it never resolves.
///
/// Windows-only cancellation channel — see [`SignalCancelGuard`] for why a
/// Ctrl-C-only monitor is unreachable from a parent that used
/// `CREATE_NEW_PROCESS_GROUP`. If the handler can't be registered we fall back
/// to pending so the `select!` still runs on Ctrl-C alone.
#[cfg(windows)]
async fn ctrl_break_cancel_signal() {
    match tokio::signal::windows::ctrl_break() {
        Ok(mut stream) => {
            stream.recv().await;
        }
        Err(_) => std::future::pending::<()>().await,
    }
}

#[cfg(not(windows))]
async fn ctrl_break_cancel_signal() {
    std::future::pending::<()>().await;
}

/// Installs a process SIGINT / Ctrl-C handler for the duration of a
/// **non-interactive one-shot operation** (`scode <prompt>` or resumed
/// `/compact`, incl. `--output-format json`), translating the signal into a
/// cancellation request. For turns this is `EngineCommand::Cancel` across the
/// seam. The pump then aborts the in-flight turn — the running tool returns an
/// interrupted result and the turn ends `cancelled`, so the process still
/// prints its final text / JSON and exits cleanly (exit 0), matching the
/// pre-seam behavior that the old `HookAbortMonitor` provided.
///
/// Interactive REPL turns cancel through the input path
/// (`LiveCliDriver::abort_current_turn`), so this guard is scoped to the
/// one-shot entrypoint, which has no key-reader thread and would otherwise take
/// SIGINT's default disposition (hard-kill, non-zero exit, no output).
///
/// The monitor runs on its own current-thread tokio runtime (the renderer is
/// otherwise tokio-free). Dropping the guard stops it: the stop channel wakes
/// the blocking waiter, which wins the `select!` and lets the runtime unwind.
///
/// On Windows it also listens for Ctrl-Break, because a parent that spawns
/// `scode` with `CREATE_NEW_PROCESS_GROUP` — the standard way a job runner
/// isolates cancellation so it doesn't signal its whole console — *cannot*
/// deliver Ctrl-C: Windows disables Ctrl-C for a new process group, leaving
/// `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid)` as the only way to reach
/// it. Both mean the same thing here, so both raise `Cancel`.
struct SignalCancelGuard {
    stop_tx: Option<std::sync::mpsc::Sender<()>>,
    join_handle: Option<std::thread::JoinHandle<()>>,
}

impl SignalCancelGuard {
    fn install(commands: std::sync::mpsc::Sender<EngineCommand>) -> Self {
        Self::install_with_cancel(move || {
            let _ = commands.send(EngineCommand::Cancel);
        })
    }

    fn install_compaction(lifecycle: Arc<dyn SessionLifecycle>) -> Self {
        Self::install_with_cancel(move || lifecycle.cancel_compaction())
    }

    fn install_with_cancel(cancel: impl Fn() + Send + 'static) -> Self {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let join_handle = thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                // Blocking waiter for the drop signal; it returns the moment the
                // guard is dropped (or its sender disconnects), ending the turn.
                let stop = tokio::task::spawn_blocking(move || {
                    let _ = stop_rx.recv();
                });
                tokio::select! {
                    result = tokio::signal::ctrl_c() => {
                        if result.is_ok() {
                            cancel();
                        }
                    }
                    () = ctrl_break_cancel_signal() => {
                        cancel();
                    }
                    _ = stop => {}
                }
            });
        });
        Self {
            stop_tx: Some(stop_tx),
            join_handle: Some(join_handle),
        }
    }
}

impl Drop for SignalCancelGuard {
    fn drop(&mut self) {
        if let Some(stop_tx) = self.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        if let Some(join_handle) = self.join_handle.take() {
            // The monitor exits within a few ms of the stop signal (or right
            // after it delivered a Cancel). Bound the wait so a wedged signal
            // driver can never hang process teardown — mirrors the old
            // HookAbortMonitor's timed join.
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
            while !join_handle.is_finished() {
                if std::time::Instant::now() >= deadline {
                    return;
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
            let _ = join_handle.join();
        }
    }
}

/// Callback type for interactive slash commands that need user selection
/// via iocraft's InputSlot (replaces dialoguer FuzzySelect/Select in the
/// iocraft REPL path).
///
/// Returns `Option<SlashSelectionHandler>` to support chained interactions
/// (tree navigation). A struct wrapper breaks the recursive type alias cycle.
type SlashSelectionCallback =
    dyn FnOnce(&str, &Arc<Mutex<LiveCli>>, &repl_ui::OutputSender) -> Option<SlashSelectionHandler>;

struct SlashSelectionHandler(Box<SlashSelectionCallback>);

/// Events from all sources into the coordinator REPL loop.
///
/// Multi-producer single-consumer: iocraft UI produces `Human`, the
/// A2A poller produces `PeerMessage`, the engine event bridge produces
/// `SubagentCompleted`, and the turn runner produces `TurnComplete`.
enum CoordinatorEvent {
    Human(repl_ui::InputEvent),
    Interactions(engine_events::InteractionSnapshot),
    InteractionInput(engine_events::TurnInput),
    InteractionError(String),
    CommandResult {
        id: u64,
        result: Result<serde_json::Value, String>,
    },
    /// A peer's message, plus the acknowledgement its receiver waits on.
    ///
    /// The receiver must not advance its durable cursor past a message that is
    /// only sitting in this channel: a crash then loses it silently, with the
    /// sender already told "delivered". So it blocks on this ack until the
    /// turn has completed or the user explicitly cancelled it, which makes
    /// the channel back-pressured rather than a place messages accumulate behind the
    /// cursor. Dropping the sender is a refusal and re-delivers.
    PeerMessage(runtime::mailbox::MailboxRecord, mpsc::Sender<()>),
    SubagentCompleted {
        prompt: String,
        display: String,
    },
    /// A background shell or monitor the model started has ended.
    ///
    /// Uses the same idle wake-up and active-turn intake as sub-agent results.
    BackgroundTaskCompleted {
        prompt: String,
        display: String,
    },
    InputCommitted(engine_events::InputView),
    InputDeferred(Vec<engine_events::TurnInput>),
    InteractionDeliveryReturned(engine_events::InteractionReceipt),
    PumpQueue,
    TurnStarted,
    TurnFailing,
    TurnComplete(ReplTurnOutcome),
}

enum ReplTurnOutcome {
    Completed,
    Cancelled,
    Failed,
}

/// Build a mailbox sink that waits for terminal handling by the coordinator.
///
/// The return value is what the inbox receiver uses to decide whether to
/// advance its durable cursor, so "handed over" is not good enough — a message
/// queued behind a long turn with the cursor already past it is lost on a crash,
/// silently, after its sender was told it was delivered. Blocking the receive
/// thread here is the point: it is the back-pressure that keeps the cursor and
/// the consumer in step.
///
/// Refuse delivery when the coordinator drops the receipt or shuts down. In
/// particular, closing the engine must not acknowledge an interrupted turn.
///
/// `wrap` packs the message and its receipt into the REPL coordinator's event.
fn peer_turn_sink<E: Send + 'static>(
    tx: mpsc::Sender<E>,
    wrap: impl Fn(runtime::mailbox::MailboxRecord, mpsc::Sender<()>) -> E + Send + Sync,
    stop: runtime::HookAbortSignal,
) -> impl Fn(&runtime::mailbox::MailboxRecord) -> bool + Send + Sync {
    move |msg| {
        let (ack_tx, ack_rx) = mpsc::channel();
        if tx.send(wrap(msg.clone(), ack_tx)).is_err() {
            return false;
        }
        ack_rx.recv().is_ok() && !stop.is_aborted()
    }
}

/// Show an interactive selection question via iocraft's InputSlot and
/// register a callback to handle the answer. The coordinator loop routes
/// the `QuestionAnswer` event to the returned handler.
///
/// The input view resolves selection gestures; handlers consume the actual value.
#[inline]
fn show_slash_selection(
    ui: &repl_ui::UiCommandSender,
    question: repl_ui::QuestionPromptView,
    on_selected: impl FnOnce(
            String,
            &Arc<Mutex<LiveCli>>,
            &repl_ui::OutputSender,
        ) -> Option<SlashSelectionHandler>
        + 'static,
) -> SlashSelectionHandler {
    ui.show_question(question);
    SlashSelectionHandler(Box::new(move |answer: &str, cli, out| {
        on_selected(answer.to_string(), cli, out)
    }))
}

/// Stage the model choice until effort is confirmed so Escape leaves it intact.
fn show_effort_selection(
    ui: &repl_ui::UiCommandSender,
    cli: &Arc<Mutex<LiveCli>>,
    model: Option<String>,
) -> Option<SlashSelectionHandler> {
    let current = cli.lock().expect("LiveCli mutex poisoned");
    let selected_model = model
        .clone()
        .unwrap_or_else(|| current.lifecycle.current_model());
    let (resolved, levels) = current.lifecycle.effort_options(&selected_model).ok()?;
    let (preference, effective) = current.lifecycle.current_effort();
    drop(current);
    if levels.is_empty() {
        return None;
    }
    Some(show_slash_selection(
        ui,
        cli::turn_settings::effort_question(
            &resolved,
            effective.as_deref(),
            preference.as_deref(),
            &levels,
            model.is_some(),
        ),
        move |level, cli, out| {
            let mut current = cli.lock().expect("LiveCli mutex poisoned");
            let result = (|| -> Result<(), Box<dyn std::error::Error>> {
                if let Some(model) = model {
                    current.set_model(Some(model))?;
                }
                current.lifecycle.set_effort(&level)?;
                current.print_effort();
                current.persist_session()?;
                Ok(())
            })();
            if let Err(error) = result {
                out.println(&format!(
                    "{}{error}{}",
                    theme().fg_seq(TextRole::Error),
                    RESET
                ));
            }
            None
        },
    ))
}

// ──────────────────────────────────────────────────────────────────────
// One-shot per-turn cancel monitor.
//
// A one-shot text turn blocks on the engine seam, so it needs a side channel
// to catch ESC / Ctrl-C mid-turn and cancel. On Unix a bare ESC (0x1b) can't be
// reliably read through crossterm's event system, so we poll termios directly
// — exactly what the pre-seam HookAbortMonitor did. The sink is the seam
// (`EngineCommand::Cancel`), not a raw abort-signal handle.
// ──────────────────────────────────────────────────────────────────────

#[cfg(unix)]
std::thread_local! {
    static ORIGINAL_TERMIOS: std::cell::RefCell<Option<nix::sys::termios::Termios>> =
        const { std::cell::RefCell::new(None) };
}

/// Enable raw mode via `nix::sys::termios` (no crossterm). Returns `true` on
/// success; call `disable_raw_mode_unix()` to restore.
#[cfg(unix)]
fn enable_raw_mode_unix() -> bool {
    use nix::sys::termios::{self, SetArg, SpecialCharacterIndices};

    let stdin = std::io::stdin();
    let Ok(original) = termios::tcgetattr(&stdin) else {
        return false;
    };
    ORIGINAL_TERMIOS.with(|cell| *cell.borrow_mut() = Some(original.clone()));

    let mut raw = original;
    termios::cfmakeraw(&mut raw);
    // Non-blocking: VMIN=0, VTIME=0 → read() returns immediately with 0 bytes
    // when nothing is available; poll() handles the wait.
    raw.control_chars[SpecialCharacterIndices::VMIN as usize] = 0;
    raw.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
    termios::tcsetattr(&stdin, SetArg::TCSANOW, &raw).is_ok()
}

/// Restore terminal settings saved by `enable_raw_mode_unix`.
#[cfg(unix)]
fn disable_raw_mode_unix() {
    use nix::sys::termios::{self, SetArg};

    let stdin = std::io::stdin();
    ORIGINAL_TERMIOS.with(|cell| {
        if let Some(original) = cell.borrow().as_ref() {
            let _ = termios::tcsetattr(&stdin, SetArg::TCSANOW, original);
        }
    });
}

/// Which abort key `poll_abort_key` detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortKey {
    None,
    /// ESC (0x1b) — cancels the current turn, never exits.
    Esc,
    /// Ctrl-C (0x03) — cancels the current turn; a second press within 800ms
    /// exits the process (CC parity).
    CtrlC,
}

/// Poll stdin for an abort key (ESC = 0x1b, Ctrl-C = 0x03) on Unix.
#[cfg(unix)]
fn poll_abort_key(timeout: Duration) -> AbortKey {
    use nix::poll::{self, PollFd, PollFlags, PollTimeout};
    use std::os::fd::AsFd;
    use std::os::unix::io::AsRawFd;

    let stdin = std::io::stdin();
    let poll_timeout = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::from(50u16));
    let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
    let ready = poll::poll(&mut fds, poll_timeout).unwrap_or(0);
    if ready <= 0 {
        return AbortKey::None;
    }
    let revents = fds[0].revents().unwrap_or(PollFlags::empty());
    if !revents.contains(PollFlags::POLLIN) {
        return AbortKey::None;
    }
    let mut buf = [0u8; 1];
    match nix::unistd::read(stdin.as_raw_fd(), &mut buf) {
        Ok(1) if buf[0] == 0x03 => AbortKey::CtrlC,
        Ok(1) if buf[0] == 0x1b => AbortKey::Esc,
        _ => AbortKey::None,
    }
}

/// Poll stdin for an abort key via crossterm's event system (Windows).
#[cfg(not(unix))]
fn poll_abort_key(timeout: Duration) -> AbortKey {
    use crossterm::event::{self, Event, KeyCode, KeyEventKind};
    if !event::poll(timeout).unwrap_or(false) {
        return AbortKey::None;
    }
    if let Ok(Event::Key(key)) = event::read() {
        if key.kind != KeyEventKind::Press {
            return AbortKey::None;
        }
        if key.code == KeyCode::Esc {
            return AbortKey::Esc;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(event::KeyModifiers::CONTROL) {
            return AbortKey::CtrlC;
        }
    }
    AbortKey::None
}

#[derive(Default)]
struct MonitorInner {
    /// Set by `suspend()` — the monitor should stop polling + restore cooked mode.
    suspend_requested: bool,
    /// Set by the monitor once it has parked (cooked mode restored).
    suspended: bool,
    /// Set by `Drop` — the monitor should exit.
    stop: bool,
}

struct MonitorCtl {
    inner: Mutex<MonitorInner>,
    cv: std::sync::Condvar,
}

/// A per-turn ESC / Ctrl-C monitor for a one-shot text turn. Polls the terminal on a
/// dedicated thread and sends `EngineCommand::Cancel` across the seam when the
/// user aborts. `suspend()`/`resume()` let the turn hand stdin to an interactive
/// prompter (permission / question dialog) without the monitor eating the reply.
struct ReplTurnCancelMonitor {
    ctl: Arc<MonitorCtl>,
    join: Option<thread::JoinHandle<()>>,
}

impl ReplTurnCancelMonitor {
    fn install(commands: mpsc::Sender<EngineCommand>) -> Self {
        let ctl = Arc::new(MonitorCtl {
            inner: Mutex::new(MonitorInner::default()),
            cv: std::sync::Condvar::new(),
        });
        let ctl_thread = Arc::clone(&ctl);
        let join = thread::Builder::new()
            .name("repl-cancel-monitor".into())
            .spawn(move || {
                // Without an interactive terminal there is nothing to poll; mark
                // parked so `suspend()` never blocks, and idle until stopped.
                if !io::stdin().is_terminal() {
                    let mut guard = ctl_thread
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.suspended = true;
                    ctl_thread.cv.notify_all();
                    while !guard.stop {
                        guard = ctl_thread
                            .cv
                            .wait(guard)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                    return;
                }

                #[cfg(unix)]
                let mut raw = enable_raw_mode_unix();
                #[cfg(not(unix))]
                let mut raw = crossterm::terminal::enable_raw_mode().is_ok();

                loop {
                    {
                        let mut guard = ctl_thread
                            .inner
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if guard.stop {
                            break;
                        }
                        if guard.suspend_requested {
                            if raw {
                                #[cfg(unix)]
                                disable_raw_mode_unix();
                                #[cfg(not(unix))]
                                {
                                    let _ = crossterm::terminal::disable_raw_mode();
                                }
                                raw = false;
                            }
                            guard.suspended = true;
                            ctl_thread.cv.notify_all();
                            while guard.suspend_requested && !guard.stop {
                                guard = ctl_thread
                                    .cv
                                    .wait(guard)
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                            }
                            guard.suspended = false;
                            if guard.stop {
                                break;
                            }
                            #[cfg(unix)]
                            {
                                raw = enable_raw_mode_unix();
                            }
                            #[cfg(not(unix))]
                            {
                                raw = crossterm::terminal::enable_raw_mode().is_ok();
                            }
                            continue;
                        }
                    }
                    match poll_abort_key(Duration::from_millis(50)) {
                        AbortKey::None => {}
                        AbortKey::Esc => {
                            let _ = commands.send(EngineCommand::Cancel);
                        }
                        AbortKey::CtrlC => {
                            if cancel::is_double_ctrlc() {
                                if raw {
                                    #[cfg(unix)]
                                    disable_raw_mode_unix();
                                    #[cfg(not(unix))]
                                    {
                                        let _ = crossterm::terminal::disable_raw_mode();
                                    }
                                }
                                eprintln!();
                                std::process::exit(0);
                            }
                            cancel::record_ctrlc();
                            let _ = commands.send(EngineCommand::Cancel);
                        }
                    }
                }

                if raw {
                    #[cfg(unix)]
                    disable_raw_mode_unix();
                    #[cfg(not(unix))]
                    {
                        let _ = crossterm::terminal::disable_raw_mode();
                    }
                }
            })
            .expect("spawn repl-cancel-monitor thread");
        Self {
            ctl,
            join: Some(join),
        }
    }

    /// Pause polling + restore cooked mode so an interactive prompter can read
    /// stdin. Blocks until the monitor has parked (or already inert).
    fn suspend(&self) {
        let mut guard = self
            .ctl
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.stop {
            return;
        }
        guard.suspend_requested = true;
        self.ctl.cv.notify_all();
        while !guard.suspended && !guard.stop {
            guard = self
                .ctl
                .cv
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// Resume key polling after an interactive prompt.
    fn resume(&self) {
        let mut guard = self
            .ctl
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.suspend_requested = false;
        self.ctl.cv.notify_all();
    }
}

impl Drop for ReplTurnCancelMonitor {
    fn drop(&mut self) {
        {
            let mut guard = self
                .ctl
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.stop = true;
            self.ctl.cv.notify_all();
        }
        if let Some(join) = self.join.take() {
            // The monitor wakes within ~50ms of the stop signal. Bound the wait
            // so a wedged terminal can't hang the REPL between turns.
            let deadline = Instant::now() + Duration::from_millis(300);
            while !join.is_finished() {
                if Instant::now() >= deadline {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            let _ = join.join();
        }
    }
}

/// Write an input to scrollback as it runs. Called by the coordinator — the
/// only place that knows whether an input runs now or was queued — so a queued
/// input is echoed when it actually flushes, not when it was typed. The drawing
/// is `received::echo`, the one the turn renderer and transcript replay use; a
/// sub-agent or background result is a one-line notice.
fn echo_input(output: &repl_ui::OutputSender, input: &engine_events::InputView) {
    match input.source {
        input_queue::QueuedKind::Goal(_) => {}
        input_queue::QueuedKind::Subagent
        | input_queue::QueuedKind::Background
        | input_queue::QueuedKind::Interaction(_) => {
            output.println(&input.display);
        }
        _ => output.user_prompt(input.echo()),
    }
}

/// Peer-messaging health, not raw receiver errors, reaches the footer. An
/// outage that heals within the grace period shows nothing, and the tip clears
/// itself once receiving recovers and no send waits. Detail stays in `/status`.
fn spawn_a2a_health_tip(agent: String, ui: repl_ui::UiCommandSender) {
    let _ = thread::Builder::new()
        .name("a2a-health-tip".into())
        .spawn(move || {
            let mut shown = None;
            loop {
                let status = engine_host::peer::status(&agent);
                let tip = a2a_health_tip(&status);
                if tip != shown {
                    ui.set_status_tip(repl_ui::StatusSource::A2a, tip.clone());
                    shown = tip;
                }
                thread::sleep(Duration::from_secs(2));
            }
        });
}

fn a2a_health_tip(status: &runtime::mailbox::PeerStatus) -> Option<engine_core::Tip> {
    let mut problems = Vec::new();
    if let Some(receiving) = receiving_problem(&status.health, status.error.as_deref()) {
        problems.push(receiving);
    }
    let sending = &status.sending;
    if sending.level == "warn" {
        let sends = if sending.queued == 1 { "send" } else { "sends" };
        problems.push(format!(
            "{} {sends} queued{}",
            sending.queued,
            outage_age(sending.oldest_secs)
        ));
    }
    // Important, not Urgent: it stays visible at the prompt, but the footer
    // does not hold it through every turn of a session that may not use A2A
    // at all.
    (!problems.is_empty()).then(|| engine_core::Tip {
        priority: engine_core::TipPriority::Important,
        message: format!("A2A: {} · /status", problems.join("; ")),
    })
}

/// What fails in receiving, once it is past the grace period.
fn receiving_problem(
    health: &runtime::mailbox::ReceiverHealth,
    binding_error: Option<&str>,
) -> Option<String> {
    if !matches!(health.level, "warn" | "fail") {
        return None;
    }
    let what = match health.failing.as_slice() {
        [] if health.level == "fail"
            && binding_error
                .is_some_and(|error| error.contains(runtime::nexus_mailbox::JOINING_CAUSE)) =>
        {
            "joining this machine's node".to_string()
        }
        [] if health.level == "fail"
            && binding_error.is_some_and(|error| {
                error.contains(runtime::nexus_mailbox::MISSING_CREDENTIAL_CAUSE)
            }) =>
        {
            "not joined".to_string()
        }
        [] if health.level == "fail" => "node binding unusable".to_string(),
        [] => "receiving not yet recovered".to_string(),
        [(scope, _)] => format!("{scope} failing"),
        [(scope, _), rest @ ..] => format!("{scope} and {} more failing", rest.len()),
    };
    Some(format!("{what}{}", outage_age(health.outage_secs)))
}

/// ` for <age>` in minutes from a minute on, else in seconds.
fn outage_age(secs: Option<u64>) -> String {
    match secs {
        Some(secs) if secs >= 60 => format!(" for {}m", secs / 60),
        Some(secs) => format!(" for {secs}s"),
        None => String::new(),
    }
}

/// The footer's cache-TTL tip and whether it offers a choice. Pinned, the tip
/// suggests the other TTL; automatic, it is a stop only while a move to 1h
/// waits for a cold point, which can be applied now or pinned instead.
fn cache_tip(session_id: &str, model: &str) -> repl_ui::CacheTip {
    let advice = engine_core::cache_advisor::ttl_advice(session_id, model);
    let just_switched = engine_core::cache_ttl::take_switch_notice(session_id);
    let actionable = advice.as_ref().is_some_and(|advice| {
        if advice.auto {
            !just_switched && advice.auto_target() == 3600 && advice.effective_seconds == 300
        } else {
            advice.pending.is_none()
                && advice.has_saving
                && advice.suggested_seconds != advice.effective_seconds
        }
    });
    repl_ui::CacheTip {
        tip: engine_core::cache_advisor::session_tip(session_id, model, just_switched),
        advice,
        actionable,
    }
}

/// Choose this session's prompt-cache TTL and save it as the default. Returns
/// the one-line notice saying when it takes effect.
fn apply_cache_ttl(
    session_id: &str,
    choice: engine_core::cache_ttl::TtlChoice,
    force_now: bool,
) -> String {
    use engine_core::cache_ttl::TtlChoice;
    engine_core::cache_ttl::choose(session_id, choice, force_now);
    let saved = runtime::ConfigLoader::default_for(env::current_dir().unwrap_or_default())
        .save_cache_ttl_1h(match choice {
            TtlChoice::OneHour => Some(true),
            TtlChoice::FiveMinutes => Some(false),
            TtlChoice::Auto => None,
        });
    let when = match (choice, force_now) {
        (TtlChoice::OneHour, false) => {
            "1h from the next cold start (idle past the TTL, compact, resume)"
        }
        (TtlChoice::OneHour, true) => "1h from the next request (rewrites the cached prefix once)",
        (TtlChoice::FiveMinutes, _) => "5m from the next request",
        (TtlChoice::Auto, false) => {
            "auto: follows this session's cache stats (to 5m at once, to 1h at the next cold start)"
        }
        (TtlChoice::Auto, true) => {
            "auto: follows this session's cache stats, from the next request"
        }
    };
    match saved {
        Ok(_) => format!("Saved · {when}"),
        Err(error) => format!("Applied to this session · could not save: {error}"),
    }
}

/// What a new unpinned session starts from: `1h, learned …` or `5m (nothing learned yet)`.
fn ttl_default_label() -> String {
    engine_core::cache_ttl::learned_default().map_or_else(
        || "5m for new sessions (nothing learned yet)".to_owned(),
        |learned| {
            format!(
                "{} for new sessions, learned from {}",
                engine_core::cache_advisor::ttl_label(learned.ttl_seconds),
                learned.session
            )
        },
    )
}

/// `Prompt cache TTL: …` for `/cache` and `/cache ttl`.
fn cache_ttl_status(session_id: &str, model: &str) -> String {
    use engine_core::cache_advisor::{ttl_label, MIN_INTERVALS};
    let status = engine_core::cache_ttl::status(session_id);
    let now = status.effective_seconds.map_or("not sent yet", ttl_label);
    if status.auto {
        let verdict = engine_core::cache_advisor::ttl_advice(session_id, model).map_or(
            String::new(),
            |advice| {
                let target = advice.auto_target();
                let heading = if target == advice.effective_seconds {
                    String::new()
                } else if target == 3600 {
                    ", switching to 1h at the next cold start".to_owned()
                } else {
                    format!(", switching to {} at the next request", ttl_label(target))
                };
                if !advice.has_evidence {
                    format!(
                        ": collecting {}/{MIN_INTERVALS} reuse intervals{heading}",
                        advice.intervals
                    )
                } else if advice.has_saving {
                    format!(
                        ": {} ≈{:.0}% cheaper here{heading}",
                        ttl_label(advice.suggested_seconds),
                        advice.saving_pct()
                    )
                } else {
                    format!(": 5m and 1h within 10% here{heading}")
                }
            },
        );
        return format!(
            "Prompt cache TTL: {now} · auto{verdict} · {}",
            ttl_default_label()
        );
    }
    let pending = status.pending.map_or(String::new(), |pending| {
        let (label, when) = pending.describe();
        format!(" · pending {label} {when}")
    });
    format!("Prompt cache TTL: {now}{pending}")
}

fn run_repl_iocraft_dispatch(
    mut cli: LiveCli,
    mode: input_queue::QueueMode,
) -> Result<(), Box<dyn std::error::Error>> {
    render::terminal_palette::initialize();
    render::grapheme_probe::measure();
    cli.is_repl = true;
    // Banner + restored history: on resume the iocraft REPL must replay the
    // session's messages to scrollback, not just the banner — otherwise a resumed conversation looks empty. Both come from
    // one println in spawn_repl_ui, before raw mode.
    let banner = {
        let banner = cli.startup_banner();
        let history = cli.render_restored_scrollback();
        if history.is_empty() {
            banner
        } else {
            format!("{banner}\n{history}")
        }
    };
    let permission_label = cli.lifecycle.current_permission_mode().as_str().to_string();
    // The TTL panel applies a choice without the LiveCli lock a turn holds.
    let ttl_lifecycle = Arc::clone(&cli.lifecycle);
    // On resume, seed the status line with the session's running totals so the
    // ChromeSlot shows the previous result. Fresh-session guidance belongs
    // to the shared footer, leaving the upper status area empty until needed.
    let resume_status = cli.resume_status_line();

    // iocraft owns stdin (raw mode) and delivers Ctrl-C / ESC as key events;
    // Esc flushes pending input; Ctrl+C always sends Cancel across the seam.
    // There is no separate raw-mode HookAbortMonitor.
    let commands = cli.engine_handle.commands.clone();
    let mut questions = cli::interactions::Questions::default();
    if runtime::experiments::is_enabled(runtime::experiments::Experiment::NonblockingInteractions) {
        questions.configure(&commands);
    }
    let _ = commands.send(EngineCommand::BackgroundTask {
        action: engine_events::BackgroundTaskAction::Watch,
    });

    let shared_mode = input_queue::shared_queue_mode(mode);
    cli.shared_queue_mode = Some(Arc::clone(&shared_mode));

    // Spawn the iocraft REPL UI on a dedicated thread, then decompose the
    // handle so `input_rx` can be forwarded into the unified event channel.
    // The panel starts from whatever the session's filesystem has persisted —
    // its own, so a resumed session shows its todos and not the CLI's cwd.
    // ↑ recalls the session's earlier prompts, so a resumed session continues
    // its own input history.
    let session = cli.lifecycle.session_snapshot();
    let seed_todos = session.current_todos();
    let input_history = collect_session_prompt_history(&session)
        .into_iter()
        .map(|entry| entry.text)
        .collect();
    drop(session);
    // The staging-area queue, shared between this coordinator loop and the UI
    // thread's `↑` handler: on empty-buffer `↑` the UI pops the newest human
    // queued message back into the input slot (skipping a2a/peer). Created
    // before the UI so the dequeue hook can capture it.
    let coord = Arc::new(Mutex::new(input_queue::TurnInputCoordinator::<
        mpsc::Sender<()>,
    >::new()));
    // UI input, peer messages, sub-agent results and turn completion converge
    // on this channel so idle delivery needs no polling.
    let (coord_tx, coord_rx) = mpsc::channel::<CoordinatorEvent>();
    let dequeue_hook: repl_ui::UpArrowDequeueHook = {
        let coord = Arc::clone(&coord);
        let coord_tx = coord_tx.clone();
        Arc::new(move || {
            let mut queue = coord
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let recalled = queue.dequeue_all_human();
            // Recall can leave only a held message behind, which changes what
            // Esc does. The loop publishes that; during a turn a pump does
            // nothing else.
            if recalled.is_some() && queue.is_running() {
                let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
            }
            recalled
        })
    };
    let completions = Arc::new(Mutex::new(commands::CompletionContext::default()));
    // Taken before `cli` moves into the shared lock, and used by the local
    // mailbox poller below: reading it back through the lock would have the
    // coordinator thread contend with every turn for a value that cannot change.
    let session_agent_name = cli.lifecycle.agent_name();
    // The session's one receiver, further down, runs on this peer namespace,
    // the same one its `send` tool writes through.
    //
    // Keyed by the name the LIVE SESSION answers to rather than re-derived
    // here: the session already resolved it (config `agentName`, else derived
    // from its workspace) and signs outbound messages with it, and a second
    // derivation from the process directory is how a peer's reply arrives at
    // an inbox nothing is polling. `attach` reuses the session's selected
    // mailbox, including a pending binding that this receiver retries.
    let peer = engine_host::peer::attach(&session_agent_name);
    let mut peer_session_id = cli.lifecycle.session_handle().id;
    // Scheduled jobs fire through this same mailbox, so a job this agent
    // created comes back into this coordinator like a peer message. Started
    // before the UI takes keys: its Scheduled tab runs a job now through this
    // scheduler, and the startup work between here and the coordinator loop
    // (git position, completions) can take seconds on a loaded machine. A fire
    // before the receiver below starts waits in the mailbox like any message.
    if !tools::cron_tools_disabled() {
        runtime::cron_scheduler::start_once(|| {
            runtime::cron_scheduler::Firing::new(peer.mailbox())
        });
    }
    let repl = repl_ui::spawn_repl_ui(
        &permission_label,
        &banner,
        seed_todos,
        input_history,
        Some(dequeue_hook),
        Arc::clone(&completions),
        resume_status
            .as_ref()
            .map(|status| (status, cli.lifecycle.usage_snapshot().turns())),
    );
    cli.completions = Some(completions);
    cli.refresh_completions();
    let (repl_output, repl_ui_cmd, input_rx, repl_spinner, repl_join) = repl.split();
    repl_ui_cmd.set_cache_tip(cli.cache_ttl_tip());
    repl_ui_cmd.set_workspace_position(workspace_position());
    let pending_question_answer: PendingQuestionAnswer = Arc::new(Mutex::new(None));

    // Route LiveCli output through iocraft's OutputSender so it goes
    // through split_for_iocraft and renders correctly in raw mode.
    cli.iocraft_output = Some(repl_output.clone());
    spawn_a2a_health_tip(session_agent_name.clone(), repl_ui_cmd.clone());
    // Consume the engine's one event stream even while the parent is idle.
    // Completion notifications re-enter through the ordinary input queue;
    // turn events still go to the existing renderer in their original order.
    let (turn_tx, turn_rx) = mpsc::channel();
    let engine_events = std::mem::replace(&mut cli.engine_handle.events, turn_rx);
    let completion_tx = coord_tx.clone();
    let task_ui = repl_ui_cmd.clone();
    let activity = repl_spinner.clone();
    let mut prompts = SessionPrompts::new(
        repl_ui_cmd.clone(),
        pending_question_answer.clone(),
        commands.clone(),
    );
    thread::Builder::new()
        .name("repl-engine-events".into())
        .spawn(move || {
            // Upstream dedupes sub-agent completions in the engine now
            // (`SubagentCompletionReady`); background tasks have no such
            // pre-deduped event, so that state stays here.
            let mut background = background_completion::Completions::default();
            while let Ok(event) = engine_events.recv() {
                if prompts.observe(&event) {
                    continue;
                }
                // Background work keeps publishing while the parent is idle.
                // Its UI uses the same seam as every other engine consumer.
                match &event {
                    EngineEvent::Interactions(snapshot) => {
                        let _ =
                            completion_tx.send(CoordinatorEvent::Interactions(snapshot.clone()));
                        continue;
                    }
                    EngineEvent::InteractionInput(input) => {
                        let _ =
                            completion_tx.send(CoordinatorEvent::InteractionInput(input.clone()));
                        continue;
                    }
                    EngineEvent::InteractionError { message } => {
                        let _ =
                            completion_tx.send(CoordinatorEvent::InteractionError(message.clone()));
                        continue;
                    }
                    EngineEvent::CommandResult { id, result } => {
                        let _ = completion_tx.send(CoordinatorEvent::CommandResult {
                            id: *id,
                            result: result.clone(),
                        });
                        continue;
                    }
                    EngineEvent::AgentDirectory(result) => {
                        task_ui.agent_directory(result.clone());
                        continue;
                    }
                    EngineEvent::State(state) => activity.observe_engine_state(*state),
                    EngineEvent::Compaction(progress) => {
                        if progress.trigger == "manual"
                            && progress.status == engine_events::CompactionStatus::Failed
                        {
                            // This report is visible before the terminal error and Idle.
                            let _ = completion_tx.send(CoordinatorEvent::TurnFailing);
                        }
                        activity.observe_compaction(progress);
                    }
                    EngineEvent::TurnFailed { .. }
                    | EngineEvent::PromptRejected { .. }
                    | EngineEvent::Error { .. } => {
                        let _ = completion_tx.send(CoordinatorEvent::TurnFailing);
                    }
                    EngineEvent::TurnStarted { .. } => {
                        let _ = completion_tx.send(CoordinatorEvent::TurnStarted);
                    }
                    EngineEvent::BackgroundTask(event) => {
                        task_ui.background_task(event.clone());
                        // The panel is for the human; the model is a second
                        // consumer. A background shell or monitor the model
                        // started must report when it ends, or "end your turn,
                        // you will be notified" is a promise nothing keeps.
                        if let Some(finished) = background.observe(event) {
                            if completion_tx
                                .send(CoordinatorEvent::BackgroundTaskCompleted {
                                    prompt: finished.prompt,
                                    display: finished.display,
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                        continue;
                    }
                    EngineEvent::BackgroundTaskError { message, .. } => {
                        task_ui.background_task_error(message.clone());
                        continue;
                    }
                    _ => {}
                }
                match &event {
                    EngineEvent::InputCommitted(input) => {
                        let _ = completion_tx.send(CoordinatorEvent::InputCommitted(input.clone()));
                    }
                    EngineEvent::InputDeferred(inputs) => {
                        let _ = completion_tx.send(CoordinatorEvent::InputDeferred(inputs.clone()));
                        continue;
                    }
                    EngineEvent::InteractionDeliveryReturned(receipt) => {
                        let _ = completion_tx
                            .send(CoordinatorEvent::InteractionDeliveryReturned(*receipt));
                        continue;
                    }
                    _ => {}
                }
                if let EngineEvent::SubagentCompletionReady(finished) = &event {
                    if let Some(prompt) = finished.completion_notification.clone() {
                        let display = format!(
                            "Sub-agent {}: {}",
                            finished.agent.description,
                            finished.status.as_deref().unwrap_or("finished")
                        );
                        if completion_tx
                            .send(CoordinatorEvent::SubagentCompleted { prompt, display })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                // Child streams belong to their own context. Completion above is
                // what the parent needs; do not accumulate child deltas while idle.
                if !matches!(
                    event,
                    EngineEvent::Subagent(_) | EngineEvent::SubagentCompletionReady(_)
                ) && turn_tx.send(event).is_err()
                {
                    return;
                }
            }
            activity.observe_engine_state(engine_events::EngineState::Idle);
        })
        .expect("spawn REPL engine event bridge");
    let prompt_outbox = cli.prompt_outbox.clone();
    let cli_shared = Arc::new(Mutex::new(cli));
    let session_start = Instant::now();

    // An exit request waits its turn in the event channel like any other
    // input. This is set the moment it is forwarded, so the coordinator can
    // leave input that is still ahead of it unstarted.
    let exit_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Bridge: forward iocraft InputEvents as CoordinatorEvent::Human.
    let coord_tx_input = coord_tx.clone();
    let exit_forwarded = Arc::clone(&exit_requested);
    let _input_bridge = thread::Builder::new()
        .name("input-bridge".into())
        .spawn(move || {
            while let Ok(evt) = input_rx.recv() {
                if matches!(evt, repl_ui::InputEvent::Exit) {
                    exit_forwarded.store(true, std::sync::atomic::Ordering::Release);
                }
                if coord_tx_input.send(CoordinatorEvent::Human(evt)).is_err() {
                    return;
                }
            }
            // The UI has ended. If the user did not ask for that, it failed,
            // and nobody can see or type anything: close the session.
            if !exit_forwarded.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let _ = coord_tx_input.send(CoordinatorEvent::Human(repl_ui::InputEvent::Exit));
            }
        })
        .expect("spawn input bridge");

    // The session's one receiver, sharing the coordinator's delivery and
    // shutdown boundary.
    let mailbox_abort = runtime::HookAbortSignal::new();
    let announcement = if peer.is_node() {
        env::current_dir().ok().and_then(|cwd| {
            let workspace = cwd
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("filesystem root");
            peer.mailbox().announce_attachment(
                &peer_session_id,
                "scode",
                workspace,
                mailbox_abort.clone(),
            )
        })
    } else {
        None
    };
    // Whether this namespace authenticated the senders it delivers.
    let peer_verified = peer.mailbox().authenticates_senders();
    let mailbox_receiver = peer.spawn_receiver(
        mailbox_abort.clone(),
        peer_turn_sink(
            coord_tx.clone(),
            CoordinatorEvent::PeerMessage,
            mailbox_abort.clone(),
        ),
    );
    // Coordinator loop on the current thread. All events arrive through
    // `coord_rx` — no timeout-based polling needed.
    let mut runner_handle: Option<thread::JoinHandle<()>> = None;
    // Keep ownership in the queue through terminal handling. Dropping a
    // failed turn's only receipt here would tell the receiver to replay it
    // into a new turn, bypassing the paused queue on every rejection.
    let mut initial_peer_ids = Vec::new();
    // Pending interactive slash command state: when a slash command needs
    // user selection (e.g. `/model` without args), we show a question via
    // iocraft's InputSlot and store the callback here. The coordinator
    // loop routes the QuestionAnswer to this closure instead of the
    // tool-question path.
    let mut pending_slash_selection: Option<SlashSelectionHandler> = None;
    // A settings picker opened while a turn runs. It answers without the
    // session; the choice waits in `pending_settings` until the turn ends.
    let mut mid_turn_selection: Option<SlashSelectionHandler> = None;
    let pending_settings = cli::turn_settings::SharedPendingSettings::default();
    // Filled by the runner when each turn starts, while it holds the session.
    let settings_view = cli::turn_settings::SharedSettingsView::default();
    cli_shared
        .lock()
        .expect("LiveCli mutex poisoned")
        .turn_settings_view = Some(Arc::clone(&settings_view));
    // A slash command queued during a turn replays through the Submit path at
    // the turn boundary, ahead of anything else waiting, so it runs exactly as
    // it does when typed while idle.
    let mut replay = std::collections::VecDeque::new();
    // Typed lines that exit leaves unstarted, reported once the terminal is back.
    let mut unstarted_inputs = 0_usize;
    // Whether the footer was last told that Esc stops the turn.
    let mut esc_interrupts = false;
    let _ = coord_tx.send(CoordinatorEvent::PumpQueue);

    loop {
        // Only the coordinator knows when Esc stops the turn for a held
        // message. The footer announces it.
        let interrupts = coord.lock().unwrap().escape_interrupts();
        if interrupts != esc_interrupts {
            esc_interrupts = interrupts;
            repl_ui_cmd.esc_interrupts(interrupts);
        }
        // A closed channel ends the session as an exit request does.
        // An Enter command received after cancellation waits for the runner
        // to release the session. Keep draining control events in the meantime.
        let deferred = if runner_handle.is_none() {
            replay.pop_front()
        } else {
            None
        };
        let event = deferred.unwrap_or_else(|| {
            coord_rx
                .recv()
                .unwrap_or(CoordinatorEvent::Human(repl_ui::InputEvent::Exit))
        });

        // Once exit is requested, input ahead of the request has not started
        // and stays that way. Engine events keep their order.
        if exit_requested.load(std::sync::atomic::Ordering::Acquire) {
            if let CoordinatorEvent::Human(input) = &event {
                if matches!(
                    input,
                    repl_ui::InputEvent::Submit { .. } | repl_ui::InputEvent::Queue { .. }
                ) {
                    unstarted_inputs += 1;
                }
                if !matches!(input, repl_ui::InputEvent::Exit) {
                    continue;
                }
            }
        }
        match event {
            CoordinatorEvent::Interactions(snapshot) => {
                questions.update(snapshot, &repl_ui_cmd, &repl_output);
            }
            CoordinatorEvent::InteractionError(message) => {
                repl_output.println(&format!("Question delivery failed: {message}"));
            }
            CoordinatorEvent::CommandResult { id, result } => {
                questions.result(id, result, &repl_output);
            }
            CoordinatorEvent::TurnStarted => {
                let command = coord.lock().unwrap().turn_started();
                if let Some(command) = command {
                    let _ = commands.send(command);
                }
            }
            CoordinatorEvent::TurnFailing => {
                let mut queue = coord.lock().unwrap();
                if queue.is_running() {
                    queue.turn_failing();
                }
            }
            CoordinatorEvent::InputCommitted(input) => {
                let mut queue = coord.lock().unwrap();
                if !queue.matches_view(&input) {
                    continue;
                }
                let id = input.id;
                if queue.has_initial_receipt(id) {
                    initial_peer_ids.push(id);
                } else if let Some(receipt) = queue.committed(id) {
                    let _ = receipt.send(());
                }
                repl_ui_cmd.pending_input_remove(id);
            }
            CoordinatorEvent::InteractionDeliveryReturned(receipt) => {
                for (input, _) in coord.lock().unwrap().return_interaction(receipt) {
                    repl_ui_cmd.pending_input_remove(input.id);
                }
            }
            CoordinatorEvent::InputDeferred(inputs) => {
                let inputs = {
                    let mut queue = coord.lock().unwrap();
                    inputs
                        .into_iter()
                        .filter(|input| queue.defer(input.id))
                        .collect::<Vec<_>>()
                };
                for input in inputs {
                    repl_ui_cmd.pending_input(input.view(), engine_events::InputDelivery::Queue);
                }
                if coord.lock().unwrap().can_start() {
                    let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                }
            }
            event @ (CoordinatorEvent::TurnComplete(_) | CoordinatorEvent::PumpQueue) => {
                if matches!(event, CoordinatorEvent::PumpQueue)
                    && coord.lock().unwrap().is_running()
                {
                    continue;
                }
                if let CoordinatorEvent::TurnComplete(outcome) = event {
                    let mut queue = coord.lock().unwrap();
                    // Explicit cancellation retires an admitted prompt. A
                    // failed turn leaves it in steering for FIFO recovery,
                    // including the live receipt held by the poller.
                    let paused_peer =
                        matches!(outcome, ReplTurnOutcome::Failed) && !initial_peer_ids.is_empty();
                    if paused_peer {
                        for id in initial_peer_ids.drain(..) {
                            queue.retain_failed_initial(id);
                        }
                    } else {
                        for id in initial_peer_ids.drain(..) {
                            if let Some(receipt) = queue.committed(id) {
                                let _ = receipt.send(());
                            }
                        }
                    }
                    if matches!(outcome, ReplTurnOutcome::Completed) {
                        queue.finish_turn();
                    } else {
                        queue.finish_failed_turn();
                    }
                    if paused_peer && queue.is_paused() {
                        drop(queue);
                        repl_output
                            .println("Peer input paused after failure. Esc retries the queue.");
                    }
                }
                if let Some(h) = runner_handle.take() {
                    let _ = h.join();
                }
                if coord.lock().unwrap().is_paused() {
                    show_queued_inputs(&coord, &repl_ui_cmd);
                    continue;
                }
                // Between turns: a picker still open holds the queue, so what
                // follows runs with the settings it chooses; then settings chosen
                // during the turn apply; then queued messages start a turn.
                if mid_turn_selection.is_some() || pending_slash_selection.is_some() {
                    continue;
                }
                cli::turn_settings::apply_pending(
                    &pending_settings,
                    &cli_shared,
                    &repl_ui_cmd,
                    &repl_output,
                );
                // A command queued during the turn runs once the messages queued
                // before it have; then the queue goes on.
                let command = coord.lock().unwrap().take_command();
                if let Some(command) = command {
                    show_queued_inputs(&coord, &repl_ui_cmd);
                    replay.push_back(CoordinatorEvent::Human(repl_ui::InputEvent::Submit {
                        text: command.input.text,
                        display: command.input.display,
                        pasted: command.input.pasted,
                    }));
                    replay.push_back(CoordinatorEvent::PumpQueue);
                    continue;
                }
                let mut next = coord.lock().unwrap().drain_next();
                if next.is_none()
                    && replay.is_empty()
                    && coord.lock().unwrap().can_start_goal()
                    && !exit_requested.load(std::sync::atomic::Ordering::Acquire)
                {
                    let lifecycle =
                        Arc::clone(&cli_shared.lock().expect("LiveCli mutex poisoned").lifecycle);
                    match lifecycle.next_goal_input() {
                        Ok(Some(input)) => {
                            // Inputs delivered during the commit take priority.
                            while let Ok(event) = coord_rx.try_recv() {
                                if !matches!(event, CoordinatorEvent::PumpQueue) {
                                    replay.push_back(event);
                                    break;
                                }
                            }
                            if !replay.is_empty() {
                                lifecycle.return_goal_input(&input);
                                replay.push_back(CoordinatorEvent::PumpQueue);
                                continue;
                            }
                            next = Some(input_queue::NextTurn::goal(input));
                        }
                        Ok(None) => {}
                        Err(error) => repl_output.println(&format!("Goal: {error}")),
                    }
                }
                if let Some(next) = next {
                    // Echo the queued items to scrollback now, as they actually
                    // run — the coordinator deferred these from submit time so a
                    // queued item never looked sent. Each carries its marker
                    // kind (`❯` human / message frame for peers). The pending
                    // overlay keeps only what is still queued behind them.
                    for echo in &next.echoes {
                        echo_input(&repl_output, echo);
                    }
                    show_queued_inputs(&coord, &repl_ui_cmd);
                    coord.lock().unwrap().start_turn();
                    runner_handle = Some(spawn_iocraft_turn(
                        Arc::clone(&cli_shared),
                        ReplWork::Prompt(next),
                        repl_output.clone(),
                        repl_ui_cmd.clone(),
                        repl_spinner.clone(),
                        coord_tx.clone(),
                    ));
                }
            }
            event @ (CoordinatorEvent::PeerMessage(..)
            | CoordinatorEvent::SubagentCompleted { .. }
            | CoordinatorEvent::InteractionInput(_)
            | CoordinatorEvent::BackgroundTaskCompleted { .. }) => {
                // Peer messages, sub-agent results and background completions
                // share human input's scheduling: steer active work or queue the next
                // turn. Keep their origin distinct in the UI and history.
                let mut delivery = engine_events::InputDelivery::Steer;
                let queued = match event {
                    CoordinatorEvent::PeerMessage(record, ack) => {
                        let msg = record.envelope();
                        delivery = msg.delivery;
                        if msg.kind == runtime::agent_mailbox::kinds::SCHEDULED {
                            let prompt = msg.to_prompt(peer_verified);
                            input_queue::QueuedInput::new(
                                prompt.clone(),
                                prompt,
                                input_queue::QueuedKind::Scheduled,
                                Some(ack),
                            )
                        } else {
                            // The coordinator follows session changes between
                            // turns. Never take the live execution lock to steer.
                            input_queue::QueuedInput {
                                input: engine_events::TurnInput::from_cli_peer(
                                    &peer_session_id,
                                    &record,
                                    peer_verified,
                                ),
                                receipt: Some(ack),
                                is_command: false,
                            }
                        }
                    }
                    CoordinatorEvent::SubagentCompleted { prompt, display } => {
                        input_queue::QueuedInput::new(
                            prompt,
                            display,
                            input_queue::QueuedKind::Subagent,
                            None,
                        )
                    }
                    CoordinatorEvent::BackgroundTaskCompleted { prompt, display } => {
                        input_queue::QueuedInput::new(
                            prompt,
                            display,
                            input_queue::QueuedKind::Background,
                            None,
                        )
                    }
                    CoordinatorEvent::InteractionInput(input) => {
                        input_queue::QueuedInput::new(input.text, input.display, input.source, None)
                    }
                    _ => unreachable!(),
                };
                if coord.lock().unwrap().can_start() {
                    // A picker on screen holds the queue: this waits behind it
                    // and runs with the settings it chooses.
                    if coord.lock().unwrap().has_idle_queue()
                        || mid_turn_selection.is_some()
                        || pending_slash_selection.is_some()
                    {
                        stage_turn_input(
                            &coord,
                            queued,
                            engine_events::InputDelivery::Queue,
                            &commands,
                            &repl_ui_cmd,
                        );
                        let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                        continue;
                    }
                    let next = coord.lock().unwrap().submit_when_idle(queued);
                    for echo in &next.echoes {
                        echo_input(&repl_output, echo);
                    }
                    coord.lock().unwrap().start_turn();
                    runner_handle = Some(spawn_iocraft_turn(
                        Arc::clone(&cli_shared),
                        ReplWork::Prompt(next),
                        repl_output.clone(),
                        repl_ui_cmd.clone(),
                        repl_spinner.clone(),
                        coord_tx.clone(),
                    ));
                } else {
                    let delivery = if coord.lock().unwrap().can_steer() {
                        delivery
                    } else {
                        engine_events::InputDelivery::Queue
                    };
                    stage_turn_input(&coord, queued, delivery, &commands, &repl_ui_cmd);
                }
            }
            CoordinatorEvent::Human(input_event) => match input_event {
                repl_ui::InputEvent::OpenInteractions(from) => {
                    if pending_slash_selection.is_none()
                        && mid_turn_selection.is_none()
                        && pending_question_answer.lock().unwrap().is_none()
                    {
                        questions.open(
                            cli::interactions::ReviewTarget::Shortcut(from),
                            &commands,
                            &repl_ui_cmd,
                            &repl_output,
                        );
                    }
                }
                repl_ui::InputEvent::DismissInteraction => questions.dismiss(&repl_ui_cmd),
                repl_ui::InputEvent::InteractionAnswer { focus, answer } => {
                    questions.answer(&focus, answer, &commands, &repl_ui_cmd);
                }
                repl_ui::InputEvent::Exit => {
                    mailbox_abort.abort();
                    let _ = commands.send(EngineCommand::Close);
                    cancel_pending_question_answer(&pending_question_answer);
                    repl_ui_cmd.clear_question();
                    if let Some(h) = runner_handle.take() {
                        let _ = h.join();
                    }
                    // The shutdown below reports a failed final save.
                    break;
                }
                // Esc closes a settings picker opened during the turn and leaves
                // the turn running.
                repl_ui::InputEvent::Abort if mid_turn_selection.is_some() => {
                    mid_turn_selection = None;
                    repl_ui_cmd.clear_question();
                    if !coord.lock().unwrap().is_running() {
                        let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                    }
                }
                // The turn asked a question, so the picker that was on screen
                // is gone. Its choice was not made; a queue held for it goes on.
                repl_ui::InputEvent::QuestionSuperseded => {
                    if pending_slash_selection.take().is_some()
                        | mid_turn_selection.take().is_some()
                    {
                        repl_output.println(&format!(
                            "{DIM}(picker closed: the turn asked a question){RESET}"
                        ));
                        if !coord.lock().unwrap().is_running() {
                            let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                        }
                    }
                }
                // Ctrl+C always cancels. What Esc does is the coordinator's
                // decision: flush, interrupt for a held message, or cancel.
                event @ (repl_ui::InputEvent::Abort | repl_ui::InputEvent::Cancel) => {
                    let escape = if matches!(event, repl_ui::InputEvent::Abort) {
                        coord.lock().unwrap().escape()
                    } else {
                        input_queue::Escape::Cancel
                    };
                    match escape {
                        input_queue::Escape::Flush(inputs) => {
                            deliver_steering_inputs(&coord, inputs, &commands, &repl_ui_cmd);
                        }
                        input_queue::Escape::Resume => {
                            let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                        }
                        stop @ (input_queue::Escape::Interrupt | input_queue::Escape::Cancel) => {
                            questions.dismiss(&repl_ui_cmd);
                            let closed_picker = pending_slash_selection.take().is_some()
                                | mid_turn_selection.take().is_some();
                            cancel_pending_question_answer(&pending_question_answer);
                            repl_ui_cmd.clear_question();
                            if runner_handle.is_some() {
                                // An interrupted turn is already cancelling,
                                // with its queue set to go on when it ends.
                                if matches!(stop, input_queue::Escape::Cancel) {
                                    coord.lock().unwrap().cancel_turn();
                                }
                                let _ = commands.send(EngineCommand::Cancel);
                            } else if closed_picker {
                                // A queue held for the picker goes on.
                                let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                            }
                        }
                    }
                }
                repl_ui::InputEvent::RefreshAgents => {
                    let _ = commands.send(EngineCommand::RefreshAgents);
                }
                repl_ui::InputEvent::BackgroundTask(action) => {
                    let _ = commands.send(EngineCommand::BackgroundTask { action });
                }
                repl_ui::InputEvent::SetCacheTtl { choice, force_now } => {
                    let session_id = ttl_lifecycle.session_handle().id;
                    repl_output.println(&apply_cache_ttl(&session_id, choice, force_now));
                    repl_ui_cmd
                        .set_cache_tip(cache_tip(&session_id, &ttl_lifecycle.current_model()));
                }
                repl_ui::InputEvent::InspectDocument(document) => {
                    // The turn owns LiveCli while awaiting its answer. Pager
                    // inspection needs only terminal ownership, never that lock
                    // or an engine command. Resume the same question and draft.
                    if let Err(error) = print_with_pager(&document, Some(&repl_output)) {
                        repl_output.println(&format!("Could not display review: {error}"));
                    }
                }
                event
                @ (repl_ui::InputEvent::Submit { .. } | repl_ui::InputEvent::Queue { .. }) => {
                    let (text, display, pasted, delivery) = match event {
                        repl_ui::InputEvent::Submit {
                            text,
                            display,
                            pasted,
                        } => (text, display, pasted, engine_events::InputDelivery::Steer),
                        repl_ui::InputEvent::Queue {
                            text,
                            display,
                            pasted,
                        } => (text, display, pasted, engine_events::InputDelivery::Queue),
                        _ => unreachable!(),
                    };
                    let human = |text: String| {
                        input_queue::QueuedInput::human(text, display.clone())
                            .with_pasted(pasted.clone())
                    };
                    // `!<cmd>` bash mode: run it here, no model turn. The
                    // runner thread holds the `LiveCli` mutex for the whole
                    // turn, so during a turn the line is declined rather than
                    // blocking the dispatch loop behind the lock. The echo is
                    // the coordinator's job (see `echo_input`),
                    // in bash-mode dress, and only when the line actually runs.
                    if let Some(command) = bash_mode::parse_bang_command(&text) {
                        if coord.lock().unwrap().is_running() {
                            repl_output.println(&format!(
                                "{DIM}(a turn is running; wait for it to finish before running ! commands){RESET}"
                            ));
                        } else {
                            repl_output.println(&bash_mode::render_input_line(command));
                            let mut cli_lock = cli_shared.lock().expect("LiveCli mutex poisoned");
                            cli_lock.run_bash_mode(command);
                            repl_output.println("");
                        }
                        continue;
                    }

                    // Management may take the same session lock as the running
                    // turn. Keep the input/control dispatcher nonblocking.
                    let trimmed = text.trim();
                    let parsed = SlashCommand::parse(trimmed);
                    let is_running = coord.lock().unwrap().is_running();
                    // A command that needs the session waits for the turn to end
                    // and is echoed when it runs, as a queued message is.
                    let is_queued_command = is_running
                        && matches!(&parsed, Ok(Some(command))
                            if slash_command_turn_policy(command) == TurnPolicy::AfterTurn);
                    if is_queued_command
                        && delivery == engine_events::InputDelivery::Steer
                        && coord.lock().unwrap().is_paused()
                    {
                        // The user submitted this command after cancelling. The
                        // paused queue contains only work held by that cancel.
                        replay.push_back(CoordinatorEvent::Human(repl_ui::InputEvent::Submit {
                            text,
                            display,
                            pasted,
                        }));
                        continue;
                    }
                    // A command's report follows its own `❯` line in
                    // scrollback, as a prompt's turn does. Text that is not a
                    // command (`Ok(None)`) runs as a prompt and is echoed there.
                    if !matches!(parsed, Ok(None)) && !is_queued_command {
                        echo_input(&repl_output, &human(text.clone()).input.view());
                    }
                    if let Ok(Some(SlashCommand::Questions {
                        interaction_id,
                        cancel,
                    })) = &parsed
                    {
                        if !runtime::experiments::is_enabled(
                            runtime::experiments::Experiment::NonblockingInteractions,
                        ) {
                            repl_output.println(
                                "/questions requires nonblockingInteractions to be enabled.",
                            );
                        } else if pending_slash_selection.is_none()
                            && pending_question_answer.lock().unwrap().is_none()
                        {
                            if *cancel {
                                // The shared command parser requires this ID.
                                if let Some(id) = interaction_id.as_deref() {
                                    questions.cancel(id, &commands, &repl_ui_cmd, &repl_output);
                                }
                            } else {
                                questions.open(
                                    cli::interactions::ReviewTarget::Command(
                                        interaction_id.clone(),
                                    ),
                                    &commands,
                                    &repl_ui_cmd,
                                    &repl_output,
                                );
                            }
                        } else {
                            repl_output.println("Finish or dismiss the active selection before reviewing another request.");
                        }
                        continue;
                    }
                    // Task inspection is local UI, so it remains available
                    // during work without taking the session lock.
                    if matches!(&parsed, Ok(Some(SlashCommand::Tasks { args: None }))) {
                        repl_ui_cmd.open_tasks();
                        continue;
                    }
                    if let (true, Ok(Some(command))) = (is_running, &parsed) {
                        match slash_command_turn_policy(command) {
                            TurnPolicy::Now => {}
                            TurnPolicy::NextTurn => {
                                mid_turn_selection = cli::turn_settings::handle_during_turn(
                                    command,
                                    &settings_view
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .clone(),
                                    &pending_settings,
                                    &repl_ui_cmd,
                                    &repl_output,
                                );
                                continue;
                            }
                            TurnPolicy::AfterTurn => {
                                stage_turn_input(
                                    &coord,
                                    input_queue::QueuedInput::command(
                                        text.clone(),
                                        display.clone(),
                                    )
                                    .with_pasted(pasted.clone()),
                                    engine_events::InputDelivery::Queue,
                                    &commands,
                                    &repl_ui_cmd,
                                );
                                continue;
                            }
                        }
                    }
                    // Try slash command dispatch.
                    let is_slash = match parsed {
                        Ok(Some(SlashCommand::Memory)) => {
                            pending_slash_selection = cli::memory_ui::select_memory(
                                &repl_ui_cmd,
                                &cli_shared,
                                &repl_output,
                            );
                            true
                        }
                        Ok(Some(SlashCommand::Config { section: None })) => {
                            // Interactive config tree browser via FieldSchema SSOT.
                            let cwd = env::current_dir().unwrap_or_default();
                            let loader = runtime::ConfigLoader::default_for(&cwd);
                            let settings_path = loader.config_home().join("settings.json");
                            let sudocode_path = loader.config_home().join("sudocode.json");
                            pending_slash_selection =
                                Some(cli::config_ui::build_config_tree_handler(
                                    &repl_ui_cmd,
                                    settings_path,
                                    sudocode_path,
                                ));
                            true
                        }
                        Ok(Some(SlashCommand::Model { model: None })) => {
                            // Interactive model picker via iocraft InputSlot.
                            let cli_lock = cli_shared.lock().expect("LiveCli mutex poisoned");
                            let models = cli_lock.lifecycle.available_models();
                            let current = cli_lock.lifecycle.current_model();
                            drop(cli_lock);

                            let effort_ui = repl_ui_cmd.clone();
                            pending_slash_selection = Some(show_slash_selection(
                                &repl_ui_cmd,
                                cli::turn_settings::model_question(&models, &current),
                                move |model_name, cli, out| {
                                    if let Some(selection) = show_effort_selection(
                                        &effort_ui,
                                        cli,
                                        Some(model_name.clone()),
                                    ) {
                                        return Some(selection);
                                    }
                                    let mut cli_lock = cli.lock().expect("LiveCli mutex poisoned");
                                    match cli_lock.set_model(Some(model_name)) {
                                        Ok(true) => {
                                            if let Err(e) = cli_lock.persist_session() {
                                                out.println(&format!(
                                                    "{}{e}{}",
                                                    theme().fg_seq(TextRole::Error),
                                                    RESET
                                                ));
                                            }
                                        }
                                        Ok(false) => {}
                                        Err(e) => out.println(&format!(
                                            "{}{e}{}",
                                            theme().fg_seq(TextRole::Error),
                                            RESET
                                        )),
                                    }
                                    None
                                },
                            ));
                            true
                        }
                        Ok(Some(SlashCommand::Effort { level: None })) => {
                            pending_slash_selection =
                                show_effort_selection(&repl_ui_cmd, &cli_shared, None);
                            if pending_slash_selection.is_none() {
                                cli_shared
                                    .lock()
                                    .expect("LiveCli mutex poisoned")
                                    .print_effort();
                            }
                            true
                        }
                        Ok(Some(SlashCommand::Resume { session_path: None })) => {
                            pending_slash_selection = cli::session_ui::select_session(
                                &repl_ui_cmd,
                                &cli_shared,
                                &repl_output,
                            );
                            true
                        }
                        Ok(Some(SlashCommand::Session { action, target }))
                            if matches!(action.as_deref(), None | Some("list"))
                                || (action.as_deref() == Some("delete") && target.is_some()) =>
                        {
                            pending_slash_selection = if action.as_deref() == Some("delete") {
                                cli::session_ui::confirm_delete(
                                    &repl_ui_cmd,
                                    &cli_shared,
                                    &repl_output,
                                    target.as_deref().unwrap(),
                                )
                            } else {
                                cli::session_ui::select_session(
                                    &repl_ui_cmd,
                                    &cli_shared,
                                    &repl_output,
                                )
                            };
                            true
                        }
                        Ok(Some(command @ SlashCommand::Goal { .. })) => {
                            run_session_command(&cli_shared, command, &repl_ui_cmd, &repl_output);
                            let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                            true
                        }
                        Ok(Some(SlashCommand::Help)) => {
                            // Static text, so it needs no session and also runs
                            // during a turn.
                            repl_output.println(&render_repl_help());
                            true
                        }
                        Ok(Some(SlashCommand::Compact)) => {
                            coord.lock().unwrap().start_turn();
                            runner_handle = Some(spawn_iocraft_turn(
                                Arc::clone(&cli_shared),
                                ReplWork::Compact,
                                repl_output.clone(),
                                repl_ui_cmd.clone(),
                                repl_spinner.clone(),
                                coord_tx.clone(),
                            ));
                            true
                        }
                        Ok(Some(SlashCommand::Unknown(name))) => {
                            // Reported at once, during a turn too: it never runs.
                            repl_output.println(&format_unknown_slash_command(&name));
                            true
                        }
                        Ok(Some(command)) => {
                            run_session_command(&cli_shared, command, &repl_ui_cmd, &repl_output);
                            true
                        }
                        Ok(None) => false,
                        Err(error) => {
                            repl_output.println(&format!(
                                "{}{error}{}",
                                theme().fg_seq(TextRole::Error),
                                RESET
                            ));
                            true
                        }
                    };
                    if is_slash {
                        // /compact may have started a runner since the command
                        // was parsed. Never wait for its LiveCli lock here.
                        if !coord.lock().unwrap().is_running() {
                            let session_id = cli_shared
                                .lock()
                                .expect("LiveCli mutex poisoned")
                                .lifecycle
                                .session_handle()
                                .id;
                            peer_session_id.clone_from(&session_id);
                            questions.refresh(session_id, &commands, &repl_ui_cmd);
                        }
                        continue;
                    }

                    // Route to turn. The coordinator owns the `❯` echo to
                    // scrollback so a queued input isn't shown as sent: an idle
                    // submit echoes now and runs; a during-turn submit is held
                    // in the queue overlay and echoed at the turn boundary when
                    // it actually flushes (see `drain_next`'s `echoes`).
                    if coord.lock().unwrap().has_idle_queue() {
                        prompt_outbox.post(trimmed);
                        coord.lock().unwrap().resume();
                        coord
                            .lock()
                            .unwrap()
                            .submit_during_turn(human(text), input_queue::QueueMode::Queue);
                        let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                    } else if !coord.lock().unwrap().is_running() {
                        prompt_outbox.post(trimmed);
                        coord.lock().unwrap().resume();
                        let next = coord.lock().unwrap().submit_when_idle(human(text));
                        for echo in &next.echoes {
                            echo_input(&repl_output, echo);
                        }
                        coord.lock().unwrap().start_turn();
                        runner_handle = Some(spawn_iocraft_turn(
                            Arc::clone(&cli_shared),
                            ReplWork::Prompt(next),
                            repl_output.clone(),
                            repl_ui_cmd.clone(),
                            repl_spinner.clone(),
                            coord_tx.clone(),
                        ));
                    } else {
                        if delivery == engine_events::InputDelivery::Queue
                            && !input_queue::load_queue_mode(&shared_mode).queue_enabled()
                        {
                            repl_output.println("Next-turn queue is disabled; use Enter to steer or /config set queue on while idle.");
                            continue;
                        }
                        prompt_outbox.post(trimmed);
                        let delivery = {
                            let mut queue = coord.lock().unwrap();
                            if delivery == engine_events::InputDelivery::Steer && queue.is_paused()
                            {
                                // Enter after Ctrl+C is an explicit request to
                                // resume once the cancelled worker has settled.
                                queue.resume();
                                engine_events::InputDelivery::Queue
                            } else {
                                delivery
                            }
                        };
                        stage_turn_input(&coord, human(text), delivery, &commands, &repl_ui_cmd);
                    }
                }
                repl_ui::InputEvent::QuestionAnswer(text) => {
                    // Answers arrive in screen order with `QuestionSuperseded`,
                    // so a picker still recorded here is the one that was shown.
                    if let Some(handler) = mid_turn_selection.take() {
                        // Recorded without the session; applied when the turn ends.
                        mid_turn_selection = (handler.0)(&text, &cli_shared, &repl_output);
                        if mid_turn_selection.is_none() && !coord.lock().unwrap().is_running() {
                            let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                        }
                    } else if let Some(handler) = pending_slash_selection.take() {
                        let prior = {
                            let cli = cli_shared.lock().expect("LiveCli mutex poisoned");
                            (
                                cli.lifecycle.session_handle().id,
                                cli.lifecycle.current_model(),
                            )
                        };
                        pending_slash_selection = (handler.0)(&text, &cli_shared, &repl_output);
                        let cli = cli_shared.lock().expect("LiveCli mutex poisoned");
                        if prior
                            != (
                                cli.lifecycle.session_handle().id,
                                cli.lifecycle.current_model(),
                            )
                        {
                            repl_ui_cmd.begin_turn();
                        }
                        repl_ui_cmd.set_cache_tip(cli.cache_ttl_tip());
                        peer_session_id = cli.lifecycle.session_handle().id;
                        questions.refresh(peer_session_id.clone(), &commands, &repl_ui_cmd);
                        // A queue held for this picker goes on once it closes.
                        if pending_slash_selection.is_none() && !coord.lock().unwrap().is_running()
                        {
                            let _ = coord_tx.send(CoordinatorEvent::PumpQueue);
                        }
                    } else if !consume_pending_question_answer(&pending_question_answer, text) {
                        repl_output.println(&format!(
                            "{DIM}(no question is waiting for an answer){RESET}"
                        ));
                    }
                }
            },
        }
    }

    // Refuse inputs that never ran, then finish cursor commits and release
    // receiver seat before process exit. No queued receipt remains in RAM.
    mailbox_abort.abort();
    drop(coord_rx);
    {
        let mut queue = coord.lock().unwrap();
        unstarted_inputs += queue
            .previews()
            .iter()
            .filter(|input| input.source == input_queue::QueuedKind::Human)
            .count();
        queue.clear();
    }
    let _ = mailbox_receiver.join();
    if let Some(worker) = announcement {
        let _ = worker.join();
    }

    // Persist the session before shutting down the REPL — the UI thread may
    // still be alive and the shared CLI mutex must remain accessible. A failed
    // save is reported after teardown, so the terminal is restored first.
    let persisted = {
        let mut cli_lock = cli_shared.lock().expect("LiveCli mutex");
        cli_lock.record_prompt_history();
        cli_lock.persist_before_shutdown()
    };
    // Drop coordinator sender so bridge/poller threads see Disconnected,
    // which drops input_rx and lets the iocraft render loop exit.
    drop(coord_tx);
    // Let iocraft unwind its render loop before exiting. Its terminal guard
    // restores raw mode, bracketed paste, cursor visibility, and mouse mode.
    // On Windows PTYs that do not exit promptly, the join closure abandons
    // the thread after a bounded wait and process exit remains the fallback.
    let ui_ended = (repl_join)()
        .map_err(|error| format!("The session ended because its screen stopped: {error}"));
    if unstarted_inputs > 0 {
        let inputs = if unstarted_inputs == 1 {
            "input"
        } else {
            "inputs"
        };
        println!("{unstarted_inputs} {inputs} typed before exit did not run.");
    }

    // The cache panel retains the same lifecycle as the engine delegate.
    // Release it before engine shutdown can drop the model client and drain
    // its response recorders, rather than leaving them alive at process exit.
    drop(ttl_lifecycle);

    // Unwrap the Arc and finalize telemetry. If the runner thread
    // still holds a clone, force-exit — session is already persisted.
    let Ok(cli) = Arc::try_unwrap(cli_shared) else {
        persisted?;
        ui_ended?;
        std::process::exit(0)
    };
    let cli = cli
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let duration_ms = u64::try_from(session_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    let usage_tracker = cli.lifecycle.usage_snapshot();
    let usage = usage_tracker.cumulative_usage();
    let total_turns = usage_tracker.turns();
    if let Some(tracer) = cli.session_tracer() {
        tracer.record_usage(
            "session_summary".to_string(),
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_creation_input_tokens,
            usage.cache_read_input_tokens,
        );
        tracer.record_session_ended(
            total_turns,
            u64::from(usage.input_tokens),
            u64::from(usage.output_tokens),
            duration_ms,
        );
    }

    // Close through the engine seam before process exit so session-owned
    // background processes are killed and reaped, not left running.
    cli.shutdown();

    // An unsaved session exits through main's error report and status; its
    // process exit also ends the render loop thread.
    persisted?;
    ui_ended?;
    // The iocraft render loop thread may still be alive (it blocks on
    // terminal events). Persistent state and engine teardown are complete.
    std::process::exit(0);
}

/// Show what is still queued in the pending area, after part of it ran.
fn show_queued_inputs(
    coord: &Arc<Mutex<input_queue::TurnInputCoordinator<mpsc::Sender<()>>>>,
    ui: &repl_ui::UiCommandSender,
) {
    ui.pending_inputs_clear();
    let previews = coord.lock().unwrap().previews();
    for echo in previews {
        ui.pending_input(echo, engine_events::InputDelivery::Queue);
    }
}

fn stage_turn_input(
    coord: &Arc<Mutex<input_queue::TurnInputCoordinator<mpsc::Sender<()>>>>,
    input: input_queue::QueuedInput<mpsc::Sender<()>>,
    delivery: engine_events::InputDelivery,
    commands: &mpsc::Sender<EngineCommand>,
    ui: &repl_ui::UiCommandSender,
) {
    match delivery {
        engine_events::InputDelivery::Steer => {
            let input = coord.lock().unwrap().steer(input);
            deliver_steering_inputs(coord, vec![input], commands, ui);
        }
        engine_events::InputDelivery::Queue => {
            let view = coord.lock().unwrap().enqueue(input);
            ui.pending_input(view, engine_events::InputDelivery::Queue);
        }
    }
}

/// Run a slash command against the session, as the REPL does when no turn is
/// running: report errors, persist a changed session, and refresh the chrome
/// when the session, model or context changed.
fn run_session_command(
    cli_shared: &Arc<Mutex<LiveCli>>,
    command: SlashCommand,
    ui: &repl_ui::UiCommandSender,
    out: &repl_ui::OutputSender,
) {
    let mut cli_lock = cli_shared.lock().expect("LiveCli mutex poisoned");
    let refresh_context = matches!(command, SlashCommand::Compact);
    let prior_context = (
        cli_lock.lifecycle.session_handle().id,
        cli_lock.lifecycle.current_model(),
    );
    match cli_lock.handle_repl_command(command) {
        Ok(true) => {
            if let Err(e) = cli_lock.persist_session() {
                out.println(&format!("{}{e}{}", theme().fg_seq(TextRole::Error), RESET));
            }
        }
        Ok(false) => {}
        Err(e) => out.println(&format!("{}{e}{}", theme().fg_seq(TextRole::Error), RESET)),
    }
    if refresh_context {
        if let Some(status) = cli_lock.resume_status_line() {
            ui.set_turn_result(&status, cli_lock.lifecycle.usage_snapshot().turns());
        }
    }
    if refresh_context
        || prior_context
            != (
                cli_lock.lifecycle.session_handle().id,
                cli_lock.lifecycle.current_model(),
            )
    {
        ui.begin_turn();
        cli_lock.refresh_completions();
    }
    ui.set_cache_tip(cli_lock.cache_ttl_tip());
}

fn deliver_steering_inputs(
    coord: &Arc<Mutex<input_queue::TurnInputCoordinator<mpsc::Sender<()>>>>,
    inputs: Vec<engine_events::TurnInput>,
    commands: &mpsc::Sender<EngineCommand>,
    ui: &repl_ui::UiCommandSender,
) {
    // Keep row ids and tool/input ordering while preparation still owns delivery.
    for input in &inputs {
        ui.steering_push(input);
    }
    if inputs.is_empty() || !coord.lock().unwrap().can_deliver() {
        return;
    }
    if let Err(mpsc::SendError(EngineCommand::Steer { inputs })) =
        commands.send(EngineCommand::Steer { inputs })
    {
        for input in inputs {
            coord.lock().unwrap().defer(input.id);
            ui.pending_input(input.view(), engine_events::InputDelivery::Queue);
        }
    }
}

enum ReplWork {
    Prompt(input_queue::NextTurn),
    Compact,
}

/// Spawn a runner thread for the iocraft REPL path. The runner locks
/// `LiveCli`, calls `run_turn`, and sends the result via the output
/// channel. The spinner state is wired so the streaming/tool layers
/// can update it atomically.
fn spawn_iocraft_turn(
    cli_shared: Arc<Mutex<LiveCli>>,
    work: ReplWork,
    output: repl_ui::OutputSender,
    ui: repl_ui::UiCommandSender,
    spinner: render::activity::ActivityState,
    done_tx: mpsc::Sender<CoordinatorEvent>,
) -> thread::JoinHandle<()> {
    // The engine owns the abort signal (reset at the start of each turn, fired
    // by the pump on EngineCommand::Cancel), so the runner no longer manages it.
    thread::Builder::new()
        .name("repl-runner".into())
        .spawn(move || {
            let mut cli = cli_shared.lock().expect("LiveCli mutex poisoned");
            cli.record_prompt_history();
            // Settings pickers opened during this turn read this; the turn
            // holds the session until it ends.
            if let Some(view) = &cli.turn_settings_view {
                let captured = cli::turn_settings::SettingsView::capture(&cli);
                *view
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = captured;
            }
            let outcome = match cli.run_turn_iocraft(&work, &output, &ui, &spinner) {
                Ok(outcome) => outcome,
                Err(error) => {
                    let _ = done_tx.send(CoordinatorEvent::TurnFailing);
                    output.println(&format!(
                        "{}{error}{}",
                        theme().fg_seq(TextRole::Error),
                        RESET
                    ));
                    ReplTurnOutcome::Failed
                }
            };
            let _ = done_tx.send(CoordinatorEvent::TurnComplete(outcome));
        })
        .expect("spawn repl-runner thread")
}

/// Typed prompts on their way to the session's prompt history, in the order
/// they were typed. The input dispatcher cannot take the `LiveCli` lock while a
/// turn holds it, so it posts each line here; `LiveCli` records them whenever
/// it next holds the lock: before a turn, before a `!` command or `/history`,
/// and before the final save.
#[derive(Clone, Default)]
struct PromptOutbox(Arc<Mutex<Vec<String>>>);

impl PromptOutbox {
    fn post(&self, prompt: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(prompt.to_owned());
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// The composition root above the seam. Holds ONLY the turn handle + the
/// session-lifecycle port — the engine owns the config/session/runtime SSOT
/// (audit finding B). It physically cannot drive a turn except through
/// `engine_handle` (no `EngineDelegate`), and cannot reach into the runtime.
struct LiveCli {
    /// The turn seam: `commands.send(Prompt/Cancel/PermissionAnswer/…)`,
    /// `events.recv()`. The ONLY way turns cross.
    engine_handle: EngineHandle,
    /// Non-turn session lifecycle (model/permission/auth switch, /clear,
    /// /resume, fork, compaction, reads). The engine holds the SSOT; this is
    /// the renderer's port to it. `Arc<dyn SessionLifecycle>` gives NO access
    /// to `run_turn` — the cut is compiler-enforced.
    lifecycle: Arc<dyn SessionLifecycle>,
    /// Typed prompts not yet in the session's prompt history. See
    /// [`PromptOutbox`].
    prompt_outbox: PromptOutbox,
    /// Tool-use ids already restored by `/undo`. Used to make repeated
    /// `/undo` calls step further back rather than re-undoing the same edit.
    undone_tool_use_ids: std::collections::HashSet<String>,
    /// Shared atomic queue mode for the REPL. `/config set queue` writes to
    /// this; the coordinator reads it each `submit_during_turn`.
    /// `Some` ⇔ the interactive REPL is active.
    shared_queue_mode: Option<input_queue::SharedQueueMode>,
    /// True in REPL mode. Plan mode confirmation dialog only shows in REPL.
    is_repl: bool,
    /// When set, `out_println` routes through this sender instead of bare
    /// `println!`. Set by the iocraft REPL dispatch so slash command output
    /// goes through `split_for_iocraft` and renders correctly in raw mode.
    iocraft_output: Option<repl_ui::OutputSender>,
    /// What the iocraft REPL's Tab offers for slash-command arguments.
    completions: Option<Arc<Mutex<commands::CompletionContext>>>,
    /// Where each turn leaves the settings the iocraft REPL's pickers show
    /// while it runs. `Some` ⇔ the iocraft REPL is active.
    turn_settings_view: Option<cli::turn_settings::SharedSettingsView>,
}

fn run_acp_server(
    model: String,
    model_flag_raw: Option<String>,
    allowed_tools: Option<AllowedToolSet>,
    permission_mode_override: Option<PermissionMode>,
    reasoning_effort: Option<String>,
    auth_mode: Option<AuthMode>,
    ws_port: Option<u16>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Load model capabilities SSOT before serving so vision_capable /
    // per_model_image_cap see sudorouter's populated data (falls back to
    // bundled defaults if the cache file doesn't exist). Without this,
    // the ACP server would always use the bundled fallback and never
    // pick up documented text-only models — the wrong-model VLM route
    // would never fire in production. Missing this call cost ~40 min of
    // real-e2e debugging 2026-07-01.
    let config_home = runtime::default_config_home();
    runtime::model_capabilities::load(&config_home, &runtime::fs_backend::StdFsBackend);

    let config = engine_acp::acp_sdk_server::SdkAcpConfig {
        agent_version: VERSION.to_string(),
        model,
        model_flag_raw,
        permission_mode_override,
        reasoning_effort,
        allowed_tools,
        auth_mode,
        git_sha: GIT_SHA.map(str::to_string),
        build_target: BUILD_TARGET.map(str::to_string),
    };
    let rt = tokio::runtime::Runtime::new()?;
    if let Some(port) = ws_port {
        rt.block_on(engine_acp::acp_ws_server::run_acp_ws_server(config, port))
    } else {
        rt.block_on(engine_acp::acp_stdio_server::run_acp_stdio_server(config))
    }
}

/// One managed agent for the host that started this process. Its model,
/// workspace and storage all come from the host's private bootstrap.
fn run_acp_managed() -> Result<(), Box<dyn std::error::Error>> {
    let config_home = runtime::default_config_home();
    runtime::model_capabilities::load(&config_home, &runtime::fs_backend::StdFsBackend);
    tokio::runtime::Runtime::new()?.block_on(engine_acp::managed_child::run_managed_stdio())
}

/// Parse an on/off toggle value. Accepts `on|true|1` and `off|false|0`
/// (case-insensitive). Returns `None` for unrecognized input.
fn parse_on_off(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// The renderer-side capture of one turn: the `TurnComplete` aggregate plus the
/// JSON-output fields re-derived from the event stream (the old paths read these
/// off `TurnSummary`, which `TurnComplete` no longer carries — message vecs were
/// dropped from the seam type).
#[derive(Default)]
struct TurnOutcome {
    complete: Option<TurnComplete>,
    /// Set when the turn ended in an `EngineEvent::Error`; the non-interactive
    /// paths surface it as an `Err` (the old paths propagated the runtime error).
    error: Option<String>,
    final_text: String,
    tool_uses: Vec<serde_json::Value>,
    tool_results: Vec<serde_json::Value>,
    prompt_cache_events: Vec<serde_json::Value>,
    compaction_reports: Vec<engine_events::CompactionReport>,
}

/// Preserve per-run data through the existing one-shot error envelope.
#[derive(Debug)]
struct CompactionReportedError {
    message: String,
    reports: Vec<engine_events::CompactionReport>,
}

impl std::fmt::Display for CompactionReportedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for CompactionReportedError {}

fn add_compaction_error_reports(
    envelope: &mut serde_json::Value,
    error: &(dyn std::error::Error + 'static),
) {
    if let Some(failure) = error.downcast_ref::<CompactionReportedError>() {
        envelope["compaction_reports"] = json!(failure.reports);
    }
}

/// A question prompter that declines to answer (empty selection). The
/// non-interactive turn paths install no interactive question UI, but the seam's
/// pump always sets a question adapter, so `AskUserQuestion` resolves to "no
/// answer" instead of wedging on a prompt nobody will service.
struct NoopQuestionPrompter;

impl runtime::QuestionPrompter for NoopQuestionPrompter {
    fn ask(
        &mut self,
        _request: &runtime::QuestionPromptRequest,
    ) -> Result<Vec<runtime::QuestionPromptAnswer>, String> {
        Ok(Vec::new())
    }
}

/// Renderer-side question prompter outside the REPL (one-shot runs). Draws the
/// question + numbered options and reads the choice via rustyline — a raw
/// `io::stdin().read_line` is unreliable under Windows ConPTY (it silently
/// dropped stdin writes during the old plan-mode dialog); rustyline reads the
/// console the same Windows-safe way the REPL prompt does. Answers both
/// `AskUserQuestion` and the `write_plan` "Choose an action" dialog, now that
/// both cross the seam as `QuestionRequest`s.
struct CliQuestionPrompter;

/// Read one choice line for a prompt outside the REPL's own input slot, such
/// as a one-shot run's plan approval or tool-permission y/N.
#[inline]
fn prompt_choice_line(prompt: &str) -> Result<String, String> {
    let mut editor = rustyline::DefaultEditor::new().map_err(|e| e.to_string())?;
    editor
        .readline(prompt)
        .map(|line| line.trim().to_string())
        .map_err(|e| e.to_string())
}

impl runtime::QuestionPrompter for CliQuestionPrompter {
    fn ask(
        &mut self,
        request: &runtime::QuestionPromptRequest,
    ) -> Result<Vec<runtime::QuestionPromptAnswer>, String> {
        let is_plan = matches!(
            request.presentation,
            runtime::QuestionPresentation::PlanReview { .. }
        );
        if let Some(title) = request.title.as_ref().filter(|_| !is_plan) {
            println!();
            println!("{title}");
        }
        if let Some(description) = &request.description {
            let text = TerminalRenderer::new().render_question_document(
                description,
                &request.presentation,
                render::query_terminal_width().saturating_sub(if is_plan { 0 } else { 2 }),
            );
            if is_plan {
                println!("{text}");
            } else {
                for line in text.lines() {
                    println!("  {line}");
                }
            }
        }
        let mut answers = Vec::new();
        for field in &request.fields {
            if is_plan
                || (!field.prompt.is_empty()
                    && request.title.as_deref() != Some(field.prompt.as_str()))
            {
                println!();
                println!("{}", field.prompt);
            }
            for (idx, option) in field.options.iter().enumerate() {
                println!("  [{}] {}", idx + 1, option.label);
            }
            let multi_select = field.kind == runtime::QuestionKind::MultiSelect;
            let trimmed = prompt_choice_line(match (multi_select, field.allow_custom_input) {
                (true, true) => "Your choices (e.g. 1,3), or type your own: ",
                (true, false) => "Your choices (e.g. 1,3): ",
                (false, _) => "Your choice: ",
            })?;
            let trimmed = trimmed.as_str();
            if let Some(chosen) = field.numbered_choices(trimmed).filter(|_| multi_select) {
                answers.extend(
                    chosen
                        .into_iter()
                        .map(|option| runtime::QuestionPromptAnswer {
                            id: field.id.clone(),
                            value: option.value.clone(),
                            label: Some(option.label.clone()),
                        }),
                );
                continue;
            }
            // A 1-indexed digit picks the option's value; otherwise the raw text
            // (custom-input fields).
            let value = trimmed
                .parse::<usize>()
                .ok()
                .and_then(|idx| field.options.get(idx.wrapping_sub(1)))
                .map_or_else(|| trimmed.to_string(), |option| option.value.clone());
            let label = field
                .options
                .iter()
                .find(|option| option.value == value)
                .map(|option| option.label.clone());
            answers.push(runtime::QuestionPromptAnswer {
                id: field.id.clone(),
                value,
                label,
            });
        }
        Ok(answers)
    }
}

/// Renderer handles for a turn; silent consumers leave rendering disabled.
#[derive(Clone, Copy)]
struct TurnPresentation<'a> {
    spinner_ref: Option<&'a render::SpinnerRef>,
    output: Option<&'a repl_ui::OutputSender>,
    ui: Option<&'a repl_ui::UiCommandSender>,
    is_rendered: bool,
}

/// A model prompt and context maintenance share the admitted engine driver.
enum TurnRequest<'a> {
    Prompt {
        input: &'a str,
        shown: &'a [engine_events::InputView],
        /// Preserve the attachment policy and original identity of queued inputs.
        inputs: Option<&'a [engine_events::TurnInput]>,
    },
    Compact,
}

impl LiveCli {
    /// Both REPLs await the same engine teardown before the process can exit.
    fn shutdown(self) {
        let Self {
            engine_handle,
            lifecycle,
            ..
        } = self;
        drop(lifecycle);
        let _ = engine_handle.shutdown(Duration::from_secs(5));
    }

    /// True when the interactive REPL is active. Its render thread owns stdin
    /// via iocraft, so interactive widgets (FuzzySelect, Select) cannot be
    /// used on the runner thread.
    fn is_async_mode(&self) -> bool {
        self.shared_queue_mode.is_some()
    }

    fn out_println(&self, msg: impl AsRef<str>) {
        if let Some(ref out) = self.iocraft_output {
            out.println(msg.as_ref());
        } else {
            println!("{}", msg.as_ref());
        }
    }

    fn out_suspend<F: FnOnce() -> R, R>(&self, f: F) -> io::Result<R> {
        let mut suspension = self
            .iocraft_output
            .as_ref()
            .map(repl_ui::OutputSender::suspend)
            .transpose()?;
        let result = f();
        if let Some(ref mut suspension) = suspension {
            suspension.finish()?;
        }
        Ok(result)
    }

    fn new(
        model: &str,
        allowed_tools: Option<AllowedToolSet>,
        permission_mode: PermissionMode,
        reasoning_effort: Option<String>,
        auth_mode: Option<AuthMode>,
        persisted: Option<(SessionHandle, Session)>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let system_prompt = startup::measure("system_prompt", build_system_prompt)?;
        let cwd = env::current_dir()?;
        let sudocode_config =
            startup::measure("auth_config", || require_sudocode_config_for_cwd(&cwd))
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

        // Load model capabilities SSOT (bundled fallback or cached from last refresh).
        let config_home = runtime::default_config_home();
        startup::measure("model_capabilities", || {
            runtime::model_capabilities::load(&config_home, &runtime::fs_backend::StdFsBackend);
        });

        let auth_resolved = resolve_auth_mode(model, auth_mode, &sudocode_config)?;
        tools::set_global_auth_mode(auth_resolved);

        // The one engine owns config + session + runtime SSOT (thinking config,
        // persistence, tracer are all applied inside `SessionEngine::build`).
        let mcp_servers = std::collections::BTreeMap::new();
        let engine = Arc::new(
            startup::measure("engine_build", || {
                if let Some((handle, mut session)) = persisted {
                    session.mode = runtime::SessionMode::Interactive;
                    SessionEngine::open_persisted(
                        &cwd,
                        handle,
                        session,
                        &mcp_servers,
                        runtime::SystemPromptOverrides::default(),
                        runtime::memory::MemoryMode::Enabled,
                        system_prompt,
                        model,
                        Some(model),
                        allowed_tools,
                        Some(permission_mode),
                        reasoning_effort,
                        auth_mode,
                    )
                } else {
                    SessionEngine::build(
                        &cwd,
                        &mcp_servers,
                        runtime::SystemPromptOverrides::default(),
                        // The REPL always uses memory; the per-session switch is an
                        // ACP-client knob (`_meta.sudocode.memory`).
                        runtime::memory::MemoryMode::Enabled,
                        system_prompt,
                        model,
                        Some(model),
                        allowed_tools,
                        Some(permission_mode),
                        reasoning_effort,
                        auth_mode,
                    )
                }
            })
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?,
        );
        let engine_handle = EngineSession::spawn(engine.clone() as Arc<dyn EngineDelegate>);
        let lifecycle = engine as Arc<dyn SessionLifecycle>;

        // Scope the plan file (write_plan's SSOT) to this session so concurrent
        // sessions in one workspace don't clobber each other's plan. One process
        // serves one session, so a process-global env var is the right handle
        // (same pattern the todo store uses). Skip if the caller already set it
        // (tests point it at a temp path).
        if std::env::var_os("SUDOCODE_PLAN_FILE").is_none() {
            let session_id = lifecycle.session_handle().id;
            let sanitized: String = session_id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            let plan_file = cwd.join(".sudocode").join(format!("{sanitized}.plan.md"));
            std::env::set_var("SUDOCODE_PLAN_FILE", plan_file);
        }

        // Record session started event.
        let is_child_process = std::env::var("SUDOWORK_CHILD_PROCESS").is_ok();
        let mode = if is_child_process {
            "child"
        } else {
            "standalone"
        };
        if let Some(tracer) = lifecycle.session_tracer() {
            tracer.record_session_started(
                VERSION,
                cwd.to_string_lossy(),
                mode,
                lifecycle.current_model(),
            );
        }

        Ok(Self {
            engine_handle,
            lifecycle,
            prompt_outbox: PromptOutbox::default(),
            undone_tool_use_ids: std::collections::HashSet::new(),
            shared_queue_mode: None,
            is_repl: false,
            iocraft_output: None,
            completions: None,
            turn_settings_view: None,
        })
    }

    /// A clone of the session tracer, if telemetry is active (owned — the
    /// tracer is `Arc`-backed and cheap to clone).
    fn session_tracer(&self) -> Option<telemetry::SessionTracer> {
        self.lifecycle.session_tracer()
    }

    fn startup_banner(&self) -> String {
        let cwd = env::current_dir().map_or_else(
            |_| "<unknown>".to_string(),
            |path| path.display().to_string(),
        );
        let status = status_context(None).ok();
        let git_branch = status
            .as_ref()
            .and_then(|context| context.git_branch.as_deref())
            .unwrap_or("unknown");
        let workspace = status.as_ref().map_or_else(
            || "unknown".to_string(),
            |context| context.git_summary.headline(),
        );
        let handle = self.lifecycle.session_handle();
        let model = self.lifecycle.current_model();
        let auth_mode = self.lifecycle.current_auth_mode();
        let permission_mode = self.lifecycle.current_permission_mode();
        let sudocode_config = load_sudocode_config_for_current_dir();
        let session_path = handle.path.strip_prefix(Path::new(&cwd)).map_or_else(
            |_| handle.path.display().to_string(),
            |path| path.display().to_string(),
        );

        // Auth mode line.
        let auth_mode_str = auth_mode.label().to_string();

        // Endpoint from config-driven resolution.
        let endpoint =
            engine_core::resolve_provider_from_config(&model, Some(auth_mode), &sudocode_config)
                .ok()
                .map_or_default(|r| r.base_url);

        render::startup::banner(&[
            format!("  {DIM}Model{RESET}            {}", model),
            format!("  {DIM}Auth mode{RESET}        {}", auth_mode_str),
            format!("  {DIM}Endpoint{RESET}         {}", endpoint),
            format!(
                "  {DIM}Permissions{RESET}      {}",
                permission_mode.as_str()
            ),
            format!("  {DIM}Branch{RESET}           {}", git_branch),
            format!("  {DIM}Workspace{RESET}        {}", workspace),
            format!("  {DIM}Directory{RESET}        {}", cwd),
            format!("  {DIM}Session{RESET}          {}", handle.id),
            format!("  {DIM}Auto-save{RESET}        {}", session_path),
        ])
    }

    /// Render the restored conversation history to a scrollback string, or an
    /// empty string when there is none (a fresh session), through the live
    /// turn renderer, so a resumed session looks as it did before the restart.
    fn render_restored_scrollback(&self) -> String {
        let session = self.lifecycle.session_snapshot();
        if session.messages().is_empty() {
            return String::new();
        }
        render_engine::replay(
            session.messages(),
            cli::format::ToolResultView::WithTodoPanel,
        )
    }

    /// Build the status line for a freshly resumed session: the same B2 line the
    /// live REPL shows after a turn, but rebuilt from the persisted session so
    /// the running totals (cost, tokens, wall time) continue seamlessly. Returns
    /// `None` for a session with no recorded turns (nothing to summarize —
    /// StatusSlot stays empty, as for a brand-new session).
    fn resume_status_line(&self) -> Option<render::StyledLine> {
        let catalog = self.lifecycle.model_catalog();
        let _scope = catalog
            .as_ref()
            .map(runtime::model_discovery::ModelCatalog::enter);
        let session = self.lifecycle.session_snapshot();
        let tracker = runtime::UsageTracker::from_session(&session);
        if tracker.turns() == 0 {
            return None;
        }
        let model = self.lifecycle.current_model();
        let latest = tracker.current_turn_usage();
        let cumulative_usage = tracker.cumulative_usage();
        let context = self.lifecycle.context_occupancy();
        let cumulative_duration = (tracker.cumulative_duration_ms() > 0)
            .then(|| Duration::from_millis(tracker.cumulative_duration_ms()));
        let elapsed = tracker.latest_turn_duration_ms().map(Duration::from_millis);
        let account = self.lifecycle.current_billing_account();
        let status = TurnStatus {
            model: &model,
            turn: tracker.turns(),
            usage: &latest,
            cumulative_usage: &cumulative_usage,
            context_tokens: Some(context.tokens),
            context_window: Some(context.window),
            elapsed,
            cumulative_duration,
            account: account.name(),
        };
        Some(if context.estimated {
            turn_status_line_with_context_estimate(&status, true)
        } else {
            turn_status_line(&status)
        })
    }

    /// Drive one turn across the seam: send the prompt, pump events into the
    /// renderer, and answer permission / question requests using the supplied
    /// prompters (the SAME `CliPermissionPrompter` / session prompt relay
    /// the old paths installed on the runtime — now consulted above the seam).
    /// `output` routes the renderer to the iocraft `OutputSender` or bare stdout
    /// (`None`). Returns the captured `TurnComplete` (`None` on error before
    /// completion). The end-of-turn status line is the caller's job (it varies
    /// per path).
    fn drive_turn(
        &self,
        request: &TurnRequest<'_>,
        presentation: TurnPresentation<'_>,
        permission_prompter: &mut dyn runtime::PermissionPrompter,
        question_prompter: &mut dyn runtime::QuestionPrompter,
        cancel_monitor: Option<&ReplTurnCancelMonitor>,
    ) -> Result<TurnOutcome, Box<dyn std::error::Error>> {
        let TurnPresentation {
            spinner_ref,
            output,
            ui,
            is_rendered,
        } = presentation;
        // The interactive paths draw the stream; the `--output-format` paths
        // collect silently (they print only the final text / JSON), so the
        // renderer is optional. Without it we still detect the same outcomes
        // (Done / permission / question) straight from the event kinds. The
        // renderer commits one completed record per tool call: a result card,
        // or a compact receipt when a live panel owns the details. The in-flight
        // running card is drawn only by the iocraft staging overlay (a live,
        // self-clearing region); it is
        // never committed to durable scrollback, so `Running` cannot outlive
        // the call regardless of whether a `ui` overlay is present.
        let tool_result_view = if ui.is_some() {
            cli::format::ToolResultView::WithTodoPanel
        } else {
            cli::format::ToolResultView::Standalone
        };
        let mut renderer = is_rendered.then(|| {
            EngineEventRenderer::new(spinner_ref.cloned(), output.cloned(), tool_result_view)
        });
        let command = match request {
            TurnRequest::Prompt {
                input,
                shown,
                inputs,
            } => {
                let blocks = match inputs {
                    Some(inputs) => inputs
                        .iter()
                        .map(|input| {
                            runtime::image_input::turn_input_blocks(input, &runtime::StdFsBackend)
                        })
                        .collect::<Result<Vec<_>, _>>()?
                        .into_iter()
                        .flatten()
                        .collect(),
                    None => runtime::image_input::prompt_blocks(*input, &runtime::StdFsBackend)?,
                };
                EngineCommand::Prompt {
                    blocks,
                    context: (!shown.is_empty()
                        && !matches!(shown[0].source, input_queue::QueuedKind::Goal(_)))
                    .then(|| engine_events::PromptContext {
                        input_views: shown.to_vec(),
                        ..engine_events::PromptContext::default()
                    }),
                    shown: shown
                        .iter()
                        .filter(|view| matches!(view.source, input_queue::QueuedKind::Goal(_)))
                        .map(engine_events::InputView::echo)
                        .collect(),
                }
            }
            TurnRequest::Compact => EngineCommand::Management {
                line: "/compact".into(),
                context: None,
                build: engine_events::ManagementContext::default(),
            },
        };
        self.engine_handle.commands.send(command)?;

        let mut outcome = TurnOutcome::default();
        let shown = match request {
            TurnRequest::Prompt { shown, .. } => *shown,
            TurnRequest::Compact => &[],
        };
        while let Ok(ev) = self.engine_handle.events.recv() {
            // Collect the JSON-output data from the event stream (the old paths
            // read it off the finished turn; TurnComplete drops the message
            // vecs, so we re-derive here). `final_text` tracks the LAST assistant
            // message only — reset it at each ToolCall (a message boundary), the
            // last-assistant-message semantics the JSON output has always used.
            match &ev {
                EngineEvent::TurnComplete(tc) => outcome.complete = Some(tc.clone()),
                EngineEvent::Error { message }
                | EngineEvent::TurnFailed { message, .. }
                | EngineEvent::PromptRejected { message } => outcome.error = Some(message.clone()),
                EngineEvent::TextDelta { text, .. } => outcome.final_text.push_str(text),
                EngineEvent::ToolCall { id, name, input } => {
                    outcome.final_text.clear();
                    // Staging overlay (iocraft REPL only): the request is
                    // queued until ToolStarted acquires a slot. The
                    // finished card is committed to scrollback by the renderer
                    // on the ordered output channel, not from here.
                    if let Some(ui) =
                        ui.filter(|_| tools::canonicalize_tool_name(name) != "set_tip")
                    {
                        ui.tool_queued(id, name, input);
                    }
                    // Parity: `--output-format json` emits the tool input as the
                    // raw argument STRING exactly as the model produced it — the
                    // pre-seam `collect_tool_uses` serialized `ToolUse.input`
                    // verbatim and the mock parity harness pins that shape. Do
                    // NOT parse it into a nested object.
                    outcome.tool_uses.push(serde_json::json!({
                        "id": id,
                        "name": name,
                        "input": input,
                    }));
                }
                EngineEvent::ToolStarted { id, name, input } => {
                    if let Some(ui) =
                        ui.filter(|_| tools::canonicalize_tool_name(name) != "set_tip")
                    {
                        ui.tool_started(id, name, input);
                    }
                }
                EngineEvent::ToolResult {
                    id,
                    name,
                    output,
                    is_error,
                    ..
                } => {
                    // A successful TodoWrite replaces the shared todo list.
                    // The iocraft REPL's TodoSlot derives live from the
                    // tool-result stream it already receives across the seam —
                    // NOT from an engine-side side-channel into the executor
                    // (that was a boundary leak, removed with `set_ui_sender`).
                    //
                    // Canonicalize first: this name is whatever the model
                    // spelled, so matching it raw would leave the panel stale.
                    if let Some(ui) = ui {
                        if !*is_error && tools::canonicalize_tool_name(name) == "set_tip" {
                            if let Some(tip) = tools::tip_from_tool_result(output) {
                                ui.set_tip(tip);
                            }
                        }
                        if let Some(result) =
                            cli::format::todo::from_tool_result(name, output, *is_error)
                        {
                            // From the result itself — the list is in the
                            // output we are holding. Re-reading a store here
                            // was the side-channel this comment disclaims, and
                            // it read the CLI's own disk even when the session
                            // wrote somewhere else.
                            ui.update_todos(result.todos);
                        }
                        // Staging overlay: this call is done — clear its running
                        // yellow card. The finished (green/red) card is written
                        // to scrollback by the renderer below, on the ordered
                        // output channel; the overlay only drops the transient
                        // entry, so the two never race across channels.
                        ui.tool_finished(id);
                    }
                    outcome.tool_results.push(serde_json::json!({
                        "tool_use_id": id,
                        "tool_name": name,
                        "output": output,
                        "is_error": is_error,
                    }));
                }
                EngineEvent::HostContextRequest { id, .. } => {
                    self.engine_handle
                        .commands
                        .send(EngineCommand::HostContextAnswer {
                            id: *id,
                            context: Err(
                                "No host context provider is configured for the terminal renderer"
                                    .into(),
                            ),
                        })?;
                }
                EngineEvent::PromptCache(event) => {
                    outcome.prompt_cache_events.push(serde_json::json!({
                        "unexpected": event.unexpected,
                        "reason": event.reason,
                        "previous_cache_read_input_tokens": event.previous_cache_read_input_tokens,
                        "current_cache_read_input_tokens": event.current_cache_read_input_tokens,
                        "token_drop": event.token_drop,
                    }));
                }
                EngineEvent::Compaction(progress) => {
                    if let Some(report) = &progress.report {
                        if !outcome
                            .compaction_reports
                            .iter()
                            .any(|previous| previous.run_id == report.run_id)
                        {
                            outcome.compaction_reports.push(report.clone());
                        }
                    }
                }
                _ => {}
            }
            // Initial input was drawn when the terminal submitted it. Its
            // durable receipt still reaches the coordinator, but only newly
            // consumed steering needs another scrollback row here.
            if matches!(&ev, EngineEvent::InputCommitted(input) if shown.iter().any(|shown| shown.id == input.id))
            {
                continue;
            }
            let action = match renderer.as_mut() {
                Some(r) => r.render(ev),
                None => match ev {
                    EngineEvent::TurnComplete(_)
                    | EngineEvent::Error { .. }
                    | EngineEvent::TurnFailed { .. }
                    | EngineEvent::PromptRejected { .. } => RenderOutcome::Done,
                    EngineEvent::PermissionRequest { id, request } => {
                        RenderOutcome::NeedPermission { id, request }
                    }
                    EngineEvent::QuestionRequest { id, request } => {
                        RenderOutcome::NeedQuestion { id, request }
                    }
                    _ => RenderOutcome::Continue,
                },
            };
            match action {
                RenderOutcome::Continue => {}
                RenderOutcome::NeedPermission { id, request } => {
                    if let Some(monitor) = cancel_monitor {
                        monitor.suspend();
                    }
                    // The line editor owns the current terminal row while it
                    // asks. A ticking spinner would erase its prompt and input.
                    let mut decide = || permission_prompter.decide(&request);
                    let decision = match spinner_ref {
                        Some(spinner) => spinner.suspend(decide),
                        None => decide(),
                    };
                    if let Some(monitor) = cancel_monitor {
                        monitor.resume();
                    }
                    self.engine_handle
                        .commands
                        .send(EngineCommand::PermissionAnswer { id, decision })?;
                }
                RenderOutcome::NeedQuestion { id, request } => {
                    if let Some(monitor) = cancel_monitor {
                        monitor.suspend();
                    }
                    let mut ask = || question_prompter.ask(&request);
                    let answers = match spinner_ref {
                        Some(spinner) => spinner.suspend(ask),
                        None => ask(),
                    };
                    if let Some(monitor) = cancel_monitor {
                        monitor.resume();
                    }
                    self.engine_handle
                        .commands
                        .send(EngineCommand::QuestionAnswer { id, answers })?;
                }
                RenderOutcome::Done => break,
            }
        }
        Ok(outcome)
    }

    /// Async-REPL driver entrypoint: no interactive key monitor (the async
    /// iocraft REPL owns stdin and cancels via its own input path).
    fn run_prompt(&mut self, input: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.run_turn_impl(input, false)
    }

    /// Interactive-terminal entrypoint for one-shot text: install a
    /// per-turn ESC / Ctrl-C key monitor that cancels the turn across the seam.
    /// The turn otherwise blocks on the engine with no key reader; the monitor
    /// is inert off a pipe, so non-interactive runs are unaffected (they cancel
    /// via SIGINT through the `SignalCancelGuard`).
    fn run_turn_interactive(&mut self, input: &str) -> Result<(), Box<dyn std::error::Error>> {
        self.run_turn_impl(input, true)
    }

    fn run_turn_impl(
        &mut self,
        input: &str,
        interactive_cancel: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let turn_start = Instant::now();
        let token_budget = crate::render::parse_token_budget(input);
        let model = self.lifecycle.current_model();
        let mut spinner = SpinnerHandle::new(
            render::activity::WORKING_LABEL,
            Some(model.as_str()),
            token_budget,
        );
        let spinner_ref = spinner.spinner_ref();

        let mut permission_prompter: Box<dyn runtime::PermissionPrompter> =
            if io::stdin().is_terminal() {
                Box::new(CliPermissionPrompter)
            } else {
                Box::new(AutoDenyPermissionPrompter)
            };
        // Interactive REPL: draw AskUserQuestion / write_plan dialogs and read
        // the choice (Windows-safe via rustyline). One-shot: no interactive user.
        let mut question_prompter: Box<dyn runtime::QuestionPrompter> = if self.is_repl {
            Box::new(CliQuestionPrompter)
        } else {
            Box::new(NoopQuestionPrompter)
        };

        // Sync REPL only: catch ESC / Ctrl-C during the (otherwise blocking)
        // turn and cancel across the seam. Dropped right after the turn so the
        // next rustyline prompt owns stdin again.
        let cancel_monitor = interactive_cancel
            .then(|| ReplTurnCancelMonitor::install(self.engine_handle.commands.clone()));
        let outcome = self.drive_turn(
            &TurnRequest::Prompt {
                input,
                shown: &[],
                inputs: None,
            },
            TurnPresentation {
                spinner_ref: Some(&spinner_ref),
                output: None,
                ui: None,
                is_rendered: true,
            },
            permission_prompter.as_mut(),
            question_prompter.as_mut(),
            cancel_monitor.as_ref(),
        )?;
        drop(cancel_monitor);

        match outcome.complete {
            Some(tc) if tc.cancelled => {
                spinner.fail("⏹ Cancelled");
                self.print_turn_status_line(&model, turn_start.elapsed(), None, None);
            }
            Some(_) => {
                spinner.clear();
                self.print_turn_status_line(&model, turn_start.elapsed(), None, None);
            }
            None => {
                spinner.fail("❌ Request failed");
                // The text one-shot path shares this renderer with the REPL.
                // Report its failure to main so scripts receive a nonzero
                // exit, just as they do with JSON and compact output.
                if !self.is_repl {
                    return Err(outcome
                        .error
                        .unwrap_or_else(|| "engine ended without completing the turn".into())
                        .into());
                }
            }
        }

        Ok(())
    }

    /// Read the engine's frozen recommendation without copying pricing logic.
    fn cache_ttl_tip(&self) -> repl_ui::CacheTip {
        cache_tip(
            &self.lifecycle.session_handle().id,
            &self.lifecycle.current_model(),
        )
    }

    /// Refresh what Tab offers for slash-command arguments, at startup,
    /// between turns and after a command changes the session or model. Models
    /// come from what is already known (no discovery refresh); sessions are
    /// listed only when Tab completes a session argument.
    fn refresh_completions(&self) {
        let Some(shared) = &self.completions else {
            return;
        };
        let active = self.lifecycle.session_handle().id;
        // Evaluated on the input thread when Tab is pressed, so it must stay
        // cheap: ids only, never the full listing, which parses every
        // transcript and classifies the workspace with git and tmux.
        let sessions: commands::ValueList = Arc::new(move || {
            let mut ids = vec![active.clone()];
            ids.extend(
                engine_host::session::current_session_store()
                    .ok()
                    .and_then(|store| store.recent_session_ids(21).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|id| *id != active)
                    .take(20),
            );
            ids
        });
        let context = commands::CompletionContext {
            models: self.lifecycle.known_models(),
            sessions: Some(sessions),
            cwd: env::current_dir().unwrap_or_default(),
        };
        *shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = context;
    }

    /// Show lifecycle usage in the dynamic status slot, or plain output.
    fn print_turn_status_line(
        &self,
        model: &str,
        elapsed: Duration,
        output: Option<&repl_ui::OutputSender>,
        ui: Option<&repl_ui::UiCommandSender>,
    ) {
        let catalog = self.lifecycle.model_catalog();
        let _scope = catalog
            .as_ref()
            .map(runtime::model_discovery::ModelCatalog::enter);
        let usage_tracker = self.lifecycle.usage_snapshot();
        // Billing retains every request. The meter separately prefers a valid
        // provider anchor, or estimates the full next request after compaction.
        let usage = usage_tracker.current_turn_total_usage();
        let cumulative_usage = usage_tracker.cumulative_usage();
        let cumulative_duration = (usage_tracker.cumulative_duration_ms() > 0)
            .then(|| Duration::from_millis(usage_tracker.cumulative_duration_ms()));
        let turns = usage_tracker.turns();
        // The current request meter and compaction share the live route's window.
        let context = self.lifecycle.context_occupancy();
        // Read once per turn, from the engine's own selector rather than a
        // second copy of the precedence rules. A turn takes seconds; the config
        // read behind this does not register next to it.
        let account = self.lifecycle.current_billing_account();
        let status = TurnStatus {
            model,
            turn: turns,
            usage: &usage,
            cumulative_usage: &cumulative_usage,
            context_tokens: Some(context.tokens),
            context_window: Some(context.window),
            elapsed: Some(elapsed),
            cumulative_duration,
            account: account.name(),
        };
        let line = if context.estimated {
            turn_status_line_with_context_estimate(&status, true)
        } else {
            turn_status_line(&status)
        };
        if let Some(ui) = ui {
            ui.set_cache_tip(self.cache_ttl_tip());
            // A turn can switch branches (its tools run git), so refresh here.
            ui.set_workspace_position(workspace_position());
        }
        self.refresh_completions();
        match (ui, output) {
            // Show in the ChromeSlot only (visible until the next turn). The
            // status line is deliberately NOT echoed to scrollback: the
            // ChromeSlot already renders it above the separator, and printing
            // it again duplicated the line in the terminal history.
            (Some(ui), Some(_)) => {
                ui.set_turn_result(&line, turns);
            }
            (Some(ui), None) => ui.set_turn_result(&line, turns),
            (None, Some(out)) => out.println(&line.to_string()),
            (None, None) => self.out_println(line.to_string()),
        }
    }

    /// Run a turn using the iocraft REPL path. Output is routed through
    /// `OutputSender`; the foreground activity projection owns the status
    /// instead of indicatif.
    fn run_turn_iocraft(
        &mut self,
        work: &ReplWork,
        output: &repl_ui::OutputSender,
        ui: &repl_ui::UiCommandSender,
        spinner_state: &render::activity::ActivityState,
    ) -> Result<ReplTurnOutcome, Box<dyn std::error::Error>> {
        let input = match work {
            ReplWork::Prompt(next) => next
                .inputs
                .iter()
                .map(|input| input.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n"),
            ReplWork::Compact => String::new(),
        };
        ui.begin_turn();
        let turn_start = Instant::now();
        let (request, token_budget) = match work {
            ReplWork::Prompt(next) => (
                TurnRequest::Prompt {
                    input: &input,
                    shown: &next.echoes,
                    inputs: Some(&next.inputs),
                },
                crate::render::parse_token_budget(&input),
            ),
            ReplWork::Compact => (TurnRequest::Compact, None),
        };
        let model = self.lifecycle.current_model();

        // Prepare display metadata before submission. Engine events own the
        // lifecycle; SpinnerRef updates only response progress and phase.
        spinner_state.prepare_turn(model.as_str(), token_budget);
        let spinner_ref = render::SpinnerRef::from_activity_state(spinner_state);

        let mut question_prompter = NoopQuestionPrompter;
        let mut permission_prompter = AutoDenyPermissionPrompter;

        let outcome = self.drive_turn(
            &request,
            TurnPresentation {
                spinner_ref: Some(&spinner_ref),
                output: Some(output),
                ui: Some(ui),
                is_rendered: true,
            },
            &mut permission_prompter,
            &mut question_prompter,
            None,
        )?;

        // Explicit cancellation handles the peer input but still pauses any
        // uncommitted follow-up. Shutdown never consumes this completion event.
        let handling = match outcome.complete.as_ref() {
            Some(turn) if turn.cancelled => ReplTurnOutcome::Cancelled,
            Some(_) => ReplTurnOutcome::Completed,
            None => ReplTurnOutcome::Failed,
        };
        if matches!(work, ReplWork::Compact) {
            // Maintenance does not create a model turn or reset its statistics.
            // The management response owns the full result, including message
            // counts. Failed operations report through Compaction and TurnFailed.
            if let Some(status) = self.resume_status_line() {
                ui.set_turn_result(&status, self.lifecycle.usage_snapshot().turns());
            }
            self.refresh_completions();
            ui.set_cache_tip(self.cache_ttl_tip());
            return Ok(handling);
        }
        match outcome.complete {
            Some(tc) if tc.cancelled => {
                output.println(&format!(
                    "{}\u{23f9} Cancelled{}",
                    theme().fg_seq(TextRole::Error),
                    RESET
                ));
                self.print_turn_status_line(&model, turn_start.elapsed(), Some(output), Some(ui));
            }
            Some(_) => {
                // The status line is part of the transcript: printed once, in
                // order, above the next prompt.
                self.print_turn_status_line(&model, turn_start.elapsed(), Some(output), Some(ui));
            }
            // Error already rendered by the EngineEventRenderer (Error event).
            None => {}
        }
        Ok(handling)
    }

    fn run_turn_with_output(
        &mut self,
        input: &str,
        output_format: CliOutputFormat,
        compact: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match output_format {
            CliOutputFormat::Json if compact => self.run_prompt_compact_json(input),
            CliOutputFormat::Text if compact => self.run_prompt_compact(input),
            CliOutputFormat::Text => self.run_turn_interactive(input),
            CliOutputFormat::Json => self.run_prompt_json(input),
        }
    }

    /// Drive one non-interactive turn (no stream render), returning the captured
    /// outcome. The caller supplies the permission prompter because the parity
    /// contract differs per format: `--output-format json` ALWAYS uses the
    /// interactive `CliPermissionPrompter` (it prints the permission box + reads
    /// y/N from stdin, piped or TTY), whereas the compact paths auto-deny off a
    /// pipe so the prompt can't corrupt the single-line output. Surfaces a turn
    /// error as an `Err` (parity with the old `result?`). The engine persists the
    /// session itself, so callers only format the result.
    fn run_noninteractive_turn(
        &self,
        input: &str,
        permission_prompter: &mut dyn runtime::PermissionPrompter,
    ) -> Result<TurnOutcome, Box<dyn std::error::Error>> {
        let mut question_prompter = NoopQuestionPrompter;
        let outcome = self.drive_turn(
            &TurnRequest::Prompt {
                input,
                shown: &[],
                inputs: None,
            },
            TurnPresentation {
                spinner_ref: None,
                output: None,
                ui: None,
                is_rendered: false,
            },
            permission_prompter,
            &mut question_prompter,
            None,
        )?;
        if let Some(message) = outcome.error {
            return Err(Box::new(CompactionReportedError {
                message,
                reports: outcome.compaction_reports,
            }));
        }
        Ok(outcome)
    }

    /// Permission prompter for the compact one-shot paths: interactive when
    /// stdin is a TTY, else auto-deny (an approval box printed to a pipe would
    /// corrupt compact mode's single-line stdout). Matches the pre-seam
    /// `run_prompt_compact*` selection.
    fn compact_permission_prompter(&self) -> Box<dyn runtime::PermissionPrompter> {
        if io::stdin().is_terminal() {
            Box::new(CliPermissionPrompter)
        } else {
            Box::new(AutoDenyPermissionPrompter)
        }
    }

    fn run_prompt_compact(&mut self, input: &str) -> Result<(), Box<dyn std::error::Error>> {
        let mut permission_prompter = self.compact_permission_prompter();
        let outcome = self.run_noninteractive_turn(input, permission_prompter.as_mut())?;
        for report in &outcome.compaction_reports {
            eprintln!("{}", format_compaction_notice(report));
        }
        self.out_println(outcome.final_text);
        Ok(())
    }

    fn run_prompt_compact_json(&mut self, input: &str) -> Result<(), Box<dyn std::error::Error>> {
        let model = self.lifecycle.current_model();
        let mut permission_prompter = self.compact_permission_prompter();
        let outcome = self.run_noninteractive_turn(input, permission_prompter.as_mut())?;
        let tc = outcome
            .complete
            .ok_or_else(|| "engine turn did not complete".to_string())?;
        self.out_println(
            json!({
                "message": outcome.final_text,
                "compact": true,
                "compaction_reports": outcome.compaction_reports,
                "model": model,
                "usage": {
                    "input_tokens": tc.turn_usage.input_tokens,
                    "output_tokens": tc.turn_usage.output_tokens,
                    "cache_creation_input_tokens": tc.turn_usage.cache_creation_input_tokens,
                    "cache_read_input_tokens": tc.turn_usage.cache_read_input_tokens,
                },
            })
            .to_string(),
        );
        Ok(())
    }

    fn run_prompt_json(&mut self, input: &str) -> Result<(), Box<dyn std::error::Error>> {
        let model = self.lifecycle.current_model();
        // Parity: the JSON one-shot ALWAYS uses the interactive permission
        // prompter, even off a pipe — it prints the permission box and reads
        // the y/N approval from stdin (the mock parity harness feeds "y\n" and
        // asserts "Permission required" / "Approve this tool call?" on stdout).
        let mut permission_prompter = CliPermissionPrompter;
        let outcome = self.run_noninteractive_turn(input, &mut permission_prompter)?;
        let tc = outcome
            .complete
            .ok_or_else(|| "engine turn did not complete".to_string())?;
        let auto_compaction_json = tc.auto_compaction.as_ref().map(|event| {
            json!({
                "removed_messages": event.removed_message_count,
                "notice": event.report.as_ref().map_or_else(
                    || format_auto_compaction_notice(event.removed_message_count),
                    format_compaction_notice,
                ),
                "report": event.report,
            })
        });
        let estimated_cost = tc
            .turn_usage
            .estimate_cost_usd_with_pricing(
                pricing_for_model(&model)
                    .unwrap_or_else(runtime::ModelPricing::default_sonnet_tier),
            )
            .map(|cost| format_usd(cost.total_cost_usd()));
        self.out_println(
            json!({
                "message": outcome.final_text,
                "model": model,
                "iterations": tc.iterations,
                "auto_compaction": auto_compaction_json,
                "compaction_reports": outcome.compaction_reports,
                "tool_uses": outcome.tool_uses,
                "tool_results": outcome.tool_results,
                "prompt_cache_events": outcome.prompt_cache_events,
                "usage": tc.turn_usage.to_json(),
                "estimated_cost": estimated_cost,
            })
            .to_string(),
        );
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn handle_repl_command(
        &mut self,
        command: SlashCommand,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        Ok(match command {
            SlashCommand::Goal { args } => {
                self.out_println(
                    self.lifecycle
                        .goal_command(args.as_deref().unwrap_or_default())?,
                );
                false
            }
            SlashCommand::Help => {
                self.out_println(render_repl_help());
                false
            }
            SlashCommand::Questions { .. } => {
                self.out_println("/questions requires the default interactive REPL with nonblockingInteractions enabled.");
                false
            }
            SlashCommand::Status => {
                self.print_status()?;
                false
            }
            SlashCommand::Bughunter { scope } => {
                self.run_bughunter(scope.as_deref())?;
                false
            }
            SlashCommand::Commit => {
                self.run_commit(None)?;
                false
            }
            SlashCommand::Pr { context } => {
                self.run_pr(context.as_deref())?;
                false
            }
            SlashCommand::Issue { context } => {
                self.run_issue(context.as_deref())?;
                false
            }
            SlashCommand::Ultraplan { task } => {
                self.run_ultraplan(task.as_deref())?;
                false
            }
            SlashCommand::Teleport { target } => {
                self.run_teleport(target.as_deref())?;
                false
            }
            SlashCommand::DebugToolCall => {
                self.run_debug_tool_call(None)?;
                false
            }
            SlashCommand::Sandbox => {
                self.print_sandbox_status();
                false
            }
            SlashCommand::Compact => {
                self.compact()?;
                false
            }
            SlashCommand::Model { model } => self.set_model(model)?,
            SlashCommand::Effort { level } => {
                let level = match level {
                    Some(level) => Some(level),
                    None => self.select_effort(&self.lifecycle.current_model())?,
                };
                if let Some(level) = level {
                    self.lifecycle.set_effort(&level)?;
                }
                self.print_effort();
                false
            }
            SlashCommand::Permissions { mode } => self.set_permissions(mode)?,
            SlashCommand::Auth { mode } => self.set_auth(mode)?,
            SlashCommand::Account { account } => self.set_billing_account(account)?,
            SlashCommand::Clear { confirm } => self.clear_session(confirm)?,
            SlashCommand::Cost => {
                self.print_cost();
                false
            }
            SlashCommand::Resume { session_path } => {
                let resumed = self.load_session(session_path)?;
                if resumed {
                    let handle = self.lifecycle.session_handle();
                    let session = self.lifecycle.session_snapshot();
                    self.out_println(format_resume_report(
                        &handle.path.display().to_string(),
                        session.messages().len(),
                        self.lifecycle.usage_snapshot().turns(),
                    ));
                }
                resumed
            }
            SlashCommand::Config { section } => {
                let report = render_config_report(section.as_deref())?;
                self.out_println(report);
                false
            }
            SlashCommand::ConfigSet { key, value } => {
                self.handle_config_set(&key, &value)?;
                false
            }
            SlashCommand::Mcp { action, target } => {
                if let Some("reconnect" | "enable" | "disable") = action.as_deref() {
                    let action_str = action.as_deref().unwrap();
                    let Some(server_name) = target.as_deref() else {
                        self.out_println(format!("usage: /mcp {action_str} <server>"));
                        return Ok(false);
                    };
                    match self.lifecycle.mcp_command(action_str, server_name) {
                        Some(Ok(msg)) => self.out_println(msg),
                        Some(Err(err)) => self.out_println(format!("Error: {err}")),
                        None => self.out_println(
                            "No MCP servers are running in this session.\n\
                             Hint: if you just added a server via `/mcp add-json`, \
                             restart scode to load it.",
                        ),
                    }
                } else {
                    let args = match (action.as_deref(), target.as_deref()) {
                        (None, None) => None,
                        (Some(action), None) => Some(action.to_string()),
                        (Some(action), Some(target)) => Some(format!("{action} {target}")),
                        (None, Some(target)) => Some(target.to_string()),
                    };
                    self.out_suspend(|| Self::print_mcp(args.as_deref(), CliOutputFormat::Text))??;
                }
                false
            }
            SlashCommand::Memory => {
                self.edit_memory()?;
                false
            }
            SlashCommand::Init => {
                self.out_suspend(|| run_init(CliOutputFormat::Text))??;
                false
            }
            SlashCommand::Diff => {
                print_with_pager(&render_diff_report()?, self.iocraft_output.as_ref())?;
                false
            }
            SlashCommand::Undo => {
                self.handle_undo();
                false
            }
            SlashCommand::Version => {
                self.out_suspend(|| Self::print_version(CliOutputFormat::Text))?;
                false
            }
            SlashCommand::Export { path } => {
                self.export_session(path.as_deref())?;
                false
            }
            SlashCommand::Session { action, target } => {
                self.handle_session_command(action.as_deref(), target.as_deref())?
            }
            SlashCommand::Plugins { action, target } => {
                self.handle_plugins_command(action.as_deref(), target.as_deref())?
            }
            SlashCommand::Agents { args } => {
                self.out_suspend(|| Self::print_agents(args.as_deref(), CliOutputFormat::Text))??;
                false
            }
            SlashCommand::Cron { args } => {
                match cli::cron::run_slash(args.as_deref()) {
                    Ok(text) => self.out_println(text),
                    Err(e) => self.out_println(format!("cron error: {e}")),
                }
                false
            }
            SlashCommand::Skills { args } => {
                let cwd = env::current_dir()?;
                match resolve_skill_invocation_with_plugins(
                    &cwd,
                    args.as_deref(),
                    Some(&self.lifecycle.plugin_load_outcome()),
                )
                .map_err(std::io::Error::other)?
                {
                    SkillSlashDispatch::Invoke(prompt) => self.run_prompt(&prompt)?,
                    SkillSlashDispatch::Local => {
                        self.out_suspend(|| {
                            self.print_skills_with_plugins(args.as_deref(), CliOutputFormat::Text)
                        })??;
                    }
                }
                false
            }
            SlashCommand::Doctor => {
                self.out_println(render_doctor_report(&build_info())?.render());
                false
            }
            SlashCommand::History { count } => {
                self.print_prompt_history(count.as_deref());
                false
            }
            SlashCommand::Stats => {
                let session = self.lifecycle.session_snapshot();
                let usage = UsageTracker::from_session(&session).cumulative_usage();
                self.out_println(format_cost_report(usage));
                self.out_println(cache_ttl_status(
                    &self.lifecycle.session_handle().id,
                    &self.lifecycle.current_model(),
                ));
                false
            }
            SlashCommand::CacheTtl { value, now } => {
                use engine_core::cache_ttl::TtlChoice;
                let session_id = self.lifecycle.session_handle().id;
                let choice = match value.as_deref() {
                    Some("1h") => Some(TtlChoice::OneHour),
                    Some("5m") => Some(TtlChoice::FiveMinutes),
                    Some("auto") => Some(TtlChoice::Auto),
                    _ => None,
                };
                match choice {
                    Some(choice) => self.out_println(apply_cache_ttl(&session_id, choice, now)),
                    None => self.out_println(cache_ttl_status(
                        &session_id,
                        &self.lifecycle.current_model(),
                    )),
                }
                false
            }
            SlashCommand::Context { action } => {
                self.print_context(action.as_deref());
                false
            }
            SlashCommand::Login
            | SlashCommand::Logout
            | SlashCommand::Vim
            | SlashCommand::Upgrade
            | SlashCommand::Share
            | SlashCommand::Feedback
            | SlashCommand::Files
            | SlashCommand::Fast
            | SlashCommand::Exit
            | SlashCommand::Summary
            | SlashCommand::Desktop
            | SlashCommand::Brief
            | SlashCommand::Advisor
            | SlashCommand::Stickers
            | SlashCommand::Insights
            | SlashCommand::Thinkback
            | SlashCommand::ReleaseNotes
            | SlashCommand::SecurityReview
            | SlashCommand::Keybindings
            | SlashCommand::PrivacySettings
            | SlashCommand::Plan { .. }
            | SlashCommand::Review { .. }
            | SlashCommand::Tasks { .. }
            | SlashCommand::Theme { .. }
            | SlashCommand::Voice { .. }
            | SlashCommand::Usage { .. }
            | SlashCommand::Rename { .. }
            | SlashCommand::Copy { .. }
            | SlashCommand::Hooks { .. }
            | SlashCommand::Color { .. }
            | SlashCommand::Branch { .. }
            | SlashCommand::Rewind { .. }
            | SlashCommand::Ide { .. }
            | SlashCommand::Tag { .. }
            | SlashCommand::OutputStyle { .. }
            | SlashCommand::AddDir { .. } => {
                let cmd_name = command.slash_name();
                self.out_println(format!("{cmd_name} is not yet implemented in this build."));
                false
            }
            SlashCommand::Unknown(name) => {
                self.out_println(format_unknown_slash_command(&name));
                false
            }
        })
    }

    fn persist_session(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.lifecycle.persist().map_err(Into::into)
    }

    /// A deleted Session is already retired; closing it must not save it again.
    fn persist_before_shutdown(&self) -> Result<(), Box<dyn std::error::Error>> {
        match self.lifecycle.persist() {
            Err(error) if error == "session_deleted" => Ok(()),
            result => result.map_err(Into::into),
        }
    }

    /// `!<command>` bash mode. Runs the command in the user's shell, prints
    /// the result under the echoed input, and appends the exchange to the
    /// transcript as user messages (CC's `<bash-input>` / `<bash-stdout>` /
    /// `<bash-stderr>` shape) so the model sees it on the next prompt. No
    /// model turn is started — the human ran the command, not the agent.
    fn run_bash_mode(&mut self, command: &str) {
        self.prompt_outbox.post(&format!("! {command}"));
        self.record_prompt_history();
        let messages = match bash_mode::run(command) {
            Ok(output) => {
                self.out_println(bash_mode::render_output_block(
                    &output.stdout,
                    &output.stderr,
                    output.return_code_interpretation.as_ref(),
                ));
                bash_mode::history_blocks(command, &output.stdout, &output.stderr)
            }
            Err(error) => {
                let error = error.to_string();
                self.out_println(bash_mode::render_output_block("", &error, None));
                bash_mode::failure_blocks(command, &error)
            }
        };
        let messages = bash_mode::messages_from_blocks(messages);
        let mut pending = Some(messages);
        let mut push_error: Option<String> = None;
        self.lifecycle.with_session_mut(&mut |session| {
            if let Some(messages) = pending.take() {
                for message in messages {
                    if let Err(error) = session.push_message(message) {
                        push_error = Some(error.to_string());
                        break;
                    }
                }
            }
        });
        if let Some(error) = push_error {
            self.out_println(format!(
                "{}failed to record ! command in the transcript: {error}{}",
                theme().fg_seq(TextRole::Error),
                RESET
            ));
        }
        if let Err(error) = self.persist_session() {
            self.out_println(format!(
                "{}{error}{}",
                theme().fg_seq(TextRole::Error),
                RESET
            ));
        }
    }

    fn print_status(&self) -> io::Result<()> {
        let usage = self.lifecycle.usage_snapshot();
        let cumulative = usage.cumulative_usage();
        let latest = usage.current_turn_usage();
        let session = self.lifecycle.session_snapshot();
        let handle = self.lifecycle.session_handle();
        let mut context = status_context(Some(&handle.path)).expect("status context should load");
        context.peer = Some(engine_host::peer::status(&self.lifecycle.agent_name()));
        let report = format_status_report(
            &self.lifecycle.current_model(),
            StatusUsage {
                message_count: session.messages().len(),
                turns: usage.turns(),
                latest,
                cumulative,
                estimated_tokens: self.lifecycle.estimated_tokens(),
            },
            self.lifecycle.current_permission_mode().as_str(),
            &context,
            None, // #148: REPL /status doesn't carry flag provenance
            &self.lifecycle.current_billing_account().describe(),
        );
        print_with_pager(&report, self.iocraft_output.as_ref())
    }

    /// Record every posted prompt in the session's prompt history, in order.
    fn record_prompt_history(&mut self) {
        let prompts = self.prompt_outbox.take();
        if prompts.is_empty() {
            return;
        }
        let mut push_error = None;
        self.lifecycle.with_session_mut(&mut |session| {
            for prompt in &prompts {
                if let Err(error) = session.push_prompt_entry(prompt.as_str()) {
                    push_error = Some(error.to_string());
                    break;
                }
            }
        });
        if let Some(error) = push_error {
            eprintln!("warning: failed to persist prompt history: {error}");
        }
    }

    fn print_prompt_history(&mut self, count: Option<&str>) {
        let limit = match parse_history_count(count) {
            Ok(limit) => limit,
            Err(message) => {
                self.out_println(message);
                return;
            }
        };
        self.record_prompt_history();
        let entries = collect_session_prompt_history(&self.lifecycle.session_snapshot());
        self.out_println(render_prompt_history_report(&entries, limit));
    }

    fn print_sandbox_status(&self) {
        let cwd = env::current_dir().expect("current dir");
        let loader = ConfigLoader::default_for(&cwd);
        let runtime_config = loader
            .load()
            .unwrap_or_else(|_| runtime::RuntimeConfig::empty());
        self.out_println(format_sandbox_report(&resolve_sandbox_status(
            runtime_config.sandbox(),
            &cwd,
        )));
    }

    fn select_effort(&self, model: &str) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let (wire_model, levels) = self.lifecycle.effort_options(model)?;
        if levels.is_empty() {
            return Ok(None);
        }
        let items: Vec<String> = std::iter::once("auto".to_string()).chain(levels).collect();
        let (preference, _) = self.lifecycle.current_effort();
        let index = items
            .iter()
            .position(|level| Some(level) == preference.as_ref())
            .unwrap_or(0);
        let selected = self.out_suspend(|| {
            FuzzySelect::new()
                .with_prompt(format!("Select effort for {wire_model} (type to filter)"))
                .items(&items)
                .default(index)
                .interact_opt()
        })??;
        Ok(selected.map(|index| items[index].clone()))
    }

    fn print_effort(&self) {
        let (preference, effective) = self.lifecycle.current_effort();
        self.out_println(cli::turn_settings::format_effort_line(
            preference.as_deref(),
            effective.as_deref(),
        ));
    }

    fn set_model(&mut self, model: Option<String>) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(model) = model else {
            let models = self.lifecycle.available_models();
            let current = self.lifecycle.current_model();
            let default_idx = models.iter().position(|m| *m == current).unwrap_or(0);
            let selection = self.out_suspend(|| {
                FuzzySelect::new()
                    .with_prompt("Select model (type to filter)")
                    .items(&models)
                    .default(default_idx)
                    .interact_opt()
            })??;
            return match selection {
                Some(idx) => {
                    let model = models[idx].clone();
                    let (_, levels) = self.lifecycle.effort_options(&model)?;
                    if levels.is_empty() {
                        return self.set_model(Some(model));
                    }
                    let Some(effort) = self.select_effort(&model)? else {
                        return Ok(false);
                    };
                    let changed = self.set_model(Some(model))?;
                    self.lifecycle.set_effort(&effort)?;
                    self.print_effort();
                    Ok(changed)
                }
                None => Ok(false),
            };
        };

        // The engine owns the switch (resolve + rebuild + keep session.model in
        // sync); it returns report DATA and we format it.
        let report = self.lifecycle.set_model(&model)?;
        if report.changed {
            self.undone_tool_use_ids.clear();
            self.out_println(format_model_switch_report(
                &report.previous,
                &report.resolved,
                report.message_count,
            ));
            Ok(true)
        } else {
            let catalog = self.lifecycle.model_catalog();
            let _scope = catalog
                .as_ref()
                .map(runtime::model_discovery::ModelCatalog::enter);
            self.out_println(format_model_report(
                &report.resolved,
                report.message_count,
                report.turns,
                &load_sudocode_config_for_current_dir(),
            ));
            Ok(false)
        }
    }

    fn set_permissions(
        &mut self,
        mode: Option<String>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let current = self.lifecycle.current_permission_mode();
        let Some(mode) = mode else {
            self.out_println(format_permissions_report(current.as_str()));
            return Ok(false);
        };

        let normalized = normalize_permission_mode(&mode).ok_or_else(|| {
            format!(
                "unsupported permission mode '{mode}'. Use read-only, workspace-write, or danger-full-access."
            )
        })?;

        if normalized == current.as_str() {
            self.out_println(format_permissions_report(normalized));
            return Ok(false);
        }

        let previous = current.as_str().to_string();
        self.lifecycle
            .set_permission_mode(permission_mode_from_label(normalized))?;
        self.out_println(format_permissions_switch_report(&previous, normalized));
        Ok(true)
    }

    /// `/account [name]` — report who pays, or switch to another configured
    /// account. Returns whether the session was rebuilt.
    fn set_billing_account(
        &mut self,
        account: Option<String>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let current = self.lifecycle.current_billing_account();

        let Some(account) = account else {
            self.out_println(format_account_report(
                &current.describe(),
                current.name(),
                &self.lifecycle.billing_accounts(),
            ));
            return Ok(false);
        };

        if current.name() == Some(account.trim()) {
            self.out_println(format_account_report(
                &current.describe(),
                current.name(),
                &self.lifecycle.billing_accounts(),
            ));
            return Ok(false);
        }

        let previous = current.describe();
        let switched = self.lifecycle.set_billing_account(&account)?;
        self.out_println(format_account_switch_report(
            &previous,
            &switched.describe(),
        ));
        Ok(true)
    }

    fn set_auth(&mut self, mode: Option<String>) -> Result<bool, Box<dyn std::error::Error>> {
        let current_str = self.lifecycle.current_auth_mode().as_str().to_string();

        let Some(mode) = mode else {
            self.out_println(format_auth_report(&current_str));
            return Ok(false);
        };

        let parsed = AuthMode::parse(&mode)?;

        if parsed.as_str() == current_str {
            self.out_println(format_auth_report(&current_str));
            return Ok(false);
        }

        let previous = current_str;
        self.lifecycle.set_auth(parsed)?;
        self.out_println(format_auth_switch_report(&previous, parsed.as_str()));
        Ok(true)
    }

    fn clear_session(&mut self, confirm: bool) -> Result<bool, Box<dyn std::error::Error>> {
        if !confirm {
            self.out_println(
                "clear: confirmation required; run /clear --confirm to start a fresh session.",
            );
            return Ok(false);
        }

        let previous_session = self.lifecycle.session_handle();
        let model = self.lifecycle.current_model();
        let permission_mode = self.lifecycle.current_permission_mode();
        let new_handle = self.lifecycle.reset_session()?;
        self.undone_tool_use_ids.clear();
        self.out_println(format!(
            "Session cleared\n  Mode             fresh session\n  Previous session {}\n  Resume previous  /resume {}\n  Preserved model  {}\n  Permission mode  {}\n  New session      {}\n  Session file     {}",
            previous_session.id,
            previous_session.id,
            model,
            permission_mode.as_str(),
            new_handle.id,
            new_handle.path.display(),
        ));
        Ok(true)
    }

    fn print_cost(&self) {
        let cumulative = self.lifecycle.usage_snapshot().cumulative_usage();
        self.out_println(format_cost_report(cumulative));
    }

    /// `/context [all]`: the context-window occupancy grid. `all` expands the
    /// per-source footer into one line per tool / agent type / file / skill.
    fn print_context(&self, action: Option<&str>) {
        let expand = match action.map(str::trim).filter(|arg| !arg.is_empty()) {
            None => false,
            Some("all") => true,
            Some(other) => {
                self.out_println(format!(
                    "Context\n  Usage            /context [all]\n  Unknown argument {other}"
                ));
                return;
            }
        };
        let usage = self.lifecycle.context_usage();
        let width = crossterm::terminal::size().map_or(80, |(cols, _)| cols as usize);
        let color = crate::render::ColorSupport::detect() != crate::render::ColorSupport::NoColor;
        self.out_println(format_context_report(&usage, width, expand, color));
    }

    /// Load a session by reference (id, path, or "latest") — the engine loads
    /// it and swaps it in. Pure data operation; callers report the result.
    fn load_session(
        &mut self,
        session_path: Option<String>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let Some(session_ref) = session_path else {
            let sessions = list_managed_sessions()?;
            if sessions.is_empty() {
                self.out_println("No sessions found.");
                return Ok(false);
            }
            let labels: Vec<String> = sessions
                .iter()
                .map(|s| format!("{} ({} msgs)", s.id, s.message_count))
                .collect();
            let selection = self.out_suspend(|| {
                Select::new()
                    .with_prompt("Select session to resume")
                    .items(&labels)
                    .default(0)
                    .interact_opt()
            })??;
            return match selection {
                Some(idx) => self.load_session(Some(sessions[idx].id.clone())),
                None => Ok(false),
            };
        };

        self.lifecycle.resume_session(&session_ref)?;
        self.undone_tool_use_ids.clear();
        Ok(true)
    }

    fn handle_config_set(
        &mut self,
        key: &str,
        value: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match key {
            "queue" | "messageQueue" => {
                let Some(on) = parse_on_off(value) else {
                    eprintln!("Usage: /config set queue on|off");
                    return Ok(());
                };
                if let Some(shared) = &self.shared_queue_mode {
                    use std::sync::atomic::Ordering;
                    let new_mode = if on {
                        input_queue::QueueMode::Queue
                    } else {
                        input_queue::QueueMode::Off
                    };
                    shared.store(new_mode.to_u8(), Ordering::Relaxed);
                    self.out_println(format!(
                        "{DIM}queue: {}{RESET}",
                        if on { "on" } else { "off" }
                    ));
                } else {
                    eprintln!("queue is only available in the interactive REPL");
                }
                Ok(())
            }
            // Persisted like any setting, and applied to the running session.
            "autoCompactEnabled" => {
                let is_enabled = match value.trim().to_ascii_lowercase().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => {
                        eprintln!("Error: setting requires true or false");
                        return Ok(());
                    }
                };
                match self.lifecycle.set_auto_compaction(is_enabled) {
                    Ok(()) => {
                        self.out_println(format!("{DIM}autoCompactEnabled = {is_enabled}{RESET}"));
                    }
                    Err(err) => eprintln!("Error: {err}"),
                }
                Ok(())
            }
            _ => {
                // Everything else routes through the single SSOT config writer
                // (`tools::set_config_setting`) so `/config set` persists to the
                // scope-appropriate settings file instead of a session-only,
                // divergent in-memory copy. `queue` above stays a
                // session toggle by design (no on-disk representation).
                match tools::set_config_setting(key, value) {
                    Ok(msg) => self.out_println(format!("{DIM}{msg}{RESET}")),
                    Err(err) => eprintln!("Error: {err}"),
                }
                Ok(())
            }
        }
    }

    fn open_in_editor(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let (editor, source) = ["VISUAL", "EDITOR"]
            .into_iter()
            .find_map(|key| {
                env::var(key)
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| (value, format!("${key}")))
            })
            .unwrap_or_else(|| ("vi".to_string(), "default".to_string()));
        // A literal executable path may contain spaces or Windows backslashes.
        // Otherwise accept quoted argv, without evaluating shell expressions.
        let parts = if Path::new(&editor).is_file() {
            vec![editor.clone()]
        } else {
            shell_words::split(&editor)?
        };
        let (program, args) = parts.split_first().ok_or("Editor command is empty")?;
        let status = std::process::Command::new(program)
            .args(args)
            .arg(path)
            .status()
            .map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("Failed to launch editor '{editor}': {error}"),
                )
            })?;
        if !status.success() {
            return Err(format!("Editor '{}' exited with {}", editor, status).into());
        }
        let mut msg = format!("Opened memory file at {}", path.display());
        if source == "default" {
            msg.push_str(
                "\n> To use a different editor, set the $EDITOR or $VISUAL environment variable.",
            );
        } else {
            let _ = std::fmt::Write::write_fmt(
                &mut msg,
                format_args!(
                    "\n> Using {}=\"{}\". To change editor, set $EDITOR or $VISUAL environment variable.",
                    source, editor
                ),
            );
        }
        Ok(msg)
    }

    fn edit_memory(&self) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        let project_context = ProjectContext::discover(&cwd, runtime::today_local())?;
        let files = &project_context.instruction_files;
        let target: PathBuf = if files.is_empty() {
            self.out_println(
                "No instruction files found. Creating AGENTS.md in the current directory.",
            );
            cwd.join("AGENTS.md")
        } else if files.len() == 1 {
            files[0].path.clone()
        } else {
            let labels: Vec<String> = files.iter().map(|f| f.path.display().to_string()).collect();
            let selection = self.out_suspend(|| {
                Select::new()
                    .with_prompt("Select memory file to edit")
                    .items(&labels)
                    .default(0)
                    .interact_opt()
            })??;
            match selection {
                Some(idx) => files[idx].path.clone(),
                None => return Ok(()),
            }
        };
        let msg = self.out_suspend(|| Self::open_in_editor(&target))??;
        self.out_println(msg);
        Ok(())
    }

    fn print_agents(
        args: Option<&str>,
        output_format: CliOutputFormat,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        match output_format {
            CliOutputFormat::Text => println!("{}", handle_agents_slash_command(args, &cwd)?),
            CliOutputFormat::Json => println!(
                "{}",
                serde_json::to_string_pretty(&handle_agents_slash_command_json(args, &cwd)?)?
            ),
        }
        Ok(())
    }

    fn print_mcp(
        args: Option<&str>,
        output_format: CliOutputFormat,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // `scode mcp serve` starts a stdio MCP server exposing scode's built-in
        // tools. All other `mcp` subcommands fall through to the existing
        // configured-server reporter (`list`, `status`, ...).
        if matches!(args.map(str::trim), Some("serve")) {
            return run_mcp_serve();
        }
        let cwd = env::current_dir()?;
        // Include plugin-provided MCP servers so `scode mcp` matches what the
        // runtime actually wires up. Plugin discovery may fail (e.g. malformed
        // installed.json) — degrade to runtime-only view instead of erroring,
        // matching the contract of the underlying handlers.
        let plugin_load_outcome = plugin_load_outcome_for_cwd(&cwd).ok();
        match output_format {
            CliOutputFormat::Text => println!(
                "{}",
                handle_mcp_slash_command_with_plugins(args, &cwd, plugin_load_outcome.as_ref())?
            ),
            CliOutputFormat::Json => {
                let value = handle_mcp_slash_command_json_with_plugins(
                    args,
                    &cwd,
                    plugin_load_outcome.as_ref(),
                )?;
                // Propagate ok:false → non-zero exit so automation callers
                // can rely on exit code instead of inspecting the envelope.
                let is_error = value.get("ok").and_then(serde_json::Value::as_bool) == Some(false);
                println!("{}", serde_json::to_string_pretty(&value)?);
                if is_error {
                    std::process::exit(1);
                }
            }
        }
        Ok(())
    }

    fn print_skills(
        args: Option<&str>,
        output_format: CliOutputFormat,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        let plugin_load_outcome = plugin_load_outcome_for_cwd(&cwd)?;
        print_skills_for_outcome(args, output_format, &cwd, Some(&plugin_load_outcome))
    }

    fn print_skills_with_plugins(
        &self,
        args: Option<&str>,
        output_format: CliOutputFormat,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        let outcome = self.lifecycle.plugin_load_outcome();
        print_skills_for_outcome(args, output_format, &cwd, Some(&outcome))
    }

    fn print_plugins(
        action: Option<&str>,
        target: Option<&str>,
        output_format: CliOutputFormat,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        let loader = ConfigLoader::default_for(&cwd);
        let runtime_config = loader.load()?;
        let mut manager = build_plugin_manager(&cwd, &loader, &runtime_config);
        let result = handle_plugins_slash_command(action, target, &mut manager, &cwd)?;
        match output_format {
            CliOutputFormat::Text => println!("{}", result.message),
            CliOutputFormat::Json => {
                // For list-style actions, emit a structured `plugins` array
                // alongside the rendered text so scripts/CI can consume the
                // data without re-parsing the text payload.
                let action_name = action.unwrap_or("list");
                let plugins_array = matches!(action_name, "list").then(|| {
                    manager
                        .list_installed_plugins()
                        .ok()
                        .map_or_default(|plugins| {
                            plugins
                                .iter()
                                .map(|plugin| {
                                    let mut entry = serde_json::Map::new();
                                    entry.insert(
                                        "id".to_string(),
                                        Value::String(plugin.metadata.id.clone()),
                                    );
                                    entry.insert(
                                        "name".to_string(),
                                        Value::String(plugin.metadata.name.clone()),
                                    );
                                    if let Some(display_name) = &plugin.metadata.display_name {
                                        entry.insert(
                                            "display_name".to_string(),
                                            Value::String(display_name.clone()),
                                        );
                                    }
                                    entry.insert(
                                        "version".to_string(),
                                        Value::String(plugin.metadata.version.clone()),
                                    );
                                    entry.insert(
                                        "description".to_string(),
                                        Value::String(plugin.metadata.description.clone()),
                                    );
                                    entry.insert(
                                        "kind".to_string(),
                                        Value::String(plugin.metadata.kind.to_string()),
                                    );
                                    entry.insert(
                                        "source".to_string(),
                                        Value::String(plugin.metadata.source.clone()),
                                    );
                                    entry
                                        .insert("enabled".to_string(), Value::Bool(plugin.enabled));
                                    if let Some(root) = &plugin.metadata.root {
                                        entry.insert(
                                            "root".to_string(),
                                            Value::String(root.display().to_string()),
                                        );
                                    }
                                    Value::Object(entry)
                                })
                                .collect::<Vec<_>>()
                        })
                });
                let mut envelope = json!({
                    "kind": "plugin",
                    "action": action_name,
                    "target": target,
                    "message": result.message,
                    "reload_runtime": result.reload_runtime,
                });
                if let Some(array) = plugins_array {
                    envelope["plugins"] = Value::Array(array);
                }
                println!("{}", serde_json::to_string_pretty(&envelope)?);
            }
        }
        Ok(())
    }

    fn handle_undo(&mut self) {
        let session = self.lifecycle.session_snapshot();
        let messages = session.messages();
        match crate::cli::undo::find_last_undoable_edit(messages, &self.undone_tool_use_ids) {
            None => {
                self.out_println(
                    "Nothing to undo in this session. /undo only restores edit_file and write_file results recorded in the live session."
                );
            }
            Some(edit) => match crate::cli::undo::apply_undo(&edit) {
                Ok(message) => {
                    self.undone_tool_use_ids.insert(edit.tool_use_id.clone());
                    self.out_println(message);
                }
                Err(error) => {
                    eprintln!("undo failed for {}: {error}", edit.file_path);
                }
            },
        }
    }

    fn print_version(output_format: CliOutputFormat) {
        let _ = crate::print_version(output_format);
    }

    fn export_session(
        &self,
        requested_path: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let session = self.lifecycle.session_snapshot();
        let export_path = resolve_export_path(requested_path, &session)?;
        fs::write(&export_path, render_export_text(&session))?;
        self.out_println(format!(
            "Export\n  Result           wrote transcript\n  File             {}\n  Messages         {}",
            export_path.display(),
            session.messages().len(),
        ));
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn handle_session_command(
        &mut self,
        action: Option<&str>,
        target: Option<&str>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        match action {
            None | Some("list") => {
                // On a TTY, present a fuzzy picker that switches on Enter and
                // is silent on Esc. In async (iocraft) mode the render loop
                // owns the TTY, so a dialoguer widget on this thread would
                // fight it and corrupt the terminal — issue #577. Fall back
                // to the plain list + `/session switch <id>` hint there.
                if !self.is_async_mode() && io::stdin().is_terminal() && io::stdout().is_terminal()
                {
                    let sessions = list_managed_sessions()?;
                    if sessions.is_empty() {
                        self.out_println(render_session_list(&self.lifecycle.session_handle().id)?);
                        return Ok(false);
                    }
                    let default_idx = sessions
                        .iter()
                        .position(|session| session.id == self.lifecycle.session_handle().id)
                        .unwrap_or(0);
                    let items: Vec<String> = sessions
                        .iter()
                        .map(|session| {
                            format_session_picker_entry(
                                session,
                                &self.lifecycle.session_handle().id,
                            )
                        })
                        .collect();
                    let selection = self.out_suspend(|| {
                        FuzzySelect::new()
                            .with_prompt("Select a session (type to filter, Esc to cancel)")
                            .items(&items)
                            .default(default_idx)
                            .interact_opt()
                    })??;
                    let Some(idx) = selection else {
                        return Ok(false);
                    };
                    let target = sessions[idx].id.clone();
                    if target == self.lifecycle.session_handle().id {
                        self.out_println(format!("Session unchanged (already active: {target})."));
                        return Ok(false);
                    }
                    return self.handle_session_command(Some("switch"), Some(&target));
                }
                self.out_println(render_session_list(&self.lifecycle.session_handle().id)?);
                if self.is_async_mode() {
                    self.out_println("Use `/session switch <session-id>` to switch to a session.");
                }
                Ok(false)
            }
            Some("switch") => {
                let Some(target) = target else {
                    self.out_println("Usage: /session switch <session-id>");
                    return Ok(false);
                };
                let (handle, message_count) = self.lifecycle.resume_session(target)?;
                self.undone_tool_use_ids.clear();
                self.out_println(format!(
                    "Session switched\n  Active session   {}\n  File             {}\n  Messages         {}",
                    handle.id,
                    handle.path.display(),
                    message_count,
                ));
                Ok(true)
            }
            Some("fork") => {
                let parent_session_id = self.lifecycle.session_handle().id;
                let (handle, message_count, branch_name) =
                    self.lifecycle.fork_session(target.map(ToOwned::to_owned))?;
                self.undone_tool_use_ids.clear();
                self.out_println(format!(
                    "Session forked\n  Parent session   {}\n  Active session   {}\n  Branch           {}\n  File             {}\n  Messages         {}",
                    parent_session_id,
                    handle.id,
                    branch_name.as_deref().unwrap_or("(unnamed)"),
                    handle.path.display(),
                    message_count,
                ));
                Ok(true)
            }
            Some("delete") => {
                let Some(target) = target else {
                    self.out_println("Usage: /session delete <session-id> [--force]");
                    return Ok(false);
                };
                let handle = resolve_session_reference(target)?;
                if handle.id == self.lifecycle.session_handle().id {
                    self.out_println(format!(
                        "delete: refusing to delete the active session '{}'.\nSwitch to another session first with /session switch <session-id>.",
                        handle.id
                    ));
                    return Ok(false);
                }
                if self.is_async_mode() {
                    // The REPL's render loop owns the TTY; a blocking
                    // `read_line` prompt on this thread deadlocks with it —
                    // see issue #577. Require `--force` instead.
                    self.out_println(format!(
                        "delete: interactive confirmation is not available in the REPL.\nRun `/session delete {} --force` to skip confirmation.",
                        handle.id
                    ));
                    return Ok(false);
                }
                if !self.out_suspend(|| confirm_session_deletion(&handle.id))? {
                    self.out_println("delete: cancelled.");
                    return Ok(false);
                }
                delete_managed_session(&handle.path)?;
                self.out_println(format!(
                    "Session deleted\n  Deleted session  {}\n  File             {}",
                    handle.id,
                    handle.path.display(),
                ));
                Ok(false)
            }
            Some("delete-force") => {
                let Some(target) = target else {
                    self.out_println("Usage: /session delete <session-id> [--force]");
                    return Ok(false);
                };
                let handle = resolve_session_reference(target)?;
                if handle.id == self.lifecycle.session_handle().id {
                    self.out_println(format!(
                        "delete: refusing to delete the active session '{}'.\nSwitch to another session first with /session switch <session-id>.",
                        handle.id
                    ));
                    return Ok(false);
                }
                delete_managed_session(&handle.path)?;
                self.out_println(format!(
                    "Session deleted\n  Deleted session  {}\n  File             {}",
                    handle.id,
                    handle.path.display(),
                ));
                Ok(false)
            }
            Some(other) => {
                self.out_println(format!(
                    "Unknown /session action '{other}'. Use /session list, /session switch <session-id>, /session fork [branch-name], or /session delete <session-id> [--force]."
                ));
                Ok(false)
            }
        }
    }

    fn handle_plugins_command(
        &mut self,
        action: Option<&str>,
        target: Option<&str>,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let cwd = env::current_dir()?;
        let loader = ConfigLoader::default_for(&cwd);
        let runtime_config = loader.load()?;
        let mut manager = build_plugin_manager(&cwd, &loader, &runtime_config);
        let result = handle_plugins_slash_command(action, target, &mut manager, &cwd)?;
        self.out_println(&result.message);
        if result.reload_runtime {
            self.reload_runtime_features()?;
        }
        Ok(false)
    }

    fn reload_runtime_features(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.lifecycle.reload_features().map_err(Into::into)
    }

    fn compact(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        match self.lifecycle.run_compaction() {
            Ok(outcome) => {
                self.out_println(format_lifecycle_compaction(&outcome));
                if self.is_repl && self.iocraft_output.is_none() {
                    if let Some(status) = self.resume_status_line() {
                        self.out_println(status.to_string());
                    }
                }
            }
            Err(error) => {
                if let Some(report) = self.lifecycle.session_snapshot().last_compaction_report {
                    self.out_println(commands::reports::format_compaction_report(&report));
                }
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn run_bughunter(&self, scope: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        self.out_println(format_bughunter_report(scope));
        Ok(())
    }

    fn run_ultraplan(&self, task: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        self.out_println(format_ultraplan_report(task));
        Ok(())
    }

    fn run_teleport(&self, target: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let Some(target) = target.map(str::trim).filter(|value| !value.is_empty()) else {
            self.out_println("Usage: /teleport <symbol-or-path>");
            return Ok(());
        };

        self.out_println(render_teleport_report(target)?);
        Ok(())
    }

    fn run_debug_tool_call(&self, args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        validate_no_args("/debug-tool-call", args)?;
        let session = self.lifecycle.session_snapshot();
        self.out_println(render_last_tool_debug_report(&session)?);
        Ok(())
    }

    fn run_commit(&mut self, args: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        validate_no_args("/commit", args)?;
        let status = git_output(&["status", "--short", "--branch"])?;
        let summary = parse_git_workspace_summary(Some(&status));
        let branch = parse_git_status_branch(Some(&status));
        if summary.is_clean() {
            self.out_println(format_commit_skipped_report());
            return Ok(());
        }

        self.out_println(format_commit_preflight_report(branch.as_deref(), summary));
        Ok(())
    }

    fn run_pr(&self, context: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        let branch =
            resolve_git_branch_for(&env::current_dir()?).unwrap_or_else(|| "unknown".to_string());
        self.out_println(format_pr_report(&branch, context));
        Ok(())
    }

    fn run_issue(&self, context: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
        self.out_println(format_issue_report(context));
        Ok(())
    }
}

/// The footer's workspace position: `repo ⎇ branch`.
fn workspace_position() -> Option<String> {
    env::current_dir()
        .ok()
        .and_then(|cwd| resolve_git_position_for(&cwd))
}

fn print_skills_for_outcome(
    args: Option<&str>,
    output_format: CliOutputFormat,
    cwd: &Path,
    plugin_load_outcome: Option<&PluginLoadOutcome>,
) -> Result<(), Box<dyn std::error::Error>> {
    match output_format {
        CliOutputFormat::Text => println!(
            "{}",
            handle_skills_slash_command_with_plugins(args, cwd, plugin_load_outcome)?
        ),
        CliOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&handle_skills_slash_command_json_with_plugins(
                args,
                cwd,
                plugin_load_outcome,
            )?)?
        ),
    }
    Ok(())
}

fn run_init(output_format: CliOutputFormat) -> Result<(), Box<dyn std::error::Error>> {
    let cwd = env::current_dir()?;
    let report = initialize_repo(&cwd)?;
    let message = report.render();
    match output_format {
        CliOutputFormat::Text => println!("{message}"),
        CliOutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&init_json_value(&report, &message))?
        ),
    }
    Ok(())
}

/// #142: emit first-class structured fields alongside the legacy `message`
/// string so consumers can detect per-artifact state without substring matching.
fn init_json_value(report: &crate::init::InitReport, message: &str) -> serde_json::Value {
    use crate::init::InitStatus;
    json!({
        "kind": "init",
        "project_path": report.project_root.display().to_string(),
        "created": report.artifacts_with_status(InitStatus::Created),
        "updated": report.artifacts_with_status(InitStatus::Updated),
        "skipped": report.artifacts_with_status(InitStatus::Skipped),
        "artifacts": report.artifact_json_entries(),
        "next_step": crate::init::InitReport::NEXT_STEP,
        "message": message,
    })
}

fn build_system_prompt() -> Result<SystemPrompt, Box<dyn std::error::Error>> {
    build_system_prompt_for(&env::current_dir()?)
}

/// Asks the person at the terminal; the request carries the current mode.
struct CliPermissionPrompter;

impl runtime::PermissionPrompter for CliPermissionPrompter {
    fn decide(
        &mut self,
        request: &runtime::PermissionRequest,
    ) -> runtime::PermissionPromptDecision {
        println!();
        println!(
            "{}",
            format_permission_prompt_box(
                &request.tool_name,
                &request.input,
                request.current_mode.as_str(),
                request.required_mode.as_str(),
                request.reason.as_deref(),
            )
        );

        if !io::stdin().is_terminal() {
            // Non-interactive fallback: read a line from stdin.
            print!("Approve this tool call? [y/N]: ");
            let _ = io::stdout().flush();
            let mut response = String::new();
            return match io::stdin().read_line(&mut response) {
                Ok(_) => {
                    let normalized = response.trim().to_ascii_lowercase();
                    if matches!(normalized.as_str(), "y" | "yes") {
                        runtime::PermissionPromptDecision::Allow
                    } else {
                        runtime::PermissionPromptDecision::Deny {
                            reason: format!(
                                "tool '{}' denied by user approval prompt",
                                request.tool_name
                            ),
                        }
                    }
                }
                Err(error) => runtime::PermissionPromptDecision::Deny {
                    reason: format!("permission approval failed: {error}"),
                },
            };
        }

        // Interactive one-shot approval: one scoped line read, not a second
        // terminal UI. "1"/allow-ish answers allow; anything else denies.
        println!("  [1] Allow once");
        println!("  [2] Deny");
        let deny = || runtime::PermissionPromptDecision::Deny {
            reason: format!(
                "tool '{}' denied by user approval prompt",
                request.tool_name
            ),
        };
        match prompt_choice_line("Approve this tool call? [1] Allow / [2] Deny: ") {
            Ok(answer) => {
                let a = answer.trim().to_ascii_lowercase();
                if matches!(a.as_str(), "1" | "y" | "yes" | "allow") {
                    runtime::PermissionPromptDecision::Allow
                } else {
                    deny()
                }
            }
            Err(error) => runtime::PermissionPromptDecision::Deny {
                reason: format!("permission approval failed: {error}"),
            },
        }
    }
}

/// Permission prompter that auto-denies all requests. Used in compact/pipe
/// mode where interactive prompts would corrupt the output stream.
struct AutoDenyPermissionPrompter;

impl runtime::PermissionPrompter for AutoDenyPermissionPrompter {
    fn decide(
        &mut self,
        request: &runtime::PermissionRequest,
    ) -> runtime::PermissionPromptDecision {
        runtime::PermissionPromptDecision::Deny {
            reason: format!(
                "tool '{}' auto-denied in non-interactive compact mode",
                request.tool_name
            ),
        }
    }
}

/// Slash commands that are registered in the spec list but not yet implemented
/// in this build. Used to filter both REPL completions and help output so the
/// discovery surface only shows commands that actually work (ROADMAP #39).
pub(crate) const STUB_COMMANDS: &[&str] = &[
    "login",
    "logout",
    "vim",
    "upgrade",
    "share",
    "feedback",
    "files",
    "fast",
    "exit",
    "summary",
    "desktop",
    "brief",
    "advisor",
    "stickers",
    "insights",
    "thinkback",
    "release-notes",
    "security-review",
    "keybindings",
    "privacy-settings",
    "plan",
    "review",
    "tasks",
    "theme",
    "voice",
    "usage",
    "rename",
    "copy",
    "hooks",
    "color",
    "branch",
    "rewind",
    "ide",
    "tag",
    "output-style",
    "add-dir",
    // Spec entries with no parse arm — produce circular "Did you mean" error
    // without this guard. Adding here routes them to the proper unsupported
    // message and excludes them from REPL completions / help.
    // NOTE: do NOT add "stats", "tokens", "cache" — they are implemented.
    "allowed-tools",
    "bookmarks",
    "workspace",
    "reasoning",
    "budget",
    "rate-limit",
    "changelog",
    "diagnostics",
    "metrics",
    "tool-details",
    "focus",
    "unfocus",
    "pin",
    "unpin",
    "language",
    "profile",
    "max-tokens",
    "temperature",
    "system-prompt",
    "notifications",
    "telemetry",
    "env",
    "project",
    "terminal-setup",
    "api-key",
    "reset",
    "stop",
    "retry",
    "paste",
    "screenshot",
    "image",
    "search",
    "listen",
    "speak",
    "format",
    "test",
    "lint",
    "build",
    "run",
    "git",
    "stash",
    "blame",
    "log",
    "cron",
    "team",
    "benchmark",
    "migrate",
    "templates",
    "explain",
    "refactor",
    "docs",
    "fix",
    "perf",
    "chat",
    "web",
    "map",
    "symbols",
    "references",
    "definition",
    "hover",
    "autofix",
    "multi",
    "macro",
    "alias",
    "parallel",
    "subagent",
    "agent",
];

#[cfg(test)]
mod wait_notice_tests {
    use super::*;

    /// A turn that finishes normally must print nothing. The notice exists for
    /// the pathological case; if it spoke on every run it would be noise, and
    /// noise is what people learn to ignore.
    #[test]
    fn says_nothing_when_the_turn_finishes_promptly() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        {
            let sink = Arc::clone(&lines);
            let described = Arc::new(Mutex::new(false));
            let flag = Arc::clone(&described);
            let _notice = WaitNotice::start_lazily(
                move || {
                    *flag.lock().expect("flag") = true;
                    "example.test".to_string()
                },
                Duration::from_secs(2),
                Duration::from_secs(2),
                move |line| sink.lock().expect("sink").push(line),
            );
            thread::sleep(Duration::from_millis(20));
            assert!(
                !*described.lock().expect("flag"),
                "a fast turn must not pay for describing an upstream it never names"
            );
        }
        assert!(
            lines.lock().expect("sink").is_empty(),
            "a fast turn should be silent, got: {:?}",
            lines.lock().expect("sink")
        );
    }

    /// A turn that keeps running must keep saying so, and must name what it is
    /// waiting on — "still running" without a target leaves the reader exactly
    /// as stuck as silence does.
    ///
    /// Uses channel-based synchronization instead of sleep to avoid flaky
    /// timing on loaded CI runners.
    #[test]
    fn keeps_reporting_while_the_turn_runs_then_stops_on_drop() {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let calls = Arc::new(Mutex::new(0usize));
        {
            let counter = Arc::clone(&calls);
            let _notice = WaitNotice::start_lazily(
                move || {
                    *counter.lock().expect("counter") += 1;
                    "example.test".to_string()
                },
                Duration::from_millis(20),
                Duration::from_millis(20),
                move |line| {
                    tx.send(line).ok();
                },
            );

            // Wait for at least 2 lines deterministically via channel recv.
            let line1 = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("should receive first notice line");
            let line2 = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("should receive second notice line");

            assert!(
                line1.contains("example.test"),
                "should name the target, got: {line1}",
            );
            assert!(
                line2.contains("example.test"),
                "should name the target, got: {line2}",
            );
        }
        // The guard's Drop joins the thread, so nothing can arrive after this.

        assert_eq!(
            *calls.lock().expect("counter"),
            1,
            "the upstream should be described once and reused, not re-resolved per line"
        );

        // After drop, the sender is gone and the thread is joined.
        // Verify no more lines arrive.
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "dropping the guard must stop the thread, not just detach it"
        );
    }
}

#[cfg(test)]
mod auth_mode_tests {
    use super::*;
    use engine_host::config::resolve_model_switch_auth_mode;
    use std::collections::BTreeMap;

    fn connection(base_url: &str) -> engine_core::ProviderConnectionConfig {
        engine_core::ProviderConnectionConfig {
            base_url: base_url.to_string(),
            api_key: Some("test-key".to_string()),
            api_key_env: None,
            token: None,
            token_env: None,
            auth_file: None,
        }
    }

    fn model_entry(
        alias: &str,
        mode: &str,
        provider: &str,
        wire_model: &str,
        api_format: &str,
    ) -> engine_core::ModelConfigEntry {
        let mut providers = BTreeMap::new();
        providers.insert(
            mode.to_string(),
            engine_core::ModelProviderMapping {
                provider: provider.to_string(),
                model: wire_model.to_string(),
                api: Some(api_format.to_string()),
            },
        );

        engine_core::ModelConfigEntry {
            alias: alias.to_string(),
            name: alias.to_string(),
            input: vec!["text".to_string()],
            providers,
            ..Default::default()
        }
    }

    fn mixed_auth_config() -> engine_core::SudoCodeConfig {
        let mut auth_modes = BTreeMap::new();
        auth_modes.insert(
            "proxy".to_string(),
            BTreeMap::from([(
                "sudorouter".to_string(),
                connection("https://hk.sudorouter.ai/v1"),
            )]),
        );
        auth_modes.insert(
            "api-key".to_string(),
            BTreeMap::from([(
                "deepseek-anthropic".to_string(),
                connection("https://api.deepseek.com/anthropic"),
            )]),
        );

        let mut models = BTreeMap::new();
        models.insert(
            "minimax-m2.5".to_string(),
            model_entry(
                "MiniMax-M2.5",
                "proxy",
                "sudorouter",
                "MiniMax-M2.5",
                "openai-completions",
            ),
        );
        models.insert(
            "deepseek-anthropic/deepseek-v4-flash".to_string(),
            model_entry(
                "deepseek-anthropic/deepseek-v4-flash",
                "api-key",
                "deepseek-anthropic",
                "deepseek-v4-flash",
                "anthropic-messages",
            ),
        );

        engine_core::SudoCodeConfig {
            auth_modes,
            models,
            ..Default::default()
        }
    }

    #[test]
    fn configured_api_key_model_wins_over_stale_proxy_auth_mode() {
        let config = mixed_auth_config();

        let mode = resolve_model_switch_auth_mode(
            "deepseek-anthropic/deepseek-v4-flash",
            Some(AuthMode::Proxy),
            &config,
        )
        .expect("configured api-key model should resolve");

        assert_eq!(mode, AuthMode::ApiKey);
    }

    #[test]
    fn model_switch_keeps_explicit_mode_when_target_supports_it() {
        let config = mixed_auth_config();

        let mode = resolve_model_switch_auth_mode(
            "deepseek-anthropic/deepseek-v4-flash",
            Some(AuthMode::ApiKey),
            &config,
        )
        .expect("deepseek should support api-key auth");

        assert_eq!(mode, AuthMode::ApiKey);
    }

    #[test]
    fn model_switch_falls_back_to_explicit_mode_for_unknown_proxy_model() {
        let config = mixed_auth_config();

        let mode = resolve_model_switch_auth_mode(
            "unconfigured-proxy-model",
            Some(AuthMode::Proxy),
            &config,
        )
        .expect("explicit proxy auth should allow passthrough models");

        assert_eq!(mode, AuthMode::Proxy);
    }

    #[test]
    fn pending_question_consumes_next_iocraft_question_answer() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let pending = Arc::new(Mutex::new(Some(tx)));

        assert!(consume_pending_question_answer(
            &pending,
            "answer from ui".to_string()
        ));
        assert_eq!(
            rx.blocking_recv().expect("answer should be routed"),
            "answer from ui"
        );
        assert!(pending.lock().expect("pending lock").is_none());
    }

    #[test]
    fn absent_pending_question_rejects_unexpected_iocraft_question_answer() {
        let pending = Arc::new(Mutex::new(None));

        assert!(!consume_pending_question_answer(
            &pending,
            "normal prompt".to_string()
        ));
    }
}
