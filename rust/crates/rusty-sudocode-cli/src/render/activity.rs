//! Foreground activity projection. Engine lifecycle owns busy/input/idle;
//! animation and temporary output suspension never change that lifecycle.

use crate::render::TextRole;
use std::{
    fmt::Write,
    sync::{Arc, Mutex},
    time::Instant,
};

use engine_events::{
    CompactionDetail, CompactionPhase, CompactionProgress, CompactionStatus, EngineState,
};

use super::{
    spinner_progress::SpinnerProgress,
    text_layout,
    wake::{shared_with_loop, Animating, Sampled, Wake, Watched},
};

mod brand_spinner;
pub(crate) use brand_spinner::frame as spinner_frame;

pub(crate) const WORKING_LABEL: &str = "Working...";
pub(super) const THINKING_LABEL: &str = "Thinking...";

#[derive(Clone)]
enum ActivityPhase {
    Working,
    Reasoning,
    Retry {
        attempt: u32,
        max_retries: u32,
        reason: String,
    },
}

struct TurnMetadata {
    start: Instant,
    model: Option<String>,
    token_budget: Option<u32>,
}

struct CompactionActivity {
    id: String,
    start: Instant,
    detail: Option<CompactionDetail>,
}

impl CompactionActivity {
    fn label(&self, available: usize) -> String {
        let mut label = String::from("Compacting context");
        let Some(detail) = self.detail else {
            return text_layout::truncate_to_width(&format!("{label}…"), available);
        };
        let mut append = |part: &str| {
            if text_layout::display_width(&label) + 3 + text_layout::display_width(part)
                <= available
            {
                let _ = write!(label, " · {part}");
            }
        };
        if detail.attempt > 1 {
            append(&format!("Attempt {}", detail.attempt));
        }
        match detail.phase {
            CompactionPhase::Waiting => append("Waiting for model"),
            CompactionPhase::Thinking => append("Thinking"),
            CompactionPhase::Summarizing => {
                if let Some(section) = detail.section {
                    append(&format!("Section {section}/{}", detail.section_count));
                } else {
                    append("Summarizing");
                }
                let tokens = u32::try_from(detail.summary_bytes.div_ceil(4)).unwrap_or(u32::MAX);
                append(&format!("↓ ~{} tokens", compact_tokens(tokens)));
            }
            CompactionPhase::Validating => append("Checking summary"),
            CompactionPhase::Saving => append("Saving checkpoint"),
        }
        text_layout::truncate_to_width(&label, available)
    }
}

/// The engine's lifecycle, in the order the event bridge saw it.
#[derive(Clone, Copy, PartialEq)]
struct Lifecycle {
    state: EngineState,
    /// How many times the engine has left idle.
    work: u64,
}

shared_with_loop! {
    /// Shared renderer projection fed by the session's ordered engine event bridge.
    ///
    /// The renderer loop sleeps while idle. The lifecycle decides what an idle
    /// screen shows, so a change to it wakes the loop. Only the status row of
    /// a running turn shows the rest, and that row redraws on its own deadline.
    #[derive(Clone)]
    pub(crate) struct ActivityState {
        lifecycle: Watched<Lifecycle>,
        progress: Sampled<SpinnerProgress>,
        phase: Sampled<Mutex<ActivityPhase>>,
        metadata: Sampled<Mutex<TurnMetadata>>,
        compaction: Sampled<Mutex<Option<CompactionActivity>>>,
    }
}

impl ActivityState {
    pub(crate) fn new(wake: &Wake) -> Self {
        Self {
            lifecycle: Watched::new(
                Lifecycle {
                    state: EngineState::Idle,
                    work: 0,
                },
                wake,
            ),
            progress: Sampled::new(SpinnerProgress::new()),
            phase: Sampled::new(Mutex::new(ActivityPhase::Working)),
            metadata: Sampled::new(Mutex::new(TurnMetadata {
                start: Instant::now(),
                model: None,
                token_budget: None,
            })),
            compaction: Sampled::new(Mutex::new(None)),
        }
    }

    /// The activity clock and byte count, for the threads that record them.
    pub(crate) fn progress(&self) -> &Arc<SpinnerProgress> {
        self.progress.writer()
    }

    /// Reset renderer-owned counters when the turn worker starts. The ordered
    /// engine bridge may already have observed compaction for this turn.
    pub(crate) fn prepare_renderer(&self, model: &str, token_budget: Option<u32>) {
        self.progress.writer().reset();
        self.phase.set(ActivityPhase::Working);
        self.metadata.set(TurnMetadata {
            start: Instant::now(),
            model: Some(model.to_string()),
            token_budget,
        });
    }

