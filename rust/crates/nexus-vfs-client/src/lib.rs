mod errors;
mod unary;

use errors::{grpc_result, mutation_result, vfs_err};
pub use errors::{metadata_visibility, visibility_error, MetadataVisibility, MutationOutcome};
pub use tonic::Code;
pub use unary::UnaryError;

pub use kernel::kernel::conditional_content::{
    ConditionalContentError, ConditionalContentResult, VersionedContent,
};
pub use kernel::kernel::vfs_proto as proto;

use kernel::core::rpc_transport::conditional_content;
use kernel::kernel::KernelError;

use proto::nexus_vfs_service_client::NexusVfsServiceClient;
use proto::{
    CallRequest, DeleteRequest, InspectTargetRequest, LockRequest, ReadRequest, ReaddirRequest,
    RenameRequest, SetattrRequest, StatRequest, StreamReadAtRequest, StreamWriteRequest,
    UnlockRequest, WriteRequest,
};
use std::io;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;
use tonic::codegen::http::uri::PathAndQuery;

pub struct StreamReadResult {
    pub data: Vec<u8>,
    pub next_offset: u64,
    pub eof: bool,
    pub timed_out: bool,
}

/// One typed read, including the resolved entry type and stream continuation.
pub struct VfsReadResult {
    pub data: Vec<u8>,
    pub entry_type: i32,
    pub next_offset: Option<u64>,
}

/// A resolved path and optional entry classification, without content metadata.
pub struct VfsIoTarget {
    pub path: String,
    pub entry_type: Option<i32>,
}

pub use proto::inspect_target_request::Access as TargetAccess;

/// `DT_STREAM` entry-type code (mirrors the kernel `entry_type`), passed to
/// `Setattr` when provisioning a mailbox `DT_STREAM`.
const DT_STREAM: i32 = 4;

/// `DT_DIR` entry-type code, for reading `Readdir` results back.
const DT_DIR: u32 = 1;

/// The same `DT_DIR` code as `Setattr` takes it. `Readdir` reports entry types as
/// `u32` and `Setattr` accepts them as `i32`, so the one value needs both spellings;
/// naming the second rather than casting at the call site keeps the cast off the
/// path where a wrong entry type is a silent mis-provision (`DT_LINK = 3` and
/// `DT_PIPE = 3` once cost this project a chat-list index that was a pipe).
#[allow(
    clippy::cast_possible_wrap,
    reason = "DT_DIR is the fixed protocol constant 1."
)]
const DT_DIR_SETATTR: i32 = DT_DIR as i32;

/// `DT_LINK` entry-type code for `Setattr`.
///
/// **6, not 3.** 3 is `DT_PIPE`'s discriminant, and the A2A chat-list index was once
/// written with it: the syscall dispatches on the integer, so there was no compile
/// error and no runtime error — the index was simply a pipe, while every
/// path-composition test stayed green.
const DT_LINK_SETATTR: i32 = 6;

type CallCancellation = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

enum VfsOp {
    ReadVersioned {
        request: proto::ReadVersionedRequest,
        resp: mpsc::SyncSender<Result<Option<VersionedContent>, ConditionalContentError>>,
    },
    WriteStreamOnce {
        request: proto::WriteStreamOnceRequest,
        resp: mpsc::SyncSender<Result<u64, ConditionalContentError>>,
    },
    WriteIfVersion {
        request: proto::WriteIfVersionRequest,
        resp: mpsc::SyncSender<Result<ConditionalContentResult, ConditionalContentError>>,
    },
    Lock {
        request: LockRequest,
        resp: mpsc::SyncSender<io::Result<Option<String>>>,
    },
    Unlock {
        request: UnlockRequest,
        resp: mpsc::SyncSender<io::Result<bool>>,
    },
    Read {
        path: String,
        auth_token: String,
        offset: u64,
        timeout_ms: u64,
        resp: mpsc::SyncSender<io::Result<VfsReadResult>>,
    },
    Write {
        path: String,
        content: Vec<u8>,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<()>>,
    },
    Delete {
        path: String,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<()>>,
    },
    /// `sys_rename`: one metadata move on the node. The node refuses stream and
    /// pipe entries and cross-mount moves; those refusals are the answer.
    Rename {
        path: String,
        new_path: String,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<()>>,
    },
    /// Generic Call RPC — method name + JSON payload.
    Call {
        method: String,
        payload: Vec<u8>,
        auth_token: String,
        deadline: std::time::Instant,
        cancel: Option<CallCancellation>,
        resp: mpsc::SyncSender<io::Result<Vec<u8>>>,
    },
    /// Append one frame to a `DT_STREAM`; returns the offset it landed at.
    StreamWrite {
        path: String,
        data: Vec<u8>,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<u64>>,
    },
    /// Read a `DT_STREAM` at `offset`; returns `(data, next_offset, eof)`.
    /// When `blocking`, the server parks up to `timeout_ms` waiting for the
    /// next frame (returning `eof` on timeout) — the event-driven mailbox tail.
    StreamReadAt {
        path: String,
        offset: u64,
        blocking: bool,
        timeout_ms: u64,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<StreamReadResult>>,
    },
    /// `sys_setattr(<entry_type>)` — create (or no-op if present) a typed entry at
    /// `path`. Returns whether it was freshly created.
    ///
    /// One op for every typed provision rather than one per type: a stream and a
    /// directory differ only by the `entry_type` the kernel dispatches on, and a
    /// second arm would be the same request assembled a second way.
    EnsureEntry {
        request: Box<SetattrRequest>,
        resp: mpsc::SyncSender<io::Result<bool>>,
    },
    /// `Stat` — the TYPED RPC, not the generic Call surface.
    Stat {
        path: String,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<VfsStat>>,
    },
    InspectTarget {
        request: InspectTargetRequest,
        resp: mpsc::SyncSender<io::Result<VfsIoTarget>>,
    },
    /// `Readdir` — the TYPED RPC, not the generic Call surface.
    Readdir {
        path: String,
        auth_token: String,
        resp: mpsc::SyncSender<io::Result<Vec<VfsDirEntry>>>,
    },
    /// One unary call on any service of the endpoint, as encoded bytes.
    Unary {
        path: PathAndQuery,
        request: Vec<u8>,
        deadline: std::time::Instant,
        resp: mpsc::SyncSender<Result<Vec<u8>, UnaryError>>,
    },
}

