//! Managed admission and native CLI share one process. Terminal bytes never
//! traverse the manager or ACP adapter; the shell retains OS process ownership.

use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use engine_core::{EngineCommand, EngineHandle};
use engine_host::{SessionEngine, SessionLifecycle};
use runtime::HookAbortSignal;
use serde_json::{json, Value};
use subprocess::local_host::LocalHost;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::sync::oneshot;

#[derive(Debug, Clone, PartialEq, Eq, clap::Args)]
pub(crate) struct LaunchOptions {
    /// Nexus agent name of the controller authorized to manage this session
    #[arg(long, value_name = "AGENT_NAME")]
    controller_agent_name: String,
    /// Native scode arguments, following -- (for example: -- --resume)
    #[arg(last = true)]
    arguments: Vec<String>,
}

impl LaunchOptions {
    pub(crate) fn parse(arguments: &[String]) -> Result<Self, String> {
        use clap::{Args, FromArgMatches};
        let command = Self::augment_args(clap::Command::new("scode managed"));
        match command.try_get_matches_from(
            std::iter::once("scode managed".to_string()).chain(arguments.iter().cloned()),
        ) {
            Ok(matches) => Self::from_arg_matches(&matches).map_err(|error| error.to_string()),
            Err(error) if error.kind() == clap::error::ErrorKind::DisplayHelp => error.exit(),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Resolve the native invocation once, then use the normal CLI startup path.
pub(crate) fn resolve(
    options: LaunchOptions,
) -> Result<
    (
        super::args::CliAction,
        runtime::SystemPromptOverrides,
        String,
    ),
    String,
> {
    let (action, overrides) = super::args::parse_args_with_prompt_overrides(&options.arguments)?;
    if !action.is_interactive() {
        return Err("scode managed requires an interactive new or resumed terminal session".into());
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        return Err(
            "scode managed requires an existing terminal for stdin, stdout and stderr".into(),
        );
    }
    Ok((action, overrides, options.controller_agent_name))
}

async fn admit(
    client: Arc<nexus_vfs_client::NexusVfsClient>,
    agent: &str,
    controller: &str,
) -> Result<TcpStream, String> {
    let host = LocalHost::bind().await.map_err(|error| error.to_string())?;
    let request = json!({"agent_id":agent,"local_host":host.offer(),
        "session_protocol":a2a::session::LIVE_SESSION_PROTOCOL});
    let admission = async move {
        tokio::task::spawn_blocking(move || {
            let bytes = client.call(
                "managed_agent.start_session_v1",
                &serde_json::to_vec(&request)?,
                "",
            )?;
            serde_json::from_slice::<Value>(&bytes).map_err(io::Error::other)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
    };
    let accepted = async move { host.accept().await.map_err(|error| error.to_string()) };
    let (response, (stream, grant)) = tokio::try_join!(admission, accepted)?;
    let endpoint: a2a::session::SessionEndpoint =
        serde_json::from_value(response["session_endpoint"].clone())
            .map_err(|error| format!("Invalid managed session endpoint: {error}"))?;
    endpoint.validate()?;
    if endpoint.protocol != a2a::session::LIVE_SESSION_PROTOCOL {
        return Err("Managed terminal requires a daemon supporting acp-live/1".into());
    }
    if response["session_id"].as_str().is_none_or(str::is_empty)
        || response["session_id"] != grant["instance"]["pid"]
        || response["session_endpoint"] != grant["session_endpoint"]
        || grant["instance"]["name"] != agent
        || endpoint.agent != agent
        || endpoint.controller != controller
    {
        return Err("Managed admission response and local host grant differ".into());
    }
    Ok(stream)
}

struct Attachment {
    engine: Arc<SessionEngine>,
    control: EngineHandle,
    cwd: PathBuf,
    ready: mpsc::SyncSender<()>,
}

/// One optional control host, prepared after ordinary CLI setup. The same
/// process continues into the native engine and renderer. Direct CLI creates
/// no control thread, runtime or channel here.
pub(crate) struct NativeHost {
    agent: String,
    attach: Option<oneshot::Sender<Attachment>>,
    stop: HookAbortSignal,
    thread: Option<JoinHandle<Result<(), String>>>,
    pending: Option<(Attachment, mpsc::Receiver<()>)>,
}

impl NativeHost {
    pub(crate) fn prepare(controller: &str) -> Result<Self, String> {
        let cwd = std::env::current_dir().map_err(|error| error.to_string())?;
        let agent = engine_host::agent_name_under(&cwd);
        if controller == agent {
            return Err(
                "The managed session controller must differ from the terminal's agent identity"
                    .into(),
            );
        }
        let config = runtime::nexus_mailbox::Config::from_node_record(controller)?
            .ok_or("Managed terminal launch requires a configured local Nexus node")?;
        if !config
            .endpoint
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|address| address.ip().is_loopback())
        {
            return Err("Managed terminal launch requires a loopback local Nexus endpoint".into());
        }
        let client = config.connect()?;
        let controller = controller.to_string();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let stop = HookAbortSignal::default();
        let stopped = stop.clone();
        let thread_agent = agent.clone();
        let (attach, attached) = oneshot::channel::<Attachment>();
        let (grant, granted) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("native-cli-control".into())
            .spawn(move || {
                let result = runtime.block_on(async {
                    let stream = match admit(client, &thread_agent, &controller).await {
                        Ok(stream) => stream,
                        Err(error) => {
                            let _ = grant.send(Err(error.clone()));
                            return Err(error);
                        }
                    };
                    if grant.send(Ok(thread_agent)).is_err() {
                        return Ok(());
                    }
                    run_native_host(stream, attached, stopped.clone()).await
                });
                stopped.abort();
                result
            })
            .map_err(|error| error.to_string())?;
        let mut host = Self {
            agent: String::new(),
            attach: Some(attach),
            stop,
            thread: Some(thread),
            pending: None,
        };
        host.agent = granted
            .recv()
            .map_err(|_| "Native control host exited before bootstrap")??;
        Ok(host)
    }

    pub(crate) fn attach(
        mut self,
        engine: Arc<SessionEngine>,
        handle: &EngineHandle,
        cwd: PathBuf,
    ) -> Result<Self, String> {
        if self.stop.is_aborted() {
            return Err("Managed host was revoked before engine attachment".into());
        }
        if self.agent != engine.agent_name() {
            return Err("Managed admission and native session agent identities differ".into());
        }
        let control = handle.observe_control()?;
        let (ready, attached) = mpsc::sync_channel(1);
        self.pending = Some((
            Attachment {
                engine,
                control,
                cwd,
                ready,
            },
            attached,
        ));
        Ok(self)
    }
    /// Publish the session only after its terminal event consumer is ready.
    pub(crate) fn start(&mut self) -> Result<(), String> {
        let (attachment, ready) = self
            .pending
            .take()
            .ok_or("Native engine was not prepared")?;
        self.attach
            .take()
            .ok_or("Native control host already started")?
            .send(attachment)
            .map_err(|_| "Native control host exited before attachment")?;
        ready
            .recv()
            .map_err(|_| "Native control host exited during attachment".to_string())
    }
}

async fn run_native_host(
    mut stream: TcpStream,
    mut attached: oneshot::Receiver<Attachment>,
    stopped: HookAbortSignal,
) -> Result<(), String> {
    // This is the sole reader before attachment; hand any early ACP bytes to
    // the same decoder afterwards. EOF revokes preparation before Ready.
    let mut pending = Vec::new();
    let mut buffer = [0; 4096];
    let attachment = loop {
        tokio::select! {
            result = &mut attached => break result.map_err(|_| "Native session was not attached")?,
            () = stopped.cancelled() => return Ok(()),
            result = stream.read(&mut buffer) => match result {
                Ok(0) => return Err("Managed control closed before engine attachment".into()),
                Ok(count) if pending.len() + count <= a2a::session::MAX_SESSION_FRAME_BYTES =>
                    pending.extend_from_slice(&buffer[..count]),
                Ok(_) => return Err("Managed control exceeded the preparation buffer".into()),
                Err(error) => return Err(error.to_string()),
            }
        }
    };
    let close = CloseEngine(attachment.control.commands.clone());
    let config = engine_acp::acp_sdk_server::SdkAcpConfig {
        agent_version: crate::VERSION.into(),
        model: attachment.engine.current_model(),
        model_flag_raw: None,
        permission_mode_override: Some(attachment.engine.current_permission_mode()),
        reasoning_effort: None,
        allowed_tools: None,
        auth_mode: Some(attachment.engine.current_auth_mode()),
        git_sha: crate::GIT_SHA.map(str::to_string),
        build_target: crate::BUILD_TARGET.map(str::to_string),
    };
    let (reader, writer) = stream.into_split();
    let session = engine_acp::native_control::NativeControl::new(
        attachment.engine,
        attachment.cwd,
        attachment.control,
    );
    let result = engine_acp::native_control::serve(
        &config,
        session,
        std::io::Cursor::new(pending).chain(reader),
        writer,
        stopped,
        || {
            let _ = attachment.ready.send(());
        },
        a2a::session::MAX_SESSION_FRAME_BYTES,
    )
    .await;
    drop(close);
    result
}

struct CloseEngine(mpsc::Sender<EngineCommand>);

impl Drop for CloseEngine {
    fn drop(&mut self) {
        let _ = self.0.send(EngineCommand::Cancel);
        let _ = self.0.send(EngineCommand::Close);
    }
}

impl Drop for NativeHost {
    fn drop(&mut self) {
        self.stop.abort();
        self.attach.take();
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => eprintln!("Managed terminal control: {error}"),
                Err(_) => eprintln!("Managed terminal control thread panicked"),
            }
        }
    }
}
