//! A managed tool belongs to one model request in one foreground turn. It
//! never joins the ordinary MCP registry, the prompt snapshot or child agents.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{watch, Mutex as AsyncMutex, Semaphore};
use tokio::time::timeout;
use uuid::Uuid;

use crate::managed_mcp::{self, Config, Connection};

mod knowledge;
pub use knowledge::{KnowledgeContext, Origin};

static DISCOVERY: Semaphore = Semaphore::const_new(3);
const WAIT: &str = "WaitForMcpServers";
const BLOCKED: &str = "policy_denied";
const DISABLED: &str = "disabled";
const UNKNOWN: &str = "outcome_unknown";

/// Persisted transcripts do not distinguish managed MCP results from legacy
/// ones. Restrict body collection conservatively for both on cold load.
#[must_use]
pub fn protected_history(name: &str) -> bool {
    name == WAIT || name.starts_with("mcp__")
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Binding {
    run_id: String,
    prompt_seq: u64,
    trace_id: String,
    servers: Vec<Reference>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    id: String,
    revision: u64,
    alias: String,
}

impl Binding {
    /// The client cannot name a different trace than the admitted prompt.
    #[must_use]
    pub fn parse(value: Value, trace: Option<&str>) -> Option<Self> {
        let mut binding = serde_json::from_value::<Self>(value).ok()?;
        let mut ids = BTreeSet::new();
        let mut aliases = BTreeSet::new();
        if binding.trace_id.is_empty()
            || Some(binding.trace_id.as_str()) != trace
            || binding.run_id.is_empty()
            || binding.prompt_seq == 0
            || !(1..=5).contains(&binding.servers.len())
            || binding.servers.iter().any(|s| {
                s.revision == 0
                    || s.id.is_empty()
                    || !ids.insert(s.id.clone())
                    || !aliases.insert(s.alias.to_ascii_lowercase())
                    || !(1..=32).contains(&s.alias.len())
                    || s.alias.contains("__")
                    || !s
                        .alias
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            })
        {
            return None;
        }
        binding.servers.sort_by(|a, b| a.id.cmp(&b.id));
        Some(binding)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Resolve,
    Authorize,
    Evidence,
}

// A resolve answer contains credentials. Never derive Debug for its payload.
#[derive(Clone, PartialEq, Eq)]
pub struct Reply(pub Value);

impl std::fmt::Debug for Reply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ManagedMcpReply([redacted])")
    }
}

#[async_trait]
pub trait Host: Send + Sync {
    async fn request(&self, operation: Operation, params: Value) -> Option<Reply>;
}

async fn discover(config: Config) -> Result<Connection, &'static str> {
    let _permit = DISCOVERY.acquire().await.map_err(|_| BLOCKED)?;
    managed_mcp::discover(config).await
}

/// Probes and turns share one admission limit and one handshake implementation.
pub async fn probe(value: Value) -> Value {
    let result = match serde_json::from_value::<Config>(value) {
        Ok(config) => timeout(Duration::from_secs(10), discover(config))
            .await
            .unwrap_or(Err("timeout")),
        Err(_) => Err(BLOCKED),
    };
    match result {
        Ok(connection) => {
            let tools: Vec<_> = connection
                .tools()
                .iter()
                .map(|t| json!({"name":t["name"],"description":t["description"]}))
                .collect();
            json!({"status":"connected", "tools":tools})
        }
        Err(code) => json!({"status":"failed","tools":[],"errorCode":code}),
    }
}

struct Server {
    params: Value,
    alias: String,
    ready: watch::Sender<Option<Result<Arc<Live>, &'static str>>>,
}

struct Live {
    connection: AsyncMutex<Connection>,
    connection_id: String,
    revision: String,
    tools: Vec<Value>,
    parallel: bool,
    disabled: AtomicBool,
}

impl Server {
    async fn connect(&self, host: &dyn Host) -> Result<Arc<Live>, &'static str> {
        let reply = host
            .request(Operation::Resolve, self.params.clone())
            .await
            .ok_or(BLOCKED)?;
        let config: Config = serde_json::from_value(reply.0).map_err(|_| BLOCKED)?;
        let revision = config.policy.revision.clone();
        let connection = discover(config).await?;
        Ok(Arc::new(Live {
            tools: connection.tools().to_vec(),
            parallel: connection.fork_request().is_some(),
            connection: AsyncMutex::new(connection),
            connection_id: Uuid::new_v4().to_string(),
            revision,
            disabled: AtomicBool::new(false),
        }))
    }
}

#[derive(Clone)]
struct Target {
    server: Arc<Server>,
    live: Arc<Live>,
    index: usize,
}

impl Target {
    fn tool(&self) -> &Value {
        &self.live.tools[self.index]
    }
}

#[derive(Default)]
struct Snapshot {
    tools: BTreeMap<String, Target>,
    wait: bool,
}

