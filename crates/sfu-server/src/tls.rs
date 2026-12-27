//! TLS certificate loading, self-signed certificate generation, and QUIC transport configuration.

use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use quinn::{ServerConfig, TransportConfig};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use shared_protocol::{ALPN_SFU_QUIC, format_cert_sha256_fingerprint};

use crate::error::SfuError;

/// Returns the `ring` TLS crypto provider used across the workspace.
#[expect(
    deprecated,
    reason = "Keep ring provider to avoid aws-lc-rs C/Perl build dependencies on Windows"
)]
pub(crate) fn ring_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Source of the server's TLS certificate and private key.
#[derive(Debug, Clone)]
pub enum TlsSource {
    /// Load an explicit PEM certificate chain and private key from disk.
    PemFiles {
        /// Path to the PEM-encoded certificate chain file.
        cert_path: PathBuf,
        /// Path to the PEM-encoded private key file.
        key_path: PathBuf,
    },
    /// Load or generate a persistent self-signed TLS certificate.
    SelfSigned {
        /// Optional directory for persisting `sfu-cert.der` and `sfu-key.der`.
        cert_dir: Option<PathBuf>,
        /// Extra SAN DNS names or IP addresses to embed when generating a new certificate.
        extra_sans: Vec<String>,
    },
}

/// Prepared QUIC TLS server configuration and leaf certificate SHA-256 fingerprint.
pub struct PreparedTls {
    /// Configured `quinn` server config with ALPN and datagram/stream transport limits.
    pub server_config: ServerConfig,
    /// Colon-separated uppercase SHA-256 fingerprint of the leaf certificate.
    pub fingerprint_sha256: String,
    /// Raw DER bytes of the leaf certificate.
    pub cert_der: CertificateDer<'static>,
}

/// Loads or generates TLS credentials and constructs the QUIC [`ServerConfig`].
///
/// # Errors
/// Returns [`SfuError`] if reading/parsing PEM files, generating a self-signed certificate,
/// or building the `rustls`/`quinn` TLS configuration fails.
pub fn prepare_server_tls(source: &TlsSource) -> Result<PreparedTls, SfuError> {
    let provider = ring_crypto_provider();

    let (certs, key) = match source {
        TlsSource::PemFiles {
            cert_path,
            key_path,
        } => load_pem_certs_and_key(cert_path, key_path)?,
        TlsSource::SelfSigned {
            cert_dir,
            extra_sans,
        } => load_or_generate_self_signed(cert_dir.as_deref(), extra_sans)?,
    };

    let leaf_der = certs
        .first()
        .ok_or_else(|| SfuError::InvalidCertFile {
            path: PathBuf::new(),
            message: "TLS certificate chain must contain at least one certificate".to_string(),
        })?
        .clone();
    let fingerprint_sha256 = format_cert_sha256_fingerprint(leaf_der.as_ref());

    let mut crypto = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(certs, key)?;
    crypto.alpn_protocols = vec![ALPN_SFU_QUIC.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(crypto)?;
    let mut server_config = ServerConfig::with_crypto(Arc::new(quic_crypto));

    let mut transport = TransportConfig::default();
    transport.max_concurrent_uni_streams(512u32.into());
    transport.max_concurrent_bidi_streams(16u32.into());
    transport.datagram_receive_buffer_size(Some(512 * 1024));
    transport.datagram_send_buffer_size(512 * 1024);
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    if let Ok(idle) = Duration::from_secs(20).try_into() {
        transport.max_idle_timeout(Some(idle));
    }
    server_config.transport_config(Arc::new(transport));

    Ok(PreparedTls {
        server_config,
        fingerprint_sha256,
        cert_der: leaf_der,
    })
}

fn load_pem_certs_and_key(
    cert_path: &Path,
    key_path: &Path,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), SfuError> {
    let cert_file = fs::File::open(cert_path).map_err(|source| SfuError::FileIo {
        path: cert_path.to_path_buf(),
        source,
    })?;
    let mut cert_reader = BufReader::new(cert_file);
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| SfuError::InvalidCertFile {
            path: cert_path.to_path_buf(),
            message: err.to_string(),
        })?;
    if certs.is_empty() {
        return Err(SfuError::InvalidCertFile {
            path: cert_path.to_path_buf(),
            message: "certificate file contained no PEM certificates".to_string(),
        });
    }

    let key_file = fs::File::open(key_path).map_err(|source| SfuError::FileIo {
        path: key_path.to_path_buf(),
        source,
    })?;
    let mut key_reader = BufReader::new(key_file);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|err| SfuError::InvalidKeyFile {
            path: key_path.to_path_buf(),
            message: err.to_string(),
        })?
        .ok_or_else(|| SfuError::InvalidKeyFile {
            path: key_path.to_path_buf(),
            message: "no private key found in file".to_string(),
        })?;

    Ok((certs, key))
}

fn load_or_generate_self_signed(
    cert_dir: Option<&Path>,
    extra_sans: &[String],
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), SfuError> {
    if let Some(dir) = cert_dir {
        let cert_path = dir.join("sfu-cert.der");
        let key_path = dir.join("sfu-key.der");
        if cert_path.exists() && key_path.exists() {
            let cert_bytes = fs::read(&cert_path).map_err(|source| SfuError::FileIo {
                path: cert_path,
                source,
            })?;
            let key_bytes = fs::read(&key_path).map_err(|source| SfuError::FileIo {
                path: key_path,
                source,
            })?;
            let parsed_cert = CertificateDer::from(cert_bytes);
            let parsed_key = PrivateKeyDer::Pkcs8(key_bytes.into());
            return Ok((vec![parsed_cert], parsed_key));
        }
    }

    let mut sans = vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    for san in extra_sans {
        let trimmed = san.trim();
        if !trimmed.is_empty() && !sans.iter().any(|existing| existing == trimmed) {
            sans.push(trimmed.to_string());
        }
    }

    let certified = rcgen::generate_simple_self_signed(sans)?;
    let cert_der_bytes = certified.cert.der().to_vec();
    let key_der_bytes = certified.key_pair.serialize_der();

    if let Some(dir) = cert_dir {
        fs::create_dir_all(dir).map_err(|source| SfuError::FileIo {
            path: dir.to_path_buf(),
            source,
        })?;
        let cert_path = dir.join("sfu-cert.der");
        fs::write(&cert_path, &cert_der_bytes).map_err(|source| SfuError::FileIo {
            path: cert_path,
            source,
        })?;
        let key_path = dir.join("sfu-key.der");
        fs::write(&key_path, &key_der_bytes).map_err(|source| SfuError::FileIo {
            path: key_path,
            source,
        })?;
    }

    Ok((
        vec![CertificateDer::from(cert_der_bytes)],
        PrivateKeyDer::Pkcs8(key_der_bytes.into()),
    ))
}
