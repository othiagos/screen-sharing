//! Concurrent room, peer, subscription, media forwarding, and viewer-congestion state for the SFU.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use dashmap::DashMap;
use parking_lot::{Mutex, RwLock};
use sha2::{Digest, Sha256};
use shared_protocol::{
    ControlErrorCode, MAX_ADAPTIVE_BITRATE_BPS, MIN_ADAPTIVE_BITRATE_BPS, PeerId, PeerInfo, RoomId,
    SFU_MINORITY_FLOOR_BPS, ServerControl, StreamMetadata, ThrottleReason, VoicePeerState,
};
use tokio::sync::mpsc;
use tracing::{info, warn};
use uuid::Uuid;

const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(1500);
const OUTLIER_KEYFRAME_COOLDOWN: Duration = Duration::from_millis(4000);
const VIDEO_QUEUE_CAPACITY: usize = 16;
const AUDIO_QUEUE_CAPACITY: usize = 256;
const UNCONSTRAINED_BPS: u32 = u32::MAX;
const VIEWER_DECREASE_COOLDOWN: Duration = Duration::from_millis(700);
const VIEWER_INCREASE_INTERVAL: Duration = Duration::from_millis(1500);
const VIEWER_STABLE_BEFORE_PROBE: Duration = Duration::from_millis(2000);
const HINT_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(1500);
const AUDIO_DROP_WARN_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub(crate) enum OutboundMedia {
    Video { packet: Bytes },
    Audio { packet: Bytes },
}

#[derive(Debug)]
pub(crate) struct ViewerCongestionState {
    pub(crate) suggested_bps: u32,
    pub(crate) last_decrease_at: Option<Instant>,
    pub(crate) last_increase_at: Option<Instant>,
    pub(crate) last_congested_at: Option<Instant>,
    pub(crate) clean_since: Option<Instant>,
}

impl Default for ViewerCongestionState {
    fn default() -> Self {
        Self {
            suggested_bps: UNCONSTRAINED_BPS,
            last_decrease_at: None,
            last_increase_at: None,
            last_congested_at: None,
            clean_since: None,
        }
    }
}

impl ViewerCongestionState {
    fn note_congestion(&mut self, stream_bps: u32, severe: bool, now: Instant) -> bool {
        self.last_congested_at = Some(now);
        self.clean_since = None;
        if let Some(prev) = self.last_decrease_at {
            let cooldown = if severe {
                Duration::from_millis(500)
            } else {
                VIEWER_DECREASE_COOLDOWN
            };
            if now.duration_since(prev) < cooldown {
                return false;
            }
        }
        let anchor = if self.suggested_bps == UNCONSTRAINED_BPS {
            let measured = if stream_bps > 0 {
                stream_bps
            } else {
                8_000_000
            };
            measured.clamp(MIN_ADAPTIVE_BITRATE_BPS, MAX_ADAPTIVE_BITRATE_BPS)
        } else {
            self.suggested_bps
        };
        let factor = if severe { 0.68 } else { 0.80 };
        let next = (f64::from(anchor) * factor).round() as u32;
        let clamped = next.max(MIN_ADAPTIVE_BITRATE_BPS);
        let changed = clamped != self.suggested_bps;
        self.suggested_bps = clamped;
        self.last_decrease_at = Some(now);
        changed
    }

    fn note_clean(&mut self, stream_bps: u32, now: Instant) -> bool {
        if self.suggested_bps == UNCONSTRAINED_BPS {
            return false;
        }
        if self
            .last_congested_at
            .is_some_and(|t| now.duration_since(t) < VIEWER_STABLE_BEFORE_PROBE)
        {
            self.clean_since = None;
            return false;
        }
        let clean_start = *self.clean_since.get_or_insert(now);
        if now.duration_since(clean_start) < VIEWER_STABLE_BEFORE_PROBE {
            return false;
        }
        if let Some(prev) = self.last_increase_at
            && now.duration_since(prev) < VIEWER_INCREASE_INTERVAL
        {
            return false;
        }
        let next = (f64::from(self.suggested_bps) * 1.15).round() as u32 + 150_000;
        let release_threshold = stream_bps.max(8_000_000).saturating_mul(5) / 4;
        self.last_increase_at = Some(now);
        if next >= release_threshold.min(20_000_000) {
            self.suggested_bps = UNCONSTRAINED_BPS;
            self.clean_since = None;
        } else {
            self.suggested_bps = next;
        }
        true
    }
}

#[derive(Debug)]
pub(crate) struct ViewerSubscription {
    pub(crate) video: bool,
    pub(crate) audio: bool,
    pub(crate) awaiting_keyframe: AtomicBool,
    pub(crate) congestion: Mutex<ViewerCongestionState>,
}

