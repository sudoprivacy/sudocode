//! `scode acp managed`, the process a host starts for one managed agent, run
//! as the real binary over piped stdio. The unignored journeys refuse the
//! bootstrap before the first Nexus request with nothing listening anywhere.
//!
//! The ignored journeys use the authenticated daemon and credentials from
//! `e2e/nexus-a2a/run-managed-subprocess.sh`.

#[path = "support/node_home.rs"]
mod node_home;

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use kernel::core::agents::registry::{AgentDescriptor, AgentKind};
use managed_agent::bootstrap::{
    read_reply, write_bootstrap, BootstrapConnection, BootstrapFailure, BootstrapKind,
    BootstrapReply, ManagedBootstrap, PeerStorage,
};
use runtime::nexus_mailbox::{AgentCredential, Config};
use runtime::{FsBackend, NexusVfsFsBackend};
use serde_json::{json, Value};

const AGENT: &str = "managed-child-agent";
/// Written into every credential file a journey creates, so a refusal that
/// echoed credential bytes would show it.
const SECRET: &str = "W7-MANAGED-CHILD-SECRET-MATERIAL";

struct Journey {
    home: tempfile::TempDir,
    child: Child,
}

impl Journey {
    fn start() -> Self {
        Self::start_with_env(&[])
    }

