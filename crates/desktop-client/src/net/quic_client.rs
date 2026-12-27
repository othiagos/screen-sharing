//! QUIC SFU client transport handling control signaling, video `UniStream`s, and audio datagrams.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use parking_lot::Mutex;
use quinn::{Connection, Endpoint, RecvStream, SendDatagramError, SendStream};
use shared_protocol::{
    AUDIO_HEADER_LEN, AudioPacketHeader, ClientControl, ControlErrorCode, MAX_AUDIO_PACKET_BYTES,
    MAX_CONTROL_FRAME_BYTES, MAX_VIDEO_FRAME_BYTES, MEDIA_KIND_AUDIO, MEDIA_KIND_VIDEO,
    PROTOCOL_VERSION, PeerId, PeerInfo, RoomId, ServerControl, StreamMetadata, ThrottleReason,
    VIDEO_FLAG_KEYFRAME, VIDEO_HEADER_LEN, VideoFrameHeader, VoicePeerState,
    decode_control_payload, encode_audio_packet, encode_control_frame, encode_video_packet,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::net::error::NetworkError;
use crate::net::tls::{
    TofuCheckResult, TofuServerCertVerifier, build_quic_client_config, sni_for_host,
};

const MAX_IN_FLIGHT_VIDEO_STREAMS: usize = 6;

/// Typed classification of a QUIC session disconnect for localized UI reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectKind {
    /// Connection timed out without response from the server.
    TimedOut,
    /// Connection was cleanly closed by the application or server.
    Closed,
    /// Connection was unexpectedly reset by the remote peer.
    Reset,
    /// Any other transport close condition.
    Other,
}

impl DisconnectKind {
    fn from_connection_error(err: &quinn::ConnectionError) -> Self {
        match err {
            quinn::ConnectionError::TimedOut => Self::TimedOut,
            quinn::ConnectionError::ApplicationClosed(_)
            | quinn::ConnectionError::LocallyClosed => Self::Closed,
            quinn::ConnectionError::Reset => Self::Reset,
            _ => Self::Other,
        }
    }
}

/// High-level events emitted by [`SfuClient`] for the UI or application controller.
#[derive(Debug, Clone)]
pub enum SfuEvent {
    /// Server TLS identity is untrusted or changed and requires explicit TOFU confirmation.
    TrustRequired {
        /// Server address (`host:port`) presented to the user.
        server_addr: String,
        /// Observed SHA-256 leaf certificate fingerprint.
        fingerprint: String,
        /// Previous trusted fingerprint when the server's identity changed.
        changed_from: Option<String>,
    },
    /// Authenticated QUIC session established with the SFU.
    Connected {
        /// Session [`PeerId`] assigned by the server.
        local_peer_id: PeerId,
        /// Connected server address (`host:port`).
        server_addr: String,
    },
    /// Successfully created or joined a room.
    RoomJoined {
        /// Short room code.
        room_id: RoomId,
        /// Local client's assigned [`PeerId`].
        local_peer_id: PeerId,
        /// Participants already present in the room.
        peers: Vec<PeerInfo>,
    },
    /// Another participant joined the current room.
    PeerJoined(PeerInfo),
    /// Another participant left or disconnected from the current room.
    PeerLeft {
        /// Departed peer's session ID.
        peer_id: PeerId,
    },
    /// Another participant started, updated, or stopped broadcasting.
    PeerBroadcastUpdated {
        /// Broadcaster's session ID.
        peer_id: PeerId,
        /// New stream metadata, or `None` if broadcasting stopped.
        metadata: Option<StreamMetadata>,
    },
    /// Another participant updated their self-mute or self-deafen voice chat state.
    PeerVoiceStateUpdated {
        /// Participant's session ID.
        peer_id: PeerId,
        /// Updated voice mute/deafen state.
        voice: VoicePeerState,
    },
    /// Server requested an immediate keyframe from the local broadcaster.
    ForceKeyframe,
    /// Updated application-level round-trip time sample.
    RttUpdated {
        /// Measured RTT in milliseconds.
        rtt_ms: u32,
    },
    /// Structured control-plane error returned by the SFU server.
    ServerError {
        /// Machine-readable error code.
        code: ControlErrorCode,
        /// Server diagnostic detail.
        message: String,
    },
    /// Active QUIC session closed or timed out.
    Disconnected {
        /// Typed disconnect category for localized user messages.
        kind: DisconnectKind,
        /// Raw transport close reason string for diagnostic logs.
        reason: String,
    },
}

