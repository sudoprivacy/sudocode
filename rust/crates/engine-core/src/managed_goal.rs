//! A host turn has exactly one durable claim. The dispatch capability lives
//! only on the blocking worker, never in the transcript, queue or runtime config.
use runtime::{
    managed_dispatch::Dispatch, session_tasks::TaskStore, HookAbortSignal, RuntimeError,
};
use serde_json::Value;
use std::sync::Mutex;

use crate::TurnComplete;

pub struct ManagedGoal {
    store: TaskStore,
    fresh: bool,
    // Couple cancellation to this dispatch. An old or repeated cancellation
    // must never abort a later use of the session's shared abort signal.
    active: Mutex<Option<(String, HookAbortSignal)>>,
}

impl ManagedGoal {
    pub fn open(store: TaskStore, fresh: bool) -> Result<Self, String> {
        store.open_managed(fresh)?;
        Ok(Self {
            store,
            fresh,
            active: Mutex::default(),
        })
    }

    pub fn snapshot(&self, query: &Value) -> Result<Value, String> {
        self.store.managed_snapshot(query)
    }

    pub fn control(&self, request: &Value) -> Result<Value, String> {
        let active = self.active.lock().map_err(|_| "goal writer unavailable")?;
        let reply = self.store.managed_goal(request, self.fresh)?;
        if request["action"] == "cancelDispatch" {
            if let Some((id, abort)) = &*active {
                if request["execution"]["dispatch_id"].as_str() == Some(id) {
                    abort.abort();
                }
            }
        }
        Ok(reply)
    }

    pub(crate) fn execute(
        &self,
        mut claim: Value,
        prompt: &str,
        abort: &HookAbortSignal,
        run: impl FnOnce() -> Result<TurnComplete, RuntimeError>,
    ) -> Result<TurnComplete, RuntimeError> {
        let dispatch = Dispatch::new(&claim).map_err(RuntimeError::new)?;
        let id = claim["execution"]["dispatch_id"]
            .as_str()
            .ok_or_else(|| RuntimeError::new("missing goal dispatch"))?
            .to_owned();
        // A transient model relay is scoped to one connection. Only execution
        // identity, approved input and durable predecessor belong in TaskStore.
        if let Some(fields) = claim.as_object_mut() {
            fields.remove("egress_url");
        }
        let active = || {
            self.active
                .lock()
                .map_err(|_| RuntimeError::new("goal writer unavailable"))
        };
        {
            let mut slot = active()?;
            if slot.is_some() || abort.is_aborted() {
                return Err(RuntimeError::new("goal dispatch unavailable"));
            }
            self.store
                .claim_managed(&claim, prompt)
                .map_err(RuntimeError::new)?;
            *slot = Some((id, abort.clone()));
        }
        let mut result = dispatch.scope(run);
        let mut slot = active()?;
        *slot = None;
        if dispatch.unresolved() {
            return Err(RuntimeError::new(
                "host-managed operation outcome unknown, reconcile before retry",
            ));
        }
        if abort.is_aborted() {
            if let Ok(turn) = &mut result {
                turn.cancelled = true;
            }
        }
        let outcome = match &result {
            _ if abort.is_aborted() => "cancelled",
            Ok(turn) if turn.cancelled => "cancelled",
            Ok(_) => "completed",
            Err(_) => "failed",
        };
        // If persistence fails, the outstanding claim remains unresolved.
        // Do not send success or authorize a retry on a partial receipt.
        self.store
            .finish_managed(&claim, outcome, dispatch.attempts())
            .map_err(RuntimeError::new)?;
        result
    }
}