/// Sync wrapper around the nexus VFS gRPC client.
///
/// Maintains a background tokio thread; all public methods are blocking
/// and can be called from any synchronous context, including outside of
/// an async runtime.
pub struct NexusVfsClient {
    // Unbounded so the sync public methods can enqueue an op from ANY context
    // — including from within a tokio runtime (scode's async tool executor).
    // `UnboundedSender::send` is synchronous and never blocks the caller, so it
    // cannot trigger tokio's "block the current thread from within a runtime"
    // panic the way the bounded channel's `blocking_send` did. The caller then
    // blocks on the per-op std channel until the background thread replies.
    tx: tokio::sync::mpsc::UnboundedSender<VfsOp>,
}

/// mTLS material for [`NexusVfsClient::connect_tls`].
struct TlsMaterial {
    ca_pem: Vec<u8>,
    client_cert_pem: Vec<u8>,
    client_key_pem: Vec<u8>,
    server_name: String,
}

impl NexusVfsClient {
    /// Connect to a nexus VFS gRPC server at `endpoint` over PLAINTEXT.
    ///
    /// The channel is lazy — the actual TCP/UDS connection is deferred
    /// until the first RPC. Returns an error only if the background
    /// thread cannot be spawned or the endpoint URI is invalid.
    pub fn connect(endpoint: &str) -> io::Result<Self> {
        Self::connect_inner(endpoint, None)
    }

    /// Connect over mTLS: pin `ca_pem`, present the client cert
    /// (`client_cert_pem` + `client_key_pem`), and validate the server
    /// against `server_name` (the cluster's fixed SAN, e.g. `nexus-node`).
    /// Required to reach an auth-on `nexusd-cluster` (which serves MUTUAL
    /// TLS — a plaintext client is rejected). A verified agent certificate
    /// supplies identity when the per-request `auth_token` is absent.
    pub fn connect_tls(
        endpoint: &str,
        ca_pem: Vec<u8>,
        client_cert_pem: Vec<u8>,
        client_key_pem: Vec<u8>,
        server_name: &str,
    ) -> io::Result<Self> {
        Self::connect_inner(
            endpoint,
            Some(TlsMaterial {
                ca_pem,
                client_cert_pem,
                client_key_pem,
                server_name: server_name.to_owned(),
            }),
        )
    }

