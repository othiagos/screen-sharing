//! Shared wire protocol types, binary media headers, VBR bitrate tiers, and TLS fingerprint
//! helpers for Screen Share's QUIC SFU and desktop client.
//!
//! # Wire Overview
//! - **Control plane:** length-prefixed (`u32` LE) JSON frames carrying [`ClientControl`] and
//!   [`ServerControl`] over a bidirectional QUIC stream.
//! - **Video media:** independent unidirectional QUIC streams prefixed with a fixed 36-byte
//!   [`VideoFrameHeader`].
//! - **Audio media:** unreliable QUIC datagrams (or fallback unidirectional streams) prefixed with
//!   a fixed 28-byte [`AudioPacketHeader`].

use std::fmt::Write;

use bytes::{BufMut, Bytes, BytesMut};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// Short room identifier shared between participants.
pub type RoomId = String;
/// Globally unique peer session identifier assigned by the SFU server.
pub type PeerId = Uuid;

/// Wire protocol version negotiated during the initial [`ClientControl::Hello`] handshake.
pub const PROTOCOL_VERSION: u16 = 5;
/// QUIC ALPN identifier negotiated during the TLS 1.3 handshake.
pub const ALPN_SFU_QUIC: &[u8] = b"screenshare-sfu/1";

/// Hard lower bound for adaptive video bitrate in bits per second (400 kbps).
pub const MIN_ADAPTIVE_BITRATE_BPS: u32 = 400_000;
/// Minimum bitrate floor preserved when only a minority of viewers are congested (1 Mbps).
pub const SFU_MINORITY_FLOOR_BPS: u32 = 1_000_000;
/// Hard upper bound for adaptive video bitrate in bits per second (12 Mbps).
pub const MAX_ADAPTIVE_BITRATE_BPS: u32 = 12_000_000;
/// Frame-rate preset used by the crisp 4:4:4 "Sharp Text" reading mode.
pub const TEXT_FOCUS_FPS: u8 = 5;

/// Quantizes an arbitrary frame rate to one of the supported presets (`5`, `15`, `30`, `60`).
///
/// # Examples
///
/// ```
/// use shared_protocol::sanitize_video_fps;
///
/// assert_eq!(sanitize_video_fps(4), 5);
/// assert_eq!(sanitize_video_fps(24), 30);
/// assert_eq!(sanitize_video_fps(120), 60);
/// ```
#[must_use]
pub fn sanitize_video_fps(fps: u8) -> u8 {
    match fps {
        0..=9 => TEXT_FOCUS_FPS,
        10..=22 => 15,
        23..=45 => 30,
        _ => 60,
    }
}

/// Human-friendly mode label hiding raw `5 FPS` behind `"Sharp Text"`.
#[must_use]
pub fn video_mode_display_label(fps: u8) -> String {
    if fps <= TEXT_FOCUS_FPS {
        "Sharp Text".to_string()
    } else {
        format!("{fps} FPS")
    }
}

/// Maximum allowed JSON payload size for a control message (64 KiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;
/// Maximum allowed encoded payload size for a single video frame (8 MiB).
pub const MAX_VIDEO_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Maximum allowed encoded payload size for a single audio packet (4 KiB).
pub const MAX_AUDIO_PACKET_BYTES: usize = 4 * 1024;

/// Media-kind discriminant byte identifying video frames.
pub const MEDIA_KIND_VIDEO: u8 = 1;
/// Media-kind discriminant byte identifying audio packets.
pub const MEDIA_KIND_AUDIO: u8 = 2;

/// Video header flag indicating an independently decodable keyframe (IDR or full 4:4:4 frame).
pub const VIDEO_FLAG_KEYFRAME: u8 = 0x01;
/// Video header flag indicating an Annex-B H.264 payload.
pub const VIDEO_FLAG_H264: u8 = 0x02;
/// Video header flag indicating a 64×64 dirty-tile 4:4:4 payload.
pub const VIDEO_FLAG_TILE_444: u8 = 0x04;
/// Audio header flag indicating an Opus payload (48 kHz 20 ms frames).
pub const AUDIO_FLAG_OPUS: u8 = 0x01;
/// Audio header flag identifying room-wide microphone voice chat (independent of screen sharing).
pub const AUDIO_FLAG_VOICE: u8 = 0x02;
/// Audio header flag indicating a single-channel (mono) 48 kHz Opus payload.
pub const AUDIO_FLAG_MONO: u8 = 0x04;

/// Fixed 36-byte header for QUIC video frame unidirectional streams:
/// `[kind(1), flags(1), reserved(2), frame_seq(4), timestamp_us(8), width(2), height(2), sender_uuid(16)]`.
pub const VIDEO_HEADER_LEN: usize = 36;

/// Fixed 28-byte header for QUIC audio packets (datagram or fallback unidirectional stream):
/// `[kind(1), flags(1), reserved(2), audio_seq(4), timestamp_ms(4), sender_uuid(16)]`.
pub const AUDIO_HEADER_LEN: usize = 28;

/// Errors returned while encoding or decoding wire protocol frames.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    /// Input buffer is shorter than the fixed header length required by the frame type.
    #[error("Control frame too short: expected at least {expected} bytes, got {actual}")]
    FrameTooShort {
        /// Minimum required byte length.
        expected: usize,
        /// Actual buffer length provided.
        actual: usize,
    },
    /// Payload exceeds the protocol maximum allowed for this frame kind.
    #[error("Payload exceeds maximum allowed size ({actual} > {max})")]
    PayloadTooLarge {
        /// Actual payload byte length.
        actual: usize,
        /// Configured upper bound in bytes.
        max: usize,
    },
    /// Leading media-kind discriminant byte does not match the expected packet type.
    #[error("Unexpected media kind byte: expected {expected}, got {actual}")]
    UnexpectedMediaKind {
        /// Expected `MEDIA_KIND_*` discriminant.
        expected: u8,
        /// Actual leading byte read from the buffer.
        actual: u8,
    },
    /// JSON serialization or deserialization failed for a control message.
    #[error("Control message serialization error: {0}")]
    Serialization(String),
}

