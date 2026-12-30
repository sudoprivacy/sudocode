#![cfg(feature = "mailbox")]

//! Cohost workflows through the real engine, kernel filesystem and model mount.
//!
//! Scripted HTTP responses drive file tools, delegation, runtime restoration and
//! task followups. The same scenarios run through the CLI PTY harness.
//! `cohost_live_llm` exercises the corresponding funded-provider workflows.

#[path = "../../engine-host/tests/common/mod.rs"]
mod common;
mod managed_harness;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use common::{
    agent_workspace, make_desc, mount_agent_world, provision_stream_transcript, send_prompt,
    user_ctx, wait_for_agent_reply,
};
use kernel::core::agents::host_cleanup::HostCleanupOutcome;
use kernel::core::agents::registry::AgentDescriptor;
use kernel::kernel::Kernel;
use managed_harness::spawn_managed_agent;
use runtime::mailbox::{InboxConvention, Mailbox, MailboxScope};
use runtime::spawn_task::AgentState;
use runtime::{FsBackend, KernelFsBackend, WorkspaceRootScope};
use serde_json::json;

/// Model alias the scripted config defines. The mock does not care which model
/// is asked for; the config has to know it, exactly as in production.
const MODEL: &str = "claude-sonnet";
const FOLLOWUP_TEMPLATE: &str = "cohost-followup-sender";

/// What the workspace fixture says, and so what the agent's reply must carry.
const FIXTURE_BODY: &str = "alpha parity line";

/// The peer the scripted reply is addressed to.
///
/// Taken from the mock rather than chosen here: nothing on this side picks the
/// agent's reply for it, so the name the script sends to and the name this test
/// watches have to be the same one.
const USER: &str = mock_anthropic_service::COHOST_REPLY_TO;

/// The scripted model, and the configuration that points the agent at it.
///
/// Both live for the whole test binary: the base URL is baked into the
/// `sudocode.json` this writes, and `SUDO_CODE_CONFIG_HOME` is process-wide, so
/// a per-test service would leave one test's config naming another's port.
struct Harness {
    runtime: tokio::runtime::Runtime,
    service: mock_anthropic_service::MockAnthropicService,
    _config_home: tempfile::TempDir,
}

impl Harness {
    /// What the scripted model was actually asked, for a failure to report.
    ///
    /// The difference between "the agent never took the message" and "the turn
    /// ran and the answer did not come back" is the first thing worth knowing,
    /// and without this a timeout says neither.
    fn requests_seen(&self) -> usize {
        self.runtime
            .block_on(self.service.captured_requests())
            .len()
    }
}

/// The turn each test drives. The `PARITY_SCENARIO:` prefix selects the mock's
/// script, so the prompt and the script it triggers are named together.
const READ_THEN_REPLY: &str =
    "Read fixture.txt and tell me what it says. PARITY_SCENARIO:cohost_read_then_reply";
const SHELL_PWD: &str = "Run pwd and tell me where your shell is. PARITY_SCENARIO:cohost_shell_pwd";

/// One co-hosted agent at a time in this binary. What the harness configures is
/// process-global — the scripted model's base URL lives in one
/// `SUDO_CODE_CONFIG_HOME`, and the runtime build reads and creates state under
/// it — so two overlapping spawns race over the same directories (`failed to
/// build the agent runtime: NotFound` under the default parallel runner, green
/// with `--test-threads=1`, which is the shape of a harness that only looks
/// fine).
static SERIAL: Mutex<()> = Mutex::new(());

fn harness() -> &'static Harness {
    static HARNESS: OnceLock<Harness> = OnceLock::new();
    HARNESS.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("mock service runtime");
        let service = runtime
            .block_on(mock_anthropic_service::MockAnthropicService::spawn())
            .expect("mock anthropic service");
        let config_home = tempfile::Builder::new()
            .prefix("cohost-mock-config-")
            .tempdir()
            .expect("config home");
        // ONE auth mode, deliberately. A co-hosted agent has no `--auth` flag —
        // it resolves the mode from what the config offers, in the order
        // subscription → proxy → api-key — so a config carrying all three sends
        // the turn down the subscription OAuth path and out to the real API
        // (observed: `401 Invalid bearer token`). Offering only `api-key` pins
        // it on the one whose base URL this config gets to choose, which is the
        // same mode the PTY harness pins with `--auth api-key`.
        let config = serde_json::json!({
            "auth_modes": {
                "api-key": {
                    "anthropic": {
                        "baseUrl": "nexus:///model",
                        "apiKey": "test-cohost-key",
                    }
                }
            },
            "models": {
                MODEL: {
                    "alias": MODEL,
                    "name": "Scripted Sonnet",
                    "input": ["text"],
                    "providers": {
                        "api-key": { "provider": "anthropic", "model": "claude-sonnet-4-6" }
                    }
                }
            }
        });
        std::fs::write(
            config_home.path().join("sudocode.json"),
            serde_json::to_vec_pretty(&config).expect("config serializes"),
        )
        .expect("write the scripted sudocode.json");
        std::fs::write(
            config_home.path().join("AGENTS.md"),
            "HOST_CONFIG_INSTRUCTIONS_MUST_STAY_PRIVATE",
        )
        .unwrap();
        let agents = config_home.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(
            agents.join(format!("{FOLLOWUP_TEMPLATE}.md")),
            format!(
                "---\nname: {FOLLOWUP_TEMPLATE}\ndescription: Followup mailbox fixture\ntools: [send]\n---\nProcess the assigned task and its followup messages.\n"
            ),
        )
        .unwrap();
        std::env::set_var("SUDO_CODE_CONFIG_HOME", config_home.path());
        Harness {
            runtime,
            service,
            _config_home: config_home,
        }
    })
}

