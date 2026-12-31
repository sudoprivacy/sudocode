//! The pure (non-rendering) provider client the engine uses.
//!
//! This is the wire→[`AssistantEvent`] half of the old CLI `AnthropicRuntimeClient`
//! with **all rendering removed** (no markdown/ANSI, no spinner, no terminal
//! writes, no progress reporter, no friendly-error formatting). Every renderer
//! shares this identical core; the display half lives above the seam.
//!
//! It stays **incremental** (a `try_unfold` stream that yields each event as it
//! arrives) — unlike `tools::stream_with_provider`, which collects the whole
//! response before returning and drops thinking deltas (fine for subagents, but
//! it would lose live token streaming and the "Reasoning…" cue for a human
//! renderer). Empty-response handling and prompt-cache extraction live here.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use api::{
    AuthMode, ContentBlockDelta, InputMessage, MessageRequest, MessageResponse, MessageStream,
    OutputContentBlock, PromptCache, PromptCacheRecord, ProviderClient, ResolvedProvider,
    StreamEvent, SudoCodeConfig, ToolChoice, ToolDefinition, Usage,
};
use async_trait::async_trait;
use runtime::{
    ApiClient, ApiRequest, AssistantEvent, AssistantEventStream, ConversationMessage, MessageRole,
    PromptCacheEvent, RuntimeError,
};
use telemetry::{SessionTracer, SudoclawLogSink};
use tools::GlobalToolRegistry;

const POST_TOOL_FINAL_SYNTHESIS_PROMPT: &str = "The previous tool execution is complete. Send a final ordinary assistant message to the user in the user's language. Do not call tools. Only describe actions explicitly confirmed by the tool results. Only list files whose paths are explicitly present in the tool results. If the tool result only created a draft/helper script, say that the final deliverables have not been generated yet and identify the draft script path.";

enum ResponseDelivery {
    Streaming,
    Buffered,
}

/// The engine's provider client. Produces an incremental
/// [`AssistantEventStream`]; renders nothing.
pub struct EngineApiClient {
    require_model_mount: bool,
    client: ProviderClient,
    session_id: String,
    model: String,
    enable_tools: bool,
    allowed_tools: Option<BTreeSet<String>>,
    tool_registry: GlobalToolRegistry,
    pub managed_mcp: runtime::managed_tools::Slot,
    cold_tools: OnceLock<Vec<api::ToolDefinition>>,
    revealed_tools: OnceLock<Vec<api::ToolDefinition>>,
    reasoning_effort: Option<String>,
    thinking_enabled: bool,
    response_delivery: ResponseDelivery,
    /// The account this client bills to, for error messages. The gateway rejects
    /// an unroutable model in terms of its own routing groups, which the user
    /// never configured; naming the account turns that into an actionable edit.
    account: Option<String>,
    catalog: Option<runtime::model_discovery::ModelCatalog>,
}

impl Drop for EngineApiClient {
    fn drop(&mut self) {
        self.flush_response_captures();
    }
}

impl EngineApiClient {
    /// Drain session-owned response evidence before the host retires its
    /// persistence writer. Other lifecycle readers may still retain this client.
    pub fn flush_response_captures(&self) {
        if !api::flush_response_captures(&self.session_id, Duration::from_secs(2)) {
            if let Some(tracer) = self.session_tracer() {
                tracer.record("response_capture_shutdown_timeout", serde_json::Map::new());
            }
        }
    }
}

impl EngineApiClient {
    /// Let a chosen TTL reach this request when it is cheapest to switch; see
    /// [`crate::cache_ttl`].
    fn prepare_cache_ttl(&self) {
        let Some(ttl) = self.client.cache_ttl() else {
            return;
        };
        let context = self.client.cache_advisor_context();
        let directory = context
            .as_ref()
            .map(|(cache, _, _)| cache.paths().session_dir);
        let advisor =
            context
                .as_ref()
                .zip(directory.as_deref())
                .map(
                    |((cache, route, _), directory)| crate::cache_ttl::AdvisorInput {
                        directory,
                        segment: cache.context_segment(),
                        model: &self.model,
                        route,
                    },
                );
        crate::cache_ttl::before_request(
            &self.session_id,
            ttl,
            advisor.as_ref(),
            crate::cache_ttl::now_ms(),
        );
    }

    #[must_use]
    pub fn with_response_archive(mut self, archive: Arc<dyn telemetry::ResponseArchive>) -> Self {
        if let Some(tracer) = self.client.session_tracer().cloned() {
            self.client = self
                .client
                .clone()
                .with_session_tracer(tracer.with_response_archive(archive));
        }
        self
    }

    /// Identity every request from this client carries, built in one place so
    /// the main loop and the subagent client cannot disagree about the routing
    /// key — a conversation split across two keys is split across two upstream
    /// accounts, and the prompt cache is per-account.
    #[inline]
    fn request_metadata(&self) -> api::RequestMetadata {
        api::RequestMetadata::for_session(&self.session_id)
    }

    /// Build each schema set once, with deterministic order across rebuilds.
    #[inline]
    fn tool_definitions(&self, revealed: bool) -> Option<&[api::ToolDefinition]> {
        if !self.enable_tools {
            return None;
        }
        let cold = self.cold_tools.get_or_init(|| {
            let mut definitions = self
                .tool_registry
                .core_definitions(self.allowed_tools.as_ref(), None);
            definitions.sort_by(|a, b| a.name.cmp(&b.name));
            definitions
        });
        Some(if revealed {
            self.revealed_tools.get_or_init(|| {
                let mut definitions = cold.clone();
                for definition in &mut definitions {
                    definition.defer_loading = false;
                }
                definitions
            })
        } else {
            cold
        })
    }

