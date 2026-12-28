//! Shared input ownership for native and hosted sessions: humans, peers and tasks.
//!
//! Explicitly queued inputs wait for a turn boundary. Steering transfers them
//! to engine-core, retaining receipts until a durable consumption event arrives.
//! Esc flushes queued messages; a queued slash command waits for the turn to
//! end and runs as a command. Cancellation is a separate engine command.
//! [`TurnInputCoordinator::escape`] is the one place that decides what Esc
//! does.

pub use engine_events::InputSource as QueuedKind;
use engine_events::{EngineCommand, InputView, TurnInput};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Whether the REPL queues inputs that land while a turn is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMode {
    Off,
    Queue,
}

impl QueueMode {
    /// Resolve from `SUDOCODE_INTERRUPT_QUEUE_MODE`. Case-insensitive.
    /// Default is `Queue` — message queue ON, matching Claude Code parity.
    /// Enter steers independently of the queue setting; `off` starts the REPL
    /// with the queue disabled, as `/config set queue off` does.
    /// Esc flushes pending input;
    /// Ctrl+C always cancels through the engine control channel.
    #[must_use]
    pub fn from_env() -> Self {
        std::env::var("SUDOCODE_INTERRUPT_QUEUE_MODE")
            .ok()
            .and_then(|v| Self::from_str(&v))
            .unwrap_or(Self::Queue)
    }

    fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "" => Some(Self::Off),
            "queue" => Some(Self::Queue),
            _ => None,
        }
    }

    #[must_use]
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Queue => 1,
        }
    }

    #[must_use]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Off,
            _ => Self::Queue,
        }
    }

    #[must_use]
    pub fn queue_enabled(self) -> bool {
        matches!(self, Self::Queue)
    }
}

/// A single queued user input.
///
/// `text` is the full content sent to the model (paste placeholders expanded).
/// `display` is the echo source used when the item flushes: compact input for
/// humans (paste collapsed to a placeholder chip), the complete envelope for
/// peers so their body can be laid out at the width at flush time. The UI keeps
/// a separate one-line peer preview outside this scheduling queue.
/// `source` selects the scrollback marker at flush — `❯` for human input, a message frame
/// for an inbound A2A peer message. Both echo on flush (symmetric): the queued
/// item lands in scrollback at the moment it actually runs, never earlier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedInput<R = ()> {
    pub input: TurnInput,
    /// The transport receipt follows ownership until durable consumption.
    pub receipt: Option<R>,
    /// A slash command typed during a turn. It runs as a command at a turn
    /// boundary and is never model input: not batched, never steered.
    pub is_command: bool,
}

impl<R> QueuedInput<R> {
    pub fn new(
        text: impl Into<String>,
        display: impl Into<String>,
        source: QueuedKind,
        receipt: Option<R>,
    ) -> Self {
        Self {
            input: TurnInput {
                id: 0,
                text: text.into(),
                display: display.into(),
                source,
                peer_delivery: None,
                pasted: Vec::new(),
                attachments: Vec::new(),
            },
            receipt,
            is_command: false,
        }
    }
    /// A slash command the user typed while a turn ran, kept for its end.
    pub fn command(text: impl Into<String>, display: impl Into<String>) -> Self {
        Self {
            is_command: true,
            ..Self::new(text, display, QueuedKind::Human, None)
        }
    }
    /// Mark which bytes of the display were pasted.
    #[must_use]
    pub fn with_pasted(mut self, pasted: Vec<std::ops::Range<usize>>) -> Self {
        self.input.pasted = pasted;
        self
    }
    pub fn human(text: impl Into<String>, display: impl Into<String>) -> Self {
        Self::new(text, display, QueuedKind::Human, None)
    }
    pub fn peer(text: impl Into<String>, display: impl Into<String>) -> Self {
        Self::new(text, display, QueuedKind::Peer, None)
    }
}

/// The same bounded metadata shape drives live rows, consumption and replay.
pub type EchoLine = InputView;

/// The decision returned by `submit_during_turn` — what the caller must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Input added to the queue; on turn end, it will flush.
    Queued,
    /// Queue is off — the current sync behavior. Caller should print a
    /// "wait for reply" tip and drop the input.
    Rejected,
}

