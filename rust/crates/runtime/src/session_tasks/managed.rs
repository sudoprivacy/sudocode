//! A host-bound dispatch lives in the same snapshot and under the same writer
//! barrier as its goal. A torn host connection is never an instruction to
//! retry a prompt. Only the host that durably recorded its result may ack it.
use super::{
    Command, ExecutionOwner, ExecutionOwnerState, State, Status, TaskSpec, TaskStore, TurnSummary,
};
use crate::experiments::{is_enabled, Experiment};
use crate::session_snapshot::MAX_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Mutex;
use uuid::Uuid;

pub(super) const REQUIRED: &str = "host-managed goal authorization required";
const CONFLICT: &str = "host-managed goal operation conflicts with stored state";
const LOST: &str = "host-managed goal storage changed or missing";
const INVALID: &str = "invalid host-managed goal request";
// Reserve space for cancellation, final usage, a cold takeover and an ack.
// An ack holds one bounded dispatch plus its IDs and operation digest. Even
// with every 128-byte ID JSON-escaped twice, this fits in 4 KiB.
// We never drop operation identities to make room for another dispatch.
const WORK_LIMIT: usize = MAX_BYTES - 16 * 1024;
const RECOVERY_LIMIT: usize = MAX_BYTES - 4 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    tenant_id: String,
    user_id: String,
    session_instance_id: String,
    #[serde(rename = "binding_id")]
    id: String,
    storage_id: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Execution {
    dispatch_id: String,
    run_id: String,
    prompt_seq: u64,
    grant_id: String,
    writer_epoch: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    binding: Binding,
    writer_epoch: u64,
    expected_native_revision: u64,
    execution: Execution,
    not_after_ms: i64,
    prompt_sha256: String,
    goal_id: Uuid,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Action {
    Bind,
    Replace,
    Pause,
    Resume,
    ResolveProposal,
    Achieve,
    Reopen,
    Clear,
    Seal,
    CancelDispatch,
    AckReceipt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    action: Action,
    binding: Binding,
    #[serde(rename = "operation_id")]
    id: String,
    writer_epoch: u64,
    expected_native_revision: u64,
    spec: Option<TaskSpec>,
    accept: Option<bool>,
    proposal_id: Option<Uuid>,
    execution: Option<Execution>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    binding: Binding,
    operation_id: Option<String>,
    dispatch_id: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Claimed,
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl Phase {
    fn terminal(self) -> bool {
        matches!(self, Self::Cancelled | Self::Completed | Self::Failed)
    }
}

#[derive(Serialize, Deserialize)]
struct Dispatch {
    execution: Execution,
    goal_id: Option<Uuid>,
    before_revision: u64,
    after_revision: Option<u64>,
    prompt_sha256: Option<String>,
    not_after_ms: Option<i64>,
    status: Phase,
    acknowledged: bool,
    attempts: Option<u64>,
    turn_result: Option<Phase>,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    digest: String,
    result: Value,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    checksum: String,
    binding: Binding,
    owner: ExecutionOwner,
    writer_epoch: u64,
    native_revision: u64,
    sealed: bool,
    operations: BTreeMap<String, Receipt>,
    dispatches: BTreeMap<String, Dispatch>,
}

fn enabled() -> Result<(), String> {
    if is_enabled(Experiment::HostManagedGoal) {
        Ok(())
    } else {
        Err(REQUIRED.into())
    }
}

fn id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|b| b.is_ascii_graphic())
}

fn prompt_digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn parse<T: serde::de::DeserializeOwned>(request: &Value) -> Result<T, String> {
    enabled()?;
    if !request
        .as_object()
        .is_some_and(|v| v.values().all(|value| !value.is_null()))
    {
        return Err(INVALID.into());
    }
    serde_json::from_value(request.clone()).map_err(|_| INVALID.to_owned())
}

impl Binding {
    fn valid(&self) -> bool {
        [
            &self.tenant_id,
            &self.user_id,
            &self.session_instance_id,
            &self.id,
            &self.storage_id,
        ]
        .iter()
        .all(|field| id(field))
    }
}

