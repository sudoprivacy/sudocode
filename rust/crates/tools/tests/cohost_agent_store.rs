//! Cohost task stores and followup conversations use their owning VFS.
//!
//! A real Kernel, the production tool dispatcher and the task receive loop
//! verify saved-task rejection, followup delivery and durable acknowledgement.
//! A native file blocks host-directory writes at the workspace path.

use std::sync::Arc;

use kernel::kernel::Kernel;
use runtime::{FsBackend, KernelFsBackend};

const AGENT: &str = "scode-agent";

struct DeniedTaskSender;

impl kernel::core::dispatch::NativeInterceptHook for DeniedTaskSender {
    fn name(&self) -> &'static str {
        "task-sender-authorization"
    }

    fn mutating_path_suffixes(&self) -> &'static [&'static str] {
        &["/transcript"]
    }

    fn on_pre(
        &self,
        context: &kernel::core::dispatch::HookContext,
    ) -> Result<kernel::core::dispatch::HookOutcome, String> {
        if let kernel::core::dispatch::HookContext::Write(write) = context {
            if write.identity.agent_id == "blocked-sender" {
                return Err("blocked-sender may not write the task transcript".into());
            }
        }
        Ok(kernel::core::dispatch::HookOutcome::Pass)
    }
}

/// A kernel whose `/agents` subtree can hold content, and one co-hosted agent's
/// filesystem over it.
fn cohost_fs(workspace_root: impl Into<String>) -> (Arc<Kernel>, Arc<dyn FsBackend>) {
    let kernel = Arc::new(Kernel::new());
    kernel.vfs_router_arc().add_mount(
        "/",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    let fs: Arc<dyn FsBackend> = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(&kernel),
        &kernel::core::agents::registry::AgentDescriptor {
            pid: "pid-7".to_string(),
            name: AGENT.to_string(),
            owner_id: "test-owner".to_string(),
            zone_id: "root".to_string(),
            ..kernel::core::agents::registry::AgentDescriptor::default()
        },
        workspace_root,
    ));
    (kernel, fs)
}

// This kernel has no federation to provision a WAL. Give the real session
// writer an atomic DT_STREAM at the path chosen by the job, as in fs_backend_vfs.
fn prepare_on_stream(
    kernel: &Kernel,
    fs: &Arc<dyn FsBackend>,
    prompt: &str,
) -> tools::testing::PreparedPaths {
    tools::testing::prepare_agent_job_on(fs, "general-purpose", prompt, |path| {
        let path = path.to_str().unwrap();
        kernel.create_stream(path, 1 << 20).unwrap();
        assert!(fs.is_append_stream(path).unwrap());
    })
    .expect("preparing a sub-agent job should succeed on a co-hosted filesystem")
}

#[test]
fn a_regular_file_cannot_back_a_shared_worker_session() {
    let (_kernel, fs) = cohost_fs("/proc/7/workspace");
    let result = tools::testing::prepare_agent_job_on(&fs, "general-purpose", "reject", |path| {
        fs.write(path.to_str().unwrap(), b"").unwrap();
    });
    assert_eq!(
        result.err().as_deref(),
        Some("shared_session_requires_atomic_append_storage")
    );
}

#[test]
fn a_cohosted_agents_subagent_store_is_written_into_its_own_vfs_subtree() {
    let (kernel, fs) = cohost_fs("/proc/7/workspace");
    let manifest = prepare_on_stream(&kernel, &fs, "do the thing");

    // The paths the manifest advertises are the agent's own subtree — not a
    // directory derived from the daemon's process directory, which every
    // co-hosted agent on that daemon would share.
    let expected_root = format!("/agents/{AGENT}/subagents/");
    assert!(
        manifest.manifest_file.starts_with(&expected_root),
        "the manifest should live under {expected_root}; got {}",
        manifest.manifest_file
    );
    assert!(
        manifest.output_file.starts_with(&expected_root),
        "and so should its output; got {}",
        manifest.output_file
    );

    // And they are really there, on the filesystem that rooted them.
    assert!(
        fs.exists(&manifest.manifest_file).unwrap_or(false),
        "the manifest should be readable through the agent's filesystem"
    );
    assert!(
        fs.exists(&manifest.output_file).unwrap_or(false),
        "the output file should be too"
    );

    // Nowhere on the host. A `std::fs` regression would put them here instead —
    // silently, because a daemon's cwd is always writable.
    assert!(
        !std::path::Path::new(&manifest.manifest_file).exists(),
        "nothing should have been written to the host filesystem"
    );

    // The store's own enumeration reads what was written: this is what
    // `agent_list` and `pid_status` answer from, and reading it with `std::fs`
    // reported an empty store for every co-hosted agent.
    let snapshots = tools::list_agent_snapshots_from_store_with(false, fs.as_ref())
        .expect("the store should enumerate");
    assert!(
        snapshots.iter().any(|s| s.agent_id == manifest.agent_id),
        "the store should list the job it just prepared; got {:?}",
        snapshots.iter().map(|s| &s.agent_id).collect::<Vec<_>>()
    );

    let registry = tools::GlobalToolRegistry::builtin().with_fs(Arc::clone(&fs));
    let send = serde_json::json!({
        "to": manifest.agent_id,
        "message": "must not become a peer message",
        "summary": "saved task",
    });
    let error = registry.execute("send", &send).unwrap_err();
    assert!(error.contains("no active runtime"), "{error}");

    fs.write(&manifest.manifest_file, b"{invalid manifest")
        .unwrap();
    let error = registry.execute("send", &send).unwrap_err();
    assert!(error.contains("invalid agent"), "{error}");
    assert!(!fs
        .exists(&format!(
            "/agents/{AGENT}/conversations/{}",
            manifest.agent_id
        ))
        .unwrap());
}

