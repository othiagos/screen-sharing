//! Typed error hierarchy for QUIC SFU client networking and TLS configuration.

use shared_protocol::{ControlErrorCode, ProtocolError};
use thiserror::Error;

/// Errors returned by QUIC connection setup, TLS configuration, handshake, and media framing.
#[derive(Debug, Error)]
pub enum NetworkError {
    /// Server address was not formatted as `host:port` or a valid socket address.
    #[error("Server address '{addr}' must be in host:port format")]
    InvalidServerAddress {
        /// Raw address entered by the user.
        addr: String,
    },
    /// DNS lookup failed for the target SFU host.
    #[error("Failed resolving SFU host '{host}': {source}")]
    DnsResolution {
        /// Target `host:port` string being resolved.
        host: String,
        /// Underlying OS resolver error.
        #[source]
        source: std::io::Error,
    },
    /// DNS lookup succeeded without returning any IP addresses.
    #[error("No IP address resolved for '{host}'")]
    NoResolvedAddress {
        /// Target `host:port` string that yielded zero records.
        host: String,
    },
    /// Failed constructing the `rustls` or `quinn` TLS client configuration.
    #[error("TLS client configuration error: {0}")]
    TlsConfig(String),
    /// Failed binding the local ephemeral UDP socket.
    #[error("Failed binding local UDP socket: {0}")]
    SocketBind(#[source] std::io::Error),
    /// Failed initiating the QUIC connection handshake.
    #[error("Failed initiating QUIC connection: {0}")]
    ConnectInit(#[from] quinn::ConnectError),
    /// QUIC transport or TLS handshake connection failure.
    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    /// Server did not respond to `Hello` before the handshake timeout elapsed.
    #[error("Timed out waiting for SFU Welcome")]
    HandshakeTimeout,
    /// Server closed the control stream before sending `Welcome`.
    #[error("SFU closed control stream before Welcome")]
    HandshakeClosed,
    /// Server explicitly rejected the `Hello` handshake with a structured error code.
    #[error("SFU rejected Hello ({code:?}): {message}")]
    ServerRejected {
        /// Machine-readable rejection code from the server.
        code: ControlErrorCode,
        /// Diagnostic message supplied by the server.
        message: String,
    },
    /// Server sent an unexpected control message instead of `Welcome`.
    #[error("Unexpected handshake message: {0}")]
    UnexpectedHandshake(String),
    /// Wire protocol encoding/decoding error.
    #[error("Protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    /// Server control frame declared a length above [`shared_protocol::MAX_CONTROL_FRAME_BYTES`].
    #[error("Server control frame {actual} exceeds {max}")]
    ControlFrameTooLarge {
        /// Declared byte length.
        actual: usize,
        /// Maximum allowed byte length.
        max: usize,
    },
    /// Incoming audio `UniStream` exceeded [`shared_protocol::MAX_AUDIO_PACKET_BYTES`].
    #[error("Audio payload {actual} exceeds max {max} bytes")]
    AudioPayloadTooLarge {
        /// Actual byte length.
        actual: usize,
        /// Maximum allowed byte length.
        max: usize,
    },
    /// Incoming media `UniStream` carried an unknown leading media-kind byte.
    #[error("Unknown incoming QUIC UniStream kind={kind}")]
    UnknownStreamKind {
        /// Unrecognized leading byte.
        kind: u8,
    },
    /// Failed reading exact bytes from a QUIC stream.
    #[error("QUIC stream read error: {0}")]
    StreamRead(#[from] quinn::ReadExactError),
    /// Failed reading a complete media `UniStream`.
    #[error("QUIC stream read-to-end error: {0}")]
    StreamReadToEnd(#[from] quinn::ReadToEndError),
    /// Failed writing to a QUIC stream.
    #[error("QUIC stream write error: {0}")]
    StreamWrite(#[from] quinn::WriteError),
}