/// The next batch to run after a turn ends. `None` = queue is empty, sit at
/// the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextTurn {
    /// Preserve origins through initial prompt preparation. A machine reply
    /// must never be reinterpreted as a human image reference.
    pub inputs: Vec<TurnInput>,
    /// How each input of this run is drawn, in submission order: the coordinator
    /// echoes queued items from these on flush (an idle submit it echoes
    /// directly), and the turn saves them with its prompt for replay.
    pub echoes: Vec<EchoLine>,
    /// How many queued items this run consumed.
    pub consumed: usize,
}

impl NextTurn {
    /// Internal work is admitted only after the real queue is empty. Carry
    /// origin metadata into history without enqueueing a visible message.
    #[must_use]
    pub fn goal(input: TurnInput) -> Self {
        Self {
            echoes: vec![input.view()],
            inputs: vec![input],
            consumed: 0,
        }
    }

    #[must_use]
    pub fn prompt(&self) -> String {
        self.inputs
            .iter()
            .map(|input| input.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

/// The active [`QueueMode`], shared with whatever reads it mid-session.
///
/// `/config set queue on|off` writes here and the REPL reads it at each turn
/// boundary, so the mode is a live setting rather than a value fixed at startup.
pub type SharedQueueMode = std::sync::Arc<std::sync::atomic::AtomicU8>;

/// Create a shared queue mode from the initial value.
#[must_use]
pub fn shared_queue_mode(mode: QueueMode) -> SharedQueueMode {
    std::sync::Arc::new(std::sync::atomic::AtomicU8::new(mode.to_u8()))
}

/// Read the current queue mode from the shared cell.
#[must_use]
pub fn load_queue_mode(shared: &SharedQueueMode) -> QueueMode {
    QueueMode::from_u8(shared.load(std::sync::atomic::Ordering::Relaxed))
}

/// One scheduling policy for a session, independent of its transport.
/// Receipts remain owned here until the conversation durably consumes input.
/// Native and hosted adapters share the same ordering, flush and cancel rules.
#[derive(Debug, Default)]
enum Phase {
    #[default]
    Idle,
    Preparing,
    Running,
    Cancelling {
        resume_requested: bool,
    },
    Paused,
}

/// What Esc leaves for the host to do. The coordinator has already changed
/// its own state.
#[derive(Debug)]
pub enum Escape {
    /// Nothing is pending: cancel what is running.
    Cancel,
    /// A message already sent is held behind the running turn's tools and no
    /// queued message is left to offer. The turn is now cancelling, and its
    /// end starts the next turn with that message: send `Cancel`.
    Interrupt,
    /// These queued messages now steer the running turn.
    Flush(Vec<TurnInput>),
    /// No turn is running: the held queue may start.
    Resume,
}

#[derive(Debug, Default)]
pub struct TurnInputCoordinator<R = ()> {
    queue: VecDeque<QueuedInput<R>>,
    steering: BTreeMap<u64, QueuedInput<R>>,
    /// Inputs already in the initial prompt must not also be sent as steering
    /// when the engine acknowledges turn admission.
    initial: BTreeSet<u64>,
    /// Initial deliveries whose durable input still needs a terminal outcome.
    /// Keep them out of steering so Esc can cancel a running peer turn.
    awaiting_completion: BTreeMap<u64, QueuedInput<R>>,
    next_id: u64,
    phase: Phase,
}

impl<R> TurnInputCoordinator<R> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            steering: BTreeMap::new(),
            initial: BTreeSet::new(),
            awaiting_completion: BTreeMap::new(),
            next_id: 0,
            phase: Phase::Idle,
        }
    }

