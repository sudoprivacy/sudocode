//! Correlation for command replies on the existing engine event route.
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::Value;

type Reply = Result<Value, String>;
type Waiters = Mutex<HashMap<u64, mpsc::Sender<Reply>>>;

/// One consumer's reply waiters, with IDs allocated by the shared engine handle.
/// Feed `CommandResult` events into `resolve` and call `close` on event EOF.
/// This starts no thread and transports no commands outside the engine seam.
#[derive(Clone)]
pub struct CommandRequests {
    sequence: Arc<AtomicU64>,
    waiters: Arc<Waiters>,
}

impl CommandRequests {
    pub(crate) fn new(sequence: Arc<AtomicU64>) -> Self {
        Self {
            sequence,
            waiters: Arc::default(),
        }
    }

    /// The same sequence is shared by every consumer of this engine.
    #[must_use]
    pub fn next_id(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed)
    }

    /// Register before sending, so an immediate engine response cannot be lost.
    /// A send failure is a refusal; a missing response after send is unknown.
    pub fn begin(
        &self,
        send: impl FnOnce(u64) -> Result<(), String>,
    ) -> Result<CommandReply, String> {
        let id = self.next_id();
        let (tx, receiver) = mpsc::channel();
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tx);
        let reply = CommandReply {
            id,
            receiver,
            waiters: Arc::downgrade(&self.waiters),
        };
        send(id)?;
        Ok(reply)
    }

    /// Return unclaimed results to the frontend for its asynchronous controls.
    pub fn resolve(&self, id: u64, result: Reply) -> Option<Reply> {
        if let Some(waiter) = self
            .waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id)
        {
            let _ = waiter.send(result);
            None
        } else {
            Some(result)
        }
    }

    pub fn close(&self) {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Fence automatic turns while the host changes idle session configuration.
    /// The engine arbitrates ownership; a renderer's local running flag cannot.
    pub fn lifecycle(
        &self,
        commands: &mpsc::Sender<crate::EngineCommand>,
        allow_inputs: bool,
    ) -> Result<LifecycleGuard, String> {
        self.acquire_lifecycle(commands, allow_inputs, false)
    }

    /// Hold the next turn while a frontend chooses settings during active work.
    /// The holder must observe an idle `InputState` before touching the session.
    pub fn reserve_lifecycle(
        &self,
        commands: &mpsc::Sender<crate::EngineCommand>,
    ) -> Result<LifecycleGuard, String> {
        self.acquire_lifecycle(commands, true, true)
    }

    /// Claim one native command and the engine's fence in a single transition.
    pub fn take_command(
        &self,
        commands: &mpsc::Sender<crate::EngineCommand>,
    ) -> Result<Option<(LifecycleGuard, crate::engine_events::QueuedCommand)>, String> {
        let token = self.next_id();
        let guard = LifecycleGuard {
            commands: commands.clone(),
            token,
        };
        let value = self
            .begin(|id| {
                commands
                    .send(crate::EngineCommand::Input {
                        id,
                        action: crate::engine_events::InputAction::TakeCommand { token },
                    })
                    .map_err(|error| error.to_string())
            })?
            .wait(Some(Duration::from_secs(30)))?;
        match value.get("command") {
            Some(command) => serde_json::from_value(command.clone())
                .map(|command| Some((guard, command)))
                .map_err(|error| error.to_string()),
            None => Ok(None),
        }
    }

    fn acquire_lifecycle(
        &self,
        commands: &mpsc::Sender<crate::EngineCommand>,
        allow_inputs: bool,
        after_turn: bool,
    ) -> Result<LifecycleGuard, String> {
        let token = self.next_id();
        let guard = LifecycleGuard {
            commands: commands.clone(),
            token,
        };
        self.begin(|id| {
            commands
                .send(crate::EngineCommand::Input {
                    id,
                    action: crate::engine_events::InputAction::AcquireLifecycle {
                        token,
                        allow_inputs,
                        after_turn,
                    },
                })
                .map_err(|error| error.to_string())
        })?
        .wait(Some(Duration::from_secs(30)))?;
        Ok(guard)
    }
}

/// Release even if the host operation fails or its caller is cancelled.
pub struct LifecycleGuard {
    commands: mpsc::Sender<crate::EngineCommand>,
    token: u64,
}

impl Drop for LifecycleGuard {
    fn drop(&mut self) {
        let _ = self.commands.send(crate::EngineCommand::Input {
            id: 0,
            action: crate::engine_events::InputAction::ReleaseLifecycle { token: self.token },
        });
    }
}

/// An in-flight command. Dropping it unregisters its waiter, including timeout
/// and caller cancellation. Long-running tools may explicitly wait unbounded.
pub struct CommandReply {
    id: u64,
    receiver: mpsc::Receiver<Reply>,
    waiters: Weak<Waiters>,
}

impl CommandReply {
    pub fn wait(self, timeout: Option<Duration>) -> Reply {
        match timeout {
            Some(timeout) => self
                .receiver
                .recv_timeout(timeout)
                .map_err(|error| error.to_string())?,
            None => self.receiver.recv().map_err(|error| error.to_string())?,
        }
    }
}

impl Drop for CommandReply {
    fn drop(&mut self) {
        if let Some(waiters) = self.waiters.upgrade() {
            waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.id);
        }
    }
}