    #[inline]
    fn request_tools(&self, request: &ApiRequest) -> Option<Vec<api::ToolDefinition>> {
        if !self.enable_tools {
            return None;
        }
        let mut tools =
            self.request_tool_definitions(&request.messages, &request.pre_compact_discovered_tools);
        if runtime::managed_dispatch::enabled() {
            tools.retain(|t| runtime::managed_dispatch::tool_allowed(&t.name));
            if let Some(read) = tools.iter_mut().find(|t| t.name == "read_file") {
                read.description = Some("Read a text file in the host workspace.".into());
                if let Some(properties) = read.input_schema["properties"].as_object_mut() {
                    properties.retain(|key, _| key == "path");
                }
            }
        }
        Some(tools)
    }

    fn foreground_tools(
        &self,
        request: &ApiRequest,
        publish: bool,
    ) -> Option<Vec<api::ToolDefinition>> {
        let mut tools = self.request_tools(request)?;
        if runtime::managed_dispatch::enabled() {
            return Some(tools);
        }
        if let Some(turn) = self.managed_mcp.active() {
            // Bound dynamic schemas relative to this model. The normal request
            // preflight also includes these definitions in the context budget.
            let budget =
                (runtime::model_capabilities::context_window_or_default(&self.model) as usize / 4)
                    .min(128 * 1024);
            let bytes = serde_json::to_vec(&tools)
                .map_or(0, |builtins| budget.saturating_sub(builtins.len()));
            // The Chat Completions function limit counts built-ins and
            // WaitForMcpServers as well as the remote definitions.
            let slots = 128_usize.saturating_sub(tools.len());
            let definitions = turn.definitions(bytes, slots, publish, |name| {
                // Like session-injected MCP, these dynamic names cannot be
                // present when the CLI validates its static allow list.
                !self.tool_registry.has_runtime_tool(name) && !tools.iter().any(|t| t.name == name)
            });
            tools.extend(definitions.into_iter().map(|mut t| api::ToolDefinition {
                name: t["name"].as_str().unwrap_or_default().to_owned(),
                description: t["description"].as_str().map(str::to_owned),
                input_schema: t["inputSchema"].take(),
                defer_loading: false,
            }));
        }
        Some(tools)
    }

    #[inline]
    fn session_request_fields(&self) -> api::SessionRequestFields {
        api::SessionRequestFields {
            metadata: Some(self.request_metadata()),
            reasoning_effort: self.reasoning_effort.clone(),
        }
    }