/// Callback hooks for incoming SFU media packets.
pub trait MediaSink: Send + Sync + 'static {
    /// Invoked on each incoming video frame `UniStream`.
    fn on_video_frame(&self, header: VideoFrameHeader, payload: Bytes);
    /// Invoked on each incoming Opus audio datagram or fallback `UniStream`.
    fn on_audio_packet(&self, header: AudioPacketHeader, payload: Bytes);
}

/// Live QUIC SFU client session handle (cheaply cloneable for UI + media pipelines).
#[derive(Clone)]
pub struct SfuClient {
    conn: Connection,
    endpoint: Endpoint,
    rt_handle: tokio::runtime::Handle,
    ctrl_tx: mpsc::UnboundedSender<ClientControl>,
    cancel: CancellationToken,
    local_peer_id: PeerId,
    force_keyframe: Arc<AtomicBool>,
    rtt_ms: Arc<AtomicU64>,
    in_flight_video: Arc<AtomicUsize>,
    send_stall_flag: Arc<AtomicBool>,
    sfu_bitrate_hint: Arc<Mutex<Option<SfuBitrateHintSnapshot>>>,
    bytes_sent: Arc<AtomicU64>,
    bytes_received: Arc<AtomicU64>,
}

/// Snapshot of client-side network throughput and latency counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct NetworkCounters {
    /// Latest measured RTT in milliseconds.
    pub rtt_ms: u32,
    /// Cumulative outgoing media bytes sent over QUIC.
    pub bytes_sent: u64,
    /// Cumulative incoming media bytes received over QUIC.
    pub bytes_received: u64,
    /// Number of video frame `UniStream`s currently in flight.
    pub in_flight_video: usize,
}

/// Real-time QUIC path telemetry used by the adaptive bitrate controller.
#[derive(Debug, Clone, Copy, Default)]
pub struct QuicPathTelemetry {
    /// Current path RTT in milliseconds.
    pub rtt_ms: u32,
    /// Current congestion window in bytes.
    pub cwnd_bytes: u64,
    /// Cumulative QUIC packets sent.
    pub sent_packets: u64,
    /// Cumulative QUIC packets lost.
    pub lost_packets: u64,
    /// Cumulative congestion events reported by Quinn.
    pub congestion_events: u64,
    /// Number of video frame `UniStream`s currently in flight.
    pub in_flight_video: usize,
    /// `true` if a recent video frame send exceeded the stall threshold (180 ms).
    pub send_stall_flagged: bool,
}

/// Latest SFU viewer-congestion hint delivered to the broadcaster.
#[derive(Debug, Clone, Copy)]
pub struct SfuBitrateHintSnapshot {
    /// Optional downstream bitrate cap in bits per second.
    pub target_max_bps: Option<u32>,
    /// Optional downstream FPS ceiling.
    pub min_fps_cap: Option<u8>,
    /// Reported congestion cause.
    pub congestion_source: ThrottleReason,
    /// Monotonic timestamp when this hint was received.
    pub updated_at: Instant,
}

/// Parameters required to connect and authenticate with an SFU node.
#[derive(Debug, Clone)]
pub struct ConnectRequest {
    /// Target SFU server address (`host:port`).
    pub server_addr: String,
    /// Requested participant nickname.
    pub nickname: String,
    /// Optional shared access token (`SFU_AUTH_TOKEN`).
    pub auth_token: Option<String>,
    /// Previously trusted SHA-256 fingerprint for TOFU pinning, if any.
    pub pinned_fingerprint: Option<String>,
}

/// Outcome of [`connect_sfu`]: either an active authenticated session or a TOFU verification
/// prompt.
pub enum ConnectOutcome {
    /// Authenticated QUIC SFU session ready for room signaling and media.
    Connected(SfuClient),
    /// Untrusted or changed server certificate requiring explicit user approval.
    TrustRequired {
        /// Target server address (`host:port`).
        server_addr: String,
        /// Observed colon-separated SHA-256 fingerprint.
        fingerprint: String,
        /// Previously trusted fingerprint when a mismatch occurred.
        changed_from: Option<String>,
    },
}

