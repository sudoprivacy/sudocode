//! `vault_use`: has the owner's runtime perform one operation it grants this
//! agent, and returns the parts of the response the operation names. The
//! runtime checks the request, holds the secret and sends the request.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;
use serde_json::{json, Map, Value};
use service_host::vault_use::{self, proto, CallError};

use super::settings;
use super::{connect, refused, Refusal};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UseInput {
    operation: String,
    #[serde(default)]
    body: BTreeMap<String, String>,
}

pub(super) fn run(
    cwd: &Path,
    input: Result<Map<String, Value>, Refusal>,
) -> Result<Value, Refusal> {
    let settings = settings::load(cwd)?;
    let input: UseInput = serde_json::from_value(Value::Object(input?))
        .map_err(|error| Refusal::invalid_input(format!("vault_use input: {error}")))?;
    let client = connect(&settings)?;
    match vault_use::perform(&client, &input.operation, input.body) {
        Ok(response) => Ok(describe(&response)),
        Err(CallError::Refused { why, message }) => Err(refused(why, message)),
        Err(CallError::Unknown(detail)) => Err(Refusal::new(
            "outcome_unknown",
            format!(
                "operation `{}` may have been performed: its outcome is unknown. Check its \
                 target before repeating it. Detail: {detail}",
                input.operation
            ),
        )),
    }
}

/// The runtime's answer: the target's status and the named parts of its
/// response, each JSON field as its value.
fn describe(response: &proto::UseResponse) -> Value {
    let json_fields: BTreeMap<&str, Value> = response
        .json_fields
        .iter()
        .map(|(pointer, text)| {
            let value = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone()));
            (pointer.as_str(), value)
        })
        .collect();
    let json = match proto::JsonFields::try_from(response.json) {
        Ok(proto::JsonFields::Read) => "read",
        Ok(proto::JsonFields::BodyTooLarge) => "body_too_large",
        Ok(proto::JsonFields::BodyUnreadable) => "body_unreadable",
        Err(_) => "unrecognized",
    };
    json!({
        "status": response.status,
        "headers": response.headers.iter().collect::<BTreeMap<_, _>>(),
        "jsonFields": json_fields,
        "json": json,
        "withheld": response.withheld,
    })
}
