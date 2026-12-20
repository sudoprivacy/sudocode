use std::cell::RefCell;
use std::io;
use std::process::{Command, Stdio};
use std::time::Duration;

use command_group::CommandGroup;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::process::Command as TokioCommand;

use crate::hooks::HookAbortSignal;
use crate::lane_events::{LaneEvent, ShipMergeMethod, ShipProvenance};
use crate::sandbox::{
    build_linux_sandbox_command, resolve_sandbox_status_for_request, FilesystemIsolationMode,
    SandboxConfig, SandboxStatus,
};
use crate::workspace_root::current_workspace_root;
use crate::ConfigLoader;

mod capture;
use capture::spawn_captured_shell;

/// Keep shell lifetime under the engine's cancellation and process-tree control.
#[must_use]
pub fn shell_process_group<T>(
    mut group: command_group::builder::CommandGroupBuilder<'_, T>,
) -> command_group::builder::CommandGroupBuilder<'_, T> {
    // A Windows Job Object controls lifetime but does not isolate console signals.
    // Let the parent's handler cancel the engine before killing its shell tree.
    #[cfg(windows)]
    group.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
    group.kill_on_drop(true);
    group
}

/// Default foreground subprocess timeout for tool-backed command execution.
///
/// Tool schemas still allow callers to provide a larger or smaller per-call
/// timeout; this default prevents unbounded foreground commands from pinning a
/// turn indefinitely when the model omits that field.
pub const DEFAULT_TOOL_SUBPROCESS_TIMEOUT_MS: u64 = 120_000;

/// Progress report emitted during streaming bash execution.
pub struct BashProgress<'a> {
    /// Latest output chunk (may contain multiple lines).
    pub output: &'a str,
    /// Cumulative line count so far.
    pub total_lines: usize,
    /// Cumulative byte count so far.
    pub total_bytes: usize,
}

/// Callback invoked periodically during bash command execution.
pub type BashProgressCallback = Box<dyn Fn(BashProgress<'_>) + Send>;

thread_local! {
    static BASH_PROGRESS_CALLBACK: RefCell<Option<BashProgressCallback>> = const { RefCell::new(None) };
}

/// Store a progress callback in thread-local storage.
///
/// The next call to [`execute_bash_with_abort`] on this thread will
/// consume (take) the callback and use it for streaming output.
pub fn set_bash_progress_callback(cb: BashProgressCallback) {
    BASH_PROGRESS_CALLBACK.with(|cell| {
        *cell.borrow_mut() = Some(cb);
    });
}

/// Remove any progress callback from thread-local storage without
/// invoking it. Safe to call even when no callback is set.
pub fn clear_bash_progress_callback() {
    BASH_PROGRESS_CALLBACK.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

/// Input schema for the built-in bash execution tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BashCommandInput {
    pub command: String,
    pub timeout: Option<u64>,
    pub description: Option<String>,
    #[serde(rename = "run_in_background")]
    pub run_in_background: Option<bool>,
    #[serde(rename = "dangerouslyDisableSandbox")]
    pub dangerously_disable_sandbox: Option<bool>,
    #[serde(rename = "namespaceRestrictions")]
    pub namespace_restrictions: Option<bool>,
    #[serde(rename = "isolateNetwork")]
    pub isolate_network: Option<bool>,
    #[serde(rename = "filesystemMode")]
    pub filesystem_mode: Option<FilesystemIsolationMode>,
    #[serde(rename = "allowedMounts")]
    pub allowed_mounts: Option<Vec<String>>,
}

/// What happened to a shell command that did not simply succeed.
///
/// The one vocabulary behind the model-facing `returnCodeInterpretation` and
/// every place that shows it: producers build a variant, consumers read one,
/// and only [`ShellStatus::wire`] spells the strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellStatus {
    /// Ran and exited with this non-zero code.
    Exit(i32),
    /// Ended by a signal (Unix), in the OS's own words.
    Signal(String),
    /// The script could not be parsed, so nothing in it ran.
    ParseError,
    /// Killed after exceeding its timeout.
    Timeout,
    /// Cancelled by the user.
    Interrupted,
    /// Refused before it ran, for this reason.
    Blocked(String),
}

impl ShellStatus {
    /// The value models, transcripts and task readers see.
    #[must_use]
    pub fn wire(&self) -> String {
        match self {
            Self::Exit(code) => format!("exit_code:{code}"),
            Self::Signal(description) => description.clone(),
            Self::ParseError => "parse_error".to_owned(),
            Self::Timeout => "timeout".to_owned(),
            Self::Interrupted => "interrupted".to_owned(),
            Self::Blocked(reason) => format!("preflight_blocked:{reason}"),
        }
    }

    /// Read a value written by [`ShellStatus::wire`].
    #[must_use]
    pub fn from_wire(value: &str) -> Self {
        if let Some(code) = value
            .strip_prefix("exit_code:")
            .and_then(|code| code.parse().ok())
        {
            return Self::Exit(code);
        }
        if let Some(reason) = value.strip_prefix("preflight_blocked:") {
            return Self::Blocked(reason.to_owned());
        }
        match value {
            "parse_error" => Self::ParseError,
            "timeout" => Self::Timeout,
            "interrupted" => Self::Interrupted,
            other => Self::Signal(other.to_owned()),
        }
    }

    /// The same, for people.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Exit(code) => format!("exit {code}"),
            Self::Signal(description) => description.clone(),
            Self::ParseError => "parse error".to_owned(),
            Self::Timeout => "timeout".to_owned(),
            Self::Interrupted => "interrupted".to_owned(),
            Self::Blocked(reason) => format!("blocked: {}", reason.replace('_', " ")),
        }
    }
}

impl Serialize for ShellStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.wire())
    }
}

impl<'de> Deserialize<'de> for ShellStatus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self::from_wire(&value))
    }
}

/// Output returned from a bash tool invocation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BashCommandOutput {
    pub stdout: String,
    /// Actual process exit code; absent for background, interrupted or signaled runs.
    #[serde(default)]
    pub exit_code: Option<i32>,
    /// Compact model results omit empty stderr.
    #[serde(default)]
    pub stderr: String,
    #[serde(rename = "rawOutputPath")]
    pub raw_output_path: Option<String>,
    /// Compact model results only emit this flag when true.
    #[serde(default)]
    pub interrupted: bool,
    #[serde(rename = "isImage")]
    pub is_image: Option<bool>,
    #[serde(rename = "backgroundTaskId")]
    pub background_task_id: Option<String>,
    #[serde(rename = "backgroundedByUser")]
    pub backgrounded_by_user: Option<bool>,
    #[serde(rename = "assistantAutoBackgrounded")]
    pub assistant_auto_backgrounded: Option<bool>,
    #[serde(rename = "dangerouslyDisableSandbox")]
    pub dangerously_disable_sandbox: Option<bool>,
    #[serde(rename = "returnCodeInterpretation")]
    pub return_code_interpretation: Option<ShellStatus>,
    #[serde(rename = "noOutputExpected")]
    pub no_output_expected: Option<bool>,
    #[serde(rename = "structuredContent")]
    pub structured_content: Option<Vec<serde_json::Value>>,
    #[serde(rename = "sandboxStatus")]
    pub sandbox_status: Option<SandboxStatus>,
    /// Some output bytes were valid neither as UTF-8 nor in the console's code
    /// page, and were replaced.
    #[serde(rename = "lossyOutput", default)]
    pub lossy_output: bool,
}

