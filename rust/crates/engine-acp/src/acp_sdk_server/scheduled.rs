//! Session-bound scheduling. A registered host only supplies an authenticated
//! binding and wakeups. It cannot select a different mailbox, cwd or permissions.
use super::{
    collect_prompt_events, AcpError, Arc, Client, ConnectionTo, Delivery, Error, PromptEventResult,
    PromptRequest, PromptTarget, SessionEngine, SharedSessionRegistry, StopReason,
};
use engine_core::engine_events::{InputAction, InputSource, TurnInput};
use engine_core::EngineDelegate;
use runtime::cron_registry::CronEntry;
use runtime::session_cron::{BindingId, Failure, Operation, Outcome, SessionCron, View};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) const METHOD: &str = "_sudocode/session/cron";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Request {
    session_id: String,
    binding_id: BindingId,
    journal_id: Option<BindingId>,
    operation: Operation,
    #[serde(rename = "_meta", default)]
    _meta: Option<serde::de::IgnoredAny>,
}

#[derive(Clone)]
struct Bound {
    binding: BindingId,
    store: SessionCron,
}

impl Bound {
    async fn open(
        engine: &Arc<SessionEngine>,
        binding: BindingId,
        journal: Option<BindingId>,
    ) -> Result<Self, String> {
        let engine = Arc::clone(engine);
        let store = tokio::task::spawn_blocking(move || engine.cron_store())
            .await
            .map_err(|e| e.to_string())??;
        Ok(Self {
            binding,
            store: store.with_journal(journal),
        })
    }

    async fn apply(&self, action: Operation) -> Result<Outcome, Failure> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.store.apply(this.binding, action))
            .await
            .map_err(|e| e.to_string())?
    }

    async fn finish(self, job: CronEntry, status: &'static str) -> Result<View, Failure> {
        tokio::task::spawn_blocking(move || self.store.finish(self.binding, &job, status))
            .await
            .map_err(|e| e.to_string())?
    }
}

fn status(progress: &PromptEventResult) -> &'static str {
    match progress.result {
        Ok((StopReason::EndTurn, _)) => "ok",
        Ok((StopReason::Cancelled, _)) => "cancelled",
        _ => "error",
    }
}

async fn submit(
    driver: &Arc<Delivery>,
    cx: &ConnectionTo<Client>,
    job: &CronEntry,
) -> Result<u64, String> {
    let action = InputAction::Submit {
        ack: engine_core::engine_events::InputAck::Commit,
        client_id: job.last_fire_id.clone().ok_or("missing claim")?,
        input: TurnInput {
            id: 0,
            text: job.prompt.clone(),
            display: job.prompt.clone(),
            source: InputSource::Scheduled,
            pasted: Vec::new(),
            attachments: Vec::new(),
        },
        delivery: job.delivery,
        draft: None,
        context: None,
    };
    driver.input(action, cx.clone()).await?["id"]
        .as_u64()
        .ok_or_else(|| "missing input receipt".into())
}

pub(super) async fn serve(
    registry: SharedSessionRegistry,
    cx: ConnectionTo<Client>,
    params: Value,
) -> Result<Value, Error> {
    let req: Request = serde_json::from_value(params).map_err(|_| Error::invalid_params())?;
    let sid = req.session_id;
    let _lane = registry
        .try_enter_lane(&sid)
        .ok_or_else(|| Error::invalid_params().data("Unknown or busy session"))?;
    let engine = registry.engine(&sid).ok_or_else(Error::invalid_params)?;
    let driver = registry.driver(&sid).ok_or_else(Error::invalid_params)?;
    let exec = matches!(req.operation, Operation::Trigger { .. } | Operation::Tick);
    if exec && engine.tool_control().1 {
        return Err(Error::invalid_request());
    }
    let bound = Bound::open(&engine, req.binding_id, req.journal_id)
        .await
        .map_err(|_| Error::internal_error())?;
    if matches!(req.operation, Operation::Provision) {
        if req.journal_id.is_some() {
            return Err(Error::invalid_params());
        }
        let journal = tokio::task::spawn_blocking(move || bound.store.provision(bound.binding))
            .await
            .map_err(|_| Error::internal_error())?
            .map_err(|_| Error::internal_error())?;
        return Ok(json!({"sessionId":sid,"bindingId":req.binding_id,"journalId":journal}));
    }
    let Outcome {
        mut view,
        claimed,
        created_cron_id,
    } = bound.apply(req.operation).await.map_err(|e| match e {
        Failure::Invalid(message) => Error::invalid_params().data(message),
        Failure::Storage(_) => Error::internal_error(),
    })?;
    let mut run = Value::Null;
    if let Some(job) = claimed {
        let mut result = "missed";
        if job.last_status.as_deref() != Some("missed") {
            // A scheduled turn has no interactive owner to approve a Vault operation.
            let (_listener, mut events) = driver.listen(cx.clone(), false);
            result = if submit(&driver, &cx, &job).await.is_ok() {
                let progress = collect_prompt_events(
                    &mut events,
                    &engine,
                    PromptTarget::Conversation,
                    &driver,
                    &cx,
                    &sid,
                    &mut None,
                )
                .await;
                status(&progress)
            } else {
                "error"
            };
            view = bound
                .finish(job.clone(), result)
                .await
                .map_err(|_| Error::internal_error())?;
        }
        run = json!({"id":job.last_fire_id,"cron_id":job.cron_id,"status":result,"prompt":job.prompt});
    }
    let mut response =
        json!({"sessionId":sid,"bindingId":req.binding_id,"snapshot":view,"run":run});
    if let Some(id) = created_cron_id {
        response["createdCronId"] = Value::String(id);
    }
    Ok(response)
}