impl Execution {
    fn valid(&self) -> bool {
        id(&self.dispatch_id)
            && id(&self.run_id)
            && id(&self.grant_id)
            && self.prompt_seq > 0
            && self.writer_epoch > 0
    }
}

impl Operation {
    fn receipt_action(&self) -> bool {
        matches!(self.action, Action::CancelDispatch | Action::AckReceipt)
    }

    fn validate(&self) -> Result<(), String> {
        if !self.binding.valid()
            || self.writer_epoch == 0
            || !id(&self.id)
            || self.execution.is_some() != self.receipt_action()
            || self
                .execution
                .as_ref()
                .is_some_and(|e| !e.valid() || e.writer_epoch > self.writer_epoch)
            || self.accept.is_some() != (self.action == Action::ResolveProposal)
            || self.proposal_id.is_some() != self.accept.is_some()
            || (self.action != Action::Bind
                && self.spec.is_some() != (self.action == Action::Replace))
        {
            return Err(INVALID.into());
        }
        Ok(())
    }
}

impl Journal {
    pub(super) fn validate(&self, state: &State) -> Result<(), String> {
        if !self.binding.valid()
            || self.writer_epoch == 0
            || !matches!(self.owner, ExecutionOwner::NativeWriter { .. })
            || self.native_revision == 0
            || state.tasks.plan.is_some()
            || state.claim.is_some()
            || !state.outcomes.is_empty()
            || self.operations.is_empty()
            || self.dispatches.iter().any(|(k, d)| {
                !d.execution.valid()
                    || k != &d.execution.dispatch_id
                    || d.execution.writer_epoch > self.writer_epoch
                    || d.before_revision > self.native_revision
                    || d.after_revision
                        .is_some_and(|r| r > self.native_revision || r < d.before_revision)
                    || d.status.terminal() != d.after_revision.is_some()
                    || d.status.terminal() != d.attempts.is_some()
                    || d.goal_id.is_some() != d.prompt_sha256.is_some()
                    || d.goal_id.is_some() != d.not_after_ms.is_some()
                    || (d.goal_id.is_none()
                        && (d.status != Phase::Cancelled || d.attempts != Some(0)))
                    || (!d.status.terminal() && (d.acknowledged || d.goal_id != state.goal_id()))
            })
            || self
                .dispatches
                .values()
                .filter(|d| !d.status.terminal())
                .count()
                > 1
        {
            return Err(LOST.into());
        }
        Ok(())
    }

    fn advance(&mut self) -> Result<(), String> {
        self.native_revision = self.native_revision.checked_add(1).ok_or(CONFLICT)?;
        Ok(())
    }

    fn check_writer(&self, store: &TaskStore, epoch: u64) -> Result<(), String> {
        if self.writer_epoch != epoch || self.owner != store.writer.execution_owner()? {
            return Err(REQUIRED.into());
        }
        Ok(())
    }

    fn pending(&self) -> Option<&Dispatch> {
        self.dispatches
            .values()
            .filter(|d| !d.acknowledged)
            .min_by_key(|d| d.status.terminal())
    }

    fn recovery_dispatch(&self, action: Action) -> Option<&Dispatch> {
        if action != Action::Bind {
            return None;
        }
        self.pending().filter(|d| d.status.terminal())
    }

    fn view(&self, state: &State, dispatch: Option<&Dispatch>) -> Value {
        json!({"native_revision": self.native_revision, "writer_epoch": self.writer_epoch,
            "sealed": self.sealed, "goal": state.tasks.goal, "task": state.tasks.spec(),
            "proposal_id":state.tasks.proposed, "proposed":state.tasks.proposal(), "dispatch":dispatch})
    }

    fn used_prompt(&self, execution: &Execution) -> bool {
        self.dispatches.values().any(|d| {
            d.execution.run_id == execution.run_id && d.execution.prompt_seq == execution.prompt_seq
        })
    }

