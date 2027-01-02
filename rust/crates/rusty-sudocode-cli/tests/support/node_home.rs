//! A machine attached to a Nexus node, as a spawned `scode` sees it.
//!
//! `scode` finds its node only through `<home>/.nexus/run/node.json` and picks
//! its credential from the record's `agents_dir` by its own agent name. A test
//! gives each child process its own home holding such a record, and pins the
//! child's agent name in its workspace, so the child attaches exactly the way a
//! session on a real machine does: no environment switch, no shortcut.
//!
//! Included with `#[path = "support/node_home.rs"] mod node_home;`. Each test
//! binary that includes it uses only some of these helpers.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// A temporary home whose node record points at `endpoint` and whose
/// `agents_dir` holds the installed credential bundles. Removed on drop.
pub struct NodeHome {
    root: PathBuf,
}

impl NodeHome {
    /// Publish a node record for `endpoint` and lay out `agent`'s credential,
    /// copied from the minted bundle directory `bundle`.
    ///
    /// `endpoint` may carry a scheme (the harness dials `https://host:port`);
    /// the record holds `host:port`, which is what a node owner publishes.
    #[must_use]
    pub fn new(label: &str, endpoint: &str, agent: &str, bundle: &Path) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let root = std::env::temp_dir().join(format!(
            "scode-node-home-{label}-{}-{nanos}",
            std::process::id()
        ));
        let agents_dir = root.join("agents");
        let run = root.join(".nexus").join("run");
        std::fs::create_dir_all(&run).expect("create the node record directory");
        let host_port = endpoint
            .split_once("://")
            .map_or(endpoint, |(_, rest)| rest);
        let record = serde_json::json!({
            "version": 1,
            "endpoint": host_port,
            "agents_dir": agents_dir.to_string_lossy(),
            "role": "founder",
            "zone": "sharedzone",
        });
        std::fs::write(run.join("node.json"), record.to_string()).expect("write node.json");
        let home = Self { root };
        home.install_credential(agent, bundle);
        home
    }

    /// Install another identity on this node without relabeling its credential.
    pub fn install_credential(&self, agent: &str, bundle: &Path) {
        let manifest: serde_json::Value = serde_json::from_slice(
            &std::fs::read(bundle.join("credential.json")).expect("read the credential identity"),
        )
        .expect("parse the credential identity");
        assert_eq!(manifest["agent"].as_str(), Some(agent));
        let credential = self.root.join("agents").join(agent);
        std::fs::create_dir_all(&credential).expect("create the credential directory");
        for entry in std::fs::read_dir(bundle)
            .unwrap_or_else(|e| panic!("read the minted bundle {}: {e}", bundle.display()))
        {
            let entry = entry.expect("read a bundle entry");
            if entry.file_type().expect("bundle entry type").is_file() {
                std::fs::copy(entry.path(), credential.join(entry.file_name()))
                    .expect("copy a bundle file");
            }
        }
    }

    /// The child's `HOME` and `USERPROFILE`, so it resolves this record.
    #[must_use]
    pub fn env(&self) -> [(&'static str, String); 2] {
        let home = self.root.to_string_lossy().into_owned();
        [("HOME", home.clone()), ("USERPROFILE", home)]
    }

    pub fn provision_streams(&self) {
        provision_streams(&self.root);
    }
}

pub const STREAM_EXPERIMENT: (&str, &str) = ("SUDOCODE_EXPERIMENT_VFS_PEER_STREAMS", "1");

/// Opt the client in through settings independently of the owner's record.
pub fn enable_streams(workspace: &Path) {
    let path = workspace.join(".nexus/sudocode/settings.json");
    let mut settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    settings["experimental"]["vfsPeerStreams"] = serde_json::json!(true);
    std::fs::write(path, settings.to_string()).unwrap();
}

/// Mark only a disposable home whose identities were minted for a fresh pair.
pub fn provision_streams(home: &Path) {
    let path = home.join(".nexus/run/node.json");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(record["version"], 1);
    record["version"] = serde_json::json!(2);
    record["peer_storage"] = serde_json::json!("vfs-stream-v1");
    std::fs::write(path, record.to_string()).unwrap();
}

#[must_use]
pub fn peer_envelope(from: &str, to: &str, body: &str) -> runtime::agent_mailbox::MailboxEnvelope {
    runtime::agent_mailbox::MailboxEnvelope {
        send_id: None,
        delivery: runtime::turn_input::InputDelivery::Steer,
        from: from.into(),
        to: to.into(),
        body: body.into(),
        summary: None,
        timestamp: 0,
        color: None,
        kind: runtime::agent_mailbox::kinds::MESSAGE.into(),
        request_id: None,
    }
}

/// An independent authenticated reader, never shared with the child under test.
pub struct StreamActor {
    pub name: String,
    pub endpoint: String,
    pub bundle: PathBuf,
}

