//! Native input adapter; scheduling policy belongs to the shared engine.

pub use engine_core::input_queue::*;

use engine_core::engine_events::{
    InputAck, InputAction, InputAdmission, InputDelivery, InputSource, TurnInput,
};
use engine_core::{CommandRequests, EngineCommand};
use std::sync::mpsc;
use std::time::Duration;

/// Terminal input adapter. Scheduling and receipts belong to the engine;
/// this handle only translates UI actions over its command/event seam.
#[derive(Clone)]
pub struct InputClient {
    pub requests: CommandRequests,
    pub commands: mpsc::Sender<EngineCommand>,
}

impl InputClient {
    pub fn action(&self, action: InputAction) -> Result<serde_json::Value, String> {
        self.requests
            .begin(|id| {
                self.commands
                    .send(EngineCommand::Input { id, action })
                    .map_err(|error| error.to_string())
            })?
            .wait(Some(Duration::from_secs(30)))
    }

    pub fn submit(
        &self,
        text: String,
        display: String,
        pasted: Vec<std::ops::Range<usize>>,
        source: InputSource,
        delivery: InputDelivery,
    ) -> Result<InputAdmission, String> {
        let client_id = format!("terminal:{}", self.requests.next_id());
        let value = self.action(InputAction::Submit {
            client_id,
            ack: match source {
                InputSource::Peer | InputSource::Scheduled => InputAck::TurnEnd,
                _ => InputAck::Commit,
            },
            draft: (source == InputSource::Human).then(|| serde_json::json!({"text": text})),
            input: TurnInput {
                id: 0,
                text,
                display,
                pasted,
                source,
                attachments: Vec::new(),
                room: None,
            },
            delivery,
            context: None,
        })?;
        InputAdmission::from_receipt(&value)
            .ok_or_else(|| "Engine returned no input receipt".into())
    }

    pub fn queue_command(
        &self,
        command: engine_core::engine_events::QueuedCommand,
        delivery: InputDelivery,
    ) -> Result<(), String> {
        self.action(InputAction::QueueCommand {
            client_id: format!("terminal:{}", self.requests.next_id()),
            command,
            delivery,
        })
        .map(|_| ())
    }

    pub fn recall(&self) -> Option<String> {
        let receipt = self.action(InputAction::RecallText).ok()?;
        let texts: Vec<_> = receipt["recalled"]
            .as_array()?
            .iter()
            .filter_map(|item| {
                item["draft"]["text"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| {
                        let content = item["content"].as_array()?;
                        // An ACP image cannot be represented by a terminal text draft.
                        // The engine leaves those inputs queued (RecallText).
                        Some(
                            content
                                .iter()
                                .filter_map(|block| block["text"].as_str())
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )
                    })
            })
            .collect();
        (!texts.is_empty()).then(|| texts.join("\n"))
    }
}
