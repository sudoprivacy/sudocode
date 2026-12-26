//! Project documentation on the outgoing copy only. Schema constraints,
//! examples, identifiers, arguments and the local tool registry stay intact.
use crate::ToolDefinition;
use serde_json::Value;

fn minimize_text(text: &mut String) {
    if let std::borrow::Cow::Owned(filtered) = runtime::model_context_text(text) {
        *text = filtered;
    }
}

pub(crate) fn minimize_documentation(tool: &mut ToolDefinition) {
    if let Some(description) = &mut tool.description {
        minimize_text(description);
    }
    // Traverse schema locations, not arbitrary JSON. A property or enum
    // member named "description" is data, not descriptive text.
    let mut pending = vec![&mut tool.input_schema];
    while let Some(node) = pending.pop() {
        let Value::Object(schema) = node else {
            continue;
        };
        for (key, value) in schema {
            match (key.as_str(), value) {
                ("title" | "description", Value::String(text)) => minimize_text(text),
                (
                    "properties" | "patternProperties" | "$defs" | "definitions"
                    | "dependentSchemas",
                    Value::Object(children),
                ) => pending.extend(children.values_mut()),
                ("allOf" | "anyOf" | "oneOf" | "prefixItems" | "items", Value::Array(children)) => {
                    pending.extend(children);
                }
                (
                    "additionalProperties"
                    | "additionalItems"
                    | "contains"
                    | "if"
                    | "then"
                    | "else"
                    | "items"
                    | "not"
                    | "propertyNames"
                    | "unevaluatedProperties"
                    | "unevaluatedItems"
                    | "contentSchema",
                    child,
                ) => pending.push(child),
                _ => {}
            }
        }
    }
}
