//! The private stdio host and ordinary ACP are disjoint. Negotiation cannot
//! promote an existing client, open a user workspace or fall back to chat.
use super::{
    AcpError, ContentBlock, EngineDelegate, Error, PromptRequest, SessionRegistry, TASKS_METHOD,
};
use agent_client_protocol_schema::Meta;
use serde_json::{json, Value};
use std::path::Path;

pub(super) const METHOD: &str = "_sudocode/session/goal";
pub(super) const KEY: &str = "hostManagedGoal";

pub(super) fn permitted(method: &str, negotiated: bool) -> bool {
    if !negotiated {
        return method == "initialize";
    }
    matches!(
        method,
        "session/new" | "session/load" | "session/prompt" | "session/close" | METHOD | TASKS_METHOD
    )
}

pub(super) fn workspace(
    root: Option<&Path>,
    cwd: &Path,
    has_servers: bool,
    meta: Option<&Meta>,
) -> bool {
    let Some(root) = root else { return true };
    !has_servers
        && cwd == root
        && meta.and_then(|v| v.get("sudocode")) == Some(&json!({"memory":"disabled"}))
}

pub(super) fn prompt(
    req: &PromptRequest,
    managed: bool,
    management: bool,
) -> Result<Option<Value>, AcpError> {
    let ns = req.meta.as_ref().and_then(|m| m.get("sudocode"));
    let claim = ns.and_then(|v| v.get(KEY));
    if !managed && claim.is_none() {
        return Ok(None);
    }
    if !managed
        || management
        || !claim.is_some_and(Value::is_object)
        || !matches!(req.prompt.as_slice(), [ContentBlock::Text(t)] if t.text.trim() == t.text)
        // expectedContext belongs to the completion journal. It is not
        // active on this transport, so accepting it would silently discard
        // a caller's precondition before making a billable request.
        || ns.and_then(Value::as_object).is_none_or(|m| m.len() != 1)
    {
        return Err(AcpError::invalid_params(
            "expected one authorized text prompt",
        ));
    }
    Ok(claim.cloned())
}

pub(super) async fn control(
    registry: &SessionRegistry,
    mut params: Value,
    read: bool,
) -> Result<Value, Error> {
    let sid = params
        .as_object_mut()
        .and_then(|m| m.remove("sessionId"))
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(Error::invalid_params)?;
    // Cancellation must not wait for the turn that owns the lane. It is
    // serialized against the durable claim and its matching abort signal.
    let _guard = if read || params["action"] == "cancelDispatch" {
        None
    } else {
        Some(
            registry
                .try_enter_lane(&sid)
                .ok_or_else(Error::invalid_params)?,
        )
    };
    let goal = registry
        .engine(&sid)
        .and_then(|engine| engine.managed_goal())
        .ok_or_else(Error::invalid_params)?;
    let snapshot = tokio::task::spawn_blocking(move || {
        if read {
            goal.snapshot(&params)
        } else {
            goal.control(&params)
        }
    })
    .await
    .map_err(|_| Error::internal_error())?
    .map_err(|e| Error::invalid_params().data(e))?;
    Ok(json!({"sessionId":sid,"snapshot":snapshot}))
}
