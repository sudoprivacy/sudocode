//! End-to-end proof that `agent_list` discovers a peer provisioned through the
//! `Mailbox` conversation contract — over the session's backend, not a probed
//! filename on local disk.
//!
//! This is the regression guard for the discovery bug: `agent_list` used to
//! probe `<pair-root>/agents/<name>/chat-with-me`, a file the conversation
//! contract stopped creating, so it discovered nobody real while its
//! hand-planted unit fixtures kept CI green. Here presence is provisioned the
//! way production does it — `Mailbox::ensure_presence()` — so the next
//! convention change breaks this test instead of hiding behind it.

use std::sync::Arc;

use runtime::mailbox::{Mailbox, MailboxScope};
use serde_json::{json, Value};

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A unique temp dir for one test's mailbox root + agent store.
fn temp_root(label: &str) -> std::path::PathBuf {
    // pid plus a counter, not a clock. These tests run on threads of one binary and
    // a nanosecond read is not guaranteed to differ between them — on macOS it
    // measurably does not. Two tests sharing a root would see each other's agents,
    // and this file's whole subject is which agents are visible.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("agent-list-e2e-{label}-{}-{n}", std::process::id()))
}

#[test]
fn agent_list_discovers_a_peer_provisioned_through_the_mailbox() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("peer");
    std::fs::create_dir_all(&root).unwrap();
    // Isolate the sub-agent store so no stray manifest leaks into the list.
    let store = root.join("agent-store");
    std::env::set_var("SUDOCODE_AGENT_STORE", &store);

    // A peer "alice" announces herself in the shared namespace, exactly as a
    // second scode would on first run.
    let alice = Mailbox::workspace_local(&root, "alice".to_string());
    alice.ensure_presence().expect("alice announces presence");

    // "me" is the session doing the discovery. Scope its mailbox onto this
    // thread so `collect_agent_list` (via `sending_mailbox()`) uses it — the
    // same handle `send` resolves.
    let me = Arc::new(Mailbox::workspace_local(&root, "me".to_string()));
    let _scope = MailboxScope::enter(me);

    // The host filesystem, because `SUDOCODE_AGENT_STORE` above names a host
    // directory: the sub-agent half of the list is read through the session's
    // backend, which for this test's session is the host.
    let rows = tools::collect_agent_list(
        &std::collections::BTreeSet::default(),
        &runtime::fs_backend::StdFsBackend,
    )
    .expect("collect_agent_list should succeed when the namespace is readable");
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();

    assert!(
        names.contains(&"alice"),
        "agent_list must discover the presence-provisioned peer; got {names:?}"
    );
    assert!(
        !names.contains(&"me"),
        "an agent is not its own peer; got {names:?}"
    );
    let alice_row = rows.iter().find(|r| r.name == "alice").unwrap();
    assert_eq!(alice_row.kind, "peer");
    assert_eq!(alice_row.send_to, "alice");

    std::env::remove_var("SUDOCODE_AGENT_STORE");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn collect_agent_list_surfaces_a_read_failure_instead_of_empty() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // "Can't read the namespace" must NOT masquerade as "nobody is here" — the
    // regression sudocode#786 flagged (unwrap_or_default swallowing the Err).
    // Force a genuine read error by making the agents path a regular FILE, so
    // readdir fails rather than returning an empty listing.
    let root = temp_root("readfail");
    std::fs::create_dir_all(&root).unwrap();
    let store = root.join("agent-store");
    std::env::set_var("SUDOCODE_AGENT_STORE", &store);

    let me = Arc::new(Mailbox::workspace_local(&root, "me".to_string()));
    // agents_dir is `<root>/agents`; plant a file there so readdir errors.
    std::fs::write(root.join("agents"), b"not a directory").unwrap();
    let _scope = MailboxScope::enter(me);

    let result = tools::collect_agent_list(
        &std::collections::BTreeSet::default(),
        &runtime::fs_backend::StdFsBackend,
    );
    assert!(
        result.is_err(),
        "a namespace read failure must surface as Err, not an empty list; got {result:?}"
    );

    std::env::remove_var("SUDOCODE_AGENT_STORE");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn send_schema_and_admission_agree_before_any_append() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let schema = tools::mvp_tool_specs()
        .into_iter()
        .find(|spec| spec.name == "send")
        .unwrap()
        .input_schema;
    assert_eq!(schema["required"], json!(["to", "message", "summary"]));
    assert_eq!(schema["additionalProperties"], false);
    for field in ["to", "message", "summary"] {
        assert_eq!(schema["properties"][field]["minLength"], 1);
    }
    let delivery = &schema["properties"]["delivery"];
    assert_eq!(delivery["enum"], json!(["steer", "queue"]));

    let root = temp_root("send-schema");
    let store = root.join("agent-store");
    std::fs::create_dir_all(&store).unwrap();
    std::env::set_var("SUDOCODE_AGENT_STORE", &store);
    let me = Arc::new(Mailbox::workspace_local(&root, "me".into()));
    let peer = Mailbox::workspace_local(&root, "peer".into());
    me.ensure_presence().unwrap();
    peer.ensure_presence().unwrap();
    let _scope = MailboxScope::enter(Arc::clone(&me));
    let valid = json!({"to":"peer","message":"  exact 🧪\n","summary":" preview "});
    for field in ["to", "message", "summary"] {
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(tools::execute_tool("send", &missing).is_err());
    }
    for delivery in [Value::Null, json!({"queue":null}), json!("interrupt")] {
        let mut invalid = valid.clone();
        invalid["delivery"] = delivery;
        assert!(tools::execute_tool("send", &invalid).is_err());
    }
    let mut blank = valid.clone();
    blank["summary"] = json!(" \t");
    assert!(tools::execute_tool("send", &blank).is_err());
    let null_preview = json!({"to":"*", "message":"legacy", "summary":null});
    assert!(tools::execute_tool("send", &null_preview).is_err());
    assert!(!std::path::Path::new(&me.transcript_path("peer")).exists());

    tools::execute_tool("send", &valid).unwrap();
    // An existing native caller may still omit the preview on a broadcast.
    tools::execute_tool("send", &json!({"to":"*", "message":"legacy"})).unwrap();
    let (frames, _) = peer.poll_conversation("me", 0, 0).unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].body, "  exact 🧪\n");
    assert_eq!(frames[0].summary.as_deref(), Some(" preview "));
    assert_eq!(frames[1].body, "legacy");
    assert_eq!(frames[1].summary, None);
    std::env::remove_var("SUDOCODE_AGENT_STORE");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn broadcast_reports_partial_progress_without_resending() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("broadcast");
    let store = root.join("agent-store");
    std::fs::create_dir_all(&store).unwrap();
    std::env::set_var("SUDOCODE_AGENT_STORE", &store);
    let peers = root.join("peers");
    let me = Arc::new(Mailbox::workspace_local(&peers, "me".into()));
    let alice = Mailbox::workspace_local(&peers, "alice".into());
    let bob = Mailbox::workspace_local(&peers, "bob".into());
    let carol = Mailbox::workspace_local(&peers, "carol".into());
    for mailbox in [me.as_ref(), &alice, &bob, &carol] {
        mailbox.ensure_presence().unwrap();
    }
    let _scope = MailboxScope::enter(Arc::clone(&me));

    // All three addresses resolve. Only the second transcript cannot open.
    let path = std::path::PathBuf::from(me.transcript_path("bob"));
    let blocked = path.parent().unwrap();
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(blocked, b"occupied").unwrap();
    let error = tools::execute_tool(
        "send",
        &json!({"to":"*", "message":"notice", "summary":"team"}),
    )
    .unwrap_err();
    assert!(error.contains("Broadcast stopped at \"bob\""), "{error}");
    assert!(error.contains("Do not repeat the broadcast"), "{error}");
    assert!(error.contains("Confirmed appends = [\"alice\"]"), "{error}");
    assert!(error.contains("Not attempted = [\"carol\"]"), "{error}");
    let cid = blocked.file_name().unwrap().to_str().unwrap();
    assert!(error.contains(cid), "original storage error lost: {error}");
    assert_eq!(std::fs::read(blocked).unwrap(), b"occupied");
    assert!(!std::path::Path::new(&me.transcript_path("carol")).exists());
    let (first, _) = alice.poll_conversation("me", 0, 0).unwrap();
    assert_eq!(first.len(), 1);
    assert!(first[0].send_id.is_some());

    tools::execute_tool(
        "send",
        &json!({"to":"carol", "message":"notice", "summary":"team"}),
    )
    .unwrap();
    let (again, _) = alice.poll_conversation("me", 0, 0).unwrap();
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].send_id, first[0].send_id);
    let (last, _) = carol.poll_conversation("me", 0, 0).unwrap();
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].body, "notice");
    std::env::remove_var("SUDOCODE_AGENT_STORE");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_peer_never_redirects_to_a_live_task_with_the_same_id() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("peer-selector");
    let task_root = root.join("task");
    let peer_root = root.join("peers");
    let store = root.join("agent-store");
    std::fs::create_dir_all(&store).unwrap();
    std::env::set_var("SUDOCODE_AGENT_STORE", &store);
    let signal = runtime::HookAbortSignal::default();
    tools::register_agent_runtime("worker", signal.clone(), task_root.display().to_string())
        .unwrap();
    let task = Mailbox::workspace_local(&task_root, "worker".into());
    let peer = Mailbox::workspace_local(&peer_root, "worker".into());
    let me = Arc::new(Mailbox::workspace_local(&peer_root, "me".into()));
    let _scope = MailboxScope::enter(Arc::clone(&me));
    me.ensure_presence().unwrap();
    let send = |to: &str, body: &str| {
        tools::execute_tool("send", &json!({"to":to,"message":body,"summary":"scope"}))
    };

    // A real task can receive an ordinary send. Its ID and the sender's
    // own directory entry must never satisfy an explicit peer requirement.
    send("worker", "task only").unwrap();
    for to in [
        "peer:worker",
        "peer:me",
        "peer:",
        "peer:*",
        "peer:peer:worker",
        "peer:../worker",
    ] {
        assert!(send(to, "forbidden").is_err(), "{to}");
    }
    assert!(!me.has_recipient("worker").unwrap());
    assert!(!std::path::Path::new(&me.transcript_path("worker")).exists());

    // This peer is offline. Its exact name also matches the live local task.
    peer.ensure_presence().unwrap();
    let error = send("worker", "ambiguous").unwrap_err();
    assert!(error.contains("ambiguous agent address"), "{error}");
    let raw = send("peer:worker", "peer only").unwrap();
    let receipt: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(receipt["routing"]["target"], "@worker");
    for (inbox, body) in [(&peer, "peer only"), (&task, "task only")] {
        let (messages, _) = inbox.poll_conversation("me", 0, 0).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].to, "worker");
        assert_eq!(messages[0].body, body);
    }
    assert!(!signal.is_aborted());
    tools::unregister_agent_abort_signal("worker");
    std::env::remove_var("SUDOCODE_AGENT_STORE");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn copied_addresses_preserve_same_name_peers_and_tasks_and_fail_closed() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = temp_root("copied-addresses");
    let store = root.join("agent-store");
    std::fs::create_dir_all(&store).unwrap();
    std::env::set_var("SUDOCODE_AGENT_STORE", &store);
    seed_same_name_tasks(&store);
    let peer_root = root.join("peers");
    let peer = Mailbox::workspace_local(&peer_root, "alice".into());
    peer.ensure_presence().unwrap();
    let outbox = runtime::send_outbox::SendOutbox::new(root.join("outbox"));
    let envelope: runtime::agent_mailbox::MailboxEnvelope = serde_json::from_value(json!({
        "send_id":"discovery-must-not-drain", "to":"alice", "from":"me", "body":"previous"
    }))
    .unwrap();
    outbox.queue(&envelope).unwrap();
    let queued = outbox.list().unwrap().pop().unwrap();
    outbox
        .settle(&queued, runtime::send_outbox::SendOutcome::Delivered)
        .unwrap();
    let me = Arc::new(Mailbox::workspace_local(&peer_root, "me".into()).with_outbox(outbox));
    let _scope = MailboxScope::enter(Arc::clone(&me));
    let listing: Value =
        serde_json::from_str(&tools::execute_tool("agent_list", &json!({})).unwrap()).unwrap();
    assert_eq!(listing.as_object().unwrap().len(), 1);
    let repeated: Value =
        serde_json::from_str(&tools::execute_tool("agent_list", &json!({})).unwrap()).unwrap();
    assert_eq!(
        listing, repeated,
        "repeated discovery preserves pending outcomes"
    );
    for input in [
        json!({"active_only":true}),
        json!({"active_only":false}),
        json!({"unknown":null}),
        json!(null),
    ] {
        assert!(
            tools::execute_tool("agent_list", &input).is_err(),
            "{input}"
        );
    }
    let rows = listing["agents"].as_array().unwrap();
    let names = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        names,
        std::collections::BTreeSet::from(["alice", "task-one", "task-two"])
    );
    assert_eq!(
        rows.len(),
        3,
        "a same-name peer and tasks must remain distinct"
    );
    for row in rows {
        assert_discovered_address_routes(row);
    }
    assert!(
        me.take_settled_outcomes().is_empty(),
        "send reports the outcome exactly once"
    );
    let (messages, _) = peer.poll_conversation("me", 0, 0).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].body, "alice");

    // A namespace-qualified or path-like name is not an address: it is refused
    // before anything is written, instead of becoming a path segment.
    let transcript = me.transcript_path("alice");
    let before = std::fs::read(&transcript).unwrap();
    for to in [
        "local:alice",
        "../alice",
        "a\\b",
        ".",
        "..",
        "alice.",
        " alice",
        "ali\nce",
    ] {
        let error = tools::execute_tool(
            "send",
            &json!({"to": to, "message": "must not deliver", "summary": "negative"}),
        )
        .unwrap_err();
        assert!(error.contains("agent name"), "{error}");
    }
    assert_eq!(std::fs::read(&transcript).unwrap(), before);

    assert_exact_routes_and_collisions(&peer_root, &me);
    assert_manifest_errors_fail_closed(&store, &me);
    std::env::remove_var("SUDOCODE_AGENT_STORE");
    std::fs::remove_dir_all(root).unwrap();
}