    #[must_use]
    pub fn can_start_goal(&self) -> bool {
        self.can_start() && !self.has_pending_input()
    }
    #[must_use]
    pub fn can_start(&self) -> bool {
        matches!(self.phase, Phase::Idle)
    }
    #[must_use]
    pub fn can_steer(&self) -> bool {
        matches!(self.phase, Phase::Preparing | Phase::Running)
    }
    #[must_use]
    pub fn can_deliver(&self) -> bool {
        matches!(self.phase, Phase::Running)
    }
    #[must_use]
    pub fn has_idle_queue(&self) -> bool {
        !self.is_running() && !self.queue.is_empty()
    }
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(
            self.phase,
            Phase::Preparing | Phase::Running | Phase::Cancelling { .. }
        )
    }
    #[must_use]
    pub fn is_paused(&self) -> bool {
        matches!(
            self.phase,
            Phase::Cancelling {
                resume_requested: false
            } | Phase::Paused
        )
    }
    pub fn start_turn(&mut self) {
        self.phase = Phase::Preparing;
    }
    /// Engine admission opens the inbox and resets abort before this receipt.
    /// Controls accepted during preparation must follow that reset, never precede it.
    pub fn turn_started(&mut self) -> Option<EngineCommand> {
        match self.phase {
            Phase::Preparing => {
                self.phase = Phase::Running;
                let inputs = self
                    .steering
                    .values()
                    .filter(|input| !self.initial.contains(&input.input.id))
                    .map(|input| input.input.clone())
                    .collect::<Vec<_>>();
                (!inputs.is_empty()).then_some(EngineCommand::Steer { inputs })
            }
            Phase::Cancelling { .. } => Some(EngineCommand::Cancel),
            _ => None,
        }
    }
    pub fn cancel_turn(&mut self) {
        self.phase = Phase::Cancelling {
            resume_requested: false,
        };
    }
    pub fn finish_turn(&mut self) {
        let paused = self.is_paused();
        self.recover_uncommitted();
        self.phase = if paused && !self.queue.is_empty() {
            Phase::Paused
        } else {
            Phase::Idle
        };
    }
    /// Start holding follow-ups as soon as a terminal failure is observable.
    /// Repeated notices for one failure must preserve an explicit resume.
    pub fn turn_failing(&mut self) {
        if !matches!(self.phase, Phase::Cancelling { .. } | Phase::Paused) {
            self.cancel_turn();
        }
    }
    pub fn finish_failed_turn(&mut self) {
        self.turn_failing();
        self.finish_turn();
    }
    pub fn resume(&mut self) {
        match &mut self.phase {
            Phase::Cancelling { resume_requested } => *resume_requested = true,
            Phase::Paused => self.phase = Phase::Idle,
            _ => {}
        }
    }

    fn identify(&mut self, input: &mut TurnInput) {
        if input.id == 0 {
            self.next_id += 1;
            input.id = self.next_id;
        }
    }

    pub fn enqueue(&mut self, mut input: QueuedInput<R>) -> InputView {
        self.identify(&mut input.input);
        let view = input.input.view();
        self.queue.push_back(input);
        view
    }

    pub fn steer(&mut self, mut input: QueuedInput<R>) -> TurnInput {
        self.identify(&mut input.input);
        let message = input.input.clone();
        self.steering.insert(message.id, input);
        message
    }

    /// Esc: steer queued messages into the running turn. Queued commands are
    /// not model input, so they stay queued in their order.
    pub fn flush(&mut self) -> Vec<TurnInput> {
        let (commands, messages): (VecDeque<_>, VecDeque<_>) =
            self.queue.drain(..).partition(|item| item.is_command);
        self.queue = commands;
        messages
            .into_iter()
            .map(|input| self.steer(input))
            .collect()
    }

    /// Whether Esc stops the running turn. Steering never cancels a tool, so
    /// a sent message waits for every tool already admitted. With no queued
    /// message left to offer, stopping the turn is all Esc can still do for
    /// it.
    #[must_use]
    pub fn escape_interrupts(&self) -> bool {
        self.can_deliver()
            && self.queue.iter().all(|item| item.is_command)
            && self.steers_followup()
    }

    /// Esc: flush what is queued, interrupt for a message that is held, or
    /// cancel.
    pub fn escape(&mut self) -> Escape {
        // A retained initial receipt still belongs to this turn. It must
        // never turn cancellation into a flush of an empty queue.
        if !self.has_pending_followup() {
            return Escape::Cancel;
        }
        if self.escape_interrupts() {
            self.cancel_turn();
            self.resume();
            return Escape::Interrupt;
        }
        self.resume();
        if self.is_running() {
            Escape::Flush(self.flush())
        } else {
            Escape::Resume
        }
    }

    #[must_use]
    pub fn has_pending_input(&self) -> bool {
        !self.queue.is_empty() || !self.steering.is_empty()
    }

    /// The initial prompt already belongs to the active turn, even while its
    /// durable admission is waiting. Only later input can take priority over
    /// cancellation when the user requests a flush-or-cancel.
    #[must_use]
    pub fn has_pending_followup(&self) -> bool {
        !self.queue.is_empty() || self.steers_followup()
    }

    fn steers_followup(&self) -> bool {
        self.steering.keys().any(|id| !self.initial.contains(id))
    }

    /// A callback for another origin or another rendering cannot retire this input.
    #[must_use]
    pub fn matches_view(&self, input: &InputView) -> bool {
        self.steering.get(&input.id).is_some_and(|item| {
            let pending = &item.input;
            pending.source == input.source
                && pending.peer_delivery == input.peer_delivery
                && pending.display == input.display
                && pending.pasted == input.pasted
        })
    }

    pub(crate) fn commit_view(&mut self, input: &InputView) -> Option<R> {
        if !self.matches_view(input) {
            return None;
        }
        self.committed(input.id)
    }

    pub fn committed(&mut self, id: u64) -> Option<R> {
        self.initial.remove(&id);
        self.steering.remove(&id).and_then(|input| input.receipt)
    }

    /// The first input's transport can require completed handling, while
    /// steering receipts transfer ownership when their input is committed.
    #[must_use]
    pub fn is_initial(&self, id: u64) -> bool {
        self.initial.contains(&id)
    }

    #[must_use]
    pub fn has_initial_deliveries(&self) -> bool {
        !self.awaiting_completion.is_empty()
    }

    /// The REPL acknowledges steering at input commit, but a message that
    /// started the turn must remain recoverable until the turn finishes.
    pub fn commit_for_turn(&mut self, id: u64) -> Option<R> {
        if !self.is_initial(id) {
            return self.committed(id);
        }
        self.initial.remove(&id);
        let input = self.steering.remove(&id)?;
        if input.receipt.is_some() {
            self.awaiting_completion.insert(id, input);
        }
        None
    }

    /// Only successful handling or explicit cancellation consumes a delivery.
    /// Otherwise recovery puts it back in the held queue with its receipt.
    pub fn complete_initial_deliveries(&mut self) -> impl Iterator<Item = R> {
        std::mem::take(&mut self.awaiting_completion)
            .into_values()
            .filter_map(|item| item.receipt)
    }

    /// Return only a machine decision's transient delivery lease. Its durable
    /// request remains in the session journal; ordinary chat stays queued.
    pub fn return_interaction(
        &mut self,
        receipt: engine_events::InteractionReceipt,
    ) -> Vec<(InputView, Option<R>)> {
        let source = QueuedKind::Interaction(receipt);
        let mut returned = Vec::new();
        for item in std::mem::take(&mut self.queue) {
            if item.input.source == source {
                returned.push((item.input.view(), item.receipt));
            } else {
                self.queue.push_back(item);
            }
        }
        let ids: Vec<_> = self
            .steering
            .iter()
            .filter(|(_, item)| item.input.source == source)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.initial.remove(&id);
            if let Some(item) = self.steering.remove(&id) {
                returned.push((item.input.view(), item.receipt));
            }
        }
        returned.sort_unstable_by_key(|(view, _)| view.id);
        returned
    }

    pub fn defer(&mut self, id: u64) -> bool {
        self.initial.remove(&id);
        if let Some(input) = self.steering.remove(&id) {
            self.queue.push_back(input);
            true
        } else {
            false
        }
    }

    /// Recover unacknowledged steering after turn failure/cancellation. A late
    /// refusal can arrive after `TurnComplete`; ids make that reply idempotent.
    pub fn recover_uncommitted(&mut self) {
        self.initial.clear();
        // Only admitted peer prompts can be retried alongside a new human
        // input. Unadmitted items must keep their original isolation.
        for item in self.awaiting_completion.values_mut() {
            item.input.retry_peer_turn();
        }
        // Merge by input ID, preserving order across partial admission. An
        // unanswered receipt keeps the mailbox reader on this delivery.
        self.steering.append(&mut self.awaiting_completion);
        let pending = std::mem::take(&mut self.steering);
        for (_, input) in pending.into_iter().rev() {
            self.queue.push_front(input);
        }
    }

    /// Number of pending inputs (not the currently-running turn — just what's
    /// queued behind it). For the queue-chip UI in the terminal chrome.
    #[must_use]
    #[cfg(test)]
    pub fn pending(&self) -> usize {
        self.queue.len()
    }

    /// Snapshot of pending display texts, oldest first. Drives the queue
    /// overlay so it reflects the coordinator's queue exactly.
    #[must_use]
    pub fn previews(&self) -> Vec<EchoLine> {
        self.queue.iter().map(|input| input.input.view()).collect()
    }

    /// Pending ownership, including admitted but not yet committed steering.
    pub(crate) fn entries(
        &self,
    ) -> impl Iterator<Item = (&QueuedInput<R>, engine_events::InputDelivery)> {
        self.queue
            .iter()
            .map(|item| (item, engine_events::InputDelivery::Queue))
            .chain(
                self.steering
                    .values()
                    .map(|item| (item, engine_events::InputDelivery::Steer)),
            )
    }

    /// Recall preserves the full input payload and never removes machine input.
    pub(crate) fn recall_human(&mut self) -> Vec<QueuedInput<R>> {
        let (humans, rest) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(|item| item.input.source == QueuedKind::Human);
        self.queue = rest;
        humans.into()
    }

    #[cfg(test)]
    #[must_use]
    pub fn peek_display(&self) -> Vec<String> {
        self.queue.iter().map(|q| q.input.display.clone()).collect()
    }

    /// Called on the FIRST submit when the REPL is idle. No decision — just run
    /// the input as a normal turn immediately. Kept as a distinct method so
    /// callers don't accidentally route idle submits through the during-turn
    /// path. Ownership stays here until the engine confirms durable input.
    #[must_use]
    pub fn submit_when_idle(&mut self, input: QueuedInput<R>) -> NextTurn {
        self.enqueue(input);
        self.drain_next().expect("the submitted input is queued")
    }

    /// Called when a submit lands WHILE a turn is running. Returns what the
    /// caller must do next.
    pub fn submit_during_turn(&mut self, input: QueuedInput<R>, mode: QueueMode) -> SubmitOutcome {
        if mode.queue_enabled() {
            let _ = self.enqueue(input);
            return SubmitOutcome::Queued;
        }
        // Queue off — sudocode's historical behavior: reject and let the caller
        // print "still running, wait" (or ignore).
        SubmitOutcome::Rejected
    }

    /// Lease the next FIFO batch, isolating each durable human decision from
    /// ordinary chat and stopping before a queued slash command. Receipts stay
    /// in the coordinator until durable commitment. `echoes` collects each
    /// input's scrollback presentation at the moment it actually runs.
    ///
    /// Returns `None` when the queue is empty or a command is first; the
    /// caller runs that command through [`Self::take_command`].
    pub fn drain_next(&mut self) -> Option<NextTurn> {
        if self.queue.front().is_none_or(|item| item.is_command) {
            return None;
        }
        // A recovered peer record or interaction can end without a model
        // call. Never let that retire unrelated text or attachments.
        let count = match self.queue.iter().position(|item| {
            item.is_command
                || item.input.isolate_peer()
                || matches!(item.input.source, QueuedKind::Interaction(_))
        }) {
            Some(0) => 1,
            Some(index) => index,
            None => self.queue.len(),
        };
        let queued: Vec<_> = self.queue.drain(..count).collect();
        let inputs: Vec<_> = queued.into_iter().map(|item| self.steer(item)).collect();
        self.initial.extend(inputs.iter().map(|input| input.id));
        Some(NextTurn {
            echoes: inputs.iter().map(TurnInput::view).collect(),
            consumed: inputs.len(),
            inputs,
        })
    }

    /// The slash command at the head of the queue, once every message queued
    /// before it has run. `None` while a message comes first.
    pub fn take_command(&mut self) -> Option<QueuedInput<R>> {
        if self.queue.front()?.is_command {
            self.queue.pop_front()
        } else {
            None
        }
    }

    /// Up-arrow dequeue: pop the newest **human**-queued item back so the user
    /// can edit it in the input buffer. Returns the removed text; the caller
    /// feeds it into the input slot.
    ///
    /// Peer (inbound A2A) items are skipped — they are machine-delivered, not
    /// something the user typed, so `↑` never pulls one into the edit buffer.
    /// A skipped Peer item stays in the queue in its original position; only
    /// the newest Human item is removed. Returns `None` when the queue holds no
    /// Human item (all-Peer or empty), in which case the caller falls through
    /// to its normal empty-buffer `↑` behavior (prompt history).
    /// Up-arrow recall: remove **all** queued human items and return their
    /// text joined by newlines in submit (FIFO) order, so the input slot reads
    /// oldest-at-top. Mirrors Claude Code's `popAllEditable`: one `↑` pulls
    /// back everything the user typed while the turn ran, in one step — not one
    /// item per press.
    ///
    /// Peer (inbound A2A) items are skipped — machine-delivered, not typed —
    /// and left in the queue in their original positions. Returns `None` when
    /// the queue holds no human item (all-Peer or empty), so the caller falls
    /// through to its normal empty-buffer `↑` behavior (prompt history).
    pub fn dequeue_all_human(&mut self) -> Option<String> {
        if !self
            .queue
            .iter()
            .any(|q| q.input.source == QueuedKind::Human)
        {
            return None;
        }
        // Partition in place: collect human texts in order, retain every
        // non-human item (Peer / Subagent — machine-delivered, not typed).
        let mut humans = Vec::new();
        let mut rest = VecDeque::with_capacity(self.queue.len());
        for item in std::mem::take(&mut self.queue) {
            if item.input.source == QueuedKind::Human {
                humans.push(item.input.text);
            } else {
                rest.push_back(item);
            }
        }
        self.queue = rest;
        Some(humans.join("\n"))
    }

    /// Drop everything without running any of it. Used by shutdown / /clear.
    pub fn clear(&mut self) {
        self.initial.clear();
        self.steering.clear();
        self.awaiting_completion.clear();
        self.queue.clear();
    }
}