    // Retried controls with new operation IDs cannot spend the bytes
    // reserved for stopping, finalizing and acknowledging the current turn.
    fn control_limit(&self, op: &Operation) -> usize {
        if self.recovery_dispatch(op.action).is_some() {
            return RECOVERY_LIMIT;
        }
        match op
            .execution
            .as_ref()
            .and_then(|e| self.dispatches.get(&e.dispatch_id))
        {
            Some(d)
                if op.action == Action::CancelDispatch
                    && matches!(d.status, Phase::Claimed | Phase::Running) =>
            {
                MAX_BYTES
            }
            Some(d) if op.action == Action::AckReceipt && !d.acknowledged => MAX_BYTES,
            _ => WORK_LIMIT,
        }
    }

    fn control_dispatch(&mut self, e: &Execution, action: Action) -> Result<Value, String> {
        // This identity belongs to the original execution, not to the
        // current writer who may be reconciling an earlier lost connection.
        if let Some(d) = self.dispatches.get_mut(&e.dispatch_id) {
            if d.execution != *e {
                return Err(CONFLICT.into());
            }
            if action == Action::AckReceipt {
                if !d.status.terminal() {
                    return Err(CONFLICT.into());
                }
                d.acknowledged = true;
            } else if !d.status.terminal() {
                d.status = Phase::Cancelling;
            }
            return Ok(json!(d));
        }
        if action != Action::CancelDispatch || self.sealed || self.used_prompt(e) {
            return Err(CONFLICT.into());
        }
        // Cancellation won the race. This dispatch can never be claimed,
        // including after a restart or a change of the goal's content.
        let d = Dispatch {
            execution: e.clone(),
            goal_id: None,
            before_revision: self.native_revision,
            after_revision: Some(self.native_revision),
            prompt_sha256: None,
            not_after_ms: None,
            status: Phase::Cancelled,
            acknowledged: false,
            attempts: Some(0),
            turn_result: None,
        };
        let result = json!(d);
        self.dispatches.insert(e.dispatch_id.clone(), d);
        Ok(result)
    }

    fn operate(
        &mut self,
        state: &mut State,
        store: &TaskStore,
        op: Operation,
    ) -> Result<Value, String> {
        if op.action == Action::Bind && self.native_revision != 0 {
            if op.writer_epoch <= self.writer_epoch
                || op.spec.is_some()
                || store.writer.execution_owner_state(Some(&self.owner))?
                    != ExecutionOwnerState::Retired
            {
                return Err(CONFLICT.into());
            }
            self.owner = store.writer.execution_owner()?;
            self.writer_epoch = op.writer_epoch;
        }
        self.check_writer(store, op.writer_epoch)?;
        if let Some(execution) = &op.execution {
            let dispatch = self.control_dispatch(execution, op.action)?;
            return Ok(
                json!({"native_revision":self.native_revision, "writer_epoch":self.writer_epoch, "dispatch":dispatch}),
            );
        }
        if self.native_revision != op.expected_native_revision
            || self.sealed
            || (op.action != Action::Bind && self.pending().is_some())
        {
            return Err(CONFLICT.into());
        }
        match op.action {
            Action::Bind | Action::Replace => {
                if let Some(spec) = op.spec {
                    state.apply(Command::Clear)?;
                    state.apply(Command::Create(spec))?;
                    state.apply(Command::Set(Status::Paused, None))?;
                }
            }
            Action::Pause => {
                if state
                    .tasks
                    .goal
                    .as_ref()
                    .is_some_and(|g| g.status == Status::Complete)
                {
                    return Err(CONFLICT.into());
                }
                state.apply(Command::Set(Status::Paused, Some("host_paused".into())))?;
            }
            Action::Achieve => state.apply(Command::Set(Status::Complete, None))?,
            Action::Resume | Action::Reopen => {
                let was_complete = state
                    .tasks
                    .goal
                    .as_ref()
                    .is_some_and(|goal| goal.status == Status::Complete);
                if was_complete != (op.action == Action::Reopen) || state.tasks.proposed.is_some() {
                    return Err(CONFLICT.into());
                }
                // Resume never enqueues a prompt. Only a claim can activate it.
                state.apply(Command::Set(Status::Paused, None))?;
            }
            Action::ResolveProposal => {
                if state.tasks.proposed != op.proposal_id {
                    return Err(CONFLICT.into());
                }
                state.apply(if op.accept == Some(true) {
                    Command::Accept
                } else {
                    Command::Reject
                })?;
                state.apply(Command::Set(Status::Paused, None))?;
            }
            Action::Clear => state.apply(Command::Clear)?,
            Action::Seal => self.sealed = true,
            Action::CancelDispatch | Action::AckReceipt => return Err(INVALID.into()),
        }
        self.advance()?;
        if let Some(dispatch) = self.recovery_dispatch(op.action) {
            // Repeating the entire task or a long model reason here could
            // make recovery impossible before the new writer can acknowledge.
            // A replay must identify the same result, even after later edits.
            let goal =
                state.tasks.goal.as_ref().map(
                    |g| json!({"id":g.id, "status":g.status, "task_spec_ref":g.task_spec_ref}),
                );
            return Ok(
                json!({"recovery_only":true, "native_revision":self.native_revision,
                "writer_epoch":self.writer_epoch, "sealed":self.sealed, "goal":goal,
                "proposal_id":state.tasks.proposed, "proposed":state.tasks.proposed,
                "dispatch":dispatch}),
            );
        }
        Ok(self.view(state, self.pending()))
    }
}