    /// Build a client for `model`, resolving the provider from config + auth
    /// mode (identical resolution to the old CLI client, minus the render
    /// plumbing).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: &str,
        sudocode_config: &SudoCodeConfig,
        model: &str,
        auth_mode: AuthMode,
        tool_registry: GlobalToolRegistry,
        enable_tools: bool,
        allowed_tools: Option<BTreeSet<String>>,
        access: &api::ModelAccess,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::new_with_access(
            session_id,
            sudocode_config,
            model,
            auth_mode,
            tool_registry,
            enable_tools,
            allowed_tools,
            |_| Ok(access.clone()),
        )
    }

    /// Resolve the provider once, then obtain its model filesystem only if
    /// that resolved provider actually uses a Nexus mount. Ordinary HTTP
    /// clients do not need a node credential merely to start their session.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_access(
        session_id: &str,
        sudocode_config: &SudoCodeConfig,
        model: &str,
        auth_mode: AuthMode,
        tool_registry: GlobalToolRegistry,
        enable_tools: bool,
        allowed_tools: Option<BTreeSet<String>>,
        access: impl FnOnce(bool) -> Result<api::ModelAccess, Box<dyn std::error::Error>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let resolved: ResolvedProvider =
            api::resolve_provider_from_config(model, Some(auth_mode), sudocode_config)?;
        let access = access(resolved.base_url.starts_with("nexus://"))?;
        Self::from_resolved_with_access(
            session_id,
            sudocode_config,
            model,
            auth_mode,
            tool_registry,
            enable_tools,
            allowed_tools,
            &resolved,
            &access,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn from_resolved_with_access(
        session_id: &str,
        sudocode_config: &SudoCodeConfig,
        model: &str,
        auth_mode: AuthMode,
        tool_registry: GlobalToolRegistry,
        enable_tools: bool,
        allowed_tools: Option<BTreeSet<String>>,
        resolved: &ResolvedProvider,
        access: &api::ModelAccess,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let catalog = if resolved.base_url.starts_with("nexus://") || access.require_mount {
            None
        } else {
            api::model_discovery::model_catalog_for_resolved(resolved)
        };
        if let Some(catalog) = &catalog {
            catalog.refresh_in_background();
        }
        let mut client =
            ProviderClient::from_resolved_with_access(resolved, Some(auth_mode), access)?
                .with_prompt_cache(PromptCache::new(session_id));
        let sink = Arc::new(SudoclawLogSink::new()?);
        let tracer = SessionTracer::new(session_id, sink);
        if runtime::managed_dispatch::enabled() {
            tracer.restrict_content();
        }
        client = client.with_session_tracer(tracer);

        // Same selector `doctor` reports through, so an error names the account
        // the report shows. Best-effort: a client that cannot name its account
        // still works, it just explains less.
        let account = api::proxy_account_for_model(sudocode_config, model)
            .ok()
            .map(|selected| selected.name.to_string());

        // Publish the mode for subagents, here in the one place every session
        // (REPL, ACP, co-host) and every `/auth` / `/model` rebuild passes
        // through holding a concrete `AuthMode` — and only on the success path,
        // so "published" means a session is actually running on it. A subagent
        // resolves its provider on its own thread and cannot see this session's
        // `--auth`; left to auto-detect it picks `subscription` and dies on "no
        // token available for subscription provider". The note on
        // `request_metadata` above says why the two must agree: two credential
        // paths are two upstream accounts, and the prompt cache is per-account.
        tools::set_global_auth_mode(auth_mode);

        Ok(Self {
            require_model_mount: access.require_mount,
            client,
            session_id: session_id.to_string(),
            model: resolved.model_id.clone(),
            enable_tools,
            allowed_tools,
            tool_registry,
            managed_mcp: runtime::managed_tools::Slot::default(),
            cold_tools: OnceLock::new(),
            revealed_tools: OnceLock::new(),
            reasoning_effort: None,
            thinking_enabled: true,
            response_delivery: match sudocode_config.streaming {
                Some(false) => ResponseDelivery::Buffered,
                _ => ResponseDelivery::Streaming,
            },
            account,
            catalog,
        })
    }

    /// Render a provider failure for a human, adding the account when the
    /// gateway's complaint is really "this account cannot route that model".
    ///
    /// One method rather than four call sites deciding for themselves — the
    /// duplication this whole area is being repaired for.
    fn runtime_error(&self, error: &api::ApiError) -> RuntimeError {
        if let api::ApiError::ToolCallingUnsupported { model } = error {
            if let Some(tracer) = self.session_tracer() {
                tracer.record(
                    "model_capability_rejected",
                    serde_json::Map::from_iter([
                        ("model".into(), serde_json::json!(model)),
                        ("capability".into(), serde_json::json!("tool_calling")),
                        ("source".into(), serde_json::json!("endpoint_catalog")),
                    ]),
                );
            }
        }
        runtime_error_from_api(
            &self.session_id,
            self.account.as_deref(),
            &self.model,
            self.session_tracer(),
            error,
        )
    }

    pub fn set_reasoning_effort(&mut self, effort: Option<String>) {
        self.reasoning_effort = effort;
    }

    pub fn set_thinking_enabled(&mut self, enabled: bool) {
        self.thinking_enabled = enabled;
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The session tracer installed on the underlying provider client — the
    /// runtime + CLI read it for structured turn logging. (`BuiltRuntime`
    /// delegates its `session_tracer()` here once this client is installed.)
    #[must_use]
    pub fn session_tracer(&self) -> Option<&SessionTracer> {
        self.client.session_tracer()
    }

    /// Estimated tokens of the request parts history compaction cannot shrink —
    /// the rendered system prompt and the tool definitions this client attaches
    /// — using the same heuristic as the API preflight. Drives the budget-aware
    /// pre-send auto-compaction on the engine turn path.
    #[must_use]
    pub fn fixed_request_overhead_tokens(&self, system_prompt: &runtime::SystemPrompt) -> usize {
        let system = (!system_prompt.is_empty()).then(|| system_prompt.render());
        api::estimate_request_overhead_tokens(system.as_deref(), self.tool_definitions(false))
            as usize
    }

    /// The `tools` array a request over `messages` carries — the same
    /// `core_definitions` call [`ApiClient::stream`] makes, with the same
    /// discovered-tool reveal — so `/context` counts what is actually on the
    /// wire rather than a second guess at it. Empty when tools are disabled.
    #[must_use]
    #[inline]
    pub fn request_tool_definitions(
        &self,
        messages: &[ConversationMessage],
        pre_compact_discovered_tools: &BTreeSet<String>,
    ) -> Vec<ToolDefinition> {
        if !self.enable_tools {
            return Vec::new();
        }
        let revealed = self.revealed_tools.get().is_some()
            || !pre_compact_discovered_tools.is_empty()
            || !tools::extract_discovered_tool_names(messages).is_empty();
        self.tool_definitions(revealed)
            .map_or_else(Vec::new, <[_]>::to_vec)
    }

    async fn start_stream(
        &self,
        message_request: MessageRequest,
        is_post_tool: bool,
        knowledge: Option<ForegroundKnowledge>,
    ) -> Result<AssistantEventStream, RuntimeError> {
        let mut projected;
        let outbound = if let Some(scope) = &knowledge {
            projected = message_request.clone();
            scope.apply(&mut projected, false).await;
            &projected
        } else {
            &message_request
        };
        let provider_stream = api::with_projected_request(
            knowledge.as_ref().map(|k| k.turn.request_bound()),
            self.client.stream_message(outbound, None),
        )
        .await
        .map_err(|error| self.runtime_error(&error))?;

        let mut state = StreamState {
            provider_stream,
            pending_tools: PendingTools::new(),
            buffer: VecDeque::new(),
            saw_stop: false,
            has_content: false,
            usage: Usage::default(),
            done: false,
            client: self.client.clone(),
            session_id: self.session_id.clone(),
            account: self.account.clone(),
            model: self.model.clone(),
            retry_request: (!runtime::managed_dispatch::enabled()).then_some(EmptyResponseRetry {
                request: message_request,
                is_post_tool,
                knowledge,
            }),
        };

        // A provider rejection on the first event after a tool must reach the
        // caller before it opens a new assistant response in the transcript.
        if is_post_tool {
            if let Some(event) = state
                .provider_stream
                .next_event()
                .await
                .map_err(|error| self.runtime_error(&error))?
            {
                state.accept(event);
            }
        }

        Ok(Box::pin(futures::stream::try_unfold(
            state,
            StreamState::next_event,
        )))
    }
}

/// Carries a [`runtime::RetrySink`] across the one boundary where the
/// transport's own callback shape and the seam's meet.
///
/// `api` cannot name a runtime sink and the renderer cannot name an `api`
/// notifier — the compiler gate exists precisely to keep it that way — so the
/// translation happens here, in the crate that legitimately sees both.
struct RetrySinkNotifier(runtime::RetrySink, Option<SessionTracer>);

impl api::RetryNotifier for RetrySinkNotifier {
    fn on_retry(&self, attempt: u32, max_retries: u32, reason: &str) {
        self.0.emit(runtime::RetryEvent::Waiting {
            attempt,
            max_retries,
            reason: if self
                .1
                .as_ref()
                .is_some_and(SessionTracer::content_restricted)
            {
                "模型请求暂时失败".into()
            } else {
                reason.to_string()
            },
        });
    }

    fn on_retry_end(&self) {
        self.0.emit(runtime::RetryEvent::Resumed);
    }
}

#[async_trait]
impl ApiClient for EngineApiClient {
    fn requires_model_mount(&self) -> bool {
        self.require_model_mount
    }

    fn model_catalog(&self) -> Option<runtime::model_discovery::ModelCatalog> {
        self.catalog.clone()
    }
    fn wire_model_id(&self) -> Option<&str> {
        Some(&self.model)
    }

    fn set_retry_sink(&mut self, sink: Option<runtime::RetrySink>) {
        let tracer = self.session_tracer().cloned();
        self.client.set_retry_notifier(sink.map(|sink| {
            std::sync::Arc::new(RetrySinkNotifier(sink, tracer))
                as std::sync::Arc<dyn api::RetryNotifier>
        }));
    }

    /// The runtime's default derives these from the capabilities table and
    /// the system prompt alone. This client knows better on both counts: the
    /// output reservation it will actually request and the tool definitions
    /// it attaches to every request. Overriding keeps the in-turn guard and
    /// the engine host's preflight working off the same numbers.
    fn context_budget(
        &self,
        _model: &str,
        system_prompt: &runtime::SystemPrompt,
    ) -> runtime::ContextBudget {
        let _catalog_scope = self
            .catalog
            .as_ref()
            .map(runtime::model_discovery::ModelCatalog::enter);
        // Keyed on `self.model`, not the caller's model name, because that is
        // provably what the request will carry (`stream` below builds its
        // `MessageRequest` with `self.model` and
        // `api::max_tokens_for_model(&self.model)`). Budgeting against
        // anything else would let the guard and the provider's rejection
        // disagree.
        runtime::ContextBudget {
            context_limit: runtime::model_capabilities::context_window_or_default(&self.model)
                as usize,
            max_output_tokens: api::max_tokens_for_model(&self.model) as usize,
            overhead_tokens: self.fixed_request_overhead_tokens(system_prompt),
            buffer_tokens: runtime::autocompact_buffer_tokens(&self.model) as usize,
        }
    }

    fn context_budget_for_request(
        &self,
        model: &str,
        request: &ApiRequest,
    ) -> runtime::ContextBudget {
        let mut budget = self.context_budget(model, &request.system_prompt);
        let system = (!request.system_prompt.is_empty()).then(|| request.system_prompt.render());
        let tools = self.foreground_tools(request, false);
        budget.overhead_tokens =
            api::estimate_request_overhead_tokens(system.as_deref(), tools.as_deref()) as usize;
        if let Some(turn) = self.managed_mcp.active().filter(|turn| turn.has_context()) {
            let names = site_tool_names(tools.as_deref());
            let reserve = turn.knowledge_reserve(
                request,
                &names,
                budget
                    .history_budget()
                    .saturating_sub(history_tokens(request))
                    * 4,
            );
            budget.overhead_tokens += reserve.div_ceil(4);
        }
        budget
    }

    fn compaction_route_fingerprint(&self, request: &ApiRequest) -> String {
        format!(
            "{}|{}|{}|{:?}|{}",
            self.client.route_identity(),
            self.model,
            self.thinking_enabled,
            self.reasoning_effort,
            serde_json::to_string(&self.request_tools(request)).unwrap_or_default()
        )
    }

    fn context_budget_for_completion(
        &self,
        model: &str,
        request: &ApiRequest,
        options: runtime::TextCompletionOptions,
    ) -> runtime::ContextBudget {
        let mut budget = self.context_budget(model, &request.system_prompt);
        let system = (!request.system_prompt.is_empty()).then(|| request.system_prompt.render());
        let tools = options
            .include_tools
            .then(|| self.request_tools(request))
            .flatten();
        budget.overhead_tokens =
            api::estimate_request_overhead_tokens(system.as_deref(), tools.as_deref()) as usize;
        budget.max_output_tokens = options.max_tokens as usize;
        budget
    }

    async fn prepare_compaction_route(&mut self) -> Result<(), RuntimeError> {
        if let Some(catalog) = &self.catalog {
            catalog.refresh_if_missing().await;
        }
        Ok(())
    }

    async fn complete_text(
        &mut self,
        request: ApiRequest,
        options: runtime::TextCompletionOptions,
    ) -> Result<runtime::TextCompletion, RuntimeError> {
        let catalog = self.catalog.clone();
        let request = async {
            let tools = if options.include_tools {
                self.request_tools(&request)
            } else {
                None
            };
            self.client
                .complete_text(
                    &self.model,
                    request,
                    options,
                    tools,
                    self.session_request_fields(),
                )
                .await
        };
        if let Some(catalog) = catalog {
            catalog.refresh_if_missing().await;
            catalog.scope(request).await
        } else {
            request.await
        }
    }

    fn reasoning_effort(&self) -> Option<&str> {
        self.reasoning_effort.as_deref()
    }

    fn thinking_enabled(&self) -> bool {
        self.thinking_enabled
    }

    fn routing_session_id(&self) -> Option<&str> {
        Some(self.session_id.as_str())
    }

    fn cache_context_boundary(&mut self, segment: u64) {
        let pinned = self.client.cache_ttl().is_none_or(api::CacheTtl::pinned);
        crate::cache_ttl::context_boundary(&self.session_id, segment, pinned);
        if let Some((cache, route, ttl)) = self.client.cache_advisor_context() {
            cache.set_context_segment(segment);
            let (verdict, decided) = crate::cache_advisor::context_boundary(
                &cache.paths().session_dir,
                segment,
                &self.model,
                &route,
                ttl,
                crate::cache_ttl::status(&self.session_id).auto,
            );
            crate::cache_ttl::advised(&self.session_id, verdict, decided);
        }
    }

    async fn stream_final_answer(
        &mut self,
        request: ApiRequest,
    ) -> Result<AssistantEventStream, RuntimeError> {
        self.stream_with_tool_availability(request, false).await
    }

    async fn stream(&mut self, request: ApiRequest) -> Result<AssistantEventStream, RuntimeError> {
        self.stream_with_tool_availability(request, true).await
    }
}

impl EngineApiClient {
    async fn stream_with_tool_availability(
        &mut self,
        request: ApiRequest,
        allow_tools: bool,
    ) -> Result<AssistantEventStream, RuntimeError> {
        if runtime::managed_dispatch::enabled() && self.managed_mcp.active().is_some() {
            return Err(RuntimeError::new("managed goal cannot use MCP"));
        }
        self.prepare_cache_ttl();
        let catalog = self.catalog.clone();
        let request = async {
            let is_post_tool = request_ends_with_tool_result(&request);
            let tools = if allow_tools {
                self.foreground_tools(&request, true)
            } else {
                self.request_tools(&request)
            };
            let mut message_request = self.client.session_message_request(
                &self.model,
                &request,
                runtime::TextCompletionOptions {
                    max_tokens: api::max_tokens_for_model(&self.model),
                    include_tools: self.enable_tools && allow_tools,
                    cache_prefix: true,
                    thinking_enabled: self.thinking_enabled,
                },
                tools,
                self.session_request_fields(),
            );
            message_request.tool_choice =
                (self.enable_tools && allow_tools).then_some(ToolChoice::Auto);
            let knowledge = self
                .managed_mcp
                .active()
                .filter(|turn| turn.has_context())
                .map(|turn| ForegroundKnowledge {
                    turn,
                    system: request.system_prompt.clone(),
                    history: history_tokens(&request),
                });
            if matches!(self.response_delivery, ResponseDelivery::Streaming) {
                return self
                    .start_stream(message_request, is_post_tool, knowledge)
                    .await;
            }
            if let Some(scope) = &knowledge {
                scope.apply(&mut message_request, false).await;
            }
            let response = api::with_projected_request(
                knowledge.as_ref().map(|k| k.turn.request_bound()),
                self.client.send_message(&message_request, None),
            )
            .await
            .map_err(|error| self.runtime_error(&error))?;
            let model = response.model.clone();
            let mut events = response_to_events(response);
            if !model.is_empty() {
                events.push_front(AssistantEvent::Model(model));
            }
            if let Some(event) = self
                .client
                .take_last_prompt_cache_record()
                .and_then(prompt_cache_record_to_event)
            {
                events.push_back(AssistantEvent::PromptCache(event));
            }
            let events: AssistantEventStream =
                Box::pin(futures::stream::iter(events.into_iter().map(Ok)));
            Ok(events)
        };
        if let Some(catalog) = catalog {
            catalog.refresh_if_missing().await;
            catalog.scope(request).await
        } else {
            request.await
        }
    }
}

/// Incremental stream state for the `try_unfold` above. Holds no render state.
/// Render a provider failure for a human, adding the account when the gateway's
/// complaint is really "this account cannot route that model".
///
/// One implementation shared by every error path in this file: the gateway
/// phrases the rejection in terms of its own routing groups, which nobody
/// configured, and four call sites each deciding how to say that is the
/// duplication this area is being repaired for.
fn user_visible_error(
    session_id: &str,
    account: Option<&str>,
    model: &str,
    error: &api::ApiError,
) -> String {
    let rendered = api::format_user_visible_api_error(session_id, error);
    api::explain_model_not_served(account, model, &rendered).unwrap_or(rendered)
}

/// Turn a provider error into a [`RuntimeError`] that keeps its
/// classification.
///
/// A context-window rejection is the one request failure the runtime can fix
/// on its own — it compacts the history and resends. That recovery is gated
/// on `RuntimeError::is_context_window_blocked`, which is set by
/// construction, not sniffed from the message. Building every provider
/// failure with `RuntimeError::new` therefore left the flag false on the one
/// error it exists for, and the salvage path could never run against a real
/// provider. Route every conversion here.
fn runtime_error_from_api(
    session_id: &str,
    account: Option<&str>,
    model: &str,
    tracer: Option<&SessionTracer>,
    error: &api::ApiError,
) -> RuntimeError {
    if runtime::managed_dispatch::enabled() {
        // The host reconciles delivery and budget before any replay.
        return RuntimeError::new("模型请求未完成，请先核对执行结果。");
    }
    // Strip upstream diagnostics before creating engine events. Both ACP
    // listeners and the RPC error data can otherwise replay provider echoes.
    let message = if tracer.is_some_and(SessionTracer::content_restricted) {
        "模型请求失败。若本轮有写入操作，请先核对执行结果。".into()
    } else {
        user_visible_error(session_id, account, model, error)
    };
    if error.is_context_window_failure() {
        RuntimeError::context_window_blocked(message)
    } else if error.is_thinking_replay_rejected() {
        RuntimeError::thinking_replay_rejected(message)
    } else if error.is_interrupted_stream() {
        RuntimeError::stream_interrupted(message, error.retry_after())
    } else {
        RuntimeError::new(message).retryable(error.is_retryable())
    }
}

// OpenAI-compatible streams can interleave multiple tool starts and argument
// fragments before closing any of them. Bind each call ID to its own arguments
// through block stop, before either authorization or concurrent execution.
type PendingTools = BTreeMap<u32, (String, String, String, Option<String>)>;

struct StreamState {
    usage: Usage,
    provider_stream: MessageStream,
    pending_tools: PendingTools,
    buffer: VecDeque<AssistantEvent>,
    saw_stop: bool,
    has_content: bool,
    done: bool,
    client: ProviderClient,
    session_id: String,
    /// Carried so failures raised inside the stream explain themselves the same
    /// way as failures raised before it — one wording, not two.
    account: Option<String>,
    model: String,
    /// Retained until usable content arrives or a single empty-response retry consumes it.
    retry_request: Option<EmptyResponseRetry>,
}

/// The original request and its continuation policy live only until usable output.
struct EmptyResponseRetry {
    request: MessageRequest,
    is_post_tool: bool,
    knowledge: Option<ForegroundKnowledge>,
}

fn site_tool_names(tools: Option<&[ToolDefinition]>) -> Vec<&str> {
    tools
        .unwrap_or_default()
        .iter()
        .map(|tool| tool.name.as_str())
        .collect()
}
fn history_tokens(request: &ApiRequest) -> usize {
    request
        .messages
        .iter()
        .flat_map(|m| &m.blocks)
        .map(runtime::estimate_block_tokens)
        .sum()
}

// This wrapper is deliberately downstream of tool selection, history conversion
// and empty-response rewriting. Retain the unmodified request for a retry.
struct ForegroundKnowledge {
    turn: Arc<runtime::managed_tools::Turn>,
    system: runtime::SystemPrompt,
    history: usize,
}
impl ForegroundKnowledge {
    async fn apply(&self, request: &mut MessageRequest, synthesis: bool) {
        let tools = site_tool_names(request.tools.as_deref());
        let limit = runtime::model_capabilities::context_window_or_default(&request.model) as usize;
        let overhead = api::estimate_request_overhead_tokens(
            request.system.as_deref(),
            request.tools.as_deref(),
        ) as usize;
        let bytes = limit.saturating_sub(request.max_tokens as usize + overhead + self.history) * 4;
        let budget = if synthesis {
            bytes.saturating_sub(POST_TOOL_FINAL_SYNTHESIS_PROMPT.len())
        } else {
            bytes
        };
        let mut results: Vec<_> = request
            .messages
            .iter_mut()
            .flat_map(|m| &mut m.content)
            .filter_map(|block| {
                if let api::InputContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error: false,
                } = block
                {
                    if let [api::ToolResultContentBlock::Text { text }] = content.as_mut_slice() {
                        return Some((tool_use_id.as_str(), text));
                    }
                }
                None
            })
            .collect();
        let note = self
            .turn
            .project_knowledge(&tools, &mut results, budget)
            .await;
        for message in request
            .messages
            .iter_mut()
            .filter(|m| m.role == "assistant")
        {
            for block in &mut message.content {
                if let api::InputContentBlock::Text { text } = block {
                    self.turn.project_history(text);
                }
            }
        }
        let mut system = self.system.clone();
        system.append_dynamic_section(note);
        request.system = Some(system.render());
        if let Some(hints) = &mut request.cache_hints {
            hints.system_dynamic = Some(system.dynamic_text());
        }
    }
}