// -------------------------------------------------------------------
// Unit tests below are gated so that release builds skip them entirely,
// per the sudocode "no unit tests" convention (memory
// feedback_no_unit_tests_sudocode) — the tests exist purely as executable
// documentation of the queue behavior and are the ONLY unit tests in this
// crate.
//
// Real behavioral coverage lands in a PTY integration test.
// -------------------------------------------------------------------

#[cfg(test)]
mod queue_docs {
    use super::*;

    fn human(text: &str) -> QueuedInput {
        QueuedInput::human(text, text)
    }

    #[test]
    fn idle_submit_runs_alone_and_carries_its_echo() {
        let mut c = TurnInputCoordinator::<()>::new();
        let next = c.submit_when_idle(human("hello"));
        assert_eq!(next.prompt(), "hello");
        assert_eq!(next.echoes.len(), 1, "saved with the prompt for replay");
        assert_eq!(next.echoes[0].display, "hello");
        assert_eq!(next.consumed, 1);
        assert_eq!(c.pending(), 0);
    }

    #[test]
    fn queue_mode_batches_and_echoes_on_turn_end() {
        // queue ON. Three inputs during a turn should flush as ONE batched turn
        // joined with "\n\n", echoing each queued display line in order.
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        assert_eq!(
            c.submit_during_turn(human("B"), mode),
            SubmitOutcome::Queued
        );
        assert_eq!(
            c.submit_during_turn(human("C"), mode),
            SubmitOutcome::Queued
        );
        assert_eq!(
            c.submit_during_turn(human("D"), mode),
            SubmitOutcome::Queued
        );
        assert_eq!(c.pending(), 3);
        assert_eq!(c.peek_display(), vec!["B", "C", "D"]);
        let next = c.drain_next().expect("batched turn present");
        assert_eq!(next.prompt(), "B\n\nC\n\nD");
        let echo_texts: Vec<&str> = next.echoes.iter().map(|e| e.display.as_str()).collect();
        assert_eq!(echo_texts, vec!["B", "C", "D"]);
        assert!(next.echoes.iter().all(|e| e.source == QueuedKind::Human));
        assert_eq!(next.consumed, 3);
        assert!(c.drain_next().is_none(), "queue drained");
    }

