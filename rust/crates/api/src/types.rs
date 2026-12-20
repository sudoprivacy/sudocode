use runtime::{parse_usage_cost_currency, pricing_for_model, TokenUsage, UsageCostEstimate};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::sync::OnceLock;
use uuid::Uuid;

/// Top-level request-body fields that sudocode computes itself.
///
/// Per-model `extraBody` (`models.<alias>.extraBody` in `sudocode.json`) is
/// additive: it may add fields the payload builder did not emit, but it can
/// never take one of these over. The list is the union across wire formats
/// (`OpenAI` chat completions / responses, Anthropic messages) so the rule
/// reads the same regardless of which provider a model routes to.
pub const RESERVED_REQUEST_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "input",
    "system",
    "instructions",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "max_tokens",
    "max_completion_tokens",
    "max_output_tokens",
];

/// Whether `key` is a request-body field sudocode owns — see
/// [`RESERVED_REQUEST_BODY_KEYS`].
#[must_use]
pub fn is_reserved_request_body_key(key: &str) -> bool {
    RESERVED_REQUEST_BODY_KEYS.contains(&key)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MessageRequest {
    pub model: String,
    pub max_tokens: u32,
    pub messages: Vec<InputMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    /// OpenAI-compatible tuning parameters. Optional — omitted from payload when None.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    /// Reasoning effort level; adaptive Anthropic requests map this to
    /// `output_config.effort`, OpenAI-compatible requests use their own format.
    /// Accepted values are provider-specific. Omitted when `None`.
    /// Silently ignored by backends that do not support it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,

    /// Provider-agnostic cache hints. Providers that support caching will
    /// translate these into their specific wire format. Providers that
    /// don't support caching ignore them.
    #[serde(skip)]
    pub cache_hints: Option<CacheHints>,

    /// Request thinking (Anthropic-specific). Budgeted models use an explicit
    /// model-level budget. Always-adaptive models cannot disable reasoning:
    /// this flag selects summarized versus omitted display, retaining signed
    /// blocks in both cases. Other providers ignore this field.
    #[serde(skip)]
    pub thinking_enabled: bool,

    /// The provider may use this for gateway routing or Anthropic
    /// `metadata.user_id`. Never serialize the internal fields directly.
    #[serde(skip)]
    pub metadata: Option<RequestMetadata>,
}

/// Identity a request carries so an upstream can route consistently.
///
/// This exists for prompt caching, not telemetry. Anthropic's cache is
/// per-account, and a reseller that pools several accounts needs a stable key
/// to pin one conversation to one of them. `session_id` is that key: constant
/// for the life of a conversation, so every turn lands on the account that
/// already holds the cached prefix.
///
/// Measured before this was sent: 33% cache reuse through a pooling reseller
/// versus 67-73% everywhere else, with the same client and workload. The
/// vendor routes on `metadata.user_id`; we sent no `metadata` at all.
///
/// Shape matches Claude Code (`services/api/claude.ts`), which packs a JSON
/// object into the `user_id` string.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RequestMetadata {
    /// Stable for one model conversation.
    pub session_id: String,
    /// OAuth account UUID when authenticating that way; empty otherwise.
    pub account_uuid: Option<String>,
    /// Parent conversation's affinity hint for a `SudoRouter` request.
    pub affinity_session_id: Option<String>,
}

impl RequestMetadata {
    /// The gateway accepts session headers of at least eight characters.
    pub(crate) fn gateway_session_id(&self) -> Option<&str> {
        let id = self.session_id.as_str();
        (id.len() >= 8 && runtime::session_control::validate_session_id(id).is_ok()).then_some(id)
    }

