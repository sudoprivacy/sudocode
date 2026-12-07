//! Cold session composition while a control-only route is retained.
use std::sync::{mpsc, Arc, Barrier};
use std::time::Duration;

use engine_core::{subagent_completion::CompletionState, EngineHandle, EngineSession};
use engine_events::{CompletionAction, EngineCommand, EngineEvent};
use runtime::session_control::SessionStore;
use runtime::subagent_completion::CompletionJournal;
use runtime::Session;
use serde_json::Value;

const WAIT: Duration = Duration::from_secs(10);

fn replay(handle: &EngineHandle, storage_ref: Option<String>) -> Value {
    handle
        .commands
        .send(EngineCommand::Completion {
            id: Some(1),
            action: CompletionAction::Replay {
                storage_ref,
                after: None,
                legacy: false,
            },
        })
        .unwrap();
    loop {
        if let EngineEvent::CommandResult { id: 1, result } =
            handle.events.recv_timeout(WAIT).expect("replay stalled")
        {
            return result.unwrap();
        }
    }
}

#[test]
fn probe_only_route_confirms_context_and_shares_its_writer_with_replay() {
    let session = Session::new();
    let sid = session.session_id.clone();
    let cwd = std::env::temp_dir().join(format!("scode-cold-control-{sid}"));
    std::fs::create_dir(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let store = SessionStore::from_cwd(&cwd).unwrap();
    let path = store.create_handle(&sid).path;
    let session = session
        .with_workspace_root(&cwd)
        .with_persistence_path(&path)
        .with_session_store_root(store.sessions_dir());
    session.save_to_path(&path).unwrap();
    let owner = CompletionJournal::open(&session, &cwd, true).unwrap();
    owner.begin("saved", None).unwrap();
    let context = owner.commit("saved").unwrap();

    let route = CompletionState::stored(&sid, &cwd).unwrap();
    let (handle, attachment) = EngineSession::deferred(Arc::clone(&route));
    let probe = replay(&handle, None);
    assert_eq!(probe["sessionId"], sid);
    let storage_ref = probe["storageRef"].as_str().unwrap();
    let mut loaded = store.load_exact(&sid).unwrap().session;
    assert_eq!(
        attachment.confirm_loaded_session(&mut loaded, &cwd.join("wrong-workspace")),
        Err("completion journal identity mismatch".into())
    );
    assert_eq!(
        attachment.confirm_loaded_session(&mut loaded, &cwd),
        Err("session_writer_busy".into())
    );
    drop(owner);
    drop(session);

    let before = std::fs::read(&path).unwrap();
    let mut changed = loaded.clone();
    changed.model = Some("uncommitted".into());
    assert_eq!(
        attachment.confirm_loaded_session(&mut changed, &cwd),
        Err("source_context_unconfirmed".into())
    );
    attachment
        .confirm_loaded_session(&mut loaded, &cwd)
        .unwrap();

    let (done, finished) = mpsc::channel();
    let workspace = cwd.clone();
    let start = Arc::new(Barrier::new(2));
    let worker_start = Arc::clone(&start);
    let worker = std::thread::spawn(move || {
        worker_start.wait();
        for _ in 0..32 {
            route
                .confirm_loaded_session(&mut loaded, &workspace)
                .unwrap();
        }
        done.send(()).unwrap();
    });
    start.wait();
    for _ in 0..32 {
        let status = replay(&handle, Some(storage_ref.into()));
        assert_eq!(status["contextRef"]["digest"], context.digest);
    }
    finished.recv_timeout(WAIT).expect("cold load stalled");
    worker.join().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), before);
    drop(changed);
    drop(attachment);
    assert!(handle.shutdown(WAIT));
    std::fs::remove_dir_all(cwd).unwrap();
}