    #[test]
    fn peer_and_human_both_echo_with_their_kind() {
        // Both human and peer messages echo on flush now (symmetric), each with
        // its own marker kind so the caller renders `❯` vs `📨`.
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(human("human"), mode);
        c.submit_during_turn(QueuedInput::peer("peer-text", "peer-display"), mode);
        let next = c.drain_next().expect("batched turn present");
        assert_eq!(next.prompt(), "human\n\npeer-text");
        assert_eq!(next.echoes.len(), 2, "both echo on flush");
        assert_eq!(next.echoes[0].display, "human");
        assert_eq!(next.echoes[0].source, QueuedKind::Human);
        assert_eq!(next.echoes[1].display, "peer-display");
        assert_eq!(next.echoes[1].source, QueuedKind::Peer);
    }

    #[test]
    fn off_mode_rejects_during_turn() {
        let mut c = TurnInputCoordinator::<()>::new();
        assert_eq!(
            c.submit_during_turn(human("B"), QueueMode::Off),
            SubmitOutcome::Rejected
        );
        assert_eq!(c.pending(), 0);
    }

    #[test]
    fn dequeue_all_human_returns_all_in_submit_order() {
        // One ↑ pops ALL human items at once, joined oldest-at-top (submit
        // order), and empties the human side of the queue.
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(human("first"), mode);
        c.submit_during_turn(human("second"), mode);
        c.submit_during_turn(human("third"), mode);
        assert_eq!(
            c.dequeue_all_human(),
            Some("first\nsecond\nthird".to_string())
        );
        assert_eq!(c.pending(), 0);
        // Nothing left to recall.
        assert_eq!(c.dequeue_all_human(), None);
    }

