//! Trust-On-First-Use (TOFU) TLS 1.3 certificate verification and QUIC client transport config.

use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    CryptoProvider, WebPkiSupportedAlgorithms, verify_tls12_signature, verify_tls13_signature,
};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use shared_protocol::{ALPN_SFU_QUIC, format_cert_sha256_fingerprint, normalize_fingerprint};

use crate::net::error::NetworkError;

/// Returns the `ring` TLS crypto provider used by the client.
#[expect(
    deprecated,
    reason = "Keep ring provider to avoid aws-lc-rs C/Perl build dependencies on Windows"
)]
fn ring_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Result of verifying the SFU TLS leaf certificate during handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TofuCheckResult {
    /// Leaf certificate matched the pinned SHA-256 fingerprint.
    Trusted,
    /// Server certificate was observed for the first time and requires explicit user trust.
    UntrustedNew {
        /// Colon-separated uppercase SHA-256 fingerprint observed on the wire.
        fingerprint: String,
    },
    /// Server certificate fingerprint changed compared to the previously pinned identity.
    Mismatch {
        /// Normalized uppercase hex SHA-256 fingerprint previously trusted by the user.
        expected: String,
        /// Colon-separated uppercase SHA-256 fingerprint presented by the server.
        actual: String,
    },
}

#[derive(Debug)]
enum VerifyMode {
    Probe,
    Pinned(String),
}

/// Trust-On-First-Use (TOFU) TLS certificate verifier storing the observed SHA-256 fingerprint.
#[derive(Debug)]
pub struct TofuServerCertVerifier {
    mode: VerifyMode,
    observed_formatted: Mutex<Option<String>>,
    observed_norm: Mutex<Option<String>>,
    supported_algs: WebPkiSupportedAlgorithms,
}

impl TofuServerCertVerifier {
    /// Strict verifier requiring an exact SHA-256 fingerprint match.
    #[must_use]
    pub fn pinned(expected_fingerprint: &str) -> Arc<Self> {
        let provider = ring_crypto_provider();
        Arc::new(Self {
            mode: VerifyMode::Pinned(normalize_fingerprint(expected_fingerprint)),
            observed_formatted: Mutex::new(None),
            observed_norm: Mutex::new(None),
            supported_algs: provider.signature_verification_algorithms,
        })
    }

    /// Probe verifier that records the peer's SHA-256 fingerprint so the UI can ask the user
    /// before trusting.
    #[must_use]
    pub fn probe() -> Arc<Self> {
        let provider = ring_crypto_provider();
        Arc::new(Self {
            mode: VerifyMode::Probe,
            observed_formatted: Mutex::new(None),
            observed_norm: Mutex::new(None),
            supported_algs: provider.signature_verification_algorithms,
        })
    }

    /// Returns the colon-separated SHA-256 fingerprint observed during the handshake, if any.
    #[must_use]
    pub fn observed_fingerprint(&self) -> Option<String> {
        self.observed_formatted.lock().clone()
    }

    /// Evaluates the recorded certificate identity against this verifier's configured mode.
    #[must_use]
    pub fn check_result(&self) -> TofuCheckResult {
        let actual_fmt = self.observed_formatted.lock().clone();
        let actual_norm = self.observed_norm.lock().clone();
        match (&self.mode, actual_fmt, actual_norm) {
            (VerifyMode::Pinned(exp), Some(act_fmt), Some(act_norm)) => {
                if *exp == act_norm {
                    TofuCheckResult::Trusted
                } else {
                    TofuCheckResult::Mismatch {
                        expected: exp.clone(),
                        actual: act_fmt,
                    }
                }
            }
            (VerifyMode::Probe, Some(act_fmt), _) => TofuCheckResult::UntrustedNew {
                fingerprint: act_fmt,
            },
            _ => TofuCheckResult::Trusted,
        }
    }
}

impl ServerCertVerifier for TofuServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let formatted = format_cert_sha256_fingerprint(end_entity.as_ref());
        let normalized = normalize_fingerprint(&formatted);
        *self.observed_formatted.lock() = Some(formatted.clone());
        *self.observed_norm.lock() = Some(normalized.clone());

        match &self.mode {
            VerifyMode::Pinned(expected) => {
                if *expected == normalized {
                    Ok(ServerCertVerified::assertion())
                } else {
                    Err(TlsError::General(format!(
                        "SFU certificate fingerprint mismatch (expected {expected}, got {formatted})"
                    )))
                }
            }
            VerifyMode::Probe => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

/// Builds a Quinn `ClientConfig` backed by our TOFU verifier and `screenshare-sfu/1` ALPN.
///
/// # Errors
/// Returns [`NetworkError::TlsConfig`] if constructing the `rustls` or `quinn` crypto config fails.
pub fn build_quic_client_config(
    verifier: Arc<TofuServerCertVerifier>,
) -> Result<quinn::ClientConfig, NetworkError> {
    let mut crypto = rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|err| NetworkError::TlsConfig(err.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    crypto.alpn_protocols = vec![ALPN_SFU_QUIC.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(crypto)
        .map_err(|err| NetworkError::TlsConfig(err.to_string()))?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));

    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(512u32.into());
    transport.max_concurrent_bidi_streams(16u32.into());
    transport.datagram_receive_buffer_size(Some(512 * 1024));
    transport.datagram_send_buffer_size(512 * 1024);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    if let Ok(idle) = Duration::from_secs(20).try_into() {
        transport.max_idle_timeout(Some(idle));
    }
    client_cfg.transport_config(Arc::new(transport));

    Ok(client_cfg)
}

/// Derives a valid TLS SNI server name for an address host (falling back to `"localhost"` for IP
/// literals).
#[must_use]
pub fn sni_for_host(host: &str) -> String {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.parse::<std::net::IpAddr>().is_ok() || trimmed.is_empty() {
        "localhost".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tofu_verifier_match_mismatch_and_probe() {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let der = cert.cert.der();
        let fp = format_cert_sha256_fingerprint(der.as_ref());

        let pinned_ok = TofuServerCertVerifier::pinned(&fp);
        assert!(
            pinned_ok
                .verify_server_cert(
                    der,
                    &[],
                    &ServerName::try_from("localhost").unwrap(),
                    &[],
                    UnixTime::now(),
                )
                .is_ok()
        );
        assert_eq!(pinned_ok.check_result(), TofuCheckResult::Trusted);

        let pinned_bad = TofuServerCertVerifier::pinned("00:11:22:33");
        assert!(
            pinned_bad
                .verify_server_cert(
                    der,
                    &[],
                    &ServerName::try_from("localhost").unwrap(),
                    &[],
                    UnixTime::now(),
                )
                .is_err()
        );
        assert!(matches!(
            pinned_bad.check_result(),
            TofuCheckResult::Mismatch { .. }
        ));

        let probe = TofuServerCertVerifier::probe();
        assert!(
            probe
                .verify_server_cert(
                    der,
                    &[],
                    &ServerName::try_from("localhost").unwrap(),
                    &[],
                    UnixTime::now(),
                )
                .is_ok()
        );
        assert_eq!(
            probe.check_result(),
            TofuCheckResult::UntrustedNew { fingerprint: fp }
        );
    }
}