/// Selected screen-capture source for a local broadcast.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum CaptureTarget {
    /// Full physical monitor capture.
    Monitor {
        /// OS-provided monitor identifier.
        id: u32,
        /// Display name shown to the user.
        name: String,
    },
    /// Single application window capture.
    Window {
        /// OS-provided window handle/identifier.
        id: u32,
        /// Window title at capture selection time.
        title: String,
        /// Owning process ID used for process-isolated audio capture.
        pid: u32,
    },
    /// Linux Wayland screen/window chosen via the XDG Desktop Portal `ScreenCast` dialog.
    PortalWayland,
}

/// Desired output resolution ceiling for an outgoing video broadcast.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum TargetResolution {
    /// Scale down to fit within 1280×720.
    R720p,
    /// Scale down to fit within 1920×1080.
    #[default]
    R1080p,
    /// Scale down to fit within 2560×1440.
    R1440p,
    /// Preserve the captured source's native resolution (rounded to even dimensions).
    Native,
}

impl TargetResolution {
    /// Returns the short display label for this preset.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::R720p => "720p",
            Self::R1080p => "1080p",
            Self::R1440p => "1440p",
            Self::Native => "Native",
        }
    }

    /// Computes aspect-ratio-preserving even `(width, height)` for a given source size.
    ///
    /// When `clamp_1080p_for_sw` is `true` (software `OpenH264` fallback ceiling), `Native` and
    /// `R1440p` are bounded within `1920×1080`; hardware encoders keep `Native` unclamped.
    ///
    /// # Examples
    ///
    /// ```
    /// use shared_protocol::TargetResolution;
    ///
    /// assert_eq!(TargetResolution::R1440p.compute_dimensions(3840, 2160, false), (2560, 1440));
    /// assert_eq!(TargetResolution::Native.compute_dimensions(2560, 1440, true), (1920, 1080));
    /// ```
    #[must_use]
    pub fn compute_dimensions(
        self,
        src_width: u32,
        src_height: u32,
        clamp_1080p_for_sw: bool,
    ) -> (u32, u32) {
        let src_w = src_width.max(2);
        let src_h = src_height.max(2);

        let (max_w, max_h) = match self {
            Self::R720p => (1280u32, 720u32),
            Self::R1080p => (1920u32, 1080u32),
            Self::R1440p => {
                if clamp_1080p_for_sw {
                    (1920u32, 1080u32)
                } else {
                    (2560u32, 1440u32)
                }
            }
            Self::Native => {
                if clamp_1080p_for_sw && (src_w > 1920 || src_h > 1080) {
                    (1920u32, 1080u32)
                } else {
                    return ((src_w & !1).max(2), (src_h & !1).max(2));
                }
            }
        };

        if src_w <= max_w && src_h <= max_h {
            return ((src_w & !1).max(2), (src_h & !1).max(2));
        }

        let ratio_w = f64::from(max_w) / f64::from(src_w);
        let ratio_h = f64::from(max_h) / f64::from(src_h);
        let scale = ratio_w.min(ratio_h);

        let out_w = ((f64::from(src_w) * scale).round() as u32 & !1).max(2);
        let out_h = ((f64::from(src_h) * scale).round() as u32 & !1).max(2);
        (out_w, out_h)
    }

    /// Returns all supported presets in ascending quality order.
    #[must_use]
    pub fn ordered_presets() -> [Self; 4] {
        [Self::R720p, Self::R1080p, Self::R1440p, Self::Native]
    }

    /// Returns `true` if `(src_width, src_height)` meets or sufficiently represents this preset
    /// (allowing taskbar/titlebar chrome on maximized windows and avoiding heavy downscaling of
    /// `>720p` windows).
    #[must_use]
    pub fn is_supported_by_source(self, src_width: u32, src_height: u32) -> bool {
        let src_long = src_width.max(src_height);
        let src_short = src_width.min(src_height);
        match self {
            Self::R720p => src_long >= 1200 && src_short >= 680,
            Self::R1080p => src_long > 1366 && src_short > 768,
            Self::R1440p => src_long >= 2240 && src_short >= 1260,
            Self::Native => true,
        }
    }

    /// Returns all resolution presets supported by `(src_width, src_height)` in ascending order,
    /// always including [`TargetResolution::Native`].
    #[must_use]
    pub fn supported_for_source(src_width: u32, src_height: u32) -> Vec<Self> {
        Self::ordered_presets()
            .into_iter()
            .filter(|res| res.is_supported_by_source(src_width, src_height))
            .collect()
    }

    /// Clamps `self` so it never selects a preset larger than `(src_width, src_height)`.
    #[must_use]
    pub fn clamp_to_source(self, src_width: u32, src_height: u32) -> Self {
        if self.is_supported_by_source(src_width, src_height) {
            return self;
        }
        let descending = [Self::R1440p, Self::R1080p, Self::R720p];
        let start = match self {
            Self::R720p => 2,
            Self::R1080p => 1,
            Self::R1440p | Self::Native => 0,
        };
        descending[start..]
            .iter()
            .copied()
            .find(|res| res.is_supported_by_source(src_width, src_height))
            .unwrap_or(Self::Native)
    }

    /// Resolves `Native` (or any captured dimensions) to the matching bitrate-table bucket
    /// (`R720p`, `R1080p`, or `R1440p`).
    #[must_use]
    pub fn effective_bitrate_tier(self, src_width: u32, src_height: u32) -> Self {
        let clamped = self.clamp_to_source(src_width, src_height);
        if !matches!(clamped, Self::Native) {
            return clamped;
        }
        let src_long = src_width.max(src_height);
        let src_short = src_width.min(src_height);
        if src_long <= 1280 && src_short <= 720 {
            Self::R720p
        } else if src_long <= 1920 && src_short <= 1080 {
            Self::R1080p
        } else {
            Self::R1440p
        }
    }
}

/// Cause currently constraining a broadcast's adaptive bitrate or frame rate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum ThrottleReason {
    /// Running unthrottled within the configured VBR envelope.
    #[default]
    None,
    /// Broadcaster uplink congestion detected via QUIC path telemetry.
    Network,
    /// Downstream viewer congestion aggregated by the SFU.
    Viewer,
    /// Local capture/encode CPU pressure.
    Cpu,
}

impl ThrottleReason {
    /// Returns the short English diagnostic label for this throttle cause.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Normal",
            Self::Network => "Network",
            Self::Viewer => "Viewer",
            Self::Cpu => "CPU",
        }
    }
}