impl BashCommandOutput {
    /// Project a completed native process, including a Windows console-control
    /// exit that can race the parent's cancellation notification.
    #[must_use]
    pub fn completed(status: std::process::ExitStatus, stdout: String, mut stderr: String) -> Self {
        let interrupted = native_control_exit(status);
        let return_code_interpretation = if interrupted {
            if !stderr.is_empty() && !stderr.ends_with('\n') {
                stderr.push('\n');
            }
            stderr.push_str("Command interrupted by user");
            Some(ShellStatus::Interrupted)
        } else {
            describe_exit_status(status)
        };
        let no_output_expected =
            Some(!interrupted && stdout.trim().is_empty() && stderr.trim().is_empty());
        Self {
            stdout,
            stderr,
            exit_code: status.code().filter(|_| !interrupted),
            raw_output_path: None,
            interrupted,
            is_image: None,
            background_task_id: None,
            backgrounded_by_user: None,
            assistant_auto_backgrounded: None,
            dangerously_disable_sandbox: None,
            return_code_interpretation,
            no_output_expected,
            structured_content: None,
            sandbox_status: None,
            lossy_output: false,
        }
    }

    /// Common background launch result for every supported terminal shell.
    #[must_use]
    pub fn background(id: String, output_path: String) -> Self {
        Self {
            stdout: String::new(),
            exit_code: None,
            stderr: String::new(),
            raw_output_path: Some(output_path),
            interrupted: false,
            is_image: None,
            background_task_id: Some(id),
            backgrounded_by_user: Some(false),
            assistant_auto_backgrounded: Some(false),
            dangerously_disable_sandbox: None,
            return_code_interpretation: None,
            no_output_expected: Some(false),
            structured_content: None,
            sandbox_status: None,
            lossy_output: false,
        }
    }

    /// A finished child, from the bytes it wrote: decoded, capped, and flagged
    /// when some of them could not be decoded.
    #[must_use]
    pub fn from_process(status: std::process::ExitStatus, stdout: &[u8], stderr: &[u8]) -> Self {
        let (stdout, stdout_lossy) = decoded_capped(stdout);
        let (stderr, stderr_lossy) = decoded_capped(stderr);
        let mut output = Self::completed(status, stdout, stderr);
        output.lossy_output = stdout_lossy || stderr_lossy;
        output
    }

    /// A command stopped before it finished ([`ShellStatus::Timeout`] or
    /// [`ShellStatus::Interrupted`]): what it wrote so far, with `message`
    /// saying why as the last line of stderr.
    #[must_use]
    pub fn stopped(status: ShellStatus, stdout: &[u8], stderr: &[u8], message: &str) -> Self {
        let (stdout, stdout_lossy) = decoded_capped(stdout);
        let (stderr, stderr_lossy) = decoded_capped(stderr);
        let mut stderr = stderr.trim_end().to_owned();
        if !stderr.is_empty() {
            stderr.push('\n');
        }
        stderr.push_str(message);
        Self {
            stdout,
            exit_code: None,
            stderr,
            raw_output_path: None,
            interrupted: true,
            is_image: None,
            background_task_id: None,
            backgrounded_by_user: None,
            assistant_auto_backgrounded: None,
            dangerously_disable_sandbox: None,
            return_code_interpretation: Some(status),
            no_output_expected: Some(false),
            structured_content: None,
            sandbox_status: None,
            lossy_output: stdout_lossy || stderr_lossy,
        }
    }

    /// A command refused before it ran.
    #[must_use]
    pub fn blocked(
        reason: &str,
        stderr: String,
        structured_content: Option<Vec<serde_json::Value>>,
    ) -> Self {
        Self {
            stdout: String::new(),
            exit_code: None,
            stderr,
            raw_output_path: None,
            interrupted: false,
            is_image: None,
            background_task_id: None,
            backgrounded_by_user: None,
            assistant_auto_backgrounded: None,
            dangerously_disable_sandbox: None,
            return_code_interpretation: Some(ShellStatus::Blocked(reason.to_owned())),
            no_output_expected: Some(false),
            structured_content,
            sandbox_status: None,
            lossy_output: false,
        }
    }

    /// PowerShell reports a script it could not parse as an ordinary failure,
    /// although nothing in it ran. The error names its category in a token no
    /// locale translates: `CategoryInfo : ParserError` in Windows PowerShell,
    /// a leading `ParserError:` in PowerShell 7's error view and in the
    /// parser's own report.
    #[must_use]
    pub fn with_powershell_parse_error(mut self) -> Self {
        let parse_error = matches!(self.return_code_interpretation, Some(ShellStatus::Exit(_)))
            && self.stderr.lines().any(|line| {
                line.trim_start().starts_with("ParserError:")
                    || (line.contains("CategoryInfo") && line.contains(": ParserError"))
            });
        if parse_error {
            self.return_code_interpretation = Some(ShellStatus::ParseError);
        }
        self
    }

    /// Model-facing projection, applied before transcript persistence and output offload.
    /// The full execution result remains available to internal callers via `Serialize`.
    #[must_use]
    pub fn model_output(&self) -> serde_json::Value {
        let mut value = serde_json::json!({ "stdout": self.stdout });
        let object = value.as_object_mut().expect("object literal");
        if let Some(code) = self.exit_code {
            object.insert("exit_code".into(), code.into());
        }
        if !self.stderr.is_empty() {
            object.insert("stderr".into(), self.stderr.clone().into());
        }
        if self.interrupted {
            object.insert("interrupted".into(), true.into());
        }
        // Preserve names consumed by renderers and task/output readers.
        if let Some(status) = &self.return_code_interpretation {
            object.insert("returnCodeInterpretation".into(), status.wire().into());
        }
        if self.lossy_output {
            object.insert("lossyOutput".into(), true.into());
        }
        for (key, text) in [
            ("backgroundTaskId", &self.background_task_id),
            ("rawOutputPath", &self.raw_output_path),
        ] {
            if let Some(text) = text.as_ref().filter(|text| !text.is_empty()) {
                object.insert(key.into(), text.clone().into());
            }
        }
        if self.background_task_id.is_some() && self.no_output_expected == Some(true) {
            object.insert("noOutputExpected".into(), true.into());
        }
        if let Some(content) = self.structured_content.as_ref().filter(|v| !v.is_empty()) {
            object.insert("structuredContent".into(), content.clone().into());
        }
        if self.is_image == Some(true) {
            object.insert("isImage".into(), true.into());
        }
        // On failure, explain unavailable isolation without routine capability flags.
        if self.return_code_interpretation.is_some() {
            if let Some(reason) = self
                .sandbox_status
                .as_ref()
                .and_then(|status| status.fallback_reason.as_ref())
                .filter(|reason| !reason.is_empty())
            {
                object.insert("sandboxWarning".into(), reason.clone().into());
            }
        }
        value
    }
}