    fn start_with_env(vars: &[(&str, &str)]) -> Self {
        let home = tempfile::Builder::new()
            .prefix("managed-child-home-")
            .tempdir()
            .expect("home");
        let child = Command::new(env!("CARGO_BIN_EXE_scode"))
            .args(["acp", "managed"])
            .current_dir(home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("SUDO_CODE_CONFIG_HOME", home.path().join("config"))
            .env_remove("SUDOCODE_PLAN_FILE")
            .envs(vars.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start scode acp managed");
        Self { home, child }
    }

    fn credentials(&self) -> PathBuf {
        self.home.path().join("credential")
    }

    /// The frame a host writes, aimed at this child and an address nothing
    /// listens on.
    fn bootstrap(&self) -> ManagedBootstrap {
        ManagedBootstrap {
            kind: BootstrapKind::V1,
            descriptor: AgentDescriptor {
                pid: "managed-child-pid".into(),
                name: AGENT.into(),
                kind: AgentKind::Managed,
                owner_id: "test-owner".into(),
                zone_id: "root".into(),
                ..AgentDescriptor::default()
            },
            child_os_pid: self.child.id(),
            connection: BootstrapConnection {
                endpoint: "127.0.0.1:9".into(),
                credential_directory: self.credentials(),
                peer_storage: PeerStorage::Legacy,
            },
            workspace_vfs_root: "/managed-child/workspace".into(),
            shell_root: None,
            authenticated_senders: true,
        }
    }

    /// Hand the child `frame` (or nothing), then read its one reply and exit.
    fn refuse(mut self, frame: Option<&ManagedBootstrap>) -> (BootstrapReply, String, String) {
        let mut stdin = self.child.stdin.take().expect("stdin");
        if let Some(frame) = frame {
            write_bootstrap(&mut stdin, frame).expect("write the bootstrap");
        }
        drop(stdin);
        let mut stdout = BufReader::new(self.child.stdout.take().expect("stdout"));
        let reply = read_reply(&mut stdout).expect("one typed reply");
        let mut rest = String::new();
        stdout
            .read_to_string(&mut rest)
            .expect("stdout after the reply");
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("child status") {
                break status;
            }
            assert!(Instant::now() < deadline, "the refused child did not exit");
            std::thread::sleep(Duration::from_millis(20));
        };
        let mut stderr = String::new();
        self.child
            .stderr
            .take()
            .expect("stderr")
            .read_to_string(&mut stderr)
            .expect("stderr");
        assert!(!status.success(), "a refused bootstrap exits non-zero");
        (reply, rest, stderr)
    }
}

fn refused(failure: BootstrapFailure) -> BootstrapReply {
    BootstrapReply::Error { message: failure }
}

fn write_manifest(dir: &Path, agent: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let manifest = serde_json::json!({
        "agent": agent,
        "server_name": "nexus",
        "ca": "ca.pem",
        "cert": "agent.pem",
        "key": "agent-key.pem",
    });
    std::fs::write(dir.join("credential.json"), manifest.to_string()).unwrap();
}

fn assert_refusal(
    (reply, rest, stderr): (BootstrapReply, String, String),
    failure: BootstrapFailure,
) {
    assert_eq!(reply, refused(failure), "stderr:\n{stderr}");
    assert!(
        rest.is_empty(),
        "nothing follows a refusal on stdout: {rest:?}"
    );
    assert!(
        !stderr.contains(SECRET),
        "credential bytes never reach the diagnostics: {stderr}"
    );
}

#[test]
fn a_child_whose_host_sends_nothing_is_refused() {
    let journey = Journey::start();
    assert_refusal(journey.refuse(None), BootstrapFailure::InvalidPrelude);
}

#[test]
fn a_bootstrap_aimed_at_another_process_is_refused() {
    let journey = Journey::start();
    let mut frame = journey.bootstrap();
    frame.child_os_pid += 1;
    assert_refusal(
        journey.refuse(Some(&frame)),
        BootstrapFailure::InvalidPrelude,
    );
}

#[test]
fn a_bootstrap_without_its_credential_bundle_is_refused() {
    let journey = Journey::start();
    let frame = journey.bootstrap();
    assert_refusal(
        journey.refuse(Some(&frame)),
        BootstrapFailure::CredentialRefused,
    );
}

#[test]
fn a_credential_for_another_agent_is_refused() {
    let journey = Journey::start();
    write_manifest(&journey.credentials(), "some-other-agent");
    let frame = journey.bootstrap();
    assert_refusal(
        journey.refuse(Some(&frame)),
        BootstrapFailure::CredentialRefused,
    );
}

#[test]
fn a_credential_whose_keys_cannot_be_read_is_refused() {
    let journey = Journey::start();
    write_manifest(&journey.credentials(), AGENT);
    let frame = journey.bootstrap();
    assert_refusal(
        journey.refuse(Some(&frame)),
        BootstrapFailure::ConnectionRefused,
    );
}

#[test]
fn credential_bytes_never_appear_in_a_refusal() {
    let journey = Journey::start();
    let dir = journey.credentials();
    write_manifest(&dir, AGENT);
    for file in ["ca.pem", "agent.pem", "agent-key.pem"] {
        let mut out = std::fs::File::create(dir.join(file)).unwrap();
        writeln!(
            out,
            "-----BEGIN PRIVATE KEY-----\n{SECRET}\n-----END PRIVATE KEY-----"
        )
        .unwrap();
    }
    let frame = journey.bootstrap();
    let (reply, rest, stderr) = journey.refuse(Some(&frame));
    assert!(
        matches!(
            reply,
            BootstrapReply::Error {
                message: BootstrapFailure::ConnectionRefused | BootstrapFailure::ContextRefused
            }
        ),
        "unusable keys or an unreachable node refuse the context: {reply:?}\n{stderr}"
    );
    assert!(
        rest.is_empty(),
        "nothing follows a refusal on stdout: {rest:?}"
    );
    assert!(
        !stderr.contains(SECRET),
        "credential bytes never reach the diagnostics: {stderr}"
    );
}

/// A served child: its stdin, and its stdout lines after the bootstrap reply.
struct Served {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl Served {
    /// Hand `frame` and `first` in one write, so the request sits in the same
    /// buffer as the bootstrap line, then read the bootstrap reply.
    fn start(
        mut journey: Journey,
        frame: &ManagedBootstrap,
        first: &Value,
    ) -> (Self, tempfile::TempDir) {
        let mut stdin = journey.child.stdin.take().expect("stdin");
        let mut bytes = Vec::new();
        write_bootstrap(&mut bytes, frame).expect("encode the bootstrap");
        bytes.extend_from_slice(format!("{first}\n").as_bytes());
        stdin
            .write_all(&bytes)
            .expect("write the bootstrap and the first request");
        stdin.flush().unwrap();
        let mut stdout = BufReader::new(journey.child.stdout.take().expect("stdout"));
        let reply = read_reply(&mut stdout).expect("one typed reply");
        assert_eq!(reply, BootstrapReply::Ready, "the bootstrap is accepted");
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { return };
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        let Journey { home, child } = journey;
        (
            Self {
                child,
                stdin: Some(stdin),
                lines,
            },
            home,
        )
    }