/// Target Variable Bitrate (VBR) envelope `[min_bps, max_bps]` for a `(resolution, fps)` cell.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct VbrBitrateRange {
    /// Minimum target bitrate in bits per second.
    pub min_bps: u32,
    /// Maximum target bitrate in bits per second.
    pub max_bps: u32,
}

impl VbrBitrateRange {
    /// Constructs a new VBR envelope from lower and upper bitrate bounds in bits per second.
    #[must_use]
    pub const fn new(min_bps: u32, max_bps: u32) -> Self {
        Self { min_bps, max_bps }
    }

    /// Initial bitrate positioned between cell midpoint and ceiling (~67% of `[min_bps, max_bps]`).
    #[must_use]
    pub const fn initial_bps(self) -> u32 {
        self.min_bps + ((self.max_bps - self.min_bps) * 2) / 3
    }
}

/// Looks up the `[min, max]` VBR range for a resolution tier and FPS preset (`5`, `15`, `30`, `60`).
#[must_use]
pub fn vbr_bitrate_range(resolution: TargetResolution, fps: u8) -> VbrBitrateRange {
    let tier = match resolution {
        TargetResolution::R720p => TargetResolution::R720p,
        TargetResolution::R1080p | TargetResolution::Native => TargetResolution::R1080p,
        TargetResolution::R1440p => TargetResolution::R1440p,
    };
    match (tier, sanitize_video_fps(fps)) {
        (TargetResolution::R720p, 5) => VbrBitrateRange::new(600_000, 900_000),
        (TargetResolution::R720p, 15) => VbrBitrateRange::new(1_000_000, 1_500_000),
        (TargetResolution::R720p, 30) => VbrBitrateRange::new(1_500_000, 2_500_000),
        (TargetResolution::R720p, _) => VbrBitrateRange::new(2_500_000, 4_000_000),

        (TargetResolution::R1080p, 5) => VbrBitrateRange::new(1_000_000, 1_800_000),
        (TargetResolution::R1080p, 15) => VbrBitrateRange::new(1_800_000, 2_800_000),
        (TargetResolution::R1080p, 30) => VbrBitrateRange::new(2_800_000, 4_500_000),
        (TargetResolution::R1080p, _) => VbrBitrateRange::new(4_500_000, 7_000_000),

        (TargetResolution::R1440p, 5) => VbrBitrateRange::new(1_800_000, 3_000_000),
        (TargetResolution::R1440p, 15) => VbrBitrateRange::new(3_000_000, 4_800_000),
        (TargetResolution::R1440p, 30) => VbrBitrateRange::new(4_800_000, 7_500_000),
        _ => VbrBitrateRange::new(7_500_000, 12_000_000),
    }
}

/// Audio capture policy chosen by the broadcaster.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum AudioCaptureMode {
    /// Video-only broadcast with no audio capture.
    None,
    /// Capture the system default render/loopback audio mix.
    #[default]
    SystemGlobal,
    /// Isolate audio belonging to the target process tree.
    ApplicationOnly {
        /// Root process ID of the captured window.
        pid: u32,
    },
}

/// User-selected configuration for starting a local broadcast session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamConfig {
    /// Monitor, window, or Wayland portal target.
    pub target: CaptureTarget,
    /// Desired resolution ceiling.
    pub resolution: TargetResolution,
    /// Target frame rate (quantized via [`sanitize_video_fps`]).
    pub fps: u8,
    /// Audio capture mode.
    pub audio_mode: AudioCaptureMode,
}

impl StreamConfig {
    /// Returns [`Self::fps`] quantized to a supported preset (`5`, `15`, `30`, `60`).
    #[must_use]
    pub fn sanitized_fps(&self) -> u8 {
        sanitize_video_fps(self.fps)
    }
}

/// Active broadcast descriptor advertised to room participants.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StreamMetadata {
    /// Current encoded video width in pixels.
    pub width: u32,
    /// Current encoded video height in pixels.
    pub height: u32,
    /// Configured stream frame-rate preset.
    pub fps: u8,
    /// Whether the broadcast includes an Opus audio track.
    pub has_audio: bool,
    /// Human-readable encoder backend name (e.g. `"H.264"`, `"Tile444"`).
    pub codec_name: String,
}

/// Voice chat mute/deafen status advertised for a room participant.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct VoicePeerState {
    /// Participant has muted their own microphone (always `true` when [`Self::deafened`] is set).
    pub muted: bool,
    /// Participant has deafened themselves (hears neither voice nor stream audio).
    pub deafened: bool,
}

/// Participant metadata tracked inside a room.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PeerInfo {
    /// Unique session ID of this participant.
    pub peer_id: PeerId,
    /// Display nickname chosen by the participant.
    pub nickname: String,
    /// Metadata of the peer's active broadcast, if currently live.
    pub active_stream: Option<StreamMetadata>,
    /// Current microphone mute and deafen status in voice chat.
    #[serde(default)]
    pub voice: VoicePeerState,
}

/// Machine-readable error codes sent in [`ServerControl::Error`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ControlErrorCode {
    /// Client and server disagree on [`PROTOCOL_VERSION`].
    ProtocolMismatch,
    /// Missing or invalid `SFU_AUTH_TOKEN`.
    Unauthorized,
    /// Incorrect room password.
    InvalidPassword,
    /// Target room code does not exist.
    RoomNotFound,
    /// Operation required active room membership.
    NotInRoom,
    /// Malformed or out-of-order client request.
    BadRequest,
    /// Unexpected server-side error.
    Internal,
}