    #[allow(
        clippy::too_many_lines,
        reason = "One service thread owns the exhaustive RPC dispatch."
    )]
    fn connect_inner(endpoint: &str, tls: Option<TlsMaterial>) -> io::Result<Self> {
        // tonic's `Channel::from_shared` requires a URI scheme; accept a bare
        // `host:port` for ergonomics and supply the scheme the transport
        // implies (https under mTLS, http otherwise).
        let endpoint = if endpoint.contains("://") {
            endpoint.to_owned()
        } else if tls.is_some() {
            format!("https://{endpoint}")
        } else {
            format!("http://{endpoint}")
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<VfsOp>();

        std::thread::Builder::new()
            .name("nexus-vfs-client".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("nexus-vfs tokio runtime");
                rt.block_on(async move {
                    // `connect_timeout` before the posture split, so it covers
                    // plaintext and mTLS alike. Without it a lazily-connected
                    // channel to an address that blackholes packets never fails
                    // at connect — it yields a request future that never
                    // resolves, and the symptom lands on whichever op happened
                    // to be first rather than on the dial.
                    let builder = tonic::transport::Channel::from_shared(endpoint)
                        .expect("invalid vfs endpoint URI")
                        .connect_timeout(CONNECT_DEADLINE);
                    let endpoint = match tls {
                        None => builder,
                        Some(t) => {
                            lib::transport_primitives::ensure_crypto_provider();
                            let cfg = tonic::transport::ClientTlsConfig::new()
                                .ca_certificate(tonic::transport::Certificate::from_pem(t.ca_pem))
                                .identity(tonic::transport::Identity::from_pem(
                                    t.client_cert_pem,
                                    t.client_key_pem,
                                ))
                                .domain_name(t.server_name);
                            builder.tls_config(cfg).expect("vfs client TLS config")
                        }
                    };
                    let client = NexusVfsServiceClient::new(endpoint.connect_lazy());
                    let endpoint = Arc::new(endpoint);
                    while let Some(op) = rx.recv().await {
                        // Each op runs on its own task: a long op (a blocking
                        // stream-tail read) must not block the others on this
                        // connection. The tonic client clones cheaply and
                        // multiplexes concurrent requests over the one HTTP/2
                        // channel, so a receiver parked on the tail can't
                        // starve the send half. Single-caller ordering is
                        // unchanged — every sync method blocks on its reply
                        // channel, so a caller can't issue its next op until
                        // this one returns; only cross-thread use concurs.
                        let mut client = client.clone();
                        let endpoint = Arc::clone(&endpoint);
                        // Every arm below ends in exactly one `resp.send`, and
                        // that is the invariant callers depend on: `await_reply`
                        // turns a missing reply into an error, so an arm that
                        // returned without sending would surface as a timeout
                        // rather than as the failure it was. It holds by
                        // inspection today — no `?`, no early `return`, no
                        // panic path (`grpc_result` is a total match over
                        // `Result`) — and every new arm must keep it. A guard
                        // object was considered and rejected: `resp` is bound
                        // inside each variant's pattern, so enforcing it
                        // structurally means reshaping `VfsOp` to hoist the
                        // sender out, which is a bigger change to the op type
                        // than the unreachable branch it would protect.
                        // `let _ =` on each send is deliberate: a receiver that
                        // hung up is legitimate, and the caller already sees
                        // that as `Disconnected` -> `BrokenPipe`.
                        tokio::spawn(async move {
                            match op {
                                VfsOp::ReadVersioned { request, resp } => {
                                    let result = conditional_content::read_versioned(
                                        &mut client,
                                        deadlined(request, OP_DEADLINE),
                                    )
                                    .await;
                                    let _ = resp.send(result);
                                }
                                VfsOp::WriteStreamOnce { request, resp } => {
                                    let result = conditional_content::write_stream_once(
                                        &mut client,
                                        deadlined(request, OP_DEADLINE),
                                    )
                                    .await;
                                    let _ = resp.send(result);
                                }
                                VfsOp::WriteIfVersion { request, resp } => {
                                    let result = conditional_content::write_if_version(
                                        &mut client,
                                        deadlined(request, OP_DEADLINE),
                                    )
                                    .await;
                                    let _ = resp.send(result);
                                }
                                VfsOp::Lock { request, resp } => {
                                    let result =
                                        client.lock(deadlined(request, LOCK_DEADLINE)).await;
                                    let _ = resp.send(grpc_result(result, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(r.acquired.then_some(r.lock_id))
                                        }
                                    }));
                                }
                                VfsOp::Unlock { request, resp } => {
                                    let result =
                                        client.unlock(deadlined(request, LOCK_DEADLINE)).await;
                                    let _ = resp.send(grpc_result(result, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(r.released)
                                        }
                                    }));
                                }
                                VfsOp::Read {
                                    path,
                                    auth_token,
                                    offset,
                                    timeout_ms,
                                    resp,
                                } => {
                                    let r = client
                                        .read(deadlined(
                                            ReadRequest {
                                                path,
                                                auth_token,
                                                content_id: String::new(),
                                                timeout_ms,
                                                offset,
                                            },
                                            tail_deadline(timeout_ms > 0, timeout_ms),
                                        ))
                                        .await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(VfsReadResult {
                                                data: r.content,
                                                entry_type: r.entry_type,
                                                next_offset: r.stream_next_offset,
                                            })
                                        }
                                    }));
                                }
                                VfsOp::Write {
                                    path,
                                    content,
                                    auth_token,
                                    resp,
                                } => {
                                    let r = client
                                        .write(deadlined(
                                            WriteRequest {
                                                path,
                                                content,
                                                auth_token,
                                            },
                                            OP_DEADLINE,
                                        ))
                                        .await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(())
                                        }
                                    }));
                                }
                                VfsOp::Delete {
                                    path,
                                    auth_token,
                                    resp,
                                } => {
                                    let r = client
                                        .delete(deadlined(
                                            DeleteRequest {
                                                path,
                                                auth_token,
                                                recursive: false,
                                            },
                                            OP_DEADLINE,
                                        ))
                                        .await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(())
                                        }
                                    }));
                                }
                                VfsOp::Rename {
                                    path,
                                    new_path,
                                    auth_token,
                                    resp,
                                } => {
                                    let unhandled = format!(
                                        "Nexus did not rename {path} to {new_path}: no backend \
                                         handled the path or its VFS lock timed out"
                                    );
                                    let r = client
                                        .rename(deadlined(
                                            RenameRequest {
                                                path,
                                                new_path,
                                                auth_token,
                                            },
                                            OP_DEADLINE,
                                        ))
                                        .await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else if r.hit {
                                            Ok(())
                                        } else {
                                            Err(io::Error::other(unhandled))
                                        }
                                    }));
                                }
                                VfsOp::Call {
                                    method,
                                    payload,
                                    auth_token,
                                    deadline,
                                    cancel,
                                    resp,
                                } => {
                                    // The wire header starts after readiness.
                                    // One absolute clock also covers the lazy
                                    // TLS/HTTP2 queue and the final response.
                                    let call = tokio::time::timeout_at(
                                        tokio::time::Instant::from_std(deadline),
                                        async {
                                            let remaining = deadline.saturating_duration_since(
                                                std::time::Instant::now(),
                                            );
                                            if remaining.is_zero() {
                                                Err(io::Error::new(
                                                    io::ErrorKind::TimedOut,
                                                    "Call expired before transport admission",
                                                ))
                                            } else {
                                                let r = client
                                                    .call(deadlined(
                                                        CallRequest {
                                                            method,
                                                            payload,
                                                            auth_token,
                                                        },
                                                        remaining,
                                                    ))
                                                    .await;
                                                grpc_result(r, |r| {
                                                    if r.is_error {
                                                        Err(vfs_err(&r.payload))
                                                    } else {
                                                        Ok(r.payload)
                                                    }
                                                })
                                            }
                                        },
                                    );
                                    let reply = match cancel {
                                        None => call.await,
                                        Some(stop) => tokio::select! {
                                            biased;
                                            () = stop => Ok(Err(io::ErrorKind::Interrupted.into())),
                                            response = call => response,
                                        },
                                    };
                                    let result = reply.unwrap_or_else(|_| {
                                        Err(io::Error::new(
                                            io::ErrorKind::TimedOut,
                                            "Call exceeded its transport deadline",
                                        ))
                                    });
                                    let _ = resp.send(result);
                                }
                                VfsOp::StreamWrite {
                                    path,
                                    data,
                                    auth_token,
                                    resp,
                                } => {
                                    let r = client
                                        .stream_write_nowait(deadlined(
                                            StreamWriteRequest {
                                                path,
                                                data,
                                                auth_token,
                                            },
                                            OP_DEADLINE,
                                        ))
                                        .await;
                                    let _ = resp.send(mutation_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(r.offset)
                                        }
                                    }));
                                }
                                VfsOp::StreamReadAt {
                                    path,
                                    offset,
                                    blocking,
                                    timeout_ms,
                                    auth_token,
                                    resp,
                                } => {
                                    // The one op designed to wait: its deadline
                                    // is the wait it asked for plus a grace, so
                                    // the server's own `eof` at `timeout_ms` is
                                    // a normal return rather than a race.
                                    let deadline = tail_deadline(blocking, timeout_ms);
                                    let r = client
                                        .stream_read_at(deadlined(
                                            StreamReadAtRequest {
                                                path,
                                                offset,
                                                blocking,
                                                timeout_ms,
                                                auth_token,
                                            },
                                            deadline,
                                        ))
                                        .await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(StreamReadResult {
                                                data: r.data,
                                                next_offset: r.next_offset,
                                                eof: r.eof,
                                                timed_out: r.timed_out,
                                            })
                                        }
                                    }));
                                }
                                VfsOp::EnsureEntry { request, resp } => {
                                    let r = client.setattr(deadlined(*request, OP_DEADLINE)).await;
                                    let _ = resp.send(mutation_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(r.created)
                                        }
                                    }));
                                }
                                VfsOp::Stat {
                                    path,
                                    auth_token,
                                    resp,
                                } => {
                                    let request = deadlined(
                                        StatRequest {
                                            path,
                                            auth_token,
                                            ..Default::default()
                                        },
                                        OP_DEADLINE,
                                    );
                                    let r = client.stat(request).await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else if r.found {
                                            Ok(VfsStat {
                                                size: u64::try_from(r.size).unwrap_or(0),
                                                is_directory: r.is_directory,
                                                entry_type: r.entry_type,
                                                zone_id: r.zone_id,
                                                modified_at_ms: r.modified_at_ms,
                                                link_target: Some(r.link_target)
                                                    .filter(|t| !t.is_empty()),
                                            })
                                        } else {
                                            Err(io::Error::new(
                                                io::ErrorKind::NotFound,
                                                format!("{}: not found", r.path),
                                            ))
                                        }
                                    }));
                                }
                                VfsOp::InspectTarget { request, resp } => {
                                    let result = client
                                        .inspect_target(deadlined(request, OP_DEADLINE))
                                        .await;
                                    let _ = resp.send(grpc_result(result, |target| {
                                        if target.is_error {
                                            Err(vfs_err(&target.error_payload))
                                        } else if target.path.is_empty() {
                                            Err(io::Error::new(
                                                io::ErrorKind::InvalidData,
                                                "target inspection returned no path",
                                            ))
                                        } else {
                                            Ok(VfsIoTarget {
                                                path: target.path,
                                                entry_type: target.entry_type,
                                            })
                                        }
                                    }));
                                }
                                VfsOp::Readdir {
                                    path,
                                    auth_token,
                                    resp,
                                } => {
                                    let r = client
                                        .readdir(deadlined(
                                            ReaddirRequest {
                                                path,
                                                auth_token,
                                                ..Default::default()
                                            },
                                            OP_DEADLINE,
                                        ))
                                        .await;
                                    let _ = resp.send(grpc_result(r, |r| {
                                        if r.is_error {
                                            Err(vfs_err(&r.error_payload))
                                        } else {
                                            Ok(r.entries
                                                .into_iter()
                                                .map(|e| VfsDirEntry {
                                                    name: e.name,
                                                    is_directory: e.entry_type == DT_DIR,
                                                    entry_type: e.entry_type,
                                                })
                                                .collect())
                                        }
                                    }));
                                }
                                VfsOp::Unary {
                                    path,
                                    request,
                                    deadline,
                                    resp,
                                } => {
                                    let result =
                                        unary::call(&endpoint, path, request, deadline).await;
                                    let _ = resp.send(result);
                                }
                            }
                        });
                    }
                });
            })
            .map_err(io::Error::other)?;

        Ok(Self { tx })
    }

    /// Read one coherent image through the existing authenticated connection.
    pub fn read_versioned(
        &self,
        path: &str,
        auth_token: &str,
    ) -> Result<Option<VersionedContent>, ConditionalContentError> {
        let (resp, receiver) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::ReadVersioned {
                request: proto::ReadVersionedRequest {
                    path: path.to_owned(),
                    auth_token: auth_token.to_owned(),
                },
                resp,
            })
            .map_err(|_| conditional_handoff_failed(&broken_pipe()))?;
        wait_for_reply(&receiver, OP_DEADLINE + HANDOFF_GRACE)
            .map_err(|error| conditional_handoff_failed(&error))?
    }

    /// Submit the same request bytes across reconnects. There is no implicit retry.
    ///
    /// # Errors
    /// A missing reply after handoff leaves the commit unknown.
    pub fn write_stream_once(
        &self,
        path: &str,
        content: &[u8],
        request_id: &[u8],
        auth_token: &str,
    ) -> Result<u64, ConditionalContentError> {
        let (resp, receiver) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::WriteStreamOnce {
                request: proto::WriteStreamOnceRequest {
                    path: path.to_owned(),
                    content: content.to_vec(),
                    auth_token: auth_token.to_owned(),
                    request_id: request_id.to_vec(),
                },
                resp,
            })
            .map_err(|_| conditional_handoff_failed(&broken_pipe()))?;
        wait_for_reply(&receiver, OP_DEADLINE + HANDOFF_GRACE)
            .map_err(|error| ConditionalContentError::Unknown(error.to_string()))?
    }

    /// Submit a conditional replacement once. A lost handoff reply is Unknown.
    pub fn write_if_version(
        &self,
        path: &str,
        expected_version: Option<&[u8]>,
        content: &[u8],
        auth_token: &str,
    ) -> Result<ConditionalContentResult, ConditionalContentError> {
        let (resp, receiver) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::WriteIfVersion {
                request: proto::WriteIfVersionRequest {
                    path: path.to_owned(),
                    content: content.to_vec(),
                    auth_token: auth_token.to_owned(),
                    expected_version: expected_version.map(<[u8]>::to_vec),
                },
                resp,
            })
            .map_err(|_| conditional_handoff_failed(&broken_pipe()))?;
        wait_for_reply(&receiver, OP_DEADLINE + HANDOFF_GRACE)
            .map_err(|error| ConditionalContentError::Unknown(error.to_string()))?
    }

    pub fn read(&self, path: &str, auth_token: &str) -> io::Result<Vec<u8>> {
        self.read_entry(path, 0, auth_token)
            .map(|result| result.data)
    }

    /// Read one entry payload at a byte cursor using the existing Read RPC.
    /// Streams return one deframed payload and its continuation cursor.
    pub fn read_entry(
        &self,
        path: &str,
        offset: u64,
        auth_token: &str,
    ) -> io::Result<VfsReadResult> {
        self.read_entry_wait(path, offset, 0, auth_token)
    }

    /// Read an entry with a bounded stream wait, retaining its type and cursor.
    pub fn read_entry_wait(
        &self,
        path: &str,
        offset: u64,
        timeout_ms: u64,
        auth_token: &str,
    ) -> io::Result<VfsReadResult> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Read {
                path: path.to_owned(),
                auth_token: auth_token.to_owned(),
                offset,
                timeout_ms,
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(
            &resp_rx,
            tail_deadline(timeout_ms > 0, timeout_ms) + HANDOFF_GRACE,
        )
    }

    /// Atomically acquire, or renew `lock_id`, through the existing lock RPC.
    pub fn lock(
        &self,
        path: &str,
        lock_id: &str,
        ttl_ms: u64,
        auth_token: &str,
    ) -> io::Result<Option<String>> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Lock {
                request: LockRequest {
                    path: path.to_owned(),
                    auth_token: auth_token.to_owned(),
                    lock_id: lock_id.to_owned(),
                    timeout_ms: ttl_ms,
                },
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, LOCK_DEADLINE + HANDOFF_GRACE)
    }

    pub fn unlock(&self, path: &str, lock_id: &str, auth_token: &str) -> io::Result<bool> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Unlock {
                request: UnlockRequest {
                    path: path.to_owned(),
                    auth_token: auth_token.to_owned(),
                    lock_id: lock_id.to_owned(),
                    force: false,
                },
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, LOCK_DEADLINE + HANDOFF_GRACE)
    }

    pub fn write(&self, path: &str, content: Vec<u8>, auth_token: &str) -> io::Result<()> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Write {
                path: path.to_owned(),
                content,
                auth_token: auth_token.to_owned(),
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, OP_DEADLINE + HANDOFF_GRACE)
    }

    pub fn delete(&self, path: &str, auth_token: &str) -> io::Result<()> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Delete {
                path: path.to_owned(),
                auth_token: auth_token.to_owned(),
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, OP_DEADLINE + HANDOFF_GRACE)
    }

    /// Rename `path` to `new_path` on the node, replacing an existing file at
    /// the destination in one operation. Stream, pipe and cross-mount renames
    /// are refused by the node and returned as errors, never emulated.
    pub fn rename(&self, path: &str, new_path: &str, auth_token: &str) -> io::Result<()> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Rename {
                path: path.to_owned(),
                new_path: new_path.to_owned(),
                auth_token: auth_token.to_owned(),
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, OP_DEADLINE + HANDOFF_GRACE)
    }

    /// Append one frame to a `DT_STREAM` at `path`; returns the byte offset
    /// the frame landed at. This is the A2A mailbox SEND path — one message
    /// is one framed append to `/agents/<recipient>/chat-with-me` (the node
    /// stamps an unforgeable `from` under auth-on).
    pub fn stream_write(&self, path: &str, data: Vec<u8>, auth_token: &str) -> io::Result<u64> {
        self.submit_mutation(|resp| VfsOp::StreamWrite {
            path: path.to_owned(),
            data,
            auth_token: auth_token.to_owned(),
            resp,
        })
    }

    /// Non-blocking read of a `DT_STREAM` at `offset`. Returns
    /// `(data, next_offset, eof)` — `eof == true` means no frame was
    /// available at `offset` yet. This is the A2A inbox POLL path (advance
    /// the caller's cursor to `next_offset` after each delivered frame).
    /// Read one `DT_STREAM` frame at `offset`, returning `(data, next_offset,
    /// eof)`. When `blocking`, the server parks up to `timeout_ms` for the next
    /// frame and returns `eof=true` (empty) on timeout — the event-driven
    /// mailbox tail (`read_at_blocking`), woken sub-millisecond by any write to
    /// `path` (node-local inline or a replicated peer write). Pass
    /// `blocking=false, timeout_ms=0` for a plain non-blocking drain.
    pub fn stream_read_at(
        &self,
        path: &str,
        offset: u64,
        blocking: bool,
        timeout_ms: u64,
        auth_token: &str,
    ) -> io::Result<StreamReadResult> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::StreamReadAt {
                path: path.to_owned(),
                offset,
                blocking,
                timeout_ms,
                auth_token: auth_token.to_owned(),
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        // The one op that is *designed* to wait, so its ceiling is derived from the
        // wait it asked for rather than fixed: the server parks up to `timeout_ms`
        // and answers `eof`, and only a reply that never comes at all should trip
        // the bound.
        await_reply(
            &resp_rx,
            tail_deadline(blocking, timeout_ms) + HANDOFF_GRACE,
        )
    }

    /// `sys_setattr(DT_STREAM)` on `path` — create the `DT_STREAM` container
    /// with the given `io_profile` (backend waterfall) and `capacity`
    /// (cold-storage retention budget). Idempotent: an existing stream is a
    /// no-op. Returns whether the stream was freshly created. This is how a
    /// standalone A2A participant provisions its own inbox, the gRPC analog
    /// of the co-host's in-process `a2a::ensure_mailbox_stream`.
    pub fn ensure_stream(
        &self,
        path: &str,
        io_profile: &str,
        capacity: u64,
        auth_token: &str,
    ) -> io::Result<bool> {
        self.setattr(SetattrRequest {
            path: path.to_owned(),
            auth_token: auth_token.to_owned(),
            entry_type: DT_STREAM,
            io_profile: io_profile.to_owned(),
            capacity,
            ..Default::default()
        })
    }

    /// `sys_setattr(DT_LINK)` on `path` — a pointer to `target`, idempotently.
    /// Returns whether it was freshly created.
    ///
    /// The destination lives in the entry's METADATA, which is the point: a mount with
    /// no content store keeps metadata and drops bytes, so a pointer written as content
    /// is unreadable exactly where the pointer itself is readable. That is why the A2A
    /// chat-list index is specified as a `DT_LINK` and not a file holding a path.
    ///
    /// This could not exist until `SetattrRequest` carried a link target. Without it
    /// the backend's `link()` fell through to the trait's no-op, so a standalone agent
    /// over this transport planted no index at all and its peer never learned the
    /// conversation existed — which is why the index was a plain file for as long as it
    /// was.
    pub fn ensure_link(&self, path: &str, target: &str, auth_token: &str) -> io::Result<bool> {
        self.setattr(SetattrRequest {
            path: path.to_owned(),
            auth_token: auth_token.to_owned(),
            entry_type: DT_LINK_SETATTR,
            link_target: Some(target.to_owned()),
            ..Default::default()
        })
    }

    /// `sys_setattr(DT_DIR)` on `path` — create the directory entry, idempotently.
    /// Returns whether it was freshly created.
    ///
    /// A directory here is a metastore row, not a side effect of writing into it.
    /// The backend's `create_dir_all` used to be a no-op on the reasoning that "VFS
    /// servers typically auto-create intermediate paths on write" — which leaves
    /// nothing at all behind when there is no write, and announcing an agent is
    /// exactly that case: presence IS the directory. So `ensure_presence` reported
    /// success and created nothing, and an agent that had announced itself but not
    /// yet conversed was invisible to every `agent_list` in the cluster.
    pub fn ensure_dir(&self, path: &str, auth_token: &str) -> io::Result<bool> {
        self.setattr(SetattrRequest {
            path: path.to_owned(),
            auth_token: auth_token.to_owned(),
            entry_type: DT_DIR_SETATTR,
            ..Default::default()
        })
    }

    /// Apply a typed Setattr request, including operator-provisioned mounts.
    /// Authorization and backend construction are enforced by the daemon.
    pub fn setattr(&self, request: SetattrRequest) -> io::Result<bool> {
        self.submit_mutation(|resp| VfsOp::EnsureEntry {
            request: Box::new(request),
            resp,
        })
    }

    fn submit_mutation<T>(
        &self,
        op: impl FnOnce(mpsc::SyncSender<io::Result<T>>) -> VfsOp,
    ) -> io::Result<T> {
        let (resp, rx) = mpsc::sync_channel(1);
        self.tx
            .send(op(resp))
            // The worker never took the request, so nothing was sent.
            .map_err(|_| {
                MutationOutcome::NotCommitted.error(
                    io::ErrorKind::BrokenPipe,
                    "vfs worker gone before the request was handed over",
                )
            })?;
        // Past the handoff the request may be on the wire: a missing reply says
        // nothing about whether the node applied it.
        wait_for_reply(&rx, OP_DEADLINE + HANDOFF_GRACE)
            .map_err(|error| MutationOutcome::Unknown.error(error.kind(), error.to_string()))?
    }

    /// Generic Call RPC — sends `method` + JSON `payload` through the
    /// nexus VFS `Call` endpoint. Returns the response payload bytes.
    pub fn call(&self, method: &str, payload: &[u8], auth_token: &str) -> io::Result<Vec<u8>> {
        self.call_with_deadline(method, payload, auth_token, OP_DEADLINE)
    }

    /// Bound queue admission, channel readiness and the transport reply.
    /// A timeout after sending does not prove a mutation was not applied.
    pub fn call_with_deadline(
        &self,
        method: &str,
        payload: &[u8],
        auth_token: &str,
        timeout: Duration,
    ) -> io::Result<Vec<u8>> {
        self.dispatch_call(method, payload, auth_token, timeout, None)
    }

    /// For an advisory wait, interrupt the local request on the same
    /// transport task. An interrupted call says nothing about remote state.
    pub fn call_with_cancellation(
        &self,
        method: &str,
        payload: &[u8],
        auth_token: &str,
        cancel: Option<CallCancellation>,
    ) -> io::Result<Vec<u8>> {
        self.dispatch_call(method, payload, auth_token, OP_DEADLINE, cancel)
    }

    fn dispatch_call(
        &self,
        method: &str,
        payload: &[u8],
        auth_token: &str,
        timeout: Duration,
        cancel: Option<CallCancellation>,
    ) -> io::Result<Vec<u8>> {
        if timeout.is_zero() || timeout > OP_DEADLINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Call deadline is outside the supported range",
            ));
        }
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Call {
                method: method.to_owned(),
                payload: payload.to_vec(),
                auth_token: auth_token.to_owned(),
                deadline: std::time::Instant::now() + timeout,
                cancel,
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, timeout + HANDOFF_GRACE)
    }

    /// Call the unary gRPC method `path` (`/package.Service/Method`) of any
    /// service the endpoint serves, with an encoded request, and return the
    /// encoded response. The call runs on a connection opened for it and is
    /// made once.
    pub fn unary(
        &self,
        path: &str,
        request: Vec<u8>,
        timeout: Duration,
    ) -> Result<Vec<u8>, UnaryError> {
        let path = path
            .parse::<PathAndQuery>()
            .map_err(|error| UnaryError::NotSent(format!("invalid method path: {error}")))?;
        if timeout.is_zero() || timeout > OP_DEADLINE {
            return Err(UnaryError::NotSent(
                "the deadline is outside the supported range".to_owned(),
            ));
        }
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Unary {
                path,
                request,
                deadline: std::time::Instant::now() + timeout,
                resp: resp_tx,
            })
            .map_err(|_| UnaryError::NotSent(broken_pipe().to_string()))?;
        // A worker that took the call and does not report back may have sent it.
        wait_for_reply(&resp_rx, timeout + HANDOFF_GRACE).unwrap_or_else(|error| {
            Err(UnaryError::Failed {
                code: Code::Unknown,
                message: error.to_string(),
            })
        })
    }

    /// Inspect a directory entry through the typed Stat RPC.
    pub fn stat(&self, path: &str, auth_token: &str) -> io::Result<VfsStat> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Stat {
                path: path.to_owned(),
                auth_token: auth_token.to_owned(),
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, OP_DEADLINE + HANDOFF_GRACE)
    }

    /// Inspect the authorized I/O target for an operation, including creation.
    /// A node without this RPC reports Unsupported.
    pub fn inspect_target(
        &self,
        path: &str,
        access: TargetAccess,
        auth_token: &str,
    ) -> io::Result<VfsIoTarget> {
        let (resp, rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::InspectTarget {
                request: InspectTargetRequest {
                    path: path.to_owned(),
                    access: access as i32,
                    auth_token: auth_token.to_owned(),
                    ..Default::default()
                },
                resp,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&rx, OP_DEADLINE + HANDOFF_GRACE)
    }

    /// List directory entries.
    ///
    /// Over the TYPED `Readdir` RPC, like every other file operation here.
    /// This and `stat` went through the generic `Call` surface, which the node
    /// answers with `unknown Call method: readdir — … call those instead`:
    /// Call carries registry and plugin dispatch, not file ops. Nothing noticed
    /// while no caller listed a directory; a receiver that finds its
    /// conversations by listing its chat list notices immediately, and what it
    /// reports is "no conversations" rather than "this call is not supported".
    pub fn readdir(&self, path: &str, auth_token: &str) -> io::Result<Vec<VfsDirEntry>> {
        let (resp_tx, resp_rx) = mpsc::sync_channel(1);
        self.tx
            .send(VfsOp::Readdir {
                path: path.to_owned(),
                auth_token: auth_token.to_owned(),
                resp: resp_tx,
            })
            .map_err(|_| broken_pipe())?;
        await_reply(&resp_rx, OP_DEADLINE + HANDOFF_GRACE)
    }
}

