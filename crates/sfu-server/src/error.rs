//! Typed error hierarchy for the QUIC SFU server library.

use std::path::PathBuf;

use shared_protocol::ProtocolError;
use thiserror::Error;

/// Errors returned by SFU server initialization, TLS setup, and QUIC control framing.
#[derive(Debug, Error)]
pub enum SfuError {
    /// Failed reading or writing a file on disk.
    #[error("I/O error at '{}': {source}", path.display())]
    FileIo {
        /// Path that failed.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },
    /// Generic I/O or UDP socket bind failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// PEM certificate chain was empty or unparseable.
    #[error("Invalid TLS certificate chain in '{}': {message}", path.display())]
    InvalidCertFile {
        /// Path to the PEM certificate file.
        path: PathBuf,
        /// Reason parsing failed.
        message: String,
    },
    /// PEM private key file was missing a key or unparseable.
    #[error("Invalid TLS private key in '{}': {message}", path.display())]
    InvalidKeyFile {
        /// Path to the PEM key file.
        path: PathBuf,
        /// Reason parsing failed.
        message: String,
    },
    /// Self-signed certificate generation failed.
    #[error("Failed to generate self-signed QUIC certificate: {0}")]
    SelfSignedCert(#[from] rcgen::Error),
    /// TLS configuration error reported by `rustls`.
    #[error("TLS configuration error: {0}")]
    TlsConfig(#[from] rustls::Error),
    /// QUIC TLS configuration error reported by `quinn`.
    #[error("QUIC TLS configuration error: {0}")]
    QuicTlsConfig(#[from] quinn::crypto::rustls::NoInitialCipherSuite),
    /// Wire protocol serialization or framing failure.
    #[error("Protocol error: {0}")]
    Protocol(#[from] ProtocolError),
    /// Incoming control frame exceeded the protocol size ceiling.
    #[error("Control frame too large: {actual} > {max}")]
    ControlFrameTooLarge {
        /// Declared control frame length in bytes.
        actual: usize,
        /// Maximum allowed length in bytes.
        max: usize,
    },
    /// Failed reading from a QUIC control stream.
    #[error("QUIC stream read error: {0}")]
    StreamRead(#[from] quinn::ReadExactError),
    /// Failed writing to a QUIC control stream.
    #[error("QUIC stream write error: {0}")]
    StreamWrite(#[from] quinn::WriteError),
}
