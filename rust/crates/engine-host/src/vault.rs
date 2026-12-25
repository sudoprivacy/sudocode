//! Local Vault use. A socket name conveys no authority. The executor holds the
//! credential, validates the caller and consumes a single signed owner receipt.
use runtime::PermissionMode;
use serde_json::json;
#[cfg(unix)]
use serde_json::Value;
use std::path::PathBuf;
use tools::RuntimeToolDefinition;

pub(crate) fn socket() -> Option<PathBuf> {
    if !cfg!(unix) {
        return None;
    }
    std::env::var_os("SCODE_VAULT_SOCKET")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

pub(crate) fn definitions() -> [RuntimeToolDefinition; 2] {
    [
        RuntimeToolDefinition {
            name: "vault_list".into(),
            description: Some(
                "List available local operations and argument schemas. No credentials.".into(),
            ),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            required_permission: PermissionMode::ReadOnly,
            is_concurrency_safe: true,
        },
        RuntimeToolDefinition {
            name: "vault_use".into(),
            description: Some(
                concat!(
                    "Ask the owner to authorize one operation from vault_list. ",
                    "The local Vault executor supplies the credential. Never include credentials."
                )
                .into(),
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "operation": {"type": "string"},
                    "params": {"type": "object"}
                },
                "required": ["operation"],
                "additionalProperties": false
            }),
            required_permission: PermissionMode::DangerFullAccess,
            is_concurrency_safe: false,
        },
    ]
}

#[cfg(unix)]
pub(crate) async fn invoke(
    socket: &std::path::Path,
    session: &str,
    name: &str,
    value: &Value,
    host: &dyn engine_core::HostServices,
) -> Option<String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, BufStream};
    use tokio::net::UnixStream;
    use tokio::time::{timeout, Duration};
    async fn exchange(
        io: &mut BufStream<UnixStream>,
        message: Value,
        seconds: u64,
    ) -> Option<Value> {
        timeout(Duration::from_secs(seconds), async {
            const MAX_REPLY: usize = 128 * 1024;
            let mut bytes = serde_json::to_vec(&message).ok()?;
            if bytes.len() > 32 * 1024 {
                return None;
            }
            bytes.push(b'\n');
            io.write_all(&bytes).await.ok()?;
            io.flush().await.ok()?;
            let mut line = Vec::new();
            BufReader::new(io.take(MAX_REPLY as u64 + 1))
                .read_until(b'\n', &mut line)
                .await
                .ok()?;
            if line.last() != Some(&b'\n') || line.len() > MAX_REPLY {
                return None;
            }
            serde_json::from_slice(&line).ok()
        })
        .await
        .ok()
        .flatten()
    }
    let peer = timeout(Duration::from_secs(3), UnixStream::connect(socket))
        .await
        .ok()?
        .ok()?;
    let mut io = BufStream::new(peer);
    let msg = json!({"method":name,"session":session,"input":value});
    let response = exchange(&mut io, msg, 5).await?;
    if name == "vault_list" {
        return serde_json::to_string(response.get("tools")?.as_array()?).ok();
    }
    let challenge = response.get("challenge")?.as_str()?;
    if challenge.is_empty() || challenge.len() > 64 * 1024 {
        return None;
    }
    let approval = timeout(
        Duration::from_secs(120),
        host.approve_vault(challenge.to_owned()),
    )
    .await
    .ok()?
    .ok()?;
    let result = exchange(&mut io, json!({"approval":approval}), 180).await?;
    result.get("result")?.as_str().map(str::to_owned)
}
