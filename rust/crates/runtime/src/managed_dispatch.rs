//! One claimed foreground turn on the engine's blocking worker. Detached
//! tasks never inherit this authority. A new turn gets a new client and
//! credential, even if the host reuses the engine process.
use crate::experiments::{self, Experiment};
use reqwest::header::{HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, OnceLock,
};
use std::time::{Duration, Instant};

const DENIED: &str = "host-managed dispatch is unavailable or not authorized";
const UNKNOWN: &str = "host-managed operation outcome unknown, reconcile with host";
const MAX_TOOL_BYTES: usize = 1024 * 1024;
pub const TOOLS: &[&str] = &[
    "get_goal",
    "update_goal",
    "TodoWrite",
    "read_file",
    "write_file",
];

tokio::task_local! {
    static ACTIVE: Arc<Dispatch>;
}

pub struct Dispatch {
    id: String,
    grant: String,
    model_url: String,
    tool_url: String,
    expires: Instant,
    client: reqwest::Client,
    credential: OnceLock<(HeaderName, HeaderValue)>,
    attempts: AtomicU64,
    unresolved: AtomicBool,
    model_open: AtomicBool,
}

#[must_use]
pub fn enabled() -> bool {
    experiments::is_enabled(Experiment::HostManagedGoal)
}

#[must_use]
pub fn tool_allowed(name: &str) -> bool {
    !enabled() || (TOOLS.contains(&name) && current().is_ok())
}

fn current() -> Result<Arc<Dispatch>, String> {
    ACTIVE
        .try_with(Arc::clone)
        .ok()
        .filter(|d| Instant::now() < d.expires && !d.unresolved.load(Ordering::Acquire))
        .ok_or_else(|| DENIED.to_owned())
}

fn identifier(value: &Value) -> Result<String, String> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| b.is_ascii_graphic()))
        .map(str::to_owned)
        .ok_or_else(|| DENIED.to_owned())
}

impl Dispatch {
    /// The authoritative binding and revision are checked separately at claim.
    /// This object owns only the transport for the approved execution.
    pub fn new(claim: &Value) -> Result<Arc<Self>, String> {
        if !enabled() || claim["goal_id"].as_str().is_none_or(str::is_empty) {
            return Err(DENIED.into());
        }
        let deadline = claim["not_after_ms"].as_i64().ok_or(DENIED)?;
        let remaining =
            u64::try_from(deadline.saturating_sub(chrono::Utc::now().timestamp_millis()))
                .map_err(|_| DENIED)?;
        let expires = Instant::now()
            .checked_add(Duration::from_millis(remaining))
            .ok_or(DENIED)?;
        let url = claim["egress_url"].as_str().ok_or(DENIED)?;
        let (port, endpoint) = url
            .strip_prefix("http://127.0.0.1:")
            .and_then(|tail| tail.split_once('/'))
            .ok_or(DENIED)?;
        if remaining == 0
            || !matches!(endpoint, "v1/chat/completions" | "v1/messages")
            || port.parse::<std::num::NonZeroU16>().is_err()
            || !port.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(DENIED.into());
        }
        // Neither a proxy inherited from the shell, redirects nor reqwest's
        // implicit protocol retries may carry a grant beyond this one POST.
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| DENIED)?;
        Ok(Arc::new(Self {
            id: identifier(&claim["execution"]["dispatch_id"])?,
            grant: identifier(&claim["execution"]["grant_id"])?,
            model_url: url.to_owned(),
            tool_url: format!("http://127.0.0.1:{port}/v1/tools"),
            expires,
            client,
            credential: OnceLock::new(),
            attempts: AtomicU64::new(0),
            unresolved: AtomicBool::new(false),
            model_open: AtomicBool::new(false),
        }))
    }

    pub fn scope<T>(self: &Arc<Self>, run: impl FnOnce() -> T) -> T {
        ACTIVE.sync_scope(Arc::clone(self), run)
    }

    #[must_use]
    pub fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn unresolved(&self) -> bool {
        self.unresolved.load(Ordering::Acquire) || self.model_open.load(Ordering::Acquire)
    }

    fn request(&self, url: &str) -> Result<reqwest::RequestBuilder, String> {
        let (name, value) = self.credential.get().ok_or(DENIED)?;
        Ok(self
            .client
            .post(url)
            .header(name, value)
            .header("x-sudocode-dispatch-id", &self.id)
            .header("x-sudocode-grant-id", &self.grant)
            .timeout(
                self.expires
                    .checked_duration_since(Instant::now())
                    .ok_or(DENIED)?,
            ))
    }
}