fn assert_exact_routes_and_collisions(peer_root: &std::path::Path, me: &Mailbox) {
    let literal = "peer.东京";
    let peer = Mailbox::workspace_local(peer_root, literal.into());
    peer.ensure_presence().unwrap();
    let listing: Value =
        serde_json::from_str(&tools::execute_tool("agent_list", &json!({})).unwrap()).unwrap();
    let row = listing["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == literal)
        .unwrap();
    assert_eq!(row, &json!({"name":literal, "active":false}));
    tools::execute_tool(
        "send",
        &json!({"to":row["name"],"message":"literal","summary":"address"}),
    )
    .unwrap();
    let (messages, _) = peer.poll_conversation("me", 0, 0).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].to, literal);
    assert!(!std::path::Path::new(&me.transcript_path("peer___")).exists());

    let collision = Mailbox::workspace_local(peer_root, "task-one".into());
    collision.ensure_presence().unwrap();
    for (tool, input) in [
        ("agent_list", json!({})),
        (
            "send",
            json!({"to":"task-one","message":"ambiguous","summary":"negative"}),
        ),
    ] {
        let error = tools::execute_tool(tool, &input).unwrap_err();
        assert!(error.contains("ambiguous agent address"), "{error}");
    }
    assert!(!std::path::Path::new(&me.transcript_path("task-one")).exists());
}