/// Stat result returned by [`NexusVfsClient::stat`].
#[derive(Debug, Clone)]
pub struct VfsStat {
    pub size: u64,
    pub is_directory: bool,
    /// Native entry type already carried by the `Stat` RPC.
    pub entry_type: i32,
    pub zone_id: String,
    pub modified_at_ms: Option<i64>,
    /// Where a `DT_LINK` points; `None` for every other entry type.
    ///
    /// Carried because following a link is half of having one: a backend that plants
    /// links and cannot read them back leaves the caller to guess. The wire has always
    /// returned this field — only this struct dropped it.
    pub link_target: Option<String>,
}

/// Directory entry returned by [`NexusVfsClient::readdir`].
#[derive(Debug, Clone)]
pub struct VfsDirEntry {
    pub name: String,
    pub is_directory: bool,
    pub entry_type: u32,
}

fn broken_pipe() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "vfs worker gone")
}

fn conditional_handoff_failed(error: &io::Error) -> ConditionalContentError {
    ConditionalContentError::Failed(KernelError::IOError(error.to_string()))
}

/// Deadline for an ordinary op, carried ON the request.
///
/// A deadline is a property of the request, so it is expressed once, in the
/// transport: [`tonic::Request::set_timeout`] writes the `grpc-timeout` header
/// and tonic's own client-side timeout layer enforces it (the layer is always
/// installed and reads the header even when the endpoint sets no timeout of its
/// own). One clock, and the error says the RPC exceeded its deadline rather than
/// blaming the worker that was waiting on it.
///
/// Generous on purpose: a stuck-detector, not a latency budget, so it must never
/// fire on a slow-but-working call.
pub const OP_DEADLINE: Duration = Duration::from_mins(1);
const LOCK_DEADLINE: Duration = Duration::from_secs(5);

