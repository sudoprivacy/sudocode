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
    let settings = serde_json::json!({
        "mcpServers": {
            "parity": {
                "command": python,
                "args": [
                    script.display().to_string(),
                    release.display().to_string(),
                    STDERR_MARKER,
                ],
            }
        }
    });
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod wakeups {
    use std::time::{Duration, Instant};

    use super::common::{self, expect_input_line_cleared, run_turn, TestEnv};

    /// Wake-ups per second an idle session may make. The few periodic checks
    /// that remain (peer status, session cleanup, conversation discovery) add
    /// up to single digits. One 80 ms timer alone exceeded this several times
    /// over: each tick also woke the reactor thread through a ladder of short
    /// sleeps.
    const IDLE_WAKEUPS_PER_SECOND: f64 = 25.0;

    const WINDOW: Duration = Duration::from_secs(3);

    /// How long startup work or a finished turn may take to drain.
    const SETTLE_BUDGET: Duration = Duration::from_secs(45);

    /// Times the process's threads have blocked and been scheduled again.
    #[cfg(target_os = "linux")]
    fn wakeups(pid: u32) -> u64 {
        std::fs::read_dir(format!("/proc/{pid}/task"))
            .expect("list scode threads")
            .filter_map(|task| {
                // A thread may exit between the listing and the read.
                std::fs::read_to_string(task.ok()?.path().join("status")).ok()
            })
            .map(|status| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                    .and_then(|count| count.trim().parse::<u64>().ok())
                    .expect("thread status reports its voluntary context switches")
            })
            .sum()
    }

    /// The task's context switches, from the accounting `top` reports as CSW.
    #[cfg(target_os = "macos")]
    fn wakeups(pid: u32) -> u64 {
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
print(info.count8)
"#;
        let output = std::process::Command::new(common::resolve_python())
            .args(["-c", READ_CONTEXT_SWITCHES, &pid.to_string()])
            .output()
            .expect("run the process accounting reader");
        assert!(
            output.status.success(),
            "process accounting failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("context switch count")
    }

    /// Wait for a window in which the process is quiet. Work that is finishing
    /// ends; a timer that keeps running makes every window fail.
    fn expect_quiet(pid: u32, context: &str) {
        let deadline = Instant::now() + SETTLE_BUDGET;
        let mut rates = Vec::new();
        while Instant::now() < deadline {
            let (before, started) = (wakeups(pid), Instant::now());
            std::thread::sleep(WINDOW);
            // A thread that exits takes its count with it on Linux.
            let woken = wakeups(pid).saturating_sub(before);
            #[allow(clippy::cast_precision_loss)]
            let rate = woken as f64 / started.elapsed().as_secs_f64();
            println!("IDLE_WAKEUPS context={context:?} per_second={rate:.1}");
            if rate < IDLE_WAKEUPS_PER_SECOND {
                return;
            }
            rates.push(format!("{rate:.1}"));
        }
        panic!(
            "{context}: the idle process kept waking; wake-ups per second in each \
             {WINDOW:?} window: {}. Budget: {IDLE_WAKEUPS_PER_SECOND}. Something polls \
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
        let pid = sess.process_id().expect("scode process id");
        expect_quiet(pid, "fresh prompt");

        let prompt = env.prompt("What is 2+2? Answer briefly.", "single_turn_text");
        run_turn(&mut sess, &prompt, super::turn_budget(&env), "one turn");
        expect_quiet(pid, "after a turn");

        // The sleeping loop still serves the keyboard.
        sess.send("still here").expect("type into the idle prompt");
        common::expect_input_line(
            &sess,
            "still here",
            env.timeout(),
            "typing after the idle windows",
        );
    }
}
