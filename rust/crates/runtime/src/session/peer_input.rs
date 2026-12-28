//! Reconcile engine-owned peer delivery against the existing session history.
//! A sender's text, a renderer echo or a queue ID alone is never evidence.

use std::sync::Arc;

use super::{ConversationMessage, MessageRole, Session, SessionError};
use crate::turn_input::{InputEcho, InputSource, PeerDelivery, PeerHandling, PromptAdmission};
use crate::ContentBlock;

// The mailbox wrapper is a literal text block. The engine may have
// prepended context and reminders but must retain the whole original input.
fn prompt_index(blocks: &[ContentBlock], input: &InputEcho) -> Option<usize> {
    if input.source != InputSource::Peer || !input.pasted.is_empty() || input.display.is_empty() {
        return None;
    }
    blocks
        .iter()
        .position(|block| matches!(block, ContentBlock::Text { text } if text == &input.display))
}

// A deliberate retry may include the human text that resumed the queue.
// Only a single peer with its own complete block can own the receipt.
fn peer_input(inputs: &[InputEcho]) -> Option<&InputEcho> {
    let mut peers = inputs.iter().filter(|input| input.peer_delivery.is_some());
    let input = peers.next()?;
    peers.next().is_none().then_some(input)
}

impl PromptAdmission {
    /// A retry can inject a new model, date or task reminder without any
    /// new queue input. Persist its origin in the existing echo metadata.
    /// The empty background echo never owns a delivery or repeats its text.
    pub(crate) fn annotate_retry_context(&self, inputs: &mut Vec<InputEcho>) {
        if let Self::ResumePeer(original) = self {
            if inputs.is_empty() {
                inputs.push(InputEcho {
                    source: InputSource::Background,
                    peer_delivery: Some(Arc::clone(original)),
                    display: String::new(),
                    pasted: Vec::new(),
                });
            }
        }
    }
}

impl ConversationMessage {
    pub(crate) fn peer_claim(&self) -> Option<&Arc<PeerDelivery>> {
        peer_input(&self.inputs)
            .filter(|input| input.source == InputSource::Peer)?
            .peer_delivery
            .as_ref()
    }

    fn retry_context(&self) -> Option<&PeerDelivery> {
        let [input] = self.inputs.as_slice() else {
            return None;
        };
        if self.role != MessageRole::User || self.blocks.is_empty() || !input.is_empty_background()
        {
            return None;
        }
        input.peer_delivery.as_deref()
    }

    /// Read the unanswered suffix newest first. A failed retry can leave
    /// human prompts or engine context after the original peer. Never
    /// cross an answer, a tool, unattributed input, or another delivery.
    pub(crate) fn pending_peer_admission<'a>(
        tail: impl Iterator<Item = (Option<&'a str>, &'a Self)>,
        live: &[Self],
        receipt: &PeerDelivery,
        text: &str,
    ) -> Result<PromptAdmission, &'static str> {
        let mut visible = live.iter().rev();
        let mut matches = true;
        let mut context = None;
        for (id, message) in tail {
            matches &= visible.next().is_some_and(|current| {
                id.is_some()
                    && current.history.as_ref().map(|h| h.id.as_str()) == id
                    && current.role == message.role
                    && current.inputs == message.inputs
                    && current.blocks == message.blocks
            });
            if message.role == MessageRole::User
                && !message.inputs.is_empty()
                && message.inputs.iter().all(|input| {
                    input.source == InputSource::Human && input.peer_delivery.is_none()
                })
            {
                continue;
            }
            if let Some(origin) = message.retry_context() {
                if !origin.same_record(receipt) {
                    break;
                }
                if context.is_some_and(|other| other != origin) {
                    return Err("peer retry contexts disagree");
                }
                context = Some(origin);
                continue;
            }
            let Some(prior) = message
                .peer_claim()
                .filter(|peer| peer.same_record(receipt))
            else {
                break;
            };
            if !matches || !message.confirms_peer(receipt, text) {
                return Err("pending peer prompt changed");
            }
            if prior.pending_turn().is_none()
                || context.is_some_and(|origin| origin != prior.as_ref())
            {
                return Err("pending peer turn does not match retry context");
            }
            return Ok(PromptAdmission::ResumePeer(Arc::clone(prior)));
        }
        Ok(PromptAdmission::Append)
    }

    pub(crate) fn confirms_peer(&self, receipt: &PeerDelivery, text: &str) -> bool {
        self.role == MessageRole::User
            && self
                .peer_claim()
                .is_some_and(|peer| peer.same_record(receipt))
            && peer_input(&self.inputs).is_some_and(|input| {
                input.display == text && prompt_index(&self.blocks, input).is_some()
            })
    }
}