/// Connects to an SFU server over QUIC with TOFU fingerprint enforcement and performs
/// `Hello`/`Welcome`.
///
/// # Errors
/// Returns [`NetworkError`] if address resolution, UDP socket binding, TLS/QUIC handshake, or
/// `Hello`/`Welcome` authentication fails.
pub async fn connect_sfu(
    req: ConnectRequest,
    event_tx: mpsc::UnboundedSender<SfuEvent>,
    media_sink: Arc<dyn MediaSink>,
) -> Result<ConnectOutcome, NetworkError> {
    let (socket_addr, sni_host) = resolve_server_addr(&req.server_addr).await?;

    let verifier = match &req.pinned_fingerprint {
        Some(fp) => TofuServerCertVerifier::pinned(fp),
        None => TofuServerCertVerifier::probe(),
    };

    let client_cfg = build_quic_client_config(Arc::clone(&verifier))?;
    let bind_addr = if socket_addr.is_ipv6() {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    };
    let mut endpoint = Endpoint::client(bind_addr).map_err(NetworkError::SocketBind)?;
    endpoint.set_default_client_config(client_cfg);

    let connecting = endpoint.connect(socket_addr, &sni_host)?;

    let conn = match connecting.await {
        Ok(c) => c,
        Err(err) => {
            if let TofuCheckResult::Mismatch { expected, actual } = verifier.check_result() {
                endpoint.close(0u32.into(), b"cert mismatch");
                let _ = event_tx.send(SfuEvent::TrustRequired {
                    server_addr: req.server_addr.clone(),
                    fingerprint: actual.clone(),
                    changed_from: Some(expected.clone()),
                });
                return Ok(ConnectOutcome::TrustRequired {
                    server_addr: req.server_addr,
                    fingerprint: actual,
                    changed_from: Some(expected),
                });
            }
            return Err(NetworkError::Connection(err));
        }
    };

    // If no fingerprint was pinned yet, abort before sending credentials and prompt user to trust.
    if let TofuCheckResult::UntrustedNew { fingerprint } = verifier.check_result() {
        conn.close(0u32.into(), b"tofu confirm");
        endpoint.close(0u32.into(), b"tofu confirm");
        let _ = event_tx.send(SfuEvent::TrustRequired {
            server_addr: req.server_addr.clone(),
            fingerprint: fingerprint.clone(),
            changed_from: None,
        });
        return Ok(ConnectOutcome::TrustRequired {
            server_addr: req.server_addr,
            fingerprint,
            changed_from: None,
        });
    }

    let (mut ctrl_send, mut ctrl_recv) = conn.open_bi().await?;

    let hello = ClientControl::Hello {
        protocol_version: PROTOCOL_VERSION,
        nickname: req.nickname.clone(),
        auth_token: req.auth_token.clone(),
    };
    write_control_msg(&mut ctrl_send, &hello).await?;

    let first_msg = tokio::time::timeout(Duration::from_secs(6), read_control_msg(&mut ctrl_recv))
        .await
        .map_err(|_| NetworkError::HandshakeTimeout)??
        .ok_or(NetworkError::HandshakeClosed)?;

    let local_peer_id = match first_msg {
        ServerControl::Welcome { local_peer_id } => local_peer_id,
        ServerControl::Error { code, message } => {
            conn.close(0u32.into(), b"rejected");
            endpoint.close(0u32.into(), b"rejected");
            return Err(NetworkError::ServerRejected { code, message });
        }
        other => {
            conn.close(0u32.into(), b"unexpected handshake");
            endpoint.close(0u32.into(), b"unexpected handshake");
            return Err(NetworkError::UnexpectedHandshake(format!("{other:?}")));
        }
    };

    info!(%local_peer_id, server = %req.server_addr, "Authenticated with QUIC SFU");
    let _ = event_tx.send(SfuEvent::Connected {
        local_peer_id,
        server_addr: req.server_addr,
    });

    let cancel = CancellationToken::new();
    let (ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let force_keyframe = Arc::new(AtomicBool::new(false));
    let rtt_ms = Arc::new(AtomicU64::new(0));
    let in_flight_video = Arc::new(AtomicUsize::new(0));
    let send_stall_flag = Arc::new(AtomicBool::new(false));
    let sfu_bitrate_hint = Arc::new(Mutex::new(None));
    let bytes_sent = Arc::new(AtomicU64::new(0));
    let bytes_received = Arc::new(AtomicU64::new(0));
    let logged_first_audio = Arc::new(AtomicBool::new(false));

    spawn_control_writer(ctrl_send, ctrl_rx, cancel.clone());
    spawn_control_reader(
        ctrl_recv,
        event_tx.clone(),
        Arc::clone(&force_keyframe),
        Arc::clone(&rtt_ms),
        Arc::clone(&sfu_bitrate_hint),
        cancel.clone(),
    );
    spawn_ping_loop(ctrl_tx.clone(), cancel.clone());
    spawn_uni_media_acceptor(
        conn.clone(),
        media_sink.clone(),
        Arc::clone(&bytes_received),
        Arc::clone(&logged_first_audio),
        cancel.clone(),
    );
    spawn_datagram_audio_reader(
        conn.clone(),
        media_sink,
        Arc::clone(&bytes_received),
        logged_first_audio,
        cancel.clone(),
    );

    // Watch connection close to propagate clean Disconnected event.
    {
        let conn_watch = conn.clone();
        let cancel_watch = cancel.clone();
        let ev = event_tx;
        tokio::spawn(async move {
            let (kind, reason) = tokio::select! {
                biased;
                () = cancel_watch.cancelled() => return,
                closed = conn_watch.closed() => (
                    DisconnectKind::from_connection_error(&closed),
                    format!("{closed}"),
                ),
            };
            cancel_watch.cancel();
            let _ = ev.send(SfuEvent::Disconnected { kind, reason });
        });
    }

    Ok(ConnectOutcome::Connected(SfuClient {
        conn,
        endpoint,
        rt_handle: tokio::runtime::Handle::current(),
        ctrl_tx,
        cancel,
        local_peer_id,
        force_keyframe,
        rtt_ms,
        in_flight_video,
        send_stall_flag,
        sfu_bitrate_hint,
        bytes_sent,
        bytes_received,
    }))
}

impl SfuClient {
    /// Returns the server-assigned [`PeerId`] for this session.
    #[must_use]
    pub fn local_peer_id(&self) -> PeerId {
        self.local_peer_id
    }

    /// Enqueues a raw [`ClientControl`] message onto the control writer task.
    pub fn send_control(&self, msg: ClientControl) {
        let _ = self.ctrl_tx.send(msg);
    }

    /// Requests creation of a new room with an optional password.
    pub fn create_room(&self, password: Option<String>) {
        self.send_control(ClientControl::CreateRoom { password });
    }

    /// Requests joining an existing room by code and optional password.
    pub fn join_room(&self, room_id: String, password: Option<String>) {
        self.send_control(ClientControl::JoinRoom { room_id, password });
    }

    /// Leaves the currently joined room.
    pub fn leave_room(&self) {
        self.send_control(ClientControl::LeaveRoom);
    }

    /// Announces or updates the local broadcast metadata.
    pub fn start_broadcast(&self, metadata: StreamMetadata) {
        self.send_control(ClientControl::StartBroadcast { metadata });
    }

    /// Ends the local broadcast and clears cached SFU bitrate hints.
    pub fn stop_broadcast(&self) {
        *self.sfu_bitrate_hint.lock() = None;
        self.send_stall_flag.store(false, Ordering::Release);
        self.send_control(ClientControl::StopBroadcast);
    }

    /// Updates video/audio forwarding subscriptions for `broadcaster_id`.
    pub fn set_subscription(&self, broadcaster_id: PeerId, video: bool, audio: bool) {
        self.send_control(ClientControl::SetSubscription {
            broadcaster_id,
            video,
            audio,
        });
    }

    /// Requests an immediate keyframe from `broadcaster_id`.
    pub fn request_keyframe(&self, broadcaster_id: PeerId) {
        self.send_control(ClientControl::RequestKeyframe { broadcaster_id });
    }

    /// Reports viewer-side decoder drops/errors for SFU congestion control.
    pub fn send_viewer_feedback(
        &self,
        broadcaster_id: PeerId,
        queue_drops: u32,
        decode_errors: u32,
    ) {
        self.send_control(ClientControl::ViewerFeedback {
            broadcaster_id,
            queue_drops,
            decode_errors,
        });
    }

    /// Updates local self-mute and self-deafen state for room voice chat.
    pub fn set_voice_state(&self, muted: bool, deafened: bool) {
        self.send_control(ClientControl::SetVoiceState {
            muted: muted || deafened,
            deafened,
        });
    }

    /// Tells the SFU to skip or resume forwarding voice audio from `target_peer_id` to this client.
    pub fn set_voice_peer_muted(&self, target_peer_id: PeerId, muted: bool) {
        self.send_control(ClientControl::SetVoicePeerMuted {
            target_peer_id,
            muted,
        });
    }

    /// Consumes and resets any server-requested IDR keyframe trigger.
    #[must_use]
    pub fn take_force_keyframe(&self) -> bool {
        self.force_keyframe.swap(false, Ordering::AcqRel)
    }

    /// Snapshot of current RTT and byte counters.
    #[must_use]
    pub fn counters(&self) -> NetworkCounters {
        let ping_rtt = self.rtt_ms.load(Ordering::Relaxed) as u32;
        let quic_rtt = self.conn.rtt().as_millis() as u32;
        NetworkCounters {
            rtt_ms: if ping_rtt > 0 { ping_rtt } else { quic_rtt },
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            in_flight_video: self.in_flight_video.load(Ordering::Relaxed),
        }
    }

    /// Reads current QUIC path telemetry (RTT, cwnd, loss, congestion events, queue depth).
    #[must_use]
    pub fn path_telemetry(&self) -> QuicPathTelemetry {
        let path = self.conn.stats().path;
        let path_rtt_ms = path.rtt.as_millis() as u32;
        let fallback_rtt = self.rtt_ms.load(Ordering::Relaxed) as u32;
        QuicPathTelemetry {
            rtt_ms: if path_rtt_ms > 0 {
                path_rtt_ms
            } else {
                fallback_rtt
            },
            cwnd_bytes: path.cwnd,
            sent_packets: path.sent_packets,
            lost_packets: path.lost_packets,
            congestion_events: path.congestion_events,
            in_flight_video: self.in_flight_video.load(Ordering::Acquire),
            send_stall_flagged: self.send_stall_flag.swap(false, Ordering::AcqRel),
        }
    }

    /// Returns the latest non-expired SFU bitrate hint received for the local broadcaster.
    #[must_use]
    pub fn sfu_bitrate_hint(&self) -> Option<SfuBitrateHintSnapshot> {
        let guard = self.sfu_bitrate_hint.lock();
        guard.filter(|snap| snap.updated_at.elapsed() <= Duration::from_secs(6))
    }

    /// Enqueues an encoded H.264 frame over an independent QUIC `UniStream` (prevents frame
    /// head-of-line stalling).
    ///
    /// # Errors
    /// Returns [`NetworkError::Protocol`] if encoding the video packet exceeds protocol limits.
    pub fn send_video_frame(
        &self,
        header: &VideoFrameHeader,
        payload: &[u8],
    ) -> Result<bool, NetworkError> {
        let is_keyframe = (header.flags & VIDEO_FLAG_KEYFRAME) != 0;
        let current = self.in_flight_video.load(Ordering::Acquire);
        if current >= MAX_IN_FLIGHT_VIDEO_STREAMS && !is_keyframe {
            return Ok(false);
        }

        let packet = encode_video_packet(header, payload)?;
        Ok(self.send_video_packet(packet, is_keyframe))
    }

    /// Enqueues a pre-framed binary video packet (`VIDEO_HEADER_LEN + payload`) directly over QUIC
    /// with zero extra copies. Returns `false` if dropped due to in-flight backpressure.
    #[must_use]
    pub fn send_video_packet(&self, packet: Bytes, is_keyframe: bool) -> bool {
        let current = self.in_flight_video.load(Ordering::Acquire);
        if current >= MAX_IN_FLIGHT_VIDEO_STREAMS && !is_keyframe {
            return false;
        }

        let len = packet.len() as u64;
        let conn = self.conn.clone();
        let in_flight = Arc::clone(&self.in_flight_video);
        let send_stall_flag = Arc::clone(&self.send_stall_flag);
        let bytes_sent = Arc::clone(&self.bytes_sent);

        in_flight.fetch_add(1, Ordering::AcqRel);
        self.rt_handle.spawn(async move {
            let started = Instant::now();
            let result = async {
                let mut send = conn.open_uni().await?;
                if is_keyframe {
                    let _ = send.set_priority(10);
                }
                send.write_all(&packet).await?;
                let _ = send.finish();
                Ok::<(), NetworkError>(())
            }
            .await;

            in_flight.fetch_sub(1, Ordering::AcqRel);
            if started.elapsed() >= Duration::from_millis(180) {
                send_stall_flag.store(true, Ordering::Release);
            }
            if let Err(err) = result {
                debug!("Failed sending QUIC video UniStream: {err}");
            } else {
                bytes_sent.fetch_add(len, Ordering::Relaxed);
            }
        });

        true
    }

    /// Sends a 20 ms Opus packet over unreliable QUIC datagram (with `UniStream` fallback if
    /// datagrams are unavailable).
    ///
    /// # Errors
    /// Returns [`NetworkError::Protocol`] if the Opus payload exceeds protocol limits, or
    /// [`NetworkError::Connection`] if the QUIC connection has closed.
    pub fn send_audio_packet(
        &self,
        header: &AudioPacketHeader,
        payload: &[u8],
    ) -> Result<(), NetworkError> {
        let packet = encode_audio_packet(header, payload)?;
        let len = packet.len() as u64;

        match self.conn.send_datagram(packet.clone()) {
            Ok(()) => {
                self.bytes_sent.fetch_add(len, Ordering::Relaxed);
                Ok(())
            }
            Err(
                SendDatagramError::TooLarge
                | SendDatagramError::Disabled
                | SendDatagramError::UnsupportedByPeer,
            ) => {
                let conn = self.conn.clone();
                let bytes_sent = Arc::clone(&self.bytes_sent);
                self.rt_handle.spawn(async move {
                    if let Ok(mut s) = conn.open_uni().await {
                        if s.write_all(&packet).await.is_ok() {
                            bytes_sent.fetch_add(len, Ordering::Relaxed);
                        }
                        let _ = s.finish();
                    }
                });
                Ok(())
            }
            Err(SendDatagramError::ConnectionLost(err)) => Err(NetworkError::Connection(err)),
        }
    }

    /// Gracefully cancels background tasks and closes the QUIC connection and UDP endpoint.
    pub fn disconnect(&self) {
        self.cancel.cancel();
        self.conn.close(0u32.into(), b"client disconnect");
        self.endpoint.close(0u32.into(), b"client disconnect");
    }
}

async fn resolve_server_addr(addr_str: &str) -> Result<(SocketAddr, String), NetworkError> {
    let trimmed = addr_str.trim();
    if let Ok(sock) = trimmed.parse::<SocketAddr>() {
        return Ok((sock, "localhost".to_string()));
    }

    let (host, _) = trimmed
        .rsplit_once(':')
        .ok_or_else(|| NetworkError::InvalidServerAddress {
            addr: trimmed.to_string(),
        })?;

    let mut resolved =
        tokio::net::lookup_host(trimmed)
            .await
            .map_err(|source| NetworkError::DnsResolution {
                host: trimmed.to_string(),
                source,
            })?;
    let sock = resolved
        .next()
        .ok_or_else(|| NetworkError::NoResolvedAddress {
            host: trimmed.to_string(),
        })?;

    Ok((sock, sni_for_host(host)))
}

fn spawn_control_writer(
    mut ctrl_send: SendStream,
    mut ctrl_rx: mpsc::UnboundedReceiver<ClientControl>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                maybe = ctrl_rx.recv() => {
                    let Some(msg) = maybe else { break };
                    if let Err(err) = write_control_msg(&mut ctrl_send, &msg).await {
                        warn!("QUIC control write failed: {err}");
                        break;
                    }
                }
            }
        }
        let _ = ctrl_send.finish();
    });
}