    /// The state, and how many times the engine has left idle.
    ///
    /// The event bridge writes the state and the UI loop reads it, while
    /// other threads send the loop messages about the same work. Either can
    /// reach the loop first. The count never goes back, so a message that
    /// carries it names its work whichever arrives first.
    #[inline]
    pub(crate) fn lifecycle(&self) -> (EngineState, u64) {
        let lifecycle = self.lifecycle.get();
        (lifecycle.state, lifecycle.work)
    }

    /// Called only by the event bridge, including while the renderer is idle.
    #[inline]
    pub(crate) fn observe_engine_state(&self, state: EngineState) {
        if state == EngineState::Idle {
            self.compaction.set(None);
        }
        self.lifecycle.update(|was| {
            if was.state == state {
                return was;
            }
            self.progress.writer().record_activity();
            Lifecycle {
                state,
                work: was.work + u64::from(was.state == EngineState::Idle),
            }
        });
    }

    /// The same engine event identifies manual and automatic maintenance.
    /// Match terminal events by operation id so a stale result cannot clear
    /// a newer operation. Stream/retry presentation never owns this lifetime.
    pub(crate) fn observe_compaction(&self, progress: &CompactionProgress) {
        let mut active = self.compaction.writer().lock().unwrap();
        match progress.status {
            CompactionStatus::Started => {
                *active = Some(CompactionActivity {
                    id: progress.id.clone(),
                    start: Instant::now(),
                    detail: None,
                });
            }
            CompactionStatus::InProgress => {
                if let Some(current) = active.as_mut().filter(|value| value.id == progress.id) {
                    current.detail = progress.detail;
                }
            }
            _ if active.as_ref().is_some_and(|value| value.id == progress.id) => {
                *active = None;
                self.phase.set(ActivityPhase::Working);
            }
            _ => {}
        }
        self.progress.writer().record_activity();
    }

    pub(crate) fn set_reasoning(&self, on: bool) {
        self.phase.set(if on {
            ActivityPhase::Reasoning
        } else {
            ActivityPhase::Working
        });
    }

    pub(crate) fn set_retry(&self, attempt: u32, max_retries: u32, reason: &str) {
        self.phase.set(ActivityPhase::Retry {
            attempt,
            max_retries,
            reason: reason.to_string(),
        });
    }

    /// Render one status content variant; lifecycle still owns the footer.
    pub(crate) fn render_frame(
        &self,
        frame_index: usize,
        state: EngineState,
        tools: ToolActivity<'_>,
        width: usize,
    ) -> String {
        // Questions and approvals already own InputSlot. Remove the working
        // row while waiting rather than adding a second instruction above it.
        let Some(animating) = Animating::when(state) else {
            return String::new();
        };
        if let Some(compaction) = &*self.compaction.read(&animating).lock().unwrap() {
            // Keep whole fields on narrow screens. Section position measures
            // structure only and must never feed the token-budget ETA.
            return activity_line(
                frame_index,
                |available| compaction.label(available),
                &format!(" ({}s)", compaction.start.elapsed().as_secs()),
                width,
                false,
            );
        }
        let phase = self.phase.read(&animating).lock().unwrap();
        let content = match &*phase {
            ActivityPhase::Retry {
                attempt,
                max_retries,
                reason,
            } => StatusContent::Retry {
                attempt: *attempt,
                max_retries: *max_retries,
                reason,
            },
            ActivityPhase::Reasoning => StatusContent::Reasoning,
            ActivityPhase::Working
                if tools.running + tools.queued > 0 || tools.progress.is_some() =>
            {
                StatusContent::Tools(tools)
            }
            ActivityPhase::Working => StatusContent::Working,
        };
        let progress = self.progress.read(&animating);
        let reasoning = matches!(content, StatusContent::Reasoning);
        let warning =
            matches!(content, StatusContent::Retry { .. }) || progress.is_stalled(reasoning);
        let label = content.label();
        let metadata = self.metadata.read(&animating).lock().unwrap();
        progress_line(
            frame_index,
            &label,
            ProgressValues {
                model: metadata.model.as_deref(),
                elapsed: metadata.start.elapsed().as_secs_f64(),
                bytes: progress.response_bytes(),
                token_budget: metadata.token_budget,
            },
            width,
            warning,
        )
    }
}

/// Borrowed projection of the existing pending cards and latest progress.
/// This is not a second tool registry or independently maintained counter.
#[derive(Default)]
pub(crate) struct ToolActivity<'a> {
    pub(crate) running: usize,
    pub(crate) queued: usize,
    pub(crate) name: Option<&'a str>,
    pub(crate) progress: Option<&'a str>,
}