impl StreamState {
    fn accept(&mut self, event: StreamEvent) {
        process_provider_event(
            event,
            &mut self.buffer,
            &mut self.pending_tools,
            &mut self.saw_stop,
            &mut self.has_content,
            &mut self.usage,
        );
        if self.has_content {
            // Partial progress cannot be replayed. Release the
            // original history/schema snapshot as soon as it is usable.
            self.retry_request = None;
        }
    }

    /// Advance one stream while retaining ownership of its retry and usage state.
    async fn next_event(mut self) -> Result<Option<(AssistantEvent, Self)>, RuntimeError> {
        if let Some(event) = self.buffer.pop_front() {
            return Ok(Some((event, self)));
        }
        if self.done {
            return Ok(None);
        }

        loop {
            let next = self.provider_stream.next_event().await.map_err(|error| {
                runtime_error_from_api(
                    &self.session_id,
                    self.account.as_deref(),
                    &self.model,
                    self.client.session_tracer(),
                    &error,
                )
            })?;

            let Some(event) = next else {
                // Provider stream ended — emit prompt cache + a synthetic
                // stop if needed, then retry once if the stream produced
                // nothing usable.
                if let Some(record) = self.client.take_last_prompt_cache_record() {
                    if let Some(evt) = prompt_cache_record_to_event(record) {
                        self.buffer.push_back(AssistantEvent::PromptCache(evt));
                    }
                }
                if !self.saw_stop && self.has_content {
                    // Tools may already have run while streaming. EOF
                    // cannot certify that the response finished, and a
                    // retry could repeat their side effects.
                    return Err(RuntimeError::new(
                        "provider stream ended without message_stop; partial progress preserved",
                    ));
                }
                // A terminal frame and cache/usage metadata do not make
                // an empty response useful. Retry it once regardless of
                // how the gateway framed the end of the stream.
                if !self.has_content {
                    if let Some(retry_request) = self.retry_request.take() {
                        let mut retry = build_empty_response_retry_request(
                            retry_request.request,
                            retry_request.is_post_tool,
                        );
                        if let Some(scope) = &retry_request.knowledge {
                            scope.apply(&mut retry, retry_request.is_post_tool).await;
                        }
                        let response = Box::pin(api::with_projected_request(
                            retry_request
                                .knowledge
                                .as_ref()
                                .map(|k| k.turn.request_bound()),
                            self.client.send_message_streamed(&retry, None),
                        ))
                        .await
                        .map_err(|error| {
                            runtime_error_from_api(
                                &self.session_id,
                                self.account.as_deref(),
                                &self.model,
                                self.client.session_tracer(),
                                &error,
                            )
                        })?;
                        self.buffer.extend(response_to_events(response));
                        if let Some(record) = self.client.take_last_prompt_cache_record() {
                            if let Some(evt) = prompt_cache_record_to_event(record) {
                                self.buffer.push_back(AssistantEvent::PromptCache(evt));
                            }
                        }
                    }
                }
                self.done = true;
                return Ok(self.buffer.pop_front().map(|evt| (evt, self)));
            };

            self.accept(event);

            if let Some(event) = self.buffer.pop_front() {
                return Ok(Some((event, self)));
            }
        }
    }
}

