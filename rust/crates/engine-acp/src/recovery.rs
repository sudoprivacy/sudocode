//! Conversation recovery is a read of current engine/store state. Frontends
//! render this snapshot separately from live updates after their delivery cut.

use agent_client_protocol::{JsonRpcRequest, JsonRpcResponse};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const METHOD: &str = "_sudocode/session/recover";

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcRequest)]
#[request(method = "_sudocode/session/recover", response = RecoveryResponse)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RecoveryRequest {
    pub session_id: String,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub revision: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonRpcResponse)]
#[serde(transparent)]
pub(crate) struct RecoveryResponse(pub Value);
