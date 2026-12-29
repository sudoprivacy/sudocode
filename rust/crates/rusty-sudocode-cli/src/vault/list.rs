//! `vault_list`: the operations the owner's runtime grants this agent now.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};
use service_host::vault_use::{self, proto, CallError};

use super::settings;
use super::{connect, refused, Refusal, VAULT_UNAVAILABLE};

/// How long the listing may take, connection included. A runtime that answers
/// at all answers in well under a second; an endpoint that accepts and never
/// answers must not hold the agent's turn.
const LIST_BUDGET: Duration = Duration::from_secs(10);

pub(super) fn run(
    cwd: &Path,
    input: Result<Map<String, Value>, Refusal>,
) -> Result<Value, Refusal> {
    let settings = settings::load(cwd)?;
    if !input?.is_empty() {
        return Err(Refusal::invalid_input("vault_list takes no input"));
    }
    let client = connect(&settings)?;
    let operations = vault_use::operations(&client, LIST_BUDGET).map_err(|error| match error {
        CallError::Refused { why, message } => refused(why, message),
        // A listing changes nothing, so an unanswered one is only unavailable.
        CallError::Unknown(message) => Refusal::new(VAULT_UNAVAILABLE, message),
    })?;
    let operations: Vec<Value> = operations.iter().map(describe).collect();
    Ok(json!({ "operations": operations }))
}

/// What a use of `operation` sends and returns. `ref` names the secret the
/// request carries; no tool returns its value.
fn describe(operation: &proto::Operation) -> Value {
    json!({
        "id": operation.id,
        "ref": operation.secret_ref,
        "method": operation.method,
        "target": format!("{}{}", operation.origin, operation.path),
        "body": operation.body.iter().collect::<BTreeMap<_, _>>(),
        "response": {
            "headers": operation.response_headers,
            "jsonFields": operation.response_json_fields,
        },
        "expiresAt": operation.expires_at,
    })
}