    #[test]
    fn dequeue_all_human_skips_peers_and_leaves_them_queued() {
        // Peer (a2a) items interleaved with humans must be skipped: `↑` pulls
        // only the human texts (in order) and every peer item stays in the
        // queue, in its original relative order, to flush on turn end.
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(human("h1"), mode);
        c.submit_during_turn(QueuedInput::peer("p1-text", "p1-display"), mode);
        c.submit_during_turn(human("h2"), mode);
        c.submit_during_turn(QueuedInput::peer("p2-text", "p2-display"), mode);
        assert_eq!(c.dequeue_all_human(), Some("h1\nh2".to_string()));
        // Both peers untouched and still pending, in order.
        assert_eq!(c.pending(), 2);
        assert_eq!(c.peek_display(), vec!["p1-display", "p2-display"]);
    }

    #[test]
    fn dequeue_all_human_returns_none_when_only_peer_items_queued() {
        // All-peer queue: `↑` finds no human item, returns None so the caller
        // falls through to prompt-history. No peer item is popped.
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(QueuedInput::peer("a", "a"), mode);
        c.submit_during_turn(QueuedInput::peer("b", "b"), mode);
        assert_eq!(c.dequeue_all_human(), None);
        assert_eq!(c.pending(), 2);
    }

    #[test]
    fn a_queued_command_is_a_boundary_between_message_batches() {
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(human("A"), mode);
        c.submit_during_turn(QueuedInput::command("/clear", "/clear"), mode);
        c.submit_during_turn(human("B"), mode);
        assert!(
            c.take_command().is_none(),
            "A is still ahead of the command"
        );
        let first = c.drain_next().expect("A runs first");
        assert_eq!(
            first.prompt(),
            "A",
            "the command is not merged into the batch"
        );
        assert_eq!(first.consumed, 1);
        assert!(
            c.drain_next().is_none(),
            "the command blocks the next batch"
        );
        let command = c.take_command().expect("the command is next");
        assert_eq!(command.input.text, "/clear");
        assert!(c.take_command().is_none());
        assert_eq!(c.drain_next().expect("B runs after").prompt(), "B");
    }