impl State {
    // The in-memory cursor fences changes while a writer is live. Check the
    // entire persisted snapshot once on cold open as well, including the
    // objective, progress and receipts. A valid older snapshot still needs
    // the host's independent revision and outstanding dispatch checks.
    fn refresh_managed_checksum(&mut self) -> Result<bool, String> {
        let previous = std::mem::take(&mut self.managed.as_mut().ok_or(LOST)?.checksum);
        let mut hash = Sha256::new();
        serde_json::to_writer(&mut hash, &*self).map_err(|_| LOST)?;
        let checksum = &mut self.managed.as_mut().ok_or(LOST)?.checksum;
        *checksum = format!("{:x}", hash.finalize());
        Ok(previous == *checksum)
    }
}

impl TaskStore {
    /// Only the server's session/new path may open absent storage. A fresh
    /// client connection to a previous transcript is always a reload.
    pub fn open_managed(&self, fresh_session: bool) -> Result<(), String> {
        enabled()?;
        let guard = self.writer.write()?;
        if !matches!(
            self.writer.execution_owner()?,
            ExecutionOwner::NativeWriter { .. }
        ) {
            return Err(REQUIRED.into());
        }
        let (bytes, _) = self.reader.storage.read(&guard)?;
        if fresh_session {
            if bytes.is_some() {
                return Err(CONFLICT.into());
            }
        } else {
            let mut state = State::decode(bytes.as_deref(), &self.reader.sid).map_err(|_| LOST)?;
            if !state.refresh_managed_checksum()? {
                return Err(LOST.into());
            }
        }
        self.writer
            .managed_goal
            .set(Mutex::new(bytes.map(|data| Sha256::digest(data).into())))
            .map_err(|_| CONFLICT.to_owned())
    }

    // Serializing changes is insufficient: compare with this writer's last
    // *observed* snapshot as well. A missing or rolled-back receipt cannot
    // silently turn a previously consumed dispatch into another reservation.
    fn managed_edit<T>(
        &self,
        f: impl FnOnce(&mut State) -> Result<(T, usize), String>,
    ) -> Result<(T, State), String> {
        enabled()?;
        let guard = self.writer.write()?;
        let mut cursor = self
            .writer
            .managed_goal
            .get()
            .ok_or(REQUIRED)?
            .lock()
            .map_err(|_| LOST)?;
        let (bytes, version) = self.reader.storage.read(&guard)?;
        if *cursor != bytes.as_ref().map(|d| Sha256::digest(d).into()) {
            return Err(LOST.into());
        }
        let mut state = State::decode(bytes.as_deref(), &self.reader.sid).map_err(|_| LOST)?;
        let (value, limit) = f(&mut state)?;
        let journal = state.managed.as_ref().ok_or(REQUIRED)?;
        journal.validate(&state)?;
        state.refresh_managed_checksum()?;
        let updated = self.commit(&state, &guard, &version, bytes.as_deref(), limit)?;
        *cursor = Some(Sha256::digest(updated).into());
        Ok((value, state))
    }

