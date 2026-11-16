//! Host lifecycle changes use the same event route as the turn pump.

use crate::subagent_completion::EventSink;
use crate::EngineEvent;

/// Installed during engine composition. It holds a weak route, so retaining a
/// host lifecycle handle cannot keep a closed engine's event receiver alive.
#[derive(Clone)]
pub struct LifecycleEvents(pub(crate) std::sync::Weak<EventSink>);

impl LifecycleEvents {
    /// Publish only after a replacement transcript has been installed.
    pub fn session_changed(&self, session_id: String) {
        if let Some(sink) = self.0.upgrade() {
            let _ = sink.send(EngineEvent::SessionChanged { session_id });
        }
    }
}