    #[test]
    fn esc_flush_steers_messages_and_keeps_commands_queued() {
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(human("A"), mode);
        c.submit_during_turn(QueuedInput::command("/clear", "/clear"), mode);
        c.submit_during_turn(human("B"), mode);
        let steered: Vec<_> = c.flush().into_iter().map(|input| input.text).collect();
        assert_eq!(steered, vec!["A", "B"]);
        assert_eq!(c.peek_display(), vec!["/clear"]);
        assert!(c.flush().is_empty(), "a command is never steered");
        assert_eq!(c.peek_display(), vec!["/clear"]);
    }

    #[test]
    fn recall_returns_queued_commands_with_typed_messages() {
        let mut c = TurnInputCoordinator::<()>::new();
        let mode = QueueMode::Queue;
        c.submit_during_turn(QueuedInput::command("/status", "/status"), mode);
        assert_eq!(c.dequeue_all_human(), Some("/status".to_string()));
        assert_eq!(c.pending(), 0);
    }

    #[test]
    fn queue_mode_env_var_parses_variants() {
        // Executable spec of the env-var contract.
        assert_eq!(QueueMode::from_str("off"), Some(QueueMode::Off));
        assert_eq!(QueueMode::from_str("QUEUE"), Some(QueueMode::Queue));
        assert_eq!(QueueMode::from_str(" queue "), Some(QueueMode::Queue));
        assert_eq!(QueueMode::from_str("interrupt"), None);
        assert_eq!(QueueMode::from_str("nonsense"), None);
    }
}
