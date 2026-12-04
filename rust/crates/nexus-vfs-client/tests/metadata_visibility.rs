use std::sync::Arc;

use kernel::kernel::convenience::{KernelConvenience, MountOptions};
use kernel::kernel::{Kernel, OperationContext};
use kernel::meta_store::{FileMetadata, MetaStore, MetaStoreError, VisibilityError};
use nexus_vfs_client::{
    metadata_visibility, MetadataVisibility, MutationOutcome, NexusVfsClient, TargetAccess,
};
use tonic::transport::{server::TcpIncoming, Server};
use transport::auth::{AuthCredentials, AuthProvider};
use transport::grpc::{build_vfs_routes, DataPlaneReady};

const BEHIND: MetadataVisibility = MetadataVisibility::ReplicaBehind {
    required: u64::MAX,
    applied: 9,
};
const COMMITTED: MetadataVisibility = MetadataVisibility::CommittedNotVisible {
    committed: Some(u64::MAX),
    applied: 9,
};

fn delayed(reason: MetadataVisibility) -> MetaStoreError {
    MetaStoreError::Visibility(VisibilityError {
        reason,
        message: "test replica is applying entries".into(),
    })
}

struct DelayedReplica;

impl MetaStore for DelayedReplica {
    fn get(&self, path: &str) -> Result<Option<FileMetadata>, MetaStoreError> {
        if path == "/shared/blocked" {
            return Err(delayed(BEHIND));
        }
        Ok(None)
    }
    fn put(&self, path: &str, _: FileMetadata) -> Result<(), MetaStoreError> {
        assert_eq!(path, "/shared/new-dir");
        Err(delayed(COMMITTED))
    }
    fn exists(&self, path: &str) -> Result<bool, MetaStoreError> {
        Ok(self.get(path)?.is_some())
    }
    fn list(&self, _: &str) -> Result<Vec<FileMetadata>, MetaStoreError> {
        Ok(Vec::new())
    }
    fn delete(&self, _: &str) -> Result<bool, MetaStoreError> {
        panic!("unexpected deletion during mailbox setup")
    }
}

struct Agent;

impl AuthProvider for Agent {
    fn resolve(&self, _: &AuthCredentials<'_>) -> Result<OperationContext, tonic::Status> {
        let mut context = OperationContext::new("owner", "root", false, Some("agent-a"), false);
        context.subject_type = "agent".into();
        context.subject_id = Some("agent-a".into());
        Ok(context)
    }
}

fn check_mailbox_operations(endpoint: &str) {
    let fs = NexusVfsClient::connect(endpoint).unwrap();
    let path = "/shared/blocked";
    let check = |error: std::io::Error, expected| {
        assert_eq!(metadata_visibility(&error), Some(expected), "{error}");
        assert_eq!(MutationOutcome::of(&error), None, "{error}");
    };
    check(
        fs.stat(path, "").expect_err("Stat requires a visible row"),
        BEHIND,
    );
    check(
        fs.inspect_target(path, TargetAccess::Read, "")
            .err()
            .expect("InspectTarget requires a visible row"),
        BEHIND,
    );
    check(fs.read(path, "").unwrap_err(), BEHIND);
    check(fs.write(path, b"message".to_vec(), "").unwrap_err(), BEHIND);
    check(fs.ensure_dir("/shared/new-dir", "").unwrap_err(), COMMITTED);
}

#[test]
fn mailbox_setup_observes_the_replica_receipt_through_the_vfs_client() {
    let kernel = Arc::new(Kernel::new());
    let setup = OperationContext::new("setup", "root", true, None, true);
    kernel
        .mount(
            "/shared",
            MountOptions::new(&setup, "memory").with_metastore(Arc::new(DelayedReplica)),
        )
        .unwrap();
    let routes = build_vfs_routes(
        kernel,
        Arc::new(Agent),
        Arc::default(),
        DataPlaneReady::open(),
        contracts::constants::MAX_GRPC_MESSAGE_BYTES,
        "test",
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let (stop, done) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(
                Server::builder()
                    .add_routes(routes)
                    .serve_with_incoming_shutdown(TcpIncoming::from(listener), async {
                        let _ = done.await;
                    }),
            );
            let client =
                tokio::task::spawn_blocking(move || check_mailbox_operations(&endpoint)).await;
            let _ = stop.send(());
            server.await.unwrap().unwrap();
            client.unwrap();
        });
}
