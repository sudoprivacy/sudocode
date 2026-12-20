//! One budget and receipt ledger for every provider request in a compaction.

use std::collections::BTreeSet;
use std::fmt::{Display, Formatter};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::compact::SUMMARY_SECTIONS;
use crate::conversation::{CompactionProgress, CompactionStatus};

use crate::session::MaintenanceUsageReceipt;
use crate::usage::TokenUsage;

pub const MAX_REQUEST_ATTEMPTS: u32 = 4;
pub const MAX_COMPLETED_RESPONSES: u32 = 2;
pub const MAX_OUTER_RETRIES: u32 = 2;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionScopeSnapshot {
    pub attempts: u32,
    pub completed_responses: u32,
    pub outer_retries: u32,
    pub receipts: Vec<MaintenanceUsageReceipt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionBudgetExceeded {
    RequestAttempts,
    CompletedResponses,
}

impl Display for CompactionBudgetExceeded {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestAttempts => f.write_str("compaction request attempt budget exhausted"),
            Self::CompletedResponses => {
                f.write_str("compaction completed response budget exhausted")
            }
        }
    }
}

impl std::error::Error for CompactionBudgetExceeded {}

pub type CompactionSink = Arc<dyn Fn(CompactionProgress) + Send + Sync>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionPhase {
    #[default]
    Waiting,
    Thinking,
    Summarizing,
    Validating,
    Saving,
}

/// Only measured facts cross the engine boundary. No checkpoint text,
/// reasoning, or output budget masquerading as a percentage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CompactionDetail {
    pub phase: CompactionPhase,
    pub attempt: u32,
    pub summary_bytes: usize,
    pub section: Option<usize>,
    pub section_count: usize,
}

impl CompactionDetail {
    fn new(attempt: u32) -> Self {
        Self {
            phase: CompactionPhase::Waiting,
            attempt,
            summary_bytes: 0,
            section: None,
            section_count: SUMMARY_SECTIONS.len(),
        }
    }
}

#[derive(Default)]
struct ScopeState {
    run_id: String,
    snapshot: CompactionScopeSnapshot,
    completed_attempts: BTreeSet<u32>,
    published: Option<(Instant, CompactionDetail)>,
    outline: Outline,
}

#[derive(Clone)]
pub struct CompactionRequestScope {
    state: Arc<Mutex<ScopeState>>,
    notify: Option<Arc<dyn Fn(CompactionDetail) + Send + Sync>>,
    started: Instant,
}

tokio::task_local! {
    static ACTIVE_SCOPE: CompactionRequestScope;
}

impl CompactionRequestScope {
    #[must_use]
    pub fn new(run_id: impl Into<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ScopeState {
                run_id: run_id.into(),
                ..ScopeState::default()
            })),
            notify: None,
            started: Instant::now(),
        }
    }

    #[must_use]
    pub fn observed(start: &CompactionProgress, sink: Option<CompactionSink>) -> Self {
        let mut scope = Self::new(start.id.clone());
        if let Some(sink) = sink {
            let mut event = start.clone();
            event.status = CompactionStatus::InProgress;
            scope.notify = Some(Arc::new(move |detail| {
                sink(CompactionProgress {
                    detail: Some(detail),
                    ..event.clone()
                });
            }));
        }
        scope
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn run_id(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .run_id
            .clone()
    }

    fn publish(&self, update: impl FnOnce(&mut CompactionDetail, &mut Outline)) {
        let Some(send) = &self.notify else { return };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = state.published;
        let mut detail = previous.map_or_else(|| CompactionDetail::new(0), |(_, d)| d);
        update(&mut detail, &mut state.outline);
        if let Some((when, old)) = previous {
            if old == detail
                || (old.phase == detail.phase
                    && old.attempt == detail.attempt
                    && old.section == detail.section
                    && when.elapsed() < Duration::from_millis(125))
            {
                return;
            }
        }
        state.published = Some((Instant::now(), detail));
        drop(state);
        send(detail);
    }

    pub fn saving(&self) {
        self.publish(|d, _| d.phase = CompactionPhase::Saving);
    }

    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        ACTIVE_SCOPE.scope(self.clone(), future).await
    }

    #[must_use]
    pub fn snapshot(&self) -> CompactionScopeSnapshot {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .clone()
    }

    /// Used by legacy clients which return a completion without a real HTTP
    /// attempt. Their completed outputs consume quota, but never fabricate a
    /// request or a provider usage receipt.
    pub fn record_completion(
        &self,
        usage: Option<TokenUsage>,
    ) -> Result<(), CompactionBudgetExceeded> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(usage) = usage {
            update_usage(&mut state, usage);
        }
        complete_response(&mut state)
    }
}

#[must_use]
pub fn is_active() -> bool {
    ACTIVE_SCOPE.try_with(|_| ()).is_ok()
}

/// The run ID also identifies its temporary model conversation across retries.
#[must_use]
pub fn current_run_id() -> Option<String> {
    ACTIVE_SCOPE.try_with(CompactionRequestScope::run_id).ok()
}