    fn send(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("connection open");
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn response(&mut self, id: &str) -> Value {
        self.wait_for(id, |message| message["id"] == id)
    }

    fn direct(&mut self, tool: &str, params: &Value, decision: &str) -> Value {
        self.send(&json!({
            "jsonrpc":"2.0", "id":decision, "method":format!("_sudocode/a2a/{tool}"),
            "params":params
        }));
        let request = self.wait_for(tool, |msg| {
            msg["method"] == "session/request_permission" || msg["id"] == decision
        });
        assert_eq!(request["method"], "session/request_permission", "{request}");
        assert_eq!(request["params"]["sessionId"], params["sessionId"]);
        assert_eq!(request["params"]["toolCall"]["title"], tool);
        self.send(&json!({
            "jsonrpc":"2.0", "id":request["id"],
            "result":{"outcome":{"outcome":"selected","optionId":decision}}
        }));
        let response = self.response(decision);
        assert_eq!(
            response["result"]["isError"],
            decision == "reject_once",
            "{response}"
        );
        response["result"]["content"].clone()
    }

    fn wait_for(&mut self, label: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = self
                .lines
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no response to {label}"));
            let message: Value = serde_json::from_str(&line).expect("the child writes JSON-RPC");
            if matches(&message) {
                return message;
            }
        }
    }

