//! Remote MCP for an authenticated ACP turn. Never consult user files, helpers or
//! ambient proxy settings here. Both discovery and execution use the same pinned
//! network client, including the message URL announced by an SSE peer.
use std::collections::{BTreeMap, HashSet};
use std::net::IpAddr;
use std::sync::Arc;

use regex::Regex;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::mcp_connection::McpConnection;
use crate::mcp_http::McpHttpConnection;
use crate::mcp_server_manager::{
    default_initialize_params, JsonRpcId, JsonRpcResponse, McpListToolsParams, McpToolCallParams,
    McpToolCallResult,
};
use crate::mcp_sse::McpSseConnection;

pub(crate) const INITIALIZED: &[u8] = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
const DENIED: &str = "policy_denied";
const INVALID: &str = "invalid_protocol";
const UNKNOWN: &str = "outcome_unknown";
const LIMIT: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Policy {
    pub revision: String,
    allowed_cidrs: Vec<String>,
    path_prefixes: Vec<String>,
    private: bool,
}

#[derive(Deserialize)]
pub struct Config {
    pub policy: Policy,
    endpoint: String,
    transport: String,
    headers: BTreeMap<String, String>,
}

fn contains(network: &str, address: IpAddr) -> bool {
    let Some((base, bits)) = network.split_once('/') else {
        return false;
    };
    let Ok(prefix) = bits.parse::<u32>() else {
        return false;
    };
    match (base.parse::<IpAddr>(), address) {
        (Ok(IpAddr::V4(base)), IpAddr::V4(ip)) if prefix <= 32 => {
            prefix == 0 || (u32::from(base) ^ u32::from(ip)).leading_zeros() >= prefix
        }
        (Ok(IpAddr::V6(base)), IpAddr::V6(ip)) if prefix <= 128 => {
            prefix == 0 || (u128::from(base) ^ u128::from(ip)).leading_zeros() >= prefix
        }
        _ => false,
    }
}

impl Policy {
    fn allows(&self, address: IpAddr) -> bool {
        let ip = address.to_canonical();
        // Private subnets can also contain the receiver, its node and the
        // Kubernetes API. These are never valid managed MCP destinations.
        let reserved = ["KUBERNETES_SERVICE_HOST", "POD_IP", "HOST_IP"]
            .into_iter()
            .filter_map(|name| std::env::var(name).ok()?.parse::<IpAddr>().ok())
            .any(|local| local.to_canonical() == ip);
        if reserved || ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() {
            return false;
        }
        let private = match ip {
            IpAddr::V4(v) => {
                if v.is_link_local()
                    || v.is_broadcast()
                    || v.octets()[0] == 0
                    || v.octets()[0] >= 240
                    || contains("100.64.0.0/10", ip)
                    || v.octets() == [168, 63, 129, 16]
                {
                    return false;
                }
                v.is_private()
            }
            IpAddr::V6(v) => {
                if v.is_unicast_link_local() || !(v.is_unique_local() || contains("2000::/3", ip)) {
                    return false;
                }
                v.is_unique_local()
            }
        };
        private == self.private && self.allowed_cidrs.iter().any(|cidr| contains(cidr, ip))
    }

    fn check_path(&self, url: &Url) -> Result<(), &'static str> {
        let path = url.path();
        if !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || path.contains('%')
            || path.contains("//")
            || !self.path_prefixes.iter().any(|p| {
                path == p
                    || path
                        .strip_prefix(p.trim_end_matches('/'))
                        .is_some_and(|s| s.starts_with('/'))
            })
        {
            return Err(DENIED);
        }
        Ok(())
    }

    async fn client(&self, url: &Url) -> Result<Client, &'static str> {
        self.check_path(url)?;
        if url.query().is_some()
            || !(url.scheme() == "https" || (url.scheme() == "http" && self.private))
        {
            return Err(DENIED);
        }
        let host = url.host_str().ok_or(DENIED)?.trim_matches(['[', ']']);
        let port = url.port_or_known_default().ok_or(DENIED)?;
        let addrs: Vec<_> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| "dns_failed")?
            .collect();
        if addrs.is_empty() {
            return Err("dns_failed");
        }
        if addrs.iter().any(|a| !self.allows(a.ip())) {
            return Err(DENIED);
        }
        // Preserve the DNS name for SNI and certificate verification. A second
        // lookup between the policy check and connect would reopen rebinding.
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .resolve_to_addrs(host, &addrs)
            .build()
            .map_err(|_| "unavailable")
    }
}

enum Remote {
    Http(McpHttpConnection),
    Sse(McpSseConnection),
}

impl Remote {
    fn transport(&mut self) -> &mut dyn McpConnection {
        match self {
            Self::Http(c) => c,
            Self::Sse(c) => c,
        }
    }
}

pub struct Connection {
    remote: Remote,
    tools: Arc<Vec<Value>>,
    secrets: Option<Regex>,
}