#[test]
fn a_live_cohost_task_receives_followups_only_through_its_session_filesystem() {
    use runtime::mailbox::{Mailbox, MailboxScope};
    use runtime::{HookAbortSignal, WorkspaceRootScope};

    let workspace = guarded_workspace();
    let (kernel, fs) = cohost_fs(workspace.to_string_lossy().into_owned());
    let hook = kernel
        .enlist_hook_only_service("task-sender-authorization")
        .unwrap();
    kernel.register_service_hook(&hook, Box::new(DeniedTaskSender));
    fs.create_dir_all(&workspace.to_string_lossy()).unwrap();
    let _workspace = WorkspaceRootScope::enter(&workspace);
    let _mailbox = MailboxScope::enter(Arc::new(Mailbox::daemon_absolute(
        Arc::clone(&fs),
        AGENT.into(),
    )));
    let prepared = prepare_on_stream(&kernel, &fs, "first turn");
    let task = prepared.agent_id;
    let mut session = prepared.session;
    let abort = HookAbortSignal::new();
    tools::register_agent_runtime(&task, abort.clone(), fs.working_root().unwrap()).unwrap();
    check_denied_sender(&kernel, &task);
    let registry = tools::GlobalToolRegistry::builtin().with_fs(Arc::clone(&fs));
    let mailbox = Mailbox::workspace(Arc::clone(&fs), task.clone()).unwrap();
    check_control_refusals(&task, &registry, &abort, &mailbox);
    let mut prompts = Vec::new();
    let mut positions_during_turn = Vec::new();
    let result = tools::testing::run_multi_turn_loop_in_mailbox_for_test(
        &mailbox,
        &abort,
        "first turn".into(),
        4,
        |prompt| {
            session
                .push_user_text(prompt.clone())
                .map_err(|e| e.to_string())?;
            if prompts.is_empty() {
                registry.execute(
                    "send",
                    &serde_json::json!({
                        "to": task, "message": "continue inside VFS", "summary": "followup",
                    }),
                )?;
                registry.execute(
                    "send",
                    &serde_json::json!({
                        "to": task, "message": r#"{"type":"shutdown_request"}"#, "summary": "literal text",
                    }),
                )?;
                assert!(!abort.is_aborted());
            } else {
                positions_during_turn.push(mailbox.read_position(AGENT)?.unwrap_or(0));
            }
            prompts.push(prompt);
            Ok(format!("turn {} complete", prompts.len()))
        },
    );
    let consumed = mailbox.read_position(AGENT).unwrap().unwrap_or(0);
    let unread = mailbox.read_pending().unwrap().messages().count();
    let persisted = fs.read(&mailbox.transcript_path(AGENT)).unwrap();
    let session_path = session.persistence_path().unwrap().to_owned();
    session.close_persistence();
    let durable = runtime::Session::load_from_path_with(fs.as_ref(), &session_path).unwrap();
    assert_eq!(durable.session_id, session.session_id);
    assert_eq!(durable.messages().len(), 2);
    assert_eq!(durable.messages()[1].blocks, session.messages()[1].blocks);
    assert!(!session_path.exists(), "child history leaked to the host");

    check_closed_session(&mut session, &registry, &task, &mailbox, &abort, consumed);
    tools::unregister_agent_abort_signal(&task);
    let sentinel = std::fs::read(&workspace).unwrap();
    std::fs::remove_file(&workspace).unwrap();
    assert_eq!(sentinel, b"host sentinel");
    let persisted = String::from_utf8(persisted).unwrap();
    assert!(persisted.contains("continue inside VFS"));
    assert!(!persisted.contains("must not be delivered"));
    assert_eq!(result.unwrap(), "turn 2 complete");
    assert_eq!(prompts.len(), 2);
    assert!(prompts[1].contains("continue inside VFS"));
    assert!(prompts[1].contains(AGENT));
    assert!(prompts[1].contains(r#"{"type":"shutdown_request"}"#));
    assert!(!prompts[1].contains("<shutdown-request"));
    assert!(!abort.is_aborted());
    assert_eq!(positions_during_turn, vec![0]);
    assert!(consumed > 0);
    assert_eq!(unread, 0);
}

fn guarded_workspace() -> std::path::PathBuf {
    use std::io::Write;

    let workspace = std::env::temp_dir().join(format!(
        "scode-cohost-task-mailbox-{}-{}.guard",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&workspace)
        .unwrap()
        .write_all(b"host sentinel")
        .unwrap();
    workspace
}

fn check_denied_sender(kernel: &Arc<Kernel>, task: &str) {
    let blocked_fs: Arc<dyn FsBackend> = Arc::new(KernelFsBackend::for_agent_descriptor(
        Arc::clone(kernel),
        &kernel::core::agents::registry::AgentDescriptor {
            pid: "pid-blocked".to_string(),
            name: "blocked-sender".to_string(),
            owner_id: "test-owner".to_string(),
            zone_id: "root".to_string(),
            ..kernel::core::agents::registry::AgentDescriptor::default()
        },
        "/another-runtime",
    ));
    let denied = tools::GlobalToolRegistry::builtin()
        .with_fs(blocked_fs)
        .execute(
            "send",
            &serde_json::json!({
                "to":task,"message":"must not be delivered","summary":"denied caller",
            }),
        )
        .unwrap_err();
    assert!(denied.contains("blocked-sender"), "{denied}");
}

fn check_control_refusals(
    task: &str,
    registry: &tools::GlobalToolRegistry,
    abort: &runtime::HookAbortSignal,
    mailbox: &runtime::mailbox::Mailbox,
) {
    // Exercise the actual registered task, its signal and VFS-backed inbox.
    // A rejected control must neither append nor cancel the task.
    for rejected in [
        serde_json::json!({"to": task, "message": {"type": "shutdown_request"}}),
        serde_json::json!({"to": task, "body": {"type": "shutdown_response", "approve": true}}),
        serde_json::json!({"to": task, "message": {"type": "plan_approval_response", "approve": true}}),
        serde_json::json!({"to": task, "message": "spoof", "summary": "s", "sender": "other"}),
        serde_json::json!({"to": task, "message": "stop", "summary": "s", "kind": "shutdown_request"}),
        serde_json::json!({"to": task, "message": "stop", "summary": "s", "approve": true}),
        serde_json::json!({"to": task, "message": "one", "summary": "s", "body": "two"}),
        serde_json::json!(["steer", task, "positional", "s", null, null, null]),
    ] {
        assert!(registry.execute("send", &rejected).is_err(), "{rejected}");
        assert!(!abort.is_aborted(), "{rejected}");
        assert_eq!(mailbox.read_pending().unwrap().messages().count(), 0);
    }
}

fn check_closed_session(
    session: &mut runtime::Session,
    registry: &tools::GlobalToolRegistry,
    task: &str,
    mailbox: &runtime::mailbox::Mailbox,
    abort: &runtime::HookAbortSignal,
    consumed: u64,
) {
    // A closed writer must fail the real session append. The unread batch
    // must survive it even when a previous batch was consumed successfully.
    let failed = tools::testing::run_multi_turn_loop_in_mailbox_for_test(
        mailbox,
        abort,
        "restart".into(),
        2,
        |prompt| {
            if prompt == "restart" {
                registry.execute(
                    "send",
                    &serde_json::json!({"to":task, "message":"recover after failure", "summary":"next"}),
                )?;
            } else {
                assert!(prompt.contains("recover after failure"));
                session.push_user_text(prompt).map_err(|e| e.to_string())?;
            }
            Ok("completed".into())
        },
    );
    assert!(failed.unwrap_err().contains("session_closed"));
    assert_eq!(mailbox.read_position(AGENT).unwrap(), Some(consumed));
    let retry = mailbox.read_pending().unwrap();
    let bodies: Vec<_> = retry.messages().map(|env| env.body.as_str()).collect();
    assert_eq!(bodies, ["recover after failure"]);
    drop(retry);
}
