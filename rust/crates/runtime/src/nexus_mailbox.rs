//! Nexus-backed A2A mailbox - the standalone counterpart to the
//! workspace-local conversation transcript
//! ([`crate::mailbox::Mailbox::workspace_local`]).
//!
//! The machine owner selects the storage contract for the pair transcripts.
//! Credentials can arrive later without changing that selection. A client
//! setting alone must never reinterpret a legacy reader's history.

use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use a2a::PeerStorage;
use nexus_vfs_client::NexusVfsClient;

use crate::experiments::{self, Experiment};

/// A host declaration selects storage only when this client also opted in.
pub(crate) fn check_peer_storage(storage: PeerStorage) -> Result<(), String> {
    if storage.is_legacy() {
        return Ok(());
    }
    require_stream_opt_in(experiments::is_enabled(Experiment::VfsPeerStreams))
}

fn require_stream_opt_in(enabled: bool) -> Result<(), String> {
    if !enabled {
        return Err("requires experimental.vfsPeerStreams for VFS peer storage".into());
    }
    Ok(())
}

/// A new version makes older readers refuse a converted namespace.
const NODE_RECORD_VERSION: u32 = 1;
const STREAM_RECORD_VERSION: u32 = 2;

/// `<home>/.nexus/run/node.json`: where this machine's Nexus node is and where
/// its agent credentials live.
///
/// The node owner publishes it once the node is verified; `scode` only reads
/// it. Its presence is what attaches a machine to a node, so there is no other
/// switch: no environment variable, no working-directory lookup.
#[must_use]
pub fn node_record_path() -> Option<PathBuf> {
    crate::user_paths::home_dir().map(|home| home.join(".nexus").join("run").join("node.json"))
}

/// Presence reserves the node namespace even for a dangling or unreadable path.
/// It does not establish valid configuration, credentials or a live connection.
#[must_use]
#[inline]
pub fn node_record_present() -> bool {
    node_record_path().is_some_and(|path| {
        !std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    })
}

/// Whether `agent` already holds a credential bundle under `agents_dir`.
#[must_use]
pub fn credential_present(agents_dir: &Path, agent: &str) -> bool {
    agents_dir
        .join(agent)
        .join(AgentCredential::MANIFEST)
        .is_file()
}

/// The words every missing-credential report carries, for callers that
/// classify a binding error.
pub const MISSING_CREDENTIAL_CAUSE: &str = "has no credential for agent";

/// The words a binding error carries while this machine's Box is still
/// confirming an Agent's credential.
pub const JOINING_CAUSE: &str = "is still confirming the credential for agent";

/// An issuance older than this marker never finished confirming.
const JOIN_MARKER_STALE: std::time::Duration = std::time::Duration::from_secs(180);

/// `<agents_dir>/.joining-<agent>`: written by the local Box owner for the
/// whole of an issuance, so no session uses a bundle before it is confirmed.
/// The service-host enrollment writes and removes the same name.
#[must_use]
pub fn joining_marker(agents_dir: &Path, agent: &str) -> PathBuf {
    agents_dir.join(format!(".joining-{agent}"))
}

/// Refuse a bundle whose issuance is unconfirmed: in progress, or interrupted.
fn unconfirmed_issuance(agents_dir: &Path, agent: &str) -> Option<String> {
    let marker = joining_marker(agents_dir, agent);
    let modified = match std::fs::metadata(&marker) {
        Ok(meta) => meta.modified().ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        // Fail closed: an unreadable marker may still guard an issuance.
        Err(error) => {
            return Some(format!(
                "cannot tell whether {} guards an unconfirmed credential ({error})",
                marker.display()
            ));
        }
    };
    let stale = modified
        .and_then(|time| time.elapsed().ok())
        .is_some_and(|age| age > JOIN_MARKER_STALE);
    Some(if stale {
        format!(
            "an earlier join for agent '{agent}' did not finish confirming its credential, \
             so it is not used until the node confirms it; the next session here, or \
             `scode setup --mode shared`, asks the node"
        )
    } else {
        format!("this machine's node {JOINING_CAUSE} '{agent}'; A2A starts when it finishes")
    })
}