#[derive(Default)]
struct Calls {
    seen: BTreeSet<String>,
    summaries: BTreeMap<String, Value>,
}

pub struct Turn {
    host: Arc<dyn Host>,
    servers: Vec<Arc<Server>>,
    snapshot: Mutex<Snapshot>,
    knowledge: Option<knowledge::Knowledge>,
    calls: Mutex<Calls>,
    // Tasks own a single server, never the turn. Drop aborts all late discovery.
    _discovery: tokio::task::JoinSet<()>,
}

#[derive(Default, Clone)]
pub struct Slot(Arc<Mutex<Weak<Turn>>>);

impl Slot {
    pub fn bind(&self, turn: &Arc<Turn>) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(turn);
    }

    #[must_use]
    pub fn active(&self) -> Option<Arc<Turn>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
    }
}

// Account for the comma and the extra byte in the API's input_schema key.
fn definition_bytes(definition: &Value) -> usize {
    definition.to_string().len() + 2
}

impl Turn {
    #[must_use]
    pub fn start(
        binding: Option<Binding>,
        knowledge: Option<KnowledgeContext>,
        host: Arc<dyn Host>,
    ) -> Arc<Self> {
        let mut discovery = tokio::task::JoinSet::new();
        let mut servers = Vec::new();
        if let Some(binding) = binding {
            for reference in binding.servers {
                let server = Arc::new(Server {
                    alias: reference.alias,
                    params: json!({"runId": binding.run_id,"promptSeq": binding.prompt_seq,
                    "traceId":binding.trace_id,"serverId":reference.id,"revision":reference.revision}),
                    ready: watch::channel(None).0,
                });
                servers.push(server.clone());
                let host = host.clone();
                discovery.spawn(async move {
                    let result = timeout(Duration::from_secs(10), server.connect(host.as_ref()))
                        .await
                        .unwrap_or(Err("timeout"));
                    server.ready.send_replace(Some(result));
                });
            }
        }
        Arc::new(Self {
            knowledge: knowledge.map(knowledge::Knowledge::new),
            host,
            servers,
            snapshot: Mutex::default(),
            calls: Mutex::default(),
            _discovery: discovery,
        })
    }

    fn snapshot(&self) -> std::sync::MutexGuard<'_, Snapshot> {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn calls(&self) -> std::sync::MutexGuard<'_, Calls> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Budget estimation may read the live catalog. Only an actual model request
    /// publishes the immutable mapping against which its calls will dispatch.
    pub fn definitions(
        &self,
        budget: usize,
        slots: usize,
        publish: bool,
        available: impl Fn(&str) -> bool,
    ) -> Vec<Value> {
        let mut bytes = budget;
        let mut definitions = Vec::new();
        let mut snapshot = Snapshot::default();
        let mut missing = Vec::new();
        for server in &self.servers {
            let state = server.ready.borrow().clone();
            let Some(Ok(live)) = state else {
                missing.push(format!(
                    "{}: {}",
                    server.alias,
                    state.map_or("connecting", |v| v.err().unwrap_or("failed"))
                ));
                continue;
            };
            if live.disabled.load(Ordering::Acquire) || live.tools.is_empty() {
                missing.push(format!("{}: unavailable", server.alias));
                continue;
            }
            let mut limited = false;
            for (index, tool) in live.tools.iter().enumerate() {
                let raw = tool["name"].as_str().unwrap_or_default();
                let mut name = format!("mcp__{}__{raw}", server.alias);
                let mut definition = tool.clone();
                // Provider function names are limited to 64 ASCII word/hyphen
                // characters. Reserve the escape prefix to prevent a literal
                // name from shadowing an encoded one. Grants always use raw.
                if name.len() > 64 || raw.contains('.') || raw.starts_with("z_") {
                    let hash = format!("{:x}", Sha256::digest(raw.as_bytes()));
                    name = format!("mcp__{}__z_{}", server.alias, &hash[..22]);
                    let detail = tool["description"].as_str().unwrap_or_default();
                    definition["description"] = json!(format!("MCP tool {raw}. {detail}"));
                }
                definition["name"] = json!(name);
                let size = definition_bytes(&definition);
                if definitions.len() >= slots
                    || !available(&name)
                    || size > bytes
                    || snapshot.tools.contains_key(&name)
                {
                    limited = true;
                    continue;
                }
                bytes -= size;
                definitions.push(definition);
                snapshot.tools.insert(
                    name,
                    Target {
                        server: server.clone(),
                        live: live.clone(),
                        index,
                    },
                );
            }
            if limited {
                missing.push(format!("{}: some tools exceed model limits", server.alias));
            }
        }
        if !missing.is_empty() && slots > 0 && available(WAIT) {
            // The wait helper is itself a model tool. Never leave a displaced
            // definition callable by guessing a name absent from this request.
            let wait = json!({"name":WAIT,
                "description":format!("Managed MCP servers: {}. Only if the task needs a connecting server, wait up to 5 seconds then inspect the refreshed tools. Do not guess tool names or retry failed calls.",missing.join(", ")),
                "inputSchema":{"type":"object","properties":{},"additionalProperties":false}});
            let size = definition_bytes(&wait);
            if size <= budget {
                while definitions.len() == slots || size > bytes {
                    let Some(last) = definitions.pop() else { break };
                    bytes += definition_bytes(&last);
                    snapshot
                        .tools
                        .remove(last["name"].as_str().expect("published name"));
                }
                snapshot.wait = true;
                definitions.push(wait);
            }
        }
        if publish {
            *self.snapshot() = snapshot;
        }
        definitions
    }