/// Only the host's short-lived loopback credential, supplied by the
/// projected model configuration, can authorize subsequent file operations.
pub async fn send_model(
    url: &str,
    headers: &[(String, String)],
    body: &Value,
) -> Result<reqwest::Response, String> {
    let dispatch = current()?;
    if url != dispatch.model_url {
        return Err(DENIED.into());
    }
    let mut credentials = headers.iter().filter(|(k, _)| {
        k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("x-api-key")
    });
    let (key, value) = credentials.next().ok_or(DENIED)?;
    let token = if key.eq_ignore_ascii_case("authorization") {
        value.strip_prefix("Bearer ").ok_or(DENIED)?
    } else {
        value
    };
    if credentials.next().is_some() || token.trim().is_empty() {
        return Err(DENIED.into());
    }
    let mut secret = HeaderValue::from_str(value).map_err(|_| DENIED)?;
    secret.set_sensitive(true);
    let credential = (
        HeaderName::from_bytes(key.as_bytes()).map_err(|_| DENIED)?,
        secret,
    );
    if dispatch.credential.get_or_init(|| credential.clone()) != &credential {
        return Err(DENIED.into());
    }
    // A transport-level retry cannot establish non-delivery. Only the
    // host may retry after reconciling its attempt ledger.
    let request = dispatch
        .request(url)?
        .header("x-sudocode-call-id", uuid::Uuid::new_v4().to_string())
        .header("x-sudocode-attempt-id", uuid::Uuid::new_v4().to_string())
        .header("x-sudocode-attempt", "1")
        .json(body);
    if dispatch.unresolved.swap(true, Ordering::AcqRel) {
        return Err(DENIED.into());
    }
    // A 200 response starts a stream. It cannot certify that the model
    // finished. Tools may run during the stream, a second inference may not.
    if dispatch.model_open.swap(true, Ordering::AcqRel) {
        return Err(UNKNOWN.into());
    }
    dispatch.attempts.fetch_add(1, Ordering::Release);
    let response = request.send().await.map_err(|_| UNKNOWN)?;
    if !response.status().is_success() {
        return Err(UNKNOWN.into());
    }
    dispatch.unresolved.store(false, Ordering::Release);
    Ok(response)
}

/// Only a decoded final response or a provider terminal event closes a
/// model call. EOF, cancellation and a failed parse leave it unresolved.
pub fn model_finished() {
    let _ = ACTIVE.try_with(|dispatch| dispatch.model_open.store(false, Ordering::Release));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolReply {
    content: String,
    is_error: bool,
}

/// Never route an invalid request or failed response to a local executor.
pub async fn forward_file(name: &str, call_id: &str, arguments: &Value) -> Result<String, String> {
    let dispatch = current()?;
    let args = arguments.as_object().ok_or(DENIED)?;
    let path = args.get("path").and_then(Value::as_str).ok_or(DENIED)?;
    let valid = match name {
        "read_file" => args.len() == 1,
        "write_file" => {
            args.len() == 2
                && args
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.len() <= MAX_TOOL_BYTES)
        }
        _ => false,
    };
    if !valid || call_id.is_empty() || path.is_empty() || path.len() > 4096 {
        return Err(DENIED.into());
    }
    let request = dispatch.request(&dispatch.tool_url)?.json(&json!({
        "dispatch_id": dispatch.id, "grant_id": dispatch.grant, "tool_call_id": call_id,
        "name": name, "arguments": arguments,
    }));
    // A dropped future may have written the file. Fence further work
    // until a complete host receipt proves the outcome.
    if dispatch.unresolved.swap(true, Ordering::AcqRel) {
        return Err(DENIED.into());
    }
    let mut response = request.send().await.map_err(|_| UNKNOWN)?;
    if !response.status().is_success() {
        return Err(UNKNOWN.into());
    }
    let mut bytes = Vec::new();
    while let Some(part) = response.chunk().await.map_err(|_| UNKNOWN)? {
        if bytes.len().saturating_add(part.len()) > MAX_TOOL_BYTES {
            return Err(UNKNOWN.into());
        }
        bytes.extend_from_slice(&part);
    }
    let reply: ToolReply = serde_json::from_slice(&bytes).map_err(|_| UNKNOWN)?;
    dispatch.unresolved.store(false, Ordering::Release);
    if reply.is_error {
        Err(reply.content)
    } else {
        Ok(reply.content)
    }
}