/// Only a foreground prompt with a live host binding may receive an inline
/// steer. Queue deliveries wait for a separate wake after the lease is free.
pub(super) struct Watch {
    bound: Bound,
    deadlines: Vec<(tokio::time::Instant, String)>,
    fired: Vec<(CronEntry, Option<u64>)>,
}

pub(super) async fn deadline(watch: Option<&Watch>) {
    match watch.and_then(|w| w.deadlines.last().map(|(at, _)| *at)) {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl Watch {
    pub(super) async fn open(
        engine: &Arc<SessionEngine>,
        req: &PromptRequest,
    ) -> Result<Option<Self>, AcpError> {
        let Some(id) = req
            .meta
            .as_ref()
            .and_then(|m| m.get("sudocode")?.get("cronBindingId")?.as_str())
        else {
            return Ok(None);
        };
        let binding = id
            .parse()
            .map_err(|_| AcpError::invalid_params("invalid cron binding"))?;
        let journal = req
            .meta
            .as_ref()
            .and_then(|m| m.get("sudocode")?.get("cronJournalId"))
            .map(|value| serde_json::from_value(value.clone()))
            .transpose()
            .map_err(|_| AcpError::invalid_params("invalid cron journal"))?;
        let bound = Bound::open(engine, binding, journal)
            .await
            .map_err(AcpError::internal)?;
        let view = bound
            .apply(Operation::List)
            .await
            .map_err(|_| AcpError::internal("schedule storage unavailable"))?
            .view;
        // Offer each task at most once per foreground turn. This bounds
        // steering even if the requested interval is shorter than a turn.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let start = tokio::time::Instant::now();
        let mut deadlines: Vec<_> = view
            .crons
            .into_iter()
            .filter(|job| job.enabled && job.delivery.is_steer())
            .filter_map(|job| {
                let delay = std::time::Duration::from_secs(job.next_run_at?).saturating_sub(now);
                Some((start.checked_add(delay)?, job.cron_id))
            })
            .collect();
        deadlines.sort_unstable_by(|a, b| b.cmp(a));
        Ok((!deadlines.is_empty()).then_some(Self {
            bound,
            deadlines,
            fired: Vec::new(),
        }))
    }

    pub(super) async fn deliver(&mut self, driver: &Arc<Delivery>, cx: &ConnectionTo<Client>) {
        let Some((_, cron_id)) = self.deadlines.pop() else {
            return;
        };
        let Ok(Outcome {
            claimed: Some(job), ..
        }) = self.bound.apply(Operation::SteerDue { cron_id }).await
        else {
            return;
        };
        if job.last_status.as_deref() == Some("missed") {
            return;
        }
        match submit(driver, cx, &job).await {
            Ok(id) => self.fired.push((job, Some(id))),
            Err(_) => {
                let _ = self.bound.clone().finish(job, "error").await;
            }
        }
    }
    pub(super) fn committed(&mut self, id: u64) {
        for (_, pending) in &mut self.fired {
            if *pending == Some(id) {
                *pending = None;
            }
        }
    }
    fn pending(&self) -> bool {
        self.fired.iter().any(|(_, pending)| pending.is_some())
    }
    pub(super) async fn finish(
        self,
        progress: &mut PromptEventResult,
        events: &mut tokio::sync::mpsc::UnboundedReceiver<super::EngineEvent>,
        engine: &SessionEngine,
        driver: &Arc<Delivery>,
        cx: &ConnectionTo<Client>,
        sid: &str,
    ) -> Result<(), AcpError> {
        // A steer that missed the final safe point belongs to the next turn.
        // Keep the connection and its review policy alive until it drains.
        if self.pending() && matches!(progress.result, Ok((StopReason::EndTurn, _))) {
            let next = collect_prompt_events(
                events,
                engine,
                PromptTarget::Conversation,
                driver,
                cx,
                sid,
                &mut None,
            )
            .await;
            progress.assistant_text.push_str(&next.assistant_text);
            progress.result = next.result;
            progress.context = next.context;
            progress.segments.extend(next.segments);
        }
        for (job, _) in self.fired {
            self.bound
                .clone()
                .finish(job, status(progress))
                .await
                .map_err(|_| AcpError::internal("schedule completion unavailable"))?;
        }
        Ok(())
    }
}
