//! An idle prompt sleeps until something happens, and shows what arrives.
//!
//! The REPL runs on events: a key, output, a command from the engine, an
//! engine state change, captured stderr, or a deadline that something on
//! screen has set. With none pending, no timer runs, so the UI thread and the
//! background threads stay blocked. Two things can go wrong with that, and each
//! has a test here:
//!
//! * A timer is left running. It shows as a steady rate of context switches
//!   long before it is visible as CPU time.
//! * A source fails to wake the loop. What it delivered stays invisible until
//!   the next key press.
//!
//! ```bash
//! cargo test --test pty_idle_prompt                          # mock (CI)
//! SCODE_TEST_BACKEND=live cargo test --test pty_idle_prompt  # real API
//! ```

mod common;

use std::path::Path;
use std::time::Duration;

use common::{expect_input_line_cleared, run_turn, TestEnv, LIVE_TURN_BUDGET};

/// A stdio MCP server with one `echo` tool. Its stderr is the REPL's, as for
/// any such server, and it writes one line there when the release file appears.
const STDERR_SERVER_SCRIPT: &str = r"import json, os, sys, threading, time

release, marker = sys.argv[1], sys.argv[2]

def report_when_released():
    while not os.path.exists(release):
        time.sleep(0.05)
    print(marker, file=sys.stderr, flush=True)

threading.Thread(target=report_when_released, daemon=True).start()

def reply(request, key, value):
    message = {'jsonrpc': '2.0', 'id': request['id'], key: value}
    sys.stdout.buffer.write(json.dumps(message).encode() + b'\n')
    sys.stdout.buffer.flush()

while True:
    line = sys.stdin.buffer.readline()
    if not line:
        break
    request = json.loads(line.decode())
    if 'id' not in request:
        continue
    method = request.get('method')
    if method == 'initialize':
        reply(request, 'result', {
            'protocolVersion': request['params']['protocolVersion'],
            'capabilities': {'tools': {}},
            'serverInfo': {'name': 'idle-stderr', 'version': '0.1.0'},
        })
    elif method == 'tools/list':
        reply(request, 'result', {'tools': [{
            'name': 'echo',
            'description': 'Echoes the provided text back as echo:<text>',
            'inputSchema': {
                'type': 'object',
                'properties': {'text': {'type': 'string'}},
                'required': ['text'],
            },
        }]})
    elif method == 'tools/call':
        text = (request['params'].get('arguments') or {}).get('text', '')
        reply(request, 'result', {
            'content': [{'type': 'text', 'text': f'echo:{text}'}],
            'isError': False,
        })
    else:
        reply(request, 'error', {'code': -32601, 'message': f'unknown method: {method}'})
";

const STDERR_MARKER: &str = "IDLE-STDERR-ARRIVED";

fn turn_budget(env: &TestEnv) -> Duration {
    if env.is_live() {
        LIVE_TURN_BUDGET
    } else {
        env.timeout()
    }
}

/// Register the server as `parity`, so its tool is `mcp__parity__echo`.
fn configure_stderr_server(workspace_root: &Path, release: &Path) {
    configure_stderr_servers(workspace_root, release, &["parity"]);
}

/// Register one copy of the server under each name.
fn configure_stderr_servers(workspace_root: &Path, release: &Path, names: &[&str]) {
    let script = workspace_root.join("idle-stderr-server.py");
    std::fs::write(&script, STDERR_SERVER_SCRIPT).expect("write the MCP server script");
    let output = std::process::Command::new(common::resolve_python())
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .expect("resolve the fixture Python");
    assert!(output.status.success(), "{output:?}");
    let python = String::from_utf8(output.stdout)
        .expect("Python path")
        .trim()
        .to_string();
    let settings_dir = workspace_root.join(".nexus").join("sudocode");
    std::fs::create_dir_all(&settings_dir).expect("create the project config directory");
    let server = serde_json::json!({
        "command": python,
        "args": [
            script.display().to_string(),
            release.display().to_string(),
            STDERR_MARKER,
        ],
    });
    let servers: serde_json::Map<String, serde_json::Value> = names
        .iter()
        .map(|name| ((*name).to_string(), server.clone()))
        .collect();
    let settings = serde_json::json!({ "mcpServers": servers });
    std::fs::write(
        settings_dir.join("settings.json"),
        serde_json::to_string_pretty(&settings).expect("settings JSON"),
    )
    .expect("write the project settings");
}

