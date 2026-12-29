//! `NexusVfsClient::unary` against real servers: a response comes back as its
//! bytes, a status comes back typed, and a call that never left this process
//! is told apart from one the server may have acted on.

use std::net::TcpListener;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use kernel::kernel::{Kernel, OperationContext};
use nexus_vfs_client::proto::{PingRequest, PingResponse};
use nexus_vfs_client::{Code, NexusVfsClient, UnaryError};
use prost::Message as _;
use tonic::service::Routes;
use tonic::transport::{server::TcpIncoming, Server};
use transport::auth::{AuthCredentials, AuthProvider};
use transport::grpc::{build_vfs_routes, DataPlaneReady};

const BUDGET: Duration = Duration::from_secs(20);

struct Agent;

impl AuthProvider for Agent {
    fn resolve(&self, _: &AuthCredentials<'_>) -> Result<OperationContext, tonic::Status> {
        Ok(OperationContext::new(
            "owner",
            "root",
            false,
            Some("agent-a"),
            false,
        ))
    }
}

/// Serve `routes` on a thread of its own. Sending on, or dropping, the
/// returned handle ends that thread's runtime and every connection with it.
fn serve(routes: Routes) -> (String, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                tokio::spawn(
                    Server::builder()
                        .add_routes(routes)
                        .serve_with_incoming(TcpIncoming::from(listener)),
                );
                let _ = stopped.await;
            });
    });
    (endpoint, stop)
}

/// A loopback endpoint nothing listens on.
fn closed_endpoint() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[test]
fn a_unary_call_returns_the_response_of_the_real_service() {
    let routes = build_vfs_routes(
        Arc::new(Kernel::new()),
        Arc::new(Agent),
        Arc::default(),
        DataPlaneReady::open(),
        contracts::constants::MAX_GRPC_MESSAGE_BYTES,
        "unary-test",
    );
    let (endpoint, _stop) = serve(routes);
    let client = NexusVfsClient::connect(&endpoint).unwrap();
    let request = PingRequest {
        auth_token: String::new(),
    };
    let reply = client
        .unary(
            "/nexus.grpc.vfs.NexusVFSService/Ping",
            request.encode_to_vec(),
            BUDGET,
        )
        .unwrap();
    let reply = PingResponse::decode(reply.as_slice()).unwrap();
    assert_eq!(reply.version, "unary-test");
    assert_eq!(reply.zone_id, "root");
    assert_eq!(reply.conditional_content_version, 1);
}

#[test]
fn a_status_comes_back_with_its_code_and_message() {
    async fn refuse(request: axum::extract::Request) -> axum::response::Response {
        let code = request
            .uri()
            .path()
            .rsplit('/')
            .next()
            .and_then(|code| code.parse::<i32>().ok())
            .expect("the code to answer with");
        tonic::Status::new(Code::from(code), "refused by the test").into_http()
    }

    let (endpoint, _stop) = serve(axum::Router::new().fallback(refuse).into());
    let client = NexusVfsClient::connect(&endpoint).unwrap();
    for expected in [
        Code::PermissionDenied,
        Code::InvalidArgument,
        Code::FailedPrecondition,
        Code::Unauthenticated,
        Code::Unimplemented,
        Code::Unknown,
        Code::Unavailable,
        Code::Internal,
    ] {
        let path = format!("/test.Status/{}", expected as i32);
        match client.unary(&path, Vec::new(), BUDGET) {
            Err(UnaryError::Failed { code, message }) => {
                assert_eq!(code, expected);
                assert_eq!(message, "refused by the test");
            }
            other => panic!("{expected:?}: {other:?}"),
        }
    }
}

#[test]
fn a_call_that_reaches_no_server_is_not_sent() {
    let client = NexusVfsClient::connect(&closed_endpoint()).unwrap();
    let unreachable = client.unary("/test.Service/Method", Vec::new(), BUDGET);
    assert!(
        matches!(unreachable, Err(UnaryError::NotSent(_))),
        "{unreachable:?}"
    );

    let (endpoint, _stop) = serve(axum::Router::new().into());
    let client = NexusVfsClient::connect(&endpoint).unwrap();
    for (path, timeout) in [
        ("not a method path", BUDGET),
        ("/test.Service/Method", Duration::ZERO),
        ("/test.Service/Method", Duration::from_secs(3600)),
    ] {
        let refused = client.unary(path, Vec::new(), timeout);
        assert!(
            matches!(refused, Err(UnaryError::NotSent(_))),
            "{path} {timeout:?}: {refused:?}"
        );
    }
}

/// The server has the request and its answer never arrives: by a lost
/// connection, and by a deadline. Neither is a call that was not sent.
#[test]
fn a_call_the_server_received_and_did_not_answer_has_failed() {
    fn holding() -> (Routes, mpsc::Receiver<()>) {
        let (arrived, arrivals) = mpsc::channel();
        let hold = move || {
            let arrived = arrived.clone();
            async move {
                let _ = arrived.send(());
                std::future::pending::<axum::response::Response>().await
            }
        };
        (axum::Router::new().fallback(hold).into(), arrivals)
    }

    let (routes, arrivals) = holding();
    let (endpoint, stop) = serve(routes);
    let client = NexusVfsClient::connect(&endpoint).unwrap();
    let call = std::thread::spawn(move || client.unary("/test.Service/Hold", Vec::new(), BUDGET));
    arrivals.recv_timeout(BUDGET).expect("the request arrived");
    drop(stop);
    let lost = call.join().unwrap();
    assert!(matches!(lost, Err(UnaryError::Failed { .. })), "{lost:?}");

    let (routes, arrivals) = holding();
    let (endpoint, _stop) = serve(routes);
    let client = NexusVfsClient::connect(&endpoint).unwrap();
    let late = client.unary("/test.Service/Hold", Vec::new(), Duration::from_secs(2));
    arrivals.try_recv().expect("the request arrived");
    assert!(
        matches!(
            late,
            Err(UnaryError::Failed {
                code: Code::DeadlineExceeded | Code::Cancelled,
                ..
            })
        ),
        "{late:?}"
    );
}