impl StreamActor {
    #[must_use]
    pub fn fixture(variable: &str) -> Self {
        let bundle = std::env::var(variable).expect("minted stream fixture");
        Self {
            name: runtime::nexus_mailbox::AgentCredential::load(&bundle)
                .unwrap()
                .agent,
            endpoint: std::env::var("NEXUS_A2A_TEST_ENDPOINT").unwrap(),
            bundle: PathBuf::from(bundle),
        }
    }

    #[must_use]
    pub fn peer_fixture(variable: &str) -> Self {
        let mut peer = Self::fixture(variable);
        if let Ok(other) = std::env::var("NEXUS_A2A_TEST_PEER_ENDPOINT") {
            assert_ne!(peer.endpoint, other, "cross-node peers must be distinct");
            peer.endpoint = other;
        }
        peer
    }

    #[must_use]
    pub fn dial(&self) -> std::sync::Arc<nexus_vfs_client::NexusVfsClient> {
        let credential =
            runtime::nexus_mailbox::AgentCredential::load(&self.bundle.to_string_lossy()).unwrap();
        runtime::nexus_mailbox::Config {
            endpoint: self.endpoint.clone(),
            agent: credential.agent,
            tls: credential.tls,
        }
        .connect()
        .unwrap()
    }

    #[must_use]
    pub fn mailbox(&self) -> runtime::mailbox::Mailbox {
        let backend = runtime::fs_backend::NexusVfsFsBackend::from_arc_mtls(
            self.dial(),
            String::new(),
            "root",
        );
        runtime::mailbox::Mailbox::over_migrated_nexus(
            std::sync::Arc::new(backend),
            self.name.clone(),
        )
    }

    #[must_use]
    pub fn via(&self, node: &Self) -> Self {
        Self {
            name: self.name.clone(),
            endpoint: node.endpoint.clone(),
            bundle: self.bundle.clone(),
        }
    }

    pub fn assert_handoff(&self, peer: &Self, expected: u64) {
        let owner = self.claim_at(&peer.name, expected);
        if self.endpoint == peer.endpoint {
            return;
        }
        // Keep the same client identity across both nodes. An independent
        // receiver there must be excluded until the first one releases.
        let other = self.via(peer);
        assert!(std::sync::Arc::new(other.mailbox())
            .try_receive()
            .unwrap()
            .is_none());
        drop(owner);
        drop(other.claim_at(&peer.name, expected));
        eprintln!("VFS_CROSS_NODE_HANDOFF_OK position={expected}");
    }

    // Exercise both lock protocols on one identity. A legacy claimant must
    // never open the transcript while it owns the seat on a converted store.
    #[must_use]
    pub fn mixed_handoff(
        &self,
        peer: &Self,
        expected: u64,
        workspace: &Path,
    ) -> runtime::mailbox::MailboxReceiver {
        use runtime::mailbox::{CommitOutcome, CommitRefusalReason, Mailbox};
        use std::sync::{Arc, Barrier};

        let remote = self.via(peer).dial();
        let legacy = Mailbox::over_nexus_mtls(Arc::clone(&remote), self.name.clone(), "", "root");
        let scratch = workspace.join("legacy-outbox");
        std::fs::create_dir(&scratch).unwrap();
        let outbox = runtime::send_outbox::SendOutbox::new(scratch);
        let legacy = Arc::new(legacy.with_outbox(outbox.clone()));
        let streams = Arc::new(self.mailbox());

        // Hold both results until the two calls finish. Dropping the winner
        // on its worker would allow a second, sequential grant.
        let start = Barrier::new(2);
        let (old, new) = std::thread::scope(|scope| {
            let old = scope.spawn(|| {
                start.wait();
                legacy.try_receive().unwrap()
            });
            start.wait();
            let new = streams.try_receive().unwrap();
            (old.join().unwrap(), new)
        });
        assert_ne!(old.is_some(), new.is_some(), "expected exactly one owner");
        let winner = if old.is_some() { "legacy" } else { "stream" };
        drop((old, new));

        // Pin the original Lock wire address independently of both clients.
        // Save its grant to deliver a late renewal and release after handoff.
        let path = format!("/agents/{}/receiver.lock", self.name);
        let grant = remote.lock(&path, "", 30_000, "").unwrap().unwrap();
        assert!(streams.try_receive().unwrap().is_none());
        assert!(remote.unlock(&path, &grant, "").unwrap());

        let owner = self.claim_at(&peer.name, expected);
        assert!(remote.lock(&path, &grant, 30_000, "").unwrap().is_none());
        assert!(!remote.unlock(&path, &grant, "").unwrap());
        assert!(legacy.try_receive().unwrap().is_none());
        assert_eq!(
            legacy.commit_through(&peer.name, 0, 1).unwrap(),
            CommitOutcome::Refused(CommitRefusalReason::LeaseLost)
        );
        assert_eq!(owner.unread_frames(&peer.name).unwrap().start(), expected);
        drop(owner);

        // The previous owner is now gone. A real legacy grant must not
        // authorize a read from offset zero or a separate register commit.
        let old = legacy.try_receive().unwrap().expect("released receiver");
        assert!(streams.try_receive().unwrap().is_none());
        let read = old.unread_frames(&peer.name).expect_err("legacy replay");
        let write = old.commit_through(&peer.name, 0..1, None).unwrap_err();
        for error in [read, write] {
            assert!(error.contains("legacy reader requires"), "{error}");
        }
        // Both RPCs must return a permanent refusal. The caller's send_id
        // alone does not identify a request at the storage layer.
        let mut message = peer_envelope(&self.name, &peer.name, "old writer");
        message.send_id = Some("legacy-id".into());
        let log = legacy.transcript_path(&peer.name);
        for error in [
            remote.write(&log, message.to_bytes(), "").unwrap_err(),
            remote
                .stream_write(&log, message.to_bytes(), "")
                .unwrap_err(),
        ] {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains("requires an idempotent append"));
        }
        let error = legacy.send(message).unwrap_err();
        assert!(error.contains("requires an idempotent append"), "{error}");
        assert_eq!(outbox.list().unwrap().len(), 0);
        assert_eq!(remote.stat(&log, "").unwrap().size, expected);
        drop(old);
        let owner = self.claim_at(&peer.name, expected);
        let nodes = if self.endpoint == peer.endpoint { 1 } else { 2 };
        eprintln!(
            "VFS_MIXED_HANDOFF_OK nodes={nodes} position={expected} owners=1 stale=2 winner={winner} guarded=2 unkeyed=3 queued=0"
        );
        owner
    }

    fn claim_at(&self, peer: &str, expected: u64) -> runtime::mailbox::MailboxReceiver {
        let mailbox = std::sync::Arc::new(self.mailbox());
        let owner = mailbox
            .try_receive()
            .unwrap()
            .expect("child released its receiver");
        let page = owner.unread_frames(peer).unwrap();
        assert_eq!(page.start(), expected, "durable position after child exit");
        assert!(page.frames().is_empty(), "consumed input must stay retired");
        let register =
            runtime::mailbox::InboxConvention::new("").reader_path(&self.name, peer, &self.name);
        let inspect = self.dial();
        for path in [&register, &format!("{register}.seen")] {
            assert_eq!(
                inspect.stat(path, "").err().map(|e| e.kind()),
                Some(std::io::ErrorKind::NotFound),
                "unexpected legacy state at {path}"
            );
        }
        owner
    }
}

