//! One mapping from engine lifecycle to managed-service lifecycle for both
//! the in-process host and the native terminal's process control adapter.

use engine_core::engine_events::InputReason;
use engine_core::EngineState;
use runtime::spawn_task::AgentState;

pub(crate) fn managed_state(state: EngineState) -> (AgentState, Option<String>) {
    match state {
        EngineState::Idle => (AgentState::Ready, None),
        EngineState::Running => (AgentState::Busy, None),
        EngineState::AwaitingInput(reason) => (
            AgentState::AwaitingInput,
            Some(match reason {
                InputReason::Permission => "permission".into(),
                InputReason::Question => "question".into(),
            }),
        ),
    }
}
