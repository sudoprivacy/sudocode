//! ACP access to the same engine driven by a native terminal.
//! The primary `EngineHandle` keeps its direct renderer; an initialized ACP
//! client observes events and submits input through that same engine seam.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use engine_core::{EngineEvent, EngineHandle, EngineState};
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
    // ACP frames keep their ordered, bounded transport. Host state is a latest
    // projection, not a second event log: a congested ACP sink must not make a
    // lifecycle notification abort the terminal or grow another backlog.
    let (outgoing, mut messages) = tokio::sync::mpsc::channel::<String>(64);
    let initial = HostProjection {
        session_id,
        foreground: None,
    };
    let (projection, mut changes) = tokio::sync::watch::channel(initial.clone());
    let state_stop = stop.clone();
    let observer = Arc::new(move |event: &EngineEvent| {
        if state_stop.is_aborted() {
            return;
        }
        projection.send_if_modified(|current| match event {
            EngineEvent::State(state) if current.foreground != Some(*state) => {
                current.foreground = Some(*state);
                true
            }
            EngineEvent::SessionChanged { session_id } if current.session_id != *session_id => {
                current.session_id.clone_from(session_id);
                true
            }
            _ => false,
        });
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
        // Establish the actual initial engine before publishing any later state
        // or ACP response, even if its projection changes before this task runs.
        write_line(
            &mut writer,
            serde_json::json!({
                "jsonrpc":"2.0", "method":contracts::local_host::HOST_READY_METHOD,
                "params":{"session_id":initial.session_id}
            })
            .to_string(),
        )
        .await?;
        let mut published = initial;
        let mut observing = true;
        loop {
            tokio::select! {
                update = changes.changed(), if observing => {
                    if update.is_err() {
                        // Closing the engine ends its projection before the ACP
                        // close reply is sent. Only the transport owns EOF.
                        observing = false;
                        continue;
                    }
                    // Never retain a watch borrow across transport I/O.
                    let current = changes.borrow_and_update().clone();
                    current.publish_changes(&published, &mut writer).await?;
                    published = current;
                }
                line = messages.recv() => {
                    let Some(line) = line else { break; };
                    write_line(&mut writer, line).await?;
                }
            }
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
        .map_err(|error| error.to_string())??;
    result
}

/// Bounded host observation; the engine remains the owner of both fields.
#[derive(Clone)]
struct HostProjection {
    session_id: String,
    foreground: Option<EngineState>,
}

impl HostProjection {
    async fn publish_changes<W: AsyncWrite + Unpin>(
        &self,
        previous: &Self,
        writer: &mut W,
    ) -> Result<(), String> {
        if self.session_id != previous.session_id {
            write_line(
                writer,
                serde_json::json!({
                    "jsonrpc":"2.0", "method":contracts::local_host::HOST_SESSION_METHOD,
                    "params":{"session_id":self.session_id}
                })
                .to_string(),
            )
            .await?;
        }
        if let Some(state) = self
            .foreground
            .filter(|_| self.foreground != previous.foreground)
        {
            let (state, reason) = runtime::spawn_task::AgentState::project_foreground(state);
            write_line(
                writer,
                serde_json::json!({
                    "jsonrpc":"2.0", "method":contracts::local_host::HOST_STATE_METHOD,
                    "params":{"state":state.as_str(),"reason":reason}
                })
                .to_string(),
            )
            .await?;
        }
        Ok(())
    }
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, mut line: String) -> Result<(), String> {
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|error| error.to_string())
}