struct ModelWrites {
    count: Arc<AtomicUsize>,
    agent: String,
}
impl kernel::core::dispatch::NativeInterceptHook for ModelWrites {
    fn name(&self) -> &'static str {
        "model-egress-observer"
    }
    fn mutating_path_suffixes(&self) -> &'static [&'static str] {
        &[".prompt", ".reply"]
    }
    fn on_pre(
        &self,
        ctx: &kernel::core::dispatch::HookContext,
    ) -> Result<kernel::core::dispatch::HookOutcome, String> {
        if let kernel::core::dispatch::HookContext::Write(w) = ctx {
            if !w.path.starts_with("/model/") {
                return Ok(kernel::core::dispatch::HookOutcome::Pass);
            }
            assert_eq!(w.identity.user_id, "test-owner");
            assert_eq!(w.identity.agent_id, self.agent);
            if w.path.ends_with(".prompt") {
                self.count.fetch_add(1, Ordering::SeqCst);
            }
        }
        Ok(kernel::core::dispatch::HookOutcome::Pass)
    }
}

/// Drive one co-hosted turn and report what came back, and how many times the
/// model was asked to produce it.
///
/// `transcript_is_stream` is whether the pair's transcript is the `DT_STREAM` a
/// federated daemon provides, or the `DT_REG` a conversation degrades to when that
/// stream cannot be created; an agent has to behave the same on both, so the
/// shape is a parameter rather than a second copy of this. `prompt` is a
/// parameter for the same reason: a second scenario is a different question for
/// the same agent, not a different harness.
fn run_cohost_turn(
    pid: &str,
    agent_id: &str,
    transcript_is_stream: bool,
    prompt: &str,
) -> (String, usize, Arc<dyn FsBackend>) {
    run_cohost_turn_with(pid, agent_id, transcript_is_stream, prompt, |_, _| Ok(()))
}

fn run_cohost_turn_with(
    pid: &str,
    agent_id: &str,
    transcript_is_stream: bool,
    prompt: &str,
    arrange: impl FnOnce(&Arc<Kernel>, &str) -> Result<(), String>,
) -> (String, usize, Arc<dyn FsBackend>) {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let harness = harness();
    // The scripted model is shared by every test in this binary, so what this
    // turn cost is a DELTA. Counting the total made the assertion depend on how
    // many tests ran before it — green alone, red in the suite.
    let asked_before = harness.requests_seen();
    let CohostWorld {
        kernel,
        model_writes,
        user_fs,
        workspace,
        transcript,
        user_mb,
        desc,
        model_storage: _model_storage,
    } = cohost_world(pid, agent_id, transcript_is_stream);

    let handle = spawn_managed_agent(Arc::clone(&kernel), desc, |state, reason| {
        eprintln!("[agent state] {state:?} reason={reason:?}");
    })
    .expect("this host can run an agent: the mock test supplies a config home");

    let ctx = user_ctx();
    send_prompt(&user_mb, agent_id, prompt);
    if let Err(error) = arrange(&kernel, &workspace) {
        handle.abort_signal.abort();
        let _ = handle.join.join();
        panic!("arranging the cohost workflow failed: {error}");
    }

    let reply = wait_for_agent_reply(&kernel, &transcript, &ctx, agent_id, Duration::from_mins(1));
    // A send tool can deliver the reply before its turn finishes. Wait for the
    // durable receive acknowledgement before terminating the host.
    if reply.is_some() {
        wait_for_delivery_ack(&user_fs, agent_id);
    }
    handle.abort_signal.abort();
    let _ = handle.join.join();

    let asked = assert_model_traffic(
        harness,
        model_writes.load(Ordering::SeqCst),
        asked_before,
        agent_id,
        &workspace,
    );
    let reply = reply.unwrap_or_else(|| {
        let raw = user_fs.read(&transcript).map_or_else(
            |e| format!("<unreadable: {e}>"),
            |b| String::from_utf8_lossy(&b).into_owned(),
        );
        panic!("no agent reply within 60s; model asked {asked} time(s); transcript:\n{raw}")
    });
    let body = reply
        .get("body")
        .and_then(|b| b.as_str())
        .unwrap_or_default()
        .to_string();
    eprintln!("[agent -> user] {body}");
    (body, asked, user_fs)
}

/// One co-host's world: a kernel with the agent's mounts and the scripted
/// model, the user's side of the VFS with the workspace fixture planted, and
/// the conversation the user talks to the agent on.
struct CohostWorld {
    kernel: Arc<Kernel>,
    model_writes: Arc<AtomicUsize>,
    user_fs: Arc<dyn FsBackend>,
    workspace: String,
    transcript: String,
    user_mb: Arc<Mailbox>,
    desc: AgentDescriptor,
    model_storage: tempfile::TempDir,
}

fn cohost_world(pid: &str, agent_id: &str, transcript_is_stream: bool) -> CohostWorld {
    let harness = harness();
    let kernel = Arc::new(Kernel::new());
    mount_agent_world(&kernel);
    let model_storage = common::mount_model(
        &kernel,
        "anthropic",
        &harness.service.base_url(),
        "test-cohost-key",
    );
    let model_writes = Arc::new(AtomicUsize::new(0));
    let hook = kernel
        .enlist_hook_only_service("model-egress-observer")
        .expect("model observer");
    kernel.register_service_hook(
        &hook,
        Box::new(ModelWrites {
            count: Arc::clone(&model_writes),
            agent: agent_id.to_string(),
        }),
    );
    let desc = make_desc(pid, agent_id, MODEL);

    // The user's side of the VFS: plants the fixture and provisions the
    // conversation through a real `Mailbox`, so this exercises the production
    // provisioning path rather than planting entries by hand.
    // The user's descriptor, planted the way the trusted service plants one,
    // so the test's writes carry the same authority a real host's would.
    let user_fs = test_agent_fs(&kernel, USER, "/");
    let workspace = agent_workspace(pid);
    user_fs
        .create_dir_all(&workspace)
        .expect("plant the agent's workspace");
    user_fs
        .write(&format!("{workspace}/fixture.txt"), FIXTURE_BODY.as_bytes())
        .expect("plant the fixture the model will read");

    user_fs
        .write(
            &format!("{workspace}/AGENTS.md"),
            b"VFS_WORKSPACE_INSTRUCTIONS_8142",
        )
        .unwrap();

    let transcript = InboxConvention::new(String::new()).transcript_path(USER, agent_id);
    if transcript_is_stream {
        provision_stream_transcript(&kernel, &transcript);
    }
    let user_mb = Arc::new(Mailbox::daemon_absolute(
        Arc::clone(&user_fs),
        USER.to_string(),
    ));
    user_mb
        .ensure_conversation(agent_id)
        .expect("provision the conversation with the co-host");
    CohostWorld {
        kernel,
        model_writes,
        user_fs,
        workspace,
        transcript,
        user_mb,
        desc,
        model_storage,
    }
}