    /// Build the identity for a conversation from its session id.
    ///
    /// Every client that opens a request goes through here, so the main loop
    /// and a subagent spawned from it cannot end up with differently-shaped
    /// keys for the same conversation.
    #[inline]
    #[must_use]
    pub fn for_session(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            account_uuid: None,
            affinity_session_id: None,
        }
    }

    /// Keep provider-account affinity without sharing the model conversation.
    #[must_use]
    pub fn with_affinity_session(mut self, session_id: Option<&str>) -> Self {
        self.affinity_session_id = session_id
            .filter(|value| !value.is_empty() && *value != self.session_id)
            .map(str::to_owned);
        self
    }

    /// The single place the `user_id` string is built.
    ///
    /// One function rather than a literal at each call site: the two clients
    /// that send requests have already drifted apart once (a subagent's
    /// requests carried no `cache_control` for exactly that reason), and a
    /// routing key that differs between them would silently split one
    /// conversation across upstream accounts — the very thing it prevents.
    #[inline]
    #[must_use]
    pub fn user_id(&self) -> String {
        self.user_id_for_session(&self.session_id)
    }

    pub(crate) fn affinity_user_id(&self) -> Option<String> {
        self.affinity_session_id
            .as_deref()
            .map(|session| self.user_id_for_session(session))
    }

    fn user_id_for_session(&self, session: &str) -> String {
        // Serialised through serde so field order and escaping are fixed; a
        // hand-built string would be a second source of truth for the shape.
        serde_json::json!({
            "device_id": device_id(),
            "session_id": session,
            "account_uuid": self.account_uuid.clone().unwrap_or_default(),
        })
        .to_string()
    }
}

/// Session-level request fields a borrowed transport cannot derive for itself.
///
/// Main turns, subagent turns, and text completions pass these fields through
/// [`crate::session_message_request`]. Adding a session field therefore has one
/// request builder to update. The exhaustive request test and captured PTY
/// payloads protect the cache-relevant values after provider conversion.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionRequestFields {
    /// Routing key — see [`RequestMetadata`].
    pub metadata: Option<RequestMetadata>,
    /// Reasoning effort for reasoning models. Session-level
    /// state (`--reasoning-effort`, or an agent definition), so a completion
    /// that replays a turn's prefix has to declare the same value the turns
    /// declare, and a summary generated at a different effort than the user
    /// asked for is wrong on its own terms.
    pub reasoning_effort: Option<String>,
}

/// Stable, opaque identifier for this machine and user.
///
/// It is not optional padding. A pooling upstream that takes the JSON branch
/// on the leading `{` requires **both** `device_id` and `session_id` to be
/// non-empty before it will use the object at all — sub2api rejects it with
/// `if j.DeviceID == "" || j.SessionID == "" { return nil }` — and then falls
/// back to hashing the request's *cacheable content*. That content includes
/// the breakpoint on the last message, so it changes every turn: the session
/// re-picks an upstream account on every request, which is precisely what
/// this metadata exists to prevent. Sending `session_id` without a
/// `device_id` therefore buys nothing at all.
///
/// Verified against a live pool on 2026-09-27: every turn logged
/// `sticky.hash_metadata_parse_failed` with `parsed_nil: true`, and
/// `sticky.hash_source` was `cacheable_content` rather than the session id.
///
/// Derived rather than persisted, so this adds no on-disk state; hashed
/// through `UUIDv5` so the hostname and username never leave the machine.
fn device_id() -> &'static str {
    static DEVICE_ID: OnceLock<String> = OnceLock::new();
    DEVICE_ID.get_or_init(|| {
        let host = env::var("COMPUTERNAME")
            .or_else(|_| env::var("HOSTNAME"))
            .unwrap_or_else(|_| "unknown-host".to_owned());
        let user = env::var("USERNAME")
            .or_else(|_| env::var("USER"))
            .unwrap_or_else(|_| "unknown-user".to_owned());
        // U+0001 cannot occur in either value, so two different (host, user)
        // pairs cannot collapse into the same seed.
        let seed = format!("{host}\u{1}{user}");
        Uuid::new_v5(&Uuid::NAMESPACE_OID, seed.as_bytes())
            .simple()
            .to_string()
    })
}