/// Translate one provider event into zero or more [`AssistantEvent`]s. Pure — no
/// I/O, no rendering.
fn process_provider_event(
    event: StreamEvent,
    buffer: &mut VecDeque<AssistantEvent>,
    pending_tools: &mut PendingTools,
    saw_stop: &mut bool,
    has_content: &mut bool,
    usage: &mut Usage,
) {
    match event {
        StreamEvent::HistoryMigration {
            completed,
            total,
            restored,
        } => {
            let label = if restored {
                "Conversation history restored"
            } else {
                "Restoring conversation history"
            };
            buffer.push_back(AssistantEvent::StatusNotice(format!(
                "{label} ({completed}/{total} turns)"
            )));
        }
        StreamEvent::MessageStart(start) => {
            usage.merge_snapshot(start.message.usage);
            buffer.push_back(AssistantEvent::Usage(usage.token_usage()));
            if !start.message.model.is_empty() {
                buffer.push_back(AssistantEvent::Model(start.message.model.clone()));
            }
            for (index, block) in (0_u32..).zip(start.message.content) {
                push_output_block(block, buffer, Some((pending_tools, index)), has_content);
            }
        }
        StreamEvent::ContentBlockStart(start) => {
            push_output_block(
                start.content_block,
                buffer,
                Some((pending_tools, start.index)),
                has_content,
            );
        }
        StreamEvent::ContentBlockDelta(delta) => match delta.delta {
            ContentBlockDelta::TextDelta { text } => {
                if !text.is_empty() {
                    *has_content = true;
                    buffer.push_back(AssistantEvent::TextDelta(text));
                }
            }
            ContentBlockDelta::InputJsonDelta { partial_json } => {
                if let Some((_, _, input, _)) = pending_tools.get_mut(&delta.index) {
                    input.push_str(&partial_json);
                }
            }
            ContentBlockDelta::ThinkingDelta { thinking } => {
                buffer.push_back(AssistantEvent::Thinking {
                    thinking,
                    signature: None,
                });
            }
            // The signature arrives in its own delta, after the thinking text.
            // Dropping it used to be free-looking — nothing renders it — but it
            // is what makes the thinking block replayable: `convert_messages`
            // only sends a thinking block back when it is signed, and a turn
            // replayed without its thinking block invalidates the whole cached
            // prefix on every tool round-trip. Carried as a Thinking event with
            // no text so the block it belongs to picks it up in order; the
            // observer skips empty deltas so nothing renders.
            ContentBlockDelta::SignatureDelta { signature } => {
                buffer.push_back(AssistantEvent::Thinking {
                    thinking: String::new(),
                    signature: Some(signature),
                });
            }
        },
        StreamEvent::ContentBlockStop(stop) => {
            if let Some((id, name, input, thought_signature)) = pending_tools.remove(&stop.index) {
                let input = if input.is_empty() {
                    "{}".to_string()
                } else {
                    input
                };
                *has_content = true;
                buffer.push_back(AssistantEvent::ToolUse {
                    id,
                    name,
                    input,
                    thought_signature,
                });
            }
        }
        StreamEvent::MessageDelta(delta) => {
            usage.merge_snapshot(delta.usage);
            buffer.push_back(AssistantEvent::Usage(usage.token_usage()));
        }
        StreamEvent::MessageStop(_) => {
            *saw_stop = true;
            buffer.push_back(AssistantEvent::MessageStop);
        }
    }
}