fn wait_for_delivery_ack(fs: &Arc<dyn FsBackend>, agent_id: &str) {
    let receiver = Mailbox::daemon_absolute(Arc::clone(fs), agent_id.into());
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while receiver
        .read_position(USER)
        .unwrap()
        .is_none_or(|offset| offset == 0)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "turn did not acknowledge peer input"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_model_traffic(
    harness: &Harness,
    expected: usize,
    asked_before: usize,
    agent_id: &str,
    workspace: &str,
) -> usize {
    // A prompt write schedules the provider asynchronously. Aborting the agent
    // after its mailbox reply can race that last HTTP dispatch, even though the
    // agent thread has joined. Wait for the writes already recorded by the hook
    // to reach the mock before comparing the two sides of the transport.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut asked = harness.requests_seen() - asked_before;
    while asked < expected && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        asked = harness.requests_seen() - asked_before;
    }
    assert_eq!(
        expected, asked,
        "every upstream model call must cross the session filesystem"
    );
    let requests = harness
        .runtime
        .block_on(harness.service.captured_requests());
    assert!(requests.len() > asked_before, "model received no request");
    for request in &requests[asked_before..] {
        let body: serde_json::Value = serde_json::from_str(&request.raw_body).unwrap();
        let system = body["system"].to_string();
        assert!(
            system.contains("VFS_WORKSPACE_INSTRUCTIONS_8142"),
            "workspace instructions missing"
        );
        assert!(
            !system.contains("HOST_CONFIG_INSTRUCTIONS_MUST_STAY_PRIVATE"),
            "host instructions leaked"
        );
        assert!(system.contains("Working directory: ."), "workspace missing");
        assert!(
            !system.contains(workspace),
            "process mount leaked into prompt"
        );
        assert!(system.contains("Nexus filesystem"));
        assert!(
            system.contains(&format!("/agents/{agent_id}/memory")),
            "memory uses wrong namespace"
        );
    }
    asked
}

/// Delivery ADVANCED the agent's durable read position.
///
/// This replaces a turn-count ceiling, and the reason is worth keeping. Delivery is
/// at-least-once by contract — the read position is one offset for a whole batch, so
/// a batch the consumer did not finish is read again — and one scripted turn costs
/// the model three calls (read, send, closing text). The total is therefore a
/// property of how fast the runner is, not of the code: `asked <= 15` passed on
/// Windows and Linux and failed on macOS at 16. A threshold tuned to one machine's
/// number is a test that goes red on a slower machine for a reason that has nothing
/// to do with the behaviour under test.
///
/// The storm this test exists for had a STRUCTURAL signature instead. The `DT_REG`
/// fallback carries no `stream_next_offset`, so the durable read position never
/// advanced and the same envelope was claimed 1030 times in a minute. A position past
/// zero is the negation of exactly that: it says the consumer COMMITTED what it read,
/// which is the one thing a storm cannot do. It costs no wall-clock and cannot drift
/// with a runner's speed.
///
/// The count is still PRINTED — it is the first number worth seeing when this fails,
/// and a regression that re-delivered while advancing would show up there, visible in
/// the log rather than encoded as a guess.
fn assert_delivery_advanced_the_cursor(fs: &Arc<dyn FsBackend>, agent_id: &str, asked: usize) {
    let agent = Mailbox::daemon_absolute(Arc::clone(fs), agent_id.to_string());
    let position = agent
        .read_position(USER)
        .expect("the agent's read register should be readable");
    eprintln!("[delivery] the model was asked {asked} time(s); read position {position:?}");
    assert!(
        matches!(position, Some(offset) if offset > 0),
        "the agent's durable read position must advance past the envelope it answered          — a position that never moves is the re-claim storm; got {position:?}"
    );
}

/// A co-hosted agent reads its workspace through the kernel and replies.
///
/// The fixture's content coming back is the assertion, and it only happens if
/// the whole chain worked: the loop claimed the envelope, the engine asked the
/// model, the model's `read_file` call reached a kernel-backed tool, the
/// RELATIVE path resolved against the agent's VFS workspace, and the reply was
/// appended to the transcript the user reads.
#[test]
fn a_cohost_agent_reads_its_workspace_and_replies() {
    let (body, asked, fs) = run_cohost_turn("cohost-mock-1", "scode-mock", true, READ_THEN_REPLY);
    assert!(
        body.contains(FIXTURE_BODY),
        "the reply should carry what the agent read out of its workspace; got: {body}"
    );
    assert_delivery_advanced_the_cursor(&fs, "scode-mock", asked);
}

/// The same turn, on a transcript that could not become a stream.
///
/// `ensure_conversation` asks for a `"wal"` stream and gets a `DT_REG` whenever
/// federation is not wired, so this is not a corner case but every
/// non-federated daemon. Delivery has to be exactly once there too: reading a
/// byte-addressed transcript used to leave the cursor where it was, so every
/// poll re-delivered the same envelope and the peer was answered hundreds of
/// times over (1044 model calls in 60 seconds, measured).
#[test]
fn a_conversation_that_is_not_a_stream_still_delivers_once() {
    let (body, asked, fs) =
        run_cohost_turn("cohost-mock-2", "scode-mock-jsonl", false, READ_THEN_REPLY);
    assert!(
        body.contains(FIXTURE_BODY),
        "a byte-addressed transcript should carry the same reply; got: {body}"
    );
    assert_delivery_advanced_the_cursor(&fs, "scode-mock-jsonl", asked);
}

