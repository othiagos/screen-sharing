//! Low-latency QUIC Selective Forwarding Unit (SFU) for Screen Share.
//!
//! Accepts authenticated QUIC clients over [`shared_protocol::ALPN_SFU_QUIC`], manages
//! password-protected rooms, selectively forwards video `UniStream`s and Opus audio datagrams,
//! and aggregates viewer congestion hints back to active broadcasters.
//!
//! # Example
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use sfu_server::{SfuServerConfig, spawn_sfu_server, tls::TlsSource};
//!
//! # async fn run() -> Result<(), sfu_server::SfuError> {
//! let addr: SocketAddr = "127.0.0.1:4433".parse().expect("valid socket addr");
//! let (_bound, _fp, _state, handle) = spawn_sfu_server(SfuServerConfig {
//!     bind_addr: addr,
//!     auth_token: None,
//!     tls: TlsSource::SelfSigned {
//!         cert_dir: None,
//!         extra_sans: vec![],
//!     },
//! })
//! .await?;
//! handle.await.ok();
//! # Ok(())
//! # }
//! ```

pub mod error;
pub(crate) mod handler;
pub mod state;
pub mod tls;

use std::net::SocketAddr;
use std::sync::Arc;

use quinn::Endpoint;
use tokio::task::JoinHandle;
use tracing::info;

pub use crate::error::SfuError;
use crate::{
    handler::handle_quic_connection,
    state::SfuState,
    tls::{TlsSource, prepare_server_tls},
};

/// Startup parameters for [`spawn_sfu_server`].
#[derive(Debug, Clone)]
pub struct SfuServerConfig {
    /// Local UDP socket address to bind the QUIC endpoint on.
    pub bind_addr: SocketAddr,
    /// Optional shared access key required during `Hello` authentication.
    pub auth_token: Option<String>,
    /// TLS certificate and private key configuration.
    pub tls: TlsSource,
}