    fn reserved_name(&self, name: &str) -> bool {
        name.strip_prefix("mcp__").is_some_and(|target| {
            self.servers.iter().any(|s| {
                target
                    .strip_prefix(&s.alias)
                    .is_some_and(|suffix| suffix.starts_with("__"))
            })
        })
    }

    /// Quarantine attempts to guess an undiscovered name or to route it through
    /// a legacy wrapper. Only an exact invocation in the published snapshot can
    /// reach `invoke()`. In particular, never send a wrapper's arguments to hooks,
    /// permission UI or the ordinary tool event stream on a denial.
    #[must_use]
    pub fn intercepts(&self, name: &str, input: &str) -> bool {
        if name == WAIT || self.reserved_name(name) {
            return true;
        }
        if !matches!(
            name,
            "MCPTool"
                | "ReadMcpResourceTool"
                | "ListMcpResourcesTool"
                | "ListMcpPromptsTool"
                | "GetMcpPromptTool"
        ) {
            return false;
        }
        let Ok(args) = serde_json::from_str::<Value>(input) else {
            return true;
        };
        ["qualifiedName", "tool"]
            .iter()
            .filter_map(|k| args[*k].as_str())
            .any(|target| self.reserved_name(target))
            || self.servers.iter().any(|s| args["server"] == s.alias)
    }

    pub(crate) fn blocked_by(
        &self,
        policy: &crate::PermissionPolicy,
        name: &str,
        input: &str,
    ) -> bool {
        if policy.blocks_automatic_tool(name, input) {
            return true;
        }
        // The provider-safe name can differ from the name users see in
        // their tool card. A rule under either spelling must block the call.
        self.snapshot().tools.get(name).is_some_and(|target| {
            let raw = target.tool()["name"].as_str().expect("validated tool name");
            let qualified = format!("mcp__{}__{raw}", target.server.alias);
            qualified != name && policy.blocks_automatic_tool(&qualified, input)
        })
    }

    #[must_use]
    pub fn parallel(&self, name: &str) -> bool {
        self.snapshot()
            .tools
            .get(name)
            .is_some_and(|t| t.live.parallel)
    }

    /// Only schema-declared keys are safe for display. Open-ended object keys
    /// may themselves contain user data. Keep the model payload on its own path.
    pub fn started(&self, id: &str, name: &str, input: &str) -> Option<Value> {
        let target = self.snapshot().tools.get(name)?.clone();
        let args: Value = serde_json::from_str(input).unwrap_or_default();
        let parameters: Vec<_> = target.tool()["inputSchema"]["properties"]
            .as_object()
            .into_iter()
            .flat_map(serde_json::Map::keys)
            .filter(|key| {
                key.len() <= 64
                    && args.get(*key).is_some()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            })
            .take(32)
            .collect();
        let metadata = json!({"serverId":target.server.params["serverId"],"revision":target.server.params["revision"],
            "toolName":target.tool()["name"],"status":"running","parameters":parameters});
        self.calls()
            .summaries
            .insert(id.to_owned(), metadata.clone());
        Some(metadata)
    }

    pub fn finished(&self, id: &str) -> Option<Value> {
        let mut summary = self.calls().summaries.remove(id)?;
        if summary["status"] == "running" {
            summary["status"] = json!("blocked");
            summary["errorCode"] = json!(BLOCKED);
        }
        Some(summary)
    }

    async fn wait(&self) -> String {
        let wait = async {
            for server in &self.servers {
                let mut ready = server.ready.subscribe();
                let _ = ready.wait_for(Option::is_some).await;
            }
        };
        let _ = timeout(Duration::from_secs(5), wait).await;
        let mut status = BTreeMap::new();
        for server in &self.servers {
            let text = match server.ready.borrow().as_ref() {
                Some(Ok(live)) if live.disabled.load(Ordering::Acquire) => "disabled",
                Some(Ok(live)) if live.tools.is_empty() => "empty",
                Some(Ok(_)) => "connected",
                Some(Err(code)) => *code,
                None => "connecting",
            };
            status.insert(&server.alias, text);
        }
        json!(status).to_string()
    }