/// A co-hosted agent's turn is recorded where its filesystem says sessions live.
///
/// The agent ran real turns and kept the whole transcript in memory: its session
/// had no persistence path, so nothing survived it — no `/sessions/<id>/`, no
/// `/agents/{name}/sessions/<id>` index, nothing to inspect or resume. Every
/// piece needed had shipped; the co-host was simply not a consumer of it.
///
/// Asserted through the VFS rather than by reading a struct: the point is that
/// the bytes are addressable by anyone who can reach the kernel, which is what
/// makes a co-hosted agent's history inspectable at all.
#[test]
fn a_cohost_turn_is_recorded_in_the_vfs() {
    let (_body, _asked, fs) =
        run_cohost_turn("cohost-mock-3", "scode-mock-session", true, READ_THEN_REPLY);

    let sessions = fs
        .readdir("/sessions")
        .expect("the backend's session root should exist after a turn");
    assert_eq!(
        sessions.len(),
        1,
        "one agent, one session; got {:?}",
        sessions.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    let id = &sessions[0].name;

    let transcript = fs
        .read_to_string(&format!("/sessions/{id}/transcript.jsonl"))
        .expect("the turn should be persisted at the session root");
    assert!(
        transcript.contains(FIXTURE_BODY),
        "the persisted transcript should carry the turn; got: {transcript}"
    );

    // The per-agent index, planted by `create_handle`. An index, not the SSOT —
    // but without it nothing can enumerate what an agent has run.
    assert!(
        fs.exists(&format!("/agents/scode-mock-session/sessions/{id}"))
            .unwrap_or(false),
        "the agent's session index should point at {id}"
    );
}

/// A co-hosted agent is not offered crons this daemon will never fire.
///
/// The scode scheduler is a CLI process (`scode cron daemon`, or OS cron calling
/// `scode cron tick`); nexusd does not tick `crons.json`. So a `CronCreate` here
/// would persist an entry that either never fires or — if a ticker happens to
/// share this machine's config home — fires later as a standalone CLI run under
/// a different identity, in a host directory. Both are worse than a refusal.
///
/// Both halves are asserted, because hiding the specs only stops a model that
/// reads the list; one that remembers the name from training calls it anyway.
#[test]
fn a_cohost_is_not_offered_crons_this_daemon_will_never_fire() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _harness = harness();
    let kernel = Arc::new(Kernel::new());
    mount_agent_world(&kernel);

    // Through the production spawn path: the declaration is the co-host's own
    // fact about itself, so asserting it after a real spawn is what proves it is
    // made at all.
    let handle = spawn_managed_agent(
        Arc::clone(&kernel),
        make_desc("pid-cron", "cron-agent", MODEL),
        |_, _| {},
    )
    .expect("this host can run an agent: the mock test supplies a config home");
    assert!(
        tools::cron_tools_disabled(),
        "spawning a co-hosted agent should declare that this host fires no crons"
    );
    assert!(
        !tools::mvp_tool_specs()
            .iter()
            .any(|spec| spec.name.starts_with("Cron")),
        "the cron tools should not be advertised to a co-hosted agent"
    );
    let refused = tools::execute_tool("CronList", &serde_json::json!({}))
        .expect_err("a cron call must be refused, not answered");
    assert!(
        refused.contains("nexusd"),
        "the refusal should say which host will not fire it; got: {refused}"
    );

    handle.abort_signal.abort();
    let _ = handle.join.join();
}

/// A co-hosted agent's shell runs in a directory of its OWN.
///
/// The scope is thread-local on the loop thread, so no test thread can read it —
/// but the agent can be asked. It runs the platform's working-directory command
/// (PowerShell on Windows, `pwd` on Unix) and reports the answer, and the
/// answer has to be its own directory rather than the daemon's, which is what
/// `current_workspace_root()` falls through to when no scope is entered. That
/// default was shared by every co-hosted agent on the daemon and pointed at the
/// daemon's own git repository, so `git status` — and the git-context hook, and
/// the stale-branch check — answered about the daemon.
///
/// Separators are normalized because the claim is about WHICH directory, not
/// how the platform spells it. Native Windows does not require a Unix shell.
#[test]
fn a_cohosted_agents_shell_runs_in_its_own_directory() {
    let agent_id = "scode-mock-shell";
    let (body, _asked, _fs) = run_cohost_turn("cohost-mock-4", agent_id, true, SHELL_PWD);
    let reported = body.replace('\\', "/");
    assert!(
        reported.contains(&format!("agents/{agent_id}/shell")),
        "the agent should report its own shell root; got {reported}"
    );
}

#[test]
fn a_cohost_subagent_uses_the_same_model_mount_and_identity() {
    let (body, asked, _fs) = run_cohost_turn(
        "cohost-delegate",
        "scode-mock-delegate",
        true,
        "Delegate a calculation and send me the result. PARITY_SCENARIO:cohost_delegate",
    );
    assert!(
        body.contains("203"),
        "the child must return its calculation, got {body}"
    );
    assert!(asked >= 3, "both parent and child must reach the provider");
}