/// A child process writes to stderr while nobody types and no turn runs. The
/// line reaches the screen by itself: its arrival wakes the sleeping loop.
#[test]
fn child_stderr_shows_while_the_prompt_is_idle() {
    let env = TestEnv::new("idle-stderr");
    let release = env.workspace_root().join("release-stderr");
    configure_stderr_server(env.workspace_root(), &release);

    let mut sess = env.spawn_with_env(
        &["--permission-mode", "danger-full-access"],
        &[("SUDOCODE_ENABLE_MCP", "1")],
    );
    expect_input_line_cleared(&sess, env.timeout(), "REPL input ready");

    // The turn starts the server; it stays up, holding the REPL's stderr.
    let prompt = env.prompt(
        "Use the parity echo MCP tool to echo the text 'hello from mcp parity', \
         then tell me exactly what it returned.",
        "mcp_tool_roundtrip",
    );
    run_turn(
        &mut sess,
        &prompt,
        turn_budget(&env),
        "turn that starts the MCP server",
    );
    let before = sess.render(common::screen_contents);
    assert!(
        !before.contains(STDERR_MARKER),
        "the server wrote before it was released: {before}"
    );

    std::fs::write(&release, "release").expect("release the server's stderr line");
    common::expect_screen(
        &sess,
        |screen| screen.contains(STDERR_MARKER),
        env.timeout(),
        "stderr captured while the prompt was idle, with no key pressed",
    );
}

mod wakeups {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::common::{self, expect_input_line_cleared, run_turn, TestEnv};

    /// Wake-ups per second an idle session may make. The few periodic checks
    /// that remain (peer status, session cleanup, conversation discovery) add
    /// up to single digits. One 80 ms timer alone exceeded this several times
    /// over: each tick also woke the reactor thread through a ladder of short
    /// sleeps.
    const IDLE_WAKEUPS_PER_SECOND: f64 = 25.0;

    /// Wake-ups per second while a background shell runs and nobody types.
    /// Its footer icon redraws every 400 ms, and each redraw also wakes the
    /// reactor thread a few times. Its monitor thread looks for the exit and
    /// for new output every 200 ms. Together they measure about 20 on Linux
    /// and 35 on macOS. An idle prompt with one 80 ms timer measured about 100
    /// on Linux and 165 on macOS.
    ///
    /// The Windows count includes the times a busy machine preempts a thread,
    /// so it rises with load. The quietest window of a run measured 74 to 86
    /// without added load and up to 136 with 16 of 20 CPUs kept busy. With the
    /// footer icon redrawing every 80 ms, no window measured below 208.
    const RUNNING_TASK_WAKEUPS_PER_SECOND: f64 = if cfg!(windows) { 170.0 } else { 100.0 };

    const WINDOW: Duration = Duration::from_secs(3);

    /// How long startup work or a finished turn may take to drain.
    const SETTLE_BUDGET: Duration = Duration::from_secs(45);

    /// The scode process behind a session's terminal.
    struct Agent {
        /// The process the terminal started, which is a shell. A Unix shell
        /// becomes scode. A Windows shell stays, and scode is its descendant.
        terminal_pid: u32,
        executable: PathBuf,
    }

    impl Agent {
        fn of(sess: &pty_expect::PtySession, env: &TestEnv) -> Self {
            Self {
                terminal_pid: sess.process_id().expect("scode process id"),
                executable: env.binary_path(),
            }
        }

        /// The context switches each thread has made since it started, by
        /// thread id. Every host compiles all three readers and runs its own.
        fn switches(&self) -> HashMap<u64, u64> {
            if cfg!(target_os = "linux") {
                linux_switches(self.terminal_pid)
            } else if cfg!(target_os = "macos") {
                macos_switches(self.terminal_pid)
            } else {
                windows_switches(self)
            }
        }
    }

    /// Times each thread has blocked and been scheduled again.
    fn linux_switches(pid: u32) -> HashMap<u64, u64> {
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .expect("list scode threads")
            .filter_map(|task| {
                let task = task.ok()?;
                let thread = task.file_name().to_str()?.parse().ok()?;
                // A thread may exit between the listing and the read.
                let status = std::fs::read_to_string(task.path().join("status")).ok()?;
                let switches = status
                    .lines()
                    .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                    .and_then(|count| count.trim().parse().ok())
                    .expect("thread status reports its voluntary context switches");
                Some((thread, switches))
            })
            .collect()
    }