/// Translate one output content block. Pure — no rendering.
fn push_output_block(
    block: OutputContentBlock,
    buffer: &mut VecDeque<AssistantEvent>,
    streaming: Option<(&mut PendingTools, u32)>,
    has_content: &mut bool,
) {
    match block {
        OutputContentBlock::Text { text } => {
            buffer.push_back(AssistantEvent::ResponseBlockStart);
            if !text.is_empty() {
                *has_content = true;
                buffer.push_back(AssistantEvent::TextDelta(text));
            }
        }
        OutputContentBlock::ToolUse {
            id,
            name,
            input,
            thought_signature,
        } => {
            buffer.push_back(AssistantEvent::ResponseBlockStart);
            if let Some((pending, index)) = streaming {
                let input = if input.as_object().is_some_and(serde_json::Map::is_empty) {
                    String::new()
                } else {
                    input.to_string()
                };
                pending.insert(index, (id, name, input, thought_signature));
            } else {
                buffer.push_back(AssistantEvent::ToolUse {
                    id,
                    name,
                    input: input.to_string(),
                    thought_signature,
                });
            }
        }
        OutputContentBlock::Thinking {
            thinking,
            signature,
        } => {
            buffer.push_back(AssistantEvent::ThinkingStart);
            buffer.push_back(AssistantEvent::Thinking {
                thinking,
                signature,
            });
        }
        OutputContentBlock::RedactedThinking { data } => {
            buffer.push_back(AssistantEvent::RedactedThinking {
                data: data.to_string(),
            });
        }
    }
}