/// Control messages sent from a desktop client to the SFU server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", content = "payload")]
pub enum ClientControl {
    /// Initial authentication and protocol-version handshake.
    Hello {
        /// Client [`PROTOCOL_VERSION`].
        protocol_version: u16,
        /// Requested display nickname.
        nickname: String,
        /// Optional shared access token (`SFU_AUTH_TOKEN`).
        auth_token: Option<String>,
    },
    /// Creates a new room with an optional access password.
    CreateRoom {
        /// Optional plaintext room password (hashed server-side).
        password: Option<String>,
    },
    /// Joins an existing room by its short code.
    JoinRoom {
        /// Target room code.
        room_id: RoomId,
        /// Optional room password.
        password: Option<String>,
    },
    /// Leaves the currently joined room.
    LeaveRoom,
    /// Announces or updates the local peer's active broadcast metadata.
    StartBroadcast {
        /// Current stream dimensions, FPS, audio flag, and codec name.
        metadata: StreamMetadata,
    },
    /// Ends the local peer's active broadcast.
    StopBroadcast,
    /// Subscribes to or unsubscribes from a broadcaster's video and audio tracks.
    SetSubscription {
        /// Peer ID of the broadcaster.
        broadcaster_id: PeerId,
        /// Whether to forward video frames.
        video: bool,
        /// Whether to forward Opus audio packets.
        audio: bool,
    },
    /// Requests an immediate keyframe from a broadcaster.
    RequestKeyframe {
        /// Peer ID of the broadcaster.
        broadcaster_id: PeerId,
    },
    /// Reports local viewer decoder drops/errors for SFU congestion feedback.
    ViewerFeedback {
        /// Peer ID of the broadcaster being watched.
        broadcaster_id: PeerId,
        /// Number of frames dropped due to a full decoder queue since last report.
        queue_drops: u32,
        /// Number of decoder errors observed since last report.
        decode_errors: u32,
    },
    /// Updates the local participant's self-mute and self-deafen state for room voice chat.
    SetVoiceState {
        /// Whether the local microphone is muted.
        muted: bool,
        /// Whether incoming room voice and stream audio are deafened (implies `muted = true`).
        deafened: bool,
    },
    /// Locally mutes or unmutes another participant's voice track on the SFU to save bandwidth.
    SetVoicePeerMuted {
        /// Session ID of the remote speaker to mute or unmute.
        target_peer_id: PeerId,
        /// `true` to stop forwarding voice packets from `target_peer_id` to this client.
        muted: bool,
    },
    /// Application-level RTT probe echoed back via [`ServerControl::Pong`].
    Ping {
        /// Client Unix timestamp in milliseconds.
        client_time_ms: u64,
    },
}

/// Control messages sent from the SFU server to a desktop client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", content = "payload")]
pub enum ServerControl {
    /// Confirms successful [`ClientControl::Hello`] authentication.
    Welcome {
        /// Session [`PeerId`] assigned to this client.
        local_peer_id: PeerId,
    },
    /// Confirms room creation or join and supplies the current participant roster.
    RoomJoined {
        /// Short room code.
        room_id: RoomId,
        /// Local client's assigned [`PeerId`].
        local_peer_id: PeerId,
        /// Other participants already present in the room.
        peers: Vec<PeerInfo>,
    },
    /// Notifies existing room members that a new participant joined.
    PeerJoined {
        /// Metadata for the newly joined peer.
        peer: PeerInfo,
    },
    /// Notifies remaining room members that a participant left or disconnected.
    PeerLeft {
        /// Peer ID that departed.
        peer_id: PeerId,
    },
    /// Notifies room members that a peer started or updated a broadcast.
    PeerStreamStarted {
        /// Broadcaster's peer ID.
        peer_id: PeerId,
        /// Announced stream metadata.
        metadata: StreamMetadata,
    },
    /// Notifies room members that a peer stopped broadcasting.
    PeerStreamStopped {
        /// Broadcaster's peer ID.
        peer_id: PeerId,
    },
    /// Directs a broadcaster to emit an IDR/full keyframe at the next opportunity.
    ForceKeyframe,
    /// Aggregated downstream congestion hint sent to an active broadcaster.
    BitrateHint {
        /// Optional maximum bitrate cap in bits per second (`None` lifts throttling).
        target_max_bps: Option<u32>,
        /// Optional FPS ceiling requested when a majority of viewers sit at floor bitrate.
        min_fps_cap: Option<u8>,
        /// Classification of the congestion source.
        congestion_source: ThrottleReason,
    },
    /// Notifies room members that a peer's self-mute or self-deafen voice status changed.
    PeerVoiceStateUpdated {
        /// Participant whose voice status changed.
        peer_id: PeerId,
        /// Updated mute/deafen state.
        voice: VoicePeerState,
    },
    /// Echoes a [`ClientControl::Ping`] timestamp for RTT calculation.
    Pong {
        /// Original client timestamp in milliseconds.
        client_time_ms: u64,
    },
    /// Structured control-plane error returned to the client.
    Error {
        /// Machine-readable error category.
        code: ControlErrorCode,
        /// Human-readable diagnostic detail.
        message: String,
    },
}

/// Fixed binary header prepended to every video frame `UniStream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameHeader {
    /// Broadcaster's session [`PeerId`].
    pub sender_id: PeerId,
    /// Monotonic per-broadcast frame sequence number.
    pub frame_seq: u32,
    /// Capture timestamp in microseconds.
    pub timestamp_us: u64,
    /// Encoded frame width in pixels.
    pub width: u16,
    /// Encoded frame height in pixels.
    pub height: u16,
    /// Bitmask of `VIDEO_FLAG_*` constants.
    pub flags: u8,
}

impl VideoFrameHeader {
    /// Returns `true` if [`VIDEO_FLAG_KEYFRAME`] is set.
    #[must_use]
    pub fn is_keyframe(&self) -> bool {
        (self.flags & VIDEO_FLAG_KEYFRAME) != 0
    }

    /// Returns `true` if [`VIDEO_FLAG_TILE_444`] is set.
    #[must_use]
    pub fn is_tile_444(&self) -> bool {
        (self.flags & VIDEO_FLAG_TILE_444) != 0
    }

    /// Appends the 36-byte encoded header to `dst`.
    pub fn encode_into(&self, dst: &mut BytesMut) {
        dst.put_u8(MEDIA_KIND_VIDEO);
        dst.put_u8(self.flags);
        dst.put_u16_le(0);
        dst.put_u32_le(self.frame_seq);
        dst.put_u64_le(self.timestamp_us);
        dst.put_u16_le(self.width);
        dst.put_u16_le(self.height);
        dst.put_slice(self.sender_id.as_bytes());
    }