    /// The host ends its side; the child exits once its sessions are closed.
    fn close(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.try_wait().expect("child status") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the child outlived its host connection"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn write_config(dir: &Path, base_url: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let config = json!({
        "auth_modes": {"api-key": {"anthropic": {"baseUrl": base_url, "apiKey": "unused"}}},
        "models": {"remote-test": {"alias": "remote-test", "name": "remote test", "input": ["text"],
            "providers": {"api-key": {"provider": "anthropic", "model": "claude-sonnet-4-6"}}}}
    });
    std::fs::write(dir.join("sudocode.json"), config.to_string()).unwrap();
}

/// Keep the address on disk while only the peer changes its live registration.
/// Neither a directory scan nor a constant offline result can pass both reads.
fn check_managed_directory(
    child: &mut Served,
    sid: &str,
    actor: &str,
    peer: &node_home::StreamActor,
) {
    let params = json!({"sessionId":sid});
    let denied = child.direct("agent_list", &params, "reject_once");
    assert!(denied.as_str().unwrap().contains("reject_once"));
    let client = peer.dial();
    let call = |method: &str, input: Value| {
        let payload = serde_json::to_vec(&input).unwrap();
        let reply = client.call(method, &payload, "").unwrap();
        let envelope: Value = serde_json::from_slice(&reply).unwrap();
        envelope["result"].clone()
    };
    let instance = call(
        "agent_runtime_register_v1",
        json!({
            "name":peer.name,
            "connection_id":"7371e288-6aec-49c7-bd15-18365277fd6a",
            "registration_id":"03b8dc06-925c-4a02-a1b7-3106b2fd3dd5"
        }),
    );
    assert!(instance.is_object());
    let mut check = |active: bool| {
        let content = child.direct("agent_list", &params, "allow_once");
        let result: Value = serde_json::from_str(content.as_str().unwrap()).unwrap();
        let rows = result["agents"].as_array().unwrap();
        assert!(rows.iter().all(|row| row["name"] != actor));
        let row = rows.iter().find(|row| row["name"] == peer.name).unwrap();
        assert_eq!(row["active"], active, "{result}");
    };
    check(true);
    let removed = call("agent_runtime_unregister_v1", json!({"instance":instance}));
    assert_eq!(removed, true);
    check(false);
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn a_managed_child_serves_its_sessions_on_its_daemon() {
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").expect("set NEXUS_A2A_TEST_ENDPOINT");
    let bundle = std::env::var("NEXUS_A2A_TEST_CERT_DIR").expect("set NEXUS_A2A_TEST_CERT_DIR");
    let credential = AgentCredential::load(&bundle).expect("the session bundle");
    let agent = credential.agent.clone();
    let client = Config {
        endpoint: endpoint.clone(),
        agent: credential.agent,
        tls: credential.tls,
    }
    .connect()
    .expect("the test's own connection");
    // What the daemon holds, read over the same credential but outside the child.
    let daemon: Arc<dyn FsBackend> = Arc::new(NexusVfsFsBackend::from_arc_mtls(
        client,
        String::new(),
        "root",
    ));
    let fresh = format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let workspace = format!("/managed-child-{fresh}/workspace");
    let aimed = |journey: &Journey| {
        let mut frame = journey.bootstrap();
        frame.descriptor.pid = format!("managed-child-{fresh}");
        frame.descriptor.name.clone_from(&agent);
        frame
            .descriptor
            .labels
            .insert("model".into(), "remote-test".into());
        frame.connection = BootstrapConnection {
            endpoint: endpoint.clone(),
            credential_directory: PathBuf::from(&bundle),
            peer_storage: PeerStorage::Legacy,
        };
        frame.workspace_vfs_root.clone_from(&workspace);
        let shell = journey.home.path().join("shell");
        std::fs::create_dir_all(&shell).unwrap();
        frame.shell_root = Some(shell);
        frame
    };
    let sessions = || {
        daemon
            .readdir("/sessions")
            .map_or(0, |entries| entries.len())
    };

    // A workspace the daemon does not answer for starts nothing, not even a
    // sessions root.
    let before = sessions();
    let journey = Journey::start();
    let frame = aimed(&journey);
    assert_refusal(
        journey.refuse(Some(&frame)),
        BootstrapFailure::ContextRefused,
    );
    assert_eq!(
        sessions(),
        before,
        "a refused child creates no session storage"
    );

    // Served: the first request rides in the bootstrap's buffer.
    daemon.create_dir_all(&workspace).unwrap();
    let journey = Journey::start();
    write_config(&journey.home.path().join("config"), "nexus:///model");
    let frame = aimed(&journey);
    let shell = frame.shell_root.clone().unwrap();
    let initialize = json!({"jsonrpc": "2.0", "id": "init", "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}});
    let (mut served, home) = Served::start(journey, &frame, &initialize);
    let init = served.response("init");
    assert!(
        init.get("result").is_some(),
        "the buffered request is answered: {init}"
    );
    served.send(
        &json!({"jsonrpc": "2.0", "id": "new", "method": "session/new",
        "params": {"cwd": shell.to_string_lossy(), "mcpServers": []}}),
    );
    let created = served.response("new");
    let session_id = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new: {created}"))
        .to_owned();
    assert!(
        daemon
            .exists(&format!("/sessions/{session_id}/transcript.jsonl"))
            .unwrap(),
        "the child's transcript lives on the daemon"
    );
    send_from_managed_child(&mut served, &session_id, &agent);
    assert!(
        !shell.join(".scode").exists() && !home.path().join(".scode").exists(),
        "nothing is stored on the child's local disk"
    );
    let status = served.close();
    assert!(
        status.success(),
        "a host-closed child with confirmed cleanup exits cleanly: {status}"
    );
}

fn send_from_managed_child(served: &mut Served, session_id: &str, agent: &str) {
    let peer = node_home::StreamActor::fixture("NEXUS_A2A_MANAGED_STREAM_PEER");
    let fs = NexusVfsFsBackend::from_arc_mtls(peer.dial(), String::new(), "root");
    let recipient = runtime::mailbox::Mailbox::daemon_absolute(Arc::new(fs), peer.name.clone())
        .with_authenticated_senders(true);
    recipient.ensure_presence().unwrap();
    check_managed_directory(served, session_id, agent, &peer);
    let body = "managed child directory to exact peer";
    let send = json!({
        "sessionId":session_id, "to":format!("peer:{}", peer.name),
        "message":body, "summary":"managed presence"
    });
    served.direct("send", &send, "allow_once");
    let received = recipient.read_conversation(agent).unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].from, agent);
    assert_eq!(received[0].to, peer.name);
    assert_eq!(received[0].body, body);
    eprintln!("MANAGED_DIRECTORY_OK legacy denied=1 online=1 offline=1 exact_send=1");
}

#[test]
#[ignore = "requires the original managed daemon before storage activation"]
fn a_managed_stream_requires_storage_activation() {
    let actor = node_home::StreamActor::fixture("NEXUS_A2A_MANAGED_STREAM_CHILD");
    let daemon = NexusVfsFsBackend::from_arc_mtls(actor.dial(), String::new(), "root");
    // Prove this exact credential can already read and write on this leader.
    let workspace = stream_workspace(&actor);
    daemon.create_dir_all(&workspace).unwrap();
    assert!(daemon.stat(&workspace).unwrap().is_dir);
    let observer = Arc::new(actor.mailbox());
    let Err(error) = observer.try_receive() else {
        panic!("unexpected seat response before the storage upgrade");
    };
    assert_eq!(error, "stream receiver claim: Unknown");
    assert!(daemon.stat(&workspace).unwrap().is_dir);
    eprintln!("MANAGED_PEER_BEFORE_UPGRADE_OK writable=1 receiver=unknown");
}

fn stream_workspace(actor: &node_home::StreamActor) -> String {
    format!("/managed-stream-{}/workspace", actor.name)
}

fn stream_child(
    actor: &node_home::StreamActor,
    vars: &[(&str, &str)],
) -> (Journey, ManagedBootstrap) {
    let journey = Journey::start_with_env(vars);
    let mut frame = journey.bootstrap();
    frame.descriptor.name.clone_from(&actor.name);
    frame
        .descriptor
        .labels
        .insert("model".into(), "remote-test".into());
    frame.connection = BootstrapConnection {
        endpoint: actor.endpoint.clone(),
        credential_directory: actor.bundle.clone(),
        peer_storage: PeerStorage::VfsStreamV1,
    };
    frame.workspace_vfs_root = stream_workspace(actor);
    let shell = journey.home.path().join("shell");
    std::fs::create_dir_all(&shell).unwrap();
    frame.shell_root = Some(shell);
    (journey, frame)
}

fn open_stream_session(
    journey: Journey,
    frame: &ManagedBootstrap,
) -> (Served, tempfile::TempDir, String) {
    write_config(&journey.home.path().join("config"), "nexus:///model");
    // An ACP controller must not take over a managed agent's peer input.
    let initialize = json!({"jsonrpc":"2.0","id":"init","method":"initialize",
    "params":{"protocolVersion":1,"clientCapabilities":{"_meta":{"sudocode":{
        "peerInput":{"version":3,"ackEncoding":"scode-ack-v2"}
    }}}}});
    let (mut served, home) = Served::start(journey, frame, &initialize);
    let init = served.response("init");
    assert!(init["result"]["_meta"]["sudocode"]["peerInput"].is_null());
    assert_eq!(init["result"]["_meta"]["sudocode"]["sessionFork"], false);
    served.send(&json!({"jsonrpc":"2.0","id":"new","method":"session/new",
        "params":{"cwd":frame.shell_root.as_ref().unwrap(),"mcpServers":[]}}));
    let created = served.response("new");
    let sid = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new: {created}"))
        .to_owned();
    (served, home, sid)
}

#[test]
#[ignore = "requires the authenticated daemon from run-managed-subprocess.sh"]
fn a_managed_child_commits_only_its_provisioned_peer_stream() {
    use node_home::{peer_envelope, StreamActor, STREAM_EXPERIMENT};
    use runtime::zone_context::ENV_NEXUS_RESOURCE_SCOPE as SCOPE;

    let actor = StreamActor::fixture("NEXUS_A2A_MANAGED_STREAM_CHILD");
    let peer = StreamActor::fixture("NEXUS_A2A_MANAGED_STREAM_PEER");
    assert_ne!(actor.name, peer.name);
    let refuse = |journey: Journey, frame: ManagedBootstrap, reason: &str| {
        let result = journey.refuse(Some(&frame));
        assert!(result.2.contains(reason), "wrong refusal: {}", result.2);
        assert_refusal(result, BootstrapFailure::ContextRefused);
    };
    let (journey, frame) = stream_child(&actor, &[(STREAM_EXPERIMENT.0, "0")]);
    refuse(journey, frame, "requires experimental.vfsPeerStreams");
    let (journey, frame) = stream_child(&actor, &[STREAM_EXPERIMENT, (SCOPE, "{}")]);
    refuse(journey, frame, "unrestricted authenticated peer transport");
    let (journey, mut frame) = stream_child(&actor, &[STREAM_EXPERIMENT]);
    frame.descriptor.labels.insert(SCOPE.into(), "{}".into());
    refuse(journey, frame, "cannot widen a descriptor scope");

    // An independent receiver owns the pending frame across the first child.
    let daemon = NexusVfsFsBackend::from_arc_mtls(actor.dial(), String::new(), "root");
    assert!(daemon.stat(&stream_workspace(&actor)).unwrap().is_dir);
    let observer = Arc::new(actor.mailbox());
    let owner = observer.try_receive().unwrap().unwrap();
    let peer_mail = peer.mailbox();
    let body = "PARITY_SCENARIO:single_turn_text managed offline input";
    peer_mail
        .send(peer_envelope(&peer.name, &actor.name, body))
        .unwrap();
    let pending = || {
        let page = owner.unread_frames(&peer.name).unwrap();
        assert_eq!(page.start(), 0);
        assert_eq!(page.frames().len(), 1);
    };
    pending();
    let (journey, frame) = stream_child(&actor, &[STREAM_EXPERIMENT]);
    let (mut first, _home, sid) = open_stream_session(journey, &frame);
    check_managed_directory(&mut first, &sid, &actor.name, &peer);
    eprintln!("MANAGED_DIRECTORY_OK stream denied=1 online=1 offline=1");
    assert!(first.close().success());
    pending();
    drop(owner);

    // No prompt, inbox read or controller acknowledgement. The hosted agent
    // confirms the native input before advertising the verified user chunk.
    let (journey, frame) = stream_child(&actor, &[STREAM_EXPERIMENT]);
    let (mut child, _home, sid) = open_stream_session(journey, &frame);
    let notification = child.wait_for("managed peer input", |msg| {
        msg["method"] == "session/update" && msg["params"]["_meta"]["sudocode"]["a2a"].is_object()
    });
    let params = &notification["params"];
    assert_eq!(params["sessionId"], sid);
    let source = &params["_meta"]["sudocode"]["a2a"];
    assert_eq!(source["verified"], true);
    assert_eq!(source["from"], peer.name);
    let text = params["update"]["content"]["text"].as_str().unwrap();
    assert!(text.contains(body), "{notification}");
    assert!(observer.try_receive().unwrap().is_none());
    let history = format!("/sessions/{sid}/transcript.jsonl");
    assert!(daemon.exists(&history).unwrap());
    assert!(child.close().success());
    actor.assert_handoff(&peer, 1);
    // The stream view filters the caller's own writes. Check the physical
    // frame independently and prove consumption itself sent no reply.
    let path = observer.transcript_path(&peer.name);
    assert_eq!(path, peer_mail.transcript_path(&actor.name));
    assert!(daemon.is_append_stream(&path).unwrap());
    let (bytes, next, eof) = daemon.tail_read(&path, 0, 0).unwrap();
    assert!(!eof);
    assert_eq!(next, 1);
    let frame = runtime::agent_mailbox::MailboxEnvelope::from_bytes(&bytes).unwrap();
    assert_eq!(frame.from, peer.name);
    assert_eq!(frame.to, actor.name);
    assert_eq!(frame.body, body);
    assert!(frame.send_id.is_some());
    assert!(daemon.tail_read(&path, next, 0).unwrap().2);
    let received = observer.read_conversation(&peer.name).unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].send_id, frame.send_id);
    let replies = peer_mail.read_conversation(&actor.name).unwrap();
    assert_eq!(replies.len(), 0);
    eprintln!("MANAGED_PEER_STREAM_OK scoped_refusals=2 disabled=1 offline=1 position=1");
}