impl Drop for NodeHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Write a credential bundle for `agent` under `agents_dir` whose PEMs parse
/// but are trusted by no node: a fresh self-signed certificate serves as CA and
/// client certificate alike. It gets a session as far as dialling, which is
/// all a test of an unreachable node needs.
pub fn write_untrusted_credential(agents_dir: &Path, agent: &str) {
    let bundle = agents_dir.join(agent);
    std::fs::create_dir_all(&bundle).expect("create the credential directory");
    let issued = rcgen::generate_simple_self_signed(vec![agent.to_string()])
        .expect("generate a self-signed certificate");
    let cert = issued.cert.pem();
    std::fs::write(bundle.join("ca.pem"), &cert).expect("write ca.pem");
    std::fs::write(bundle.join("agent.pem"), &cert).expect("write agent.pem");
    std::fs::write(
        bundle.join("agent-key.pem"),
        issued.signing_key.serialize_pem(),
    )
    .expect("write agent-key.pem");
    let manifest = serde_json::json!({
        "version": 1,
        "agent": agent,
        "server_name": "nexus-node",
        "ca": "ca.pem",
        "cert": "agent.pem",
        "key": "agent-key.pem",
    });
    std::fs::write(bundle.join("credential.json"), manifest.to_string())
        .expect("write credential.json");
}

/// Inspect the complete private test tree, including its HOME and config home.
/// Do not follow symlinks out of the fixture into unrelated workspaces.
pub fn assert_no_disk_mailboxes_below(root: &Path) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).expect("inspect the private fixture tree") {
            let entry = entry.expect("inspect a fixture entry");
            let name = entry.file_name();
            assert!(
                name != ".sudocode-inbox" && name != "local-mailbox",
                "unexpected disk mailbox at {}",
                entry.path().display()
            );
            if entry.file_type().expect("fixture entry type").is_dir() {
                pending.push(entry.path());
            }
        }
    }
}

/// Pin the agent name a session started in `workspace` answers to.
///
/// On a node the session's identity is its own resolved name, and the node
/// record's credential must be minted for exactly that name.
pub fn pin_agent_name(workspace: &Path, agent: &str) {
    let dir = workspace.join(".nexus").join("sudocode");
    std::fs::create_dir_all(&dir).expect("create the project settings directory");
    let path = dir.join("settings.json");
    let mut settings = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    settings["agentName"] = serde_json::Value::String(agent.to_string());
    std::fs::write(&path, settings.to_string()).expect("write the project settings");
}