    /// Writes the 36-byte binary header directly into the first [`VIDEO_HEADER_LEN`] bytes of `dst`.
    ///
    /// # Errors
    /// Returns [`ProtocolError::FrameTooShort`] if `dst.len() < VIDEO_HEADER_LEN`.
    pub fn write_prefix(&self, dst: &mut [u8]) -> Result<(), ProtocolError> {
        if dst.len() < VIDEO_HEADER_LEN {
            return Err(ProtocolError::FrameTooShort {
                expected: VIDEO_HEADER_LEN,
                actual: dst.len(),
            });
        }
        dst[0] = MEDIA_KIND_VIDEO;
        dst[1] = self.flags;
        dst[2..4].copy_from_slice(&0u16.to_le_bytes());
        dst[4..8].copy_from_slice(&self.frame_seq.to_le_bytes());
        dst[8..16].copy_from_slice(&self.timestamp_us.to_le_bytes());
        dst[16..18].copy_from_slice(&self.width.to_le_bytes());
        dst[18..20].copy_from_slice(&self.height.to_le_bytes());
        dst[20..36].copy_from_slice(self.sender_id.as_bytes());
        Ok(())
    }

    /// Decodes a [`VideoFrameHeader`] and returns `(header, remaining_payload_slice)`.
    ///
    /// # Errors
    /// - Returns [`ProtocolError::FrameTooShort`] if `buf.len() < VIDEO_HEADER_LEN`.
    /// - Returns [`ProtocolError::UnexpectedMediaKind`] if `buf[0] != MEDIA_KIND_VIDEO`.
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        if buf.len() < VIDEO_HEADER_LEN {
            return Err(ProtocolError::FrameTooShort {
                expected: VIDEO_HEADER_LEN,
                actual: buf.len(),
            });
        }
        if buf[0] != MEDIA_KIND_VIDEO {
            return Err(ProtocolError::UnexpectedMediaKind {
                expected: MEDIA_KIND_VIDEO,
                actual: buf[0],
            });
        }
        let flags = buf[1];
        let frame_seq = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let timestamp_us = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ]);
        let width = u16::from_le_bytes([buf[16], buf[17]]);
        let height = u16::from_le_bytes([buf[18], buf[19]]);
        let mut uuid_bytes = [0u8; 16];
        uuid_bytes.copy_from_slice(&buf[20..36]);

        Ok((
            Self {
                sender_id: Uuid::from_bytes(uuid_bytes),
                frame_seq,
                timestamp_us,
                width,
                height,
                flags,
            },
            &buf[VIDEO_HEADER_LEN..],
        ))
    }
}

/// Encodes a [`VideoFrameHeader`] followed by its raw encoded video payload.
///
/// # Errors
/// Returns [`ProtocolError::PayloadTooLarge`] if `payload.len() > MAX_VIDEO_FRAME_BYTES`.
///
/// # Examples
///
/// ```
/// use shared_protocol::{
///     VIDEO_FLAG_H264, VIDEO_FLAG_KEYFRAME, VideoFrameHeader, encode_video_packet,
/// };
/// use uuid::Uuid;
///
/// let header = VideoFrameHeader {
///     sender_id: Uuid::nil(),
///     frame_seq: 1,
///     timestamp_us: 16_666,
///     width: 1920,
///     height: 1080,
///     flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_H264,
/// };
/// let packet = encode_video_packet(&header, b"nal")?;
/// let (decoded, payload) = VideoFrameHeader::decode(&packet)?;
/// assert_eq!(decoded, header);
/// assert_eq!(payload, b"nal");
/// # Ok::<(), shared_protocol::ProtocolError>(())
/// ```
pub fn encode_video_packet(
    header: &VideoFrameHeader,
    payload: &[u8],
) -> Result<Bytes, ProtocolError> {
    if payload.len() > MAX_VIDEO_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            actual: payload.len(),
            max: MAX_VIDEO_FRAME_BYTES,
        });
    }
    let mut buf = BytesMut::with_capacity(VIDEO_HEADER_LEN + payload.len());
    header.encode_into(&mut buf);
    buf.put_slice(payload);
    Ok(buf.freeze())
}

/// Fixed binary header prepended to every Opus audio packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    /// Broadcaster's session [`PeerId`].
    pub sender_id: PeerId,
    /// Monotonic per-broadcast 20 ms packet sequence number.
    pub audio_seq: u32,
    /// Relative capture timestamp in milliseconds.
    pub timestamp_ms: u32,
    /// Bitmask of `AUDIO_FLAG_*` constants.
    pub flags: u8,
}

impl AudioPacketHeader {
    /// Returns `true` if [`AUDIO_FLAG_VOICE`] is set (room microphone voice chat).
    #[must_use]
    pub fn is_voice(&self) -> bool {
        (self.flags & AUDIO_FLAG_VOICE) != 0
    }

    /// Returns `true` if [`AUDIO_FLAG_MONO`] is set.
    #[must_use]
    pub fn is_mono(&self) -> bool {
        (self.flags & AUDIO_FLAG_MONO) != 0
    }

    /// Appends the 28-byte encoded header to `dst`.
    pub fn encode_into(&self, dst: &mut BytesMut) {
        dst.put_u8(MEDIA_KIND_AUDIO);
        dst.put_u8(self.flags);
        dst.put_u16_le(0);
        dst.put_u32_le(self.audio_seq);
        dst.put_u32_le(self.timestamp_ms);
        dst.put_slice(self.sender_id.as_bytes());
    }

    /// Decodes an [`AudioPacketHeader`] and returns `(header, remaining_opus_payload)`.
    ///
    /// # Errors
    /// - Returns [`ProtocolError::FrameTooShort`] if `buf.len() < AUDIO_HEADER_LEN`.
    /// - Returns [`ProtocolError::UnexpectedMediaKind`] if `buf[0] != MEDIA_KIND_AUDIO`.
    pub fn decode(buf: &[u8]) -> Result<(Self, &[u8]), ProtocolError> {
        if buf.len() < AUDIO_HEADER_LEN {
            return Err(ProtocolError::FrameTooShort {
                expected: AUDIO_HEADER_LEN,
                actual: buf.len(),
            });
        }
        if buf[0] != MEDIA_KIND_AUDIO {
            return Err(ProtocolError::UnexpectedMediaKind {
                expected: MEDIA_KIND_AUDIO,
                actual: buf[0],
            });
        }
        let flags = buf[1];
        let audio_seq = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let timestamp_ms = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let mut uuid_bytes = [0u8; 16];
        uuid_bytes.copy_from_slice(&buf[12..28]);

        Ok((
            Self {
                sender_id: Uuid::from_bytes(uuid_bytes),
                audio_seq,
                timestamp_ms,
                flags,
            },
            &buf[AUDIO_HEADER_LEN..],
        ))
    }
}

