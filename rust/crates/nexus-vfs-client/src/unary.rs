//! One unary gRPC call on any service of the endpoint, as encoded bytes: the
//! caller owns the message types of the service it calls.

use std::time::Instant;

use bytes::{Buf as _, BufMut as _};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::Endpoint;
use tonic::{Code, Status};

use super::{deadlined, CONNECT_DEADLINE};

/// Why a [`unary`](super::NexusVfsClient::unary) call returned no response.
#[derive(Debug)]
pub enum UnaryError {
    /// No connection was established, so the request never left this process.
    NotSent(String),
    /// The call ended without a response after its connection was
    /// established: with the server's status, or with the transport's own for
    /// a call it lost. The server may have acted on the request.
    Failed { code: Code, message: String },
}

/// Make the call on a connection opened for it. A channel that connects on
/// demand reports a server it never reached and a connection it lost mid-call
/// alike; connecting first keeps the two apart.
pub(super) async fn call(
    endpoint: &Endpoint,
    path: PathAndQuery,
    request: Vec<u8>,
    deadline: Instant,
) -> Result<Vec<u8>, UnaryError> {
    let connect_by = deadline.min(Instant::now() + CONNECT_DEADLINE);
    let channel = match tokio::time::timeout_at(connect_by.into(), endpoint.connect()).await {
        Ok(Ok(channel)) => channel,
        Ok(Err(error)) => return Err(UnaryError::NotSent(with_sources(&error))),
        Err(_) => {
            return Err(UnaryError::NotSent(
                "no connection within the time allowed".to_owned(),
            ))
        }
    };
    let mut grpc = tonic::client::Grpc::new(channel);
    if let Err(error) = grpc.ready().await {
        return Err(UnaryError::NotSent(with_sources(&error)));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(UnaryError::NotSent(
            "the deadline passed while connecting".to_owned(),
        ));
    }
    // From here on the server may act on the request.
    let answer = grpc.unary(deadlined(request, remaining), path, Passthrough);
    match tokio::time::timeout_at(deadline.into(), answer).await {
        Ok(Ok(response)) => Ok(response.into_inner()),
        Ok(Err(status)) => Err(UnaryError::Failed {
            code: status.code(),
            message: status.message().to_owned(),
        }),
        Err(_) => Err(UnaryError::Failed {
            code: Code::DeadlineExceeded,
            message: "no answer within the time allowed".to_owned(),
        }),
    }
}

/// `error` with everything it was caused by: a transport error names its
/// reason only in its sources. A wrapper that already spells out its cause is
/// not repeated.
fn with_sources(error: &dyn std::error::Error) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        match parts.last_mut() {
            Some(last) if cause_text.starts_with(last.as_str()) => *last = cause_text,
            Some(last) if last.ends_with(cause_text.as_str()) => {}
            _ => parts.push(cause_text),
        }
        source = cause.source();
    }
    parts.join(": ")
}

/// Message bytes as they are, in both directions.
#[derive(Clone, Copy)]
struct Passthrough;

impl Codec for Passthrough {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = Self;
    type Decoder = Self;

    fn encoder(&mut self) -> Self {
        Self
    }

    fn decoder(&mut self) -> Self {
        Self
    }
}

impl Encoder for Passthrough {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(&mut self, item: Vec<u8>, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl Decoder for Passthrough {
    type Item = Vec<u8>;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Vec<u8>>, Status> {
        Ok(Some(src.copy_to_bytes(src.remaining()).to_vec()))
    }
}
