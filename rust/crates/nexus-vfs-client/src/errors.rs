//! Typed facts in VFS failures returned through the synchronous I/O interface.

pub use contracts::metadata_visibility::MetadataVisibility;
use contracts::{metadata_visibility::GRPC_TRAILER, RpcErrorCode};
use serde_json::Value;
use std::io;

/// The metadata operation's visibility receipt, if the server supplied one.
/// A caller uses the operation that failed to determine whether its own write was attempted.
#[must_use]
pub fn metadata_visibility(error: &io::Error) -> Option<MetadataVisibility> {
    error.get_ref()?.downcast_ref::<VfsFailure>()?.visibility
}

/// An error that carries `receipt` — what [`metadata_visibility`] reads back.
#[must_use]
pub fn visibility_error(
    receipt: MetadataVisibility,
    kind: io::ErrorKind,
    message: impl Into<String>,
) -> io::Error {
    io::Error::new(
        kind,
        VfsFailure {
            outcome: None,
            visibility: Some(receipt),
            message: message.into(),
        },
    )
}

/// What a failed mutation left behind, when that is known.
///
/// A replicated write has three outcomes, not two: applied, refused with nothing
/// applied, or sent with no answer. The node names the last two on the wire, and a
/// transport that loses the answer to a request it sent knows only that the write
/// may have landed. A caller repeating an idempotent write acts on the difference:
/// it retries [`Self::NotCommitted`] as is, and reads [`Self::Unknown`] back first.
/// Use [`metadata_visibility`] for evidence about the serving replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOutcome {
    /// Nothing was applied, so a retry is safe.
    NotCommitted,
    /// Sent without an answer: it may have committed.
    Unknown,
}

impl MutationOutcome {
    /// The outcome a mutation's error carries, if the failure leaves one open.
    #[must_use]
    pub fn of(error: &io::Error) -> Option<Self> {
        error
            .get_ref()?
            .downcast_ref::<VfsFailure>()
            .and_then(|failure| failure.outcome)
    }

    /// `error` as the failure of a mutation left with this outcome, keeping its
    /// kind, text and receipt. For a caller that knows what the transport cannot:
    /// one that failed before it sent the mutation knows nothing was applied.
    #[must_use]
    pub fn attach(self, error: &io::Error) -> io::Error {
        io::Error::new(
            error.kind(),
            VfsFailure {
                outcome: Some(self),
                visibility: metadata_visibility(error),
                message: error.to_string(),
            },
        )
    }

    /// An error that carries this outcome — what [`Self::of`] reads back.
    #[must_use]
    pub fn error(self, kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
        io::Error::new(
            kind,
            VfsFailure {
                outcome: Some(self),
                visibility: None,
                message: message.into(),
            },
        )
    }
}

#[derive(Debug)]
struct VfsFailure {
    outcome: Option<MutationOutcome>,
    visibility: Option<MetadataVisibility>,
    message: String,
}

impl std::fmt::Display for VfsFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for VfsFailure {}

fn status_error(status: &tonic::Status, outcome: Option<MutationOutcome>) -> io::Error {
    use tonic::Code;
    let kind = match status.code() {
        Code::NotFound => io::ErrorKind::NotFound,
        Code::Unauthenticated | Code::PermissionDenied => io::ErrorKind::PermissionDenied,
        Code::DeadlineExceeded => io::ErrorKind::TimedOut,
        Code::Unimplemented => io::ErrorKind::Unsupported,
        _ => io::ErrorKind::Other,
    };
    let visibility = if status.code() == Code::Unavailable {
        status
            .metadata()
            .get_bin(GRPC_TRAILER)
            .and_then(|raw| raw.to_bytes().ok())
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .as_ref()
            .and_then(MetadataVisibility::from_wire_data)
    } else {
        None
    };
    io::Error::new(
        kind,
        VfsFailure {
            outcome,
            visibility,
            message: status.to_string(),
        },
    )
}

pub(super) fn grpc_result<T, R, F>(
    result: Result<tonic::Response<T>, tonic::Status>,
    f: F,
) -> io::Result<R>
where
    F: FnOnce(T) -> io::Result<R>,
{
    f(result
        .map_err(|status| status_error(&status, None))?
        .into_inner())
}

/// After handing a mutation to the transport, an unanswered request can have committed.
pub(super) fn mutation_result<T, R, F>(
    result: Result<tonic::Response<T>, tonic::Status>,
    f: F,
) -> io::Result<R>
where
    F: FnOnce(T) -> io::Result<R>,
{
    let response = result.map_err(|status| {
        use tonic::Code;
        let uncertain = matches!(
            status.code(),
            Code::Unavailable | Code::Unknown | Code::Cancelled | Code::DeadlineExceeded
        );
        status_error(&status, uncertain.then_some(MutationOutcome::Unknown))
    })?;
    f(response.into_inner())
}

pub(super) fn vfs_err(payload: &[u8]) -> io::Error {
    let message = String::from_utf8_lossy(payload).into_owned();
    let envelope = serde_json::from_str::<Value>(&message).ok();
    let code = envelope
        .as_ref()
        .and_then(|v| v.get("code"))
        .and_then(Value::as_i64)
        .and_then(RpcErrorCode::from_wire);
    let visibility = if code == Some(RpcErrorCode::InternalError) {
        envelope
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(MetadataVisibility::from_wire_data)
    } else {
        None
    };
    let outcome = match code {
        Some(RpcErrorCode::OutcomeUnknown) => Some(MutationOutcome::Unknown),
        Some(RpcErrorCode::NotCommitted) => Some(MutationOutcome::NotCommitted),
        _ => None,
    };
    let kind = match code {
        Some(RpcErrorCode::FileNotFound) => io::ErrorKind::NotFound,
        Some(RpcErrorCode::PermissionError | RpcErrorCode::AccessDenied) => {
            io::ErrorKind::PermissionDenied
        }
        _ => io::ErrorKind::Other,
    };
    io::Error::new(
        kind,
        VfsFailure {
            outcome,
            visibility,
            message,
        },
    )
}