fn spawn_control_reader(
    mut ctrl_recv: RecvStream,
    event_tx: mpsc::UnboundedSender<SfuEvent>,
    force_keyframe: Arc<AtomicBool>,
    rtt_ms: Arc<AtomicU64>,
    sfu_bitrate_hint: Arc<Mutex<Option<SfuBitrateHintSnapshot>>>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                () = cancel.cancelled() => break,
                res = read_control_msg(&mut ctrl_recv) => match res {
                    Ok(Some(m)) => m,
                    Ok(None) => break,
                    Err(err) => {
                        debug!("Control read ended: {err}");
                        break;
                    }
                }
            };

            match msg {
                ServerControl::Welcome { .. } => {}
                ServerControl::RoomJoined {
                    room_id,
                    local_peer_id,
                    peers,
                } => {
                    let _ = event_tx.send(SfuEvent::RoomJoined {
                        room_id,
                        local_peer_id,
                        peers,
                    });
                }
                ServerControl::PeerJoined { peer } => {
                    let _ = event_tx.send(SfuEvent::PeerJoined(peer));
                }
                ServerControl::PeerLeft { peer_id } => {
                    let _ = event_tx.send(SfuEvent::PeerLeft { peer_id });
                }
                ServerControl::PeerStreamStarted { peer_id, metadata } => {
                    let _ = event_tx.send(SfuEvent::PeerBroadcastUpdated {
                        peer_id,
                        metadata: Some(metadata),
                    });
                }
                ServerControl::PeerStreamStopped { peer_id } => {
                    let _ = event_tx.send(SfuEvent::PeerBroadcastUpdated {
                        peer_id,
                        metadata: None,
                    });
                }
                ServerControl::PeerVoiceStateUpdated { peer_id, voice } => {
                    let _ = event_tx.send(SfuEvent::PeerVoiceStateUpdated { peer_id, voice });
                }
                ServerControl::ForceKeyframe => {
                    force_keyframe.store(true, Ordering::Release);
                    let _ = event_tx.send(SfuEvent::ForceKeyframe);
                }
                ServerControl::BitrateHint {
                    target_max_bps,
                    min_fps_cap,
                    congestion_source,
                } => {
                    *sfu_bitrate_hint.lock() = Some(SfuBitrateHintSnapshot {
                        target_max_bps,
                        min_fps_cap,
                        congestion_source,
                        updated_at: Instant::now(),
                    });
                }
                ServerControl::Error { code, message } => {
                    let _ = event_tx.send(SfuEvent::ServerError { code, message });
                }
                ServerControl::Pong { client_time_ms } => {
                    let now = now_unix_ms();
                    let sample = now.saturating_sub(client_time_ms);
                    rtt_ms.store(sample, Ordering::Relaxed);
                    let _ = event_tx.send(SfuEvent::RttUpdated {
                        rtt_ms: sample as u32,
                    });
                }
            }
        }
        cancel.cancel();
    });
}

