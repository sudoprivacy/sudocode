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
    check(
        fs.stream_write(path, b"frame".to_vec(), "").unwrap_err(),
        BEHIND,
    );
    check(fs.ensure_dir("/shared/new-dir", "").unwrap_err(), COMMITTED);
}

#[test]
fn mailbox_setup_observes_the_replica_receipt_through_the_vfs_client() {
    with_server(delayed_routes(), check_mailbox_operations);
}

fn delayed_routes() -> tonic::service::Routes {
    let kernel = Arc::new(Kernel::new());
    let setup = OperationContext::new("setup", "root", true, None, true);
    kernel
        .mount(
            "/shared",
            MountOptions::new(&setup, "memory").with_metastore(Arc::new(DelayedReplica)),
        )
        .unwrap();
    routes(kernel)
}

fn routes(kernel: Arc<Kernel>) -> tonic::service::Routes {
    build_vfs_routes(
        kernel,
        Arc::new(Agent),
        Arc::default(),
        DataPlaneReady::open(),
        contracts::constants::MAX_GRPC_MESSAGE_BYTES,
        "test",
    )
}

fn with_server(routes: tonic::service::Routes, check: impl FnOnce(&str) + Send + 'static) {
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
            let client = tokio::task::spawn_blocking(move || check(&endpoint)).await;
            let _ = stop.send(());
            server.await.unwrap().unwrap();
            client.unwrap();
        });
}

#[test]
fn interrupt_a_parked_call_without_retiring_the_transport() {
    use axum::extract::{Request, State};
    use axum::middleware::{self, Next};
    use axum::response::Response;
    use std::time::Duration;
    use tokio::sync::Notify;

    async fn stall_call(
        State(entered): State<Arc<Notify>>,
        request: Request,
        next: Next,
    ) -> Response {
        if request.uri().path().ends_with("/Call") {
            entered.notify_one();
            // A bounded unresponsive server. Only the client's cancellation
            // can produce Interrupted before the close phase expires.
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        next.run(request).await
    }

    let entered = Arc::new(Notify::new());
    let slow = middleware::from_fn_with_state(entered.clone(), stall_call);
    let service = delayed_routes().into_axum_router().layer(slow);
    with_server(service.into(), move |endpoint| {
        let client = NexusVfsClient::connect(endpoint).unwrap();
        let check = || {
            let error = client.stat("/shared/blocked", "").unwrap_err();
            assert_eq!(metadata_visibility(&error), Some(BEHIND));
        };
        check();
        let stop = Box::pin(async move { entered.notified().await });
        let start = std::time::Instant::now();
        let error = client
            .call_with_cancellation("test.wait", b"{}", "", Some(stop))
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert!(start.elapsed() < Duration::from_secs(1));
        check();
    });
}

#[test]
fn a_lost_stream_append_reply_preserves_uncertainty_and_the_replica_receipt() {
    use axum::{
        extract::Request,
        middleware::{self, Next},
        response::Response,
    };
    use contracts::metadata_visibility::GRPC_TRAILER;
    use tonic::metadata::MetadataValue;

    // The real service appends the frame first. Replace only the reply so the
    // client has the same evidence as a sender whose delivery is unresolved.
    async fn lose_append_reply(request: Request, next: Next) -> Response {
        let append = request.uri().path().ends_with("/StreamWriteNowait");
        let reply = next.run(request).await;
        if append {
            let mut status = tonic::Status::unavailable("reply lost after append");
            let encoded = serde_json::to_vec(&BEHIND.wire_data()).unwrap();
            status
                .metadata_mut()
                .insert_bin(GRPC_TRAILER, MetadataValue::from_bytes(&encoded));
            return status.into_http();
        }
        reply
    }

    let kernel = Arc::new(Kernel::new());
    let setup = OperationContext::new("setup", "root", true, None, true);
    kernel
        .mount(
            "/shared",
            MountOptions::new(&setup, "memory").with_metastore(Arc::new(
                kernel::meta_store::LocalMetaStore::in_memory().unwrap(),
            )),
        )
        .unwrap();
    let routes = routes(kernel)
        .into_axum_router()
        .layer(middleware::from_fn(lose_append_reply));
    with_server(routes.into(), |endpoint| {
        let client = NexusVfsClient::connect(endpoint).unwrap();
        let path = "/shared/transcript";
        let frame = b"original message ID and payload";
        client.ensure_stream(path, "", 65_536, "").unwrap();
        let error = client.stream_write(path, frame.to_vec(), "").unwrap_err();
        let read = client.stream_read_at(path, 0, false, 0, "").unwrap();
        assert_eq!(read.data, frame);
        assert!(
            client
                .stream_read_at(path, read.next_offset, false, 0, "")
                .unwrap()
                .eof
        );
        assert_eq!(metadata_visibility(&error), Some(BEHIND));
        assert_eq!(MutationOutcome::of(&error), Some(MutationOutcome::Unknown));
    });
}