/// The cause and the recovery for an Agent the node has not issued yet. One
/// text for tool results, `/status` and `scode setup --check`.
#[must_use]
pub fn missing_credential(agent: &str, bundle: &Path) -> String {
    // Keep the recovery near the front: PTY status lines with long temporary
    // paths (macOS) cut the tail.
    format!(
        "this machine's node {MISSING_CREDENTIAL_CAUSE} '{agent}' (expected at {}); ask \
         the node owner to mint '{agent}', or run `scode setup --mode shared` if it is this \
         workspace's own name. A running session picks it up without a restart",
        bundle.display()
    )
}

/// The fields of the node record `scode` reads. The record also names the
/// node's deployment role and zone, which are the node owner's concern.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct NodeRecord {
    version: u32,
    #[serde(default)]
    peer_storage: PeerStorage,
    /// `host:port`, dialled over mTLS.
    endpoint: String,
    /// Absolute directory holding one credential bundle per agent name.
    agents_dir: String,
}

impl NodeRecord {
    /// Read the machine's configured Box without selecting an Agent or dialing it.
    /// A present but unusable record is an error, never permission to create a
    /// replacement service. Agent credentials are checked by `Config` later.
    pub fn load() -> Result<Option<Self>, String> {
        let Some(path) = node_record_path() else {
            return Ok(None);
        };
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound && !node_record_present() =>
            {
                return Ok(None);
            }
            Err(error) => return Err(format!("read node record {}: {error}", path.display())),
        };
        let record: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("parse node record {}: {e}", path.display()))?;
        match (record.version, record.peer_storage) {
            (NODE_RECORD_VERSION, PeerStorage::Legacy) => {}
            (STREAM_RECORD_VERSION, PeerStorage::VfsStreamV1) => {
                experiments::is_enabled_at_startup(Experiment::VfsPeerStreams)
                    .and_then(require_stream_opt_in)
                    .map_err(|error| format!("node record {} {error}", path.display()))?;
            }
            _ => {
                return Err(format!(
                    "node record {} is version {} with unsupported peer storage; this scode reads version {NODE_RECORD_VERSION} or an owner-provisioned version {STREAM_RECORD_VERSION} with vfs-stream-v1",
                    path.display(),
                    record.version
                ));
            }
        }
        if record.endpoint.contains("://") {
            return Err(format!(
                "node record {}: endpoint must be host:port without a scheme, got {}",
                path.display(),
                record.endpoint
            ));
        }
        if !Path::new(&record.agents_dir).is_absolute() {
            return Err(format!(
                "node record {}: agents_dir must be an absolute path, got {}",
                path.display(),
                record.agents_dir
            ));
        }
        Ok(Some(record))
    }

    /// True only for an explicitly provisioned, supported stream namespace.
    #[must_use]
    pub fn uses_peer_streams(&self) -> bool {
        !self.peer_storage.is_legacy()
    }

    /// Configured mTLS target; this alone does not prove Agent authentication.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Directory holding one credential bundle per Agent name.
    #[must_use]
    pub fn agents_dir(&self) -> &Path {
        Path::new(&self.agents_dir)
    }
}

/// Resolved TLS material paths for an mTLS dial (all three mandatory - the
/// cluster serves mutual TLS, so a CA alone cannot authenticate the transport).
#[derive(Debug, Clone)]
pub struct TlsPaths {
    pub ca_pem: String,
    pub client_cert: String,
    pub client_key: String,
    pub server_name: String,
    /// The bundle directory these files were named by; its issuance marker
    /// sits beside it.
    pub bundle_dir: String,
}