    pub fn managed_goal(&self, request: &Value, fresh_session: bool) -> Result<Value, String> {
        let op: Operation = parse(request)?;
        op.validate()?;
        let mut canonical = request.clone();
        canonical.sort_all_objects();
        let digest = prompt_digest(&canonical.to_string());
        let (reply, _) = self.managed_edit(|state| {
            let mut journal = if let Some(existing) = state.managed.take() {
                if existing.binding != op.binding {
                    return Err(REQUIRED.into());
                }
                existing
            } else {
                if !fresh_session || op.action != Action::Bind || op.expected_native_revision != 0 {
                    return Err(REQUIRED.into());
                }
                state.version = 2;
                Journal {
                    checksum: String::new(),
                    binding: op.binding.clone(),
                    owner: self.writer.execution_owner()?,
                    writer_epoch: op.writer_epoch,
                    native_revision: 0,
                    sealed: false,
                    operations: BTreeMap::new(),
                    dispatches: BTreeMap::new(),
                }
            };
            let limit = journal.control_limit(&op);
            // Check replay before the current revision: a successful operation
            // may already have changed the revision, writer or goal.
            let result = if let Some(receipt) = journal.operations.get(&op.id) {
                if digest != receipt.digest {
                    return Err(CONFLICT.into());
                }
                receipt.result.clone()
            } else {
                let key = op.id.clone();
                let mut result = journal.operate(state, self, op)?;
                result["operation_id"] = json!(key);
                // Receipt values are the only free-form maps in the snapshot.
                // Persist one order regardless of serde_json feature selection.
                result.sort_all_objects();
                journal.operations.insert(
                    key,
                    Receipt {
                        digest,
                        result: result.clone(),
                    },
                );
                result
            };
            state.managed = Some(journal);
            Ok((result, limit))
        })?;
        Ok(reply)
    }

    /// Observation is allowed before writer hand-off, but never calls
    /// `change()`, restores an input or advances a claim.
    pub fn managed_snapshot(&self, query: &Value) -> Result<Value, String> {
        let q: Query = parse(query)?;
        let guard = self.writer.write()?;
        let cursor = self
            .writer
            .managed_goal
            .get()
            .ok_or(REQUIRED)?
            .lock()
            .map_err(|_| LOST)?;
        let (bytes, _) = self.reader.storage.read(&guard)?;
        if *cursor != bytes.as_ref().map(|b| Sha256::digest(b).into()) {
            return Err(LOST.into());
        }
        let state = State::decode(bytes.as_deref(), &self.reader.sid).map_err(|_| LOST)?;
        let journal = state.managed.as_ref().ok_or(REQUIRED)?;
        if journal.binding != q.binding {
            return Err(REQUIRED.into());
        }
        if let Some(operation) = q.operation_id {
            if !id(&operation) || q.dispatch_id.is_some() {
                return Err(INVALID.into());
            }
            return journal
                .operations
                .get(&operation)
                .map(|r| r.result.clone())
                .ok_or_else(|| CONFLICT.into());
        }
        let dispatch = if let Some(dispatch_id) = q.dispatch_id {
            if !id(&dispatch_id) {
                return Err(INVALID.into());
            }
            Some(journal.dispatches.get(&dispatch_id).ok_or(CONFLICT)?)
        } else {
            journal.pending()
        };
        let mut view = journal.view(&state, dispatch);
        view["todos"] = json!(state.progress.as_ref().map(|p| &p.items));
        Ok(view)
    }

