//! # THE engine↔renderer seam (read this before adding any cross-boundary path)
//!
//! sudocode has exactly ONE abstraction between the engine (the model/tool loop)
//! and every renderer (the REPL, ACP for moss/sudowork, …). If you are wiring a
//! new frontend, a new transport, or any engine↔UI communication, it goes
//! through here — do NOT grow a second path. The whole cut is three types:
//!
//! ```text
//!   renderer side (ABOVE the seam)                 engine side (BELOW)
//!   ──────────────────────────────                 ───────────────────
//!   REPL ┐
//!   ACP  ┼─▶ EngineHandle { commands, events } ─▶ EngineSession ─▶ EngineDelegate
//!   moss ┘   send EngineCommand / recv EngineEvent   (the pump)     (impl'd per engine)
//! ```
//!
//! * [`EngineCommand`] / [`EngineEvent`] — the only *data* that crosses (defined
//!   in `engine_events`; payload value types ride along, re-exported there).
//! * [`EngineHandle`] — **to add a renderer, consume this.** `commands.send(..)`
//!   drives the engine, `events.recv()` observes it. Nothing else.
//! * [`EngineDelegate`] — **to plug an engine, implement this.** One method per
//!   thing a turn can do. Nothing else.
//!
//! [`EngineSession`] is the pump between them — generic over `dyn EngineDelegate`,
//! zero engine/renderer-specific logic. See [`session`] for the full map + the
//! one internal subtlety (the sync-prompt → async-answer bridge).
//!
//! # Crate topology and enforcement
//!
//! The observer adapter and subagent relay are private to this crate. The CI
//! boundary gate rejects renderer use of runtime turn drivers, observer types
//! and completion reducers. ACP and CLI still depend on `runtime`/`engine-host`
//! for composition, configuration and lifecycle operations; those dependencies
//! do not make this a compile-time restriction on every runtime type. Turn and
//! completion control use the command/event contract described here.
//!
//! ```text
//! ── engine side (below the seam — free to use runtime) ──────────────
//!   runtime   api   tools   commands
//!   engine-events        seam data types (EngineEvent / EngineCommand)
//!   engine-core          this crate: driver + EngineDelegate + pure ApiClient
//!                        + the api config/provider/error re-export surface
//!   engine-host          impl EngineDelegate (wraps the ConversationRuntime;
//!                        owns build_runtime + the tool executor); deps runtime
//!
//! ═══════════ seam: EngineEvent / EngineCommand ═════════════════════
//!
//! ── renderer side (above the seam) ─────────────────────────────────
//!   native REPL modules  EngineEvent → terminal + input → EngineCommand
//!                        (in-process; the native REPL — NOT an ACP client)
//!   engine-acp           EngineEvent ↔ ACP over stdio/ws (the ONE wire
//!                        serialization; moss / sudowork / Zed / any ACP client)
//!
//! ── composition root ───────────────────────────────────────────────
//!   scode (bin)          build the engine-host delegate → EngineSession::spawn
//!                        → hand the EngineHandle to the native REPL;
//!                        engine-acp composes one handle per hosted session
//! ```
//!
//! Consumers by process boundary: the native REPL is **in-process** and consumes
//! the enum directly; **every out-of-process** renderer (moss, sudowork, Zed, any
//! third-party ACP client) goes through `engine-acp` — one serialization, so ACP
//! is structurally just one more renderer, not a special case.
//!
//! # Completion ownership
//!
//! Completion qualification, durable context commit, replay, suppression,
//! receipt validation and retry scheduling stay below this seam. The same
//! `EngineHandle` carries model turns, management work and completion controls.
//! A storage-only session can replay results before a model is loaded;
//! [`EngineAttachment`] installs that model at composition time on its existing
//! handle. Renderers translate transport requests and raw receipts.
//!
//! # Attention ownership
//!
//! The session request table owns queued/presented permission and question
//! requests, their reply channels and cancellation. `EngineEvent::Attention`
//! and `EngineCommand::Attention` expose the same revisioned projection to
//! every consumer. Request guards remove entries on completion or drop.
//! A normal parent-turn completion retains detached-child requests; actual
//! automatic handoffs update that ownership, including descendants.
//! Foreground execution and outstanding attention remain separate facts.
//! `RefreshAgents` reads the host-bound tool directory asynchronously; it
//! cannot start a model turn or grant control over discovered peers.
//!
//! # What else this crate owns
//!
//! The pure (non-rendering) `ApiClient` the engine uses, and the
//! **config/provider/error re-export surface**: `api` is historically the CLI's
//! config SSOT (`SudoCodeConfig`, `resolve_model`, `ApiError`, …), so
//! re-exporting those here lets renderer crates drop their direct `api`
//! dependency — which makes the wire type `api::StreamEvent` *un-nameable* in a
//! renderer (the compiler half of the seam enforcement). Only the config /
//! provider / error surface is re-exported; the wire / streaming types
//! (`StreamEvent`, `MessageRequest`, the provider clients, …) stay internal to
//! the engine side.

