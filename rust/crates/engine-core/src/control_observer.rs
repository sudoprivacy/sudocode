//! Optional observation of the existing pump. The primary renderer keeps its
//! direct receiver. Output is copied only while a second frontend subscribes.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::EngineEvent;

#[derive(Default)]
pub(crate) struct ControlObserver {
    active: AtomicBool,
    output: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    attached: bool,
    closed: bool,
    listener: Option<Listener>,
    // A read-only projection of unresolved interaction events. Answers still
    // belong exclusively to the engine request table. No transcript replay.
    interactions: BTreeMap<crate::RequestId, EngineEvent>,
}

struct Listener {
    events: mpsc::Sender<EngineEvent>,
    stopped: mpsc::Sender<()>,
}

impl ControlObserver {
    pub(crate) fn attach(
        &self,
    ) -> Result<(mpsc::Receiver<EngineEvent>, mpsc::Receiver<()>), String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return Err("engine session has already closed".into());
        }
        if state.attached {
            return Err("engine session already has a management observer".into());
        }
        let (events, receiver) = mpsc::channel();
        let (stopped, completion) = mpsc::channel();
        state.attached = true;
        state.listener = Some(Listener { events, stopped });
        self.active.store(true, Ordering::Release);
        Ok((receiver, completion))
    }

    pub(crate) fn observe_output(&self, enabled: bool) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previously = self.output.swap(enabled, Ordering::AcqRel);
        if enabled && !previously {
            // Share the event publication lock: attach cannot miss a request
            // between this snapshot and subsequent live events.
            if let Some(listener) = &state.listener {
                for event in state.interactions.values() {
                    let _ = listener.events.send(event.clone());
                }
            }
        }
    }

    /// No lock or output clone when no management observer is attached.
    #[inline]
    pub(crate) fn send(&self, event: &EngineEvent) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let interaction = matches!(
            event,
            EngineEvent::PermissionRequest { .. }
                | EngineEvent::QuestionRequest { .. }
                | EngineEvent::InteractionResolved { .. }
        );
        if !interaction
            && !matches!(
                event,
                EngineEvent::State(_)
                    | EngineEvent::CommandResult { .. }
                    | EngineEvent::SessionChanged { .. }
            )
            && !self.output.load(Ordering::Acquire)
        {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match event {
            EngineEvent::PermissionRequest { id, .. } | EngineEvent::QuestionRequest { id, .. } => {
                state.interactions.insert(*id, event.clone());
            }
            EngineEvent::InteractionResolved { id } => {
                state.interactions.remove(id);
            }
            _ => {}
        }
        if interaction && !self.output.load(Ordering::Acquire) {
            return;
        }
        if state
            .listener
            .as_ref()
            .is_some_and(|listener| listener.events.send(event.clone()).is_err())
        {
            state.listener = None;
            self.active.store(false, Ordering::Release);
        }
    }
}

/// Close the observer even if the engine panics; a successful teardown receipt
/// is emitted only on an ordinary return, matching `EngineHandle::shutdown`.
pub(crate) struct RunningControl(pub(crate) Arc<ControlObserver>);

impl Drop for RunningControl {
    fn drop(&mut self) {
        let mut state = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        state.interactions.clear();
        self.0.active.store(false, Ordering::Release);
        if let Some(listener) = state.listener.take() {
            if !std::thread::panicking() {
                let _ = listener.stopped.send(());
            }
        }
    }
}