/// How much later than a blocking tail's own `timeout_ms` its deadline sits.
///
/// The tail has TWO deadlines by design and the application-level one must win:
/// the server parks up to `timeout_ms` and answers `eof`, which is a normal
/// return the caller acts on. The transport deadline exists only for a reply
/// that never comes at all, so it is placed after the server's — small, because
/// with one enforcing mechanism there is no second clock to out-run.
const TAIL_GRACE: Duration = Duration::from_secs(5);

/// Bound on establishing the connection.
///
/// The channel is lazy, so without this a dial to an address that blackholes
/// packets never fails — it produces a request future that never resolves, and
/// the symptom surfaces much later as "no reply" from whatever op happened to be
/// first. Naming the connect failure at the connect is what makes it
/// attributable.
const CONNECT_DEADLINE: Duration = Duration::from_secs(20);

/// How much later than the REQUEST's deadline the reply-channel backstop sits.
///
/// Two bounds cover one op and they must not be equal. The request carries the
/// primary deadline (see [`deadlined`]); [`await_reply`] is a backstop for the
/// handoff a deadline cannot reach. Setting both to the same value makes which
/// one fires a coin flip — and the backstop won in practice, so a daemon that
/// missed its deadline was reported as `vfs worker sent no reply`, blaming the
/// worker that was correctly waiting. Placing the backstop strictly later means
/// the deadline always wins for anything that reached a server, the error names
/// what actually happened, and if the backstop ever does fire its message is
/// true: the reply never came even though the RPC would have answered by then.
///
/// Sized for the handoff itself — an unbounded channel send, a task spawn, and a
/// `sync_channel` reply — not for the RPC, which the deadline already bounds.
const HANDOFF_GRACE: Duration = Duration::from_secs(2);