/// One field of `/proc/<pid>/status`, in KiB (Linux only).
fn status_kib(pid: u32, field: &str) -> u64 {
    proc_kib(pid, "status", field)
}

/// One `/proc/<pid>/<file>` field in KiB: `status` for RSS, `smaps_rollup`
/// for the proportional and private memory that RSS overcounts by the
/// binary's shared pages.
fn proc_kib(pid: u32, file: &str, field: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/{file}"))
        .expect("read the process status")
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or_else(|| panic!("no {field} for {pid}"))
}

fn millis(samples: &mut [f64]) -> Value {
    samples.sort_by(f64::total_cmp);
    let at = |percent: usize| samples[(samples.len() - 1) * percent / 100];
    json!({"p50": at(50), "p95": at(95), "max": at(100)})
}

/// The managed-child route's cost on its daemon: memory per active agent,
/// start-up time, and the storage round trip every session and tool pays.
/// Prints one `MEASURE` JSON line; the harness runs it with release builds.
#[test]
#[ignore = "measurement; run by the cost-measurement harness"]
#[allow(clippy::too_many_lines)] // one measured fleet of children on one daemon
fn measure_managed_child_cost() {
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").expect("set NEXUS_A2A_TEST_ENDPOINT");
    let bundle = std::env::var("NEXUS_A2A_TEST_CERT_DIR").expect("set NEXUS_A2A_TEST_CERT_DIR");
    let daemon_pid: u32 = std::env::var("NEXUS_A2A_DAEMON_PID")
        .expect("set NEXUS_A2A_DAEMON_PID")
        .parse()
        .expect("a daemon pid");
    let credential = AgentCredential::load(&bundle).expect("the session bundle");
    let agent = credential.agent.clone();
    let client = Config {
        endpoint: endpoint.clone(),
        agent: credential.agent,
        tls: credential.tls,
    }
    .connect()
    .expect("the measurement's own connection");
    let daemon: Arc<dyn FsBackend> = Arc::new(NexusVfsFsBackend::from_arc_mtls(
        client,
        String::new(),
        "root",
    ));
    let fresh = format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let initialize = json!({"jsonrpc": "2.0", "id": "init", "method": "initialize",
        "params": {"protocolVersion": 1, "clientCapabilities": {}}});
    let daemon_idle = status_kib(daemon_pid, "VmRSS:");
    let (mut to_ready, mut to_session) = (Vec::new(), Vec::new());
    let mut children = Vec::new();
    let mut points = Vec::new();
    for n in 1..=8 {
        let workspace = format!("/measure-{fresh}-{n}/workspace");
        daemon.create_dir_all(&workspace).unwrap();
        let started = Instant::now();
        let journey = Journey::start();
        write_config(&journey.home.path().join("config"), "nexus:///model");
        let mut frame = journey.bootstrap();
        frame.descriptor.pid = format!("measure-{fresh}-{n}");
        frame.descriptor.name.clone_from(&agent);
        frame
            .descriptor
            .labels
            .insert("model".into(), "remote-test".into());
        frame.connection = BootstrapConnection {
            endpoint: endpoint.clone(),
            credential_directory: PathBuf::from(&bundle),
            peer_storage: PeerStorage::Legacy,
        };
        frame.workspace_vfs_root = workspace;
        let shell = journey.home.path().join("shell");
        std::fs::create_dir_all(&shell).unwrap();
        frame.shell_root = Some(shell.clone());
        let (mut served, home) = Served::start(journey, &frame, &initialize);
        to_ready.push(started.elapsed().as_secs_f64() * 1000.0);
        assert!(served.response("init").get("result").is_some());
        served.send(
            &json!({"jsonrpc": "2.0", "id": "new", "method": "session/new",
            "params": {"cwd": shell.to_string_lossy(), "mcpServers": []}}),
        );
        let created = served.response("new");
        assert!(
            created["result"]["sessionId"].is_string(),
            "session/new: {created}"
        );
        to_session.push(started.elapsed().as_secs_f64() * 1000.0);
        children.push((served, home));
        if [1, 4, 8].contains(&n) {
            let rss: Vec<u64> = children
                .iter()
                .map(|(served, _)| status_kib(served.child.id(), "VmRSS:"))
                .collect();
            let hwm: Vec<u64> = children
                .iter()
                .map(|(served, _)| status_kib(served.child.id(), "VmHWM:"))
                .collect();
            let pss: Vec<u64> = children
                .iter()
                .map(|(served, _)| proc_kib(served.child.id(), "smaps_rollup", "Pss:"))
                .collect();
            let private: Vec<u64> = children
                .iter()
                .map(|(served, _)| {
                    proc_kib(served.child.id(), "smaps_rollup", "Private_Clean:")
                        + proc_kib(served.child.id(), "smaps_rollup", "Private_Dirty:")
                })
                .collect();
            points.push(json!({"agents": n,
                "child_rss_kib": rss, "child_hwm_kib": hwm,
                "child_pss_kib": pss, "child_private_kib": private,
                "daemon_rss_kib": status_kib(daemon_pid, "VmRSS:")}));
        }
    }
    let file = format!("/measure-{fresh}-1/workspace/latency.bin");
    let payload = vec![7_u8; 1024];
    let (mut writes, mut reads, mut stats) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..200 {
        let op = Instant::now();
        daemon.write(&file, &payload).unwrap();
        writes.push(op.elapsed().as_secs_f64() * 1000.0);
        let op = Instant::now();
        assert_eq!(daemon.read(&file).unwrap().len(), 1024);
        reads.push(op.elapsed().as_secs_f64() * 1000.0);
        let op = Instant::now();
        daemon.stat(&file).unwrap();
        stats.push(op.elapsed().as_secs_f64() * 1000.0);
    }
    println!(
        "MEASURE {}",
        json!({"route": "managed-child", "daemon_idle_rss_kib": daemon_idle, "points": points,
            "ready_ms": millis(&mut to_ready), "session_new_ms": millis(&mut to_session),
            "write_1k_ms": millis(&mut writes), "read_1k_ms": millis(&mut reads),
            "stat_ms": millis(&mut stats)})
    );
    for (served, _home) in children {
        assert!(served.close().success(), "a measured child exits cleanly");
    }
}