/// Encodes an [`AudioPacketHeader`] followed by its encoded Opus payload.
///
/// # Errors
/// Returns [`ProtocolError::PayloadTooLarge`] if `opus_payload.len() > MAX_AUDIO_PACKET_BYTES`.
///
/// # Examples
///
/// ```
/// use shared_protocol::{AUDIO_FLAG_OPUS, AudioPacketHeader, encode_audio_packet};
/// use uuid::Uuid;
///
/// let header = AudioPacketHeader {
///     sender_id: Uuid::nil(),
///     audio_seq: 7,
///     timestamp_ms: 140,
///     flags: AUDIO_FLAG_OPUS,
/// };
/// let packet = encode_audio_packet(&header, b"opus")?;
/// let (decoded, payload) = AudioPacketHeader::decode(&packet)?;
/// assert_eq!(decoded, header);
/// assert_eq!(payload, b"opus");
/// # Ok::<(), shared_protocol::ProtocolError>(())
/// ```
pub fn encode_audio_packet(
    header: &AudioPacketHeader,
    opus_payload: &[u8],
) -> Result<Bytes, ProtocolError> {
    if opus_payload.len() > MAX_AUDIO_PACKET_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            actual: opus_payload.len(),
            max: MAX_AUDIO_PACKET_BYTES,
        });
    }
    let mut buf = BytesMut::with_capacity(AUDIO_HEADER_LEN + opus_payload.len());
    header.encode_into(&mut buf);
    buf.put_slice(opus_payload);
    Ok(buf.freeze())
}

/// Serializes a control message into a `u32`-LE length-prefixed JSON frame.
///
/// # Errors
/// - Returns [`ProtocolError::Serialization`] if JSON serialization fails.
/// - Returns [`ProtocolError::PayloadTooLarge`] if the serialized JSON exceeds
///   [`MAX_CONTROL_FRAME_BYTES`].
///
/// # Examples
///
/// ```
/// use shared_protocol::{ClientControl, decode_control_payload, encode_control_frame};
///
/// let msg = ClientControl::Ping { client_time_ms: 42 };
/// let framed = encode_control_frame(&msg)?;
/// let decoded: ClientControl = decode_control_payload(&framed[4..])?;
/// assert_eq!(decoded, msg);
/// # Ok::<(), shared_protocol::ProtocolError>(())
/// ```
pub fn encode_control_frame<T: Serialize>(msg: &T) -> Result<Bytes, ProtocolError> {
    let json = serde_json::to_vec(msg).map_err(|e| ProtocolError::Serialization(e.to_string()))?;
    if json.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            actual: json.len(),
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    let mut buf = BytesMut::with_capacity(4 + json.len());
    buf.put_u32_le(json.len() as u32);
    buf.put_slice(&json);
    Ok(buf.freeze())
}