    pub fn claim_managed(&self, request: &Value, prompt: &str) -> Result<(), String> {
        let claim: Claim = parse(request)?;
        if !claim.execution.valid()
            || claim.writer_epoch != claim.execution.writer_epoch
            || prompt.is_empty()
            || prompt_digest(prompt) != claim.prompt_sha256
        {
            return Err(INVALID.into());
        }
        self.managed_edit(|state| {
            let journal = state.managed.as_mut().ok_or(REQUIRED)?;
            journal.check_writer(self, claim.writer_epoch)?;
            if journal.binding != claim.binding
                || claim.not_after_ms <= chrono::Utc::now().timestamp_millis()
            {
                return Err(REQUIRED.into());
            }
            if journal.sealed
                || journal.native_revision != claim.expected_native_revision
                || journal.pending().is_some()
                || state.tasks.proposed.is_some()
                || !state.tasks.goal.as_ref().is_some_and(|g| {
                    g.id == claim.goal_id && g.status == Status::Paused && g.reason.is_none()
                })
                || journal
                    .dispatches
                    .contains_key(&claim.execution.dispatch_id)
                || journal.used_prompt(&claim.execution)
            {
                return Err(CONFLICT.into());
            }
            journal.dispatches.insert(
                claim.execution.dispatch_id.clone(),
                Dispatch {
                    execution: claim.execution,
                    goal_id: Some(claim.goal_id),
                    before_revision: journal.native_revision,
                    after_revision: None,
                    not_after_ms: Some(claim.not_after_ms),
                    prompt_sha256: Some(claim.prompt_sha256),
                    status: Phase::Claimed,
                    acknowledged: false,
                    attempts: None,
                    turn_result: None,
                },
            );
            Ok(((), WORK_LIMIT))
        })?;
        Ok(())
    }

    pub(super) fn start_managed(&self, prompt: &str) -> Result<(State, String), String> {
        let (dispatch, state) = self.managed_edit(|state| {
            let journal = state.managed.as_mut().ok_or(REQUIRED)?;
            journal.check_writer(self, journal.writer_epoch)?;
            let d = journal
                .dispatches
                .values_mut()
                .find(|d| d.status == Phase::Claimed)
                .ok_or(REQUIRED)?;
            if d.execution.writer_epoch != journal.writer_epoch
                || d.prompt_sha256.as_deref() != Some(&prompt_digest(prompt))
                || d.not_after_ms
                    .is_none_or(|deadline| deadline <= chrono::Utc::now().timestamp_millis())
            {
                return Err(REQUIRED.into());
            }
            d.status = Phase::Running;
            state.tasks.apply(Command::Set(Status::Active, None))?;
            Ok((d.execution.dispatch_id.clone(), WORK_LIMIT))
        })?;
        Ok((state, dispatch))
    }

    pub(super) fn managed_turn<T>(
        &self,
        dispatch: &str,
        f: impl FnOnce(&mut State) -> Result<T, String>,
    ) -> Result<T, String> {
        let (result, _) = self.managed_edit(|state| {
            let journal = state.managed.as_ref().ok_or(REQUIRED)?;
            let d = journal.dispatches.get(dispatch).ok_or(REQUIRED)?;
            journal.check_writer(self, d.execution.writer_epoch)?;
            if d.status != Phase::Running || d.turn_result.is_some() {
                return Err(REQUIRED.into());
            }
            Ok((f(state)?, WORK_LIMIT))
        })?;
        Ok(result)
    }

