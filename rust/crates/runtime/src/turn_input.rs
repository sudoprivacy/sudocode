//! Turn-local steering ownership, independent of the session's execution lock.
//!
//! Delivery never implies cancellation. The engine admits messages here; only
//! the conversation loop commits them, between complete assistant/tool exchanges.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDelivery {
    #[default]
    Steer,
    Queue,
}

impl InputDelivery {
    #[must_use]
    pub const fn is_steer(&self) -> bool {
        matches!(self, Self::Steer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputSource {
    Human,
    Peer,
    Subagent,
    Background,
    Scheduled,
    /// Internal continuation ticket. Never a queue, flush or recall candidate.
    Goal(uuid::Uuid),
    Interaction(InteractionReceipt),
}

/// Engine-issued identity retained through either host's existing input queue.
/// Numeric queue IDs are local to a renderer and cannot acknowledge a decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InteractionReceipt {
    pub id: uuid::Uuid,
    pub revision: u64,
}

/// Mailbox provenance scoped to one engine-owned session. Never parsed
/// from prompt text, a human client ID or an ACP wire submission.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerDelivery {
    pub(crate) session: String,
    pub(crate) id: String,
    pub(crate) handling: PeerHandling,
}

/// The engine can resume a durable, unanswered peer prompt only while
/// its original turn is still pending in this exact session context.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PromptAdmission {
    Append,
    Reconciled,
    ResumePeer(Arc<PeerDelivery>),
}

/// The CLI promises terminal handling for initial inputs. Steering and
/// ACP transfer ownership when the engine durably accepts the input.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PeerHandling {
    Immediate,
    Initial,
    Retry,
    AwaitTurn(String),
}

impl PeerDelivery {
    pub(crate) fn identity(&self) -> Self {
        Self {
            handling: PeerHandling::Immediate,
            ..self.clone()
        }
    }

    pub(crate) fn same_record(&self, other: &Self) -> bool {
        self.session == other.session && self.id == other.id
    }

