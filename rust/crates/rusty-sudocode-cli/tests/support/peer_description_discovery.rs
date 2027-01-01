//! Check both projections against the same description published by compaction.
use std::sync::Arc;

use runtime::fs_backend::StdFsBackend;
use runtime::mailbox::{local_pair_root_in, Mailbox, MailboxScope};
use serde_json::Value;

use super::common::TestEnv;

pub(super) fn assert_views(env: &TestEnv, observer: &str, author: &Value, description: &Value) {
    assert_eq!(author["description"], description["description"]);
    assert!(author["active"].is_boolean());
    assert!(author
        .as_object()
        .unwrap()
        .keys()
        .all(|key| matches!(key.as_str(), "name" | "active" | "description")));

    // The navigator gets the timestamp from the same mailbox, independently
    // of whether the author is online. Never derive it from the read time.
    let _workspace = runtime::WorkspaceRootScope::enter(env.workspace_root());
    let _scope = MailboxScope::enter(Arc::new(Mailbox::workspace_local(
        &local_pair_root_in(env.config_home()),
        observer.into(),
    )));
    let directory = tools::collect_agent_directory(&StdFsBackend, None).unwrap();
    let peer = directory["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "peer" && row["send_to"] == author["name"])
        .expect("the navigator must resolve the address returned to the model");
    assert_eq!(peer["description"], author["description"]);
    assert_eq!(peer["active"], author["active"]);
    assert!(description["updated_at"].is_string());
    assert_eq!(peer["description_updated_at"], description["updated_at"]);
}