impl ViewerSubscription {
    pub(crate) fn new(video: bool, audio: bool) -> Self {
        Self {
            video,
            audio,
            awaiting_keyframe: AtomicBool::new(video),
            congestion: Mutex::new(ViewerCongestionState::default()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SentHintState {
    target_max_bps: Option<u32>,
    min_fps_cap: Option<u8>,
    congestion_source: ThrottleReason,
    sent_at: Instant,
}

#[derive(Debug, Default)]
struct BitrateMeter {
    window_start: Option<Instant>,
    window_bytes: u64,
    last_bps: u32,
}

impl BitrateMeter {
    fn record(&mut self, bytes: usize, now: Instant) -> u32 {
        let start = *self.window_start.get_or_insert(now);
        self.window_bytes += bytes as u64;
        let elapsed = now.duration_since(start);
        if elapsed >= Duration::from_secs(1) {
            let bits = (self.window_bytes as f64) * 8.0 / elapsed.as_secs_f64();
            self.last_bps = bits.round() as u32;
            self.window_bytes = 0;
            self.window_start = Some(now);
        }
        self.last_bps
    }

    fn reset(&mut self) {
        self.window_start = None;
        self.window_bytes = 0;
        self.last_bps = 0;
    }
}

pub(crate) struct ConnectedPeer {
    pub(crate) peer_id: PeerId,
    pub(crate) nickname: RwLock<String>,
    pub(crate) control_tx: mpsc::UnboundedSender<ServerControl>,
    pub(crate) video_tx: mpsc::Sender<OutboundMedia>,
    pub(crate) audio_tx: mpsc::Sender<OutboundMedia>,
    pub(crate) active_stream: RwLock<Option<StreamMetadata>>,
    pub(crate) voice_state: RwLock<VoicePeerState>,
    pub(crate) slow_outbound_flag: AtomicBool,
    measured_video_bps: AtomicU32,
    rate_meter: Mutex<BitrateMeter>,
    last_keyframe_req: Mutex<Option<Instant>>,
    severe_majority_since: Mutex<Option<Instant>>,
    last_sent_hint: Mutex<Option<SentHintState>>,
    last_audio_drop_warn: Mutex<Option<Instant>>,
    suppressed_audio_drops: AtomicU64,
}

impl ConnectedPeer {
    pub(crate) fn new(
        peer_id: PeerId,
        nickname: String,
        control_tx: mpsc::UnboundedSender<ServerControl>,
    ) -> (
        Self,
        mpsc::Receiver<OutboundMedia>,
        mpsc::Receiver<OutboundMedia>,
    ) {
        let (video_tx, video_rx) = mpsc::channel(VIDEO_QUEUE_CAPACITY);
        let (audio_tx, audio_rx) = mpsc::channel(AUDIO_QUEUE_CAPACITY);
        let peer = Self {
            peer_id,
            nickname: RwLock::new(nickname),
            control_tx,
            video_tx,
            audio_tx,
            active_stream: RwLock::new(None),
            voice_state: RwLock::new(VoicePeerState::default()),
            slow_outbound_flag: AtomicBool::new(false),
            measured_video_bps: AtomicU32::new(0),
            rate_meter: Mutex::new(BitrateMeter::default()),
            last_keyframe_req: Mutex::new(None),
            severe_majority_since: Mutex::new(None),
            last_sent_hint: Mutex::new(None),
            last_audio_drop_warn: Mutex::new(None),
            suppressed_audio_drops: AtomicU64::new(0),
        };
        (peer, video_rx, audio_rx)
    }

    pub(crate) fn to_peer_info(&self) -> PeerInfo {
        PeerInfo {
            peer_id: self.peer_id,
            nickname: self.nickname.read().clone(),
            active_stream: self.active_stream.read().clone(),
            voice: *self.voice_state.read(),
        }
    }

    pub(crate) fn send_control(&self, msg: ServerControl) {
        let _ = self.control_tx.send(msg);
    }

    pub(crate) fn try_request_keyframe(&self) {
        self.try_request_keyframe_with_cooldown(KEYFRAME_COOLDOWN);
    }

    pub(crate) fn try_request_keyframe_with_cooldown(&self, cooldown: Duration) {
        let mut guard = self.last_keyframe_req.lock();
        let now = Instant::now();
        if let Some(prev) = *guard
            && now.duration_since(prev) < cooldown
        {
            return;
        }
        *guard = Some(now);
        drop(guard);
        self.send_control(ServerControl::ForceKeyframe);
    }

    pub(crate) fn record_inbound_video_bytes(&self, bytes: usize, now: Instant) -> u32 {
        let bps = self.rate_meter.lock().record(bytes, now);
        if bps > 0 {
            self.measured_video_bps.store(bps, Ordering::Relaxed);
        }
        self.measured_video_bps.load(Ordering::Relaxed)
    }

    pub(crate) fn reset_broadcast_telemetry(&self) {
        self.measured_video_bps.store(0, Ordering::Relaxed);
        self.rate_meter.lock().reset();
        *self.severe_majority_since.lock() = None;
        *self.last_sent_hint.lock() = None;
    }
}

pub(crate) struct RoomState {
    pub(crate) room_id: RoomId,
    password_hash: Option<[u8; 32]>,
    pub(crate) peers: DashMap<PeerId, Arc<ConnectedPeer>>,
    /// Maps `broadcaster_id` -> Map of `viewer_id` -> `ViewerSubscription`.
    pub(crate) subscriptions: DashMap<PeerId, DashMap<PeerId, ViewerSubscription>>,
    /// Pairs of `(listener_id, speaker_id)` where the listener locally muted the speaker's voice.
    pub(crate) voice_mutes: DashMap<(PeerId, PeerId), ()>,
}

impl RoomState {
    fn new(room_id: RoomId, password: Option<&str>) -> Self {
        let password_hash = password
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| hash_room_password(&room_id, p));
        Self {
            room_id,
            password_hash,
            peers: DashMap::new(),
            subscriptions: DashMap::new(),
            voice_mutes: DashMap::new(),
        }
    }

    fn verify_password(&self, candidate: Option<&str>) -> bool {
        let Some(expected) = self.password_hash else {
            return true;
        };
        let provided = candidate.unwrap_or("").trim();
        if provided.is_empty() {
            return false;
        }
        let actual = hash_room_password(&self.room_id, provided);
        constant_time_eq(&expected, &actual)
    }
}

/// Shared runtime registry of authenticated peers, active rooms, and selective media forwarding.
pub struct SfuState {
    auth_token: Option<String>,
    peers: DashMap<PeerId, Arc<ConnectedPeer>>,
    rooms: DashMap<RoomId, Arc<RoomState>>,
    peer_rooms: DashMap<PeerId, RoomId>,
}

impl SfuState {
    /// Creates an empty [`SfuState`] with an optional shared access token (`SFU_AUTH_TOKEN`).
    #[must_use]
    pub fn new(auth_token: Option<String>) -> Arc<Self> {
        let normalized = auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Arc::new(Self {
            auth_token: normalized,
            peers: DashMap::new(),
            rooms: DashMap::new(),
            peer_rooms: DashMap::new(),
        })
    }

    /// Validates a client's supplied `auth_token` in constant time when server auth is enabled.
    #[must_use]
    pub fn verify_auth_token(&self, candidate: Option<&str>) -> bool {
        let Some(expected) = &self.auth_token else {
            return true;
        };
        let provided = candidate.unwrap_or("").trim();
        constant_time_eq(expected.as_bytes(), provided.as_bytes())
    }

    pub(crate) fn register_peer(&self, peer: Arc<ConnectedPeer>) {
        self.peers.insert(peer.peer_id, peer);
    }

    /// Returns the number of currently active rooms.
    #[must_use]
    pub fn active_room_count(&self) -> usize {
        self.rooms.len()
    }

    /// Returns the number of currently connected peers.
    #[must_use]
    pub fn active_peer_count(&self) -> usize {
        self.peers.len()
    }

    pub(crate) fn create_room(
        &self,
        peer_id: PeerId,
        password: Option<&str>,
    ) -> Result<RoomId, (ControlErrorCode, String)> {
        self.leave_current_room(peer_id);

        let peer = self
            .peers
            .get(&peer_id)
            .map(|p| Arc::clone(p.value()))
            .ok_or_else(|| {
                (
                    ControlErrorCode::Internal,
                    "Peer session not registered".to_string(),
                )
            })?;

        let room_id = generate_short_room_id();
        let room = Arc::new(RoomState::new(room_id.clone(), password));
        room.peers.insert(peer_id, Arc::clone(&peer));

        self.rooms.insert(room_id.clone(), room);
        self.peer_rooms.insert(peer_id, room_id.clone());

        peer.send_control(ServerControl::RoomJoined {
            room_id: room_id.clone(),
            local_peer_id: peer_id,
            peers: Vec::new(),
        });

        Ok(room_id)
    }

    pub(crate) fn join_room(
        &self,
        room_id: &str,
        peer_id: PeerId,
        password: Option<&str>,
    ) -> Result<(), (ControlErrorCode, String)> {
        let trimmed_id = room_id.trim();
        if trimmed_id.is_empty() {
            return Err((
                ControlErrorCode::BadRequest,
                "Room ID cannot be empty".to_string(),
            ));
        }

        let room = self
            .rooms
            .get(trimmed_id)
            .map(|r| Arc::clone(r.value()))
            .ok_or_else(|| {
                (
                    ControlErrorCode::RoomNotFound,
                    format!("Room '{trimmed_id}' not found"),
                )
            })?;

        if !room.verify_password(password) {
            return Err((
                ControlErrorCode::InvalidPassword,
                "Invalid room password".to_string(),
            ));
        }

        self.leave_current_room(peer_id);

        let peer = self
            .peers
            .get(&peer_id)
            .map(|p| Arc::clone(p.value()))
            .ok_or_else(|| {
                (
                    ControlErrorCode::Internal,
                    "Peer session not registered".to_string(),
                )
            })?;

        let existing_peers: Vec<PeerInfo> = room
            .peers
            .iter()
            .filter(|entry| *entry.key() != peer_id)
            .map(|entry| entry.value().to_peer_info())
            .collect();

        let new_peer_info = peer.to_peer_info();
        for existing in &room.peers {
            if *existing.key() != peer_id {
                existing.value().send_control(ServerControl::PeerJoined {
                    peer: new_peer_info.clone(),
                });
            }
        }

        room.peers.insert(peer_id, Arc::clone(&peer));
        self.peer_rooms.insert(peer_id, trimmed_id.to_string());

        peer.send_control(ServerControl::RoomJoined {
            room_id: trimmed_id.to_string(),
            local_peer_id: peer_id,
            peers: existing_peers,
        });

        Ok(())
    }

    pub(crate) fn leave_current_room(&self, peer_id: PeerId) {
        let Some((_, room_id)) = self.peer_rooms.remove(&peer_id) else {
            return;
        };

        if let Some(peer) = self.peers.get(&peer_id) {
            *peer.active_stream.write() = None;
            *peer.voice_state.write() = VoicePeerState::default();
            peer.reset_broadcast_telemetry();
        }

        let Some(room) = self.rooms.get(&room_id).map(|r| Arc::clone(r.value())) else {
            return;
        };

        room.peers.remove(&peer_id);
        room.subscriptions.remove(&peer_id);
        room.voice_mutes
            .retain(|(listener, speaker), ()| *listener != peer_id && *speaker != peer_id);
        let mut affected_broadcasters = Vec::new();
        for mut sub_map in room.subscriptions.iter_mut() {
            if sub_map.value_mut().remove(&peer_id).is_some() {
                affected_broadcasters.push(*sub_map.key());
            }
        }
        let now = Instant::now();
        for broadcaster_id in affected_broadcasters {
            Self::recompute_broadcaster_hint(&room, broadcaster_id, now);
        }

        for other in &room.peers {
            other
                .value()
                .send_control(ServerControl::PeerLeft { peer_id });
        }

        if room.peers.is_empty() {
            self.rooms.remove_if(&room_id, |_, r| r.peers.is_empty());
        }
    }

    pub(crate) fn remove_peer(&self, peer_id: PeerId) {
        self.leave_current_room(peer_id);
        self.peers.remove(&peer_id);
    }

    pub(crate) fn set_broadcast(&self, peer_id: PeerId, metadata: Option<StreamMetadata>) {
        let Some(room) = self.room_for_peer(peer_id) else {
            return;
        };

        if let Some(peer) = room.peers.get(&peer_id) {
            peer.active_stream.write().clone_from(&metadata);
            peer.reset_broadcast_telemetry();
        }

        if let Some(meta) = metadata {
            for entry in &room.peers {
                if *entry.key() != peer_id {
                    entry
                        .value()
                        .send_control(ServerControl::PeerStreamStarted {
                            peer_id,
                            metadata: meta.clone(),
                        });
                }
            }
        } else {
            room.subscriptions.remove(&peer_id);
            for entry in &room.peers {
                if *entry.key() != peer_id {
                    entry
                        .value()
                        .send_control(ServerControl::PeerStreamStopped { peer_id });
                }
            }
        }
    }

    pub(crate) fn set_subscription(
        &self,
        viewer_id: PeerId,
        broadcaster_id: PeerId,
        video: bool,
        audio: bool,
    ) {
        if viewer_id == broadcaster_id {
            return;
        }
        let Some(room) = self.room_for_peer(viewer_id) else {
            return;
        };
        if !room.peers.contains_key(&broadcaster_id) {
            return;
        }

        if !video && !audio {
            if let Some(subs) = room.subscriptions.get(&broadcaster_id) {
                subs.remove(&viewer_id);
            }
            info!(
                %viewer_id,
                %broadcaster_id,
                video,
                audio,
                "Updated viewer subscription"
            );
            Self::recompute_broadcaster_hint(&room, broadcaster_id, Instant::now());
            return;
        }

        let subs = room.subscriptions.entry(broadcaster_id).or_default();
        subs.insert(viewer_id, ViewerSubscription::new(video, audio));
        drop(subs);

        info!(
            %viewer_id,
            %broadcaster_id,
            video,
            audio,
            "Updated viewer subscription"
        );

        if video {
            if let Some(broadcaster) = room.peers.get(&broadcaster_id) {
                broadcaster.try_request_keyframe();
            }
        } else {
            Self::recompute_broadcaster_hint(&room, broadcaster_id, Instant::now());
        }
    }

    pub(crate) fn request_keyframe(&self, requester_id: PeerId, broadcaster_id: PeerId) {
        let Some(room) = self.room_for_peer(requester_id) else {
            return;
        };
        if let Some(broadcaster) = room.peers.get(&broadcaster_id) {
            broadcaster.try_request_keyframe();
        }
    }

    pub(crate) fn report_viewer_feedback(
        &self,
        viewer_id: PeerId,
        broadcaster_id: PeerId,
        queue_drops: u32,
        decode_errors: u32,
    ) {
        if queue_drops == 0 && decode_errors <= 1 {
            return;
        }
        let Some(room) = self.room_for_peer(viewer_id) else {
            return;
        };
        let stream_bps = room
            .peers
            .get(&broadcaster_id)
            .map_or(0, |b| b.measured_video_bps.load(Ordering::Relaxed));
        let now = Instant::now();
        let severe = queue_drops > 0;
        let updated = room
            .subscriptions
            .get(&broadcaster_id)
            .and_then(|subs| {
                subs.get(&viewer_id).map(|sub| {
                    sub.video
                        && sub
                            .congestion
                            .lock()
                            .note_congestion(stream_bps, severe, now)
                })
            })
            .unwrap_or(false);
        if updated {
            Self::recompute_broadcaster_hint(&room, broadcaster_id, now);
        }
    }

    pub(crate) fn evaluate_viewer_link(
        &self,
        viewer_id: PeerId,
        path_congested: bool,
        path_severe: bool,
    ) {
        let Some(room) = self.room_for_peer(viewer_id) else {
            return;
        };
        let Some(viewer) = room.peers.get(&viewer_id).map(|p| Arc::clone(p.value())) else {
            return;
        };
        let queue_depth = VIDEO_QUEUE_CAPACITY.saturating_sub(viewer.video_tx.capacity());
        let slow_outbound = viewer.slow_outbound_flag.swap(false, Ordering::AcqRel);
        let congested = path_congested || slow_outbound || queue_depth >= 5;
        let severe = path_severe || slow_outbound || queue_depth >= 10;
        let now = Instant::now();

        let broadcaster_ids: Vec<PeerId> = room
            .subscriptions
            .iter()
            .filter_map(|entry| {
                let has_video = entry.value().get(&viewer_id).is_some_and(|s| s.video);
                has_video.then_some(*entry.key())
            })
            .collect();

        for broadcaster_id in broadcaster_ids {
            let stream_bps = room
                .peers
                .get(&broadcaster_id)
                .map_or(0, |b| b.measured_video_bps.load(Ordering::Relaxed));
            let mut changed = false;
            if let Some(subs) = room.subscriptions.get(&broadcaster_id)
                && let Some(sub) = subs.get(&viewer_id)
                && sub.video
            {
                let mut cg = sub.congestion.lock();
                changed = if congested {
                    cg.note_congestion(stream_bps, severe, now)
                } else {
                    cg.note_clean(stream_bps, now)
                };
            }
            if changed || Self::should_send_keepalive_hint(&room, broadcaster_id, now) {
                Self::recompute_broadcaster_hint(&room, broadcaster_id, now);
            }
        }
    }

    pub(crate) fn forward_video(&self, broadcaster_id: PeerId, is_keyframe: bool, packet: &Bytes) {
        let Some(room) = self.room_for_peer(broadcaster_id) else {
            return;
        };
        let now = Instant::now();
        let stream_bps = room
            .peers
            .get(&broadcaster_id)
            .map_or(0, |b| b.record_inbound_video_bytes(packet.len(), now));

        let Some(subs) = room.subscriptions.get(&broadcaster_id) else {
            return;
        };

        let mut total_video_viewers = 0usize;
        let mut full_drops = 0usize;
        let mut updated_congestion = false;

        for entry in subs.iter() {
            let viewer_id = *entry.key();
            let sub = entry.value();
            if !sub.video {
                continue;
            }
            total_video_viewers += 1;
            if !is_keyframe && sub.awaiting_keyframe.load(Ordering::Acquire) {
                continue;
            }
            let Some(viewer) = room.peers.get(&viewer_id) else {
                continue;
            };
            let msg = OutboundMedia::Video {
                packet: packet.clone(),
            };
            match viewer.video_tx.try_send(msg) {
                Ok(()) => {
                    if is_keyframe {
                        sub.awaiting_keyframe.store(false, Ordering::Release);
                    }
                    let queued_after =
                        VIDEO_QUEUE_CAPACITY.saturating_sub(viewer.video_tx.capacity());
                    if queued_after >= 5 {
                        updated_congestion |= sub.congestion.lock().note_congestion(
                            stream_bps,
                            queued_after >= 10,
                            now,
                        );
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    sub.awaiting_keyframe.store(true, Ordering::Release);
                    full_drops += 1;
                    updated_congestion |=
                        sub.congestion.lock().note_congestion(stream_bps, true, now);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        drop(subs);

        if full_drops > 0
            && let Some(broadcaster) = room.peers.get(&broadcaster_id)
        {
            let majority_dropping =
                total_video_viewers <= 1 || (full_drops * 2) > total_video_viewers;
            let cooldown = if majority_dropping {
                KEYFRAME_COOLDOWN
            } else {
                OUTLIER_KEYFRAME_COOLDOWN
            };
            broadcaster.try_request_keyframe_with_cooldown(cooldown);
        }

        if updated_congestion {
            Self::recompute_broadcaster_hint(&room, broadcaster_id, now);
        }
    }

    fn should_send_keepalive_hint(room: &RoomState, broadcaster_id: PeerId, now: Instant) -> bool {
        let Some(broadcaster) = room.peers.get(&broadcaster_id) else {
            return false;
        };
        let guard = broadcaster.last_sent_hint.lock();
        matches!(
            *guard,
            Some(prev) if prev.target_max_bps.is_some()
                && now.duration_since(prev.sent_at) >= HINT_KEEPALIVE_INTERVAL
        )
    }

    fn recompute_broadcaster_hint(room: &RoomState, broadcaster_id: PeerId, now: Instant) {
        let Some(broadcaster) = room
            .peers
            .get(&broadcaster_id)
            .map(|b| Arc::clone(b.value()))
        else {
            return;
        };

        let mut total_viewers = 0usize;
        let mut congested_viewers = 0usize;
        let mut min_viewer_bps = UNCONSTRAINED_BPS;
        let mut at_floor_viewers = 0usize;

        if let Some(subs) = room.subscriptions.get(&broadcaster_id) {
            for entry in subs.iter() {
                let sub = entry.value();
                if !sub.video {
                    continue;
                }
                total_viewers += 1;
                let cg = sub.congestion.lock();
                if cg.suggested_bps < UNCONSTRAINED_BPS {
                    congested_viewers += 1;
                    min_viewer_bps = min_viewer_bps.min(cg.suggested_bps);
                    if cg.suggested_bps <= 500_000 {
                        at_floor_viewers += 1;
                    }
                }
            }
        }

        let (target_max_bps, min_fps_cap, congestion_source) = if total_viewers == 0
            || congested_viewers == 0
        {
            *broadcaster.severe_majority_since.lock() = None;
            (None, None, ThrottleReason::None)
        } else {
            let majority_congested = total_viewers == 1 || (congested_viewers * 2) > total_viewers;
            if majority_congested {
                let extreme_floor = min_viewer_bps.max(MIN_ADAPTIVE_BITRATE_BPS);
                let majority_at_floor =
                    total_viewers == 1 || (at_floor_viewers * 2) > total_viewers;
                let fps_cap = if majority_at_floor {
                    let mut severe_since = broadcaster.severe_majority_since.lock();
                    let start = *severe_since.get_or_insert(now);
                    if now.duration_since(start) >= Duration::from_secs(2) {
                        Some(30)
                    } else {
                        None
                    }
                } else {
                    *broadcaster.severe_majority_since.lock() = None;
                    None
                };
                (Some(extreme_floor), fps_cap, ThrottleReason::Viewer)
            } else {
                *broadcaster.severe_majority_since.lock() = None;
                let safe_floor = min_viewer_bps.max(SFU_MINORITY_FLOOR_BPS);
                (Some(safe_floor), None, ThrottleReason::Viewer)
            }
        };

        let mut last_hint = broadcaster.last_sent_hint.lock();
        let should_send = match *last_hint {
            None => target_max_bps.is_some(),
            Some(prev) => {
                if prev.target_max_bps.is_some() != target_max_bps.is_some()
                    || prev.min_fps_cap != min_fps_cap
                {
                    true
                } else if let (Some(a), Some(b)) = (prev.target_max_bps, target_max_bps) {
                    let diff = (i64::from(a) - i64::from(b)).unsigned_abs();
                    diff * 10 >= u64::from(a.max(1))
                        || now.duration_since(prev.sent_at) >= HINT_KEEPALIVE_INTERVAL
                } else {
                    false
                }
            }
        };

        if should_send {
            *last_hint = Some(SentHintState {
                target_max_bps,
                min_fps_cap,
                congestion_source,
                sent_at: now,
            });
            drop(last_hint);
            broadcaster.send_control(ServerControl::BitrateHint {
                target_max_bps,
                min_fps_cap,
                congestion_source,
            });
        }
    }

    pub(crate) fn set_voice_state(&self, peer_id: PeerId, muted: bool, deafened: bool) {
        let voice = VoicePeerState {
            muted: muted || deafened,
            deafened,
        };
        if let Some(peer) = self.peers.get(&peer_id) {
            *peer.voice_state.write() = voice;
        }
        let Some(room) = self.room_for_peer(peer_id) else {
            return;
        };
        for entry in &room.peers {
            if *entry.key() != peer_id {
                entry
                    .value()
                    .send_control(ServerControl::PeerVoiceStateUpdated { peer_id, voice });
            }
        }
    }

    pub(crate) fn set_voice_peer_muted(
        &self,
        listener_id: PeerId,
        target_peer_id: PeerId,
        muted: bool,
    ) {
        if listener_id == target_peer_id {
            return;
        }
        let Some(room) = self.room_for_peer(listener_id) else {
            return;
        };
        if muted {
            room.voice_mutes.insert((listener_id, target_peer_id), ());
        } else {
            room.voice_mutes.remove(&(listener_id, target_peer_id));
        }
    }

    pub(crate) fn forward_audio(&self, broadcaster_id: PeerId, packet: &Bytes) {
        let Some(room) = self.room_for_peer(broadcaster_id) else {
            return;
        };
        let Some(subs) = room.subscriptions.get(&broadcaster_id) else {
            return;
        };

        for entry in subs.iter() {
            let viewer_id = *entry.key();
            let sub = entry.value();
            if !sub.audio {
                continue;
            }
            if let Some(viewer) = room.peers.get(&viewer_id) {
                Self::enqueue_audio_packet(broadcaster_id, viewer.value(), packet);
            }
        }
    }

    pub(crate) fn forward_voice_audio(&self, speaker_id: PeerId, packet: &Bytes) {
        let Some(room) = self.room_for_peer(speaker_id) else {
            return;
        };

        for entry in &room.peers {
            let listener_id = *entry.key();
            if listener_id == speaker_id {
                continue;
            }
            let listener = entry.value();
            if listener.voice_state.read().deafened {
                continue;
            }
            if room.voice_mutes.contains_key(&(listener_id, speaker_id)) {
                continue;
            }
            Self::enqueue_audio_packet(speaker_id, listener, packet);
        }
    }

    fn enqueue_audio_packet(sender_id: PeerId, recipient: &ConnectedPeer, packet: &Bytes) {
        match recipient.audio_tx.try_send(OutboundMedia::Audio {
            packet: packet.clone(),
        }) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                let mut guard = recipient.last_audio_drop_warn.lock();
                if guard.is_none_or(|prev| prev.elapsed() >= AUDIO_DROP_WARN_INTERVAL) {
                    *guard = Some(Instant::now());
                    let suppressed = recipient.suppressed_audio_drops.swap(0, Ordering::AcqRel);
                    drop(guard);
                    warn!(
                        %sender_id,
                        recipient_id = %recipient.peer_id,
                        suppressed,
                        "Dropped outbound audio packet: recipient audio_tx queue full"
                    );
                } else {
                    recipient
                        .suppressed_audio_drops
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                let mut guard = recipient.last_audio_drop_warn.lock();
                if guard.is_none_or(|prev| prev.elapsed() >= AUDIO_DROP_WARN_INTERVAL) {
                    *guard = Some(Instant::now());
                    drop(guard);
                    warn!(
                        %sender_id,
                        recipient_id = %recipient.peer_id,
                        "Dropped outbound audio packet: recipient audio_tx closed"
                    );
                }
            }
        }
    }

    fn room_for_peer(&self, peer_id: PeerId) -> Option<Arc<RoomState>> {
        let room_id = self.peer_rooms.get(&peer_id)?.value().clone();
        self.rooms.get(&room_id).map(|r| Arc::clone(r.value()))
    }
}

fn generate_short_room_id() -> RoomId {
    let raw = Uuid::new_v4().simple().to_string();
    raw[..8].to_string()
}

fn hash_room_password(room_id: &str, password: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(room_id.as_bytes());
    hasher.update(b":");
    hasher.update(password.as_bytes());
    hasher.finalize().into()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    mod congestion_aggregation {
        use super::*;

        struct ThreeViewerFixture {
            state: Arc<SfuState>,
            broadcaster_id: PeerId,
            viewers: [PeerId; 3],
            broadcaster_ctrl_rx: mpsc::UnboundedReceiver<ServerControl>,
        }

        impl ThreeViewerFixture {
            fn setup() -> Self {
                let state = SfuState::new(None);
                let broadcaster_id = Uuid::new_v4();
                let viewers = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];

                let (b_ctrl_tx, mut broadcaster_ctrl_rx) = mpsc::unbounded_channel();
                let (b_peer, _, _) = ConnectedPeer::new(broadcaster_id, "Host".into(), b_ctrl_tx);
                state.register_peer(Arc::new(b_peer));

                for (idx, viewer_id) in viewers.iter().copied().enumerate() {
                    let (peer, _, _) = ConnectedPeer::new(
                        viewer_id,
                        format!("V{}", idx + 1),
                        mpsc::unbounded_channel().0,
                    );
                    state.register_peer(Arc::new(peer));
                }

                let room_id = state
                    .create_room(broadcaster_id, None)
                    .expect("create room");
                for viewer_id in viewers {
                    state
                        .join_room(&room_id, viewer_id, None)
                        .expect("join viewer");
                    state.set_subscription(viewer_id, broadcaster_id, true, false);
                }
                while broadcaster_ctrl_rx.try_recv().is_ok() {}

                Self {
                    state,
                    broadcaster_id,
                    viewers,
                    broadcaster_ctrl_rx,
                }
            }

            fn drive_viewer_to_floor(&self, viewer_id: PeerId, start: Instant) {
                let room = self.state.room_for_peer(self.broadcaster_id).expect("room");
                let subs = room.subscriptions.get(&self.broadcaster_id).expect("subs");
                let sub = subs.get(&viewer_id).expect("viewer sub");
                let mut cg = sub.congestion.lock();
                for step in 0..10 {
                    cg.note_congestion(10_000_000, true, start + Duration::from_secs(step));
                }
                assert_eq!(cg.suggested_bps, MIN_ADAPTIVE_BITRATE_BPS);
            }

            fn drain_latest_hint(&mut self) -> Option<(Option<u32>, Option<u8>, ThrottleReason)> {
                let mut latest = None;
                while let Ok(msg) = self.broadcaster_ctrl_rx.try_recv() {
                    if let ServerControl::BitrateHint {
                        target_max_bps,
                        min_fps_cap,
                        congestion_source,
                    } = msg
                    {
                        latest = Some((target_max_bps, min_fps_cap, congestion_source));
                    }
                }
                latest
            }
        }

        #[test]
        fn protects_minority_floor_at_one_mbps_when_one_of_three_viewers_congests() {
            let mut fx = ThreeViewerFixture::setup();
            let base = Instant::now();
            fx.drive_viewer_to_floor(fx.viewers[0], base);

            let room = fx.state.room_for_peer(fx.broadcaster_id).expect("room");
            SfuState::recompute_broadcaster_hint(
                &room,
                fx.broadcaster_id,
                base + Duration::from_secs(10),
            );

            assert_eq!(
                fx.drain_latest_hint(),
                Some((Some(SFU_MINORITY_FLOOR_BPS), None, ThrottleReason::Viewer)),
                "single congested viewer out of three must not push broadcaster below 1 Mbps"
            );
        }

        #[test]
        fn applies_extreme_floor_and_30fps_cap_when_majority_stays_at_floor() {
            let mut fx = ThreeViewerFixture::setup();
            let base = Instant::now();
            fx.drive_viewer_to_floor(fx.viewers[0], base);
            fx.drive_viewer_to_floor(fx.viewers[1], base + Duration::from_secs(12));

            let room = fx.state.room_for_peer(fx.broadcaster_id).expect("room");
            SfuState::recompute_broadcaster_hint(
                &room,
                fx.broadcaster_id,
                base + Duration::from_secs(22),
            );
            SfuState::recompute_broadcaster_hint(
                &room,
                fx.broadcaster_id,
                base + Duration::from_secs(25),
            );
            SfuState::recompute_broadcaster_hint(
                &room,
                fx.broadcaster_id,
                base + Duration::from_secs(30),
            );

            assert_eq!(
                fx.drain_latest_hint(),
                Some((
                    Some(MIN_ADAPTIVE_BITRATE_BPS),
                    Some(30),
                    ThrottleReason::Viewer
                )),
                "majority at floor for >= 2s must engage 400 kbps floor and 30 FPS cap"
            );
        }

        #[test]
        fn lifts_throttling_immediately_when_congested_viewers_unsubscribe() {
            let mut fx = ThreeViewerFixture::setup();
            let base = Instant::now();
            fx.drive_viewer_to_floor(fx.viewers[0], base);
            let room = fx.state.room_for_peer(fx.broadcaster_id).expect("room");
            SfuState::recompute_broadcaster_hint(
                &room,
                fx.broadcaster_id,
                base + Duration::from_secs(10),
            );
            let _ = fx.drain_latest_hint();

            fx.state
                .set_subscription(fx.viewers[0], fx.broadcaster_id, false, false);

            assert_eq!(
                fx.drain_latest_hint(),
                Some((None, None, ThrottleReason::None)),
                "unsubscribing the only congested viewer must immediately clear BitrateHint"
            );
        }
    }
}