#[cfg(windows)]
fn native_control_exit(status: std::process::ExitStatus) -> bool {
    // NTSTATUS 0xC000013A, not an ordinary shell exit code or a timeout.
    // https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-erref/596a1078-e883-4972-9bbc-49e60bebca55
    const STATUS_CONTROL_C_EXIT: i32 = -1_073_741_510;
    status.code() == Some(STATUS_CONTROL_C_EXIT)
}

#[cfg(not(windows))]
fn native_control_exit(_status: std::process::ExitStatus) -> bool {
    false
}

/// A child's output as text, capped at [`MAX_OUTPUT_BYTES_SAFETY`], and whether
/// decoding it lost anything.
fn decoded_capped(bytes: &[u8]) -> (String, bool) {
    let decoded = process_text::decode_process_output(bytes);
    (
        truncate_output(&decoded.text, MAX_OUTPUT_BYTES_SAFETY),
        decoded.lossy,
    )
}

fn describe_exit_status(status: std::process::ExitStatus) -> Option<ShellStatus> {
    if status.success() {
        None
    } else if let Some(code) = status.code() {
        Some(ShellStatus::Exit(code))
    } else {
        // `code() == None` means signal termination on Unix, not success.
        Some(ShellStatus::Signal(status.to_string()))
    }
}

/// Executes a shell command with the requested sandbox settings.
pub fn execute_bash(input: BashCommandInput) -> io::Result<BashCommandOutput> {
    execute_bash_with_abort(input, None)
}

/// Executes a shell command and cooperates with turn cancellation.
///
/// If a progress callback was previously stored via
/// [`set_bash_progress_callback`], it will be consumed and used for
/// streaming output during this invocation.
pub fn execute_bash_with_abort(
    input: BashCommandInput,
    abort_signal: Option<&HookAbortSignal>,
) -> io::Result<BashCommandOutput> {
    let on_progress = BASH_PROGRESS_CALLBACK.with(|cell| cell.borrow_mut().take());
    execute_bash_with_progress(input, abort_signal, on_progress)
}

/// Execute in a live session, retaining background output and its task lifecycle.
pub fn execute_bash_with_tasks(
    input: BashCommandInput,
    abort_signal: Option<&HookAbortSignal>,
    tasks: Option<&crate::background_tasks::BackgroundTasks>,
) -> io::Result<BashCommandOutput> {
    let on_progress = BASH_PROGRESS_CALLBACK.with(|cell| cell.borrow_mut().take());
    execute_bash_in_session(input, abort_signal, on_progress, tasks)
}

/// Executes a shell command with an optional streaming progress callback.
///
/// When `on_progress` is `Some`, stdout is read line-by-line and the
/// callback is invoked roughly every second with the latest output chunk.
/// When `None`, the original non-streaming code path is used.
pub fn execute_bash_with_progress(
    input: BashCommandInput,
    abort_signal: Option<&HookAbortSignal>,
    on_progress: Option<BashProgressCallback>,
) -> io::Result<BashCommandOutput> {
    execute_bash_in_session(input, abort_signal, on_progress, None)
}

fn execute_bash_in_session(
    input: BashCommandInput,
    abort_signal: Option<&HookAbortSignal>,
    on_progress: Option<BashProgressCallback>,
    tasks: Option<&crate::background_tasks::BackgroundTasks>,
) -> io::Result<BashCommandOutput> {
    // The session's workspace root, not the process cwd: concurrent turns of
    // sessions in different directories each spawn their shell in their own
    // root (see `crate::workspace_root`).
    let cwd = current_workspace_root()?;
    let sandbox_status = sandbox_status_for_input(&input, &cwd);

    if input.run_in_background.unwrap_or(false) {
        let (id, output_path) = launch_background_shell(&input, &cwd, &sandbox_status, tasks)?;

        let mut output = BashCommandOutput::background(id, output_path);
        output.dangerously_disable_sandbox = input.dangerously_disable_sandbox;
        output.sandbox_status = Some(sandbox_status);
        return Ok(output);
    }

    // Run the command's async implementation to completion, correct for ANY
    // ambient runtime flavor. The bespoke Handle-vs-Runtime split used to
    // `block_in_place` on the ambient handle — correct under ACP's multi-thread
    // runtime, but a PANIC under the co-host managed-agent's current-thread
    // runtime (`spawn_task`). `lib::rt::block_on_portable` is the SSOT that
    // handles all three contexts (see the nexus-vfs `lib::rt` module).
    if on_progress.is_some() {
        lib::rt::block_on_portable(execute_bash_streaming(
            input,
            sandbox_status,
            cwd,
            abort_signal.cloned(),
            on_progress,
        ))
    } else {
        lib::rt::block_on_portable(execute_bash_async(
            input,
            sandbox_status,
            cwd,
            abort_signal.cloned(),
        ))
    }
}

/// Detect git push to main and emit ship provenance event
fn detect_and_emit_ship_prepared(command: &str, cwd: &std::path::Path) {
    let trimmed = command.trim();
    // Simple detection: git push with main/master
    if trimmed.contains("git push") && (trimmed.contains("main") || trimmed.contains("master")) {
        // Emit ship.prepared event
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let provenance = ShipProvenance {
            source_branch: get_current_branch(cwd).unwrap_or_else(|| "unknown".to_string()),
            base_commit: get_head_commit(cwd).unwrap_or_default(),
            commit_count: 0, // Would need to calculate from range
            commit_range: "unknown..HEAD".to_string(),
            merge_method: ShipMergeMethod::DirectPush,
            actor: get_git_actor(cwd).unwrap_or_else(|| "unknown".to_string()),
            pr_number: None,
        };
        let _event = LaneEvent::ship_prepared(format!("{now}"), &provenance);
        // Log to stderr as interim routing before event stream integration
        eprintln!(
            "[ship.prepared] branch={} -> main, commits={}, actor={}",
            provenance.source_branch, provenance.commit_count, provenance.actor
        );
    }
}

fn get_current_branch(cwd: &std::path::Path) -> Option<String> {
    let output = Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if output.status.success() {
        Some(
            process_text::decode_process_output(&output.stdout)
                .text
                .trim()
                .to_string(),
        )
    } else {
        None
    }
}

fn get_head_commit(cwd: &std::path::Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()?;
    if output.status.success() {
        Some(
            process_text::decode_process_output(&output.stdout)
                .text
                .trim()
                .to_string(),
        )
    } else {
        None
    }
}