    pub(super) fn finish_managed_turn(
        &self,
        dispatch: &str,
        summary: Option<&TurnSummary>,
        elapsed_ms: u64,
    ) -> Result<(), String> {
        self.managed_edit(|state| {
            let journal = state.managed.as_mut().ok_or(REQUIRED)?;
            journal.check_writer(self, journal.writer_epoch)?;
            let d = journal.dispatches.get_mut(dispatch).ok_or(REQUIRED)?;
            if d.execution.writer_epoch != journal.writer_epoch
                || d.turn_result.is_some()
                || !matches!(d.status, Phase::Running | Phase::Cancelling)
            {
                return Err(CONFLICT.into());
            }
            d.turn_result = Some(match summary {
                None => Phase::Failed,
                Some(s) if s.cancelled => Phase::Cancelled,
                Some(_) => Phase::Completed,
            });
            if let Some(summary) = summary {
                let usage = &mut state.tasks.goal.as_mut().ok_or(LOST)?.usage;
                usage.turns = usage.turns.saturating_add(1);
                usage.tokens = usage
                    .tokens
                    .saturating_add(u64::from(summary.turn_usage.total_tokens()));
                usage.elapsed_ms = usage.elapsed_ms.saturating_add(elapsed_ms);
            }
            Ok(((), MAX_BYTES))
        })?;
        Ok(())
    }

    pub fn finish_managed(
        &self,
        request: &Value,
        outcome: &str,
        attempts: u64,
    ) -> Result<Value, String> {
        let claim: Claim = parse(request)?;
        let result = match outcome {
            "completed" => Phase::Completed,
            "cancelled" => Phase::Cancelled,
            "failed" => Phase::Failed,
            _ => return Err(INVALID.into()),
        };
        let ((), state) = self.managed_edit(|state| {
            let journal = state.managed.as_mut().ok_or(REQUIRED)?;
            journal.check_writer(self, claim.writer_epoch)?;
            let d = journal
                .dispatches
                .get_mut(&claim.execution.dispatch_id)
                .ok_or(CONFLICT)?;
            if journal.binding != claim.binding
                || d.execution != claim.execution
                || claim.writer_epoch != claim.execution.writer_epoch
                || d.goal_id != Some(claim.goal_id)
                || d.prompt_sha256.as_deref() != Some(&claim.prompt_sha256)
                || d.before_revision != claim.expected_native_revision
                || d.not_after_ms != Some(claim.not_after_ms)
            {
                return Err(CONFLICT.into());
            }
            let status = if d.status == Phase::Cancelling {
                Phase::Cancelled
            } else {
                result
            };
            if d.status.terminal() {
                if d.status != status || d.attempts != Some(attempts) {
                    return Err(CONFLICT.into());
                }
                return Ok(((), MAX_BYTES));
            }
            if status != Phase::Completed && state.tasks.proposed.is_some() {
                // A proposal reported before a failed or cancelled operation
                // must not become a candidate for host approval.
                state.tasks.apply(Command::Reject)?;
            }
            if status == Phase::Completed && d.turn_result != Some(Phase::Completed) {
                return Err(CONFLICT.into());
            }
            if state
                .tasks
                .goal
                .as_ref()
                .is_some_and(|goal| goal.status == Status::Active)
                || status != Phase::Completed
            {
                state.tasks.apply(Command::Set(Status::Paused, None))?;
            }
            d.status = status;
            d.attempts = Some(attempts);
            journal.native_revision = journal.native_revision.checked_add(1).ok_or(CONFLICT)?;
            d.after_revision = Some(journal.native_revision);
            Ok(((), MAX_BYTES))
        })?;
        let journal = state.managed.as_ref().ok_or(LOST)?;
        Ok(journal.view(&state, journal.dispatches.get(&claim.execution.dispatch_id)))
    }
}

pub(super) fn model_command(command: Command) -> Result<Command, String> {
    match command {
        Command::Set(Status::Complete, _) => {
            Ok(Command::Set(Status::Paused, Some("awaiting_review".into())))
        }
        Command::Set(Status::Paused, reason) => {
            // The host distinguishes ordinary, quiescent turns from an
            // explicit pause. A model cannot claim the review marker itself.
            if matches!(reason.as_deref(), Some("awaiting_review" | "host_paused")) {
                return Err(INVALID.into());
            }
            Ok(Command::Set(
                Status::Paused,
                Some(reason.unwrap_or_else(|| "model_paused".into())),
            ))
        }
        Command::Set(Status::Blocked, _) | Command::Propose(_) | Command::Get => Ok(command),
        _ => Err(REQUIRED.into()),
    }
}