    /// The task's context switches, from the accounting `top` reports as CSW.
    /// The task keeps the switches of its threads that have exited, so this
    /// is one total, reported as thread 0.
    fn macos_switches(pid: u32) -> HashMap<u64, u64> {
        // `struct proc_taskinfo`: six 64-bit sizes and times, then twelve
        // 32-bit counters, of which the ninth is `pti_csw`. `4` is
        // `PROC_PIDTASKINFO`.
        const READ_CONTEXT_SWITCHES: &str = r#"
import ctypes, sys
class TaskInfo(ctypes.Structure):
    _fields_ = [(f"wide{i}", ctypes.c_uint64) for i in range(6)] + [
        (f"count{i}", ctypes.c_int32) for i in range(12)]
info = TaskInfo()
size = ctypes.CDLL("/usr/lib/libproc.dylib").proc_pidinfo(
    int(sys.argv[1]), 4, ctypes.c_uint64(0), ctypes.byref(info), ctypes.sizeof(info))
assert size == ctypes.sizeof(info), size
print(0, info.count8)
"#;
        let mut reader = Command::new(common::resolve_python());
        reader.args(["-c", READ_CONTEXT_SWITCHES, &pid.to_string()]);
        thread_totals(reader)
    }

    /// Every context switch of each thread, from the system's performance
    /// data. One reading starts PowerShell and takes a few seconds.
    fn windows_switches(agent: &Agent) -> HashMap<u64, u64> {
        let system = std::env::var_os("SystemRoot").expect("Windows sets SystemRoot");
        let mut reader =
            Command::new(Path::new(&system).join("System32/WindowsPowerShell/v1.0/powershell.exe"));
        reader
            .args(["-NoLogo", "-NoProfile", "-NonInteractive"])
            .args(["-ExecutionPolicy", "Bypass", "-File"])
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/idle_context_switches.ps1"),
            )
            .args(["-TerminalProcessId", &agent.terminal_pid.to_string()])
            .arg("-Executable")
            .arg(&agent.executable);
        thread_totals(reader)
    }

    /// Run a reader that prints, on a line for each thread, the thread's id
    /// and its total.
    fn thread_totals(mut reader: Command) -> HashMap<u64, u64> {
        let output = reader.output().expect("run the context switch reader");
        assert!(
            output.status.success(),
            "the context switch reader failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let (thread, total) = line
                    .trim()
                    .split_once(' ')
                    .expect("a thread id and its total");
                (
                    thread.parse().expect("thread id"),
                    total.parse().expect("context switch total"),
                )
            })
            .collect()
    }

    /// The context switches made between two readings. A thread that exits
    /// takes its total with it, so a sum over the process can fall and hide
    /// what the other threads did. Compared one by one, a thread that started
    /// inside the window counts in full and one that left it does not count.
    fn switches_between(before: &HashMap<u64, u64>, after: &HashMap<u64, u64>) -> u64 {
        after
            .iter()
            .map(|(thread, total)| total.saturating_sub(before.get(thread).copied().unwrap_or(0)))
            .sum()
    }

    /// Wait for a window in which the process is quiet. Work that is finishing
    /// ends; a timer that keeps running makes every window fail.
    fn expect_quiet(agent: &Agent, budget: f64, context: &str) {
        let deadline = Instant::now() + SETTLE_BUDGET;
        let mut rates = Vec::new();
        while Instant::now() < deadline {
            // Each clock reading follows a reading of the counters, so a slow
            // reader lengthens the window and leaves the rate as it is.
            let (before, started) = (agent.switches(), Instant::now());
            std::thread::sleep(WINDOW);
            let woken = switches_between(&before, &agent.switches());
            #[allow(clippy::cast_precision_loss)]
            let rate = woken as f64 / started.elapsed().as_secs_f64();
            println!("IDLE_WAKEUPS context={context:?} per_second={rate:.1}");
            if rate < budget {
                return;
            }
            rates.push(format!("{rate:.1}"));
        }
        panic!(
            "{context}: the idle process kept waking; wake-ups per second in each \
             {WINDOW:?} window: {}. Budget: {budget}. Something polls \
             on a timer instead of sleeping until an event or a deadline.",
            rates.join(", ")
        );
    }

    /// A prompt nobody is typing at stays asleep, both before the first turn
    /// and after one has finished and its timed chrome has expired.
    #[test]
    fn idle_prompt_runs_no_timer() {
        let env = TestEnv::new("idle-wakeups");
        let mut sess = env.spawn(&["--permission-mode", "read-only"]);
        expect_input_line_cleared(&sess, env.timeout(), "REPL input ready");
        let agent = Agent::of(&sess, &env);
        expect_quiet(&agent, IDLE_WAKEUPS_PER_SECOND, "fresh prompt");

        let prompt = env.prompt("What is 2+2? Answer briefly.", "single_turn_text");
        run_turn(&mut sess, &prompt, super::turn_budget(&env), "one turn");
        expect_quiet(&agent, IDLE_WAKEUPS_PER_SECOND, "after a turn");

        // The sleeping loop still serves the keyboard.
        sess.send("still here").expect("type into the idle prompt");
        common::expect_input_line(
            &sess,
            "still here",
            env.timeout(),
            "typing after the idle windows",
        );
    }
    /// MCP servers that are running and silent cost the idle prompt nothing:
    /// the REPL waits on their pipes and does not poll them.
    #[test]
    fn idle_prompt_with_mcp_servers_runs_no_timer() {
        let env = TestEnv::new("idle-wakeups-mcp");
        let release = env.workspace_root().join("release-stderr");
        super::configure_stderr_servers(
            env.workspace_root(),
            &release,
            &["parity", "second", "third"],
        );

        let mut sess = env.spawn_with_env(
            &["--permission-mode", "danger-full-access"],
            &[("SUDOCODE_ENABLE_MCP", "1")],
        );
        expect_input_line_cleared(&sess, env.timeout(), "REPL input ready");
        let agent = Agent::of(&sess, &env);

        let prompt = env.prompt(
            "Use the parity echo MCP tool to echo the text 'hello from mcp parity', \
             then tell me exactly what it returned.",
            "mcp_tool_roundtrip",
        );
        run_turn(
            &mut sess,
            &prompt,
            super::turn_budget(&env),
            "turn that starts the MCP servers",
        );
        expect_quiet(
            &agent,
            IDLE_WAKEUPS_PER_SECOND,
            "after a turn, with three MCP servers running",
        );

        // Each server answers the release, so all three were running.
        std::fs::write(&release, "release").expect("release the servers' stderr lines");
        common::expect_screen(
            &sess,
            |screen| screen.matches(super::STDERR_MARKER).count() >= 3,
            env.timeout(),
            "a stderr line from each of the three MCP servers",
        );
    }

    /// Lets the background shell end when the test does, however it ends.
    struct Release(std::path::PathBuf);

    impl Drop for Release {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "release");
        }
    }

    /// A running background shell brings back no fast timer, and the prompt is
    /// as quiet as before once the shell has finished.
    #[test]
    fn background_shell_runs_no_fast_timer_and_leaves_none_behind() {
        let env = TestEnv::new("idle-wakeups-background");
        let release = Release(env.workspace_root().join("release-shell"));
        let call = serde_json::json!([{
            "id": "quiet",
            "name": "Bash",
            "input": {
                "command": "while [ ! -f release-shell ]; do sleep 0.2; done",
                "description": "Quiet fixture",
                "run_in_background": true,
            },
        }]);
        let prompt = if env.is_mock() {
            env.tool_batch_prompt(&call)
        } else {
            format!(
                "Issue this Bash tool call once, exactly as given, then reply briefly and \
                 finish the turn. Do not wait for the task and do not poll it: {call}"
            )
        };

        let mut sess = env.spawn(&["--permission-mode", "danger-full-access"]);
        expect_input_line_cleared(&sess, env.timeout(), "REPL input ready");
        let agent = Agent::of(&sess, &env);

        // The task's footer icon animates, so the screen never settles and
        // `run_turn` cannot be used here.
        sess.send(&prompt).expect("type the prompt");
        let end = &prompt[prompt.len() - 12..];
        common::expect_screen(
            &sess,
            |screen| common::screen_contains(screen, end),
            env.timeout(),
            "the whole prompt typed",
        );
        let launch = common::turn_status_marker(&sess);
        sess.send("\r").expect("submit the prompt");
        common::expect_turn_complete_after(
            &sess,
            &launch,
            super::turn_budget(&env),
            "the turn that starts the background shell",
        );
        let running = |screen: &str| screen.contains("1 terminal");
        common::expect_screen(&sess, running, env.timeout(), "the footer counts the shell");
        expect_quiet(
            &agent,
            RUNNING_TASK_WAKEUPS_PER_SECOND,
            "one background shell running",
        );
        assert!(
            running(&sess.render(common::screen_contents)),
            "the shell ended before its window was measured"
        );

        // The finished shell reports to the model, which runs one more turn.
        let finished = common::turn_status_marker(&sess);
        drop(release);
        common::expect_turn_complete_after(
            &sess,
            &finished,
            common::LIVE_TURN_BUDGET,
            "the turn that reports the finished shell",
        );
        expect_quiet(
            &agent,
            IDLE_WAKEUPS_PER_SECOND,
            "after the background shell finished",
        );
    }
}