impl Session {
    /// Common gate for initial input and steering. Only a terminal-owned
    /// initial admission needs the existing engine turn's completion record.
    pub(crate) fn peer_admission(
        &self,
        inputs: &mut Vec<InputEcho>,
        blocks: &mut Vec<ContentBlock>,
        initial_turn: Option<&str>,
    ) -> Result<PromptAdmission, SessionError> {
        let Some(index) = inputs
            .iter()
            .position(|input| input.peer_delivery.is_some())
        else {
            return Ok(PromptAdmission::Append);
        };
        let Some(input) = peer_input(inputs) else {
            return Err(SessionError::Format("ambiguous peer admission".into()));
        };
        let receipt = input.peer_delivery.as_ref().expect("identified peer input");
        let mixed = inputs.len() != 1;
        let block = prompt_index(blocks, input)
            .ok_or_else(|| SessionError::Format("peer prompt changed".into()))?;
        if receipt.session != self.session_id || (mixed && receipt.handling != PeerHandling::Retry)
        {
            return Err(SessionError::Format("peer input or session changed".into()));
        }
        let identity = receipt.identity();
        let writer = self.persisted_writer().map_err(SessionError::Format)?;
        let found = match writer
            .peer_admission(&identity, &input.display, &self.messages)
            .map_err(SessionError::Format)?
        {
            Some(found) => found,
            None => self.legacy_peer_admission(receipt, &input.display)?,
        };
        if found == PromptAdmission::Reconciled && mixed {
            return Err(SessionError::Format(
                "cannot retire unrelated input with a recovered peer".into(),
            ));
        }
        if matches!(found, PromptAdmission::ResumePeer(_)) {
            // Only the original leading queue item can be resumed.
            // Other inputs must still reach the engine.
            if initial_turn.is_none()
                || !matches!(
                    receipt.handling,
                    PeerHandling::Initial | PeerHandling::Retry
                )
                || index != 0
                || (mixed && blocks.len() == 1)
            {
                return Err(SessionError::Format(
                    "peer retry does not match the pending prompt".into(),
                ));
            }
            // Task notifications can precede the peer. Remove only
            // its literal and echo, retaining new input and attachments.
            inputs.remove(index);
            blocks.remove(block);
        } else if found == PromptAdmission::Append {
            let handling = match (&receipt.handling, initial_turn) {
                (PeerHandling::Initial | PeerHandling::Retry, Some(turn)) => {
                    PeerHandling::AwaitTurn(turn.to_owned())
                }
                _ => PeerHandling::Immediate,
            };
            // The queue view stays unchanged for InputCommitted matching.
            inputs[index].peer_delivery = Some(Arc::new(PeerDelivery {
                handling,
                ..identity
            }));
        }
        Ok(found)
    }

    fn legacy_peer_admission(
        &self,
        receipt: &PeerDelivery,
        text: &str,
    ) -> Result<PromptAdmission, SessionError> {
        let claims = |message: &ConversationMessage| {
            message
                .peer_claim()
                .is_some_and(|peer| peer.same_record(receipt))
        };
        // A retained queue receipt already passed prompt admission. If
        // the live claim disappeared, check disk before appending again.
        let visible = self.messages.iter().rev().any(claims);
        if !visible && receipt.handling != PeerHandling::Retry {
            return Ok(PromptAdmission::Append);
        }
        let restored = self.reload_persisted_source()?;
        let mut present = false;
        let mut confirmed = false;
        for message in restored.messages.iter().filter(|message| claims(message)) {
            present = true;
            if !message.confirms_peer(receipt, text) {
                return Err(SessionError::Format(
                    "peer input changed during restore".into(),
                ));
            }
            if message
                .peer_claim()
                .and_then(|p| p.pending_turn())
                .is_some_and(|turn| !restored.legacy_peer_turns.contains(turn))
            {
                continue;
            }
            if confirmed {
                return Err(SessionError::Format("ambiguous restored peer input".into()));
            }
            confirmed = true;
        }
        if !present {
            if !visible {
                return Ok(PromptAdmission::Append);
            }
            return Err(SessionError::Format(
                "unconfirmed peer input in restored session".into(),
            ));
        }
        if confirmed {
            return Ok(PromptAdmission::Reconciled);
        }
        let tail = restored
            .messages
            .iter()
            .rev()
            .map(|message| (message.history.as_ref().map(|h| h.id.as_str()), message));
        ConversationMessage::pending_peer_admission(tail, &self.messages, receipt, text)
            .map_err(|error| SessionError::Format(error.into()))
    }
}