/// Binds a QUIC SFU server endpoint and spawns its accept loop onto the current Tokio runtime.
///
/// Returns `(local_bound_addr, sha256_fingerprint, shared_state, accept_loop_handle)`.
///
/// # Errors
/// Returns [`SfuError`] if preparing TLS credentials or binding the local UDP socket fails.
#[expect(
    clippy::unused_async,
    reason = "Requires an active Tokio runtime context and preserves async startup API"
)]
pub async fn spawn_sfu_server(
    config: SfuServerConfig,
) -> Result<(SocketAddr, String, Arc<SfuState>, JoinHandle<()>), SfuError> {
    let prepared = prepare_server_tls(&config.tls)?;
    let fingerprint = prepared.fingerprint_sha256;
    let endpoint = Endpoint::server(prepared.server_config, config.bind_addr)?;
    let local_addr = endpoint.local_addr()?;
    let state = SfuState::new(config.auth_token);
    let loop_state = Arc::clone(&state);

    let handle = tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let state_conn = Arc::clone(&loop_state);
            tokio::spawn(async move {
                match incoming.await {
                    Ok(conn) => handle_quic_connection(conn, state_conn).await,
                    Err(err) => tracing::debug!("Incoming QUIC handshake failed: {err}"),
                }
            });
        }
    });

    info!(%local_addr, %fingerprint, "QUIC SFU server listening");
    Ok((local_addr, fingerprint, state, handle))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};
    use shared_protocol::{
        ALPN_SFU_QUIC, AUDIO_FLAG_MONO, AUDIO_FLAG_OPUS, AUDIO_FLAG_VOICE, AudioPacketHeader,
        ClientControl, ControlErrorCode, MAX_CONTROL_FRAME_BYTES, PROTOCOL_VERSION, PeerId,
        ServerControl, StreamMetadata, VIDEO_FLAG_H264, VIDEO_FLAG_KEYFRAME, VideoFrameHeader,
        VoicePeerState, decode_control_payload, encode_audio_packet, encode_control_frame,
        encode_video_packet, format_cert_sha256_fingerprint, normalize_fingerprint,
    };

    use super::*;
    use crate::tls::ring_crypto_provider;

    #[derive(Debug)]
    struct FingerprintVerifier {
        expected_norm: String,
    }

    impl ServerCertVerifier for FingerprintVerifier {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            let actual =
                normalize_fingerprint(&format_cert_sha256_fingerprint(end_entity.as_ref()));
            if actual == self.expected_norm {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::General(format!(
                    "Fingerprint mismatch: expected {}, got {actual}",
                    self.expected_norm
                )))
            }
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            ring_crypto_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    struct TestClient {
        ep: quinn::Endpoint,
        conn: quinn::Connection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
        peer_id: PeerId,
    }

    impl TestClient {
        async fn send(&mut self, msg: &ClientControl) {
            self.send
                .write_all(&encode_control_frame(msg).unwrap())
                .await
                .unwrap();
        }

        async fn recv(&mut self) -> ServerControl {
            read_srv(&mut self.recv).await
        }

        fn close(self) {
            drop(self.send);
            drop(self.recv);
            self.conn.close(0u32.into(), b"bye");
            self.ep.close(0u32.into(), b"bye");
        }
    }

    async fn spawn_test_server(
        auth_token: Option<&str>,
    ) -> (SocketAddr, String, Arc<SfuState>, JoinHandle<()>) {
        spawn_sfu_server(SfuServerConfig {
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            auth_token: auth_token.map(str::to_string),
            tls: TlsSource::SelfSigned {
                cert_dir: None,
                extra_sans: vec![],
            },
        })
        .await
        .expect("spawn SFU")
    }

    fn build_client_endpoint(fingerprint: &str) -> quinn::Endpoint {
        let verifier = Arc::new(FingerprintVerifier {
            expected_norm: normalize_fingerprint(fingerprint),
        });
        let mut crypto = rustls::ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        crypto.alpn_protocols = vec![ALPN_SFU_QUIC.to_vec()];

        let client_cfg = quinn::ClientConfig::new(Arc::new(
            quinn::crypto::rustls::QuicClientConfig::try_from(crypto).unwrap(),
        ));
        let mut endpoint =
            quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("client endpoint");
        endpoint.set_default_client_config(client_cfg);
        endpoint
    }

    async fn connect_authenticated_client(
        addr: SocketAddr,
        fingerprint: &str,
        nickname: &str,
        auth_token: Option<&str>,
    ) -> TestClient {
        let ep = build_client_endpoint(fingerprint);
        let conn = ep
            .connect(addr, "localhost")
            .unwrap()
            .await
            .expect("QUIC connect");
        let (mut send, mut recv) = conn.open_bi().await.expect("open_bi");

        let hello = ClientControl::Hello {
            protocol_version: PROTOCOL_VERSION,
            nickname: nickname.to_string(),
            auth_token: auth_token.map(str::to_string),
        };
        send.write_all(&encode_control_frame(&hello).unwrap())
            .await
            .unwrap();

        let peer_id = match read_srv(&mut recv).await {
            ServerControl::Welcome { local_peer_id } => local_peer_id,
            other => panic!("Expected Welcome, got {other:?}"),
        };

        TestClient {
            ep,
            conn,
            send,
            recv,
            peer_id,
        }
    }

    async fn read_srv(recv: &mut quinn::RecvStream) -> ServerControl {
        let mut len_buf = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), recv.read_exact(&mut len_buf))
            .await
            .expect("timeout waiting server control len")
            .expect("read server len");
        let len = u32::from_le_bytes(len_buf) as usize;
        assert!(len <= MAX_CONTROL_FRAME_BYTES);
        let mut payload = vec![0u8; len];
        recv.read_exact(&mut payload).await.expect("read payload");
        decode_control_payload(&payload).expect("decode ServerControl")
    }

    mod auth {
        use super::*;

        #[tokio::test]
        async fn rejects_client_with_wrong_auth_token() {
            let (addr, fp, _state, handle) = spawn_test_server(Some("super-secret")).await;
            let ep = build_client_endpoint(&fp);
            let conn = ep.connect(addr, "localhost").unwrap().await.unwrap();
            let (mut send, mut recv) = conn.open_bi().await.unwrap();

            send.write_all(
                &encode_control_frame(&ClientControl::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    nickname: "Intruder".to_string(),
                    auth_token: Some("wrong".to_string()),
                })
                .unwrap(),
            )
            .await
            .unwrap();

            let response = read_srv(&mut recv).await;
            assert!(
                matches!(
                    response,
                    ServerControl::Error {
                        code: ControlErrorCode::Unauthorized,
                        ..
                    }
                ),
                "expected Unauthorized error, got {response:?}"
            );

            ep.close(0u32.into(), b"done");
            handle.abort();
        }
    }

    mod rooms {
        use super::*;

        #[tokio::test]
        async fn rejects_wrong_room_password_and_allows_valid_password() {
            let (addr, fp, _state, handle) = spawn_test_server(Some("super-secret")).await;
            let mut alice =
                connect_authenticated_client(addr, &fp, "Alice", Some("super-secret")).await;
            alice
                .send(&ClientControl::CreateRoom {
                    password: Some("roompass".to_string()),
                })
                .await;
            let room_id = match alice.recv().await {
                ServerControl::RoomJoined { room_id, .. } => room_id,
                other => panic!("Expected RoomJoined for Alice, got {other:?}"),
            };

            let mut bob =
                connect_authenticated_client(addr, &fp, "Bob", Some("super-secret")).await;
            bob.send(&ClientControl::JoinRoom {
                room_id: room_id.clone(),
                password: Some("bad".to_string()),
            })
            .await;
            let err_msg = bob.recv().await;
            assert!(
                matches!(
                    err_msg,
                    ServerControl::Error {
                        code: ControlErrorCode::InvalidPassword,
                        ..
                    }
                ),
                "expected InvalidPassword, got {err_msg:?}"
            );

            bob.send(&ClientControl::JoinRoom {
                room_id,
                password: Some("roompass".to_string()),
            })
            .await;
            let joined = bob.recv().await;
            assert!(
                matches!(joined, ServerControl::RoomJoined { .. }),
                "expected RoomJoined with valid password, got {joined:?}"
            );

            alice.close();
            bob.close();
            handle.abort();
        }
    }

    mod selective_forwarding {
        use super::*;

        #[tokio::test]
        async fn forwards_idr_and_audio_only_to_subscribed_viewers_and_cleans_up() {
            let (addr, fp, state, handle) = spawn_test_server(Some("super-secret")).await;

            let mut alice =
                connect_authenticated_client(addr, &fp, "Alice", Some("super-secret")).await;
            alice
                .send(&ClientControl::CreateRoom {
                    password: Some("roompass".to_string()),
                })
                .await;
            let room_id = match alice.recv().await {
                ServerControl::RoomJoined { room_id, .. } => room_id,
                other => panic!("Expected RoomJoined for Alice, got {other:?}"),
            };

            let mut bob =
                connect_authenticated_client(addr, &fp, "Bob", Some("super-secret")).await;
            bob.send(&ClientControl::JoinRoom {
                room_id: room_id.clone(),
                password: Some("roompass".to_string()),
            })
            .await;
            assert!(matches!(bob.recv().await, ServerControl::RoomJoined { .. }));
            assert!(matches!(
                alice.recv().await,
                ServerControl::PeerJoined { .. }
            ));

            let mut carol =
                connect_authenticated_client(addr, &fp, "Carol", Some("super-secret")).await;
            carol
                .send(&ClientControl::JoinRoom {
                    room_id,
                    password: Some("roompass".to_string()),
                })
                .await;
            assert!(matches!(
                carol.recv().await,
                ServerControl::RoomJoined { .. }
            ));
            let _ = alice.recv().await;
            let _ = bob.recv().await;

            alice
                .send(&ClientControl::StartBroadcast {
                    metadata: StreamMetadata {
                        width: 1920,
                        height: 1080,
                        fps: 60,
                        has_audio: true,
                        codec_name: "H.264".to_string(),
                    },
                })
                .await;
            assert!(matches!(
                bob.recv().await,
                ServerControl::PeerStreamStarted { peer_id, .. } if peer_id == alice.peer_id
            ));
            assert!(matches!(
                carol.recv().await,
                ServerControl::PeerStreamStarted { peer_id, .. } if peer_id == alice.peer_id
            ));

            bob.send(&ClientControl::SetSubscription {
                broadcaster_id: alice.peer_id,
                video: true,
                audio: true,
            })
            .await;
            assert!(matches!(alice.recv().await, ServerControl::ForceKeyframe));

            // Orphan P-frame before IDR must be dropped; IDR + audio must reach Bob only.
            let p_pkt = encode_video_packet(
                &VideoFrameHeader {
                    sender_id: alice.peer_id,
                    frame_seq: 1,
                    timestamp_us: 1000,
                    width: 1920,
                    height: 1080,
                    flags: VIDEO_FLAG_H264,
                },
                b"p-frame",
            )
            .unwrap();
            let mut s_p = alice.conn.open_uni().await.unwrap();
            s_p.write_all(&p_pkt).await.unwrap();
            s_p.finish().unwrap();

            let idr_pkt = encode_video_packet(
                &VideoFrameHeader {
                    sender_id: alice.peer_id,
                    frame_seq: 2,
                    timestamp_us: 2000,
                    width: 1920,
                    height: 1080,
                    flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_H264,
                },
                b"idr-frame",
            )
            .unwrap();
            let mut s_idr = alice.conn.open_uni().await.unwrap();
            s_idr.write_all(&idr_pkt).await.unwrap();
            s_idr.finish().unwrap();

            let a_pkt = encode_audio_packet(
                &AudioPacketHeader {
                    sender_id: alice.peer_id,
                    audio_seq: 1,
                    timestamp_ms: 20,
                    flags: AUDIO_FLAG_OPUS,
                },
                b"opus-20ms",
            )
            .unwrap();
            let _ = alice.conn.send_datagram(a_pkt);

            let mut uni_b = tokio::time::timeout(Duration::from_secs(3), bob.conn.accept_uni())
                .await
                .expect("Bob receive video stream")
                .unwrap();
            let got_vid = uni_b.read_to_end(4096).await.unwrap();
            let (hdr, payload) = VideoFrameHeader::decode(&got_vid).unwrap();
            assert_eq!(hdr.frame_seq, 2, "orphan P-frame seq=1 must be dropped");
            assert_eq!(payload, b"idr-frame");

            let got_aud = tokio::time::timeout(Duration::from_secs(3), bob.conn.read_datagram())
                .await
                .expect("Bob receive audio datagram")
                .unwrap();
            let (audio_hdr, audio_payload) = AudioPacketHeader::decode(&got_aud).unwrap();
            assert_eq!(audio_hdr.sender_id, alice.peer_id);
            assert_eq!(audio_payload, b"opus-20ms");

            assert!(
                tokio::time::timeout(Duration::from_millis(150), carol.conn.accept_uni())
                    .await
                    .is_err(),
                "unsubscribed Carol must not receive video"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(50), carol.conn.read_datagram())
                    .await
                    .is_err(),
                "unsubscribed Carol must not receive audio"
            );

            let alice_id = alice.peer_id;
            alice.close();
            assert!(matches!(
                bob.recv().await,
                ServerControl::PeerLeft { peer_id } if peer_id == alice_id
            ));

            bob.close();
            carol.close();

            for _ in 0..50 {
                if state.active_room_count() == 0 && state.active_peer_count() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(state.active_room_count(), 0);
            assert_eq!(state.active_peer_count(), 0);

            handle.abort();
        }
    }

    mod voice_forwarding {
        use super::*;

        #[tokio::test]
        async fn forwards_voice_to_room_without_stream_subscription_and_skips_sender() {
            let (addr, fp, _state, handle) = spawn_test_server(None).await;
            let mut alice = connect_authenticated_client(addr, &fp, "Alice", None).await;
            alice
                .send(&ClientControl::CreateRoom { password: None })
                .await;
            let room_id = match alice.recv().await {
                ServerControl::RoomJoined { room_id, .. } => room_id,
                other => panic!("Expected RoomJoined for Alice, got {other:?}"),
            };

            let mut bob = connect_authenticated_client(addr, &fp, "Bob", None).await;
            bob.send(&ClientControl::JoinRoom {
                room_id,
                password: None,
            })
            .await;
            assert!(matches!(bob.recv().await, ServerControl::RoomJoined { .. }));
            assert!(matches!(
                alice.recv().await,
                ServerControl::PeerJoined { .. }
            ));

            // No broadcast and no stream subscription — voice must still reach Bob, never Alice.
            let voice_pkt = encode_audio_packet(
                &AudioPacketHeader {
                    sender_id: alice.peer_id,
                    audio_seq: 1,
                    timestamp_ms: 20,
                    flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
                },
                b"hello-voice",
            )
            .unwrap();
            let _ = alice.conn.send_datagram(voice_pkt);

            let got = tokio::time::timeout(Duration::from_secs(3), bob.conn.read_datagram())
                .await
                .expect("Bob must receive Alice's voice datagram")
                .unwrap();
            let (hdr, payload) = AudioPacketHeader::decode(&got).unwrap();
            assert_eq!(hdr.sender_id, alice.peer_id);
            assert!(hdr.is_voice());
            assert!(hdr.is_mono());
            assert_eq!(payload, b"hello-voice");

            assert!(
                tokio::time::timeout(Duration::from_millis(80), alice.conn.read_datagram())
                    .await
                    .is_err(),
                "sender must never receive their own voice audio back"
            );

            alice.close();
            bob.close();
            handle.abort();
        }

        #[tokio::test]
        async fn skips_voice_forwarding_for_locally_muted_and_deafened_peers() {
            let (addr, fp, _state, handle) = spawn_test_server(None).await;
            let mut alice = connect_authenticated_client(addr, &fp, "Alice", None).await;
            alice
                .send(&ClientControl::CreateRoom { password: None })
                .await;
            let room_id = match alice.recv().await {
                ServerControl::RoomJoined { room_id, .. } => room_id,
                other => panic!("Expected RoomJoined for Alice, got {other:?}"),
            };

            let mut bob = connect_authenticated_client(addr, &fp, "Bob", None).await;
            bob.send(&ClientControl::JoinRoom {
                room_id: room_id.clone(),
                password: None,
            })
            .await;
            assert!(matches!(bob.recv().await, ServerControl::RoomJoined { .. }));
            let _ = alice.recv().await;

            let mut carol = connect_authenticated_client(addr, &fp, "Carol", None).await;
            carol
                .send(&ClientControl::JoinRoom {
                    room_id,
                    password: None,
                })
                .await;
            assert!(matches!(
                carol.recv().await,
                ServerControl::RoomJoined { .. }
            ));
            let _ = alice.recv().await;
            let _ = bob.recv().await;

            // Bob locally mutes Alice; Carol deafens herself.
            bob.send(&ClientControl::SetVoicePeerMuted {
                target_peer_id: alice.peer_id,
                muted: true,
            })
            .await;
            carol
                .send(&ClientControl::SetVoiceState {
                    muted: false,
                    deafened: true,
                })
                .await;

            // Wait for Carol's voice state update to reach Alice so server has processed both controls.
            let _ = alice.recv().await;
            let _ = bob.recv().await;

            let voice_pkt = encode_audio_packet(
                &AudioPacketHeader {
                    sender_id: alice.peer_id,
                    audio_seq: 1,
                    timestamp_ms: 20,
                    flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
                },
                b"muted-check",
            )
            .unwrap();
            let _ = alice.conn.send_datagram(voice_pkt);

            assert!(
                tokio::time::timeout(Duration::from_millis(120), bob.conn.read_datagram())
                    .await
                    .is_err(),
                "Bob locally muted Alice and must not receive Alice's voice packets"
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(80), carol.conn.read_datagram())
                    .await
                    .is_err(),
                "deafened Carol must not receive voice packets"
            );

            // Bob unmutes Alice -> next voice packet must arrive.
            bob.send(&ClientControl::SetVoicePeerMuted {
                target_peer_id: alice.peer_id,
                muted: false,
            })
            .await;
            bob.send(&ClientControl::Ping { client_time_ms: 1 }).await;
            assert!(matches!(bob.recv().await, ServerControl::Pong { .. }));

            let voice_pkt2 = encode_audio_packet(
                &AudioPacketHeader {
                    sender_id: alice.peer_id,
                    audio_seq: 2,
                    timestamp_ms: 40,
                    flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
                },
                b"unmuted-now",
            )
            .unwrap();
            let _ = alice.conn.send_datagram(voice_pkt2);

            let got = tokio::time::timeout(Duration::from_secs(3), bob.conn.read_datagram())
                .await
                .expect("Bob must receive Alice's voice after unmuting")
                .unwrap();
            let (_, payload) = AudioPacketHeader::decode(&got).unwrap();
            assert_eq!(payload, b"unmuted-now");

            alice.close();
            bob.close();
            carol.close();
            handle.abort();
        }

        #[tokio::test]
        async fn broadcasts_peer_voice_state_updates_and_enforces_deafen_implies_mute() {
            let (addr, fp, _state, handle) = spawn_test_server(None).await;
            let mut alice = connect_authenticated_client(addr, &fp, "Alice", None).await;
            alice
                .send(&ClientControl::CreateRoom { password: None })
                .await;
            let room_id = match alice.recv().await {
                ServerControl::RoomJoined { room_id, .. } => room_id,
                other => panic!("Expected RoomJoined for Alice, got {other:?}"),
            };

            let mut bob = connect_authenticated_client(addr, &fp, "Bob", None).await;
            bob.send(&ClientControl::JoinRoom {
                room_id,
                password: None,
            })
            .await;
            assert!(matches!(bob.recv().await, ServerControl::RoomJoined { .. }));
            let _ = alice.recv().await;

            // Even if client passes muted=false with deafened=true, SFU must enforce muted=true.
            alice
                .send(&ClientControl::SetVoiceState {
                    muted: false,
                    deafened: true,
                })
                .await;

            let update = bob.recv().await;
            assert_eq!(
                update,
                ServerControl::PeerVoiceStateUpdated {
                    peer_id: alice.peer_id,
                    voice: VoicePeerState {
                        muted: true,
                        deafened: true,
                    },
                },
                "SFU must broadcast voice state update with deafened implying muted=true"
            );

            alice.close();
            bob.close();
            handle.abort();
        }
    }
}