fn spawn_ping_loop(ctrl_tx: mpsc::UnboundedSender<ClientControl>, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = tick.tick() => {
                    let _ = ctrl_tx.send(ClientControl::Ping {
                        client_time_ms: now_unix_ms(),
                    });
                }
            }
        }
    });
}

fn spawn_uni_media_acceptor(
    conn: Connection,
    media_sink: Arc<dyn MediaSink>,
    bytes_received: Arc<AtomicU64>,
    logged_first_audio: Arc<AtomicBool>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            let recv = tokio::select! {
                () = cancel.cancelled() => break,
                res = conn.accept_uni() => match res {
                    Ok(r) => r,
                    Err(err) => {
                        debug!("QUIC accept_uni ended: {err}");
                        break;
                    }
                }
            };

            let sink = Arc::clone(&media_sink);
            let rx_bytes = Arc::clone(&bytes_received);
            let first_audio = Arc::clone(&logged_first_audio);
            tokio::spawn(async move {
                if let Err(err) = read_uni_media_stream(recv, sink, rx_bytes, first_audio).await {
                    debug!("Dropping malformed incoming QUIC UniStream: {err}");
                }
            });
        }
    });
}

async fn read_uni_media_stream(
    mut recv: RecvStream,
    media_sink: Arc<dyn MediaSink>,
    bytes_received: Arc<AtomicU64>,
    logged_first_audio: Arc<AtomicBool>,
) -> Result<(), NetworkError> {
    let buf = recv
        .read_to_end(VIDEO_HEADER_LEN + MAX_VIDEO_FRAME_BYTES)
        .await?;
    if buf.is_empty() {
        return Ok(());
    }
    let kind = buf[0];
    bytes_received.fetch_add(buf.len() as u64, Ordering::Relaxed);

    if kind == MEDIA_KIND_VIDEO {
        let (header, payload) = VideoFrameHeader::decode(&buf)?;
        media_sink.on_video_frame(header, Bytes::copy_from_slice(payload));
        return Ok(());
    }

    if kind == MEDIA_KIND_AUDIO {
        if buf.len() > AUDIO_HEADER_LEN + MAX_AUDIO_PACKET_BYTES {
            return Err(NetworkError::AudioPayloadTooLarge {
                actual: buf.len() - AUDIO_HEADER_LEN,
                max: MAX_AUDIO_PACKET_BYTES,
            });
        }
        let (header, payload) = AudioPacketHeader::decode(&buf)?;
        if !logged_first_audio.swap(true, Ordering::AcqRel) {
            info!(
                transport = "unistream",
                sender = %header.sender_id,
                seq = header.audio_seq,
                "Received first audio packet"
            );
        }
        media_sink.on_audio_packet(header, Bytes::copy_from_slice(payload));
        return Ok(());
    }

    Err(NetworkError::UnknownStreamKind { kind })
}

