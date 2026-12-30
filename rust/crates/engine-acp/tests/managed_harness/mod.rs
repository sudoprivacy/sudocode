//! Test controller for the production mailbox driver. Tool approvals are explicit
//! test inputs; production never installs this controller.
#![allow(dead_code)]
use a2a::session::{SessionEndpoint, SessionPayload, SessionSide};
use a2a::session_io::SessionMailbox;
use kernel::core::agents::host_cleanup::ManagedHostCleanup;
use kernel::kernel::{Kernel, OperationContext};
use managed_agent::{SpawnHandle, SpawnTask};
use runtime::spawn_task::{AgentDescriptor, AgentState};
use runtime::HookAbortSignal;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn send(mailbox: &SessionMailbox<Kernel>, message: Value) -> Result<(), String> {
    mailbox.send(SessionPayload::Rpc { message })
}
fn response(mailbox: &SessionMailbox<Kernel>, id: &str) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        match mailbox.receive(200)? {
            Some(SessionPayload::Rpc { message }) if message["id"] == id => {
                if let Some(error) = message.get("error") {
                    return Err(error.to_string());
                }
                return Ok(message["result"].clone());
            }
            Some(SessionPayload::Closed { reason }) => return Err(reason),
            _ => {}
        }
    }
    Err(format!("controller timed out waiting for {id}"))
}
fn connect(
    kernel: Arc<Kernel>,
    endpoint: SessionEndpoint,
    durable: Option<&str>,
) -> Result<SessionMailbox<Kernel>, String> {
    let ctx = OperationContext::new(
        "test-owner",
        "root",
        false,
        Some(&endpoint.controller),
        false,
    );
    let mailbox = SessionMailbox::open(kernel, ctx, endpoint, SessionSide::Controller)?;
    send(
        &mailbox,
        json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}),
    )?;
    response(&mailbox, "init")?;
    let (method, params) = match durable {
        Some(id) => (
            "session/load",
            json!({"sessionId":id,"cwd":"/","mcpServers":[]}),
        ),
        None => ("session/new", json!({"cwd":"/","mcpServers":[]})),
    };
    send(
        &mailbox,
        json!({"jsonrpc":"2.0","id":"open","method":method,"params":params}),
    )?;
    response(&mailbox, "open")?;
    Ok(mailbox)
}
fn pump(mailbox: &SessionMailbox<Kernel>, stop: &HookAbortSignal) -> Result<(), String> {
    while !stop.is_aborted() {
        match mailbox.receive(200) {
            Ok(Some(SessionPayload::Rpc { message }))
                if message["method"] == "session/request_permission" =>
            {
                let option = message["params"]["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|option| option["kind"] == "allow_once")
                    .unwrap()["optionId"]
                    .clone();
                send(
                    mailbox,
                    json!({"jsonrpc":"2.0","id":message["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}}),
                )?;
            }
            Ok(Some(SessionPayload::Closed { .. })) => return Ok(()),
            Err(error) => return Err(error),
            _ => {}
        }
    }
    Err("controller stopped before the runtime closed".into())
}
pub struct TestAbort {
    stop: HookAbortSignal,
    host: Arc<dyn SpawnHandle>,
}
impl TestAbort {
    pub fn abort(&self) {
        self.stop.abort();
        self.host.abort();
    }
}
pub struct TestHost {
    pub abort_signal: TestAbort,
    pub join: std::thread::JoinHandle<()>,
    /// The registry's retirement latch for this incarnation, as production
    /// arms it: the host completes it after its own joins.
    pub cleanup: ManagedHostCleanup,
}

pub fn spawn_managed_agent(
    kernel: Arc<Kernel>,
    desc: AgentDescriptor,
    observer: impl Fn(AgentState, Option<String>) + Send + Sync + 'static,
) -> Result<TestHost, String> {
    let endpoint = SessionEndpoint::new(
        desc.name.clone(),
        "test-controller".into(),
        format!("{}-{:?}", desc.pid, std::time::SystemTime::now()),
    );
    crate::common::provision_stream_transcript(&kernel, &endpoint.transcript);
    let mut options = crate::common::managed_session::seed_managed_session(&kernel, &desc);
    options.session_transport = Some(managed_agent::session_transport::SessionTransport::mailbox(
        endpoint.clone(),
    )?);
    let instance = kernel
        .agent_registry()
        .register_instance(desc.clone())
        .ok_or("register the managed instance")?;
    let cleanup = kernel
        .agent_registry()
        .arm_host_cleanup(&instance)
        .ok_or("arm the host cleanup latch")?;
    let host: Arc<dyn SpawnHandle> = Arc::from(
        engine_acp::managed_agent::SudoCodeSpawnAdapter {
            authenticated_senders: false,
            peer_storage: a2a::PeerStorage::Legacy,
        }
        .spawn_with_cleanup(
            Arc::clone(&kernel),
            desc,
            options,
            cleanup.clone(),
            Arc::new(observer),
        )?,
    );
    let mailbox = match connect(kernel, endpoint, None) {
        Ok(mailbox) => mailbox,
        Err(error) => {
            host.abort();
            return Err(error);
        }
    };
    let stop = HookAbortSignal::new();
    let thread_stop = stop.clone();
    let join = std::thread::spawn(move || {
        let _ = pump(&mailbox, &thread_stop);
    });
    Ok(TestHost {
        abort_signal: TestAbort { stop, host },
        join,
        cleanup,
    })
}
pub struct Controller {
    stop: HookAbortSignal,
    join: Option<std::thread::JoinHandle<Result<(), String>>>,
}
impl Controller {
    pub fn wait_closed(mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.join.as_ref().unwrap().is_finished() {
            assert!(
                Instant::now() < deadline,
                "runtime did not close its transport"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        self.join.take().unwrap().join().unwrap().unwrap();
    }
}
impl Drop for Controller {
    fn drop(&mut self) {
        self.stop.abort();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
pub fn attach_controller(
    kernel: Arc<Kernel>,
    started: &Value,
    resume: bool,
) -> Result<Controller, String> {
    let endpoint =
        serde_json::from_value(started["session_endpoint"].clone()).map_err(|e| e.to_string())?;
    let mailbox = connect(
        kernel,
        endpoint,
        if resume {
            started["durable_session_id"].as_str()
        } else {
            None
        },
    )?;
    let stop = HookAbortSignal::new();
    let thread_stop = stop.clone();
    Ok(Controller {
        stop,
        join: Some(std::thread::spawn(move || pump(&mailbox, &thread_stop))),
    })
}
