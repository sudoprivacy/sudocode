use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use runtime::format_usd;
use runtime::{
    load_oauth_credentials, save_oauth_credentials, OAuthConfig, OAuthRefreshRequest,
    OAuthTokenExchangeRequest,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use telemetry::{AnalyticsEvent, AnthropicRequestProfile, ClientIdentity, SessionTracer};

use crate::error::{ApiError, ProviderErrorEnvelope};
use crate::http_transport::{
    gateway_trace_from_headers, parse_retry_after, request_id_from_headers, HttpTransport,
    RetryPolicy,
};
use crate::prompt_cache::{PromptCache, PromptCacheRecord, PromptCacheStats};

use super::registry::{self, model_token_limit};
use super::{anthropic_missing_credentials, Provider, ProviderFuture};
use crate::sse::SseParser;
use crate::stream_diagnostics::StreamProgress;
use crate::types::{
    MessageDeltaEvent, MessageRequest, MessageResponse, MessageStopEvent, RequestMetadata,
    StreamEvent, Usage,
};

mod cache_diagnostics;
use cache_diagnostics::CacheDiagnostics;

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const OAUTH_SYSTEM_PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// How much of the context window the local estimate has to have consumed
/// before an exact remote count is worth a network round trip.
///
/// Below this, heuristic error cannot flip the verdict, so the exact number
/// would be bought and thrown away. The local estimate is
/// serialized-bytes-based and typically within a few percent; 80% leaves it
/// four times that much room to be wrong before the check stops firing.
const EXACT_COUNT_WINDOW_PERCENT: u64 = 80;

/// The estimated total at which we start asking the gateway for an exact count.
fn exact_count_threshold(context_window_tokens: u32) -> u32 {
    u32::try_from(u64::from(context_window_tokens) * EXACT_COUNT_WINDOW_PERCENT / 100)
        .unwrap_or(u32::MAX)
}

/// Whether this error says the endpoint is not implemented here, as opposed to
/// having failed this once.
///
/// Deliberately narrow. A timeout, a 429, or a 5xx are all reasons to skip the
/// refinement for this request and try again later; only "there is nothing at
/// this path" is a property of the gateway worth remembering.
fn error_means_endpoint_absent(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Api { status, .. } if matches!(status.as_u16(), 404 | 405 | 501)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSource {
    None,
    ApiKey(String),
    BearerToken(String),
    ApiKeyAndBearer {
        api_key: String,
        bearer_token: String,
    },
}

impl AuthSource {
    pub fn from_env() -> Result<Self, ApiError> {
        if let Some(api_key) = read_anthropic_api_key()? {
            return Ok(Self::ApiKey(api_key));
        }
        if let Some(token) = read_env_non_empty("PROXY_AUTH_TOKEN")? {
            return Ok(Self::BearerToken(token));
        }
        if let Some(token) = read_env_non_empty("CLAUDE_CODE_OAUTH_TOKEN")? {
            return Ok(Self::BearerToken(token));
        }
        Err(anthropic_missing_credentials())
    }

    #[must_use]
    pub fn api_key(&self) -> Option<&str> {
        match self {
            Self::ApiKey(api_key) | Self::ApiKeyAndBearer { api_key, .. } => Some(api_key),
            Self::None | Self::BearerToken(_) => None,
        }
    }

    #[must_use]
    pub fn bearer_token(&self) -> Option<&str> {
        match self {
            Self::BearerToken(token)
            | Self::ApiKeyAndBearer {
                bearer_token: token,
                ..
            } => Some(token),
            Self::None | Self::ApiKey(_) => None,
        }
    }

    #[must_use]
    pub fn masked_authorization_header(&self) -> &'static str {
        if self.bearer_token().is_some() {
            "Bearer [REDACTED]"
        } else {
            "<absent>"
        }
    }

    pub fn apply(&self, mut request_builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(api_key) = self.api_key() {
            request_builder = request_builder.header("x-api-key", api_key);
        }
        if let Some(token) = self.bearer_token() {
            request_builder = request_builder.bearer_auth(token);
        }
        request_builder
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OAuthTokenSet {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl From<OAuthTokenSet> for AuthSource {
    fn from(value: OAuthTokenSet) -> Self {
        Self::BearerToken(value.access_token)
    }
}

/// The prompt-cache TTL a client asks for, shared by every clone of it, the
/// auth mode's default it started from, and whether a setting pinned it.
#[derive(Debug, Clone)]
pub struct CacheTtl {
    current: Arc<AtomicBool>,
    pinned: bool,
}

impl CacheTtl {
    #[must_use]
    pub fn new(one_hour: bool) -> Self {
        Self {
            current: Arc::new(AtomicBool::new(one_hour)),
            pinned: false,
        }
    }

    #[must_use]
    pub fn one_hour(&self) -> bool {
        self.current.load(Ordering::Acquire)
    }

    pub fn set_one_hour(&self, one_hour: bool) {
        self.current.store(one_hour, Ordering::Release);
    }

    /// Whether `cache_ttl_1h` set the starting value. Unpinned, the engine may
    /// choose the TTL from this session's own cache history.
    #[must_use]
    pub fn pinned(&self) -> bool {
        self.pinned
    }

    #[must_use]
    pub fn seconds(&self) -> u32 {
        if self.one_hour() {
            3600
        } else {
            300
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnthropicClient {
    http: HttpTransport,
    auth: AuthSource,
    base_url: String,
    retry_policy: RetryPolicy,
    request_profile: AnthropicRequestProfile,
    prompt_cache: Option<PromptCache>,
    last_prompt_cache_record: Arc<Mutex<Option<PromptCacheRecord>>>,
    cache_diagnostics: CacheDiagnostics,
    /// When true, prepend `OAUTH_SYSTEM_PREFIX` as the first system content
    /// block. Required for OAuth subscription tokens where the server gates
    /// access by checking the first system block for an exact match.
    oauth_system_prefix: bool,
    /// The prompt-cache TTL every `cache_control` block of a request asks for.
    ///
    /// The default follows Claude Code: 1h for subscribers, 5m for metered
    /// keys. A subscription pays for a cache write out of its rate-limit
    /// window, where re-creating a prefix costs far more than holding it, while
    /// a metered key pays 2x base for a 1h write against 1.25x for a 5m one.
    ///
    /// Read once per request, so a change reaches the next request and never
    /// splits one. Changing it is not free in one direction, measured against
    /// the API: a request that adds content and asks for 1h on a prefix cached
    /// at 5m rewrites the whole prefix at the 1h write price, because a 1h entry
    /// cannot extend a 5m one. Going from 1h to 5m keeps the cached prefix, and
    /// so does a TTL change on unchanged content. When to switch is the
    /// engine's decision (`engine_client`), not this client's.
    cache_ttl: CacheTtl,
    /// Set once this base URL has answered `/v1/messages/count_tokens` with a
    /// status that means the endpoint is not there.
    ///
    /// Shared across clones so the answer is learned once per session rather
    /// than once per client. Anthropic's own API implements the endpoint;
    /// gateways in front of it frequently do not — `api.sudorouter.ai` returns
    /// 404 — and re-asking a question that has already been answered "no" is a
    /// wasted upload of the entire conversation on every turn.
    count_tokens_unsupported: Arc<AtomicBool>,
}

impl AnthropicClient {
    #[must_use]
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            http: HttpTransport::new(),
            auth: AuthSource::ApiKey(api_key.into()),
            base_url: DEFAULT_BASE_URL.to_string(),
            retry_policy: RetryPolicy::DEFAULT,
            request_profile: AnthropicRequestProfile::default(),
            prompt_cache: None,
            last_prompt_cache_record: Arc::new(Mutex::new(None)),
            cache_diagnostics: CacheDiagnostics::default(),
            oauth_system_prefix: false,
            // A bare API key is metered per token: a 1h write bills 2x base
            // against 1.25x for 5m, so the longer hold has to be asked for.
            cache_ttl: CacheTtl::new(false),
            count_tokens_unsupported: Arc::new(AtomicBool::new(false)),
        }
    }

    #[must_use]
    pub fn from_auth(auth: AuthSource) -> Self {
        Self::from_auth_with_mode(auth, None)
    }

    /// Override the 1h cache TTL decision the auth mode made.
    ///
    /// The single override seam — `sudocode.json: cache_ttl_1h` reaches the
    /// client through here and nowhere else, so there is one place to look for
    /// why a request carries the TTL it does.
    ///
    /// This sets the starting value. A live change goes through
    /// [`AnthropicClient::cache_ttl`], which every clone of this client shares.
    #[must_use]
    pub fn with_cache_ttl_1h(mut self, enabled: bool) -> Self {
        self.cache_ttl = CacheTtl {
            current: Arc::new(AtomicBool::new(enabled)),
            pinned: true,
        };
        self
    }

    /// Whether this client asks Anthropic to hold cached prefixes for an hour.
    ///
    /// Readable so the seam every caller shares can be asserted on. The main
    /// loop and every sub-agent build their client through
    /// `ProviderClient::from_resolved`, and a sub-agent that disagreed with its
    /// parent here would emit a different `cache_control` block for the same
    /// system prompt and tools — it could not read the prefix its parent had
    /// already paid to create.
    #[must_use]
    pub fn cache_ttl_1h(&self) -> bool {
        self.cache_ttl.one_hour()
    }

    /// The live TTL this client and its clones read on each request.
    #[must_use]
    pub fn cache_ttl(&self) -> &CacheTtl {
        &self.cache_ttl
    }

    #[must_use]
    pub fn cache_advisor_route_key(&self) -> String {
        let category = if self.oauth_system_prefix {
            "subscription"
        } else {
            "api_key_or_gateway"
        };
        // Credential identity changes invalidate the client-visible route;
        // only its opaque hash is retained, never the credential itself.
        let credential = self
            .auth
            .api_key()
            .or_else(|| self.auth.bearer_token())
            .unwrap_or("");
        crate::cache_route_key(&format!("{}|{category}|{credential}", self.base_url))
    }

    /// Build from an `AuthSource` and an optional explicit `AuthMode`. When
    /// the mode is `Some(Subscription)` the OAuth system prefix and beta
    /// header are always applied; when `None` the legacy env-sniffer
    /// (`is_claude_code_oauth_token`) decides.
    #[must_use]
    pub fn from_auth_with_mode(auth: AuthSource, mode: Option<super::AuthMode>) -> Self {
        let is_subscription = match mode {
            Some(super::AuthMode::Subscription) => true,
            Some(_) => false,
            None => is_claude_code_oauth_token(),
        };
        let mut client = Self {
            http: HttpTransport::new(),
            auth,
            base_url: DEFAULT_BASE_URL.to_string(),
            retry_policy: RetryPolicy::DEFAULT,
            request_profile: AnthropicRequestProfile::default(),
            prompt_cache: None,
            last_prompt_cache_record: Arc::new(Mutex::new(None)),
            cache_diagnostics: CacheDiagnostics::default(),
            oauth_system_prefix: is_subscription,
            cache_ttl: CacheTtl::new(is_subscription),
            count_tokens_unsupported: Arc::new(AtomicBool::new(false)),
        };
        if is_subscription {
            // OAuth subscription tokens require the direct Anthropic API
            // and the oauth beta header.
            client.base_url = DEFAULT_BASE_URL.to_string();
            client.request_profile = client.request_profile.with_beta("oauth-2025-04-20");
        }
        client
    }

    pub fn from_env() -> Result<Self, ApiError> {
        Ok(Self::from_auth(AuthSource::from_env_or_saved()?).with_base_url(read_base_url()))
    }

    #[must_use]
    pub fn with_auth_source(mut self, auth: AuthSource) -> Self {
        self.auth = auth;
        self
    }

    #[must_use]
    pub fn with_auth_token(mut self, auth_token: Option<String>) -> Self {
        match (
            self.auth.api_key().map(ToOwned::to_owned),
            auth_token.filter(|token| !token.is_empty()),
        ) {
            (Some(api_key), Some(bearer_token)) => {
                self.auth = AuthSource::ApiKeyAndBearer {
                    api_key,
                    bearer_token,
                };
            }
            (Some(api_key), None) => {
                self.auth = AuthSource::ApiKey(api_key);
            }
            (None, Some(bearer_token)) => {
                self.auth = AuthSource::BearerToken(bearer_token);
            }
            (None, None) => {
                self.auth = AuthSource::None;
            }
        }
        self
    }

    pub(crate) fn set_nexus_transport(
        &mut self,
        transport: crate::nexus_transport::NexusTransport,
    ) {
        self.http.set_nexus_transport(transport);
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn supports_sudorouter_affinity(&self) -> bool {
        reqwest::Url::parse(self.base_url())
            .is_ok_and(|url| url.scheme() == "https" && is_sudorouter(&url))
    }

    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        // OAuth subscription tokens must always use the direct Anthropic API.
        if !self.oauth_system_prefix {
            self.base_url = base_url.into();
        }
        self
    }

    #[must_use]
    pub fn with_retry_policy(
        mut self,
        max_retries: u32,
        initial_backoff: Duration,
        max_backoff: Duration,
    ) -> Self {
        self.retry_policy = RetryPolicy {
            max_retries,
            initial_backoff,
            max_backoff,
        };
        self
    }

    #[must_use]
    pub fn with_session_tracer(mut self, session_tracer: SessionTracer) -> Self {
        self.http.set_session_tracer(session_tracer);
        self
    }

    #[must_use]
    pub fn with_client_identity(mut self, client_identity: ClientIdentity) -> Self {
        self.request_profile.client_identity = client_identity;
        self
    }

    #[must_use]
    pub fn with_beta(mut self, beta: impl Into<String>) -> Self {
        self.request_profile = self.request_profile.with_beta(beta);
        self
    }

    #[must_use]
    pub fn with_extra_body_param(mut self, key: impl Into<String>, value: Value) -> Self {
        let key = key.into();
        if key == "thinking" && value.get("block_binding").is_some() {
            self.request_profile = self.request_profile.with_beta(THINKING_BINDING_BETA);
        }
        self.request_profile = self.request_profile.with_extra_body(key, value);
        self
    }

    #[must_use]
    pub fn with_prompt_cache(mut self, prompt_cache: PromptCache) -> Self {
        self.cache_diagnostics = CacheDiagnostics::for_session(&prompt_cache.paths().session_dir);
        self.prompt_cache = Some(prompt_cache);
        self
    }

    #[must_use]
    pub fn prompt_cache_stats(&self) -> Option<PromptCacheStats> {
        self.prompt_cache.as_ref().map(PromptCache::stats)
    }

    #[must_use]
    pub fn request_profile(&self) -> &AnthropicRequestProfile {
        &self.request_profile
    }

    #[must_use]
    pub fn session_tracer(&self) -> Option<&SessionTracer> {
        self.http.session_tracer()
    }

    pub fn set_retry_notifier(
        &mut self,
        notifier: Option<std::sync::Arc<dyn crate::http_transport::RetryNotifier>>,
    ) {
        self.http.set_retry_notifier(notifier);
    }

    #[must_use]
    pub fn prompt_cache(&self) -> Option<&PromptCache> {
        self.prompt_cache.as_ref()
    }

    #[must_use]
    pub fn take_last_prompt_cache_record(&self) -> Option<PromptCacheRecord> {
        self.last_prompt_cache_record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    #[must_use]
    pub fn with_request_profile(mut self, request_profile: AnthropicRequestProfile) -> Self {
        self.request_profile = request_profile;
        self
    }

    #[must_use]
    pub fn auth_source(&self) -> &AuthSource {
        &self.auth
    }

    pub async fn send_message(
        &self,
        request: &MessageRequest,
        trace_id: Option<&str>,
    ) -> Result<MessageResponse, ApiError> {
        let request = MessageRequest {
            stream: false,
            ..request.clone()
        };

        if let Some(prompt_cache) = &self.prompt_cache {
            if let Some(response) = prompt_cache.lookup_completion(&request) {
                return Ok(response);
            }
        }

        self.preflight_message_request(&request).await?;

        let (result, mut observation) = self.send_request(&request, trace_id).await?;
        let request_id = request_id_from_headers(result.response.headers());
        // A gateway's own correlation id, kept alongside the provider's: it is
        // what a pooling gateway records against the upstream account it chose,
        // so it is the only way a cache break here can be attributed to an
        // account change rather than guessed at.
        let gateway_request_id = gateway_trace_from_headers(result.response.headers());
        let body = result.response.text().await.map_err(ApiError::from)?;
        let raw = serde_json::from_str::<Value>(&body).map_err(|error| {
            ApiError::json_deserialize("Anthropic", &request.model, &body, error)
        })?;
        let refusal = crate::sse::refusal_from_response(&raw, "Anthropic", &request.model);
        let metadata = (cache_diagnostics_enabled()
            || self
                .request_profile
                .betas
                .iter()
                .any(|beta| beta == THINKING_BINDING_BETA))
        .then(|| crate::sse::MessageMetadata::from_message(&raw));
        let mut response = serde_json::from_value::<MessageResponse>(raw).map_err(|error| {
            ApiError::json_deserialize("Anthropic", &request.model, &body, error)
        })?;
        if let Some(metadata) = metadata {
            record_thinking_transformations(
                &metadata,
                self.session_tracer(),
                Some(&result.request_id),
            );
            if cache_diagnostics_enabled() {
                self.cache_diagnostics.observe(metadata);
            }
        }
        if response.request_id.is_none() {
            response.request_id = request_id;
        }
        response.gateway_request_id = gateway_request_id;
        if let Some(observation) = &mut observation {
            observation.response_completed_ms = crate::cache_observation::now_ms();
            observation.message_starts = 1;
            observation.completed = refusal.is_none() && response.stop_reason.is_some();
        }

        if let Some(prompt_cache) = &self.prompt_cache {
            // Refused responses still incur usage, but cannot enter the completion cache.
            let record = if refusal.is_some() {
                prompt_cache.record_usage_observed(
                    &request,
                    &response.usage,
                    crate::prompt_cache::ResponseTraceIds {
                        gateway: response.gateway_request_id.clone(),
                        provider: response.request_id.clone(),
                    },
                    observation,
                )
            } else {
                prompt_cache.record_response_observed(&request, &response, observation)
            };
            self.store_last_prompt_cache_record(record);
        }
        self.http.record_analytics(
            AnalyticsEvent::new("api", "message_usage")
                .with_property(
                    "request_id",
                    response
                        .request_id
                        .clone()
                        .map_or(Value::Null, Value::String),
                )
                .with_property("total_tokens", Value::from(response.total_tokens()))
                .with_property(
                    "estimated_cost_usd",
                    response
                        .usage
                        .estimated_cost_usd(&response.model)
                        .map_or(Value::Null, |cost| {
                            Value::String(format_usd(cost.total_cost_usd()))
                        }),
                ),
        );
        refusal.map_or(Ok(response), Err)
    }

    pub async fn stream_message(
        &self,
        request: &MessageRequest,
        trace_id: Option<&str>,
    ) -> Result<MessageStream, ApiError> {
        crate::request_scope::RequestScope::preflight(self.preflight_message_request(request))
            .await?;
        let (result, observation) = self
            .send_request(&request.clone().with_streaming(), trace_id)
            .await?;
        let progress = StreamProgress::new(
            self.session_tracer().cloned(),
            Some(result.request_id.clone()),
            request.model.clone(),
        );
        Ok(MessageStream {
            request_id: request_id_from_headers(result.response.headers()),
            gateway_request_id: gateway_trace_from_headers(result.response.headers()),
            client_request_id: Some(result.request_id),
            response: result.response,
            parser: SseParser::new()
                .with_context("Anthropic", request.model.clone())
                .with_message_metadata(
                    cache_diagnostics_enabled()
                        || self
                            .request_profile
                            .betas
                            .iter()
                            .any(|beta| beta == THINKING_BINDING_BETA),
                ),
            pending: VecDeque::new(),
            done: false,
            completion: MessageCompletion::AwaitingEvent,
            terminal_deadline: None,
            request: request.clone(),
            prompt_cache: self.prompt_cache.clone(),
            latest_usage: None,
            usage_recorded: false,
            last_prompt_cache_record: Arc::clone(&self.last_prompt_cache_record),
            session_tracer: self.session_tracer().cloned(),
            cache_diagnostics: cache_diagnostics_enabled().then(|| self.cache_diagnostics.clone()),
            progress,
            observation,
        })
    }

    pub async fn exchange_oauth_code(
        &self,
        config: &OAuthConfig,
        request: &OAuthTokenExchangeRequest,
    ) -> Result<OAuthTokenSet, ApiError> {
        let response = self
            .http
            .raw()
            .post(&config.token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .form(&request.form_params())
            .send()
            .await
            .map_err(ApiError::from)?;
        let response = expect_success(response).await?;
        let body = response.text().await.map_err(ApiError::from)?;
        serde_json::from_str::<OAuthTokenSet>(&body).map_err(|error| {
            ApiError::json_deserialize("Anthropic OAuth (exchange)", "n/a", &body, error)
        })
    }

    pub async fn refresh_oauth_token(
        &self,
        config: &OAuthConfig,
        request: &OAuthRefreshRequest,
    ) -> Result<OAuthTokenSet, ApiError> {
        let response = self
            .http
            .raw()
            .post(&config.token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .form(&request.form_params())
            .send()
            .await
            .map_err(ApiError::from)?;
        let response = expect_success(response).await?;
        let body = response.text().await.map_err(ApiError::from)?;
        serde_json::from_str::<OAuthTokenSet>(&body).map_err(|error| {
            ApiError::json_deserialize("Anthropic OAuth (refresh)", "n/a", &body, error)
        })
    }

    /// Build URL, headers, body and send through `HttpTransport` with retries.
    async fn send_request(
        &self,
        request: &MessageRequest,
        trace_id: Option<&str>,
    ) -> Result<
        (
            crate::HttpRequestResult,
            Option<crate::CacheRequestObservation>,
        ),
        ApiError,
    > {
        let url = format!("{}/v1/messages", self.base_url.trim_end_matches('/'));
        let mut body = self.request_profile.render_json_body(request)?;
        strip_unsupported_beta_body_fields(&mut body, request);
        apply_cache_hints(&mut body, request, self.cache_ttl.one_hour());
        let metadata_scope = self.apply_request_metadata(&mut body, request);
        self.prepend_oauth_system_prefix(&mut body);
        let diagnose_cache = cache_diagnostics_enabled();
        if diagnose_cache {
            self.cache_diagnostics.apply_request(&mut body);
        }
        dump_request_body(self.session_tracer(), "messages", &body);
        let mut observation = Some(crate::CacheRequestObservation::from_body(
            &body,
            self.cache_advisor_route_key(),
            self.prompt_cache
                .as_ref()
                .map_or(0, PromptCache::context_segment),
        ));

        let mut headers: Vec<(String, String)> =
            vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(api_key) = self.auth.api_key() {
            headers.push(("x-api-key".to_string(), api_key.to_string()));
        }
        if let Some(token) = self.auth.bearer_token() {
            headers.push(("authorization".to_string(), format!("Bearer {token}")));
        }
        headers.extend(self.request_profile.header_pairs());
        add_sudorouter_headers(&mut headers, &url, request, metadata_scope);
        self.http.add_session_header(&mut headers, request);
        if diagnose_cache {
            // Merge into the existing opt-in list rather than adding a second
            // `anthropic-beta` header, which some proxies forward as only one.
            match headers
                .iter_mut()
                .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            {
                Some((_, value)) if !value.contains(CACHE_DIAGNOSIS_BETA) => {
                    value.push(',');
                    value.push_str(CACHE_DIAGNOSIS_BETA);
                }
                Some(_) => {}
                None => headers.push((
                    "anthropic-beta".to_string(),
                    CACHE_DIAGNOSIS_BETA.to_string(),
                )),
            }
        }

        let result = self
            .http
            .send_json(
                &url,
                &headers,
                &body,
                &self.retry_policy,
                expect_success,
                trace_id,
            )
            .await
            .map_err(|e| enrich_bearer_auth_error(e, &self.auth))?;
        if let Some(observation) = &mut observation {
            observation.request_started_ms = result.request_started_ms;
            observation.response_started_ms = result.response_started_ms;
            observation.attempts = result.attempts;
        }
        Ok((result, observation))
    }

    /// When `oauth_system_prefix` is set, transform the `system` field into
    /// an array of content blocks with the prefix as the first block. This is
    /// required for OAuth subscription tokens where the server gates access
    /// by checking the first system block for an exact match.
    fn prepend_oauth_system_prefix(&self, body: &mut Value) {
        if !self.oauth_system_prefix {
            return;
        }
        let prefix = OAUTH_SYSTEM_PREFIX;
        let Some(obj) = body.as_object_mut() else {
            return;
        };
        let prefix_block = serde_json::json!({"type": "text", "text": prefix});
        if let Some(system_val) = obj.remove("system") {
            match system_val {
                Value::String(s) => {
                    let mut blocks = vec![prefix_block];
                    if !s.is_empty() {
                        blocks.push(serde_json::json!({"type": "text", "text": s}));
                    }
                    obj.insert("system".to_string(), Value::Array(blocks));
                }
                Value::Array(mut arr) => {
                    // Already an array (e.g. from cache blocks) — prepend the prefix.
                    arr.insert(0, prefix_block);
                    obj.insert("system".to_string(), Value::Array(arr));
                }
                other => {
                    // Unknown format — put it back unchanged.
                    obj.insert("system".to_string(), other);
                }
            }
        } else {
            obj.insert("system".to_string(), Value::Array(vec![prefix_block]));
        }
    }

    async fn preflight_message_request(&self, request: &MessageRequest) -> Result<(), ApiError> {
        // Always run the local byte-estimate guard first. This catches
        // oversized requests even if the remote count_tokens endpoint is
        // unreachable, misconfigured, or unimplemented (e.g., third-party
        // Anthropic-compatible gateways). If byte estimation already flags
        // the request as oversized, reject immediately without a network
        // round trip.
        registry::preflight_message_request(request)?;
        if runtime::managed_dispatch::enabled() {
            // The host grants inference only, never a second count_tokens upload.
            return Ok(());
        }

        let Some(limit) = model_token_limit(&request.model) else {
            return Ok(());
        };

        // Refine with the remote count only when an exact answer could change
        // the verdict.
        //
        // This preflight used to fire on every single request, which meant
        // uploading the whole conversation twice per turn — the count_tokens
        // body is the same body — to refine a number that had already passed
        // its check with room to spare. The local estimate is a
        // serialized-bytes heuristic, so it can be wrong in either direction,
        // but that only matters near the line: a turn using half its window
        // cannot be pushed over by heuristic error, and paying a full upload
        // to confirm that is a cost with no possible benefit.
        let estimated_total_tokens = registry::estimate_message_request_input_tokens(request)
            .saturating_add(request.max_tokens);
        if estimated_total_tokens < exact_count_threshold(limit.context_window_tokens) {
            return Ok(());
        }

        // A gateway that does not implement the endpoint will not start: once
        // it has said so, asking again every turn is the same wasted upload
        // with a known answer.
        if self.count_tokens_unsupported.load(Ordering::Relaxed) {
            return Ok(());
        }

        // Best-effort refinement. On any failure (network, parse, auth), fall
        // back to the local byte-estimate result which already passed above.
        let counted_input_tokens = match self.count_tokens(request).await {
            Ok(counted) => counted,
            Err(error) => {
                if error_means_endpoint_absent(&error) {
                    self.count_tokens_unsupported.store(true, Ordering::Relaxed);
                }
                return Ok(());
            }
        };
        let estimated_total_tokens = counted_input_tokens.saturating_add(request.max_tokens);
        if estimated_total_tokens > limit.context_window_tokens {
            return Err(ApiError::ContextWindowExceeded {
                model: request.model.clone(),
                estimated_input_tokens: counted_input_tokens,
                requested_output_tokens: request.max_tokens,
                estimated_total_tokens,
                context_window_tokens: limit.context_window_tokens,
            });
        }

        Ok(())
    }

    async fn count_tokens(&self, request: &MessageRequest) -> Result<u32, ApiError> {
        #[derive(serde::Deserialize)]
        struct CountTokensResponse {
            input_tokens: u32,
        }

        let request_url = format!(
            "{}/v1/messages/count_tokens",
            self.base_url.trim_end_matches('/')
        );
        let mut request_body = self.request_profile.render_json_body(request)?;
        strip_unsupported_beta_body_fields(&mut request_body, request);
        apply_cache_hints(&mut request_body, request, self.cache_ttl.one_hour());
        let _ = self.apply_request_metadata(&mut request_body, request);
        self.prepend_oauth_system_prefix(&mut request_body);
        dump_request_body(self.session_tracer(), "count_tokens", &request_body);
        let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
        if let Some(api_key) = self.auth.api_key() {
            headers.push(("x-api-key".to_string(), api_key.to_string()));
        }
        if let Some(token) = self.auth.bearer_token() {
            headers.push(("authorization".to_string(), format!("Bearer {token}")));
        }
        for (name, value) in self.request_profile.header_pairs() {
            headers.push((name.clone(), value.clone()));
        }
        let response = self
            .http
            .send_json(
                &request_url,
                &headers,
                &request_body,
                &RetryPolicy {
                    max_retries: 0,
                    ..RetryPolicy::DEFAULT
                },
                expect_success,
                None,
            )
            .await?
            .response;

        let body = response.text().await.map_err(ApiError::from)?;
        let parsed = serde_json::from_str::<CountTokensResponse>(&body).map_err(|error| {
            ApiError::json_deserialize("Anthropic count_tokens", &request.model, &body, error)
        })?;
        Ok(parsed.input_tokens)
    }

    fn store_last_prompt_cache_record(&self, record: PromptCacheRecord) {
        *self
            .last_prompt_cache_record
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(record);
    }
}

impl AuthSource {
    pub fn from_env_or_saved() -> Result<Self, ApiError> {
        if let Some(api_key) = read_anthropic_api_key()? {
            return Ok(Self::ApiKey(api_key));
        }
        if let Some(bearer_token) = read_env_non_empty("PROXY_AUTH_TOKEN")? {
            if read_env_non_empty("PROXY_BASE_URL")?.is_none() {
                return Err(ApiError::Auth(
                    "PROXY_AUTH_TOKEN requires PROXY_BASE_URL to be set.".to_string(),
                ));
            }
            return Ok(Self::BearerToken(bearer_token));
        }
        if let Some(bearer_token) = read_env_non_empty("CLAUDE_CODE_OAUTH_TOKEN")? {
            return Ok(Self::BearerToken(bearer_token));
        }
        if let Some(token_set) = load_saved_oauth_token()? {
            if !oauth_token_is_expired(&token_set) {
                return Ok(Self::BearerToken(token_set.access_token));
            }
        }
        Err(anthropic_missing_credentials())
    }

    /// Build an `AuthSource` for a specific `AuthMode`.
    pub fn for_mode(mode: super::AuthMode) -> Result<Self, ApiError> {
        match mode {
            super::AuthMode::Subscription => {
                let token = read_env_non_empty("CLAUDE_CODE_OAUTH_TOKEN")?.ok_or_else(|| {
                    ApiError::Auth(
                        "CLAUDE_CODE_OAUTH_TOKEN is required for subscription mode.".to_string(),
                    )
                })?;
                Ok(Self::BearerToken(token))
            }
            super::AuthMode::Proxy => {
                let token = read_env_non_empty("PROXY_AUTH_TOKEN")?.ok_or_else(|| {
                    ApiError::Auth("PROXY_AUTH_TOKEN is required for proxy mode.".to_string())
                })?;
                Ok(Self::BearerToken(token))
            }
            super::AuthMode::ApiKey => {
                // Try ANTHROPIC_API_KEY (or its ANTHROPIC_AUTH_TOKEN alias)
                // first.  When it is absent, return AuthSource::None —
                // non-Anthropic providers (xai, openai) load their own keys
                // via from_resolved, so the auth source from here is unused
                // in those paths.
                match read_anthropic_api_key()? {
                    Some(api_key) => Ok(Self::ApiKey(api_key)),
                    None => Ok(Self::None),
                }
            }
        }
    }
}

/// Returns `true` when the active auth source comes from `CLAUDE_CODE_OAUTH_TOKEN`
/// and no higher-priority auth env var (`ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN`)
/// takes precedence.
#[must_use]
pub fn is_claude_code_oauth_token() -> bool {
    if read_anthropic_api_key().ok().flatten().is_some() {
        return false;
    }
    read_env_non_empty("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .flatten()
        .is_some()
}

/// Returns `true` when `ANTHROPIC_API_KEY` (or its `ANTHROPIC_AUTH_TOKEN`
/// alias) is set and non-empty.
#[must_use]
pub fn is_anthropic_api_key() -> bool {
    read_anthropic_api_key().ok().flatten().is_some()
}

/// Returns `true` when `PROXY_AUTH_TOKEN` is set and non-empty.
#[must_use]
pub fn is_proxy_auth_token() -> bool {
    read_env_non_empty("PROXY_AUTH_TOKEN")
        .ok()
        .flatten()
        .is_some()
}

#[must_use]
pub fn oauth_token_is_expired(token_set: &OAuthTokenSet) -> bool {
    token_set
        .expires_at
        .is_some_and(|expires_at| expires_at <= now_unix_timestamp())
}

pub fn resolve_saved_oauth_token(config: &OAuthConfig) -> Result<Option<OAuthTokenSet>, ApiError> {
    let Some(token_set) = load_saved_oauth_token()? else {
        return Ok(None);
    };
    resolve_saved_oauth_token_set(config, token_set).map(Some)
}

pub fn resolve_startup_auth_source<F>(load_oauth_config: F) -> Result<AuthSource, ApiError>
where
    F: FnOnce() -> Result<Option<OAuthConfig>, ApiError>,
{
    if let Some(api_key) = read_anthropic_api_key()? {
        return Ok(AuthSource::ApiKey(api_key));
    }
    if let Some(bearer_token) = read_env_non_empty("PROXY_AUTH_TOKEN")? {
        return Ok(AuthSource::BearerToken(bearer_token));
    }
    if let Some(bearer_token) = read_env_non_empty("CLAUDE_CODE_OAUTH_TOKEN")? {
        return Ok(AuthSource::BearerToken(bearer_token));
    }
    if let Some(token_set) = load_saved_oauth_token()? {
        if let Some(config) = load_oauth_config()? {
            let resolved = resolve_saved_oauth_token_set(&config, token_set)?;
            return Ok(AuthSource::BearerToken(resolved.access_token));
        }
        if !oauth_token_is_expired(&token_set) {
            return Ok(AuthSource::BearerToken(token_set.access_token));
        }
    }
    Err(anthropic_missing_credentials())
}

fn resolve_saved_oauth_token_set(
    config: &OAuthConfig,
    token_set: OAuthTokenSet,
) -> Result<OAuthTokenSet, ApiError> {
    if !oauth_token_is_expired(&token_set) {
        return Ok(token_set);
    }
    let Some(refresh_token) = token_set.refresh_token.clone() else {
        return Err(ApiError::ExpiredOAuthToken);
    };
    let client = AnthropicClient::from_auth(AuthSource::None).with_base_url(read_base_url());
    let refreshed = client_runtime_block_on(async {
        client
            .refresh_oauth_token(
                config,
                &OAuthRefreshRequest::from_config(
                    config,
                    refresh_token,
                    Some(token_set.scopes.clone()),
                ),
            )
            .await
    })?;
    let resolved = OAuthTokenSet {
        access_token: refreshed.access_token,
        refresh_token: refreshed.refresh_token.or(token_set.refresh_token),
        expires_at: refreshed.expires_at,
        scopes: refreshed.scopes,
    };
    save_oauth_credentials(&runtime::OAuthTokenSet {
        access_token: resolved.access_token.clone(),
        refresh_token: resolved.refresh_token.clone(),
        expires_at: resolved.expires_at,
        scopes: resolved.scopes.clone(),
    })
    .map_err(ApiError::from)?;
    Ok(resolved)
}

fn client_runtime_block_on<F, T>(future: F) -> Result<T, ApiError>
where
    F: std::future::Future<Output = Result<T, ApiError>>,
{
    tokio::runtime::Runtime::new()
        .map_err(ApiError::from)?
        .block_on(future)
}

fn load_saved_oauth_token() -> Result<Option<OAuthTokenSet>, ApiError> {
    let token_set = load_oauth_credentials().map_err(ApiError::from)?;
    Ok(token_set.map(|token_set| OAuthTokenSet {
        access_token: token_set.access_token,
        refresh_token: token_set.refresh_token,
        expires_at: token_set.expires_at,
        scopes: token_set.scopes,
    }))
}

fn now_unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn read_env_non_empty(key: &str) -> Result<Option<String>, ApiError> {
    match std::env::var(key) {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(super::dotenv_value(key)),
        Err(error) => Err(ApiError::from(error)),
    }
}

/// Read the Anthropic API key from `ANTHROPIC_API_KEY`, falling back to
/// `ANTHROPIC_AUTH_TOKEN`. The alias matches the `claude-code` npm CLI
/// convention so users coming from there don't have to rename their env var.
fn read_anthropic_api_key() -> Result<Option<String>, ApiError> {
    if let Some(value) = read_env_non_empty("ANTHROPIC_API_KEY")? {
        return Ok(Some(value));
    }
    read_env_non_empty("ANTHROPIC_AUTH_TOKEN")
}

#[cfg(test)]
fn read_api_key() -> Result<String, ApiError> {
    let auth = AuthSource::from_env_or_saved()?;
    auth.api_key()
        .or_else(|| auth.bearer_token())
        .map(ToOwned::to_owned)
        .ok_or_else(anthropic_missing_credentials)
}

#[cfg(test)]
fn read_auth_token() -> Option<String> {
    read_env_non_empty("PROXY_AUTH_TOKEN")
        .ok()
        .and_then(std::convert::identity)
}

/// Read the base URL. For proxy mode uses `PROXY_BASE_URL`, otherwise
/// falls back to `ANTHROPIC_BASE_URL` (undocumented test override) or
/// the default Anthropic API endpoint.
#[must_use]
pub fn read_base_url() -> String {
    std::env::var("ANTHROPIC_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
}

/// Return the base URL appropriate for the given auth mode.
#[must_use]
pub fn base_url_for_mode(mode: super::AuthMode) -> String {
    match mode {
        super::AuthMode::Proxy => {
            std::env::var("PROXY_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
        }
        super::AuthMode::Subscription => DEFAULT_BASE_URL.to_string(),
        super::AuthMode::ApiKey => read_base_url(),
    }
}

impl Provider for AnthropicClient {
    type Stream = MessageStream;

    fn send_message<'a>(
        &'a self,
        request: &'a MessageRequest,
        trace_id: Option<&'a str>,
    ) -> ProviderFuture<'a, MessageResponse> {
        Box::pin(async move { self.send_message(request, trace_id).await })
    }

    fn stream_message<'a>(
        &'a self,
        request: &'a MessageRequest,
        trace_id: Option<&'a str>,
    ) -> ProviderFuture<'a, Self::Stream> {
        Box::pin(async move { self.stream_message(request, trace_id).await })
    }
}

#[derive(Debug)]
pub struct MessageStream {
    /// Provider-returned request ID (from response header).
    request_id: Option<String>,
    /// The gateway's correlation id for this stream — distinct from
    /// `client_request_id` below, which this client generates for its own
    /// tracing. Kept so the prompt-cache ledger can carry it.
    gateway_request_id: Option<String>,
    /// Client-generated request ID for tracking.
    client_request_id: Option<String>,
    response: crate::RecordedResponse,
    parser: SseParser,
    pending: VecDeque<StreamEvent>,
    done: bool,
    /// Logical completion and the emitted terminal frame share one lifecycle.
    completion: MessageCompletion,
    /// A logical stop is not permission to drop the HTTP stream immediately.
    /// Drain its real terminal event, with a bound for proxies that never send it.
    terminal_deadline: Option<tokio::time::Instant>,
    request: MessageRequest,
    prompt_cache: Option<PromptCache>,
    latest_usage: Option<Usage>,
    usage_recorded: bool,
    last_prompt_cache_record: Arc<Mutex<Option<PromptCacheRecord>>>,
    session_tracer: Option<SessionTracer>,
    cache_diagnostics: Option<CacheDiagnostics>,
    progress: StreamProgress,
    observation: Option<crate::CacheRequestObservation>,
}

/// A provider stop reason completes content before its terminal frame arrives.
#[derive(Debug, PartialEq, Eq)]
enum MessageCompletion {
    AwaitingEvent,
    Streaming,
    LogicalStop,
    TerminalStop,
}

impl MessageCompletion {
    fn has_stop(&self) -> bool {
        matches!(self, Self::LogicalStop | Self::TerminalStop)
    }
}

impl MessageStream {
    pub(crate) fn last_provider_progress(&self) -> Option<tokio::time::Instant> {
        self.parser.last_provider_progress()
    }

    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.request_id.as_deref()
    }

    pub async fn next_event(&mut self) -> Result<Option<StreamEvent>, ApiError> {
        let mut result = self.next_event_inner().await;
        if let Err(ApiError::Api {
            retryable,
            retry_after,
            ..
        }) = &mut result
        {
            if *retryable {
                let headers = self.response.headers();
                *retryable = !retry_disabled(headers);
                *retry_after = (*retry_after).max(parse_retry_after(headers));
            }
        }
        if (result.is_err() || matches!(&result, Ok(None))) && self.observation.is_some() {
            // Persist consumed usage before a caller starts its retry. Waiting
            // for Drop can put this old attempt after the successful response.
            self.record_usage_once();
        }
        result
    }

    async fn next_event_inner(&mut self) -> Result<Option<StreamEvent>, ApiError> {
        loop {
            if let Some(event) = self.pending.pop_front() {
                self.observe_event(&event);
                return Ok(Some(event));
            }

            if let Some(error) = self.parser.take_pending_error() {
                self.done = true;
                return Err(self.record_refusal(error));
            }

            if self.done {
                // The turn already ended (stop_reason or message_stop). If a
                // trailing frame was truncated by a proxy dropping the
                // connection after the logical end, that leftover is noise:
                // ignore the parse error rather than turning a completed
                // message into a spurious IncompleteStream. Only surface the
                // error when the stream stopped WITHOUT a logical end.
                let parsed = self.parser.finish();
                self.observe_message_metadata();
                let remaining = match parsed {
                    Ok(remaining) => remaining,
                    Err(error @ ApiError::ProviderRefusal { .. }) => {
                        return Err(self.record_refusal(error))
                    }
                    Err(error @ ApiError::InvalidSseFrame(_)) => return Err(error),
                    Err(_) if self.completion.has_stop() => Vec::new(),
                    Err(error) => return Err(error),
                };
                for event in &remaining {
                    crate::client::record_compaction_stream_event(event)?;
                }
                self.pending.extend(remaining);
                if let Some(event) = self.pending.pop_front() {
                    // Observe it like any other event: a frame recovered here
                    // is still a frame upstream sent, and skipping this is how
                    // a trailing `message_stop` used to go unaccounted for.
                    self.observe_event(&event);
                    return Ok(Some(event));
                }
                if self.completion == MessageCompletion::LogicalStop {
                    let event = StreamEvent::MessageStop(MessageStopEvent {});
                    self.observe_event(&event);
                    return Ok(Some(event));
                }
                if self.completion == MessageCompletion::AwaitingEvent {
                    return Err(ApiError::incomplete_stream(
                        "Anthropic",
                        &self.request.model,
                        "response ended before the first message event",
                    ));
                }
                // A proxy can close exactly between SSE frames and deliver a
                // complete HTTP body. Without a model stop this is still an
                // interruption. Route it through the same recovery and usage
                // accounting as a truncated HTTP body.
                if self.completion == MessageCompletion::Streaming {
                    return Err(ApiError::incomplete_stream(
                        "Anthropic",
                        &self.request.model,
                        "response ended before a stop reason or message_stop",
                    ));
                }
                return Ok(None);
            }

            let chunk = if let Some(deadline) = self.terminal_deadline {
                if let Ok(chunk) = tokio::time::timeout_at(deadline, self.response.chunk()).await {
                    chunk
                } else {
                    self.done = true;
                    continue;
                }
            } else {
                self.response.chunk().await
            };
            match chunk {
                Ok(Some(chunk)) => {
                    self.progress.observe_chunk(chunk.len());
                    let parsed = self.parser.push(&chunk);
                    self.observe_message_metadata();
                    let events = parsed.map_err(|error| self.record_refusal(error))?;
                    for event in &events {
                        crate::client::record_compaction_stream_event(event)?;
                    }
                    self.progress.sse_events_read +=
                        u64::try_from(events.len()).unwrap_or(u64::MAX);
                    self.progress.parsed_chunk(self.parser.pending_bytes());
                    self.pending.extend(events);
                }
                Ok(None) => {
                    self.done = true;
                }
                // A body read error before the terminal event is a truncated
                // stream, just like a partial SSE frame at clean HTTP EOF.
                // Preserve that transport classification for recovery callers.
                // A confirmed logical end may survive a broken terminal tail.
                Err(_) if self.completion.has_stop() => {
                    self.done = true;
                }
                Err(error) => {
                    return Err(ApiError::incomplete_stream(
                        "Anthropic",
                        &self.request.model,
                        &error.to_string(),
                    ));
                }
            }
        }
    }

    fn record_refusal(&mut self, error: ApiError) -> ApiError {
        if let ApiError::ProviderRefusal {
            model,
            category,
            explanation,
            usage,
            ..
        } = &error
        {
            self.done = true;
            self.pending.clear();
            if let Some(usage) = usage {
                self.latest_usage = Some((**usage).clone());
            }
            self.record_usage_once();
            if let Some(tracer) = &self.session_tracer {
                let attributes = serde_json::json!({
                    "request_id": self.client_request_id,
                    "model": model,
                    "category": category,
                    "explanation": explanation
                });
                tracer.record("provider_refusal", attributes.as_object().unwrap().clone());
            }
        }
        error
    }

    fn observe_message_metadata(&mut self) {
        if let Some(metadata) = self.parser.take_message_metadata() {
            record_thinking_transformations(
                &metadata,
                self.session_tracer.as_ref(),
                self.client_request_id.as_deref(),
            );
            if let Some(diagnostics) = &self.cache_diagnostics {
                diagnostics.observe(metadata);
            }
        }
    }

    fn observe_event(&mut self, event: &StreamEvent) {
        if self.completion == MessageCompletion::AwaitingEvent {
            self.completion = MessageCompletion::Streaming;
        }
        self.progress.observe_event(event);
        match event {
            StreamEvent::MessageStart(start) => {
                if let Some(observation) = &mut self.observation {
                    observation.message_starts += 1;
                }
                self.latest_usage
                    .get_or_insert_with(Usage::default)
                    .merge_snapshot(start.message.usage.clone());
            }
            StreamEvent::MessageDelta(MessageDeltaEvent { usage, delta, .. }) => {
                self.latest_usage
                    .get_or_insert_with(Usage::default)
                    .merge_snapshot(usage.clone());
                // Content is complete, but finish the protocol before releasing
                // the response. Closing here made completion depend on packet
                // boundaries and could drop a separately framed message_stop.
                // One absolute grace deadline prevents a keepalive-only proxy
                // from holding up the next turn indefinitely.
                if delta.stop_reason.is_some() {
                    if self.completion == MessageCompletion::Streaming {
                        self.completion = MessageCompletion::LogicalStop;
                    }
                    self.terminal_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + std::time::Duration::from_secs(1)
                    });
                    // Record the usage *here*, not only on `message_stop`.
                    // A missing terminal tail must not drop usage or the cache
                    // ledger. The eventual real/synthetic stop is idempotent.
                    self.record_usage_once();
                }
            }
            StreamEvent::MessageStop(_) => {
                self.done = true;
                self.completion = MessageCompletion::TerminalStop;
                self.record_usage_once();
            }
            _ => {}
        }
    }

    /// Report the final usage of this message exactly once.
    ///
    /// Idempotent because the logical end of a message can be observed twice —
    /// `message_delta` carrying a `stop_reason` and then `message_stop` — and
    /// which of the two arrives is not guaranteed.
    fn record_usage_once(&mut self) {
        if let Some(usage) = &self.latest_usage {
            runtime::compaction_scope::record_usage(usage.token_usage());
        }

        if self.usage_recorded {
            return;
        }
        // No usage seen yet means there is nothing to report; leave the flag
        // clear so a later frame that does carry usage still gets recorded.
        let Some(usage) = self.latest_usage.clone() else {
            return;
        };
        runtime::compaction_scope::record_usage(usage.token_usage());
        let mut observation = self.observation.clone();
        if let Some(observation) = &mut observation {
            observation.response_completed_ms = crate::cache_observation::now_ms();
            observation.completed = self.completion.has_stop();
        }
        if let Some(prompt_cache) = &self.prompt_cache {
            let record = prompt_cache.record_usage_observed(
                &self.request,
                &usage,
                crate::prompt_cache::ResponseTraceIds {
                    gateway: self.gateway_request_id.clone(),
                    // The stream has held this since the response headers
                    // arrived; it used to be dropped because the row was built
                    // from a `MessageResponse` the streaming path never has.
                    provider: self.request_id.clone(),
                },
                observation,
            );
            *self
                .last_prompt_cache_record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(record);
        }
        if let Some(tracer) = &self.session_tracer {
            // Use client_request_id if available, otherwise generate a fallback
            let request_id = self
                .client_request_id
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            tracer.record_usage_snapshot(
                request_id,
                telemetry::UsageTokens {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_creation_input_tokens: usage.cache_creation_input_tokens,
                    cache_read_input_tokens: usage.cache_read_input_tokens,
                    reported_total_tokens: usage.reported_total_tokens,
                },
                telemetry::UsageCost {
                    units: usage.cost_units,
                    currency: usage.cost_currency.as_deref(),
                },
            );
        }
        self.usage_recorded = true;
    }
}

impl Drop for MessageStream {
    fn drop(&mut self) {
        // The opt-in experiment keeps consumed usage from interrupted streams,
        // explicitly marked incomplete; it never turns them into successes.
        if self.observation.is_some() && !self.usage_recorded {
            self.record_usage_once();
        }
    }
}

fn retry_disabled(headers: &reqwest::header::HeaderMap) -> bool {
    headers
        .get("x-should-retry")
        .is_some_and(|value| value == "false")
}

async fn expect_success(response: reqwest::Response) -> Result<reqwest::Response, ApiError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }

    let request_id = request_id_from_headers(response.headers());
    let retry_after = parse_retry_after(response.headers());
    let retry_disabled = retry_disabled(response.headers());
    let body = response.text().await.unwrap_or_else(|_| String::new());
    let parsed_error = serde_json::from_str::<ProviderErrorEnvelope>(&body).ok();
    let mut error_type = parsed_error.as_ref().and_then(|error| error.error.kind());
    let message = parsed_error.and_then(|error| error.error.message);
    // Older SudoRouter relays wrap the backend's specific conflict as
    // unknown_error. Match only its exact stable message on a 409.
    let session_conflict = status == reqwest::StatusCode::CONFLICT
        && (error_type.as_deref() == Some("session_backend_conflict")
            || message.as_deref()
                == Some("This conversation is bound to a different account, key or backend."));
    if session_conflict {
        error_type = Some("session_backend_conflict".to_owned());
    }
    let retryable = !retry_disabled
        && !session_conflict
        && (crate::error::is_retryable_http_status(status.as_u16())
            || crate::error::is_retryable_masked_400(status, &body));

    Err(ApiError::Api {
        status,
        error_type,
        message,
        request_id,
        body,
        retryable,
        suggested_action: None,
        retry_after,
    })
}

/// Anthropic API keys (`sk-ant-*`) are accepted over the `x-api-key` header
/// and rejected with HTTP 401 "Invalid bearer token" when sent as a Bearer
/// token via `PROXY_AUTH_TOKEN`. When we detect this exact shape, append a
/// hint to the error message that points the user at the one-line fix.
const SK_ANT_BEARER_HINT: &str = "sk-ant-* keys go in ANTHROPIC_API_KEY (x-api-key header), not PROXY_AUTH_TOKEN (Bearer header). Move your key to ANTHROPIC_API_KEY.";

fn enrich_bearer_auth_error(error: ApiError, auth: &AuthSource) -> ApiError {
    let ApiError::Api {
        status,
        error_type,
        message,
        request_id,
        body,
        retryable,
        suggested_action,
        retry_after,
    } = error
    else {
        return error;
    };
    if status.as_u16() != 401 {
        return ApiError::Api {
            status,
            error_type,
            message,
            request_id,
            body,
            retryable,
            suggested_action,
            retry_after,
        };
    }
    let Some(bearer_token) = auth.bearer_token() else {
        return ApiError::Api {
            status,
            error_type,
            message,
            request_id,
            body,
            retryable,
            suggested_action,
            retry_after,
        };
    };
    if !bearer_token.starts_with("sk-ant-") {
        return ApiError::Api {
            status,
            error_type,
            message,
            request_id,
            body,
            retryable,
            suggested_action,
            retry_after,
        };
    }
    // Only append the hint when the AuthSource is pure BearerToken. If both
    // api_key and bearer_token are present (`ApiKeyAndBearer`), the x-api-key
    // header is already being sent alongside the Bearer header and the 401
    // is coming from a different cause — adding the hint would be misleading.
    if auth.api_key().is_some() {
        return ApiError::Api {
            status,
            error_type,
            message,
            request_id,
            body,
            retryable,
            suggested_action,
            retry_after,
        };
    }
    let enriched_message = match message {
        Some(existing) => Some(format!("{existing} — hint: {SK_ANT_BEARER_HINT}")),
        None => Some(format!("hint: {SK_ANT_BEARER_HINT}")),
    };
    ApiError::Api {
        status,
        error_type,
        message: enriched_message,
        request_id,
        body,
        retryable,
        suggested_action,
        retry_after,
    }
}

/// Anthropic's minimum `thinking.budget_tokens`. The API rejects a smaller
/// budget, and additionally requires `budget_tokens < max_tokens` (thinking
/// tokens are drawn from the same `max_tokens` pool as the visible response).
const MIN_THINKING_BUDGET: u32 = runtime::model_capabilities::MIN_THINKING_BUDGET_TOKENS;

/// Remove beta-only body fields that the standard `/v1/messages` and
/// `/v1/messages/count_tokens` endpoints reject as `Extra inputs are not
/// permitted`. The `betas` opt-in is communicated via the `anthropic-beta`
/// HTTP header on these endpoints, never as a JSON body field.
fn strip_unsupported_beta_body_fields(body: &mut Value, request: &MessageRequest) {
    if let Some(object) = body.as_object_mut() {
        object.remove("betas");
        // These fields are OpenAI-compatible only; Anthropic rejects them.
        object.remove("frequency_penalty");
        object.remove("presence_penalty");
        // Anthropic effort belongs under output_config; this OpenAI field must
        // never leak through whole-request serialization or extraBody.
        object.remove("reasoning_effort");
        // Anthropic uses "stop_sequences" not "stop". Convert if present.
        if let Some(stop_val) = object.remove("stop") {
            if stop_val.as_array().is_some_and(|a| !a.is_empty()) {
                object.insert("stop_sequences".to_string(), stop_val);
            }
        }
        // Extended thinking draws `budget_tokens` from the same `max_tokens`
        // pool as the visible response, so the API requires
        // `1024 <= budget_tokens < max_tokens`. Enable it only when the output
        // budget is large enough to host a thinking budget; otherwise fall back
        // to no thinking (a model whose max output is <= 1024 cannot think).
        //
        // Select the wire contract per model. Opus 4.8 rejects manual budgets;
        // Opus 5.5 and the 5.6 models additionally reject disabled thinking. Legacy budgeted
        // models retain their validated route behavior: do not switch those
        // without live acceptance of readable output and tool continuations.
        let thinking_mode = runtime::model_capabilities::anthropic_thinking_mode(&request.model);
        if runtime::claude_defaults(&request.model).is_some_and(|spec| !spec.sampling_supported) {
            // These models reject even default sampling values.
            object.remove("temperature");
            object.remove("top_p");
            object.remove("top_k");
        }
        if thinking_mode == runtime::model_capabilities::AnthropicThinkingMode::AdaptiveAlways
            || (thinking_mode == runtime::model_capabilities::AnthropicThinkingMode::Adaptive
                && request.thinking_enabled)
        {
            // Adaptive models reject budget_tokens. Always-on models use display
            // to hide summaries; optional models omit thinking when disabled.
            // Mode and effort stay independent of the output cap so compaction
            // can reuse the ordinary turn's prefix.
            let thinking = object
                .entry("thinking")
                .or_insert_with(|| serde_json::json!({}));
            if !thinking.is_object() {
                *thinking = serde_json::json!({});
            }
            let thinking = thinking
                .as_object_mut()
                .expect("thinking object initialized");
            thinking.remove("budget_tokens");
            thinking.insert("type".into(), serde_json::json!("adaptive"));
            thinking.insert(
                "display".into(),
                serde_json::json!(if request.thinking_enabled {
                    "summarized"
                } else {
                    "omitted"
                }),
            );
        } else if request.thinking_enabled && request.max_tokens > MIN_THINKING_BUDGET {
            // The budget is a property of the *model*, not of this request's
            // output cap, because the value of the thinking parameter is part
            // of Anthropic's cache key. Deriving it here from
            // `request.max_tokens / 2` is what made a cache-safe compaction
            // request — same system, same tools, byte-identical message prefix,
            // but a smaller `max_tokens` — declare `budget_tokens: 6000` where
            // the turn it was replaying had declared 32000, and read nothing
            // for it. See `runtime::model_capabilities::thinking_budget_tokens`
            // for the measurement; both arms were HTTP 200, so this failure has
            // no symptom other than the bill.
            //
            // The clamp below is the API's `budget_tokens < max_tokens` rule.
            // It keeps the old `max_tokens / 2` split for a cap too small to
            // host the model's budget, so a small request still reserves half
            // its output for the visible response instead of spending all but
            // one token on thinking. Requests in that range (titles, one-line
            // classifications) have a prefix of their own and nothing to share
            // with a turn.
            let model_budget = runtime::model_capabilities::thinking_budget_tokens(&request.model);
            let budget_tokens = if model_budget < request.max_tokens {
                model_budget
            } else {
                (request.max_tokens / 2)
                    .max(MIN_THINKING_BUDGET)
                    .min(request.max_tokens - 1)
            };
            object.insert(
                "thinking".to_string(),
                serde_json::json!({
                    "type": "enabled",
                    "budget_tokens": budget_tokens,
                }),
            );
        } else {
            // Strip thought_signature from tool_use content blocks. The API
            // rejects this field when extended thinking is not enabled.
            strip_thought_signatures(object);
        }
        // Effort controls text and tool calls even when thinking is disabled.
        // Keep it independent of both thinking mode and the output cap.
        if let Some(effort) =
            runtime::effort::claude_effort(&request.model, request.reasoning_effort.as_deref())
        {
            let output = object
                .entry("output_config")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(output) = output.as_object_mut() {
                output.insert("effort".into(), Value::String(effort.to_string()));
            }
        }
    }
}

/// Beta that turns on Anthropic's server-side cache diagnosis.
const CACHE_DIAGNOSIS_BETA: &str = "cache-diagnosis-2026-04-07";
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

/// Record acknowledgment and bounded enum/path metadata, never provider blocks.
fn record_thinking_transformations(
    metadata: &crate::sse::MessageMetadata,
    tracer: Option<&SessionTracer>,
    request_id: Option<&str>,
) {
    let (Some(tracer), Some(transformations)) = (
        tracer,
        metadata
            .input_transformations
            .as_ref()
            .and_then(Value::as_array),
    ) else {
        return;
    };
    let safe: Vec<Value> = transformations
        .iter()
        .take(128)
        .map(|entry| {
            let mut safe = serde_json::Map::new();
            for key in ["type", "reason", "path"] {
                if let Some(value) = entry.get(key).and_then(Value::as_str).filter(|value| {
                    value.len() <= 160
                        && value
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.'))
                }) {
                    safe.insert(key.into(), Value::String(value.into()));
                }
            }
            Value::Object(safe)
        })
        .collect();
    tracer.record(
        "thinking_input_transformations",
        serde_json::json!({
            "request_id":request_id, "count":transformations.len(), "transformations":safe
        })
        .as_object()
        .expect("metadata object")
        .clone(),
    );
}

/// Whether to ask the API where the prompt cache broke
/// (`SUDOCODE_CACHE_DIAGNOSTICS=1`).
///
/// Worth having as a switch rather than a local patch: `SUDOCODE_DUMP_REQUESTS`
/// can only show what *this process* serialised, so when consecutive bodies are
/// byte-identical and the cache still misses, it has nothing left to say — the
/// bytes could still be altered downstream (a gateway rewriting the body, a
/// proxy rotating upstream accounts so the cache namespace changes) and usage
/// totals report only *that* reads collapsed, never where. Cache diagnosis is
/// the server's own answer, so it distinguishes "we sent something different"
/// from "what arrived was different from what we sent".
fn cache_diagnostics_enabled() -> bool {
    std::env::var("SUDOCODE_CACHE_DIAGNOSTICS").is_ok_and(|value| {
        let value = value.trim();
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// Write the request body that is about to be sent to `SUDOCODE_DUMP_REQUESTS`,
/// if that variable names a directory. Off by default; costs one env read.
///
/// **Why the copy is taken here and not from the wire.** Diagnosing prompt-cache
/// misses needs the exact bytes of consecutive requests, and every instrument we
/// reached for first changed what it measured: a recording proxy buffered the
/// response and broke SSE, so the client retried and every request looked like it
/// was sent twice; `tcpdump` dropped packets on ~900KB bodies and the request
/// could not be reassembled; a bare TCP tee terminated TLS and voided the cache
/// it was supposed to observe. This call site is after serialisation and before
/// the send, so it can only add a copy on disk — the bytes on the wire are the
/// same whether it runs or not. That property is the whole point of it.
pub(super) fn dump_request_body(tracer: Option<&SessionTracer>, kind: &str, body: &Value) {
    if crate::client::projected() || tracer.is_some_and(SessionTracer::content_restricted) {
        return;
    }
    let Some(dir) = dump_request_dir() else {
        return;
    };
    let _ = write_request_dump(std::path::Path::new(&dir), kind, body);
}

/// The dump directory, or `None` when the switch is off. An unset variable and
/// an empty one both mean off, so `SUDOCODE_DUMP_REQUESTS=` disables it without
/// writing into the process's working directory.
fn dump_request_dir() -> Option<String> {
    dump_dir_from_env(std::env::var("SUDOCODE_DUMP_REQUESTS").ok().as_deref())
}

fn dump_dir_from_env(value: Option<&str>) -> Option<String> {
    match value {
        Some(dir) if !dir.is_empty() => Some(dir.to_string()),
        _ => None,
    }
}

/// Serialise `body` exactly as the request does and write it under `dir`.
/// Returns the file written, or `None` if anything failed — dumping is a
/// diagnostic and must never affect the request it is observing.
fn write_request_dump(
    dir: &std::path::Path,
    kind: &str,
    body: &Value,
) -> Option<std::path::PathBuf> {
    let text = serde_json::to_string(body).ok()?;
    std::fs::create_dir_all(dir).ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    // Nanos disambiguate requests that land in the same millisecond; without
    // them a fast tool loop silently overwrites its own earlier dumps, which
    // would make consecutive-request diffing miss exactly the pairs we care about.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let path = dir.join(format!("{stamp}-{nanos:09}-{kind}.json"));
    std::fs::write(&path, text).ok()?;
    Some(path)
}

fn add_sudorouter_headers(
    headers: &mut Vec<(String, String)>,
    url: &str,
    request: &MessageRequest,
    metadata_scope: Option<MetadataScope>,
) {
    let Ok(url) = reqwest::Url::parse(url) else {
        return;
    };
    if !is_sudorouter(&url) {
        return;
    }
    if request.stream && request.messages.len() > 1 {
        headers.push(("x-sudoapi-history-progress".into(), "stream".into()));
    }
    let (Some(scope), Some(metadata)) = (metadata_scope, &request.metadata) else {
        return;
    };
    if let Some(parent) = metadata
        .affinity_session_id
        .as_deref()
        .filter(|_| url.scheme() == "https")
    {
        headers.push((
            "x-sudorouter-session-affinity".into(),
            scope.key(metadata, parent),
        ));
    }
}

fn is_sudorouter(url: &reqwest::Url) -> bool {
    url.host_str()
        .is_some_and(|host| host == "sudorouter.ai" || host.ends_with(".sudorouter.ai"))
}

/// Encode both the current conversation and its optional parent in the same
/// format. Only the first-party router can route on the explicit session
/// header without the compatibility device envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetadataScope {
    Provider,
    RouterSession,
}

impl MetadataScope {
    fn key(self, metadata: &RequestMetadata, session: &str) -> String {
        match self {
            Self::Provider => metadata.user_id_for_session(session),
            Self::RouterSession => serde_json::json!({ "session_id": session }).to_string(),
        }
    }
}

impl AnthropicClient {
    /// Preserve caller-provided metadata and its ownership of affinity. The
    /// router uses `X-Session-Id` for checkpoint identity and the serialized
    /// session key for routing. Neither requires a hash of the local OS user.
    fn apply_request_metadata(
        &self,
        body: &mut Value,
        request: &MessageRequest,
    ) -> Option<MetadataScope> {
        let metadata = request.metadata.as_ref()?;
        let object = body.as_object_mut()?;
        if metadata.session_id.is_empty() || object.contains_key("metadata") {
            return None;
        }
        let scope = if matches!(self.auth, AuthSource::ApiKey(_))
            && metadata.account_uuid.as_deref().is_none_or(str::is_empty)
            && self.http.session_header_value(request).is_some()
            && self.supports_sudorouter_affinity()
        {
            MetadataScope::RouterSession
        } else {
            MetadataScope::Provider
        };
        let key = scope.key(metadata, &metadata.session_id);
        object.insert("metadata".into(), serde_json::json!({ "user_id": key }));
        Some(scope)
    }
}

/// Translate provider-agnostic [`CacheHints`] into Anthropic-specific
/// `cache_control` markers on the JSON body.
///
/// - `system_static` → global cache when every preceding tool is globally
///   scoped; otherwise use the ordinary cache scope
/// - `system_dynamic` → system block with `cache_control: {type: "ephemeral"}`
/// - `breakpoint_last_message` → `cache_control: {type: "ephemeral"}` on the last
///   content block of the last message
fn apply_cache_hints(body: &mut Value, request: &MessageRequest, ttl_1h: bool) {
    // One helper rather than three literals: the TTL has to be identical on
    // every block of a request. A request that mixes TTLs splits its own
    // prefix, which is the failure this is meant to avoid.
    let cache_control = |scope_global: bool| -> Value {
        let mut cc = serde_json::Map::new();
        cc.insert("type".to_string(), Value::String("ephemeral".to_string()));
        if ttl_1h {
            cc.insert("ttl".to_string(), Value::String("1h".to_string()));
        }
        if scope_global {
            cc.insert("scope".to_string(), Value::String("global".to_string()));
        }
        Value::Object(cc)
    };
    let Some(hints) = &request.cache_hints else {
        return;
    };
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    // Tools precede system blocks in the cached prefix. Static system text
    // alone cannot make a prefix containing ordinary tools globally scoped.
    let is_global_prefix = match obj.get("tools") {
        None => true,
        Some(Value::Array(tools)) => tools.iter().all(|tool| {
            tool.get("cache_control")
                .and_then(|cache| cache.get("scope"))
                .and_then(Value::as_str)
                == Some("global")
        }),
        Some(_) => false,
    };

    // --- System blocks ---
    let mut system_blocks: Vec<Value> = Vec::new();
    if let Some(text) = &hints.system_static {
        if !text.is_empty() {
            system_blocks.push(serde_json::json!({
                "type": "text",
                "text": text,
                "cache_control": cache_control(is_global_prefix),
            }));
        }
    }
    if let Some(text) = &hints.system_dynamic {
        if !text.is_empty() {
            system_blocks.push(serde_json::json!({
                "type": "text",
                "text": text,
                "cache_control": cache_control(false),
            }));
        }
    }
    if !system_blocks.is_empty() {
        obj.insert("system".to_string(), Value::Array(system_blocks));
    }

    // --- Message breakpoint ---
    if hints.breakpoint_last_message {
        if let Some(Value::Array(messages)) = obj.get_mut("messages") {
            if let Some(last_msg) = messages.last_mut() {
                if let Some(Value::Array(content)) = last_msg.get_mut("content") {
                    if let Some(last_block) = content.last_mut() {
                        if let Some(block_obj) = last_block.as_object_mut() {
                            block_obj.insert("cache_control".to_string(), cache_control(false));
                        }
                    }
                }
            }
        }
    }
}

/// Walk `messages[].content[]` and remove `thought_signature` from any
/// `tool_use` content blocks. Only called when `thinking_enabled` is false —
/// the API rejects this field when extended thinking is not enabled.
fn strip_thought_signatures(body: &mut Map<String, Value>) {
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            if let Some(Value::Array(content)) = msg.get_mut("content") {
                for block in content.iter_mut() {
                    if let Some(obj) = block.as_object_mut() {
                        if obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                            obj.remove("thought_signature");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::http_transport::{request_id_from_headers, RetryPolicy};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use runtime::{clear_oauth_credentials, save_oauth_credentials, OAuthConfig};

    use super::{
        now_unix_timestamp, oauth_token_is_expired, resolve_saved_oauth_token,
        resolve_startup_auth_source, AnthropicClient, AuthSource, OAuthTokenSet,
    };
    use crate::types::{ContentBlockDelta, MessageRequest};

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::test_env_lock()
    }

    fn temp_config_home() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "api-oauth-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ))
    }

    fn cleanup_temp_config_home(config_home: &std::path::Path) {
        match std::fs::remove_dir_all(config_home) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("cleanup temp dir: {error}"),
        }
    }

    fn sample_oauth_config(token_url: String) -> OAuthConfig {
        OAuthConfig {
            client_id: "runtime-client".to_string(),
            authorize_url: "https://console.test/oauth/authorize".to_string(),
            token_url,
            callback_port: Some(4545),
            manual_redirect_url: Some("https://console.test/oauth/callback".to_string()),
            scopes: vec!["org:read".to_string(), "user:write".to_string()],
        }
    }

    fn spawn_token_server(response_body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let address = listener.local_addr().expect("local addr");
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept connection");
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer).expect("read request");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        });
        format!("http://{address}/oauth/token")
    }

    #[test]
    fn read_api_key_requires_presence() {
        let _guard = env_lock();
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        std::env::remove_var("CLAUDE_CODE_OAUTH_TOKEN");
        std::env::remove_var("SUDO_CODE_CONFIG_HOME");
        let error = super::read_api_key().expect_err("missing key should error");
        assert!(matches!(
            error,
            crate::error::ApiError::MissingCredentials { .. }
        ));
    }

    #[test]
    fn read_api_key_requires_non_empty_value() {
        let _guard = env_lock();
        std::env::set_var("PROXY_AUTH_TOKEN", "");
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        std::env::remove_var("CLAUDE_CODE_OAUTH_TOKEN");
        let error = super::read_api_key().expect_err("empty key should error");
        assert!(matches!(
            error,
            crate::error::ApiError::MissingCredentials { .. }
        ));
        std::env::remove_var("PROXY_AUTH_TOKEN");
    }

    #[test]
    fn read_api_key_prefers_api_key_env() {
        let _guard = env_lock();
        std::env::set_var("PROXY_AUTH_TOKEN", "auth-token");
        std::env::set_var("ANTHROPIC_API_KEY", "legacy-key");
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        assert_eq!(
            super::read_api_key().expect("api key should load"),
            "legacy-key"
        );
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
    }

    #[test]
    fn read_auth_token_reads_auth_token_env() {
        let _guard = env_lock();
        std::env::set_var("PROXY_AUTH_TOKEN", "auth-token");
        assert_eq!(super::read_auth_token().as_deref(), Some("auth-token"));
        std::env::remove_var("PROXY_AUTH_TOKEN");
    }

    #[test]
    fn oauth_token_maps_to_bearer_auth_source() {
        let auth = AuthSource::from(OAuthTokenSet {
            access_token: "access-token".to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_at: Some(123),
            scopes: vec!["scope:a".to_string()],
        });
        assert_eq!(auth.bearer_token(), Some("access-token"));
        assert_eq!(auth.api_key(), None);
    }

    #[test]
    fn auth_source_from_env_prefers_api_key_over_proxy_token() {
        let _guard = env_lock();
        std::env::set_var("PROXY_AUTH_TOKEN", "proxy-token");
        std::env::set_var("ANTHROPIC_API_KEY", "api-key");
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        let auth = AuthSource::from_env().expect("env auth");
        assert_eq!(auth.api_key(), Some("api-key"));
        assert_eq!(auth.bearer_token(), None);
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
    }

    #[test]
    fn auth_source_from_env_or_saved_uses_saved_oauth_when_env_absent() {
        let _guard = env_lock();
        let config_home = temp_config_home();
        std::env::set_var("SUDO_CODE_CONFIG_HOME", &config_home);
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
        // #182 item 2: from_env_or_saved now also reads the
        // ANTHROPIC_AUTH_TOKEN alias and CLAUDE_CODE_OAUTH_TOKEN, so a host
        // shell that exports either would short-circuit the saved-OAuth
        // fallback the test is exercising.
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        std::env::remove_var("CLAUDE_CODE_OAUTH_TOKEN");

        save_oauth_credentials(&runtime::OAuthTokenSet {
            access_token: "saved-access-token".to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_at: Some(now_unix_timestamp() + 300),
            scopes: vec!["scope:a".to_string()],
        })
        .expect("save oauth credentials");

        let auth = AuthSource::from_env_or_saved().expect("saved oauth should be used");
        assert_eq!(auth.bearer_token(), Some("saved-access-token"));

        clear_oauth_credentials().expect("clear credentials");
        std::env::remove_var("SUDO_CODE_CONFIG_HOME");
        cleanup_temp_config_home(&config_home);
    }

    #[test]
    fn oauth_token_expiry_uses_expires_at_timestamp() {
        assert!(oauth_token_is_expired(&OAuthTokenSet {
            access_token: "access-token".to_string(),
            refresh_token: None,
            expires_at: Some(1),
            scopes: Vec::new(),
        }));
        assert!(!oauth_token_is_expired(&OAuthTokenSet {
            access_token: "access-token".to_string(),
            refresh_token: None,
            expires_at: Some(now_unix_timestamp() + 60),
            scopes: Vec::new(),
        }));
    }

    #[test]
    fn resolve_saved_oauth_token_refreshes_expired_credentials() {
        let _guard = env_lock();
        let config_home = temp_config_home();
        std::env::set_var("SUDO_CODE_CONFIG_HOME", &config_home);
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
        save_oauth_credentials(&runtime::OAuthTokenSet {
            access_token: "expired-access-token".to_string(),
            refresh_token: Some("refresh-token".to_string()),
            expires_at: Some(1),
            scopes: vec!["scope:a".to_string()],
        })
        .expect("save expired oauth credentials");

        let token_url = spawn_token_server(
            "{\"access_token\":\"refreshed-token\",\"refresh_token\":\"fresh-refresh\",\"expires_at\":9999999999,\"scopes\":[\"scope:a\"]}",
        );
        let resolved = resolve_saved_oauth_token(&sample_oauth_config(token_url))
            .expect("resolve refreshed token")
            .expect("token set present");
        assert_eq!(resolved.access_token, "refreshed-token");
        let stored = runtime::load_oauth_credentials()
            .expect("load stored credentials")
            .expect("stored token set");
        assert_eq!(stored.access_token, "refreshed-token");

        clear_oauth_credentials().expect("clear credentials");
        std::env::remove_var("SUDO_CODE_CONFIG_HOME");
        cleanup_temp_config_home(&config_home);
    }

    #[test]
    fn resolve_startup_auth_source_uses_saved_oauth_when_no_env() {
        let _guard = env_lock();
        let config_home = temp_config_home();
        std::env::set_var("SUDO_CODE_CONFIG_HOME", &config_home);
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("ANTHROPIC_AUTH_TOKEN");
        std::env::remove_var("CLAUDE_CODE_OAUTH_TOKEN");

        save_oauth_credentials(&runtime::OAuthTokenSet {
            access_token: "saved-access-token".to_string(),
            refresh_token: Some("refresh".to_string()),
            expires_at: Some(now_unix_timestamp() + 300),
            scopes: vec!["scope:a".to_string()],
        })
        .expect("save oauth credentials");

        let auth = resolve_startup_auth_source(|| Ok(None)).expect("saved oauth should be used");
        assert_eq!(auth.bearer_token(), Some("saved-access-token"));

        clear_oauth_credentials().expect("clear credentials");
        std::env::remove_var("SUDO_CODE_CONFIG_HOME");
        cleanup_temp_config_home(&config_home);
    }

    #[test]
    fn resolve_saved_oauth_token_preserves_refresh_token_when_refresh_response_omits_it() {
        let _guard = env_lock();
        let config_home = temp_config_home();
        std::env::set_var("SUDO_CODE_CONFIG_HOME", &config_home);
        std::env::remove_var("PROXY_AUTH_TOKEN");
        std::env::remove_var("ANTHROPIC_API_KEY");
        save_oauth_credentials(&runtime::OAuthTokenSet {
            access_token: "expired-access-token".to_string(),
            refresh_token: Some("refresh-token".to_string()),
            expires_at: Some(1),
            scopes: vec!["scope:a".to_string()],
        })
        .expect("save expired oauth credentials");

        let token_url = spawn_token_server(
            "{\"access_token\":\"refreshed-token\",\"expires_at\":9999999999,\"scopes\":[\"scope:a\"]}",
        );
        let resolved = resolve_saved_oauth_token(&sample_oauth_config(token_url))
            .expect("resolve refreshed token")
            .expect("token set present");
        assert_eq!(resolved.access_token, "refreshed-token");
        assert_eq!(resolved.refresh_token.as_deref(), Some("refresh-token"));
        let stored = runtime::load_oauth_credentials()
            .expect("load stored credentials")
            .expect("stored token set");
        assert_eq!(stored.refresh_token.as_deref(), Some("refresh-token"));

        clear_oauth_credentials().expect("clear credentials");
        std::env::remove_var("SUDO_CODE_CONFIG_HOME");
        cleanup_temp_config_home(&config_home);
    }

    #[test]
    fn message_request_stream_helper_sets_stream_true() {
        let request = MessageRequest {
            model: "claude-opus-4-6".to_string(),
            max_tokens: 64,
            messages: vec![],
            system: None,
            tools: None,
            tool_choice: None,
            stream: false,
            ..Default::default()
        };

        assert!(request.with_streaming().stream);
    }

    #[test]
    fn backoff_doubles_until_maximum() {
        let policy = RetryPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(25),
        };
        // Verify with_retry_policy wires through correctly.
        let client = AnthropicClient::new("test-key").with_retry_policy(
            policy.max_retries,
            policy.initial_backoff,
            policy.max_backoff,
        );
        assert_eq!(client.retry_policy.max_retries, 3);
        assert_eq!(
            client.retry_policy.initial_backoff,
            Duration::from_millis(10)
        );
        assert_eq!(client.retry_policy.max_backoff, Duration::from_millis(25));
    }

    #[test]
    fn tool_delta_variant_round_trips() {
        let delta = ContentBlockDelta::InputJsonDelta {
            partial_json: "{\"city\":\"Paris\"}".to_string(),
        };
        let encoded = serde_json::to_string(&delta).expect("delta should serialize");
        let decoded: ContentBlockDelta =
            serde_json::from_str(&encoded).expect("delta should deserialize");
        assert_eq!(decoded, delta);
    }

    #[test]
    fn request_id_uses_primary_or_fallback_header() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("request-id", "req_primary".parse().expect("header"));
        assert_eq!(
            request_id_from_headers(&headers).as_deref(),
            Some("req_primary")
        );

        headers.clear();
        headers.insert("x-request-id", "req_fallback".parse().expect("header"));
        assert_eq!(
            request_id_from_headers(&headers).as_deref(),
            Some("req_fallback")
        );
    }

    #[test]
    fn auth_source_applies_headers() {
        let auth = AuthSource::ApiKeyAndBearer {
            api_key: "test-key".to_string(),
            bearer_token: "proxy-token".to_string(),
        };
        let request = auth
            .apply(reqwest::Client::new().post("https://example.test"))
            .build()
            .expect("request build");
        let headers = request.headers();
        assert_eq!(
            headers.get("x-api-key").and_then(|v| v.to_str().ok()),
            Some("test-key")
        );
        assert_eq!(
            headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer proxy-token")
        );
    }

    #[test]
    fn cache_diagnostics_is_off_unless_explicitly_enabled() {
        // Guards the default: this adds a beta header and a body field to every
        // request, so an accidental truthy reading of "0"/"false" would change
        // the wire format for everyone.
        for value in ["", "0", "false", "FALSE"] {
            std::env::set_var("SUDOCODE_CACHE_DIAGNOSTICS", value);
            assert!(
                !super::cache_diagnostics_enabled(),
                "{value:?} must not enable cache diagnostics"
            );
        }
        for value in ["1", "true", "yes"] {
            std::env::set_var("SUDOCODE_CACHE_DIAGNOSTICS", value);
            assert!(
                super::cache_diagnostics_enabled(),
                "{value:?} should enable cache diagnostics"
            );
        }
        std::env::remove_var("SUDOCODE_CACHE_DIAGNOSTICS");
        assert!(!super::cache_diagnostics_enabled());
    }

    #[test]
    fn dump_is_off_unless_the_variable_names_a_directory() {
        // Unset and empty both mean off. Empty especially: treating it as a
        // path would scatter request bodies through the working directory.
        assert_eq!(super::dump_dir_from_env(None), None);
        assert_eq!(super::dump_dir_from_env(Some("")), None);
        assert_eq!(
            super::dump_dir_from_env(Some("/tmp/dumps")),
            Some("/tmp/dumps".to_string())
        );
    }

    #[test]
    fn dumped_json_is_byte_identical_to_the_body_that_would_be_sent() {
        let dir = std::env::temp_dir().join(format!(
            "scode-dump-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "system": [{"type": "text", "text": "static", "cache_control": {"type": "ephemeral"}}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        });

        let path = super::write_request_dump(&dir, "messages", &body).expect("dump written");

        let on_disk = std::fs::read_to_string(&path).expect("read dump");
        // The dump must be the exact string the HTTP body is built from — not a
        // pretty-printed or re-ordered rendering of it. A dump that differs from
        // the wire by even key order is useless for diffing consecutive requests,
        // which is the only thing this switch exists to support.
        assert_eq!(on_disk, serde_json::to_string(&body).expect("serialize"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn consecutive_dumps_in_the_same_millisecond_do_not_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "scode-dump-collide-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let body = serde_json::json!({"model": "claude-sonnet-4-6"});
        let mut paths = std::collections::HashSet::new();
        for _ in 0..20 {
            paths.insert(super::write_request_dump(&dir, "messages", &body).expect("dump"));
        }

        assert_eq!(
            paths.len(),
            20,
            "each dump needs its own file; a fast tool loop would otherwise \
             overwrite the very request pairs the dump is meant to compare"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_unsupported_beta_body_fields_removes_betas_array() {
        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "betas": ["claude-code-20250219", "prompt-caching-scope-2026-01-05"],
            "metadata": {"source": "test"},
        });

        super::strip_unsupported_beta_body_fields(&mut body, &MessageRequest::default());

        assert!(
            body.get("betas").is_none(),
            "betas body field must be stripped before sending to /v1/messages"
        );
        assert_eq!(
            body.get("model").and_then(serde_json::Value::as_str),
            Some("claude-sonnet-4-6")
        );
        assert_eq!(body["max_tokens"], serde_json::json!(1024));
        assert_eq!(body["metadata"]["source"], serde_json::json!("test"));
    }

    #[test]
    fn strip_unsupported_beta_body_fields_is_a_noop_when_betas_absent() {
        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
        });
        let original = body.clone();

        super::strip_unsupported_beta_body_fields(&mut body, &MessageRequest::default());

        assert_eq!(body, original);
    }

    #[test]
    fn claude_56_uses_adaptive_thinking_without_sampling_parameters() {
        for model in [
            "claude-opus-5-6",
            "claude-sonnet-5-6",
            "vendor/CLAUDE-OPUS-5-6",
            "vendor/claude-sonnet-5-6",
        ] {
            assert_eq!(
                runtime::model_capabilities::request_max_output_tokens(model),
                128_000
            );
            for thinking_enabled in [true, false] {
                let request = MessageRequest {
                    model: model.to_string(),
                    max_tokens: 128_000,
                    thinking_enabled,
                    ..MessageRequest::default()
                };
                let mut body = serde_json::json!({
                    "model": model,
                    "max_tokens": request.max_tokens,
                    "temperature": 1,
                    "top_p": 1,
                    "top_k": 10,
                    "thinking": {"type": "enabled", "budget_tokens": 16000}
                });
                super::strip_unsupported_beta_body_fields(&mut body, &request);
                assert_eq!(body["thinking"]["type"], "adaptive");
                assert_eq!(
                    body["thinking"]["display"],
                    if thinking_enabled {
                        "summarized"
                    } else {
                        "omitted"
                    }
                );
                assert!(body["thinking"].get("budget_tokens").is_none());
                assert_eq!(body["output_config"]["effort"], "medium");
                for field in ["temperature", "top_p", "top_k"] {
                    assert!(body.get(field).is_none(), "{model} {field}");
                }
            }
        }
    }

    #[test]
    fn thinking_budget_stays_below_max_tokens_and_above_minimum() {
        // Regression guard for the Anthropic constraint
        // `1024 <= thinking.budget_tokens < max_tokens`. Setting the budget
        // equal to (or above) max_tokens returns a 400 invalid_request_error
        // that breaks every request once extended thinking is enabled.
        for max_tokens in [1025u32, 2048, 4096, 8192, 32_000, 64_000] {
            let mut body = serde_json::json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": max_tokens,
            });
            let request = MessageRequest {
                max_tokens,
                thinking_enabled: true,
                ..MessageRequest::default()
            };

            super::strip_unsupported_beta_body_fields(&mut body, &request);

            let thinking = body
                .get("thinking")
                .unwrap_or_else(|| panic!("thinking must be injected for max_tokens={max_tokens}"));
            assert_eq!(thinking["type"], "enabled");
            let budget = thinking["budget_tokens"]
                .as_u64()
                .expect("budget_tokens must be a number") as u32;
            assert!(
                budget >= super::MIN_THINKING_BUDGET,
                "budget {budget} must be >= {} (max_tokens={max_tokens})",
                super::MIN_THINKING_BUDGET
            );
            assert!(
                budget < max_tokens,
                "budget {budget} must be < max_tokens {max_tokens}"
            );
        }
    }

    #[test]
    fn thinking_budget_does_not_move_with_the_requests_output_cap() {
        // The value of `thinking` is part of Anthropic's prompt-cache key, so
        // two requests that share a prefix have to declare the same budget even
        // when they ask for different output caps. Deriving it from
        // `max_tokens / 2` broke precisely that: a turn asking for 64000
        // declared 32000, and the cache-safe compaction request replaying that
        // turn's prefix byte-for-byte asked for 12000, declared 6000, and read
        // none of it — at HTTP 200. Measured, three interleaved repetitions per
        // arm (`ladder/tools/cache_prefix_probe.py --pairs
        // budget-changed-on-turn2 thinking-on-returned`): budget changed on turn
        // 2 -> read 0 / write 3132, 3153; budget unchanged -> read 3041 / 3026 /
        // 3020.
        let budget_for = |max_tokens: u32| {
            let mut body = serde_json::json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": max_tokens,
            });
            let request = MessageRequest {
                model: "claude-sonnet-4-6".to_string(),
                max_tokens,
                thinking_enabled: true,
                ..MessageRequest::default()
            };
            super::strip_unsupported_beta_body_fields(&mut body, &request);
            body["thinking"]["budget_tokens"]
                .as_u64()
                .expect("budget_tokens must be a number") as u32
        };

        let turn = budget_for(64_000);
        assert_eq!(
            turn, 32_000,
            "a turn declares half of the model's request output budget"
        );
        assert_eq!(
            budget_for(44_000),
            turn,
            "a request with a smaller cap that can still host the budget must \
             declare the same number, or it cannot read the turn's prefix"
        );
        // A cap too small to host the budget still splits the output in half
        // rather than spending all but one token on thinking. Such requests
        // (titles, one-line classifications) have a prefix of their own.
        assert_eq!(budget_for(12_000), 6_000);
    }

    #[test]
    fn thinking_budget_is_explicit_not_adaptive() {
        // Guards a regression that a reader would otherwise introduce *by
        // following the documentation*. Anthropic deprecates `budget_tokens` in
        // favour of `thinking: {"type": "adaptive"}` on 4.6+ models, which makes
        // the explicit budget in `strip_unsupported_beta_body_fields` look like
        // code nobody updated.
        //
        // We do not reach the first-party API. Every request goes out over a
        // proxy route, and adaptive was measured there to bill `thinking_tokens`
        // as usual while returning an empty string as the visible text — we pay
        // for reasoning and render nothing. That is worse than not thinking, and
        // it fails silently: the request still returns 200.
        //
        // So this asserts the wire shape, not just the budget arithmetic. If
        // you are changing it, prove non-empty text comes back over the proxy
        // route first.
        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64_000,
        });
        let request = MessageRequest {
            max_tokens: 64_000,
            thinking_enabled: true,
            ..MessageRequest::default()
        };

        super::strip_unsupported_beta_body_fields(&mut body, &request);

        let thinking = body.get("thinking").expect("thinking must be injected");
        assert_eq!(
            thinking["type"], "enabled",
            "thinking must stay explicitly budgeted; adaptive returns empty \
             text on the proxy route while still billing thinking tokens"
        );
        assert!(
            thinking.get("budget_tokens").is_some(),
            "an explicit budget is the point: {thinking}"
        );
    }

    #[test]
    fn thinking_is_skipped_when_output_budget_too_small() {
        // A model whose max output is <= the minimum thinking budget cannot host
        // extended thinking; the request must omit `thinking` rather than emit an
        // invalid budget.
        let mut body = serde_json::json!({ "model": "m", "max_tokens": 1024 });
        let request = MessageRequest {
            max_tokens: 1024,
            thinking_enabled: true,
            ..MessageRequest::default()
        };

        super::strip_unsupported_beta_body_fields(&mut body, &request);

        assert!(
            body.get("thinking").is_none(),
            "thinking must be omitted when max_tokens <= MIN_THINKING_BUDGET"
        );
    }

    #[test]
    fn thinking_absent_when_disabled() {
        let mut body = serde_json::json!({ "model": "m", "max_tokens": 64_000 });
        let request = MessageRequest {
            max_tokens: 64_000,
            thinking_enabled: false,
            ..MessageRequest::default()
        };

        super::strip_unsupported_beta_body_fields(&mut body, &request);

        assert!(
            body.get("thinking").is_none(),
            "thinking must not be injected when thinking_enabled is false"
        );
    }

    #[test]
    fn strip_removes_openai_only_fields_and_converts_stop() {
        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "temperature": 0.7,
            "frequency_penalty": 0.5,
            "presence_penalty": 0.3,
            "stop": ["\n"],
        });

        super::strip_unsupported_beta_body_fields(&mut body, &MessageRequest::default());

        // temperature is kept (Anthropic supports it)
        assert_eq!(body["temperature"], serde_json::json!(0.7));
        // frequency_penalty and presence_penalty are removed
        assert!(
            body.get("frequency_penalty").is_none(),
            "frequency_penalty must be stripped for Anthropic"
        );
        assert!(
            body.get("presence_penalty").is_none(),
            "presence_penalty must be stripped for Anthropic"
        );
        // stop is renamed to stop_sequences
        assert!(body.get("stop").is_none(), "stop must be renamed");
        assert_eq!(body["stop_sequences"], serde_json::json!(["\n"]));
    }

    #[test]
    fn strip_does_not_add_empty_stop_sequences() {
        let mut body = serde_json::json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 1024,
            "stop": [],
        });

        super::strip_unsupported_beta_body_fields(&mut body, &MessageRequest::default());

        assert!(body.get("stop").is_none());
        assert!(
            body.get("stop_sequences").is_none(),
            "empty stop should not produce stop_sequences"
        );
    }

    #[test]
    fn rendered_request_body_strips_betas_for_standard_messages_endpoint() {
        let client = AnthropicClient::new("test-key").with_beta("tools-2026-04-01");
        let request = MessageRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 64,
            messages: vec![],
            system: None,
            tools: None,
            tool_choice: None,
            stream: false,
            ..Default::default()
        };

        let mut rendered = client
            .request_profile()
            .render_json_body(&request)
            .expect("body should render");
        assert!(
            rendered.get("betas").is_some(),
            "render_json_body still emits betas; the strip helper guards the wire format",
        );
        super::strip_unsupported_beta_body_fields(&mut rendered, &request);

        assert!(
            rendered.get("betas").is_none(),
            "betas must not appear in /v1/messages request bodies"
        );
        assert_eq!(
            rendered.get("model").and_then(serde_json::Value::as_str),
            Some("claude-sonnet-4-6")
        );
    }

    #[test]
    fn enrich_bearer_auth_error_appends_sk_ant_hint_on_401_with_pure_bearer_token() {
        // given
        let auth = AuthSource::BearerToken("sk-ant-api03-deadbeef".to_string());
        let error = crate::error::ApiError::Api {
            status: reqwest::StatusCode::UNAUTHORIZED,
            error_type: Some("authentication_error".to_string()),
            message: Some("Invalid bearer token".to_string()),
            request_id: Some("req_varleg_001".to_string()),
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        // when
        let enriched = super::enrich_bearer_auth_error(error, &auth);

        // then
        let rendered = enriched.to_string();
        assert!(
            rendered.contains("Invalid bearer token"),
            "existing provider message should be preserved: {rendered}"
        );
        assert!(
            rendered.contains(
                "sk-ant-* keys go in ANTHROPIC_API_KEY (x-api-key header), not PROXY_AUTH_TOKEN (Bearer header). Move your key to ANTHROPIC_API_KEY."
            ),
            "rendered error should include the sk-ant-* hint: {rendered}"
        );
        assert!(
            rendered.contains("[trace req_varleg_001]"),
            "request id should still flow through the enriched error: {rendered}"
        );
        match enriched {
            crate::error::ApiError::Api { status, .. } => {
                assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected Api variant, got {other:?}"),
        }
    }

    #[test]
    fn enrich_bearer_auth_error_leaves_non_401_errors_unchanged() {
        // given
        let auth = AuthSource::BearerToken("sk-ant-api03-deadbeef".to_string());
        let error = crate::error::ApiError::Api {
            status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            error_type: Some("api_error".to_string()),
            message: Some("internal server error".to_string()),
            request_id: None,
            body: String::new(),
            retryable: true,
            suggested_action: None,
            retry_after: None,
        };

        // when
        let enriched = super::enrich_bearer_auth_error(error, &auth);

        // then
        let rendered = enriched.to_string();
        assert!(
            !rendered.contains("sk-ant-*"),
            "non-401 errors must not be annotated with the bearer hint: {rendered}"
        );
        assert!(
            rendered.contains("internal server error"),
            "original message must be preserved verbatim: {rendered}"
        );
    }

    #[test]
    fn enrich_bearer_auth_error_ignores_401_when_bearer_token_is_not_sk_ant() {
        // given
        let auth = AuthSource::BearerToken("oauth-access-token-opaque".to_string());
        let error = crate::error::ApiError::Api {
            status: reqwest::StatusCode::UNAUTHORIZED,
            error_type: Some("authentication_error".to_string()),
            message: Some("Invalid bearer token".to_string()),
            request_id: None,
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        // when
        let enriched = super::enrich_bearer_auth_error(error, &auth);

        // then
        let rendered = enriched.to_string();
        assert!(
            !rendered.contains("sk-ant-*"),
            "oauth-style bearer tokens must not trigger the sk-ant-* hint: {rendered}"
        );
    }

    #[test]
    fn enrich_bearer_auth_error_skips_hint_when_api_key_header_is_also_present() {
        // given
        let auth = AuthSource::ApiKeyAndBearer {
            api_key: "sk-ant-api03-legitimate".to_string(),
            bearer_token: "sk-ant-api03-deadbeef".to_string(),
        };
        let error = crate::error::ApiError::Api {
            status: reqwest::StatusCode::UNAUTHORIZED,
            error_type: Some("authentication_error".to_string()),
            message: Some("Invalid bearer token".to_string()),
            request_id: None,
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        // when
        let enriched = super::enrich_bearer_auth_error(error, &auth);

        // then
        let rendered = enriched.to_string();
        assert!(
            !rendered.contains("sk-ant-*"),
            "hint should be suppressed when x-api-key header is already being sent: {rendered}"
        );
    }

    #[test]
    fn enrich_bearer_auth_error_ignores_401_when_auth_source_has_no_bearer() {
        // given
        let auth = AuthSource::ApiKey("sk-ant-api03-legitimate".to_string());
        let error = crate::error::ApiError::Api {
            status: reqwest::StatusCode::UNAUTHORIZED,
            error_type: Some("authentication_error".to_string()),
            message: Some("Invalid x-api-key".to_string()),
            request_id: None,
            body: String::new(),
            retryable: false,
            suggested_action: None,
            retry_after: None,
        };

        // when
        let enriched = super::enrich_bearer_auth_error(error, &auth);

        // then
        let rendered = enriched.to_string();
        assert!(
            !rendered.contains("sk-ant-*"),
            "bearer hint must not apply when AuthSource is ApiKey-only: {rendered}"
        );
    }

    #[test]
    fn enrich_bearer_auth_error_passes_non_api_errors_through_unchanged() {
        // given
        let auth = AuthSource::BearerToken("sk-ant-api03-deadbeef".to_string());
        let error = crate::error::ApiError::InvalidSseFrame("unterminated event");

        // when
        let enriched = super::enrich_bearer_auth_error(error, &auth);

        // then
        assert!(matches!(
            enriched,
            crate::error::ApiError::InvalidSseFrame(_)
        ));
    }

    /// Anthropic holds a cached prefix for five minutes unless the request
    /// asks for an hour, and the ask lives inside every `cache_control` block.
    /// A request that carried the TTL on some blocks and not others would
    /// split its own prefix, so this pins all three together.
    #[test]
    fn cache_ttl_1h_marks_every_cache_control_block() {
        use crate::types::{CacheHints, InputMessage};
        use telemetry::AnthropicRequestProfile;

        let request = MessageRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![InputMessage::user_text("question")],
            system: Some("flat fallback".to_string()),
            stream: true,
            cache_hints: Some(CacheHints {
                system_static: Some("static core instructions".to_string()),
                system_dynamic: Some("dynamic session context".to_string()),
                breakpoint_last_message: true,
            }),
            ..Default::default()
        };

        let mut with_ttl = AnthropicRequestProfile::default()
            .render_json_body(&request)
            .expect("render body");
        super::apply_cache_hints(&mut with_ttl, &request, true);

        let sys = with_ttl["system"].as_array().expect("system array");
        assert_eq!(sys[0]["cache_control"]["ttl"], "1h");
        assert_eq!(sys[0]["cache_control"]["scope"], "global");
        assert_eq!(sys[1]["cache_control"]["ttl"], "1h");
        let last_block = &with_ttl["messages"][0]["content"][0];
        assert_eq!(last_block["cache_control"]["ttl"], "1h");

        let mut without_ttl = AnthropicRequestProfile::default()
            .render_json_body(&request)
            .expect("render body");
        super::apply_cache_hints(&mut without_ttl, &request, false);
        let sys = without_ttl["system"].as_array().expect("system array");
        assert!(
            sys[0]["cache_control"].get("ttl").is_none(),
            "5m default must not carry a ttl key"
        );
        assert!(without_ttl["messages"][0]["content"][0]["cache_control"]
            .get("ttl")
            .is_none());
    }

    /// A metered API key pays 2x base for a 1h cache write against 1.25x for
    /// 5m, so it stays on the default; a subscription spends rate-limit
    /// window instead and is better off holding the prefix.
    #[test]
    fn subscription_opts_into_1h_ttl_and_api_key_does_not() {
        let subscription = AnthropicClient::from_auth_with_mode(
            AuthSource::BearerToken("sk-ant-oat01-token".to_string()),
            Some(crate::providers::AuthMode::Subscription),
        );
        assert!(
            subscription.cache_ttl_1h(),
            "subscription should hold cached prefixes for an hour"
        );

        let api_key = AnthropicClient::new("sk-ant-api03-key");
        assert!(
            !api_key.cache_ttl_1h(),
            "metered key stays on the 5m default"
        );

        assert!(!subscription.clone().with_cache_ttl_1h(false).cache_ttl_1h());
    }

    #[test]
    fn apply_cache_hints_produces_system_blocks_and_message_breakpoint() {
        use crate::types::{CacheHints, InputMessage};
        use telemetry::AnthropicRequestProfile;

        let request = MessageRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![
                InputMessage::user_text("first question"),
                InputMessage::user_text("second question"),
            ],
            system: Some("flat fallback".to_string()),
            stream: true,
            cache_hints: Some(CacheHints {
                system_static: Some("static core instructions".to_string()),
                system_dynamic: Some("dynamic session context".to_string()),
                breakpoint_last_message: true,
            }),
            ..Default::default()
        };

        let mut body = AnthropicRequestProfile::default()
            .render_json_body(&request)
            .expect("render body");
        super::apply_cache_hints(&mut body, &request, false);

        // --- System blocks ---
        let system = body.get("system").expect("system field should exist");
        let sys_blocks = system.as_array().expect("system should be an array");
        assert_eq!(sys_blocks.len(), 2);

        assert_eq!(sys_blocks[0]["text"], "static core instructions");
        assert_eq!(sys_blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(sys_blocks[0]["cache_control"]["scope"], "global");

        assert_eq!(sys_blocks[1]["text"], "dynamic session context");
        assert_eq!(sys_blocks[1]["cache_control"]["type"], "ephemeral");
        assert!(sys_blocks[1]["cache_control"].get("scope").is_none());

        // --- Message breakpoint on last message ---
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 2);
        // First message: no cache_control.
        assert!(messages[0]["content"][0].get("cache_control").is_none());
        // Last message's last content block: has cache_control.
        let last_block = &messages[1]["content"][0];
        assert_eq!(last_block["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn conversation_identity_and_account_affinity_use_separate_wire_fields() {
        use crate::types::{InputMessage, RequestMetadata};
        use telemetry::AnthropicRequestProfile;

        let request = MessageRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![InputMessage::user_text("hello")],
            stream: true,
            metadata: Some(
                RequestMetadata::for_session("session-abc").with_affinity_session(Some("parent")),
            ),
            ..Default::default()
        };

        let mut body = AnthropicRequestProfile::default()
            .render_json_body(&request)
            .expect("render body");
        assert!(body.get("metadata").is_none(), "serde must skip the field");

        let client = AnthropicClient::new("fixture")
            .with_auth_source(AuthSource::BearerToken("fixture".into()))
            .with_base_url("https://api.sudorouter.ai");
        let injected = client.apply_request_metadata(&mut body, &request);
        assert_eq!(injected, Some(super::MetadataScope::Provider));

        let user_id = body["metadata"]["user_id"]
            .as_str()
            .expect("user_id must be a string, as Anthropic requires");
        let decoded: serde_json::Value =
            serde_json::from_str(user_id).expect("user_id carries a JSON object, like CC");
        assert_eq!(decoded["session_id"], "session-abc");
        assert_eq!(decoded["account_uuid"], "");

        let mut headers = Vec::new();
        super::add_sudorouter_headers(
            &mut headers,
            "https://api.sudorouter.ai/v1/messages",
            &request,
            injected,
        );
        assert_eq!(
            headers,
            vec![(
                "x-sudorouter-session-affinity".to_owned(),
                RequestMetadata::for_session("parent").user_id(),
            )]
        );

        for url in [
            "https://api.anthropic.com/v1/messages",
            "http://api.sudorouter.ai/v1/messages",
        ] {
            headers.clear();
            super::add_sudorouter_headers(&mut headers, url, &request, injected);
            assert_eq!(headers, [] as [(String, String); 0]);
        }
    }

    #[test]
    fn router_session_metadata_has_no_device_or_account_and_preserves_parent_affinity() {
        use crate::types::RequestMetadata;
        let url = "https://api.sudorouter.ai/v1/messages";
        let client = AnthropicClient::new("fixture").with_base_url("https://api.sudorouter.ai");
        let request = MessageRequest {
            metadata: Some(
                RequestMetadata::for_session("session-child")
                    .with_affinity_session(Some("session-parent")),
            ),
            ..Default::default()
        };
        let mut body = serde_json::json!({});
        let scope = client.apply_request_metadata(&mut body, &request);
        assert_eq!(scope, Some(super::MetadataScope::RouterSession));
        assert_eq!(
            body["metadata"],
            serde_json::json!({"user_id":r#"{"session_id":"session-child"}"#})
        );
        let mut headers = Vec::new();
        super::add_sudorouter_headers(&mut headers, url, &request, scope);
        client.http.add_session_header(&mut headers, &request);
        let mut parent_body = serde_json::json!({});
        let parent = MessageRequest {
            metadata: Some(RequestMetadata::for_session("session-parent")),
            ..Default::default()
        };
        assert_eq!(
            client.apply_request_metadata(&mut parent_body, &parent),
            scope
        );
        assert_eq!(
            parent_body["metadata"]["user_id"],
            r#"{"session_id":"session-parent"}"#
        );
        assert_eq!(
            headers,
            vec![
                (
                    "x-sudorouter-session-affinity".to_owned(),
                    parent_body["metadata"]["user_id"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                ),
                ("X-Session-Id".to_owned(), "session-child".to_owned()),
            ]
        );
    }

    #[test]
    fn router_minimization_is_specific_to_direct_https_key_requests_with_a_valid_session() {
        use crate::types::RequestMetadata;
        let router = "https://api.sudorouter.ai";
        for (url, id, account, bearer) in [
            ("https://api.anthropic.com", "session-fixture", None, false),
            (
                "https://sudorouter.ai.example.org",
                "session-fixture",
                None,
                false,
            ),
            ("http://api.sudorouter.ai", "session-fixture", None, false),
            (router, "short", None, false),
            (router, "session-fixture", Some("explicit-account"), false),
            (router, "session-fixture", None, true),
        ] {
            let client = AnthropicClient::new("fixture")
                .with_base_url(url)
                .with_auth_token(bearer.then(|| "fixture".into()));
            let mut metadata = RequestMetadata::for_session(id);
            metadata.account_uuid = account.map(str::to_owned);
            let expected = metadata.user_id();
            let request = MessageRequest {
                metadata: Some(metadata),
                ..Default::default()
            };
            let mut body = serde_json::json!({});
            assert_eq!(
                client.apply_request_metadata(&mut body, &request),
                Some(super::MetadataScope::Provider)
            );
            assert_eq!(body["metadata"]["user_id"], expected);
        }
    }

    /// Three ways this must stay quiet. An empty or absent session id would
    /// route on a constant key — worse than none, since every conversation
    /// would pile onto one upstream account.
    #[test]
    fn request_metadata_is_omitted_rather_than_guessed() {
        use crate::types::{InputMessage, RequestMetadata};
        use telemetry::AnthropicRequestProfile;

        let base = MessageRequest {
            model: "claude-sonnet-4-6".to_string(),
            max_tokens: 1024,
            messages: vec![InputMessage::user_text("hello")],
            stream: true,
            ..Default::default()
        };
        let render = |request: &MessageRequest| {
            AnthropicRequestProfile::default()
                .render_json_body(request)
                .expect("render body")
        };

        let client = AnthropicClient::new("fixture").with_base_url("https://api.sudorouter.ai");
        // No identity at all.
        let mut body = render(&base);
        assert_eq!(client.apply_request_metadata(&mut body, &base), None);
        assert!(body.get("metadata").is_none());

        // Identity present but empty — not a usable routing key.
        let blank = MessageRequest {
            metadata: Some(RequestMetadata::default()),
            ..base.clone()
        };
        let mut body = render(&blank);
        assert_eq!(client.apply_request_metadata(&mut body, &blank), None);
        assert!(body.get("metadata").is_none());

        // A metadata object the caller built deliberately is never clobbered.
        let explicit = MessageRequest {
            metadata: Some(
                RequestMetadata::for_session("session-abc").with_affinity_session(Some("parent")),
            ),
            ..base
        };
        let mut body = render(&explicit);
        body["metadata"] = serde_json::json!({ "user_id": "caller-supplied" });
        let injected = client.apply_request_metadata(&mut body, &explicit);
        assert!(injected.is_none());
        assert_eq!(body["metadata"]["user_id"], "caller-supplied");
        let mut headers = Vec::new();
        super::add_sudorouter_headers(
            &mut headers,
            "https://api.sudorouter.ai/v1/messages",
            &explicit,
            injected,
        );
        assert_eq!(headers, [] as [(String, String); 0]);
    }
}
