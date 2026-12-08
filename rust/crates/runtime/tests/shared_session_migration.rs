//! Exercise session storage admission and recovery on real native and stream backends.
use std::io;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use kernel::kernel::Kernel;
use runtime::fs_backend::{FsDirEntry, FsLock, FsMetadata, StdFsBackend};
use runtime::{FsBackend, KernelFsBackend, Session};

struct SessionFs {
    inner: Arc<dyn FsBackend>,
    pause_read: Mutex<Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>>,
    lost_append: Mutex<Option<AppendOutcome>>,
}

enum AppendOutcome {
    Complete,
    Partial,
}

impl FsBackend for SessionFs {
    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        let bytes = self.inner.read(path)?;
        let gate = self.pause_read.lock().unwrap().take();
        if let Some((captured, release)) = gate {
            captured.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        Ok(bytes)
    }
    fn fenced_locks(&self) -> bool {
        self.inner.fenced_locks()
    }
    fn try_lock(&self, path: &str, ttl_ms: u64) -> io::Result<Option<Arc<dyn FsLock>>> {
        self.inner.try_lock(path, ttl_ms)
    }
    fn recover_append_log(&self, path: &str) -> io::Result<()> {
        self.inner.recover_append_log(path)
    }
    fn tail_read(&self, path: &str, cursor: u64, wait_ms: u64) -> io::Result<(Vec<u8>, u64, bool)> {
        self.inner.tail_read(path, cursor, wait_ms)
    }
    fn write(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.inner.write(path, data)
    }
    fn append(&self, path: &str, data: &[u8]) -> io::Result<()> {
        let outcome = self.lost_append.lock().unwrap().take();
        if let Some(outcome) = outcome {
            let committed = match outcome {
                AppendOutcome::Complete => data,
                AppendOutcome::Partial => &data[..data.len() / 2],
            };
            self.inner.append(path, committed)?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture lost append response",
            ));
        }
        self.inner.append(path, data)
    }
    fn delete(&self, path: &str) -> io::Result<()> {
        self.inner.delete(path)
    }
    fn stat(&self, path: &str) -> io::Result<FsMetadata> {
        self.inner.stat(path)
    }
    fn readdir(&self, path: &str) -> io::Result<Vec<FsDirEntry>> {
        self.inner.readdir(path)
    }
    fn create_dir_all(&self, path: &str) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn canonicalize(&self, path: &str) -> io::Result<String> {
        self.inner.canonicalize(path)
    }
    fn symlink_metadata(&self, path: &str) -> io::Result<FsMetadata> {
        self.inner.symlink_metadata(path)
    }
    fn create_append_log(&self, path: &str, retention: u64) -> io::Result<()> {
        self.inner.create_append_log(path, retention)
    }
    fn is_append_stream(&self, path: &str) -> io::Result<bool> {
        self.inner.is_append_stream(path)
    }
}

