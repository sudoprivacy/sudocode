//! ACP access to the same engine driven by a native terminal.
//! The primary `EngineHandle` keeps its direct renderer; an initialized ACP
//! client observes events and submits input through that same engine seam.

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use engine_core::{EngineEvent, EngineHandle};
use engine_host::{SessionEngine, SessionLifecycle};
use futures::StreamExt;
use runtime::HookAbortSignal;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio_util::codec::{FramedRead, LinesCodec};

use crate::acp_sdk_server::{run_acp_on_transport, SdkAcpConfig, SessionRegistry};

/// The already-running terminal engine; construction starts no new runtime.
pub struct NativeControl {
    engine: Arc<SessionEngine>,
    cwd: PathBuf,
    handle: EngineHandle,
}

impl NativeControl {
    pub fn new(engine: Arc<SessionEngine>, cwd: PathBuf, handle: EngineHandle) -> Self {
        Self {
            engine,
            cwd,
            handle,
        }
    }
}

/// Serve the common ACP handlers with terminal input ownership. A closed
/// management channel requests normal engine teardown, allowing the existing
/// CLI coordinator to restore its terminal and save the session.
pub async fn serve<R, W>(
    config: &SdkAcpConfig,
    session: NativeControl,
    reader: R,
    mut writer: W,
    stop: HookAbortSignal,
    ready: impl FnOnce(),
    max_frame_bytes: usize,
) -> Result<(), String>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let NativeControl {
        engine,
        cwd,
        handle,
    } = session;
    let session_id = engine.session_handle().id;
    // Apply the host transport's frame contract to partial input too. Image
    // prompts need the same budget as other managed ACP placements.
    let (outgoing, mut messages) = tokio::sync::mpsc::channel::<String>(64);
    // Queue readiness before observing later state changes. It is published
    // only after an actual engine and its control driver have been attached.
    outgoing
        .try_send(
            serde_json::json!({
                "jsonrpc":"2.0", "method":contracts::local_host::HOST_READY_METHOD,
                "params":{"session_id":session_id}
            })
            .to_string(),
        )
        .map_err(|error| error.to_string())?;
    let state_output = outgoing.clone();
    let state_stop = stop.clone();
    let overflow = Arc::new(AtomicBool::new(false));
    let state_overflow = Arc::clone(&overflow);
    let observer = Arc::new(move |event: &EngineEvent| {
        if state_stop.is_aborted() {
            return;
        }
        let notification = match event {
            EngineEvent::State(state) => {
                let (state, reason) = crate::managed_state::managed_state(*state);
                serde_json::json!({
                    "jsonrpc":"2.0", "method":contracts::local_host::HOST_STATE_METHOD,
                    "params":{"state":state.as_str(),"reason":reason}
                })
            }
            EngineEvent::SessionChanged { session_id } => serde_json::json!({
                "jsonrpc":"2.0", "method":contracts::local_host::HOST_SESSION_METHOD,
                "params":{"session_id":session_id}
            }),
            _ => return,
        };
        if state_output.try_send(notification.to_string()).is_err() {
            state_overflow.store(true, Ordering::Release);
            state_stop.abort();
        }
    });
    let registry = Arc::new(SessionRegistry::for_native_control(
        engine, cwd, handle, observer,
    ));
    let lines = FramedRead::new(reader, LinesCodec::new_with_max_length(max_frame_bytes));
    // The transport's sole reader detects disconnect. There is no polling
    // thread or second reader, and no process::exit while raw mode is active.
    let incoming = futures::stream::unfold((lines, stop.clone()), |(mut lines, stop)| async move {
        match lines.next().await {
            Some(Ok(line)) => Some((Ok::<_, io::Error>(line), (lines, stop))),
            Some(Err(error)) => {
                stop.abort();
                Some((Err(io::Error::other(error)), (lines, stop)))
            }
            None => {
                stop.abort();
                None
            }
        }
    });
    let sink = futures::sink::unfold(outgoing, |outgoing, line: String| async move {
        outgoing.send(line).await.map_err(io::Error::other)?;
        Ok::<_, io::Error>(outgoing)
    });
    let transport = agent_client_protocol::Lines::new(Box::pin(sink), Box::pin(incoming));
    ready();
    let write = async move {
        while let Some(mut line) = messages.recv().await {
            line.push('\n');
            writer
                .write_all(line.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok::<_, String>(())
    };
    let result = tokio::select! {
        result = run_acp_on_transport(config, Arc::clone(&registry), transport) =>
            result.map_err(|error| error.to_string()),
        result = write => result,
        () = stop.cancelled() => Ok(()),
    };
    stop.abort();
    registry.cancel_all();
    tokio::task::spawn_blocking(move || registry.close_all())
        .await
        .map_err(|error| error.to_string())?;
    if overflow.load(Ordering::Acquire) {
        return Err("Native management transport could not keep up with lifecycle events".into());
    }
    result
}