mod attachment;
pub mod cache_advisor;
pub mod cache_metrics;
pub mod cache_report;
pub mod cache_ttl;
mod command_requests;
mod control_observer;
mod engine_client;
mod lifecycle;
mod managed_goal;
pub use attachment::{CompletionRetirement, EngineAttachment};
pub use command_requests::{CommandReply, CommandRequests, LifecycleGuard};
pub use lifecycle::LifecycleEvents;
pub use managed_goal::ManagedGoal;
pub mod background_completion;
pub mod input_queue;
mod interaction_control;
mod interactions;
mod requests;
mod session;
mod session_inputs;
pub mod subagent_completion;
pub use engine_client::EngineApiClient;
pub use session::{DirectToolError, EngineDelegate, EngineHandle, EngineSession, HostServices};

// Re-export the seam data types so a renderer / engine gets the WHOLE seam from
// `engine_core` alone (`use engine_core::{EngineEvent, EngineCommand,
// EngineSession, EngineHandle, EngineDelegate};`). The payload value types ride
// along via `engine_events` (which re-exports them from `runtime`).
pub use engine_events;
pub use engine_events::{
    EngineCommand, EngineEvent, EngineState, PromptContext, RequestId, TurnComplete,
};
pub use runtime::tips::{Tip, TipPriority};
// Cost fields accepted by the session tracer exposed through EngineApiClient.
pub use telemetry::{UsageCost, UsageTokens};

// --- Config / provider / error surface (the renderer's `api::` SSOT) ---------
//
// These 17 symbols are every `api::` item the renderer crate uses that is NOT a
// wire/streaming type. Re-exported verbatim so `rusty-sudocode-cli` /
// `engine-acp` can flip `api::X` → `engine_core::X` and remove `api` from their
// Cargo.toml.
pub use api::{
    // Provider/base-url resolution + constants.
    base_url_for_mode,
    // Prompt-cache records: where they live and what a session's look like.
    cache_root,
    // Error surface (raw type + the human-facing formatter the CLI renders).
    format_user_visible_api_error,
    max_tokens_for_model,
    // Which proxy account a request is billed to, and the rule that chose it.
    proxy_account_for_model,
    read_base_url,
    resolve_model,
    resolve_provider_from_config,
    resolve_startup_auth_source,
    AccountSource,
    ApiError,
    // Auth / provider enums + sources.
    AuthMode,
    AuthSource,
    ModelAccess,
    // Config SSOT (these are themselves re-exported by `api` from `runtime`).
    ModelConfigEntry,
    ModelProviderMapping,
    PromptCacheStats,
    ProviderConnectionConfig,
    ProviderKind,
    // Transport retry hook (implemented by the CLI spinner bridge).
    RetryNotifier,
    SudoCodeConfig,
    DEFAULT_BASE_URL,
};