/// The request deadline for one `stream_read_at`.
///
/// Derived in ONE place because two callers need the same answer: the public
/// method (to size its backstop) and the worker arm (to stamp the request). They
/// computed it separately before, which is the same value with two definitions.
fn tail_deadline(blocking: bool, timeout_ms: u64) -> Duration {
    if blocking {
        Duration::from_millis(timeout_ms) + TAIL_GRACE
    } else {
        OP_DEADLINE
    }
}

/// Attach `deadline` to `msg` as a gRPC request deadline.
///
/// Every op goes through here rather than passing bare messages, so "a request
/// carries a deadline" is one call shape instead of a rule each of the seven
/// arms has to remember.
fn deadlined<T>(msg: T, deadline: Duration) -> tonic::Request<T> {
    let mut req = tonic::Request::new(msg);
    req.set_timeout(deadline);
    req
}

/// Wait for the worker task's reply, bounded.
///
/// The guarantee: **a caller never parks without an error.** That is what this
/// exists for, and it is not hypothetical — a standing A2A receiver stopped
/// consuming its inbox and was indistinguishable from an idle one for four hours
/// (process alive, CPU flat, cursor frozen while the stream advanced, zero output
/// in 160 KB of log — sudocode #696). Its poller thread was parked exactly here.
/// Converting that silence into an `io::Error` is what lets
/// `runtime::mailbox::spawn_inbox_poller` log `inbox poll failed`, back off and
/// retry, so the receive loop is self-healing rather than permanently deaf.
///
/// What this is FOR, now that the request carries its own deadline (see
/// [`deadlined`]): the handoff, which a deadline cannot reach. The op crosses an
/// unbounded channel to the worker and the reply returns over a `sync_channel`,
/// so a worker that never polls its receiver, or a task dropped at runtime
/// teardown, still has to end as an error rather than as silence. A dropped
/// sender is already `Disconnected`; this covers the rest.
///
/// It is NOT the bound that fires for anything that reached a server — but that
/// is a consequence of ORDERING, not something to assume. While this budget
/// equalled the request deadline, which of the two fired was a coin flip, and in
/// practice this one won: a daemon that missed its deadline surfaced as `vfs
/// worker sent no reply`, naming the wrong layer. [`HANDOFF_GRACE`] is what puts
/// this budget strictly later, so the deadline wins where a deadline applies and
/// this message is only ever emitted when it is true.
///
/// A handoff timeout can leave the operation in flight. Conditional writes retain
/// that uncertainty through their typed outcome and use consumer-owned readback.
fn await_reply<T>(resp_rx: &mpsc::Receiver<io::Result<T>>, budget: Duration) -> io::Result<T> {
    wait_for_reply(resp_rx, budget)?
}