impl ToolActivity<'_> {
    pub(crate) fn counts(&self) -> String {
        match (self.running, self.queued) {
            (0, 0) => String::new(),
            (0, 1) => "1 tool queued".into(),
            (0, queued) => format!("{queued} tools queued"),
            (running, 0) => format!("{running} running"),
            (running, queued) => format!("{running} running · {queued} queued"),
        }
    }
}

/// Mutually exclusive content modules inside the existing status row.
enum StatusContent<'a> {
    Working,
    Reasoning,
    Tools(ToolActivity<'a>),
    Retry {
        attempt: u32,
        max_retries: u32,
        reason: &'a str,
    },
}

impl StatusContent<'_> {
    #[inline]
    fn label(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Working => WORKING_LABEL.into(),
            Self::Reasoning => THINKING_LABEL.into(),
            Self::Retry {
                attempt,
                max_retries,
                reason,
            } => format!("Retry {attempt}/{max_retries}: {reason}").into(),
            Self::Tools(tools) => {
                // Actual progress has priority; pending cards already show the
                // tool identities. Quiet tools fall back to their name/count.
                if let Some(progress) = tools.progress {
                    return progress.into();
                }
                if tools.queued > 0 {
                    return tools.counts().into();
                }
                match tools.running {
                    0 => "Running…".to_string(),
                    1 => format!("Running {}…", tools.name.unwrap_or("tool")),
                    count => format!("Running {count} tools…"),
                }
                .into()
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ProgressValues<'a> {
    pub(super) model: Option<&'a str>,
    pub(super) elapsed: f64,
    pub(super) bytes: u32,
    pub(super) token_budget: Option<u32>,
}

/// One formatter for inline and one-shot model/time/token/budget/ETA display.
#[inline]
fn progress_details(values: ProgressValues<'_>) -> String {
    let ProgressValues {
        model,
        elapsed,
        bytes,
        token_budget,
    } = values;
    // Keep time-derived metadata stable between seconds while the logo keeps
    // animating. Token changes still refresh immediately; turn statistics use
    // the original precise duration outside this presentation formatter.
    let elapsed = elapsed.floor();
    let mut details = String::new();
    if let Some(model) = model {
        let _ = write!(details, " [{model}]");
    }
    let _ = write!(details, " ({elapsed:.0}s)");
    if bytes > 0 && elapsed >= 1.0 {
        let tokens = bytes / 4;
        if let Some(budget) = token_budget {
            let pct = (f64::from(tokens) / f64::from(budget) * 100.0).min(100.0);
            let _ = write!(
                details,
                " ↓ {} / {} ({pct:.0}%)",
                compact_tokens(tokens),
                compact_tokens(budget)
            );
            if tokens >= 2000 && elapsed > 5.0 {
                let rate = f64::from(tokens) / elapsed;
                let eta = f64::from(budget.saturating_sub(tokens)) / rate;
                let _ = if eta >= 60.0 {
                    write!(details, " ~{:.0}m", eta / 60.0)
                } else {
                    write!(details, " ~{eta:.0}s")
                };
            }
        } else if tokens >= 1000 {
            let _ = write!(details, " ↓ {:.1}k tokens", f64::from(tokens) / 1000.0);
        } else {
            let _ = write!(details, " ↓ {tokens} tokens");
        }
    }
    details
}

/// Lay out the activity row using the shared metadata and semantic colors.
#[inline]
pub(super) fn progress_line(
    frame_index: usize,
    label: &str,
    values: ProgressValues<'_>,
    width: usize,
    warning: bool,
) -> String {
    activity_line(
        frame_index,
        |available| text_layout::truncate_to_width(&text_layout::single_line(label), available),
        &progress_details(values),
        width,
        warning,
    )
}

fn activity_line(
    frame_index: usize,
    label: impl FnOnce(usize) -> String,
    details: &str,
    width: usize,
    warning: bool,
) -> String {
    let logo = spinner_frame(frame_index);
    let reserved = text_layout::display_width(logo) + 1 + text_layout::display_width(details);
    let available = width.saturating_sub(reserved);
    let label = label(available);

    let mut spans = crate::render::StyledLine::muted();
    spans.push_role(logo, TextRole::Brand);
    spans.push_role(
        format!(" {label}"),
        if warning {
            TextRole::Warning
        } else {
            TextRole::Body
        },
    );
    spans.push(details);
    let line = spans.to_string();
    // On extremely narrow terminals even metadata cannot fit. Keep one row.
    if reserved > width {
        text_layout::truncate_to_width(&line, width)
    } else {
        line
    }
}

fn compact_tokens(tokens: u32) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", f64::from(tokens) / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", f64::from(tokens) / 1_000.0)
    } else {
        tokens.to_string()
    }
}