/// Deserializes a control-plane JSON payload (without the 4-byte length prefix).
///
/// # Errors
/// - Returns [`ProtocolError::PayloadTooLarge`] if `payload.len() > MAX_CONTROL_FRAME_BYTES`.
/// - Returns [`ProtocolError::Serialization`] if JSON deserialization fails.
pub fn decode_control_payload<T: DeserializeOwned>(payload: &[u8]) -> Result<T, ProtocolError> {
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(ProtocolError::PayloadTooLarge {
            actual: payload.len(),
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    serde_json::from_slice(payload).map_err(|e| ProtocolError::Serialization(e.to_string()))
}

/// Computes the colon-separated uppercase SHA-256 fingerprint of a DER-encoded TLS certificate.
#[must_use]
pub fn format_cert_sha256_fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    let mut out = String::with_capacity(digest.len() * 3 - 1);
    for (i, byte) in digest.iter().enumerate() {
        if i > 0 {
            out.push(':');
        }
        let _ = write!(&mut out, "{byte:02X}");
    }
    out
}

/// Normalizes a SHA-256 fingerprint string by stripping separators and uppercasing hex digits.
#[must_use]
pub fn normalize_fingerprint(input: &str) -> String {
    input
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    mod control_framing {
        use super::*;

        #[test]
        fn roundtrips_all_client_control_variants() {
            let peer_id = Uuid::new_v4();
            let client_msgs = vec![
                ClientControl::Hello {
                    protocol_version: PROTOCOL_VERSION,
                    nickname: "Player1".to_string(),
                    auth_token: Some("secret".to_string()),
                },
                ClientControl::CreateRoom {
                    password: Some("1234".to_string()),
                },
                ClientControl::JoinRoom {
                    room_id: "ab12cd34".to_string(),
                    password: None,
                },
                ClientControl::StartBroadcast {
                    metadata: StreamMetadata {
                        width: 2560,
                        height: 1440,
                        fps: 60,
                        has_audio: true,
                        codec_name: "H.264".to_string(),
                    },
                },
                ClientControl::SetSubscription {
                    broadcaster_id: peer_id,
                    video: true,
                    audio: true,
                },
                ClientControl::ViewerFeedback {
                    broadcaster_id: peer_id,
                    queue_drops: 2,
                    decode_errors: 1,
                },
                ClientControl::Ping {
                    client_time_ms: 4242,
                },
            ];

            for msg in client_msgs {
                let framed = encode_control_frame(&msg).expect("encode ClientControl");
                let len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
                assert_eq!(
                    len,
                    framed.len() - 4,
                    "length prefix must match JSON length"
                );
                let decoded: ClientControl =
                    decode_control_payload(&framed[4..]).expect("decode ClientControl");
                assert_eq!(msg, decoded, "decoded ClientControl must equal original");
            }
        }

        #[test]
        fn roundtrips_server_control_variants() {
            let peer_id = Uuid::new_v4();
            let server_msgs = vec![
                ServerControl::RoomJoined {
                    room_id: "ab12cd34".to_string(),
                    local_peer_id: peer_id,
                    peers: vec![PeerInfo {
                        peer_id,
                        nickname: "Player1".to_string(),
                        active_stream: None,
                        voice: VoicePeerState::default(),
                    }],
                },
                ServerControl::PeerVoiceStateUpdated {
                    peer_id,
                    voice: VoicePeerState {
                        muted: true,
                        deafened: false,
                    },
                },
                ServerControl::BitrateHint {
                    target_max_bps: Some(1_200_000),
                    min_fps_cap: Some(30),
                    congestion_source: ThrottleReason::Viewer,
                },
                ServerControl::BitrateHint {
                    target_max_bps: None,
                    min_fps_cap: None,
                    congestion_source: ThrottleReason::None,
                },
            ];

            for server_msg in server_msgs {
                let framed = encode_control_frame(&server_msg).expect("encode ServerControl");
                let decoded: ServerControl =
                    decode_control_payload(&framed[4..]).expect("decode ServerControl");
                assert_eq!(
                    server_msg, decoded,
                    "decoded ServerControl must equal original"
                );
            }
        }

        #[test]
        fn rejects_control_payload_larger_than_limit() {
            let oversized = vec![b'a'; MAX_CONTROL_FRAME_BYTES + 1];
            let err = decode_control_payload::<ClientControl>(&oversized)
                .expect_err("oversized control payload must fail");
            assert_eq!(
                err,
                ProtocolError::PayloadTooLarge {
                    actual: MAX_CONTROL_FRAME_BYTES + 1,
                    max: MAX_CONTROL_FRAME_BYTES,
                }
            );
        }
    }

    mod vbr_and_fps {
        use super::*;

        #[test]
        fn maps_each_resolution_and_fps_cell_to_expected_vbr_bounds() {
            let cases = [
                (TargetResolution::R720p, 5, 600_000, 900_000),
                (TargetResolution::R720p, 15, 1_000_000, 1_500_000),
                (TargetResolution::R720p, 30, 1_500_000, 2_500_000),
                (TargetResolution::R720p, 60, 2_500_000, 4_000_000),
                (TargetResolution::R1080p, 5, 1_000_000, 1_800_000),
                (TargetResolution::R1080p, 15, 1_800_000, 2_800_000),
                (TargetResolution::R1080p, 30, 2_800_000, 4_500_000),
                (TargetResolution::R1080p, 60, 4_500_000, 7_000_000),
                (TargetResolution::R1440p, 5, 1_800_000, 3_000_000),
                (TargetResolution::R1440p, 15, 3_000_000, 4_800_000),
                (TargetResolution::R1440p, 30, 4_800_000, 7_500_000),
                (TargetResolution::R1440p, 60, 7_500_000, 12_000_000),
            ];

            for (res, fps, expected_min, expected_max) in cases {
                let range = vbr_bitrate_range(res, fps);
                assert_eq!(
                    range.min_bps, expected_min,
                    "min mismatch for {res:?}@{fps}"
                );
                assert_eq!(
                    range.max_bps, expected_max,
                    "max mismatch for {res:?}@{fps}"
                );
                let init = range.initial_bps();
                assert!(
                    init > range.min_bps && init < range.max_bps,
                    "initial {init} must sit strictly inside [{expected_min}, {expected_max}]"
                );
            }
        }

        #[test]
        fn quantizes_fps_and_formats_labels() {
            assert_eq!(sanitize_video_fps(5), TEXT_FOCUS_FPS);
            assert_eq!(sanitize_video_fps(15), 15);
            assert_eq!(sanitize_video_fps(30), 30);
            assert_eq!(sanitize_video_fps(60), 60);
            assert_eq!(video_mode_display_label(5), "Sharp Text");
            assert_eq!(video_mode_display_label(60), "60 FPS");
            assert_eq!(ThrottleReason::None.label(), "Normal");
            assert_eq!(ThrottleReason::Network.label(), "Network");
            assert_eq!(ThrottleReason::Viewer.label(), "Viewer");
            assert_eq!(ThrottleReason::Cpu.label(), "CPU");
        }
    }

    mod video_audio_packets {
        use super::*;

        fn sample_video_header() -> VideoFrameHeader {
            VideoFrameHeader {
                sender_id: Uuid::new_v4(),
                frame_seq: 99,
                timestamp_us: 123_456_789,
                width: 2560,
                height: 1440,
                flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_H264,
            }
        }

        #[test]
        fn roundtrips_h264_video_packet_and_matches_in_place_prefix() {
            let v_hdr = sample_video_header();
            let payload = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0xAA];
            let v_pkt = encode_video_packet(&v_hdr, &payload).expect("encode video packet");
            assert_eq!(v_pkt.len(), VIDEO_HEADER_LEN + payload.len());

            let (dec_hdr, dec_payload) = VideoFrameHeader::decode(&v_pkt).expect("decode video");
            assert_eq!(dec_hdr, v_hdr);
            assert!(dec_hdr.is_keyframe());
            assert!(!dec_hdr.is_tile_444());
            assert_eq!(dec_payload, payload.as_slice());

            let mut in_place = BytesMut::with_capacity(VIDEO_HEADER_LEN + payload.len());
            in_place.resize(VIDEO_HEADER_LEN, 0);
            in_place.extend_from_slice(&payload);
            v_hdr
                .write_prefix(&mut in_place[..VIDEO_HEADER_LEN])
                .expect("write_prefix");
            assert_eq!(
                in_place.freeze(),
                v_pkt,
                "in-place prefix must match encode_video_packet"
            );
        }

        #[test]
        fn sets_tile444_flag_on_video_header() {
            let t444_hdr = VideoFrameHeader {
                flags: VIDEO_FLAG_KEYFRAME | VIDEO_FLAG_TILE_444,
                ..sample_video_header()
            };
            let t444_pkt = encode_video_packet(&t444_hdr, b"T444").expect("encode t444 packet");
            let (dec_t444, dec_t444_pay) =
                VideoFrameHeader::decode(&t444_pkt).expect("decode t444");
            assert!(dec_t444.is_keyframe());
            assert!(dec_t444.is_tile_444());
            assert_eq!(dec_t444_pay, b"T444");
        }

        #[test]
        fn roundtrips_opus_audio_packet() {
            let a_hdr = AudioPacketHeader {
                sender_id: Uuid::new_v4(),
                audio_seq: 777,
                timestamp_ms: 42_000,
                flags: AUDIO_FLAG_OPUS,
            };
            let opus = vec![0xFC, 0x10, 0x20];
            let a_pkt = encode_audio_packet(&a_hdr, &opus).expect("encode audio packet");
            assert_eq!(a_pkt.len(), AUDIO_HEADER_LEN + opus.len());

            let (dec_a_hdr, dec_opus) = AudioPacketHeader::decode(&a_pkt).expect("decode audio");
            assert_eq!(dec_a_hdr, a_hdr);
            assert!(!dec_a_hdr.is_voice());
            assert!(!dec_a_hdr.is_mono());
            assert_eq!(dec_opus, opus.as_slice());
        }

        #[test]
        fn encodes_and_decodes_voice_audio_flags_and_voice_control_messages() {
            let sender_id = Uuid::new_v4();
            let voice_hdr = AudioPacketHeader {
                sender_id,
                audio_seq: 12,
                timestamp_ms: 240,
                flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
            };
            let packet =
                encode_audio_packet(&voice_hdr, b"voice-opus").expect("encode voice audio packet");
            let (decoded_hdr, payload) =
                AudioPacketHeader::decode(&packet).expect("decode voice audio packet");
            assert_eq!(decoded_hdr, voice_hdr);
            assert!(
                decoded_hdr.is_voice(),
                "AUDIO_FLAG_VOICE must decode as voice"
            );
            assert!(decoded_hdr.is_mono(), "AUDIO_FLAG_MONO must decode as mono");
            assert_eq!(payload, b"voice-opus");

            let voice_controls = [
                ClientControl::SetVoiceState {
                    muted: true,
                    deafened: true,
                },
                ClientControl::SetVoicePeerMuted {
                    target_peer_id: sender_id,
                    muted: true,
                },
            ];
            for msg in voice_controls {
                let framed = encode_control_frame(&msg).expect("encode voice ClientControl");
                let decoded: ClientControl =
                    decode_control_payload(&framed[4..]).expect("decode voice ClientControl");
                assert_eq!(
                    decoded, msg,
                    "voice ClientControl must round-trip losslessly"
                );
            }
        }

        #[test]
        fn rejects_short_and_wrong_kind_media_headers() {
            assert_eq!(
                VideoFrameHeader::decode(&[MEDIA_KIND_VIDEO; 4]),
                Err(ProtocolError::FrameTooShort {
                    expected: VIDEO_HEADER_LEN,
                    actual: 4,
                })
            );
            assert_eq!(
                AudioPacketHeader::decode(&[MEDIA_KIND_VIDEO; AUDIO_HEADER_LEN]),
                Err(ProtocolError::UnexpectedMediaKind {
                    expected: MEDIA_KIND_AUDIO,
                    actual: MEDIA_KIND_VIDEO,
                })
            );
        }
    }

    mod target_resolution {
        use super::*;

        #[test]
        fn computes_even_dimensions_for_1440p_and_native() {
            assert_eq!(
                TargetResolution::R1440p.compute_dimensions(3840, 2160, false),
                (2560, 1440)
            );
            assert_eq!(
                TargetResolution::Native.compute_dimensions(2559, 1439, false),
                (2558, 1438)
            );
            assert_eq!(
                TargetResolution::Native.compute_dimensions(2560, 1440, true),
                (1920, 1080)
            );
        }

        #[test]
        fn filters_supported_presets_for_standard_and_maximized_sources() {
            assert_eq!(
                TargetResolution::supported_for_source(2560, 1440),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::R1440p,
                    TargetResolution::Native,
                ]
            );
            assert_eq!(
                TargetResolution::supported_for_source(2560, 1392),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::R1440p,
                    TargetResolution::Native,
                ]
            );
            assert_eq!(
                TargetResolution::supported_for_source(1920, 1080),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::Native,
                ]
            );
            assert_eq!(
                TargetResolution::supported_for_source(1920, 1032),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::Native,
                ]
            );
            assert_eq!(
                TargetResolution::supported_for_source(1904, 1001),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::Native,
                ]
            );
            assert_eq!(
                TargetResolution::supported_for_source(1600, 900),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::Native,
                ]
            );
            assert_eq!(
                TargetResolution::supported_for_source(1366, 768),
                vec![TargetResolution::R720p, TargetResolution::Native]
            );
            assert_eq!(
                TargetResolution::supported_for_source(900, 600),
                vec![TargetResolution::Native]
            );
            assert_eq!(
                TargetResolution::supported_for_source(1080, 1920),
                vec![
                    TargetResolution::R720p,
                    TargetResolution::R1080p,
                    TargetResolution::Native,
                ]
            );
        }

        #[test]
        fn clamps_presets_and_resolves_bitrate_tiers() {
            assert_eq!(
                TargetResolution::R1440p.clamp_to_source(1920, 1080),
                TargetResolution::R1080p
            );
            assert_eq!(
                TargetResolution::R1080p.clamp_to_source(900, 600),
                TargetResolution::Native
            );
            assert_eq!(
                TargetResolution::Native.effective_bitrate_tier(900, 600),
                TargetResolution::R720p
            );
            assert_eq!(
                TargetResolution::Native.effective_bitrate_tier(1600, 900),
                TargetResolution::R1080p
            );
            assert_eq!(
                TargetResolution::Native.effective_bitrate_tier(1920, 1080),
                TargetResolution::R1080p
            );
            assert_eq!(
                TargetResolution::Native.effective_bitrate_tier(3840, 2160),
                TargetResolution::R1440p
            );
        }
    }

    mod fingerprint {
        use super::*;

        #[test]
        fn formats_colon_separated_sha256_and_normalizes_hex() {
            let fp = format_cert_sha256_fingerprint(b"test-cert-der");
            assert_eq!(fp.split(':').count(), 32, "SHA-256 must have 32 hex bytes");
            let norm = normalize_fingerprint(&fp.to_lowercase());
            assert_eq!(norm.len(), 64, "normalized SHA-256 must be 64 hex chars");
            assert!(!norm.contains(':'));
        }
    }
}