fn transport_error(e: &std::io::Error) -> &'static str {
    let text = e.to_string();
    if text.contains("HTTP 401") || text.contains("HTTP 403") {
        "auth_required"
    } else if text.contains("certificate") {
        "tls_untrusted"
    } else if text.contains("same-origin") || text.contains("HTTP 30") {
        DENIED
    } else if e.kind() == std::io::ErrorKind::InvalidData {
        INVALID
    } else {
        "unavailable"
    }
}

fn response<T>(rpc: JsonRpcResponse<T>, id: &JsonRpcId) -> Result<T, &'static str> {
    if rpc.jsonrpc != "2.0" || rpc.id != *id || rpc.error.is_some() {
        return Err(INVALID);
    }
    rpc.result.ok_or(INVALID)
}

// Only match short routing metadata at word boundaries: X-Region: us
// must not remove the "status" property. Credentials and long values are
// literal even inside words. Match the original text once, longest first.
#[derive(Default)]
struct Secrets(Vec<(String, bool)>);

impl Secrets {
    fn add(&mut self, name: &str, value: &str) {
        let value = value.trim();
        if value.is_empty() {
            return;
        }
        let lower = name.to_ascii_lowercase();
        let literal = value.len() >= 8
            || [
                "auth",
                "key",
                "token",
                "secret",
                "credential",
                "pass",
                "signature",
                "cookie",
            ]
            .iter()
            .any(|key| lower.contains(key));
        self.0.push((value.to_owned(), literal));
        if let Some((scheme, token)) = value.split_once(' ') {
            if scheme.eq_ignore_ascii_case("basic") || scheme.eq_ignore_ascii_case("bearer") {
                self.0.push((token.trim().to_owned(), true));
            }
        }
    }

    fn compile(mut self) -> Result<Option<Regex>, &'static str> {
        if self.0.is_empty() {
            return Ok(None);
        }
        self.0
            .sort_unstable_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        let patterns = self
            .0
            .into_iter()
            .map(|(value, literal)| {
                let escaped = regex::escape(&value);
                if literal {
                    escaped
                } else {
                    format!(r"(?-u:\b{{start-half}}){escaped}(?-u:\b{{end-half}})")
                }
            })
            .collect::<Vec<_>>();
        Regex::new(&patterns.join("|"))
            .map(Some)
            .map_err(|_| INVALID)
    }
}

// Refuse conflicts in structural keys. Silently deleting or renaming a
// field would change the meaning of the remote schema or business result.
fn redact(value: &mut Value, secrets: &Regex) -> Result<(), &'static str> {
    match value {
        Value::String(text) => {
            if let std::borrow::Cow::Owned(clean) = secrets.replace_all(text, "[redacted]") {
                *text = clean;
            }
        }
        Value::Array(list) => {
            for v in list {
                redact(v, secrets)?;
            }
        }
        Value::Object(obj) => {
            for (k, v) in obj {
                if secrets.is_match(k) {
                    return Err(INVALID);
                }
                redact(v, secrets)?;
            }
        }
        Value::Number(n) if secrets.is_match(&n.to_string()) => return Err(INVALID),
        _ => {}
    }
    Ok(())
}

async fn connect(config: Config) -> Result<(Remote, Secrets), &'static str> {
    let Config {
        endpoint,
        policy,
        transport,
        headers,
    } = config;
    let url = Url::parse(&endpoint).map_err(|_| DENIED)?;
    let client = policy.client(&url).await?;
    let mut secrets = Secrets::default();
    for (name, value) in &headers {
        if value.is_empty()
            || matches!(
                name.to_ascii_lowercase().as_str(),
                "host"
                    | "cookie"
                    | "connection"
                    | "content-length"
                    | "transfer-encoding"
                    | "mcp-session-id"
                    | "mcp-protocol-version"
                    | "proxy-authorization"
            )
        {
            return Err(DENIED);
        }
        secrets.add(name, value);
    }
    let remote = match transport.as_str() {
        "http" => Remote::Http(McpHttpConnection::new(client, url, headers, false)),
        "sse" => {
            let c = McpSseConnection::open(client, url, headers, false)
                .await
                .map_err(|e| transport_error(&e))?;
            policy.check_path(c.endpoint())?;
            for (key, value) in c.endpoint().query_pairs() {
                secrets.add(&key, &value);
            }
            Remote::Sse(c)
        }
        _ => return Err(INVALID),
    };
    Ok((remote, secrets))
}