fn assert_discovered_address_routes(row: &Value) {
    assert!(row.get("pid").is_none(), "a task ID is not an OS PID");
    let address = row["name"].as_str().unwrap();
    if address == "alice" {
        assert_eq!(row, &json!({"name":"alice", "active":false}));
        assert_eq!(row["active"], false, "no runtime host saw the peer online");
        let receipt = tools::execute_tool(
            "send",
            &json!({
                "to": address, "message": address, "summary": "address roundtrip",
            }),
        )
        .unwrap();
        let receipt: Value = serde_json::from_str(&receipt).unwrap();
        let earlier = receipt["earlier_queued_sends"]
            .as_array()
            .expect("discovery must preserve the outbox");
        assert_eq!(earlier.len(), 1);
        assert!(earlier[0].as_str().unwrap().contains("alice"));
    } else {
        assert!(matches!(address, "task-one" | "task-two"));
        assert_eq!(
            row,
            &json!({"name":address, "description":"test worker", "active":false})
        );
        assert_eq!(row["active"], false, "a manifest cannot prove liveness");
        let error = tools::execute_tool(
            "send",
            &json!({
                "to": address, "message": "must not deliver", "summary": "stale task",
            }),
        )
        .unwrap_err();
        assert!(error.contains("no active runtime"), "{error}");
    }
}

fn assert_manifest_errors_fail_closed(store: &std::path::Path, me: &Mailbox) {
    std::fs::write(store.join("broken-task.json"), "{incomplete manifest").unwrap();
    std::fs::create_dir(store.join("unreadable-task.json")).unwrap();
    for task in ["broken-task", "unreadable-task"] {
        let transcript = me.transcript_path(task);
        assert!(!std::path::Path::new(&transcript).exists());
        let error = tools::execute_tool(
            "send",
            &json!({
                "to": task, "message": "must not deliver", "summary": "invalid task",
            }),
        )
        .expect_err("an unreadable task manifest must not turn a task handle into a peer name");
        assert!(error.contains("manifest"), "{error}");
        assert!(!std::path::Path::new(&transcript).exists());
    }
}

fn seed_same_name_tasks(store: &std::path::Path) {
    for id in ["task-one", "task-two"] {
        let path = store.join(format!("{id}.json"));
        std::fs::write(
            &path,
            serde_json::json!({
                "agentId": id, "name": "alice", "description": "test worker",
                "status": "running", "outputFile": "unused", "manifestFile": path,
                "createdAt": "1", "derivedState": "running",
            })
            .to_string(),
        )
        .unwrap();
    }
}
