//! Connection-level ACP peer input negotiation and mailbox selection.

use crate::peer_offer::{LegacyEntry, PeerOfferError, ACK_ENCODING_VERSION};
use agent_client_protocol::Error;
use serde::Serialize;
use std::collections::BTreeSet;

/// ACP metadata key for client-owned peer input.
pub const PEER_INPUT_META_KEY: &str = "peerInput";

#[derive(Default)]
pub(crate) struct PeerScan {
    pub(crate) contacts: Vec<String>,
    pub(crate) idle: Vec<String>,
}

/// The connection's peer input protocol, optional sender set and v3 offer contract.
#[derive(Default, PartialEq, Eq, Serialize)]
pub(crate) struct PeerInput {
    pub(crate) version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    peers: Option<BTreeSet<String>>,
    #[serde(rename = "textBytes", skip_serializing_if = "Option::is_none")]
    text_bytes: Option<&'static str>,
    #[serde(rename = "ackEncoding", skip_serializing_if = "Option::is_none")]
    ack_encoding: Option<&'static str>,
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
        // Older v3 clients understand offers but cannot distinguish a change
        // in receipt identity from a new delivery. Refuse before session/load.
        let offers = version == PEER_INPUT_OFFERS;
        if offers
            && fields
                .and_then(|m| m.get("ackEncoding"))
                .and_then(serde_json::Value::as_str)
                != Some(ACK_ENCODING_VERSION)
        {
            return Err(Error::new(
                -32602,
                format!(
                    "Client-owned peer input requires {ACK_ENCODING_VERSION}. Update scode and its bridge together, then resume the original session."
                ),
            ));
        }
        Ok(Self {
            version,
            peers,
            text_bytes: offers.then_some(crate::peer_offer::TEXT_BYTES),
            ack_encoding: offers.then_some(ACK_ENCODING_VERSION),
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

    pub(crate) fn send_only(&self) -> bool {
        self.peers.as_ref().is_some_and(BTreeSet::is_empty)
    }

    pub(crate) fn visit_unread(
        &self,
        receiver: Option<&runtime::mailbox::MailboxReceiver>,
        mut visit: impl FnMut(String, u64, &[runtime::mailbox::MailboxFrame], bool),
    ) -> Result<PeerScan, String> {
        if self.send_only() {
            return Ok(PeerScan::default());
        }
        let receiver = receiver.ok_or("no active mailbox receiver")?;
        let verified = receiver.authenticates_senders();
        // Compare the complete visible directory on rearm, but only watch
        // streams the negotiated route admits and actually found empty.
        let contacts = receiver.list_conversations()?;
        let mut idle = Vec::new();
        for peer in contacts.iter().filter(|p| self.admits(p)) {
            let Some(unread) = receiver.inspect_unread(peer)? else {
                continue;
            };
            let frames = unread.frames();
            if frames.is_empty() {
                idle.push(peer.clone());
            }
            // Registers only commit contiguous prefixes. Preserve a frame whose sender
            // disagrees with its conversation, and everything after it, for the owner.
            let end = if self.peers.is_some() {
                frames
                    .iter()
                    .position(|frame| frame.records().iter().any(|r| r.envelope().from != *peer))
                    .unwrap_or(frames.len())
            } else {
                frames.len()
            };
            visit(peer.clone(), unread.start(), &frames[..end], verified);
        }
        Ok(PeerScan { contacts, idle })
    }
}

/// The `peerInput` version whose client reads offers.
pub(crate) const PEER_INPUT_OFFERS: u64 = 3;