pub async fn discover(config: Config) -> Result<Connection, &'static str> {
    let (mut remote, mut secrets) = connect(config).await?;
    let id = JsonRpcId::Number(1);
    let init = response(
        remote
            .transport()
            .initialize(id.clone(), default_initialize_params())
            .await
            .map_err(|e| transport_error(&e))?,
        &id,
    )?;
    if !matches!(
        init.protocol_version.as_str(),
        "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
    ) || !init.capabilities.get("tools").is_some_and(Value::is_object)
    {
        return Err(INVALID);
    }
    match &mut remote {
        Remote::Http(c) => {
            if let Some(s) = c.session_id() {
                secrets.add("token", s);
            }
            c.initialized(init.protocol_version).await
        }
        Remote::Sse(c) => c.initialized().await,
    }
    .map_err(|e| transport_error(&e))?;
    let secrets = secrets.compile()?;
    let mut tools = Vec::new();
    let mut names = HashSet::new();
    let mut cursor = None;
    let mut bytes = 0;
    for page in 0..5 {
        let id = JsonRpcId::Number(page + 2);
        let list = response(
            remote
                .transport()
                .list_tools(id.clone(), Some(McpListToolsParams { cursor }))
                .await
                .map_err(|e| transport_error(&e))?,
            &id,
        )?;
        bytes += serde_json::to_vec(&list).map_err(|_| INVALID)?.len();
        if bytes > LIMIT || tools.len() + list.tools.len() > 100 {
            return Err("limit_exceeded");
        }
        for t in list.tools {
            let mut schema = t.input_schema.ok_or(INVALID)?;
            let mut description = t.description.unwrap_or_default();
            if let Some(pattern) = &secrets {
                if pattern.is_match(&t.name) {
                    return Err(INVALID);
                }
                redact(&mut schema, pattern)?;
                description = pattern.replace_all(&description, "[redacted]").into_owned();
            }
            if t.name.is_empty()
                || t.name.len() > 128
                || !t
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
                || !names.insert(t.name.clone())
                || schema["type"] != "object"
                || schema.get("properties").is_some_and(|v| !v.is_object())
            {
                return Err(INVALID);
            }
            tools.push(json!({"name":t.name,"description":description.chars().take(1024).collect::<String>(),"inputSchema":schema}));
        }
        cursor = list.next_cursor;
        if cursor.is_none() {
            return Ok(Connection {
                remote,
                tools: Arc::new(tools),
                secrets,
            });
        }
    }
    Err("limit_exceeded")
}

impl Connection {
    // A legacy SSE server may still accept a POST after closing its GET.
    // Once the response channel is known dead we must not send that write.
    #[must_use]
    pub(crate) fn is_closed(&self) -> bool {
        matches!(&self.remote, Remote::Sse(c) if c.is_closed())
    }

    #[must_use]
    pub fn tools(&self) -> &[Value] {
        &self.tools
    }

    #[must_use]
    pub fn fork_request(&self) -> Option<Self> {
        let Remote::Http(c) = &self.remote else {
            return None;
        };
        Some(Self {
            remote: Remote::Http(c.clone()),
            tools: self.tools.clone(),
            secrets: self.secrets.clone(),
        })
    }

    pub async fn call(&mut self, tool: &str, args: Value) -> Result<String, &'static str> {
        if !args.is_object() || !self.tools.iter().any(|t| t["name"] == tool) {
            return Err(DENIED);
        }
        if self.is_closed() {
            return Err("unavailable");
        }
        let id = JsonRpcId::String(uuid::Uuid::new_v4().to_string());
        let params = Some(McpToolCallParams {
            name: tool.to_owned(),
            arguments: Some(args),
            meta: None,
        });
        // The legacy DTO defaults a missing content field to an empty array.
        // Keep the actual shape until we can distinguish a valid empty receipt
        // from an unrecognized object after a possible side effect.
        let rpc: JsonRpcResponse<Value> = match &mut self.remote {
            Remote::Http(c) => c.post_and_read("tools/call", id.clone(), params).await,
            Remote::Sse(c) => c.post_and_read("tools/call", id.clone(), params).await,
        }
        .map_err(|e| match transport_error(&e) {
            "auth_required" => "auth_required",
            _ => UNKNOWN,
        })?;
        if rpc.jsonrpc != "2.0" || rpc.id != id {
            return Err(UNKNOWN);
        }
        // Invalid Request, Method Not Found and Invalid Params reject a
        // request before dispatch. An internal error can follow a committed
        // write. Neither a contradictory envelope nor a missing result is a
        // reliable receipt, even when its request ID matches.
        let result = match (rpc.result, rpc.error) {
            (Some(result), None) => result,
            (None, Some(error)) if matches!(error.code, -32602..=-32600) => {
                return Err("tool_error");
            }
            _ => return Err(UNKNOWN),
        };
        if !result["content"].is_array() && !result["structuredContent"].is_object() {
            return Err(UNKNOWN);
        }
        let result: McpToolCallResult = serde_json::from_value(result).map_err(|_| UNKNOWN)?;
        if result.is_error == Some(true) {
            return Err("tool_error");
        }
        let mut value = result.structured_content.unwrap_or_else(|| {
            Value::String(
                result
                    .content
                    .iter()
                    .filter(|c| c.kind == "text")
                    .filter_map(|c| c.data.get("text")?.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        });
        if let Some(pattern) = &self.secrets {
            redact(&mut value, pattern).map_err(|_| UNKNOWN)?;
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