/// Convert a non-streaming response into events. Pure — no rendering.
fn response_to_events(response: MessageResponse) -> VecDeque<AssistantEvent> {
    let mut events = VecDeque::new();
    let mut has_content = false;
    for block in response.content {
        push_output_block(block, &mut events, None, &mut has_content);
    }
    events.push_back(AssistantEvent::Usage(response.usage.token_usage()));
    events.push_back(AssistantEvent::MessageStop);
    events
}

fn prompt_cache_record_to_event(record: PromptCacheRecord) -> Option<PromptCacheEvent> {
    let cache_break = record.cache_break?;
    Some(PromptCacheEvent {
        unexpected: cache_break.unexpected,
        reason: cache_break.reason,
        previous_cache_read_input_tokens: cache_break.previous_cache_read_input_tokens,
        current_cache_read_input_tokens: cache_break.current_cache_read_input_tokens,
        token_drop: cache_break.token_drop,
    })
}

/// `true` when the conversation ends with a tool-result message, so the model is
/// expected to continue after tool execution.
fn request_ends_with_tool_result(request: &ApiRequest) -> bool {
    request
        .messages
        .last()
        .is_some_and(|message| message.role == MessageRole::Tool)
}

/// The one retry for a stream that ended having produced nothing usable.
///
/// This used to re-send the request non-streaming, on the theory that the
/// streaming transport was what had failed. It is the wrong remedy twice over.
/// A non-streaming request writes nothing to the socket until generation has
/// finished, and on this path a connection that stays byte-quiet for ~50s is
/// closed with no HTTP response at all (measured: `stream: false` died at 50.3s
/// where `stream: true` had its first byte at 1.7s and ran 201.8s to
/// completion) — so the retry was in the one shape least likely to survive, and
/// most likely to be slow, since it carries the whole conversation. And the
/// transport was rarely the problem in the first place: an upstream that
/// answers `stream: true` with a whole JSON body is now read directly
/// (`api::sse`), leaving this retry for the case it actually addresses — the
/// model returned no usable content.
///
/// So the shape is unchanged and the remedy is about content: after a tool
/// result, drop the tools and ask for a plain final message, which is what
/// turns a stalled tool loop into an answer.
#[cold]
fn build_empty_response_retry_request(
    mut retry: MessageRequest,
    is_post_tool: bool,
) -> MessageRequest {
    if is_post_tool {
        retry.tools = None;
        retry.tool_choice = None;
        retry
            .messages
            .push(InputMessage::user_text(POST_TOOL_FINAL_SYNTHESIS_PROMPT));
    }
    retry
}
