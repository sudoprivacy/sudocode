//! Process-isolated because the opt-in is a host startup setting.
use std::sync::Arc;

use engine_host::managed_context::ManagedRuntimeContext;
use kernel::core::agents::registry::AgentDescriptor;
use kernel::kernel::Kernel;
use runtime::nexus_mailbox::PeerStorage;

#[test]
fn cohost_refuses_unqualified_storage_without_creating_a_fallback_log() {
    let desc = AgentDescriptor {
        pid: "process-7".into(),
        name: "alice".into(),
        zone_id: "root".into(),
        owner_id: "owner".into(),
        ..AgentDescriptor::default()
    };
    let storage = PeerStorage::VfsStreamV1;
    const OPT_IN: &str = "SUDOCODE_EXPERIMENT_VFS_PEER_STREAMS";
    std::env::set_var(OPT_IN, "0");
    {
        let kernel = Arc::new(Kernel::new());
        assert!(ManagedRuntimeContext::cohost_with_storage(&kernel, &desc, true, storage).is_err());
    }

    std::env::set_var(OPT_IN, "1");
    let kernel = Arc::new(Kernel::new());
    let objects = Arc::new(runtime::test_support::MemObjectStore::default());
    kernel
        .vfs_router_arc()
        .add_mount("/", "root", Some(objects), false);
    let open =
        |agent, auth| ManagedRuntimeContext::cohost_with_storage(&kernel, agent, auth, storage);
    assert!(open(&desc, false).is_err());
    let mut scoped = desc.clone();
    scoped.labels.insert(
        runtime::zone_context::ENV_NEXUS_RESOURCE_SCOPE.into(),
        "{}".into(),
    );
    assert!(open(&scoped, true).is_err());

    // This isolated kernel has neither the receiver service nor WAL.
    // Neither absence may select the legacy protocol, even on first send.
    let streams = open(&desc, true).unwrap().mailbox();
    assert!(streams.try_receive().is_err());
    assert!(streams.ensure_conversation("bob").is_err());
    let path = streams.transcript_path("bob");
    assert!(kernel.try_stat(&path, "root").unwrap().is_none());

    // The experiment alone cannot opt a legacy deployment into streams.
    let legacy = ManagedRuntimeContext::cohost(&kernel, &desc, true)
        .unwrap()
        .mailbox();
    legacy.ensure_conversation("bob").unwrap();
    assert!(kernel.try_stat(&path, "root").unwrap().is_some());
    assert!(streams.ensure_conversation("bob").is_err());
    assert_eq!(kernel.try_stat(&path, "root").unwrap().unwrap().size, 0);
}
