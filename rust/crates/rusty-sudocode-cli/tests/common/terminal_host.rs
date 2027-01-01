//! Shared launcher for the pinned node-pty/xterm observer.
use super::{node_home, session_controller, TestEnv};
use serde_json::{json, Value};
use std::{path::PathBuf, process::Output};

struct ManagedMeasurement {
    _home: node_home::NodeHome,
    observer: Option<ControlObservation>,
}

/// A real ACP frontend, outside the measured application process tree. Keep
/// only notification counts so the observer itself cannot accumulate output.
struct ControlObservation {
    stopped: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<Value>>,
}

impl ControlObservation {
    fn start(
        client: std::sync::Arc<nexus_vfs_client::NexusVfsClient>,
        agent: String,
        ready: PathBuf,
    ) -> Self {
        use std::sync::{atomic::Ordering, Arc};
        use std::time::Duration;
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        let worker = std::thread::spawn(move || {
            let started = session_controller::wait_native_session(&client, &agent);
            let mut controller =
                session_controller::Controller::observe_native(&client, &started, "");
            let snapshot = controller.request(
                "_sudocode/session/input",
                json!({"sessionId":controller.session_id(),"action":"snapshot"}),
            );
            assert!(snapshot["result"]["state"].is_object(), "{snapshot}");
            // Subscription is the observer's last request. Keep the same
            // authenticated reader attached until the terminal closes.
            controller.finish_requests();
            std::fs::write(ready, controller.session_id()).unwrap();
            let mut counts = std::collections::BTreeMap::<String, u64>::new();
            let mut closing = None;
            loop {
                match controller.next_notification(Duration::from_millis(100)) {
                    Ok(message) => {
                        let key = format!(
                            "{}:{}",
                            message["method"].as_str().unwrap(),
                            message["params"]["update"]["sessionUpdate"]
                                .as_str()
                                .unwrap_or("control")
                        );
                        *counts.entry(key).or_default() += 1;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                }
                if stop.load(Ordering::Acquire) {
                    // The terminal's OS exit is not the control reader's EOF.
                    // Drain through its actual closure, using the controller's
                    // existing teardown budget, before checking observations.
                    let started = closing.get_or_insert_with(std::time::Instant::now);
                    assert!(
                        started.elapsed() < Duration::from_secs(30),
                        "ACP observation did not drain before the teardown deadline"
                    );
                }
            }
            let traffic = controller.wait_closed();
            assert!(
                traffic.receive_only > 0,
                "missing receive-only live read: {traffic:?}"
            );
            assert!(
                counts
                    .get("_sudocode/session/input_update:control")
                    .copied()
                    .unwrap_or(0)
                    > 0,
                "performance must exercise the subscribed input-delivery extension"
            );
            json!({
                "status": "passed", "notifications": counts,
                "live_reads": {
                    "calls": traffic.calls, "receive_only": traffic.receive_only, "empty": traffic.empty
                }
            })
        });
        Self {
            stopped,
            worker: Some(worker),
        }
    }

    fn finish(mut self) -> Value {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        self.worker.take().unwrap().join().expect("ACP observer")
    }
}

impl Drop for ControlObservation {
    fn drop(&mut self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// An opt-in paired measurement uses the same authenticated node and native
/// arguments on both sides. The regular fixed-baseline gate is unchanged.
fn managed_measurement(env: &TestEnv, config: &mut Value) -> Option<ManagedMeasurement> {
    let mode = std::env::var("SCODE_MANAGED_MEASUREMENT").ok()?;
    assert!(
        matches!(mode.as_str(), "direct" | "managed" | "managed-observed"),
        "unknown managed measurement mode"
    );
    let endpoint = std::env::var("NEXUS_A2A_TEST_ENDPOINT").unwrap();
    let bundle = std::env::var("NEXUS_A2A_TEST_CERT_DIR").unwrap();
    let credential = runtime::nexus_mailbox::AgentCredential::load(&bundle).unwrap();
    let home = node_home::NodeHome::new(
        "managed-measurement",
        &endpoint,
        &credential.agent,
        std::path::Path::new(&bundle),
    );
    let native_bundle = std::env::var("NEXUS_A2A_NATIVE_CERT_DIR")
        .expect("managed measurements require a separate native agent credential");
    let native = runtime::nexus_mailbox::AgentCredential::load(&native_bundle).unwrap();
    assert_ne!(native.agent, credential.agent);
    home.install_credential(&native.agent, std::path::Path::new(&native_bundle));
    node_home::pin_agent_name(env.workspace_root(), &native.agent);
    if mode != "direct" {
        let mut args = vec![
            json!("managed"),
            json!("--controller-agent-name"),
            json!(&credential.agent),
            json!("--"),
        ];
        args.extend(config["args"].as_array().unwrap().iter().cloned());
        config["args"] = json!(args);
    }
    if config.get("env").is_none() {
        config["env"] = json!({});
    }
    for (key, value) in home.env() {
        config["env"][key] = json!(value);
    }
    let daemon: u32 = std::env::var("NEXUS_A2A_DAEMON_PID")
        .unwrap()
        .parse()
        .unwrap();
    config["resourceScope"] = json!("tree");
    config["resourcePeers"] = json!({"nexusd":daemon});
    config["hosting"] = json!(mode);
    let observer = (mode == "managed-observed").then(|| {
        let ready = env.workspace_root().join("native-observer-ready");
        config["controlReadyFile"] = json!(ready);
        let client = runtime::nexus_mailbox::Config {
            endpoint,
            agent: credential.agent,
            tls: credential.tls,
        }
        .connect()
        .unwrap();
        ControlObservation::start(client, native.agent, ready)
    });
    Some(ManagedMeasurement {
        _home: home,
        observer,
    })
}

pub fn run(env: &TestEnv, args: &[&str], scenario: &str, extra: Value) -> Output {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../e2e/terminal-resize/run.cjs");
    run_script(env, args, scenario, extra, &script)
}

pub fn run_script(
    env: &TestEnv,
    args: &[&str],
    scenario: &str,
    extra: Value,
    script: &std::path::Path,
) -> Output {
    let log_root = std::env::var_os("SCODE_TERMINAL_LOG_DIR")
        .map_or_else(|| env.workspace_root().join("terminal-logs"), PathBuf::from)
        .join(scenario);
    std::fs::create_dir_all(&log_root).unwrap();
    let mut config = json!({
        "binary": env.binary_path(), "args": args, "scenario": scenario,
        "root": env.workspace_root(), "configHome": env.config_home(),
        "todos": env.workspace_root().join("todos.json"), "logRoot": log_root,
        "backend": std::env::var("SCODE_CONPTY_BACKEND").unwrap_or_else(|_| "bundled".into()),
    });
    let Value::Object(fields) = extra else {
        panic!("terminal config must be an object");
    };
    config.as_object_mut().unwrap().extend(fields);
    let mut measurement = managed_measurement(env, &mut config);
    let manifest = env.workspace_root().join("terminal.json");
    std::fs::write(&manifest, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = std::process::Command::new(
        std::env::var_os("SCODE_TERMINAL_HOST").unwrap_or_else(|| "node".into()),
    )
    .arg(script)
    .arg(manifest)
    .env("ELECTRON_RUN_AS_NODE", "1")
    .output()
    .expect("start real terminal host; see e2e/terminal-resize/README.md");
    if let Some(observer) = measurement.as_mut().and_then(|state| state.observer.take()) {
        let report = observer.finish();
        std::fs::write(
            log_root.join("control-observation.json"),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
    }
    output
}

pub fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "real terminal failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!("{}", String::from_utf8_lossy(&output.stdout));
}

pub fn prose_prompt(env: &TestEnv, document: &str, extra: Value) -> String {
    let root = env.workspace_root();
    let path = root.join("prose-control.json");
    let mut control = json!({
        "document": document, "ready": root.join("prose-ready"),
        "release": root.join("prose-release"), "chunk_chars": 12, "delay_ms": 20,
    });
    let Value::Object(fields) = extra else {
        panic!("prose control must be an object");
    };
    control.as_object_mut().unwrap().extend(fields);
    std::fs::write(&path, serde_json::to_vec(&control).unwrap()).unwrap();
    env.prompt(
        &format!("PROSE_CONTROL:{}", json!({"path": path})),
        "prose_preview",
    )
}