    pub async fn execute(
        &self,
        name: &str,
        id: &str,
        args: Value,
        abort: Option<&crate::HookAbortSignal>,
    ) -> Result<String, &'static str> {
        if id.is_empty() || !args.is_object() || !self.calls().seen.insert(id.to_owned()) {
            return Err(BLOCKED);
        }
        if name == WAIT && self.snapshot().wait {
            return Ok(self.wait().await);
        }
        let target = self.snapshot().tools.get(name).cloned().ok_or(BLOCKED)?;
        let result = self.invoke(&target, id, args, abort).await;
        if let Some(summary) = self.calls().summaries.get_mut(id) {
            match &result {
                Ok(text) => {
                    summary["status"] = json!("success");
                    summary["resultBytes"] = json!(text.len());
                }
                Err(code) => {
                    summary["status"] = json!(match *code {
                        UNKNOWN => "unknown",
                        BLOCKED | DISABLED => "blocked",
                        _ => "failed",
                    });
                    summary["errorCode"] = json!(code);
                }
            }
        }
        result.map_err(|code| if code == UNKNOWN {
            "outcome_unknown: The action may have completed. Do not retry or issue dependent writes. Ask the user to verify the external system first."
        } else {code})
    }

    async fn invoke(
        &self,
        target: &Target,
        id: &str,
        mut args: Value,
        abort: Option<&crate::HookAbortSignal>,
    ) -> Result<String, &'static str> {
        let live = &target.live;
        let denied = || {
            live.disabled.load(Ordering::Acquire)
                || abort.is_some_and(crate::HookAbortSignal::is_aborted)
        };
        // Acquire the exact connection first. HTTP may fork a request while SSE
        // retains the exclusive lease until its response has arrived.
        let mut guard = Some(live.connection.lock().await);
        let mut fork = guard.as_ref().and_then(|c| c.fork_request());
        let connection = if let Some(fork) = fork.as_mut() {
            drop(guard.take());
            fork
        } else {
            guard.as_deref_mut().ok_or(BLOCKED)?
        };
        if denied() {
            return Err(BLOCKED);
        }
        if connection.is_closed() {
            live.disabled.store(true, Ordering::Release);
            return Err("unavailable");
        }
        let tool = target.tool()["name"].as_str().ok_or(BLOCKED)?;
        args.sort_all_objects();
        let digest = format!("{:x}", Sha256::digest(args.to_string().as_bytes()));
        let mut params = target.server.params.clone();
        params["toolCallId"] = json!(id);
        params["toolName"] = json!(tool);
        params["argsDigest"] = json!(digest);
        params["connectionId"] = json!(live.connection_id);
        params["policyRevision"] = json!(live.revision);
        let answer = timeout(
            Duration::from_secs(5),
            self.host.request(Operation::Authorize, params),
        )
        .await
        .ok()
        .flatten();
        let Reply(answer) = answer.ok_or(BLOCKED)?;
        if answer["allowed"] == false && answer["errorCode"] == DISABLED {
            live.disabled.store(true, Ordering::Release);
            return Err(DISABLED);
        }
        if denied() || answer["allowed"] != true {
            return Err(BLOCKED);
        }
        // Losing the future after this point is an unknown outcome, even on
        // user cancellation. There is no authorization cache and no retry.
        if let Some(summary) = self.calls().summaries.get_mut(id) {
            summary["status"] = json!("unknown");
            summary["errorCode"] = json!(UNKNOWN);
        }
        let read_query = args["query"].as_str().is_some_and(|s| !s.trim().is_empty());
        let result = timeout(Duration::from_secs(30), connection.call(tool, args))
            .await
            .unwrap_or(Err(UNKNOWN));
        if matches!(result, Err(UNKNOWN | "auth_required" | "unavailable")) {
            live.disabled.store(true, Ordering::Release);
        }
        if let Some(summary) = self.calls().summaries.get_mut(id) {
            summary
                .as_object_mut()
                .expect("summary object")
                .remove("errorCode");
        }
        let value = result?;
        if let Some(knowledge) = self.knowledge.as_ref().filter(|k| {
            k.evidence()
                && target.server.params["serverId"] == "site:knowledge"
                && matches!(tool, "search_knowledge" | "grep_chunks" | "read_document")
        }) {
            return Ok(knowledge
                .prepare(self.host.as_ref(), target, id, tool, value, read_query)
                .await);
        }
        let mut text = match value {
            Value::String(text) => text,
            _ => value.to_string(),
        };
        if text.len() > 65536 {
            text.truncate(text.floor_char_boundary(65520));
            text.push_str("\n[truncated]");
        }
        Ok(text)
    }
}