/// A minted agent credential: the identity + mTLS material scode dials with.
///
/// `nexusd-cluster auth mint` writes one directory holding the PEMs plus a
/// `credential.json` manifest. The manifest is the source of truth for what the
/// bundle contains - the agent's name, the TLS server name to verify, and the
/// relative filenames of the three PEMs - so scode reads it rather than
/// re-spelling a filename layout that only the mint actually decides.
#[derive(Debug, Clone)]
pub struct AgentCredential {
    /// This agent's A2A name (the manifest records it; the node ultimately
    /// trusts the cert's SAN, so this is the same identity either way).
    pub agent: String,
    /// mTLS material resolved to absolute paths under the bundle dir.
    pub tls: TlsPaths,
}

/// On-disk shape of `credential.json` (`AgentCredential`, version 1). The `ca`,
/// `cert` and `key` fields are filenames relative to the bundle directory.
#[derive(Debug, serde::Deserialize)]
struct CredentialManifest {
    agent: String,
    server_name: String,
    ca: String,
    cert: String,
    key: String,
}

impl AgentCredential {
    /// Manifest filename inside a bundle directory.
    const MANIFEST: &'static str = "credential.json";

    /// Load a credential from its bundle directory or its `credential.json`
    /// path directly (the mint prints either; an operator copies whichever).
    ///
    /// # Errors
    /// Returns a message naming the path when the manifest is missing or
    /// malformed.
    pub fn load(path: &str) -> Result<Self, String> {
        let p = std::path::Path::new(path);
        let (manifest_path, dir) = if p.is_dir() {
            (p.join(Self::MANIFEST), p.to_path_buf())
        } else {
            let dir = p
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf();
            (p.to_path_buf(), dir)
        };
        let raw = std::fs::read_to_string(&manifest_path)
            .map_err(|e| format!("read credential manifest {}: {e}", manifest_path.display()))?;
        let manifest: CredentialManifest = serde_json::from_str(&raw)
            .map_err(|e| format!("parse credential manifest {}: {e}", manifest_path.display()))?;
        let join = |name: &str| dir.join(name).to_string_lossy().into_owned();
        Ok(Self {
            agent: manifest.agent,
            tls: TlsPaths {
                ca_pem: join(&manifest.ca),
                client_cert: join(&manifest.cert),
                client_key: join(&manifest.key),
                server_name: manifest.server_name,
                bundle_dir: dir.to_string_lossy().into_owned(),
            },
        })
    }
}

/// How this session reaches its machine's node: where to dial and who it is.
///
/// Built by [`Config::from_node_record`], which answers `Ok(None)` when the
/// machine has no node and fails loud on a record that is present but unusable,
/// never silently degrading to the disk namespace.
#[derive(Debug, Clone)]
pub struct Config {
    /// gRPC target (`host:port`) - where to dial.
    pub endpoint: String,
    /// This agent's own A2A name, from the credential.
    pub agent: String,
    /// mTLS material from the credential; the cluster serves mutual TLS only.
    pub tls: TlsPaths,
}

impl Config {
    /// Resolve this machine's node for `agent` from [`node_record_path`].
    ///
    /// `Ok(None)` when there is no record: the machine has no node. Every other
    /// problem is an error naming the file at fault, because a present record
    /// means the machine has joined a node and the disk namespace is no longer
    /// where its peers are.
    ///
    /// # Errors
    /// The record is unreadable, malformed, of another version, has an endpoint
    /// with a scheme or a relative `agents_dir`; or `agent` has no credential
    /// there, or the credential belongs to another agent.
    pub fn from_node_record(agent: &str) -> Result<Option<Self>, String> {
        NodeRecord::load()?
            .map(|record| Self::from_record(record, agent))
            .transpose()
    }