fn spawn_datagram_audio_reader(
    conn: Connection,
    media_sink: Arc<dyn MediaSink>,
    bytes_received: Arc<AtomicU64>,
    logged_first_audio: Arc<AtomicBool>,
    cancel: CancellationToken,
) {
    const DECODE_WARN_INTERVAL: Duration = Duration::from_secs(5);

    tokio::spawn(async move {
        let mut last_decode_warn: Option<Instant> = None;
        let mut suppressed_decode_errors: u64 = 0;

        loop {
            let datagram = tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                res = conn.read_datagram() => match res {
                    Ok(d) => d,
                    Err(err) => {
                        if cancel.is_cancelled() {
                            debug!("QUIC read_datagram ended after cancel: {err}");
                        } else {
                            warn!("QUIC audio datagram reader stopped unexpectedly: {err}");
                        }
                        break;
                    }
                }
            };

            bytes_received.fetch_add(datagram.len() as u64, Ordering::Relaxed);
            match AudioPacketHeader::decode(&datagram) {
                Ok((header, payload)) => {
                    if !logged_first_audio.swap(true, Ordering::AcqRel) {
                        info!(
                            transport = "datagram",
                            sender = %header.sender_id,
                            seq = header.audio_seq,
                            "Received first audio packet"
                        );
                    }
                    media_sink.on_audio_packet(header, Bytes::copy_from_slice(payload));
                }
                Err(err) => {
                    if last_decode_warn.is_none_or(|prev| prev.elapsed() >= DECODE_WARN_INTERVAL) {
                        let suppressed = suppressed_decode_errors;
                        suppressed_decode_errors = 0;
                        last_decode_warn = Some(Instant::now());
                        warn!(
                            bytes = datagram.len(),
                            suppressed, "Malformed incoming audio datagram: {err}"
                        );
                    } else {
                        suppressed_decode_errors = suppressed_decode_errors.saturating_add(1);
                    }
                }
            }
        }
    });
}

async fn write_control_msg(send: &mut SendStream, msg: &ClientControl) -> Result<(), NetworkError> {
    let framed = encode_control_frame(msg)?;
    send.write_all(&framed).await?;
    Ok(())
}

async fn read_control_msg(recv: &mut RecvStream) -> Result<Option<ServerControl>, NetworkError> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(err) => return Err(NetworkError::StreamRead(err)),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_CONTROL_FRAME_BYTES {
        return Err(NetworkError::ControlFrameTooLarge {
            actual: len,
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    let mut payload = vec![0u8; len];
    recv.read_exact(&mut payload).await?;
    let msg: ServerControl = decode_control_payload(&payload)?;
    Ok(Some(msg))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