    pub(crate) fn pending_turn(&self) -> Option<&str> {
        match &self.handling {
            PeerHandling::AwaitTurn(turn) => Some(turn),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnInput {
    pub id: u64,
    pub text: String,
    pub display: String,
    pub source: InputSource,
    pub peer_delivery: Option<Arc<PeerDelivery>>,
    /// Byte ranges of `display` that were pasted rather than typed.
    pub pasted: Vec<std::ops::Range<usize>>,
    /// Native image blocks travel with the input through queueing and steering.
    pub attachments: Vec<crate::ContentBlock>,
}

/// Identity and display projection; expanded prompt content stays with its owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputView {
    pub id: u64,
    pub display: String,
    pub source: InputSource,
    pub peer_delivery: Option<Arc<PeerDelivery>>,
    /// Byte ranges of `display` that were pasted rather than typed.
    pub pasted: Vec<std::ops::Range<usize>>,
}

/// How an input was drawn in scrollback. It is saved with the message the
/// input became, so a restored session draws it exactly as it was shown live:
/// a sub-agent result as its one-line notice rather than the notification the
/// model read, a paste dimmed. Peer metadata also binds the admission to
/// the session's stored input. These fields are never sent to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputEcho {
    pub source: InputSource,
    pub peer_delivery: Option<Arc<PeerDelivery>>,
    pub display: String,
    /// Byte ranges of `display` that were pasted rather than typed.
    pub pasted: Vec<std::ops::Range<usize>>,
}

impl TurnInput {
    /// Build the literal prompt and its identity from the same mailbox record.
    #[must_use]
    pub fn from_peer(
        session: &str,
        record: &crate::mailbox::MailboxRecord,
        verified: bool,
    ) -> Self {
        let text = record.envelope().to_prompt(verified);
        Self {
            id: 0,
            display: text.clone(),
            text,
            source: InputSource::Peer,
            peer_delivery: Some(Arc::new(PeerDelivery {
                session: session.to_owned(),
                id: record.delivery_id().to_owned(),
                handling: PeerHandling::Immediate,
            })),
            pasted: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// Only the native terminal retains an initial receipt through turn end.
    #[must_use]
    pub fn from_cli_peer(
        session: &str,
        record: &crate::mailbox::MailboxRecord,
        verified: bool,
    ) -> Self {
        let mut input = Self::from_peer(session, record, verified);
        if let Some(peer) = &mut input.peer_delivery {
            Arc::make_mut(peer).handling = PeerHandling::Initial;
        }
        input
    }

    /// The existing terminal queue still owns this exact delivery. A
    /// human submission can now accompany the explicit retry.
    pub fn retry_peer_turn(&mut self) {
        if let Some(peer) = &mut self.peer_delivery {
            if peer.handling == PeerHandling::Initial {
                Arc::make_mut(peer).handling = PeerHandling::Retry;
            }
        }
    }

    #[must_use]
    pub fn isolate_peer(&self) -> bool {
        self.peer_delivery
            .as_ref()
            .is_some_and(|peer| peer.handling != PeerHandling::Retry)
    }

    #[must_use]
    #[inline]
    pub fn view(&self) -> InputView {
        InputView {
            id: self.id,
            display: self.display.clone(),
            source: self.source,
            peer_delivery: self.peer_delivery.clone(),
            pasted: self.pasted.clone(),
        }
    }
}

impl InputView {
    #[must_use]
    pub fn echo(&self) -> InputEcho {
        InputEcho {
            source: self.source,
            peer_delivery: self.peer_delivery.clone(),
            display: self.display.clone(),
            pasted: self.pasted.clone(),
        }
    }
}

impl InputEcho {
    pub(crate) fn is_empty_background(&self) -> bool {
        self.source == InputSource::Background && self.display.is_empty() && self.pasted.is_empty()
    }

    pub(crate) fn to_json(&self) -> crate::json::JsonValue {
        use crate::json::JsonValue;
        let mut object = std::collections::BTreeMap::from([
            (
                "source".to_string(),
                JsonValue::String(self.source.name().to_string()),
            ),
            (
                "display".to_string(),
                JsonValue::String(self.display.clone()),
            ),
        ]);
        if let InputSource::Goal(ticket) = self.source {
            object.insert(
                "goal_ticket".to_string(),
                JsonValue::String(ticket.to_string()),
            );
        }
        if let InputSource::Interaction(receipt) = self.source {
            object.insert(
                "interaction".to_string(),
                JsonValue::parse(&serde_json::to_string(&receipt).expect("receipt serializes"))
                    .expect("receipt is JSON"),
            );
        }
        // A view captured in the terminal queue is not a durable
        // admission. Only the engine selects a persisted handling mode.
        if let Some(peer) = self.peer_delivery.as_ref().filter(|peer| {
            matches!(
                peer.handling,
                PeerHandling::Immediate | PeerHandling::AwaitTurn(_)
            )
        }) {
            object.insert(
                "peer_session".into(),
                JsonValue::String(peer.session.clone()),
            );
            object.insert("peer_delivery".into(), JsonValue::String(peer.id.clone()));
            if let Some(turn) = peer.pending_turn() {
                object.insert("peer_turn".into(), JsonValue::String(turn.to_owned()));
            }
        }
        if !self.pasted.is_empty() {
            let ranges = self
                .pasted
                .iter()
                .map(|range| {
                    JsonValue::Array(
                        [range.start, range.end]
                            .map(|offset| {
                                JsonValue::Number(i64::try_from(offset).unwrap_or(i64::MAX))
                            })
                            .to_vec(),
                    )
                })
                .collect();
            object.insert("pasted".to_string(), JsonValue::Array(ranges));
        }
        JsonValue::Object(object)
    }

    /// `None` for a record this build cannot read (a source added later, a
    /// range outside its text), so the message falls back to its text instead
    /// of failing to load. An older build may discard optional delivery
    /// metadata. Without it the host cannot recover consumption from text.
    pub(crate) fn from_json(value: &crate::json::JsonValue) -> Option<Self> {
        let object = value.as_object()?;
        let source = match object.get("source")?.as_str()? {
            "goal" => InputSource::Goal(object.get("goal_ticket")?.as_str()?.parse().ok()?),
            "interaction" => {
                let receipt = object.get("interaction")?;
                InputSource::Interaction(serde_json::from_str(&receipt.render()).ok()?)
            }
            name => InputSource::from_name(name)?,
        };
        let display = object.get("display")?.as_str()?.to_string();
        let pasted = match object.get("pasted") {
            None => Vec::new(),
            Some(ranges) => ranges
                .as_array()?
                .iter()
                .map(|range| {
                    let [start, end] = range.as_array()? else {
                        return None;
                    };
                    let start = usize::try_from(start.as_i64()?).ok()?;
                    let end = usize::try_from(end.as_i64()?).ok()?;
                    (start < end
                        && end <= display.len()
                        && display.is_char_boundary(start)
                        && display.is_char_boundary(end))
                    .then_some(start..end)
                })
                .collect::<Option<_>>()?,
        };
        let mut echo = Self {
            source,
            peer_delivery: None,
            display,
            pasted,
        };
        echo.peer_delivery = match (object.get("peer_session"), object.get("peer_delivery")) {
            (Some(session), Some(id))
                if source == InputSource::Peer
                    || (echo.is_empty_background() && object.contains_key("peer_turn")) =>
            {
                let session = session.as_str()?;
                let id = id.as_str()?;
                if session.is_empty() || id.is_empty() {
                    return None;
                }
                Some(Arc::new(PeerDelivery {
                    session: session.into(),
                    id: id.into(),
                    handling: match object.get("peer_turn") {
                        None => PeerHandling::Immediate,
                        Some(value) => PeerHandling::AwaitTurn(
                            value.as_str().filter(|turn| !turn.is_empty())?.to_owned(),
                        ),
                    },
                }))
            }
            _ => None,
        };
        Some(echo)
    }
}

impl InputSource {
    const fn name(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Peer => "peer",
            Self::Subagent => "subagent",
            Self::Background => "background",
            Self::Scheduled => "scheduled",
            Self::Goal(_) => "goal",
            Self::Interaction(_) => "interaction",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [
            Self::Human,
            Self::Peer,
            Self::Subagent,
            Self::Background,
            Self::Scheduled,
        ]
        .into_iter()
        .find(|source| source.name() == name)
    }
}

#[derive(Debug, Default)]
struct State {
    open: bool,
    pending: Vec<TurnInput>,
}

/// A cheap control endpoint: no operation takes the runtime/session mutex.
#[derive(Debug, Clone, Default)]
pub struct TurnInputInbox {
    state: Arc<Mutex<State>>,
    changed: Arc<Notify>,
}

impl TurnInputInbox {
    pub fn begin(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert_eq!(state.pending, [] as [crate::turn_input::TurnInput; 0]);
        state.open = true;
    }

    /// Refusal transfers every item back to the caller, including turn-end races.
    pub fn admit(&self, inputs: Vec<TurnInput>) -> Result<(), Vec<TurnInput>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.open {
            return Err(inputs);
        }
        state.pending.extend(inputs);
        self.changed.notify_one();
        Ok(())
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .is_empty()
    }

    pub async fn ready(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.has_pending() {
                return;
            }
            notified.await;
        }
    }

    #[must_use]
    pub fn batch(&self) -> Vec<TurnInput> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .clone()
    }

    pub fn committed(&self, id: u64) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .retain(|input| input.id != id);
    }

    /// Atomically decide that this turn has no more work and refuse late inputs.
    pub fn seal_if_empty(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.pending.is_empty() {
            return false;
        }
        state.open = false;
        true
    }

    /// Return unapplied inputs after failure/cancellation; never silently drop them.
    pub fn finish(&self) -> Vec<TurnInput> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.open = false;
        std::mem::take(&mut state.pending)
    }
}
