//! Test controller for live daemon workflows. Approvals are explicit fixture
//! decisions; production has no automatic approval policy in its transport.

use super::budgets::{LIVE_TIMEOUT, LIVE_TURN_BUDGET};
use a2a::session::{
    SessionCodec, SessionEndpoint, SessionPayload, SessionSide, LIVE_SESSION_PROTOCOL,
};
use a2a::session_live::{DeliveryFrame, ReadSessionResponse};
use nexus_vfs_client::NexusVfsClient;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Find the one admitted native instance, after its actual engine is ready.
#[allow(dead_code, reason = "used by the native CLI and measurement fixtures")]
#[must_use]
pub fn wait_native_session(client: &NexusVfsClient, agent: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let bytes = client
            .call(
                "managed_agent.list_sessions_v1",
                json!({"agent_id":agent}).to_string().as_bytes(),
                "",
            )
            .unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        let sessions = result["sessions"].as_array().unwrap();
        assert!(
            sessions.len() <= 1,
            "one terminal must own one managed instance: {result}"
        );
        if let Some(session) = sessions
            .first()
            .filter(|session| session["state"] == "ready")
        {
            return session.clone();
        }
        assert!(
            Instant::now() < deadline,
            "native host did not become ready: {result}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

pub struct Controller {
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<LiveReads, String>>>,
    client: Arc<NexusVfsClient>,
    pid: Value,
    auth: String,
    requests: Option<mpsc::Sender<ControlRequest>>,
    session_id: String,
    notifications: Mutex<mpsc::Receiver<Value>>,
}

struct ControlRequest {
    message: Value,
    reply: Option<mpsc::SyncSender<Value>>,
}

impl ControlRequest {
    fn new(method: &str, params: Value, reply: Option<mpsc::SyncSender<Value>>) -> Self {
        let mut message = json!({"jsonrpc":"2.0","method":method});
        message["params"] = params;
        Self { message, reply }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Handshake {
    Session,
    Native,
    NativeObserver,
    #[allow(
        dead_code,
        reason = "native dual-input PTYs own their wire interactions"
    )]
    Manual,
}

/// Report actual live calls separately from frames drained out of a batch.
#[derive(Debug, Default)]
pub struct LiveReads {
    pub calls: usize,
    pub receive_only: usize,
    pub empty: usize,
}

/// Shared framed transport for automatic and manually driven ACP frontends.
/// The first committed append anchors this new attachment's reader.
pub struct ControllerTransport {
    client: Arc<NexusVfsClient>,
    endpoint: SessionEndpoint,
    token: String,
    delivery: ControllerDelivery,
    reads: LiveReads,
}

enum ControllerDelivery {
    Mailbox {
        codec: SessionCodec,
        offset: Option<u64>,
    },
    Live {
        pid: String,
        sent: u64,
        received: u64,
        pending: VecDeque<DeliveryFrame>,
    },
}

impl ControllerTransport {
    #[must_use]
    pub fn new(client: &Arc<NexusVfsClient>, started: &Value, auth: &str) -> Self {
        let endpoint: SessionEndpoint =
            serde_json::from_value(started["session_endpoint"].clone()).unwrap();
        endpoint.validate().unwrap();
        let delivery = if endpoint.protocol == LIVE_SESSION_PROTOCOL {
            ControllerDelivery::Live {
                pid: started["session_id"].as_str().unwrap().into(),
                sent: 0,
                received: 0,
                pending: VecDeque::new(),
            }
        } else {
            ControllerDelivery::Mailbox {
                codec: SessionCodec::new(endpoint.clone(), SessionSide::Controller).unwrap(),
                offset: None,
            }
        };
        Self {
            client: Arc::clone(client),
            endpoint,
            token: auth.to_string(),
            delivery,
            reads: LiveReads::default(),
        }
    }

    /// Explicitly abandon expired delivery, then request a separate engine
    /// snapshot. Accepted inputs are never submitted again after this cut.
    #[allow(dead_code, reason = "used by native recovery journeys")]
    pub fn restart_live_delivery(&mut self) -> Result<ReadSessionResponse, String> {
        let ControllerDelivery::Live {
            pid,
            sent,
            received,
            pending,
        } = &mut self.delivery
        else {
            return Err("only live delivery supports a recovery cut".into());
        };
        let batch = read_live_batch(&self.client, &self.endpoint, &self.token, pid, 0, 0)?;
        if batch.closed || batch.retired {
            return Err("cannot recover an ended live attachment".into());
        }
        *received = batch.latest_sequence;
        *sent = batch.accepted_sequence;
        pending.clear();
        Ok(batch)
    }

    pub fn send(&mut self, message: Value) -> Result<(), String> {
        match &mut self.delivery {
            ControllerDelivery::Mailbox { codec, offset } => {
                let bytes = codec.encode(SessionPayload::Rpc { message })?;
                let written = self
                    .client
                    .stream_write(&self.endpoint.transcript, bytes, &self.token)
                    .map_err(|error| error.to_string())?;
                offset.get_or_insert(written);
            }
            ControllerDelivery::Live { pid, sent, .. } => {
                let sequence = *sent + 1;
                let response = self
                    .client
                    .call(
                        "managed_agent.session_submit_v1",
                        &serde_json::to_vec(&a2a::session_live::SubmitSessionRequest {
                            session_id: pid.clone(),
                            channel_id: self.endpoint.channel_id.clone(),
                            sequence,
                            payload: SessionPayload::Rpc { message },
                        })
                        .map_err(|error| error.to_string())?,
                        &self.token,
                    )
                    .map_err(|error| error.to_string())?;
                let accepted: Value =
                    serde_json::from_slice(&response).map_err(|error| error.to_string())?;
                if accepted["accepted_sequence"] != sequence {
                    return Err("live submission returned another sequence".into());
                }
                *sent = sequence;
            }
        }
        Ok(())
    }

    pub fn receive(&mut self) -> Result<Option<SessionPayload>, String> {
        self.receive_live_or_mailbox(false)
    }

    fn receive_live_or_mailbox(
        &mut self,
        receive_only: bool,
    ) -> Result<Option<SessionPayload>, String> {
        if let ControllerDelivery::Live {
            pid,
            received,
            pending,
            ..
        } = &mut self.delivery
        {
            if pending.is_empty() {
                let batch = read_live_batch(
                    &self.client,
                    &self.endpoint,
                    &self.token,
                    pid,
                    *received,
                    // A bidirectional controller must check for local submissions.
                    // Once the last sender is gone, use the live protocol's full
                    // wait. Publication and closure both wake the read immediately.
                    if receive_only { 1_000 } else { 200 },
                )?;
                self.reads.calls += 1;
                self.reads.receive_only += usize::from(receive_only);
                self.reads.empty += usize::from(batch.frames.is_empty());
                if batch.resync_required {
                    return Err(
                        "live ACP replay expired; explicit session recovery is required".into(),
                    );
                }
                pending.extend(batch.frames);
            }
            return pending
                .pop_front()
                .map(|frame| {
                    if frame.sequence != *received + 1 {
                        return Err("live ACP delivery sequence gap".into());
                    }
                    *received = frame.sequence;
                    Ok(frame.payload)
                })
                .transpose();
        }
        let ControllerDelivery::Mailbox { codec, offset } = &mut self.delivery else {
            unreachable!()
        };
        let Some(cursor) = *offset else {
            thread::sleep(Duration::from_millis(20));
            return Ok(None);
        };
        let result = self
            .client
            .stream_read_at(&self.endpoint.transcript, cursor, true, 200, &self.token)
            .map_err(|error| error.to_string())?;
        *offset = Some(result.next_offset);
        if result.data.is_empty() {
            return Ok(None);
        }
        codec.decode(&result.data)
    }
}

fn read_live_batch(
    client: &NexusVfsClient,
    endpoint: &SessionEndpoint,
    token: &str,
    pid: &str,
    after_sequence: u64,
    timeout_ms: u64,
) -> Result<ReadSessionResponse, String> {
    let response = client
        .call(
            "managed_agent.session_read_v1",
            &serde_json::to_vec(&a2a::session_live::ReadSessionRequest {
                session_id: pid.into(),
                channel_id: endpoint.channel_id.clone(),
                after_sequence,
                timeout_ms,
            })
            .map_err(|error| error.to_string())?,
            token,
        )
        .map_err(|error| error.to_string())?;
    serde_json::from_slice(&response).map_err(|error| error.to_string())
}

fn open_session_request(cwd: &str, resume: Option<&str>) -> Value {
    let (method, params) = match resume {
        Some(id) => (
            "session/load",
            json!({"sessionId":id,"cwd":cwd,"mcpServers":[]}),
        ),
        None => ("session/new", json!({"cwd":cwd,"mcpServers":[]})),
    };
    json!({"jsonrpc":"2.0","id":"test-open","method":method,"params":params})
}

fn opened_session_id(
    message: &Value,
    resume: Option<&str>,
    native: bool,
) -> Result<String, String> {
    let id = if native {
        let sessions = message["result"]["sessions"]
            .as_array()
            .ok_or("session/list returned no sessions")?;
        if sessions.len() != 1 {
            return Err("native host must expose exactly one session".into());
        }
        sessions[0]["sessionId"].as_str()
    } else {
        // ACP load returns no ID; the requested durable ID is authoritative.
        resume.or_else(|| message["result"]["sessionId"].as_str())
    };
    id.map(str::to_owned)
        .ok_or_else(|| "session open did not return a sessionId".into())
}

fn permission_reply(message: &Value) -> Result<Value, String> {
    let option = message["params"]["options"]
        .as_array()
        .and_then(|options| options.iter().find(|option| option["kind"] == "allow_once"))
        .ok_or("fixture requires an allow_once choice")?;
    Ok(
        json!({"jsonrpc":"2.0","id":message["id"],"result":{"outcome":{
        "outcome":"selected","optionId":option["optionId"]}}}),
    )
}

struct AutomaticHandshake {
    mode: Handshake,
    cwd: String,
    resume: Option<String>,
    ready: Option<mpsc::SyncSender<String>>,
}

fn run_controller(
    mut transport: ControllerTransport,
    stop: &AtomicBool,
    incoming: &mpsc::Receiver<ControlRequest>,
    notifications: &mpsc::Sender<Value>,
    mut handshake: AutomaticHandshake,
) -> Result<LiveReads, String> {
    if handshake.mode != Handshake::Manual {
        transport.send(json!({"jsonrpc":"2.0","id":"test-init","method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}))?;
    }
    let mut pending = BTreeMap::new();
    let mut next_request = 0u64;
    while !stop.load(Ordering::Acquire) {
        let payload = loop {
            let request = match incoming.try_recv() {
                Ok(request) => request,
                Err(mpsc::TryRecvError::Empty) => break transport.receive()?,
                Err(mpsc::TryRecvError::Disconnected) => {
                    break transport.receive_live_or_mailbox(true)?
                }
            };
            let mut message = request.message;
            if let Some(reply) = request.reply {
                let id = format!("fixture-request-{next_request}");
                next_request += 1;
                message["id"] = json!(id);
                pending.insert(id, reply);
            }
            transport.send(message)?;
        };
        match payload {
            Some(SessionPayload::Rpc { message }) => {
                if handshake.mode == Handshake::Manual {
                    let _ = notifications.send(message);
                    continue;
                }
                if let Some(reply) = message["id"].as_str().and_then(|id| pending.remove(id)) {
                    let _ = reply.send(message);
                    continue;
                }
                if message.get("error").is_some() {
                    return Err(message.to_string());
                }
                if message["id"] == "test-init" {
                    let open = if handshake.mode == Handshake::Session {
                        open_session_request(&handshake.cwd, handshake.resume.as_deref())
                    } else {
                        json!({"jsonrpc":"2.0","id":"test-open","method":"session/list","params":{}})
                    };
                    transport.send(open)?;
                } else if message["id"] == "test-open" {
                    if let Some(tx) = handshake.ready.take() {
                        let id = opened_session_id(
                            &message,
                            handshake.resume.as_deref(),
                            handshake.mode != Handshake::Session,
                        )?;
                        let _ = tx.send(id);
                    }
                } else if handshake.mode == Handshake::NativeObserver
                    && message.get("method").is_some()
                {
                    // The measured terminal owns all answers. Still expose
                    // requests and dismissals to the observer's evidence.
                    let _ = notifications.send(message);
                } else if message["method"] == "session/request_permission" {
                    transport.send(permission_reply(&message)?)?;
                } else if message.get("method").is_some() && message.get("id").is_some() {
                    return Err(format!("unexpected client request: {message}"));
                } else if message.get("method").is_some() {
                    let _ = notifications.send(message);
                }
            }
            Some(SessionPayload::Closed { reason }) => {
                if handshake.mode != Handshake::Manual && handshake.ready.is_some() {
                    return Err(format!(
                        "session closed during controller handshake: {reason}"
                    ));
                }
                break;
            }
            None => {}
        }
    }
    Ok(transport.reads)
}

impl Controller {
    /// Half-close local submissions. Queued requests still drain before the
    /// controller switches to receiving through the real transport close.
    pub fn finish_requests(&mut self) {
        self.requests = None;
    }

    fn requests(&self) -> &mpsc::Sender<ControlRequest> {
        self.requests
            .as_ref()
            .expect("controller submissions closed")
    }

    #[must_use]
    pub fn attach(client: &Arc<NexusVfsClient>, started: &Value, auth: &str) -> Self {
        Self::attach_session(client, started, auth, "/", None)
    }

    #[must_use]
    pub fn attach_session(
        client: &Arc<NexusVfsClient>,
        started: &Value,
        auth: &str,
        cwd: &str,
        resume: Option<&str>,
    ) -> Self {
        Self::attach_selected(client, started, auth, cwd, resume, Handshake::Session)
    }

    /// Observe the existing terminal engine without creating another session.
    #[allow(
        dead_code,
        reason = "shared fixture also serves ACP-only test binaries"
    )]
    #[must_use]
    pub fn attach_native(client: &Arc<NexusVfsClient>, started: &Value, auth: &str) -> Self {
        Self::attach_selected(client, started, auth, "", None, Handshake::Native)
    }

    /// Subscribe without answering or cancelling native user interactions.
    #[allow(dead_code, reason = "used by native terminal measurement fixtures")]
    #[must_use]
    pub fn observe_native(client: &Arc<NexusVfsClient>, started: &Value, auth: &str) -> Self {
        Self::attach_selected(client, started, auth, "", None, Handshake::NativeObserver)
    }

    /// Manual clients receive every response/request and choose their own answers.
    #[allow(
        dead_code,
        reason = "native dual-input PTYs drive the raw ACP protocol"
    )]
    #[must_use]
    pub fn attach_raw(client: &Arc<NexusVfsClient>, started: &Value, auth: &str) -> Self {
        Self::attach_selected(client, started, auth, "", None, Handshake::Manual)
    }

    #[allow(
        dead_code,
        reason = "native dual-input PTYs drive the raw ACP protocol"
    )]
    pub fn send_raw(&self, message: Value) {
        self.requests()
            .send(ControlRequest {
                message,
                reply: None,
            })
            .expect("raw controller request");
    }

    fn attach_selected(
        client: &Arc<NexusVfsClient>,
        started: &Value,
        auth: &str,
        cwd: &str,
        resume: Option<&str>,
        handshake: Handshake,
    ) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let transport = ControllerTransport::new(client, started, auth);
        let manual = handshake == Handshake::Manual;
        let cwd = cwd.to_string();
        let resume = resume.map(str::to_owned);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (requests, incoming) = mpsc::channel::<ControlRequest>();
        let (notifications, received_notifications) = mpsc::channel();
        let worker = thread::spawn(move || {
            run_controller(
                transport,
                &stop,
                &incoming,
                &notifications,
                AutomaticHandshake {
                    mode: handshake,
                    cwd,
                    resume,
                    ready: Some(ready_tx),
                },
            )
        });
        let mut controller = Self {
            stopped,
            worker: Some(worker),
            client: Arc::clone(client),
            pid: started["session_id"].clone(),
            auth: auth.to_string(),
            requests: Some(requests),
            session_id: String::new(),
            notifications: Mutex::new(received_notifications),
        };
        controller.session_id = if manual {
            started["durable_session_id"]
                .as_str()
                .expect("native durable identity")
                .to_string()
        } else {
            controller.wait_for_session(&ready_rx)
        };
        controller
    }

    fn wait_for_session(&mut self, ready: &mpsc::Receiver<String>) -> String {
        match ready.recv_timeout(Duration::from_secs(30)) {
            Ok(id) => id,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // The worker owns the readiness sender until it returns. Once
                // disconnected, joining exposes the actual transport/codec
                // error instead of discarding it during panic cleanup.
                let outcome = self.worker.take().unwrap().join();
                panic!("controller initialize/session-open handshake: worker exited: {outcome:?}");
            }
            Err(error) => panic!("controller initialize/session-open handshake: {error}"),
        }
    }

    pub fn request(&self, method: &str, params: Value) -> Value {
        self.request_async(method, params)
            .recv_timeout(LIVE_TIMEOUT)
            .unwrap_or_else(|error| panic!("controller RPC {method}: {error}"))
    }

    /// A model reply can span several HTTP requests. During a live turn,
    /// require an independent status reply on the same controller every time
    /// a normal RPC interval expires. Scripted turns keep the single interval.
    pub fn wait_for_model<T>(&self, stage: &str, mut wait: impl FnMut(Duration) -> Option<T>) -> T {
        let live = std::env::var("NEXUS_A2A_MODEL_LIVE").as_deref() == Ok("1");
        let budget = if live { LIVE_TURN_BUDGET } else { LIVE_TIMEOUT };
        let start = Instant::now();
        let interval = || LIVE_TIMEOUT.min(budget.saturating_sub(start.elapsed()));
        loop {
            if let Some(value) = wait(interval()) {
                return value;
            }
            assert!(
                live && start.elapsed() < budget,
                "{stage} timed out after {budget:?}"
            );
            let probe = Instant::now();
            let status = self
                .request_async(
                    "_sudocode/session/status",
                    json!({"sessionId":self.session_id()}),
                )
                .recv_timeout(interval())
                .unwrap_or_else(|error| panic!("controller status during {stage}: {error}"));
            let foreground = &status["result"]["foreground"]["state"];
            assert!(
                foreground.is_string(),
                "invalid status during {stage}: {status}"
            );
            eprintln!(
                "{stage} pending for {:?}, controller status {foreground} in {:?}",
                start.elapsed(),
                probe.elapsed()
            );
        }
    }

    pub fn model_prompt(&self, params: Value) -> Value {
        let response = self.request_async("session/prompt", params);
        self.wait_for_model("session/prompt", |interval| {
            match response.recv_timeout(interval) {
                Ok(reply) => Some(reply),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(error) => panic!("controller RPC session/prompt: {error}"),
            }
        })
    }

    pub fn request_async(&self, method: &str, params: Value) -> mpsc::Receiver<Value> {
        let (reply, response) = mpsc::sync_channel(1);
        self.requests()
            .send(ControlRequest::new(method, params, Some(reply)))
            .expect("controller request channel");
        response
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.requests()
            .send(ControlRequest::new(method, params, None))
            .expect("controller notification channel");
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn drain_notifications(&self) -> Vec<Value> {
        self.notifications.lock().unwrap().try_iter().collect()
    }

    #[allow(dead_code, reason = "used by the native ACP measurement observer")]
    pub fn next_notification(&self, timeout: Duration) -> Result<Value, mpsc::RecvTimeoutError> {
        self.notifications.lock().unwrap().recv_timeout(timeout)
    }

    pub fn wait_closed(mut self) -> LiveReads {
        self.finish_requests();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !self.worker.as_ref().unwrap().is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "managed runtime did not close its transport"
            );
            thread::sleep(Duration::from_millis(20));
        }
        self.worker
            .take()
            .unwrap()
            .join()
            .expect("controller thread")
            .expect("controller channel")
    }

    fn cancel_session(&self) {
        let _ = self.client.call(
            "managed_agent.cancel_v1",
            json!({"session_id":self.pid,"mode":"session"})
                .to_string()
                .as_bytes(),
            &self.auth,
        );
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            // Forced disconnect: finish the bounded read before revoking its attachment.
            self.stopped.store(true, Ordering::Release);
            let result = worker.join();
            self.cancel_session();
            if !thread::panicking() {
                result
                    .expect("controller thread")
                    .expect("controller channel");
            }
        } else if thread::panicking() {
            // Handshake or graceful close failed after taking the worker.
            self.cancel_session();
        }
    }
}
