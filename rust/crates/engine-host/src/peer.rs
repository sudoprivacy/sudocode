//! The session's one peer namespace, for `scode`.
//!
//! A machine has exactly one place its agents meet: the nexus node when this
//! process is attached to one, otherwise the same-machine pair root on local
//! disk. [`attach`] is the only place that decides which, so a recipient name
//! means the same destination to the `send` tool, to `agent_list`, and to the
//! receiver tailing this session's inbox.
//!
//! Both sides are the unified [`runtime::mailbox::Mailbox`]: identical
//! conversations, addressing and receiver over different backends. A node is
//! reached through [`NexusVfsFsBackend`]; the pair root through the host
//! filesystem. A co-hosted agent never calls this: its daemon injects the
//! mailbox it lives in.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

use runtime::fs_backend::NexusVfsFsBackend;
use runtime::mailbox::{Mailbox, MailboxRecord};
use runtime::nexus_mailbox::{Config, NodeRecord};
use runtime::FsBackend;
use runtime::HookAbortSignal;

mod runtime_observation;
pub(crate) use runtime_observation::RemotePresence;

/// Blocking-tail wait per receive iteration on the node.
const INBOX_WAIT_MS: u64 = 500;

enum NodeState {
    Pending {
        endpoint: Option<String>,
        error: Option<String>,
    },
    Ready {
        config: Config,
        backend: Arc<NexusVfsFsBackend>,
        client: Arc<nexus_vfs_client::NexusVfsClient>,
    },
}

struct NodeBinding {
    agent: String,
    peer_streams: bool,
    state: Mutex<NodeState>,
    /// Serializes this process's one automatic join for the Agent.
    join_gate: Mutex<()>,
    join_attempted: AtomicBool,
    /// Why the automatic join did not complete, kept beside the binding error.
    join_error: Mutex<Option<String>>,
}

impl NodeBinding {
    fn new(
        agent: &str,
        peer_streams: bool,
        endpoint: Option<String>,
        error: Option<String>,
    ) -> Self {
        Self {
            agent: agent.to_string(),
            peer_streams,
            state: Mutex::new(NodeState::Pending { endpoint, error }),
            join_gate: Mutex::new(()),
            join_attempted: AtomicBool::new(false),
            join_error: Mutex::new(None),
        }
    }

    fn selected_record(&self) -> Result<NodeRecord, String> {
        let record = NodeRecord::load()?.ok_or_else(|| {
            "the selected node record is no longer available; A2A remains on the node namespace"
                .to_string()
        })?;
        if record.uses_peer_streams() != self.peer_streams {
            return Err(
                "the node's peer storage changed; restart the session before using A2A".into(),
            );
        }
        Ok(record)
    }

    fn config(&self) -> Result<Config, String> {
        Config::from_record(self.selected_record()?, &self.agent)
    }

    fn with_join_error(&self, error: String) -> String {
        let join = self
            .join_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match join.as_deref() {
            Some(reason) => format!("{error}. Automatic join did not complete: {reason}"),
            None => error,
        }
    }

    fn may_join(&self) -> bool {
        ENROLLER.get().is_some()
            && joinable(&self.agent)
            && !self.join_attempted.load(Ordering::Acquire)
    }

    /// Issue this Agent's credential once per process, when the host enrolls,
    /// the Agent is a session's own workspace-derived identity, and the node
    /// has no confirmed bundle for it: none, or one an interrupted issuance
    /// left behind its marker. Runs outside every process-wide lock.
    fn join_if_needed(&self) {
        let Some(enroll) = ENROLLER.get() else {
            return;
        };
        if !joinable(&self.agent) || self.join_attempted.load(Ordering::Acquire) {
            return;
        }
        let _gate = self
            .join_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // One attempt per process, whether or not it turns out to be needed,
        // so status polling never starts another.
        if self.join_attempted.swap(true, Ordering::AcqRel) {
            return;
        }
        // A missing bundle, or one an interrupted issuance left unconfirmed.
        let needed = self.selected_record().is_ok_and(|record| {
            let agents = record.agents_dir();
            !runtime::nexus_mailbox::credential_present(agents, &self.agent)
                || runtime::nexus_mailbox::joining_marker(agents, &self.agent).exists()
        });
        if !needed {
            return;
        }
        if let Err(reason) = enroll(&self.agent) {
            *self
                .join_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason);
        }
        // Report the outcome now rather than at the next receiver poll.
        let (resolved, refreshed) = match self.config() {
            Ok(config) => (Some(config.endpoint), None),
            Err(error) => (None, Some(self.with_join_error(error))),
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let NodeState::Pending { endpoint, error } = &mut *state {
            if resolved.is_some() {
                *endpoint = resolved;
            }
            *error = refreshed;
        }
    }