    /// Resolve the credential using exactly the record checked by the host.
    ///
    /// # Errors
    /// The credential is missing, unconfirmed, malformed or for another agent.
    pub fn from_record(record: NodeRecord, agent: &str) -> Result<Self, String> {
        let agents_dir = Path::new(&record.agents_dir);
        let bundle = agents_dir.join(agent);
        if !bundle.join(AgentCredential::MANIFEST).is_file() {
            // An issuance that has not written its manifest yet is joining.
            return Err(unconfirmed_issuance(agents_dir, agent)
                .unwrap_or_else(|| missing_credential(agent, &bundle)));
        }
        let loaded = AgentCredential::load(&bundle.to_string_lossy());
        // Checked after reading: the marker outlives every unconfirmed bundle,
        // and a half-written one under it reports as joining, not as broken.
        if let Some(unconfirmed) = unconfirmed_issuance(agents_dir, agent) {
            return Err(unconfirmed);
        }
        let credential = loaded?;
        if credential.agent != agent {
            return Err(format!(
                "credential at {} is for agent '{}', but this session is '{agent}'",
                bundle.display(),
                credential.agent
            ));
        }
        Ok(Self {
            endpoint: record.endpoint,
            agent: credential.agent,
            tls: credential.tls,
        })
    }
    /// Construct a shared lazy client using this agent's mTLS material.
    /// Construction does not establish node reachability or authentication;
    /// actual IO reports those failures. The node derives the authenticated
    /// identity from the certificate's SAN, so no request token is substituted.
    ///
    /// # Errors
    /// Returns a message if a PEM file cannot be read or the channel fails
    /// to construct.
    pub fn connect(&self) -> Result<Arc<NexusVfsClient>, String> {
        let t = &self.tls;
        let ca = std::fs::read(&t.ca_pem)
            .map_err(|e| format!("read credential CA {}: {e}", t.ca_pem))?;
        let cert = std::fs::read(&t.client_cert)
            .map_err(|e| format!("read credential cert {}: {e}", t.client_cert))?;
        let key = std::fs::read(&t.client_key)
            .map_err(|e| format!("read credential key {}: {e}", t.client_key))?;
        // The local Box may have started confirming, or set aside, this bundle
        // since it was resolved: use what was read only if no issuance is
        // unconfirmed and the certificate is still where it was read.
        let cert_path = Path::new(&t.client_cert);
        if let Some(agents_dir) = Path::new(&t.bundle_dir).parent() {
            if let Some(unconfirmed) = unconfirmed_issuance(agents_dir, &self.agent) {
                return Err(unconfirmed);
            }
        }
        if !cert_path.is_file() {
            return Err(format!(
                "the credential at {} was set aside before it was used",
                cert_path.display()
            ));
        }
        let client = NexusVfsClient::connect_tls(&self.endpoint, ca, cert, key, &t.server_name)
            .map_err(|e| format!("mTLS dial {}: {e}", self.endpoint))?;
        Ok(Arc::new(client))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test-only: the module's own code no longer touches envelopes - the
    // transport that did moved to `crate::mailbox`. These tests stay because
    // they pin the WIRE FORMAT, which both transports share.
    use crate::agent_mailbox::MailboxEnvelope;

    #[test]
    fn a_bundle_whose_issuance_became_unconfirmed_is_not_dialled() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let agents = std::env::temp_dir().join(format!("scode-join-dial-{nanos}"));
        let bundle = agents.join("worker");
        std::fs::create_dir_all(&bundle).unwrap();
        for name in ["ca.pem", "agent.pem", "agent-key.pem"] {
            std::fs::write(bundle.join(name), "pem").unwrap();
        }
        let path = |name: &str| bundle.join(name).to_string_lossy().into_owned();
        let config = Config {
            endpoint: "127.0.0.1:1".into(),
            agent: "worker".into(),
            tls: TlsPaths {
                ca_pem: path("ca.pem"),
                client_cert: path("agent.pem"),
                client_key: path("agent-key.pem"),
                server_name: "nexus-node".into(),
                bundle_dir: bundle.to_string_lossy().into_owned(),
            },
        };
        // The Box began confirming this bundle after it was resolved.
        std::fs::write(joining_marker(&agents, "worker"), "1").unwrap();
        let refused = config.connect().map(|_| ()).unwrap_err();
        assert!(refused.contains(JOINING_CAUSE), "{refused}");
        let _ = std::fs::remove_dir_all(&agents);
    }