fn wait_for_reply<T>(resp_rx: &mpsc::Receiver<T>, budget: Duration) -> io::Result<T> {
    match resp_rx.recv_timeout(budget) {
        Ok(result) => Ok(result),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("vfs worker sent no reply within {budget:?}"),
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(broken_pipe()),
    }
}

/// The first tests in this crate, and deliberately only these four.
///
/// Coverage for this client otherwise lives in `runtime/tests/mailbox_nexus_live.rs`,
/// against a real daemon, which is the right place for anything about the wire. What
/// cannot be reached from there is [`await_reply`]: it is private, and the failure it
/// exists for — a worker task that is alive and simply never answers — has no
/// constructor on the far side of a real connection.
///
/// Four cases because the interesting part is not the timeout; it is that adding a
/// ceiling must not change the other three outcomes.
#[cfg(test)]
mod tests {
    use super::*;

    /// The node's write-outcome codes survive into the error, typed, and an
    /// ordinary refusal carries none.
    #[test]
    fn a_mutation_error_says_what_it_left_behind() {
        let envelope = |code: i64| format!(r#"{{"code":{code},"message":"m"}}"#).into_bytes();
        assert_eq!(
            MutationOutcome::of(&vfs_err(&envelope(-32020))),
            Some(MutationOutcome::Unknown)
        );
        assert_eq!(
            MutationOutcome::of(&vfs_err(&envelope(-32021))),
            Some(MutationOutcome::NotCommitted)
        );
        let missing = vfs_err(&envelope(-32007));
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert_eq!(MutationOutcome::of(&missing), None);

        for denied in [-32003, -32018] {
            assert_eq!(
                vfs_err(&envelope(denied)).kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        for other in [-32006, -99999, i64::MIN, i64::MAX] {
            let error = vfs_err(&envelope(other));
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert_eq!(MutationOutcome::of(&error), None);
        }

        let lost: Result<tonic::Response<()>, _> = Err(tonic::Status::unavailable("reset"));
        let lost = mutation_result(lost, |()| Ok(())).unwrap_err();
        assert_eq!(MutationOutcome::of(&lost), Some(MutationOutcome::Unknown));
        let late: Result<tonic::Response<()>, _> = Err(tonic::Status::deadline_exceeded("late"));
        let late = mutation_result(late, |()| Ok(())).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::TimedOut);
        assert_eq!(MutationOutcome::of(&late), Some(MutationOutcome::Unknown));
        let refused: Result<tonic::Response<()>, _> = Err(tonic::Status::permission_denied("no"));
        let refused = mutation_result(refused, |()| Ok(())).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(MutationOutcome::of(&refused), None);
    }

    /// A caller that knows its mutation's outcome adds it to the error it has,
    /// and the error keeps what it already said.
    #[test]
    fn an_attached_outcome_keeps_the_errors_kind_text_and_receipt() {
        let behind = MetadataVisibility::ReplicaBehind {
            required: 9,
            applied: 7,
        };
        let read = visibility_error(behind, io::ErrorKind::TimedOut, "replica is behind");
        assert_eq!(metadata_visibility(&read), Some(behind));
        assert_eq!(MutationOutcome::of(&read), None);

        let unsent = MutationOutcome::NotCommitted.attach(&read);
        assert_eq!(
            MutationOutcome::of(&unsent),
            Some(MutationOutcome::NotCommitted)
        );
        assert_eq!(metadata_visibility(&unsent), Some(behind));
        assert_eq!(unsent.kind(), io::ErrorKind::TimedOut);
        assert_eq!(unsent.to_string(), "replica is behind");

        let plain = MutationOutcome::Unknown.attach(&io::Error::from(io::ErrorKind::BrokenPipe));
        assert_eq!(MutationOutcome::of(&plain), Some(MutationOutcome::Unknown));
        assert_eq!(metadata_visibility(&plain), None);
        assert_eq!(plain.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn times_out_rather_than_parking_forever() {
        // `_tx` must stay BOUND. A bare `_` drops the sender immediately and the
        // receiver reports Disconnected, which would test the wrong branch and pass
        // for the wrong reason.
        let (_tx, rx) = mpsc::sync_channel::<io::Result<u8>>(1);
        let budget = Duration::from_millis(50);

        let started = std::time::Instant::now();
        let err = await_reply(&rx, budget).expect_err("a silent worker must not park");

        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("no reply within"),
            "the message has to say what happened: {err}"
        );
        assert!(
            started.elapsed() >= budget,
            "returned before the budget elapsed: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_dropped_worker_is_still_a_broken_pipe() {
        let (tx, rx) = mpsc::sync_channel::<io::Result<u8>>(1);
        drop(tx);

        let err = await_reply(&rx, Duration::from_secs(30))
            .expect_err("a dropped sender must report, not wait out the budget");

        // Distinguishable from the timeout, and unchanged from the behaviour
        // before the ceiling existed.
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_ready_reply_is_returned_without_waiting() {
        let (tx, rx) = mpsc::sync_channel::<io::Result<u8>>(1);
        tx.send(Ok(7)).expect("queue the reply");

        let started = std::time::Instant::now();
        let value = await_reply(&rx, Duration::from_secs(30)).expect("reply should pass through");

        assert_eq!(value, 7);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "an already-queued reply must not wait on the budget: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_workers_own_error_is_not_masked() {
        let (tx, rx) = mpsc::sync_channel::<io::Result<u8>>(1);
        tx.send(Err(vfs_err(b"permission denied by the zone")))
            .expect("queue the error");

        let err = await_reply(&rx, Duration::from_secs(30)).expect_err("the error should surface");

        // The ceiling must not turn a real refusal into a timeout, or the caller
        // retries something that will never succeed.
        assert_ne!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            err.to_string().contains("permission denied by the zone"),
            "the worker's own message must survive: {err}"
        );
    }
}