    fn backend(&self) -> Result<Arc<NexusVfsFsBackend>, String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut endpoint = match &*state {
            NodeState::Pending { endpoint, .. } => endpoint.clone(),
            NodeState::Ready { backend, .. } => return Ok(Arc::clone(backend)),
        };
        let resolved = (|| -> Result<_, String> {
            let config = self.config()?;
            endpoint = Some(config.endpoint.clone());
            let client = config.connect()?;
            // The node authenticates the presented agent certificate. Keep
            // the existing cert-only backend; no per-request token or local
            // identity reference is substituted for that server verification.
            let backend = Arc::new(NexusVfsFsBackend::from_arc_mtls(
                Arc::clone(&client),
                String::new(),
                "root",
            ));
            Ok((config, backend, client))
        })();
        match resolved {
            Ok((config, backend, client)) => {
                *state = NodeState::Ready {
                    config,
                    backend: Arc::clone(&backend),
                    client,
                };
                Ok(backend)
            }
            Err(error) => {
                let error = self.with_join_error(error);
                *state = NodeState::Pending {
                    endpoint,
                    error: Some(error.clone()),
                };
                Err(error)
            }
        }
    }

    #[inline]
    fn snapshot(&self) -> (Option<String>, Option<String>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            NodeState::Pending { endpoint, error } => (endpoint.clone(), error.clone()),
            NodeState::Ready { config, .. } => (Some(config.endpoint.clone()), None),
        }
    }
}

/// A selected node namespace, including an agent awaiting its credential.
pub struct Node {
    binding: Arc<NodeBinding>,
    mailbox: Arc<Mailbox>,
}

/// Where this session's peers are.
pub enum Peer {
    Node(Arc<Node>),
    /// The same-machine pair root, as the session's own agent name.
    Disk(String),
}

impl Peer {
    /// The mailbox `send` and `agent_list` use.
    #[must_use]
    pub fn mailbox(&self) -> Arc<Mailbox> {
        match self {
            Self::Node(node) => Arc::clone(&node.mailbox),
            Self::Disk(name) => Arc::new(Mailbox::workspace_local(
                &runtime::mailbox::local_pair_root(),
                name.clone(),
            )),
        }
    }

    /// The system-prompt section that teaches the model its identity and how
    /// to reach peers: the same one on every host.
    #[must_use]
    pub fn prompt_section(&self) -> String {
        match self {
            Self::Node(node) => runtime::agent_mailbox::a2a_prompt_section(&node.binding.agent),
            Self::Disk(name) => runtime::agent_mailbox::a2a_prompt_section(name),
        }
    }

    #[must_use]
    pub fn is_node(&self) -> bool {
        matches!(self, Self::Node(_))
    }

    /// Start the receiver for this session's inbox.
    ///
    /// The loop is [`runtime::mailbox::spawn_inbox_record_poller`], shared with the
    /// co-hosted agent. Nothing is provisioned first: a conversation is
    /// provisioned by whichever side sends first, and its read position lives
    /// in the conversation, so the same agent reached again resumes where it
    /// left off instead of replaying.
    pub fn spawn_receiver(
        &self,
        abort: HookAbortSignal,
        sink: impl Fn(&MailboxRecord) -> bool + Send + Sync + 'static,
    ) -> JoinHandle<()> {
        let (wait_ms, label) = match self {
            Self::Node(_) => (INBOX_WAIT_MS, "nexus-a2a"),
            Self::Disk(_) => (runtime::mailbox::LOCAL_POLL_BLOCK_MS, "local-inbox"),
        };
        runtime::mailbox::spawn_inbox_record_poller(self.mailbox(), wait_ms, label, abort, sink)
    }
}

/// Each agent's namespace selection, made once per process. A selected node's
/// unavailable binding is retained and retried by that same mailbox; it never
/// becomes `None` (disk) after a credential/configuration failure. A process
/// that selected disk stays there until an explicit handoff/restart.
static NODES: OnceLock<Mutex<HashMap<String, Option<Arc<Node>>>>> = OnceLock::new();

/// Issues a session's own Agent credential on the machine's node. The host
/// registers one only when its user has chosen to join the node; an error
/// explains why the Agent could not be issued.
pub type Enroller = fn(&str) -> Result<(), String>;

static ENROLLER: OnceLock<Enroller> = OnceLock::new();
static JOINABLE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// Register the host's enroller. The first registration wins.
pub fn set_enroller(enroller: Enroller) {
    let _ = ENROLLER.set(enroller);
}

/// Mark `agent` as a session's own workspace-derived identity, which the
/// registered enroller may issue when it attaches. scode never claims a
/// configured `agentName`; the node owner mints those.
pub fn allow_join(agent: &str) {
    JOINABLE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(agent.to_string());
}

