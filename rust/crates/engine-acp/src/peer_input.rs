//! Connection-level ACP peer input negotiation and mailbox selection.

use crate::peer_offer::{LegacyEntry, PeerOfferError};
use agent_client_protocol::Error;
use serde::Serialize;
use std::collections::BTreeSet;

/// ACP metadata key for client-owned peer input.
pub const PEER_INPUT_META_KEY: &str = "peerInput";

/// The connection's negotiated peer input protocol, its optional v3 sender set,
/// and for v3 how an offer's `maxBytes` counts its text.
#[derive(Default, PartialEq, Eq, Serialize)]
pub(crate) struct PeerInput {
    pub(crate) version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<BTreeSet<String>>,
    #[serde(rename = "textBytes", skip_serializing_if = "Option::is_none")]
    text_bytes: Option<&'static str>,
}

impl PeerInput {
    pub(crate) fn negotiate(
        meta: Option<&agent_client_protocol_schema::Meta>,
    ) -> Result<Self, Error> {
        let fields = meta
            .and_then(|m| m.get("sudocode"))
            .and_then(|m| m.get(PEER_INPUT_META_KEY));
        let version = fields
            .and_then(|m| m.get("version"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            .min(PEER_INPUT_OFFERS);
        let peers = fields
            .and_then(|m| m.get("peers"))
            .map(|value| {
                let peers: BTreeSet<String> =
                    serde_json::from_value(value.clone()).map_err(|_| Error::invalid_params())?;
                if version != PEER_INPUT_OFFERS
                    || peers.iter().any(|p| p.is_empty() || p.contains('\0'))
                {
                    return Err(Error::invalid_params());
                }
                Ok(peers)
            })
            .transpose()?;
        let text_bytes = (version == PEER_INPUT_OFFERS).then_some(crate::peer_offer::TEXT_BYTES);
        Ok(Self {
            version,
            peers,
            text_bytes,
        })
    }

    fn admits(&self, peer: &str) -> bool {
        self.peers
            .as_ref()
            .is_none_or(|allowed| allowed.contains(peer))
    }

    pub(crate) fn check_legacy(
        &self,
        entries: &[LegacyEntry],
        session: &str,
    ) -> Result<(), PeerOfferError> {
        if self.peers.is_none() {
            return Ok(());
        }
        for entry in entries {
            let sender = entry
                .message
                .pointer("/sudocode/a2a/from")
                .and_then(serde_json::Value::as_str);
            if entry
                .message
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                != Some(session)
                || !sender.is_some_and(|name| self.admits(name))
            {
                return Err(PeerOfferError::BindingMismatch);
            }
        }
        Ok(())
    }

    pub(crate) fn visit_unread(
        &self,
        mailbox: &runtime::mailbox::Mailbox,
        mut visit: impl FnMut(String, u64, &[runtime::mailbox::MailboxFrame]),
    ) -> Result<(), String> {
        if self.peers.as_ref().is_some_and(BTreeSet::is_empty) {
            return Ok(());
        }
        for peer in mailbox
            .list_conversations()?
            .into_iter()
            .filter(|p| self.admits(p))
        {
            let unread = mailbox.unread_frames(&peer)?;
            let frames = unread.frames();
            // Registers only commit contiguous prefixes. Preserve a frame whose sender
            // disagrees with its conversation, and everything after it, for the owner.
            let end = if self.peers.is_some() {
                frames
                    .iter()
                    .position(|frame| frame.records().iter().any(|r| r.envelope().from != peer))
                    .unwrap_or(frames.len())
            } else {
                frames.len()
            };
            visit(peer, unread.start(), &frames[..end]);
        }
        Ok(())
    }
}

/// The `peerInput` version whose client reads offers.
pub(crate) const PEER_INPUT_OFFERS: u64 = 3;
