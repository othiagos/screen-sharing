//! QUIC client networking, TLS TOFU certificate verification, and typed network errors.

pub mod error;
pub mod quic_client;
pub mod tls;

pub use error::NetworkError;
pub use quic_client::{
    ConnectOutcome, ConnectRequest, DisconnectKind, MediaSink, NetworkCounters, QuicPathTelemetry,
    SfuBitrateHintSnapshot, SfuClient, SfuEvent, connect_sfu,
};
pub use tls::{TofuCheckResult, TofuServerCertVerifier};