fn joinable(agent: &str) -> bool {
    JOINABLE.get().is_some_and(|names| {
        names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(agent)
    })
}

/// The node `agent` is attached to, from this machine's node record.
///
/// `None` only when the machine has no node record. A present but unusable
/// record retains a node mailbox whose IO reports the cause and retries local
/// configuration resolution. No network or credential error prevents an
/// ordinary standalone session from starting.
#[must_use]
pub fn node(agent: &str) -> Option<Arc<Node>> {
    let mut nodes = NODES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(decided) = nodes.get(agent) {
        return decided.clone();
    }
    let record = NodeRecord::load();
    // A dangling record symlink is still a configured namespace. So is an
    // unreadable path: neither is permission to deliver to a different disk.
    let absent = matches!(&record, Ok(None)) && !runtime::nexus_mailbox::node_record_present();
    let decided = if absent {
        None
    } else {
        // Pin storage before resolving credentials. Missing PEMs are
        // recoverable in place, a change of consumer protocol is not.
        let (peer_streams, endpoint, error) = match record {
            Ok(Some(record)) => {
                let streams = record.uses_peer_streams();
                match Config::from_record(record, agent) {
                    Ok(config) => (streams, Some(config.endpoint), None),
                    Err(error) => (streams, None, Some(error)),
                }
            }
            Ok(None) => (
                false,
                None,
                Some("the selected node record is unavailable".to_string()),
            ),
            Err(error) => (false, None, Some(error)),
        };
        let binding = Arc::new(NodeBinding::new(agent, peer_streams, endpoint, error));
        let resolving = Arc::clone(&binding);
        // The binding is a certificate-only mTLS connection: the node
        // authenticated every writer and stamped each `from`.
        let mailbox = Arc::new(if peer_streams {
            Mailbox::migrated_nexus_resolving(agent.to_string(), move || resolving.backend())
        } else {
            Mailbox::daemon_resolving(agent.to_string(), move || Ok(resolving.backend()?))
                .with_authenticated_senders(true)
        });
        Some(Arc::new(Node { binding, mailbox }))
    };
    nodes.insert(agent.to_string(), decided.clone());
    decided
}

impl Node {
    pub(crate) fn observation_host(
        &self,
        kernel: Arc<kernel::kernel::Kernel>,
    ) -> Arc<dyn runtime::runtime_status::RuntimeObservationHost> {
        Arc::new(runtime_observation::NodeRuntimeHost::new(
            Arc::clone(&self.binding),
            kernel,
        ))
    }
    /// The actual authenticated backend shared with this actor's mailbox.
    /// Resolve only when a configured Nexus model mount needs it.
    #[inline]
    pub fn fs(&self) -> Result<Arc<dyn FsBackend>, String> {
        Ok(self.binding.backend()?)
    }

    #[inline]
    #[must_use]
    pub fn mailbox(&self) -> Arc<Mailbox> {
        Arc::clone(&self.mailbox)
    }
}

/// This session's selected peer namespace, independent of node availability.
#[must_use]
pub fn attach(agent_name: &str) -> Peer {
    match node(agent_name) {
        Some(node) => {
            if node.binding.may_join() {
                // Issuance can take seconds and session builds can hold
                // process-wide leases. The session starts pending; its tools
                // and receiver use the credential once it lands.
                let binding = Arc::clone(&node.binding);
                let _ = std::thread::Builder::new()
                    .name("a2a-join".into())
                    .spawn(move || binding.join_if_needed());
            }
            Peer::Node(node)
        }
        None => Peer::Disk(agent_name.to_string()),
    }
}

/// What `/status` and an ACP client report about `agent`'s peers.
#[must_use]
pub fn status(agent: &str) -> runtime::mailbox::PeerStatus {
    let receiver = runtime::mailbox::receiver_state(agent)
        .map_or("none", runtime::mailbox::ReceiverState::as_str);
    let peer = attach(agent);
    let sending = peer.mailbox().send_health();
    let (namespace, endpoint, error) = match peer {
        Peer::Node(node) => {
            let (endpoint, error) = node.binding.snapshot();
            (Some("node"), endpoint, error)
        }
        Peer::Disk(_) => (Some("disk"), None, None),
    };
    runtime::mailbox::PeerStatus {
        agent: agent.to_string(),
        namespace,
        endpoint,
        receiver,
        delivery: "automatic",
        cursor: runtime::mailbox::cursor_guarantee(agent)
            .map_or("none", runtime::cursor_fence::CursorGuarantee::as_str),
        health: runtime::mailbox::receiver_health(agent, error.is_some()),
        sending,
        error,
        last_receiver_error: runtime::mailbox::last_receiver_error(agent),
    }
}