    #[test]
    fn an_unconfirmed_issuance_is_never_used() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let agents = std::env::temp_dir().join(format!("scode-join-marker-{nanos}"));
        std::fs::create_dir_all(&agents).unwrap();
        assert_eq!(unconfirmed_issuance(&agents, "worker"), None);
        let marker = joining_marker(&agents, "worker");
        std::fs::write(&marker, "0").unwrap();
        let joining = unconfirmed_issuance(&agents, "worker").unwrap();
        assert!(joining.contains(JOINING_CAUSE), "{joining}");
        // Another Agent's issuance does not block this one.
        assert_eq!(unconfirmed_issuance(&agents, "other"), None);
        std::fs::File::options()
            .write(true)
            .open(&marker)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - JOIN_MARKER_STALE * 2)
            .unwrap();
        let interrupted = unconfirmed_issuance(&agents, "worker").unwrap();
        assert!(
            interrupted.contains("did not finish")
                && interrupted.contains("scode setup --mode shared"),
            "{interrupted}"
        );
        let _ = std::fs::remove_dir_all(&agents);
    }

    /// Write a minimal minted-bundle dir (manifest + three PEM files) and return
    /// its path - the shape `nexusd-cluster auth mint` produces.
    fn write_test_bundle(agent: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "nexus-cred-{agent}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["ca.pem", "agent.pem", "agent-key.pem"] {
            std::fs::write(dir.join(f), b"-----TEST PEM-----").unwrap();
        }
        std::fs::write(
            dir.join("credential.json"),
            format!(
                r#"{{"version":1,"agent":"{agent}","server_name":"nexus-node","ca":"ca.pem","cert":"agent.pem","key":"agent-key.pem"}}"#
            ),
        )
        .unwrap();
        dir.to_string_lossy().into_owned()
    }

    #[test]
    fn load_credential_from_manifest_path_or_dir() {
        let bundle = write_test_bundle("mac-ai");
        // Directory path.
        let by_dir = AgentCredential::load(&bundle).unwrap();
        assert_eq!(by_dir.agent, "mac-ai");
        assert_eq!(by_dir.tls.server_name, "nexus-node");
        // Manifest file path directly.
        let manifest = std::path::Path::new(&bundle).join("credential.json");
        let by_file = AgentCredential::load(&manifest.to_string_lossy()).unwrap();
        assert_eq!(by_file.agent, "mac-ai");
        assert_eq!(by_file.tls.client_key, by_dir.tls.client_key);
        // A malformed manifest fails loud.
        std::fs::write(&manifest, b"{ not json").unwrap();
        assert!(AgentCredential::load(&bundle).is_err());
        let _ = std::fs::remove_dir_all(&bundle);
    }

    #[test]
    fn envelope_round_trips_via_unified_type() {
        let env = MailboxEnvelope {
            send_id: None,
            delivery: crate::turn_input::InputDelivery::Steer,
            from: "operator".into(),
            to: "win-ai".into(),
            body: "hi".into(),
            summary: None,
            timestamp: 0,
            color: None,
            kind: String::new(),
            request_id: None,
        };
        let back = MailboxEnvelope::from_bytes(&env.to_bytes()).expect("envelope round-trip");
        assert_eq!(back.from, "operator");
        assert_eq!(back.body, "hi");
    }

    #[test]
    fn unified_envelope_interops_with_a2a_3field_wire() {
        // A 3-field JSON written by an old a2a::MailboxEnvelope writer
        // must deserialise into the unified type with extras defaulted.
        let wire = br#"{"from":"agent-a","to":"agent-b","body":"hello"}"#;
        let env = MailboxEnvelope::from_bytes(wire).expect("3-field wire compat");
        assert_eq!(env.from, "agent-a");
        assert_eq!(env.body, "hello");
        assert_eq!(env.kind, "");
        assert_eq!(env.timestamp, 0);
    }
}