#[test]
fn a_cohost_subagent_consumes_a_followup_during_its_first_model_response() {
    let controls = tempfile::tempdir().unwrap();
    let ready = controls.path().join("child-ready");
    let release = controls.path().join("child-release");
    let first = controls.path().join("first.json");
    std::fs::write(
        &first,
        json!({"document":"first child reply","start_ready":ready,"start_release":release,
            "chunk_chars":1024,"delay_ms":1})
        .to_string(),
    )
    .unwrap();
    let child_prompt = format!(
        "PARITY_SCENARIO:prose_preview PROSE_CONTROL:{}",
        json!({"path":first})
    );
    let agent = "cohost-task-followup";
    let prompt = format!(
        "PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{}",
        json!([
            {"id":"followup_child","name":"agent_spawn","input":{
                "agent":FOLLOWUP_TEMPLATE,"description":"cohost followup",
                "prompt":child_prompt,"model":"inherit","run_in_background":false}},
            {"id":"followup_reply","name":"send","input":{
                "to":USER,"message":"cohost child complete","summary":"fixture"}}
        ])
    );
    let mut task = String::new();
    let mut workspace_path = String::new();
    let (body, _, fs) = run_cohost_turn_with(
        "cohost-task-followup-pid",
        agent,
        true,
        &prompt,
        |kernel, workspace| {
            workspace_path = workspace.into();
            let result = (|| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while !ready.exists() {
                    if std::time::Instant::now() >= deadline {
                        return Err("child did not reach the controlled model response".into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let fs = test_agent_fs(kernel, agent, &format!("{workspace}/another-runtime"));
                let tasks = tools::list_agent_snapshots_from_store_with(false, fs.as_ref())?;
                if tasks.len() != 1 {
                    return Err(format!("expected one live task, found {tasks:?}"));
                }
                task.clone_from(&tasks[0].agent_id);
                let _workspace = WorkspaceRootScope::enter(workspace);
                let _mailbox = MailboxScope::enter(Arc::new(Mailbox::daemon_absolute(
                    Arc::clone(&fs),
                    agent.into(),
                )));
                tools::GlobalToolRegistry::builtin().with_fs(fs).execute(
                    "send",
                    &json!({"to":task,"summary":"resume child","message":format!(
                        "PARITY_SCENARIO:tool_concurrency TOOL_BATCH:{}", json!([
                            {"id":"child_followup_send","name":"send","input":{
                                "to":USER,"message":"child VFS message","summary":"child identity"}}
                        ])
                    )}),
                )?;
                Ok(())
            })();
            std::fs::write(&release, "continue").unwrap();
            result
        },
    );
    assert_eq!(body, "cohost child complete");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs.read(&format!("/agents/{agent}/subagents/{task}.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["status"], "completed", "{manifest}");
    assert_eq!(manifest["result"], "Concurrency batch done.", "{manifest}");
    assert_eq!(manifest["toolUses"], 1, "{manifest}");
    let peer = Mailbox::new(
        Arc::clone(&fs),
        USER.into(),
        InboxConvention::new(workspace_path.clone()),
    );
    let (messages, _) = peer.poll_conversation(&task, 0, 0).unwrap();
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0].from, task);
    assert_eq!(messages[0].body, "child VFS message");
    let mailbox = Mailbox::new(fs, task, InboxConvention::new(workspace_path));
    assert!(mailbox
        .read_position(agent)
        .unwrap()
        .is_some_and(|cursor| cursor > 0));
}

fn managed_call(
    kernel: &Kernel,
    method: &str,
    request: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let ctx = kernel::kernel::OperationContext::new("test-owner", "root", true, None, true);
    let response = kernel
        .dispatch_rust_call(
            "managed_agent",
            method,
            request.to_string().as_bytes(),
            &ctx,
        )
        .expect("managed service installed")
        .map_err(|e| format!("{e:?}"))?;
    Ok(serde_json::from_slice(&response).unwrap())
}

fn wait_idle(kernel: &Kernel, pid: &serde_json::Value) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let state = managed_call(
            kernel,
            "get_session_v1",
            &serde_json::json!({"session_id":pid}),
        )
        .unwrap();
        if state["state"] == "ready" {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "agent did not become ready: {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Cancel is a stop request: the original host keeps custody until its own
/// teardown has joined, and the service reports the session as `stopping`
/// meanwhile. Wait for the retirement the host publishes. Any other error is a
/// failed stop, never a retirement.
fn stop_session(kernel: &Kernel, pid: &serde_json::Value) {
    let cancelled = managed_call(
        kernel,
        "cancel_v1",
        &serde_json::json!({"session_id":pid,"mode":"session"}),
    )
    .expect("cancel of a hosted session is accepted");
    assert_eq!(
        cancelled["cancelled"], true,
        "cancel reached the session: {cancelled}"
    );
    let deadline = std::time::Instant::now() + Duration::from_mins(1);
    loop {
        match managed_call(
            kernel,
            "get_session_v1",
            &serde_json::json!({"session_id":pid}),
        ) {
            Ok(state) if state["state"] == "terminated" => return,
            Ok(state) => assert_eq!(
                state["state"], "stopping",
                "a cancelled session reports its stop: {state}"
            ),
            // Retirement released the pid.
            Err(error) if error.contains("unknown session_id") => return,
            Err(error) => panic!("the stop failed instead of retiring: {error}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the cancelled host did not retire"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn await_new_reply(
    mailbox: &Mailbox,
    agent: &str,
    cursor: &mut u64,
    kernel: &Kernel,
    pid: &serde_json::Value,
    phase: &str,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        let (messages, next) = mailbox.poll_conversation(agent, *cursor, 100).unwrap();
        *cursor = next;
        if messages.iter().any(|m| m.from == agent) {
            return;
        }
    }
    let state = managed_call(
        kernel,
        "get_session_v1",
        &serde_json::json!({"session_id":pid}),
    );
    panic!("no new reply during {phase}; cursor={cursor}; session={state:?}");
}

#[test]
fn managed_rpc_restores_history_on_a_new_pid_and_keeps_writing_the_same_vfs_session() {
    use serde_json::json;
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let harness = harness();
    let kernel = Arc::new(Kernel::new());
    mount_agent_world(&kernel);
    kernel.vfs_router_arc().add_mount(
        "/conversations",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    let _model_storage = common::mount_model(
        &kernel,
        "anthropic",
        &harness.service.base_url(),
        "test-cohost-key",
    );
    managed_agent::install_managed_agent_with_spawn(
        &kernel,
        Arc::new(engine_acp::managed_agent::SudoCodeSpawnAdapter {
            authenticated_senders: false,
            peer_storage: a2a::PeerStorage::Legacy,
        }),
    )
    .unwrap();
    let agent = "resume-agent";
    let fs = test_agent_fs(&kernel, agent, "/");
    let mb = Arc::new(Mailbox::daemon_absolute(Arc::clone(&fs), USER.to_string()));
    let transcript = InboxConvention::new(String::new()).transcript_path(USER, agent);
    provision_stream_transcript(&kernel, &transcript);
    mb.ensure_conversation(agent).unwrap();
    let seeded =
        common::managed_session::seed_managed_session(&kernel, &make_desc("seed", agent, MODEL));
    let request = json!({
        "agent_id":agent,"owner_id":"test-owner","zone_id":"root","model":MODEL,
        "resume_session_id":seeded.resume_session_id,
    });
    provision_stream_transcript(
        &kernel,
        &a2a::conversation_transcript_path(&a2a::conversation_id(agent, "test-owner")),
    );
    let first = managed_call(&kernel, "start_session_v1", &request).unwrap();
    let first_controller =
        managed_harness::attach_controller(Arc::clone(&kernel), &first, false).unwrap();
    let sid = first["durable_session_id"].as_str().unwrap();
    assert_ne!(first["session_id"], sid);
    let path = format!("/sessions/{sid}/transcript.jsonl");
    assert!(
        fs.exists(&path).unwrap(),
        "even an empty session is durable before start returns"
    );
    let mut cursor = 0;
    (mb.sender())(
        agent,
        "Remember BEFORE_RESTART_8317. PARITY_SCENARIO:cohost_reply",
    )
    .unwrap();
    await_new_reply(
        &mb,
        agent,
        &mut cursor,
        &kernel,
        &first["session_id"],
        "first turn",
    );
    wait_idle(&kernel, &first["session_id"]);
    stop_session(&kernel, &first["session_id"]);
    first_controller.wait_closed();
    let before = runtime::Session::load_from_path_with(&*fs, &path).unwrap();
    assert_ne!(before.messages(), []);
    let before_bytes = fs.read_to_string(&path).unwrap();
    assert!(fs.is_append_stream(&path).unwrap());

    assert_hosted_restore_identity(&kernel, &request, &fs, &path, &before_bytes);
    // Ownership is the backend lock, not diagnostic fields in the register.
    // The old runtime must release it promptly, before its lease expires.
    let _receiver = await_old_reader_release(&fs, agent);
    let captured_before = harness.requests_seen();
    let second = managed_call(&kernel, "start_session_v1", &request).unwrap();
    let second_controller =
        managed_harness::attach_controller(Arc::clone(&kernel), &second, true).unwrap();
    assert_ne!(second["session_id"], first["session_id"]);
    assert_eq!(second["durable_session_id"], sid);
    (mb.sender())(
        agent,
        "Continue after restart. PARITY_SCENARIO:cohost_reply",
    )
    .unwrap();
    await_new_reply(
        &mb,
        agent,
        &mut cursor,
        &kernel,
        &second["session_id"],
        "resumed turn",
    );
    wait_idle(&kernel, &second["session_id"]);
    stop_session(&kernel, &second["session_id"]);
    second_controller.wait_closed();
    let after = assert_restored_managed_history(&fs, &path, &before, harness, captured_before);
    assert_legacy_hosted_restore_refused(after, sid, &kernel, &fs, &path, &request, harness);
}

fn test_agent_fs(kernel: &Arc<Kernel>, agent: &str, workspace: &str) -> Arc<dyn FsBackend> {
    Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(kernel),
        &AgentDescriptor {
            pid: format!("pid-{agent}"),
            name: agent.to_string(),
            owner_id: "test-owner".to_string(),
            zone_id: "root".to_string(),
            ..AgentDescriptor::default()
        },
        workspace.to_owned(),
    ))
}

fn assert_hosted_restore_identity(
    kernel: &Kernel,
    request: &serde_json::Value,
    fs: &Arc<dyn FsBackend>,
    path: &str,
    before_bytes: &str,
) {
    for (key, value) in [
        ("agent_id", json!("another-agent")),
        ("owner_id", json!("another-owner")),
        ("zone_id", json!("another-zone")),
        (
            "repos",
            json!([{"alias":"repo","host_path":"/repos/different"}]),
        ),
    ] {
        let mut wrong = request.clone();
        wrong[key] = value;
        assert!(
            managed_call(kernel, "start_session_v1", &wrong).is_err(),
            "accepted changed {key}"
        );
        assert_eq!(fs.read_to_string(path).unwrap(), before_bytes);
    }
}

fn assert_legacy_hosted_restore_refused(
    after: runtime::Session,
    sid: &str,
    kernel: &Kernel,
    fs: &Arc<dyn FsBackend>,
    path: &str,
    request: &serde_json::Value,
    harness: &Harness,
) {
    // Store listing and loading use the same backend as the hosted transcript.
    let store = runtime::session_control::SessionStore::from_cwd_with(
        after.workspace_root().unwrap(),
        Arc::clone(fs),
    )
    .unwrap()
    .with_identity(after.identity.clone().unwrap());
    assert_eq!(store.list_sessions().unwrap().len(), 1);
    let loaded = store.load_session(sid).unwrap().session;
    assert_eq!(loaded.messages(), after.messages());
    // Legacy data remains readable locally but lacks the ownership proof a
    // hosted restore requires. Do not silently adopt or replace it.
    fs.delete(path).unwrap();
    provision_stream_transcript(kernel, path);
    let mut legacy = after;
    legacy.identity = None;
    legacy
        .with_persistence_path(path)
        .with_fs_backend(Arc::clone(fs))
        .save_to_path(path)
        .unwrap();
    let unbound = runtime::Session::load_from_path_with(fs.as_ref(), path).unwrap();
    assert!(unbound.identity.is_none());
    assert_eq!(unbound.session_id, sid);
    let unbound_bytes = fs.read_to_string(path).unwrap();
    let requests_before_rejection = harness.requests_seen();
    let error = managed_call(kernel, "start_session_v1", request).unwrap_err();
    assert!(error.contains("co-host: restore session:"), "{error}");
    assert_eq!(fs.read_to_string(path).unwrap(), unbound_bytes);
    assert_eq!(harness.requests_seen(), requests_before_rejection);
}

fn await_old_reader_release(fs: &Arc<dyn FsBackend>, agent: &str) -> Mailbox {
    let receiver = Mailbox::daemon_absolute(Arc::clone(fs), agent.to_string());
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(receipt) = receiver.read_unread(USER).unwrap() {
            drop(receipt);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "old reader did not release"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    receiver
}

fn assert_restored_managed_history(
    fs: &Arc<dyn FsBackend>,
    path: &str,
    before: &runtime::Session,
    harness: &Harness,
    captured_before: usize,
) -> runtime::Session {
    let after = runtime::Session::load_from_path_with(fs.as_ref(), path).unwrap();
    assert_eq!(after.session_id, before.session_id);
    assert!(after.messages().len() > before.messages().len());
    assert_eq!(
        &after.messages()[..before.messages().len()],
        before.messages()
    );
    let requests = harness
        .runtime
        .block_on(harness.service.captured_requests());
    assert!(
        requests[captured_before..]
            .iter()
            .any(|r| r.raw_body.contains("BEFORE_RESTART_8317")),
        "the resumed model must receive the old conversation"
    );
    assert_eq!(fs.readdir("/sessions").unwrap().len(), 1);
    after
}

/// Every lifecycle state the host published, in order.
#[derive(Clone, Default)]
struct PublishedStates(Arc<Mutex<Vec<AgentState>>>);

impl PublishedStates {
    fn observer(&self) -> impl Fn(AgentState, Option<String>) + Send + Sync + 'static {
        let states = self.clone();
        move |state, reason| {
            eprintln!("[agent state] {state:?} reason={reason:?}");
            states
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(state);
        }
    }

    fn terminated_within(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            let terminated = self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&AgentState::Terminated);
            if terminated || Instant::now() >= deadline {
                return terminated;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Holds the agent's read of one path inside the kernel until released, so
/// the tool that issued it cannot finish however the turn is cancelled.
struct HeldRead {
    path: String,
    agent: String,
    entered: mpsc::Sender<()>,
    release: Mutex<mpsc::Receiver<()>>,
}

impl kernel::core::dispatch::NativeInterceptHook for HeldRead {
    fn name(&self) -> &'static str {
        "cleanup-held-read"
    }
    fn on_pre(
        &self,
        ctx: &kernel::core::dispatch::HookContext,
    ) -> Result<kernel::core::dispatch::HookOutcome, String> {
        if let kernel::core::dispatch::HookContext::Read(read) = ctx {
            if read.path == self.path && read.identity.agent_id == self.agent {
                let _ = self.entered.send(());
                let _ = self
                    .release
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .recv_timeout(Duration::from_mins(5));
            }
        }
        Ok(kernel::core::dispatch::HookOutcome::Pass)
    }
}

/// Releases a held read when dropped, including when the test panics.
struct ReleaseRead(mpsc::Sender<()>);
impl Drop for ReleaseRead {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

/// Another writer breaks the session's lease: force-release it from inside a
/// write into the session's directory. Writes made before the host holds the
/// lease (the harness seeds the session) find nothing to break, so the hook
/// keeps trying until a release takes a held lease.
struct LeaseBreaker {
    kernel: Weak<Kernel>,
    agent: String,
    broken: Arc<Mutex<Option<String>>>,
}

impl kernel::core::dispatch::NativeInterceptHook for LeaseBreaker {
    fn name(&self) -> &'static str {
        "cleanup-lease-breaker"
    }
    fn on_pre(
        &self,
        ctx: &kernel::core::dispatch::HookContext,
    ) -> Result<kernel::core::dispatch::HookOutcome, String> {
        if let kernel::core::dispatch::HookContext::Write(write) = ctx {
            let mut broken = self.broken.lock().unwrap_or_else(PoisonError::into_inner);
            let segments: Vec<&str> = write.path.split('/').collect();
            let session_dir = segments[..segments.len().saturating_sub(1)]
                .iter()
                .position(|segment| segment.starts_with("session-"))
                .map(|at| segments[..=at].join("/"));
            if let (None, Some(lease), true) = (
                broken.as_ref(),
                session_dir,
                write.identity.agent_id == self.agent,
            ) {
                let kernel = self.kernel.upgrade().ok_or("kernel dropped")?;
                if kernel
                    .sys_unlock(&lease, "", true)
                    .map_err(|error| format!("{error:?}"))?
                {
                    *broken = Some(lease);
                }
            }
        }
        Ok(kernel::core::dispatch::HookOutcome::Pass)
    }
}

/// Run one read-then-reply turn to its reply, then stop the host.
fn complete_turn_then_stop(world: &CohostWorld, agent_id: &str, handle: managed_harness::TestHost) {
    send_prompt(&world.user_mb, agent_id, READ_THEN_REPLY);
    let reply = wait_for_agent_reply(
        &world.kernel,
        &world.transcript,
        &user_ctx(),
        agent_id,
        Duration::from_mins(1),
    );
    if reply.is_some() {
        wait_for_delivery_ack(&world.user_fs, agent_id);
    }
    handle.abort_signal.abort();
    let _ = handle.join.join();
    assert!(
        reply.is_some(),
        "the co-host answered its turn before it was stopped"
    );
}

#[test]
fn a_cohost_that_closes_cleanly_is_terminated() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let agent_id = "cohost-clean-close";
    let world = cohost_world("pid-cohost-clean-close", agent_id, true);
    let states = PublishedStates::default();
    let handle = spawn_managed_agent(
        Arc::clone(&world.kernel),
        world.desc.clone(),
        states.observer(),
    )
    .expect("spawn the co-host");
    let cleanup = handle.cleanup.clone();
    complete_turn_then_stop(&world, agent_id, handle);
    assert!(
        states.terminated_within(Duration::from_secs(30)),
        "a confirmed teardown publishes Terminated"
    );
    assert_eq!(
        cleanup.outcome(),
        HostCleanupOutcome::Joined,
        "the registry's latch accepted the joined teardown before Terminated"
    );
}

#[test]
fn a_cohost_whose_engine_is_stuck_in_a_tool_is_not_terminated() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let agent_id = "cohost-stuck-tool";
    let world = cohost_world("pid-cohost-stuck-tool", agent_id, true);
    let (entered_tx, entered) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let hook = world
        .kernel
        .enlist_hook_only_service("cleanup-held-read")
        .expect("held read");
    world.kernel.register_service_hook(
        &hook,
        Box::new(HeldRead {
            path: format!("{}/fixture.txt", world.workspace),
            agent: agent_id.to_string(),
            entered: entered_tx,
            release: Mutex::new(release_rx),
        }),
    );
    let release = ReleaseRead(release_tx);
    let states = PublishedStates::default();
    let handle = spawn_managed_agent(
        Arc::clone(&world.kernel),
        world.desc.clone(),
        states.observer(),
    )
    .expect("spawn the co-host");
    send_prompt(&world.user_mb, agent_id, READ_THEN_REPLY);
    entered
        .recv_timeout(Duration::from_mins(1))
        .expect("the agent's read tool reached the held read");
    let cleanup = handle.cleanup.clone();
    handle.abort_signal.abort();
    let _ = handle.join.join();
    // Engine reap, bridge stop and completion retirement wait 30 s each.
    assert!(
        !states.terminated_within(Duration::from_secs(120)),
        "a host whose engine is still inside a tool must not be reported terminated"
    );
    assert!(
        matches!(cleanup.outcome(), HostCleanupOutcome::Unconfirmed(_)),
        "the host completed the registry's latch as unconfirmed: {:?}",
        cleanup.outcome()
    );
    // Had the outcome still been pending, the release would now let teardown
    // confirm; the latched unconfirmed result must stay.
    drop(release);
    assert!(
        !states.terminated_within(Duration::from_secs(20)),
        "a late release must not turn an unconfirmed teardown into Terminated"
    );
    assert!(
        matches!(cleanup.outcome(), HostCleanupOutcome::Unconfirmed(_)),
        "a late release must not turn the latch into joined: {:?}",
        cleanup.outcome()
    );
}

#[test]
fn a_cohost_whose_session_lease_was_broken_is_not_terminated() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let agent_id = "cohost-broken-lease";
    let world = cohost_world("pid-cohost-broken-lease", agent_id, true);
    let broken = Arc::new(Mutex::new(None));
    let hook = world
        .kernel
        .enlist_hook_only_service("cleanup-lease-breaker")
        .expect("lease breaker");
    world.kernel.register_service_hook(
        &hook,
        Box::new(LeaseBreaker {
            kernel: Arc::downgrade(&world.kernel),
            agent: agent_id.to_string(),
            broken: Arc::clone(&broken),
        }),
    );
    let states = PublishedStates::default();
    let handle = spawn_managed_agent(
        Arc::clone(&world.kernel),
        world.desc.clone(),
        states.observer(),
    )
    .expect("spawn the co-host");
    let lease = broken
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("a write into the session ran while the host held its lease");
    eprintln!("[test] broke the session lease {lease}");
    let cleanup = handle.cleanup.clone();
    complete_turn_then_stop(&world, agent_id, handle);
    assert!(
        !states.terminated_within(Duration::from_secs(30)),
        "a host that could not release its lease must not be reported terminated"
    );
    assert!(
        matches!(&cleanup.outcome(), HostCleanupOutcome::Unconfirmed(error) if error.contains(&lease)),
        "the latch carries the failed release of {lease}: {:?}",
        cleanup.outcome()
    );
}

/// One field of this process's `/proc/self/status`, in KiB (Linux only).
fn self_status_kib(field: &str) -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .expect("read the process status")
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("no {field}"))
}

fn millis(samples: &mut [f64]) -> serde_json::Value {
    samples.sort_by(f64::total_cmp);
    let at = |percent: usize| samples[(samples.len() - 1) * percent / 100];
    json!({"p50": at(50), "p95": at(95), "max": at(100)})
}

/// The co-host route's cost: agents hosted in one process on one kernel,
/// through the production adapter. Memory per agent is this process's growth
/// over its own baseline. Prints one `MEASURE` JSON line; the harness runs it
/// with release builds.
#[test]
#[ignore = "measurement; run by the cost-measurement harness"]
fn measure_cohost_cost() {
    let _serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
    let harness = harness();
    let kernel = Arc::new(Kernel::new());
    mount_agent_world(&kernel);
    let _model = common::mount_model(
        &kernel,
        "anthropic",
        &harness.service.base_url(),
        "test-cohost-key",
    );
    let user_fs = test_agent_fs(&kernel, USER, "/");
    let baseline = self_status_kib("VmRSS:");
    let (mut to_ready, mut to_session) = (Vec::new(), Vec::new());
    let mut hosts = Vec::new();
    let mut points = Vec::new();
    for n in 1..=8 {
        let pid = format!("pid-measure-{n}");
        let agent = format!("measure-agent-{n}");
        user_fs.create_dir_all(&agent_workspace(&pid)).unwrap();
        let ready_at = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&ready_at);
        let started = Instant::now();
        let host = spawn_managed_agent(
            Arc::clone(&kernel),
            make_desc(&pid, &agent, MODEL),
            move |state, _| {
                if state == AgentState::Ready {
                    seen.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert_with(Instant::now);
                }
            },
        )
        .expect("spawn a measured co-host agent");
        to_session.push(started.elapsed().as_secs_f64() * 1000.0);
        let became_ready = ready_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("the host reported Ready");
        to_ready.push(became_ready.duration_since(started).as_secs_f64() * 1000.0);
        hosts.push(host);
        if [1, 4, 8].contains(&n) {
            points.push(json!({"agents": n,
                "process_rss_kib": self_status_kib("VmRSS:"),
                "process_hwm_kib": self_status_kib("VmHWM:")}));
        }
    }
    let fs = test_agent_fs(
        &kernel,
        "measure-agent-1",
        &agent_workspace("pid-measure-1"),
    );
    let file = format!("{}/latency.bin", agent_workspace("pid-measure-1"));
    let payload = vec![7_u8; 1024];
    let (mut writes, mut reads, mut stats) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..200 {
        let op = Instant::now();
        fs.write(&file, &payload).unwrap();
        writes.push(op.elapsed().as_secs_f64() * 1000.0);
        let op = Instant::now();
        assert_eq!(fs.read(&file).unwrap().len(), 1024);
        reads.push(op.elapsed().as_secs_f64() * 1000.0);
        let op = Instant::now();
        fs.stat(&file).unwrap();
        stats.push(op.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "MEASURE {}",
        json!({"route": "cohost", "process_baseline_rss_kib": baseline, "points": points,
            "ready_ms": millis(&mut to_ready), "session_new_ms": millis(&mut to_session),
            "write_1k_ms": millis(&mut writes), "read_1k_ms": millis(&mut reads),
            "stat_ms": millis(&mut stats)})
    );
    for host in hosts {
        host.abort_signal.abort();
        let _ = host.join.join();
    }
}