/// Provider-agnostic description of what to cache in a request.
///
/// Each provider translates these hints into its own caching mechanism:
/// - Anthropic: `cache_control` markers on system blocks and messages
/// - OpenAI-compatible: ignored (automatic prefix caching)
/// - Others: ignored or provider-specific
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheHints {
    /// Static system prompt text — identical across all sessions.
    /// Providers may cache this globally (e.g. Anthropic `scope: "global"`).
    pub system_static: Option<String>,
    /// Dynamic system prompt text — stable within a session but varies
    /// across sessions. Providers may cache this per-session.
    pub system_dynamic: Option<String>,
    /// When true, place a cache breakpoint on the last message so the
    /// conversation prefix is cached between turns.
    pub breakpoint_last_message: bool,
}

impl MessageRequest {
    #[must_use]
    pub fn with_streaming(mut self) -> Self {
        self.stream = true;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InputMessage {
    pub role: String,
    pub content: Vec<InputContentBlock>,
}

impl InputMessage {
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: vec![InputContentBlock::Text { text: text.into() }],
        }
    }

    #[must_use]
    pub fn user_tool_result(
        tool_use_id: impl Into<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self {
            role: "user".to_string(),
            content: vec![InputContentBlock::ToolResult {
                tool_use_id: tool_use_id.into(),
                content: vec![ToolResultContentBlock::Text {
                    text: content.into(),
                }],
                is_error,
            }],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputContentBlock {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Encrypted thinking, replayed exactly as the server issued it.
    RedactedThinking {
        data: Value,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    ToolResult {
        tool_use_id: String,
        content: Vec<ToolResultContentBlock>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

/// Source data for an inline image content block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolResultContentBlock {
    Text {
        text: String,
    },
    Json {
        value: Value,
    },
    /// Loads a deferred tool's definition in-band, naming it from a tool result.
    ///
    /// **It must be the only thing in the content array.** The API refuses a
    /// content array that carries tool definitions alongside anything else:
    /// `400 invalid_request_error — Tool definitions/code execution functions
    /// cannot be mixed with other content`. Appending one of these beside a
    /// tool result's text killed every turn that followed a `ToolSearch`, and
    /// nothing local caught it because the constraint is the server's.
    ///
    /// Nothing constructs it today. `tools::convert_messages` sends the text
    /// alone and the reveal happens through `defer_loading` instead — the
    /// searched-for names clear that flag on the next request, which needs no
    /// in-band block. Reach for this only to replace a tool result's content
    /// entirely, never to add to it.
    ToolReference {
        tool_name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defer_loading: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    Any,
    Tool { name: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub role: String,
    pub content: Vec<OutputContentBlock>,
    pub model: String,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub request_id: Option<String>,
    /// The gateway's correlation id for this call, taken from the response
    /// headers rather than the body — hence `#[serde(default)]`, and never sent.
    ///
    /// Named for the gateway rather than the client on purpose: the streaming
    /// path already has a `client_request_id`, which is an id *we* generate for
    /// our own tracing. Confusing the two would silently break the join this
    /// field exists for.
    #[serde(default, skip_serializing)]
    pub gateway_request_id: Option<String>,
}

impl MessageResponse {
    #[must_use]
    pub fn total_tokens(&self) -> u32 {
        self.usage.total_tokens()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OutputContentBlock {
    Text {
        text: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thought_signature: Option<String>,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    RedactedThinking {
        data: Value,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(
        default,
        alias = "total_tokens",
        skip_serializing_if = "Option::is_none"
    )]
    pub reported_total_tokens: Option<u32>,
    #[serde(default)]
    pub input_tokens: u32,
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
    #[serde(default)]
    pub cache_read_input_tokens: u32,
    #[serde(default)]
    pub output_tokens: u32,
    #[serde(default)]
    pub cost_units: Option<u64>,
    #[serde(default)]
    pub cost_currency: Option<String>,
}

impl Usage {
    /// Merge fields from a cumulative provider snapshot. A zero-filled field
    /// leaves the last reported count intact; costs may explicitly be zero.
    /// Anthropic splits input/cache counts at `message_start` and output at
    /// `message_delta`. Collecting and incremental consumers use the same rule.
    pub fn merge_snapshot(&mut self, incoming: Self) {
        if let Some(total) = incoming.reported_total_tokens {
            self.reported_total_tokens = Some(self.reported_total_tokens.unwrap_or(0).max(total));
        }
        if incoming.input_tokens > 0 {
            self.input_tokens = incoming.input_tokens;
        }
        if incoming.output_tokens > 0 {
            self.output_tokens = incoming.output_tokens;
        }
        if incoming.cache_creation_input_tokens > 0 {
            self.cache_creation_input_tokens = incoming.cache_creation_input_tokens;
        }
        if incoming.cache_read_input_tokens > 0 {
            self.cache_read_input_tokens = incoming.cache_read_input_tokens;
        }
        if incoming.cost_units.is_some() {
            self.cost_units = incoming.cost_units;
        }
        if incoming.cost_currency.is_some() {
            self.cost_currency = incoming.cost_currency;
        }
    }

    #[must_use]
    pub fn total_tokens(&self) -> u32 {
        self.token_usage().total_tokens()
    }

    #[must_use]
    pub fn token_usage(&self) -> TokenUsage {
        TokenUsage {
            reported_total_tokens: self.reported_total_tokens,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_input_tokens: self.cache_creation_input_tokens,
            cache_read_input_tokens: self.cache_read_input_tokens,
            cost_units: self.cost_units,
            cost_currency: parse_usage_cost_currency(self.cost_currency.as_deref()),
        }
    }

    #[must_use]
    pub fn estimated_cost_usd(&self, model: &str) -> Option<UsageCostEstimate> {
        let usage = self.token_usage();
        usage.estimate_cost_usd_with_pricing(
            pricing_for_model(model).unwrap_or_else(runtime::ModelPricing::default_sonnet_tier),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageStartEvent {
    pub message: MessageResponse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageDeltaEvent {
    pub delta: MessageDelta,
    #[serde(default)]
    pub usage: Usage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageDelta {
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentBlockStartEvent {
    pub index: u32,
    pub content_block: OutputContentBlock,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContentBlockDeltaEvent {
    pub index: u32,
    pub delta: ContentBlockDelta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlockDelta {
    TextDelta { text: String },
    InputJsonDelta { partial_json: String },
    ThinkingDelta { thinking: String },
    SignatureDelta { signature: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentBlockStopEvent {
    pub index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageStopEvent {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    /// Optional gateway activity before the first model event.
    #[serde(skip)]
    HistoryMigration {
        completed: u32,
        total: u32,
        restored: bool,
    },
    MessageStart(MessageStartEvent),
    MessageDelta(MessageDeltaEvent),
    ContentBlockStart(ContentBlockStartEvent),
    ContentBlockDelta(ContentBlockDeltaEvent),
    ContentBlockStop(ContentBlockStopEvent),
    MessageStop(MessageStopEvent),
}

#[cfg(test)]
mod tests {
    /// The key must be stable for a conversation and distinct between
    /// conversations — those two properties are the whole mechanism. A
    /// pooling upstream pins on this string; if it drifts between turns the
    /// conversation hops accounts and the prompt cache (per-account) is cold
    /// on arrival.
    #[test]
    fn routing_key_is_stable_per_session_and_distinct_across_sessions() {
        use super::RequestMetadata;

        let a = RequestMetadata::for_session("session-abc");
        let b = RequestMetadata::for_session("session-abc");
        assert_eq!(a.user_id(), b.user_id());

        let other = RequestMetadata::for_session("session-xyz");
        assert_ne!(a.user_id(), other.user_id());

        // The wire shape is a JSON object packed into a string, matching
        // Claude Code's `services/api/claude.ts`.
        let decoded: serde_json::Value =
            serde_json::from_str(&a.user_id()).expect("user_id must be JSON");
        assert_eq!(decoded["session_id"], "session-abc");
        assert_eq!(
            decoded["account_uuid"], "",
            "absent account must serialise as an empty string, not null",
        );

        let with_account = RequestMetadata {
            account_uuid: Some("uuid-1".to_string()),
            ..a
        };
        let decoded: serde_json::Value =
            serde_json::from_str(&with_account.user_id()).expect("user_id must be JSON");
        assert_eq!(decoded["account_uuid"], "uuid-1");
    }

    use runtime::{format_usd, UsageCostCurrency};

    use super::{MessageResponse, Usage};

    #[test]
    fn usage_total_tokens_includes_cache_tokens() {
        let usage = Usage {
            input_tokens: 10,
            cache_creation_input_tokens: 2,
            cache_read_input_tokens: 3,
            output_tokens: 4,
            ..Usage::default()
        };

        assert_eq!(usage.total_tokens(), 19);
        assert_eq!(usage.token_usage().total_tokens(), 19);
    }

    #[test]
    fn message_response_estimates_cost_from_model_usage() {
        let response = MessageResponse {
            id: "msg_cost".to_string(),
            kind: "message".to_string(),
            role: "assistant".to_string(),
            content: Vec::new(),
            model: "claude-sonnet-4-20250514".to_string(),
            stop_reason: Some("end_turn".to_string()),
            stop_sequence: None,
            usage: Usage {
                input_tokens: 1_000_000,
                cache_creation_input_tokens: 100_000,
                cache_read_input_tokens: 200_000,
                output_tokens: 500_000,
                ..Usage::default()
            },
            request_id: None,
            gateway_request_id: None,
        };

        let cost = response
            .usage
            .estimated_cost_usd(&response.model)
            .expect("complete token allocation");
        assert_eq!(format_usd(cost.total_cost_usd()), "$54.6750");
        assert_eq!(response.total_tokens(), 1_800_000);
    }

    #[test]
    fn usage_deserializes_cost_fields() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 4,
            "cost_units": 43700,
            "cost_currency": "sudo_point"
        }))
        .expect("usage should deserialize");

        assert_eq!(usage.cost_units, Some(43_700));
        assert_eq!(usage.cost_currency.as_deref(), Some("sudo_point"));
        let token_usage = usage.token_usage();
        assert_eq!(token_usage.cost_units, Some(43_700));
        assert_eq!(
            token_usage.cost_currency,
            Some(UsageCostCurrency::SudoPoint)
        );
    }

    #[test]
    fn usage_deserializes_missing_cost_as_none() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 4
        }))
        .expect("usage should deserialize");

        assert_eq!(usage.cost_units, None);
        assert_eq!(usage.cost_currency, None);
        assert_eq!(usage.token_usage().cost_currency, None);
    }

    #[test]
    fn usage_preserves_but_does_not_accept_unknown_currency_for_token_usage() {
        let usage: Usage = serde_json::from_value(serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 4,
            "cost_units": 43700,
            "cost_currency": "usd"
        }))
        .expect("usage should deserialize");

        assert_eq!(usage.cost_units, Some(43_700));
        assert_eq!(usage.cost_currency.as_deref(), Some("usd"));
        assert_eq!(usage.token_usage().cost_units, Some(43_700));
        assert_eq!(usage.token_usage().cost_currency, None);
    }

    /// The routing key is useless to a pooling upstream unless every field it
    /// gates on is present. sub2api rejects the whole JSON object when either
    /// `device_id` or `session_id` is empty and silently falls back to a hash
    /// that changes every turn — so a missing field does not degrade routing,
    /// it removes it. Hence asserting the fields, not just that it parses.
    #[test]
    fn user_id_carries_device_session_and_account() {
        use super::RequestMetadata;

        let meta = RequestMetadata::for_session("session-abc");
        let parsed: serde_json::Value =
            serde_json::from_str(&meta.user_id()).expect("user_id should be JSON");

        assert_eq!(parsed["session_id"], "session-abc");
        assert_eq!(parsed["account_uuid"], "");
        assert!(
            !parsed["device_id"].as_str().unwrap_or_default().is_empty(),
            "device_id must be non-empty or the upstream discards the object"
        );
    }
}