fn get_git_actor(cwd: &std::path::Path) -> Option<String> {
    let name = Command::new("git")
        .args(["config", "user.name"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            process_text::decode_process_output(&o.stdout)
                .text
                .trim()
                .to_string()
        })?;
    Some(name)
}

async fn execute_bash_async(
    input: BashCommandInput,
    sandbox_status: SandboxStatus,
    cwd: std::path::PathBuf,
    abort_signal: Option<HookAbortSignal>,
) -> io::Result<BashCommandOutput> {
    // Detect and emit ship provenance for git push operations
    detect_and_emit_ship_prepared(&input.command, &cwd);

    let command = prepare_tokio_command(&input.command, &cwd, &sandbox_status, true);
    let timeout_ms = input.timeout.unwrap_or(DEFAULT_TOOL_SUBPROCESS_TIMEOUT_MS);
    let (mut child, mut stdout_pipe, mut stderr_pipe) = spawn_captured_shell(command)?;
    let timeout_sleep = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(timeout_sleep);
    let abort_wait = async {
        if let Some(signal) = abort_signal {
            signal.cancelled().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(abort_wait);

    // Keep the group handle outside the output future so cancellation can kill
    // descendants as well as the shell, including on Windows (Job Object).
    let result = {
        let output = async {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let (_, _, status) = tokio::try_join!(
                stdout_pipe.read_to_end(&mut stdout),
                stderr_pipe.read_to_end(&mut stderr),
                child.wait(),
            )?;
            Ok::<_, io::Error>(std::process::Output {
                status,
                stdout,
                stderr,
            })
        };
        tokio::pin!(output);
        tokio::select! {
            biased;
            () = &mut abort_wait => Err(false),
            () = &mut timeout_sleep => Err(true),
            result = &mut output => Ok(result?),
        }
    };
    let output = match result {
        Ok(output) => output,
        Err(is_timeout) => {
            child.kill().await?;
            let message = if is_timeout {
                format!("Command exceeded timeout of {timeout_ms} ms")
            } else {
                String::from("Command interrupted by user")
            };
            return Ok(interrupted_bash_output(
                &message,
                if is_timeout {
                    ShellStatus::Timeout
                } else {
                    ShellStatus::Interrupted
                },
                input.dangerously_disable_sandbox,
                Some(sandbox_status),
            ));
        }
    };

    let mut result = BashCommandOutput::from_process(output.status, &output.stdout, &output.stderr);
    result.dangerously_disable_sandbox = input.dangerously_disable_sandbox;
    result.sandbox_status = Some(sandbox_status);
    Ok(result)
}

/// One line read off a child's stdout or stderr by [`pump_lines`].
enum StreamChunk {
    Stdout(process_text::DecodedText),
    Stderr(process_text::DecodedText),
}

/// Read `reader` line by line to EOF, forwarding each line as a [`StreamChunk`].
///
/// Lives in its own future so the `read_line` calls are never dropped mid-read
/// — see the comment at the call site in [`execute_bash_streaming`].
async fn pump_lines<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    wrap: fn(process_text::DecodedText) -> StreamChunk,
    tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
) {
    // Raw bytes, decoded per line: `read_line` stopped at the first line that
    // was not UTF-8 and dropped everything after it.
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if tx
                    .send(wrap(process_text::decode_process_output(&line)))
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

/// Collected output and counters for the two cancellation-safe pipe readers.
#[derive(Default)]
struct StreamingOutput {
    stdout: String,
    stderr: String,
    progress: String,
    lines: usize,
    bytes: usize,
    lossy: bool,
}

impl StreamingOutput {
    fn accumulate(&mut self, chunk: StreamChunk) {
        match chunk {
            StreamChunk::Stdout(decoded) => {
                self.lossy |= decoded.lossy;
                let text = decoded.text;
                self.bytes += text.len();
                self.lines += 1;
                self.stdout.push_str(&text);
                self.progress.push_str(&text);
            }
            StreamChunk::Stderr(decoded) => {
                self.lossy |= decoded.lossy;
                let text = decoded.text;
                self.bytes += text.len();
                self.stderr.push_str(&text);
            }
        }
    }
}

/// Streaming variant of [`execute_bash_async`].
///
/// Pipes stdout and stderr from the child process and reads them
/// line-by-line. When `on_progress` is `Some`, the callback is invoked
/// roughly every second with the latest stdout chunk. All output is
/// collected for the final [`BashCommandOutput`].
async fn execute_bash_streaming(
    input: BashCommandInput,
    sandbox_status: SandboxStatus,
    cwd: std::path::PathBuf,
    abort_signal: Option<HookAbortSignal>,
    on_progress: Option<BashProgressCallback>,
) -> io::Result<BashCommandOutput> {
    const PROGRESS_INTERVAL: Duration = Duration::from_secs(1);

    detect_and_emit_ship_prepared(&input.command, &cwd);

    let command = prepare_tokio_command(&input.command, &cwd, &sandbox_status, true);
    let timeout_ms = input.timeout.unwrap_or(DEFAULT_TOOL_SUBPROCESS_TIMEOUT_MS);
    let (mut child, stdout, stderr) = spawn_captured_shell(command)?;

    let mut stdout_reader = tokio::io::BufReader::new(stdout);
    let mut stderr_reader = tokio::io::BufReader::new(stderr);

    let mut output = StreamingOutput::default();
    let mut last_progress = tokio::time::Instant::now();

    let timeout_deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    let abort_wait = async {
        if let Some(signal) = &abort_signal {
            signal.cancelled().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(abort_wait);

    // The two readers run inside ONE pinned future that the `select!` below
    // borrows rather than owns, and they hand finished lines over a channel.
    //
    // They must not be `select!` branches themselves. `AsyncBufReadExt::read_line`
    // is not cancellation-safe, and a `select!` drops every branch future it
    // created as soon as any branch completes — so each time stderr resolved,
    // the in-flight stdout read was destroyed. On Unix that is survivable: the
    // reactor only reads on readiness, so unread bytes stay in the pipe. On
    // Windows `tokio::process` reads through the blocking pool, so bytes the
    // cancelled read had already pulled out of the pipe were simply lost — a
    // command like `printf 'hi'` returned exit 0 and *empty* stdout, silently,
    // every time. Borrowing a pinned future keeps the reads alive across
    // iterations; `UnboundedReceiver::recv` is cancellation-safe, so it is the
    // only thing the loop is allowed to race against the abort and timeout.
    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::unbounded_channel::<StreamChunk>();
    let readers = async {
        let tx = &chunk_tx;
        tokio::join!(
            pump_lines(&mut stdout_reader, StreamChunk::Stdout, tx),
            pump_lines(&mut stderr_reader, StreamChunk::Stderr, tx),
        );
    };
    tokio::pin!(readers);
    let mut readers_done = false;

    loop {
        if readers_done {
            // Both streams hit EOF; take whatever is still queued and stop.
            while let Ok(chunk) = chunk_rx.try_recv() {
                output.accumulate(chunk);
            }
            break;
        }

        tokio::select! {
            biased;
            () = &mut abort_wait => {
                child.kill().await?;
                return Ok(interrupted_bash_output(
                    "Command interrupted by user",
                    ShellStatus::Interrupted,
                    input.dangerously_disable_sandbox,
                    Some(sandbox_status),
                ));
            }
            () = tokio::time::sleep_until(timeout_deadline) => {
                child.kill().await?;
                return Ok(interrupted_bash_output(
                    &format!("Command exceeded timeout of {timeout_ms} ms"),
                    ShellStatus::Timeout,
                    input.dangerously_disable_sandbox,
                    Some(sandbox_status),
                ));
            }
            () = &mut readers => {
                readers_done = true;
            }
            Some(chunk) = chunk_rx.recv() => {
                output.accumulate(chunk);

                if let Some(ref cb) = on_progress {
                    if !output.progress.is_empty() && last_progress.elapsed() >= PROGRESS_INTERVAL {
                        cb(BashProgress {
                            output: &output.progress,
                            total_lines: output.lines,
                            total_bytes: output.bytes,
                        });
                        output.progress.clear();
                        last_progress = tokio::time::Instant::now();
                    }
                }
            }
        }
    }

    // Flush any remaining progress chunk
    if let Some(ref cb) = on_progress {
        if !output.progress.is_empty() {
            cb(BashProgress {
                output: &output.progress,
                total_lines: output.lines,
                total_bytes: output.bytes,
            });
        }
    }

    // Wait for the child to fully exit
    let status = child.wait().await?;

    let stdout = truncate_output(&output.stdout, MAX_OUTPUT_BYTES_SAFETY);
    let stderr = truncate_output(&output.stderr, MAX_OUTPUT_BYTES_SAFETY);
    let mut result = BashCommandOutput::completed(status, stdout, stderr);
    result.lossy_output = output.lossy;
    result.dangerously_disable_sandbox = input.dangerously_disable_sandbox;
    result.sandbox_status = Some(sandbox_status);
    Ok(result)
}

pub(crate) fn interrupted_bash_output(
    message: &str,
    status: ShellStatus,
    dangerously_disable_sandbox: Option<bool>,
    sandbox_status: Option<SandboxStatus>,
) -> BashCommandOutput {
    let mut output = BashCommandOutput::stopped(status, b"", b"", message);
    output.dangerously_disable_sandbox = dangerously_disable_sandbox;
    output.sandbox_status = sandbox_status;
    output
}

fn sandbox_status_for_input(input: &BashCommandInput, cwd: &std::path::Path) -> SandboxStatus {
    let config = ConfigLoader::default_for(cwd).load().map_or_else(
        |_| SandboxConfig::default(),
        |runtime_config| runtime_config.sandbox().clone(),
    );
    let request = config.resolve_request(
        input.dangerously_disable_sandbox.map(|disabled| !disabled),
        input.namespace_restrictions,
        input.isolate_network,
        input.filesystem_mode,
        input.allowed_mounts.clone(),
    );
    resolve_sandbox_status_for_request(&request, cwd)
}

/// Background shells write directly to one file: output cannot deadlock on a
/// full pipe and neither the registry nor the renderer retains an unbounded log.
fn launch_background_shell(
    input: &BashCommandInput,
    cwd: &std::path::Path,
    sandbox: &SandboxStatus,
    tasks: Option<&crate::background_tasks::BackgroundTasks>,
) -> io::Result<(String, String)> {
    launch_background_command(
        prepare_command(&input.command, cwd, sandbox, false),
        crate::subagent_completion::ShellKind::Bash,
        &input.command,
        input.description.as_deref().unwrap_or(&input.command),
        tasks,
    )
}

/// Build a sandbox-aware shell command for a caller that has no
/// `BashCommandInput` of its own (e.g. `Monitor`).
///
/// Exposed so background watches cannot drift from how every other command is
/// constructed: hardcoding a shell is how `bash -lc` ended up resolving to the
/// WSL stub on Windows instead of running anything.
#[must_use]
pub fn shell_command_in(cwd: &std::path::Path, command: &str) -> Command {
    let config = ConfigLoader::default_for(cwd).load().map_or_else(
        |_| SandboxConfig::default(),
        |runtime_config| runtime_config.sandbox().clone(),
    );
    let request = config.resolve_request(None, None, None, None, None);
    let sandbox = resolve_sandbox_status_for_request(&request, cwd);
    prepare_command(command, cwd, &sandbox, false)
}

/// Spawn any terminal command under one output and cancellation owner.
pub fn launch_background_command(
    mut command: Command,
    shell: crate::subagent_completion::ShellKind,
    command_text: &str,
    title: &str,
    tasks: Option<&crate::background_tasks::BackgroundTasks>,
) -> io::Result<(String, String)> {
    use crate::background_tasks::{BackgroundTask, BackgroundTaskKind};
    use std::fmt::Write as _;
    let tasks = tasks.cloned().unwrap_or_default();
    let directory = std::env::temp_dir().join("sudocode-background-shells");
    std::fs::create_dir_all(&directory)?;
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let mut nonce = String::with_capacity(random.len() * 2);
    for byte in random {
        write!(&mut nonce, "{byte:02x}").expect("write to string");
    }
    let path = directory.join(format!("{nonce}.log"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let output = options.open(&path)?;
    let reader = std::fs::File::open(&path)?;
    let stdout = Stdio::from(output.try_clone()?);
    let id = format!("shell-{nonce}");
    let journal = tasks
        .prepare_terminal(&id, shell)
        .map_err(io::Error::other)?;
    command
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::from(output));
    let child = shell_process_group(command.group()).spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) => {
            #[cfg(windows)]
            {
                // command-group may fail assigning a Job after spawning the child.
                // Retain the identity: an error here is not proof it never ran.
                if let Some(journal) = &journal {
                    let _ = journal.terminal_unconfirmed(&id);
                }
                let mut task =
                    BackgroundTask::new(id.clone(), BackgroundTaskKind::Terminal, title.into());
                task.status = crate::background_tasks::BackgroundTaskStatus::ExecutionUnconfirmed;
                task.activity = format!("Process ownership unconfirmed; do not rerun: {error}");
                task.command = Some(command_text.into());
                task.output_path = Some(path.to_string_lossy().into_owned());
                tasks.register(task, HookAbortSignal::default());
                return Ok((id, path.to_string_lossy().into_owned()));
            }
            #[cfg(not(windows))]
            {
                if let Some(journal) = &journal {
                    let _ = journal.terminal_not_started(&id);
                }
                return Err(error);
            }
        }
    };
    if let Some(journal) = &journal {
        if let Err(error) = journal.terminal_started(&id) {
            eprintln!("[task-completion] start persistence pending: {error}");
        }
    }
    let mut task = BackgroundTask::new(id.clone(), BackgroundTaskKind::Terminal, title.to_string());
    task.command = Some(command_text.to_string());
    task.output_path = Some(path.to_string_lossy().into_owned());
    let abort = HookAbortSignal::default();
    tasks.register(task, abort.clone());
    let process = BackgroundShell {
        child: Some(child),
        tasks,
        id: id.clone(),
        journal,
        shell,
    };
    let monitor = std::thread::Builder::new()
        .name(format!("background-{id}"))
        .spawn(move || process.monitor(reader, &abort));
    if let Err(error) = monitor {
        // The process already existed. Return its identity, never a retryable
        // spawn error that invites the model to execute the command twice.
        eprintln!("[task-completion] background monitor unavailable: {error}");
    }
    Ok((id, path.to_string_lossy().into_owned()))
}

struct BackgroundShell {
    child: Option<command_group::GroupChild>,
    tasks: crate::background_tasks::BackgroundTasks,
    id: String,
    journal: Option<std::sync::Arc<crate::subagent_completion::CompletionJournal>>,
    shell: crate::subagent_completion::ShellKind,
}

/// Read one bounded tail while keeping decoding aligned with the file offset.
fn read_background_output_tail(
    output: &mut std::fs::File,
    size: u64,
) -> io::Result<(String, bool)> {
    use crate::background_tasks::TASK_OUTPUT_TAIL_BYTES;
    use std::io::{Read, Seek, SeekFrom};

    let mut bytes = Vec::with_capacity(TASK_OUTPUT_TAIL_BYTES);
    let start = size.saturating_sub(TASK_OUTPUT_TAIL_BYTES as u64);
    output.seek(SeekFrom::Start(start))?;
    output
        .take(TASK_OUTPUT_TAIL_BYTES as u64)
        .read_to_end(&mut bytes)?;
    let decoded = if start > 0 {
        process_text::decode_process_output_tail(&bytes)
    } else {
        process_text::decode_process_output(&bytes)
    };
    Ok((decoded.text, start > 0))
}

impl BackgroundShell {
    fn monitor(mut self, mut output: std::fs::File, abort: &HookAbortSignal) {
        use crate::background_tasks::BackgroundTaskStatus;
        let mut last_size = 0;
        let mut final_output = String::new();
        let mut output_truncated = false;
        let mut kill_confirmed = false;
        loop {
            let cancelling = abort.is_aborted();
            let result = if cancelling {
                // Consume ownership so error cleanup cannot signal this group
                // again after the confirmation deadline (its PID may be reused).
                let mut child = self.child.take().expect("live child");
                terminate_background_group(&mut child).map(|(status, confirmed)| {
                    kill_confirmed = confirmed;
                    Some(status)
                })
            } else {
                self.child.as_mut().expect("live child").inner().try_wait()
            };
            let size = output.metadata().map_or(last_size, |m| m.len());
            if size != last_size {
                if let Ok((text, is_truncated)) = read_background_output_tail(&mut output, size) {
                    final_output = text;
                    output_truncated = is_truncated;
                    self.tasks.update(&self.id, |task| {
                        task.output.clone_from(&final_output);
                    });
                    last_size = size;
                }
            }
            match result {
                Ok(Some(status)) => {
                    self.child = None;
                    // The journal can publish completion synchronously. Make
                    // the observed exit visible before waking its consumers;
                    // this monitor still owns persistence retries afterward.
                    self.tasks.update(&self.id, |task| {
                        task.status = if cancelling && !kill_confirmed {
                            BackgroundTaskStatus::ExecutionUnconfirmed
                        } else if cancelling {
                            BackgroundTaskStatus::Cancelled
                        } else if status.success() {
                            BackgroundTaskStatus::Completed
                        } else {
                            BackgroundTaskStatus::Failed
                        };
                        task.exit_code = status.code();
                        task.activity = describe_exit_status(status)
                            .as_ref()
                            .map_or_default(ShellStatus::wire);
                    });
                    if let Some(journal) = &self.journal {
                        #[cfg(unix)]
                        let signal = {
                            use std::os::unix::process::ExitStatusExt;
                            status.signal()
                        };
                        #[cfg(not(unix))]
                        let signal = None;
                        let snapshot = crate::subagent_completion::TerminalSnapshot {
                            shell: self.shell,
                            scope: "command".into(),
                            exit_code: status.code(),
                            signal,
                            termination: if cancelling {
                                "cancelled"
                            } else if signal.is_some() {
                                "signal"
                            } else {
                                "exit"
                            }
                            .into(),
                            output_truncated,
                            output: final_output,
                        };
                        self.persist_terminal(journal, &snapshot, cancelling && !kill_confirmed);
                    }
                    return;
                }
                Err(error) => {
                    if let Some(journal) = &self.journal {
                        let _ = journal.terminal_unconfirmed(&self.id);
                    }
                    self.tasks.update(&self.id, |task| {
                        task.status = BackgroundTaskStatus::ExecutionUnconfirmed;
                        task.activity = error.to_string();
                    });
                    return;
                }
                // The exit and the output file have no event to wait on, so
                // look again after an interval. Stopping the task ends the
                // wait at once.
                Ok(None) => {
                    let _ = abort.wait_timeout(Duration::from_millis(200));
                }
            }
        }
    }

    fn persist_terminal(
        &self,
        journal: &crate::subagent_completion::CompletionJournal,
        snapshot: &crate::subagent_completion::TerminalSnapshot,
        unconfirmed: bool,
    ) {
        let mut backoff = 100;
        loop {
            let saved = if unconfirmed {
                journal.terminal_unconfirmed(&self.id)
            } else {
                journal.terminal_finished(&self.id, snapshot.clone())
            };
            if saved.is_ok() || journal.deleted() {
                break;
            }
            // The existing monitor retains exit evidence until the session
            // store accepts it, even with ACP disconnected.
            std::thread::sleep(Duration::from_millis(backoff));
            backoff = (backoff * 2).min(30_000);
        }
    }
}

impl Drop for BackgroundShell {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            if let Some(journal) = &self.journal {
                let _ = journal.terminal_unconfirmed(&self.id);
            }
            let _ = terminate_background_group(child);
            self.tasks.update(&self.id, |task| {
                if task.status.is_active() {
                    task.status =
                        crate::background_tasks::BackgroundTaskStatus::ExecutionUnconfirmed;
                    task.activity = "Background monitor stopped unexpectedly".into();
                }
            });
        }
    }
}

fn terminate_background_group(
    child: &mut command_group::GroupChild,
) -> io::Result<(std::process::ExitStatus, bool)> {
    // Signal only once. Neither a successful kill nor reaping the leader proves
    // the descendants have gone; orphan reaping can lag behind leader exit.
    let _ = child.kill();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut exit = None;
    loop {
        if exit.is_none() {
            exit = child.inner().try_wait()?;
        }
        if let Some(status) = exit {
            #[cfg(unix)]
            let group_gone = process_group_gone(child.id());
            #[cfg(windows)]
            let group_gone = child.group_is_empty()?;
            #[cfg(not(any(unix, windows)))]
            let group_gone = false;
            if group_gone {
                return Ok((status, true));
            }
            if std::time::Instant::now() >= deadline {
                return Ok((status, false));
            }
        } else if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Background process termination could not be confirmed",
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

// waitpid only reaps our children, not all group members. Cancellation needs
// an independent absence check; a failed probe is not a termination proof.
#[cfg(unix)]
fn process_group_gone(id: u32) -> bool {
    let Ok(id) = i32::try_from(id) else {
        return false;
    };
    matches!(
        nix::sys::signal::killpg(nix::unistd::Pid::from_raw(id), None),
        Err(nix::errno::Errno::ESRCH)
    )
}

fn prepare_command(
    command: &str,
    cwd: &std::path::Path,
    sandbox_status: &SandboxStatus,
    create_dirs: bool,
) -> Command {
    if create_dirs {
        prepare_sandbox_dirs(cwd);
    }

    if let Some(launcher) = build_linux_sandbox_command(command, cwd, sandbox_status) {
        let mut prepared = Command::new(launcher.program);
        prepared.args(launcher.args);
        prepared.current_dir(cwd);
        prepared.envs(launcher.env);
        return prepared;
    }

    let mut prepared = Command::new(posix_shell());
    prepared.arg("-lc").arg(command).current_dir(cwd);
    if sandbox_status.filesystem_active {
        prepared.env("HOME", cwd.join(".sandbox-home"));
        prepared.env("TMPDIR", cwd.join(".sandbox-tmp"));
    }
    prepared
}

fn prepare_tokio_command(
    command: &str,
    cwd: &std::path::Path,
    sandbox_status: &SandboxStatus,
    create_dirs: bool,
) -> TokioCommand {
    if create_dirs {
        prepare_sandbox_dirs(cwd);
    }

    let mut prepared =
        if let Some(launcher) = build_linux_sandbox_command(command, cwd, sandbox_status) {
            let mut cmd = TokioCommand::new(launcher.program);
            cmd.args(launcher.args);
            cmd.envs(launcher.env);
            cmd
        } else {
            let mut cmd = TokioCommand::new(posix_shell());
            cmd.arg("-lc").arg(command);
            if sandbox_status.filesystem_active {
                cmd.env("HOME", cwd.join(".sandbox-home"));
                cmd.env("TMPDIR", cwd.join(".sandbox-tmp"));
            }
            cmd
        };

    prepared.current_dir(cwd);
    prepared.stdin(Stdio::null());
    prepared
}

fn prepare_sandbox_dirs(cwd: &std::path::Path) {
    let _ = std::fs::create_dir_all(cwd.join(".sandbox-home"));
    let _ = std::fs::create_dir_all(cwd.join(".sandbox-tmp"));
}

/// The shell that shell commands and background commands run under: `sh`
/// from `PATH`, or on Windows, the `sh.exe` of the Git installation on `PATH`
/// when no `sh.exe` is (see [`git_for_windows_sh`]).
fn posix_shell() -> std::ffi::OsString {
    if cfg!(windows) {
        if let Some(shell) = git_for_windows_sh(std::env::var_os("PATH").as_deref()) {
            return shell.into_os_string();
        }
    }
    "sh".into()
}

/// Git for Windows usually puts only its `cmd` directory on `PATH`, which has
/// `git.exe` but no `sh.exe`, so `sh` alone fails with "program not found"
/// for every shell command. The installation ships its own `bin\sh.exe` in
/// the Git root, which is `cmd`'s parent (or `mingw64\bin`'s grandparent). It
/// keeps the working directory under `-lc` and puts Git's tools on `PATH`.
/// `None` when a `sh.exe` is on `PATH` already, or no Git root has one.
fn git_for_windows_sh(paths: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let dirs: Vec<_> = std::env::split_paths(paths?).collect();
    if dirs.iter().any(|dir| dir.join("sh.exe").is_file()) {
        return None;
    }
    dirs.iter()
        .filter(|dir| dir.join("git.exe").is_file())
        .flat_map(|dir| dir.ancestors().skip(1).take(2))
        .map(|root| root.join("bin").join("sh.exe"))
        .find(|shell| shell.is_file())
}

#[cfg(test)]
mod git_for_windows_sh_tests {
    use super::git_for_windows_sh;
    use std::path::{Path, PathBuf};

    fn layout(name: &str, files: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "sudocode-git-sh-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        for file in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, b"").expect("write");
        }
        root
    }

    fn path_of(root: &Path, dirs: &[&str]) -> std::ffi::OsString {
        std::env::join_paths(dirs.iter().map(|dir| root.join(dir))).expect("join paths")
    }

    #[test]
    fn the_sh_of_the_git_root_on_path_is_found_when_no_sh_is() {
        let root = layout(
            "found",
            &[
                "Git/cmd/git.exe",
                "Git/bin/sh.exe",
                "Mingw/mingw64/bin/git.exe",
                "Mingw/bin/sh.exe",
            ],
        );
        let shell = |dirs: &[&str]| git_for_windows_sh(Some(path_of(&root, dirs).as_os_str()));

        assert_eq!(
            shell(&["tools", "Git/cmd"]),
            Some(root.join("Git/bin/sh.exe"))
        );
        assert_eq!(
            shell(&["Mingw/mingw64/bin"]),
            Some(root.join("Mingw/bin/sh.exe"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_sh_already_on_path_or_a_git_without_one_leaves_plain_sh() {
        let root = layout(
            "none",
            &[
                "Git/cmd/git.exe",
                "Git/bin/sh.exe",
                "msys/usr/bin/sh.exe",
                "Bare/cmd/git.exe",
            ],
        );
        let shell = |dirs: &[&str]| git_for_windows_sh(Some(path_of(&root, dirs).as_os_str()));

        assert_eq!(
            shell(&["Git/cmd", "msys/usr/bin"]),
            None,
            "an sh on PATH runs as sh"
        );
        assert_eq!(shell(&["Bare/cmd"]), None, "a Git root without bin/sh.exe");
        assert_eq!(shell(&["nothing-here"]), None);
        assert_eq!(git_for_windows_sh(None), None);
        let _ = std::fs::remove_dir_all(&root);
    }
}

// `#[cfg(unix)]` because every test in this module exercises
// `execute_bash`, which spawns `sh -c "..."` (see line 338/364
// `Command::new("sh")`). On Windows `sh.exe` is not in PATH unless
// the developer has installed Git Bash; CI's `windows-latest`
// image does not. The production bash tool itself is therefore
// Unix-only by design — making it cross-platform would mean
// teaching `execute_bash` to detect platform and translate
// commands (or refuse on Windows with a clear diagnostic), which
// is a separate runtime-side product decision outside the scope of
// this PR. Tests covered: simple `printf 'hello'`, sandbox-disable
// path, stdin-redirect-to-null, abort-signal interrupt — all
// require sh.
#[cfg(all(test, unix))]
mod tests {
    use super::{
        execute_bash, execute_bash_with_abort, execute_bash_with_progress, BashCommandInput,
        BashProgressCallback, ShellStatus,
    };
    use crate::hooks::HookAbortSignal;
    use crate::sandbox::FilesystemIsolationMode;

    #[test]
    fn executes_simple_command() {
        let output = execute_bash(BashCommandInput {
            command: String::from("printf 'hello'"),
            timeout: Some(1_000),
            description: None,
            run_in_background: Some(false),
            dangerously_disable_sandbox: Some(false),
            namespace_restrictions: Some(false),
            isolate_network: Some(false),
            filesystem_mode: Some(FilesystemIsolationMode::WorkspaceOnly),
            allowed_mounts: None,
        })
        .expect("bash command should execute");

        assert_eq!(output.stdout, "hello");
        assert!(!output.interrupted);
        assert!(output.sandbox_status.is_some());
    }

    #[test]
    fn disables_sandbox_when_requested() {
        let output = execute_bash(BashCommandInput {
            command: String::from("printf 'hello'"),
            timeout: Some(1_000),
            description: None,
            run_in_background: Some(false),
            dangerously_disable_sandbox: Some(true),
            namespace_restrictions: None,
            isolate_network: None,
            filesystem_mode: None,
            allowed_mounts: None,
        })
        .expect("bash command should execute");

        assert!(!output.sandbox_status.expect("sandbox status").enabled);
    }

    #[test]
    fn abort_signal_interrupts_foreground_command() {
        let abort_signal = HookAbortSignal::new();
        abort_signal.abort();

        let output = execute_bash_with_abort(
            BashCommandInput {
                command: String::from("sleep 5"),
                timeout: Some(10_000),
                description: None,
                run_in_background: Some(false),
                dangerously_disable_sandbox: Some(false),
                namespace_restrictions: Some(false),
                isolate_network: Some(false),
                filesystem_mode: Some(FilesystemIsolationMode::WorkspaceOnly),
                allowed_mounts: None,
            },
            Some(&abort_signal),
        )
        .expect("bash command should return interrupted output");

        assert!(output.interrupted);
        assert_eq!(
            output.return_code_interpretation,
            Some(ShellStatus::Interrupted)
        );
    }

    #[test]
    fn prevents_stdin_hangs_by_redirecting_to_null() {
        let output = execute_bash(BashCommandInput {
            command: String::from("cat"),
            timeout: Some(2_000),
            description: None,
            run_in_background: Some(false),
            dangerously_disable_sandbox: Some(true),
            namespace_restrictions: None,
            isolate_network: None,
            filesystem_mode: None,
            allowed_mounts: None,
        })
        .expect("bash command should execute cleanly");

        assert!(
            !output.interrupted,
            "Command hung and was cut off by the timeout!"
        );
    }

    #[test]
    fn streaming_progress_callback_invoked() {
        use std::sync::{Arc, Mutex};

        let calls: Arc<Mutex<Vec<(String, usize, usize)>>> = Arc::new(Mutex::new(Vec::new()));
        let calls_clone = calls.clone();
        let on_progress: Option<BashProgressCallback> = Some(Box::new(move |progress| {
            calls_clone.lock().unwrap().push((
                progress.output.to_string(),
                progress.total_lines,
                progress.total_bytes,
            ));
        }));

        // Use a command that produces multiple lines with a small delay
        // so the 1-second progress interval fires at least once, plus
        // the final flush.
        let output = execute_bash_with_progress(
            BashCommandInput {
                command: String::from("for i in 1 2 3; do echo \"line $i\"; sleep 0.5; done"),
                timeout: Some(10_000),
                description: None,
                run_in_background: Some(false),
                dangerously_disable_sandbox: Some(true),
                namespace_restrictions: None,
                isolate_network: None,
                filesystem_mode: None,
                allowed_mounts: None,
            },
            None,
            on_progress,
        )
        .expect("streaming bash command should execute");

        assert!(!output.interrupted);
        assert!(output.stdout.contains("line 1"));
        assert!(output.stdout.contains("line 2"));
        assert!(output.stdout.contains("line 3"));

        let recorded = calls.lock().unwrap();
        // The callback must have been invoked at least once (the final
        // flush fires even if the interval never elapsed).
        assert!(
            !recorded.is_empty(),
            "progress callback should have been invoked at least once"
        );
        // The last call should report all 3 lines
        let last = recorded.last().unwrap();
        assert_eq!(last.1, 3, "total_lines should be 3 after all output");
    }

    #[test]
    fn streaming_without_callback_still_works() {
        let output = execute_bash_with_progress(
            BashCommandInput {
                command: String::from("printf 'streaming-none'"),
                timeout: Some(2_000),
                description: None,
                run_in_background: Some(false),
                dangerously_disable_sandbox: Some(true),
                namespace_restrictions: None,
                isolate_network: None,
                filesystem_mode: None,
                allowed_mounts: None,
            },
            None,
            None,
        )
        .expect("bash with no callback should still work");

        assert_eq!(output.stdout, "streaming-none");
        assert!(!output.interrupted);
    }
}

/// Baseline output byte budget used by the truncation tests below. The live
/// per-tool offload thresholds live in `conversation.rs`
/// (`offload_threshold_for`).
#[cfg(test)]
pub(crate) const MAX_OUTPUT_BYTES: usize = 16_384;

/// Hard safety cap for a single tool output buffered in memory before it
/// reaches the central offload (`conversation.rs`). Far above the offload
/// threshold, so normal oversized output flows through and gets offloaded to
/// disk; this only guards against pathological unbounded output (e.g. `yes`).
const MAX_OUTPUT_BYTES_SAFETY: usize = 10 * 1024 * 1024;

/// Truncate output to `max` bytes, appending a marker when trimmed.
pub(crate) fn truncate_output(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    // Find the last valid UTF-8 boundary at or before `max`
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = s[..end].to_string();
    let _ = std::fmt::Write::write_fmt(
        &mut truncated,
        format_args!("\n\n[output truncated — exceeded {max} bytes]"),
    );
    truncated
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    #[test]
    fn short_output_unchanged() {
        let s = "hello world";
        assert_eq!(truncate_output(s, MAX_OUTPUT_BYTES), s);
    }

    #[test]
    fn long_output_truncated() {
        let s = "x".repeat(20_000);
        let result = truncate_output(&s, MAX_OUTPUT_BYTES);
        assert!(result.len() < 20_000);
        assert!(result.ends_with("[output truncated — exceeded 16384 bytes]"));
    }

    #[test]
    fn exact_boundary_unchanged() {
        let s = "a".repeat(MAX_OUTPUT_BYTES);
        assert_eq!(truncate_output(&s, MAX_OUTPUT_BYTES), s);
    }

    #[test]
    fn one_over_boundary_truncated() {
        let s = "a".repeat(MAX_OUTPUT_BYTES + 1);
        let result = truncate_output(&s, MAX_OUTPUT_BYTES);
        assert!(result.contains("[output truncated"));
    }
}