#[test]
fn delayed_stream_migration_preserves_a_newer_continuation() {
    let kernel = Arc::new(Kernel::new());
    kernel.vfs_router_arc().add_mount(
        "/",
        "root",
        Some(Arc::new(runtime::test_support::MemObjectStore::default())),
        false,
    );
    let path = std::path::Path::new("/workspace/transcript.jsonl");
    kernel
        .create_stream(path.to_str().unwrap(), 1 << 20)
        .unwrap();
    let fs: Arc<dyn FsBackend> = Arc::new(KernelFsBackend::for_agent_descriptor(
        kernel,
        &kernel::core::agents::registry::AgentDescriptor {
            name: "agent-a".into(),
            owner_id: "test-owner".into(),
            zone_id: "root".into(),
            ..Default::default()
        },
        "/workspace",
    ));
    let mut legacy = Session::new();
    legacy.push_user_text("legacy prefix").unwrap();
    let mut snapshot: serde_json::Value =
        serde_json::from_str(&legacy.to_json().unwrap().render()).unwrap();
    for message in snapshot["messages"].as_array_mut().unwrap() {
        message.as_object_mut().unwrap().remove("history");
    }
    fs.append(path.to_str().unwrap(), format!("{snapshot}\n").as_bytes())
        .unwrap();
    let mut first = Session::load_from_path_with(fs.as_ref(), path)
        .unwrap()
        .with_fs_backend(Arc::clone(&fs));
    let second = Session::load_from_path_with(fs.as_ref(), path).unwrap();
    let (captured_tx, captured_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::channel();
    let paused = Arc::new(SessionFs {
        inner: Arc::clone(&fs),
        pause_read: Mutex::new(Some((captured_tx, release_rx))),
        lost_append: Mutex::default(),
    });
    let delayed = std::thread::spawn(move || {
        let mut second = second.with_fs_backend(paused);
        second.activate_persistence().unwrap();
        second.save_to_path(path).unwrap();
    });
    captured_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    first.activate_persistence().unwrap();
    first.push_user_text("newer continuation").unwrap();
    release_tx.send(()).unwrap();
    delayed.join().unwrap();
    let resumed = Session::load_from_path_with(fs.as_ref(), path).unwrap();
    assert_eq!(resumed.messages().len(), 2);
    assert_eq!(resumed.messages(), first.messages());
}

/// Native writes can lose a response after committing a whole record or only a
/// prefix. A subsequent save must neither replay a committed message nor let
/// the partial frame become an ancestor.
#[test]
fn native_uncertain_append_recovers_without_repeating_or_losing_messages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript.jsonl");
    let fs = Arc::new(SessionFs {
        inner: Arc::new(StdFsBackend),
        pause_read: Mutex::default(),
        lost_append: Mutex::default(),
    });
    let mut session = Session::new()
        .with_persistence_path(&path)
        .with_fs_backend(fs.clone());
    session.push_user_text("before fault").unwrap();
    *fs.lost_append.lock().unwrap() = Some(AppendOutcome::Complete);
    session
        .push_user_text("confirmed by on-disk record")
        .unwrap();
    let committed = std::fs::read(&path).unwrap();

    *fs.lost_append.lock().unwrap() = Some(AppendOutcome::Partial);
    assert!(session.push_user_text("incomplete record").is_err());
    let partial = std::fs::read(&path).unwrap();
    assert!(partial.starts_with(&committed) && partial.len() > committed.len());
    assert!(session.push_user_text("unconfirmed writer").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), partial);

    drop(session);
    let mut recovered = Session::load_from_path(&path).unwrap();
    assert_eq!(recovered.messages().len(), 2);
    recovered.push_user_text("after recovery").unwrap();
    let restored = Session::load_from_path(&path).unwrap();
    let expected = [
        "before fault",
        "confirmed by on-disk record",
        "after recovery",
    ];
    assert_eq!(restored.messages().len(), expected.len());
    for (message, text) in restored.messages().iter().zip(expected) {
        assert_eq!(
            message.blocks,
            runtime::ConversationMessage::user_text(text).blocks
        );
    }
}

/// Switching storage drops its prior receipts. Empty storage can be populated
/// from memory, while an existing unrelated session must retain its own bytes.
#[test]
fn native_rebinding_preserves_history_and_rejects_a_foreign_target() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.jsonl");
    let foreign = dir.path().join("foreign.jsonl");
    let copy = dir.path().join("copy.jsonl");
    let mut original = Session::new().with_persistence_path(&source);
    original.push_user_text("source only").unwrap();
    let mut other = Session::new().with_persistence_path(&foreign);
    other.push_user_text("foreign only").unwrap();
    drop(other);
    let foreign_bytes = std::fs::read(&foreign).unwrap();

    let stale = Session::load_from_path(&source).unwrap();
    let mut active = original.with_fs_backend(Arc::new(StdFsBackend));
    active.push_user_text("after rebinding same path").unwrap();
    let expected = active.messages().to_vec();
    drop(active);
    let newer = std::fs::read(&source).unwrap();
    assert!(matches!(
        stale.save_to_path(&source),
        Err(runtime::SessionError::SourceChanged)
    ));
    assert_eq!(std::fs::read(&source).unwrap(), newer);
    drop(stale);
    assert_eq!(
        Session::load_from_path(&source).unwrap().messages(),
        expected
    );

    let loaded = Session::load_from_path(&source).unwrap();
    let foreign_target = loaded.clone().with_persistence_path(&foreign);
    assert!(foreign_target.save_to_path(&foreign).is_err());
    assert_eq!(std::fs::read(&foreign).unwrap(), foreign_bytes);
    let empty_target = loaded.with_persistence_path(&copy);
    empty_target.save_to_path(&copy).unwrap();
    assert_eq!(Session::load_from_path(&copy).unwrap().messages(), expected);
}