/// Reserve immediately before a model HTTP send, after local preflight. A
/// failed reservation does not count as a request attempt.
pub fn reserve_request_attempt() -> Result<Option<u32>, CompactionBudgetExceeded> {
    ACTIVE_SCOPE
        .try_with(|scope| {
            let mut state = scope
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.snapshot.completed_responses >= MAX_COMPLETED_RESPONSES {
                return Err(CompactionBudgetExceeded::CompletedResponses);
            }
            if state.snapshot.attempts >= MAX_REQUEST_ATTEMPTS {
                return Err(CompactionBudgetExceeded::RequestAttempts);
            }
            state.snapshot.attempts += 1;
            let attempt_id = state.snapshot.attempts;
            let run_id = state.run_id.clone();
            state.snapshot.receipts.push(MaintenanceUsageReceipt {
                run_id,
                attempt_id,
                usage: None,
            });
            drop(state);
            scope.publish(|d, outline| {
                *d = CompactionDetail::new(attempt_id);
                *outline = Outline::default();
            });
            Ok(Some(attempt_id))
        })
        .unwrap_or(Ok(None))
}

/// Offsets into the accumulator's first text block. Never retain model text
/// here or rescan the entire checkpoint on each token.
#[derive(Default)]
struct Outline {
    scanned: usize,
    line_start: usize,
    section: usize,
    fence: Option<char>,
}

impl Outline {
    fn observe(&mut self, text: &str) -> Option<usize> {
        let new = text.get(self.scanned..)?;
        for (offset, _) in new.match_indices('\n') {
            let end = self.scanned + offset;
            let line = text.get(self.line_start..end)?.trim();
            self.line_start = end + 1;
            if line.starts_with("```") || line.starts_with("~~~") {
                let marker = line.chars().next();
                if self.fence.is_none() {
                    self.fence = marker;
                } else if self.fence == marker {
                    self.fence = None;
                }
            } else if self.fence.is_none() {
                let heading =
                    line.trim_matches(|c: char| c.is_whitespace() || matches!(c, '#' | '*' | ':'));
                if SUMMARY_SECTIONS
                    .get(self.section)
                    .is_some_and(|expected| heading.eq_ignore_ascii_case(expected))
                {
                    self.section += 1;
                }
            }
        }
        self.scanned = text.len();
        (self.section > 0).then_some(self.section)
    }
}

/// Read the already folded visible text once at the common collection point.
/// Only complete, ordered headings count. A partial line can span SSE frames.
pub fn record_summary<'a>(mut text: impl Iterator<Item = &'a str>, thinking: bool, replaced: bool) {
    let _ = ACTIVE_SCOPE.try_with(|scope| {
        scope.publish(|d, outline| {
            if replaced {
                *outline = Outline::default();
            }
            let first = text.next().unwrap_or_default();
            let bytes = first.len() + text.map(str::len).sum::<usize>();
            if bytes == 0 {
                if thinking {
                    d.phase = CompactionPhase::Thinking;
                }
                return;
            }
            d.phase = CompactionPhase::Summarizing;
            d.summary_bytes = bytes;
            d.section = outline.observe(first);
        });
    });
}

pub(crate) fn validating(bytes: usize) {
    let _ = ACTIVE_SCOPE.try_with(|scope| {
        scope.publish(|d, _| {
            d.phase = CompactionPhase::Validating;
            d.summary_bytes = bytes;
        });
    });
}

pub fn record_usage(usage: TokenUsage) {
    let _ = ACTIVE_SCOPE.try_with(|scope| {
        let mut state = scope
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        update_usage(&mut state, usage);
    });
}

pub fn record_completed_response() -> Result<(), CompactionBudgetExceeded> {
    ACTIVE_SCOPE
        .try_with(|scope| {
            let mut state = scope
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            complete_response(&mut state)
        })
        .unwrap_or(Ok(()))
}

#[must_use]
pub fn claim_outer_retry() -> bool {
    ACTIVE_SCOPE
        .try_with(|scope| {
            let mut state = scope
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.snapshot.outer_retries >= MAX_OUTER_RETRIES
                || state.snapshot.attempts >= MAX_REQUEST_ATTEMPTS
                || state.snapshot.completed_responses >= MAX_COMPLETED_RESPONSES
            {
                return false;
            }
            state.snapshot.outer_retries += 1;
            true
        })
        .unwrap_or(true)
}

fn complete_response(state: &mut ScopeState) -> Result<(), CompactionBudgetExceeded> {
    let attempt = state.snapshot.attempts;
    if attempt > 0 && state.completed_attempts.contains(&attempt) {
        return Ok(());
    }
    if state.snapshot.completed_responses >= MAX_COMPLETED_RESPONSES {
        return Err(CompactionBudgetExceeded::CompletedResponses);
    }
    state.snapshot.completed_responses += 1;
    if attempt > 0 {
        state.completed_attempts.insert(attempt);
    }
    Ok(())
}

fn update_usage(state: &mut ScopeState, usage: TokenUsage) {
    let Some(receipt) = state.snapshot.receipts.last_mut() else {
        return;
    };
    let Some(existing) = receipt.usage.as_mut() else {
        receipt.usage = Some(usage);
        return;
    };
    // Provider frames carry cumulative counters. Merge partial receipts from
    // message_start, terminal deltas and Drop without billing them twice.
    existing.input_tokens = existing.input_tokens.max(usage.input_tokens);
    existing.output_tokens = existing.output_tokens.max(usage.output_tokens);
    existing.cache_creation_input_tokens = existing
        .cache_creation_input_tokens
        .max(usage.cache_creation_input_tokens);
    existing.cache_read_input_tokens = existing
        .cache_read_input_tokens
        .max(usage.cache_read_input_tokens);
    if let Some(units) = usage.cost_units {
        // A parser can observe a newer frame before returning a batch error;
        // Drop may then replay its older state. Never roll cumulative cost back.
        existing.cost_units = Some(existing.cost_units.unwrap_or_default().max(units));
        if usage.cost_currency.is_some() {
            existing.cost_currency = usage.cost_currency;
        }
    }
}
