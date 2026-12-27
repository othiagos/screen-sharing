//! Receive-side per-peer decode workers, `PeerVideoStore`, and local broadcast pipeline.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use gpui_kit::RenderImage;
use parking_lot::Mutex;
use shared_protocol::{
    AUDIO_FLAG_OPUS, AudioCaptureMode, AudioPacketHeader, CaptureTarget, MAX_VIDEO_FRAME_BYTES,
    PeerId, StreamConfig, StreamMetadata, ThrottleReason, VIDEO_FLAG_KEYFRAME, VIDEO_HEADER_LEN,
    VideoFrameHeader, sanitize_video_fps, vbr_bitrate_range,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::media::adaptive::{AdaptiveBitrateController, AdaptiveInputs};
use crate::media::audio_out::{AudioTrackKind, OpusAudioEncoder, PeerAudioMixer};
use crate::media::default_os_audio_capturer;
use crate::media::tile444::Tile444VideoDecoder;
use crate::media::traits::{
    AudioCapturer, MediaError, RawAudioFrame, RawVideoFrame, VideoCapturer,
};
use crate::media::video::{
    H264VideoDecoder, NativeVideoCapturer, create_best_video_encoder, rgba_to_bgra_in_place,
};
use crate::net::{MediaSink, SfuClient};

const DECODER_QUEUE_CAPACITY: usize = 4;

/// Converts a tightly-packed BGRA8 buffer into a cached GPUI `RenderImage` without copying pixels.
#[must_use]
pub fn bgra_to_render_image(width: u32, height: u32, bgra: Vec<u8>) -> Option<Arc<RenderImage>> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if bgra.len() != expected {
        return None;
    }
    let buf = image::ImageBuffer::<image::Rgba<u8>, Vec<u8>>::from_raw(width, height, bgra)?;
    let frame = image::Frame::new(buf);
    Some(Arc::new(RenderImage::new(smallvec::smallvec![frame])))
}

/// Decoded latest BGRA video frame ready for zero-copy GPUI `RenderImage` presentation.
#[derive(Clone)]
pub struct DecodedVideoFrame {
    /// Decoded frame width in pixels.
    pub width: u32,
    /// Decoded frame height in pixels.
    pub height: u32,
    /// Byte length of the underlying tightly-packed BGRA pixel buffer.
    pub bgra_len: usize,
    /// Pre-wrapped GPUI `RenderImage` ready for presentation.
    pub image: Option<Arc<RenderImage>>,
    /// Monotonically increasing frame counter used to detect updates.
    pub generation: u64,
    /// Source sequence number of the decoded frame.
    pub frame_id: u32,
    /// Estimated receive/decode frame rate in FPS.
    pub fps_estimate: u32,
}

/// Live broadcast telemetry rendered in the UI stats overlay.
#[derive(Debug, Clone, Default)]
pub struct BroadcastStats {
    /// Active encoder backend name (e.g. `OpenH264-CPU`, `Tiles-4:4:4`, `MF-H264-HW`).
    pub backend: String,
    /// Current encoded frame width in pixels.
    pub width: u32,
    /// Current encoded frame height in pixels.
    pub height: u32,
    /// Measured encoded frame rate over the last second.
    pub encoded_fps: u32,
    /// User-configured target frame rate.
    pub configured_fps: u32,
    /// Effective frame rate cap from adaptive control.
    pub effective_fps: u32,
    /// Current target average bitrate in kbps.
    pub target_bitrate_kbps: u32,
    /// Active tier maximum bitrate in kbps.
    pub max_bitrate_kbps: u32,
    /// Current active throttle reason.
    pub throttle_reason: ThrottleReason,
    /// Total number of frames dropped due to backpressure or congestion.
    pub dropped_frames: u64,
    /// Optional non-fatal capture or audio warning to surface in the UI.
    pub warning: Option<String>,
}

/// Thread-safe store holding the latest decoded BGRA frame per peer plus optional local preview.
pub struct PeerVideoStore {
    peers: DashMap<PeerId, Arc<Mutex<Option<DecodedVideoFrame>>>>,
    local_preview: Arc<Mutex<Option<DecodedVideoFrame>>>,
    next_generation: AtomicU64,
}

impl Default for PeerVideoStore {
    fn default() -> Self {
        Self {
            peers: DashMap::new(),
            local_preview: Arc::new(Mutex::new(None)),
            next_generation: AtomicU64::new(1),
        }
    }
}

impl PeerVideoStore {
    /// Creates an empty [`PeerVideoStore`].
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Stores the latest decoded BGRA frame for a remote `peer_id`.
    pub fn update_peer(
        &self,
        peer_id: PeerId,
        width: u32,
        height: u32,
        bgra: Vec<u8>,
        frame_id: u32,
        fps_estimate: u32,
    ) {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let bgra_len = bgra.len();
        let image = bgra_to_render_image(width, height, bgra);
        let slot = self
            .peers
            .entry(peer_id)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        *slot.lock() = Some(DecodedVideoFrame {
            width,
            height,
            bgra_len,
            image,
            generation,
            frame_id,
            fps_estimate,
        });
    }

    /// Stores the latest locally captured BGRA preview frame.
    pub fn update_local_preview(&self, width: u32, height: u32, bgra: Vec<u8>, fps: u32) {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let bgra_len = bgra.len();
        let image = bgra_to_render_image(width, height, bgra);
        *self.local_preview.lock() = Some(DecodedVideoFrame {
            width,
            height,
            bgra_len,
            image,
            generation,
            frame_id: generation as u32,
            fps_estimate: fps,
        });
    }

    /// Clears any cached local preview frame.
    pub fn clear_local_preview(&self) {
        *self.local_preview.lock() = None;
    }

    /// Removes the stored video slot for `peer_id`.
    pub fn remove_peer(&self, peer_id: PeerId) {
        self.peers.remove(&peer_id);
    }

    /// Clears all stored remote peer frames and the local preview frame.
    pub fn clear_all(&self) {
        self.peers.clear();
        self.clear_local_preview();
    }

    /// Returns a clone of the latest decoded frame for `peer_id`, if any.
    #[must_use]
    pub fn latest_peer_frame(&self, peer_id: PeerId) -> Option<DecodedVideoFrame> {
        self.peers.get(&peer_id).and_then(|s| s.lock().clone())
    }

    /// Returns the latest monotonic generation counter for `peer_id`, or `0` if absent.
    #[must_use]
    pub fn latest_peer_generation(&self, peer_id: PeerId) -> u64 {
        self.peers
            .get(&peer_id)
            .and_then(|s| s.lock().as_ref().map(|f| f.generation))
            .unwrap_or(0)
    }

    /// Returns a clone of the latest local preview frame, if any.
    #[must_use]
    pub fn latest_local_preview(&self) -> Option<DecodedVideoFrame> {
        self.local_preview.lock().clone()
    }

    /// Returns the latest monotonic generation counter for the local preview frame.
    #[must_use]
    pub fn latest_local_generation(&self) -> u64 {
        self.local_preview
            .lock()
            .as_ref()
            .map_or(0, |f| f.generation)
    }
}

type FrameNotifier = Arc<dyn Fn() + Send + Sync>;
type PeerFeedbackWindow = (u32, u32, Option<Instant>);

struct PeerDecoderHandle {
    tx: mpsc::Sender<(VideoFrameHeader, Bytes)>,
    cancel: CancellationToken,
}

/// Manages bounded per-peer H.264 decoder workers and routes Opus audio into [`PeerAudioMixer`].
pub struct PeerMediaReceiver {
    video_store: Arc<PeerVideoStore>,
    audio_mixer: PeerAudioMixer,
    decoders: Mutex<HashMap<PeerId, PeerDecoderHandle>>,
    ignored_stream_peers: Mutex<HashSet<PeerId>>,
    sfu_handle: Mutex<Option<SfuClient>>,
    on_frame_notify: Mutex<Option<FrameNotifier>>,
    feedback_state: Mutex<HashMap<PeerId, PeerFeedbackWindow>>,
}

impl PeerMediaReceiver {
    /// Creates a new [`PeerMediaReceiver`] writing decoded video to `video_store` and audio to `audio_mixer`.
    #[must_use]
    pub fn new(video_store: Arc<PeerVideoStore>, audio_mixer: PeerAudioMixer) -> Arc<Self> {
        Arc::new(Self {
            video_store,
            audio_mixer,
            decoders: Mutex::new(HashMap::new()),
            ignored_stream_peers: Mutex::new(HashSet::new()),
            sfu_handle: Mutex::new(None),
            on_frame_notify: Mutex::new(None),
            feedback_state: Mutex::new(HashMap::new()),
        })
    }

    /// Attaches or detaches the active [`SfuClient`] used for keyframe and congestion feedback.
    pub fn attach_sfu(&self, sfu: Option<SfuClient>) {
        *self.sfu_handle.lock() = sfu;
    }

    /// Registers a callback invoked whenever a new decoded video frame is stored.
    pub fn set_frame_notifier(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.on_frame_notify.lock() = Some(cb);
    }

    /// Clears any ignored stream marker and stale stream-audio track before subscribing to `peer_id`.
    pub fn begin_peer(&self, peer_id: PeerId) {
        self.ignored_stream_peers.lock().remove(&peer_id);
        self.audio_mixer
            .remove_peer_track(peer_id, AudioTrackKind::Stream);
    }

    /// Stops decoding screen video and stream audio for `peer_id` while keeping room voice chat alive.
    pub fn stop_peer(&self, peer_id: PeerId) {
        self.ignored_stream_peers.lock().insert(peer_id);
        if let Some(handle) = self.decoders.lock().remove(&peer_id) {
            handle.cancel.cancel();
        }
        self.video_store.remove_peer(peer_id);
        self.audio_mixer
            .remove_peer_track(peer_id, AudioTrackKind::Stream);
    }

    /// Stops video decoding and clears both stream and voice audio tracks when a peer leaves the room.
    pub fn remove_peer_completely(&self, peer_id: PeerId) {
        self.ignored_stream_peers.lock().remove(&peer_id);
        if let Some(handle) = self.decoders.lock().remove(&peer_id) {
            handle.cancel.cancel();
        }
        self.video_store.remove_peer(peer_id);
        self.audio_mixer.remove_peer(peer_id);
    }

    /// Stops all peer decoder workers and clears all video and audio buffers.
    pub fn stop_all(&self) {
        self.ignored_stream_peers.lock().clear();
        let mut guard = self.decoders.lock();
        for (_, handle) in guard.drain() {
            handle.cancel.cancel();
        }
        self.video_store.clear_all();
        self.audio_mixer.clear_all();
    }

    fn get_or_spawn_decoder(&self, peer_id: PeerId) -> mpsc::Sender<(VideoFrameHeader, Bytes)> {
        let mut guard = self.decoders.lock();
        if let Some(existing) = guard.get(&peer_id) {
            return existing.tx.clone();
        }

        let (tx, mut rx) = mpsc::channel::<(VideoFrameHeader, Bytes)>(DECODER_QUEUE_CAPACITY);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let store = Arc::clone(&self.video_store);
        let notifier = self.on_frame_notify.lock().clone();
        let sfu_for_kf = self.sfu_handle.lock().clone();

        std::thread::Builder::new()
            .name(format!("video-dec-{}", &peer_id.to_string()[..8]))
            .spawn(move || {
                let mut h264_decoder: Option<H264VideoDecoder> = None;
                let mut tile444_decoder: Option<Tile444VideoDecoder> = None;
                let mut fps_win_start = Instant::now();
                let mut fps_frames = 0u32;
                let mut current_fps = 0u32;
                let mut needs_keyframe = false;
                let mut last_decode_fb: Option<Instant> = None;
                let mut pending_batch: Vec<(VideoFrameHeader, Bytes)> =
                    Vec::with_capacity(DECODER_QUEUE_CAPACITY + 1);

                while !worker_cancel.is_cancelled() {
                    let Some(first) = rx.blocking_recv() else {
                        break;
                    };

                    pending_batch.clear();
                    pending_batch.push(first);
                    while let Ok(next) = rx.try_recv() {
                        pending_batch.push(next);
                    }

                    // If any newer keyframe arrived in the queue, jump straight to the latest keyframe.
                    let start_idx = pending_batch
                        .iter()
                        .rposition(|(h, _)| h.is_keyframe())
                        .unwrap_or(0);

                    let latest_is_tile444 =
                        pending_batch.last().is_some_and(|(h, _)| h.is_tile_444());

                    // For H.264 keep lowest-latency behavior (decode latest frame); for Tile444 apply
                    // sequential deltas after `start_idx` so no dirty tiles are skipped before keyframe.
                    let slice_start = if !latest_is_tile444 && !needs_keyframe {
                        pending_batch.len() - 1
                    } else {
                        start_idx
                    };

                    for (hdr, pay) in pending_batch.drain(slice_start..) {
                        let is_kf = hdr.is_keyframe();
                        if needs_keyframe && !is_kf {
                            continue;
                        }

                        let decode_res = if hdr.is_tile_444() {
                            tile444_decoder
                                .get_or_insert_with(Tile444VideoDecoder::new)
                                .decode_frame_bgra(&pay)
                        } else {
                            let dec = match h264_decoder.as_mut() {
                                Some(d) => d,
                                None => match H264VideoDecoder::new() {
                                    Ok(d) => h264_decoder.insert(d),
                                    Err(err) => {
                                        warn!(%peer_id, "Failed creating H264 decoder: {err}");
                                        return;
                                    }
                                },
                            };
                            dec.decode_annex_b_bgra(&pay)
                        };

                        match decode_res {
                            Ok(Some((w, h, bgra))) => {
                                needs_keyframe = false;
                                fps_frames += 1;
                                let elapsed = fps_win_start.elapsed();
                                if elapsed >= Duration::from_secs(1) {
                                    current_fps = ((f64::from(fps_frames) / elapsed.as_secs_f64())
                                        .round()
                                        as u32)
                                        .max(1);
                                    fps_frames = 0;
                                    fps_win_start = Instant::now();
                                }
                                store.update_peer(peer_id, w, h, bgra, hdr.frame_seq, current_fps);
                                if let Some(cb) = &notifier {
                                    cb();
                                }
                            }
                            Ok(None) => {
                                if hdr.is_tile_444() {
                                    needs_keyframe = false;
                                }
                            }
                            Err(err) => {
                                debug!(%peer_id, "Video decode error (requesting keyframe): {err}");
                                if !needs_keyframe {
                                    needs_keyframe = true;
                                    if let Some(sfu) = &sfu_for_kf {
                                        sfu.request_keyframe(peer_id);
                                    }
                                }
                                if last_decode_fb
                                    .is_none_or(|prev| prev.elapsed() >= Duration::from_millis(500))
                                {
                                    last_decode_fb = Some(Instant::now());
                                    if let Some(sfu) = &sfu_for_kf {
                                        sfu.send_viewer_feedback(peer_id, 0, 1);
                                    }
                                }
                            }
                        }
                    }
                }
            })
            .ok();

        guard.insert(
            peer_id,
            PeerDecoderHandle {
                tx: tx.clone(),
                cancel,
            },
        );
        tx
    }
}

impl PeerMediaReceiver {
    fn note_viewer_drop_or_error(
        &self,
        broadcaster_id: PeerId,
        queue_drop: bool,
        decode_err: bool,
    ) {
        let now = Instant::now();
        let mut to_send: Option<(u32, u32)> = None;
        {
            let mut guard = self.feedback_state.lock();
            let entry = guard.entry(broadcaster_id).or_insert_with(|| (0, 0, None));
            if queue_drop {
                entry.0 = entry.0.saturating_add(1);
            }
            if decode_err {
                entry.1 = entry.1.saturating_add(1);
            }
            if (entry.0 > 0 || entry.1 > 1)
                && entry
                    .2
                    .is_none_or(|prev| now.duration_since(prev) >= Duration::from_millis(500))
            {
                to_send = Some((entry.0, entry.1));
                entry.0 = 0;
                entry.1 = 0;
                entry.2 = Some(now);
            }
        }
        if let Some((q, d)) = to_send
            && let Some(sfu) = self.sfu_handle.lock().as_ref()
        {
            sfu.send_viewer_feedback(broadcaster_id, q, d);
        }
    }
}

impl MediaSink for PeerMediaReceiver {
    fn on_video_frame(&self, header: VideoFrameHeader, payload: Bytes) {
        if self.ignored_stream_peers.lock().contains(&header.sender_id) {
            return;
        }
        let sender = self.get_or_spawn_decoder(header.sender_id);
        if let Err(mpsc::error::TrySendError::Full(_)) = sender.try_send((header, payload)) {
            if let Some(sfu) = self.sfu_handle.lock().as_ref() {
                sfu.request_keyframe(header.sender_id);
            }
            self.note_viewer_drop_or_error(header.sender_id, true, false);
        }
    }

    fn on_audio_packet(&self, header: AudioPacketHeader, payload: Bytes) {
        if header.is_voice() {
            self.audio_mixer.push_opus_packet_for(
                header.sender_id,
                AudioTrackKind::Voice,
                header.audio_seq,
                &payload,
            );
            return;
        }
        if self.ignored_stream_peers.lock().contains(&header.sender_id) {
            return;
        }
        self.audio_mixer.push_opus_packet_for(
            header.sender_id,
            AudioTrackKind::Stream,
            header.audio_seq,
            &payload,
        );
    }
}

/// Manages active local screen & audio capture, encoding, adaptive bitrate, and SFU upload.
pub struct LocalBroadcastSession {
    cancel: CancellationToken,
    stats: Arc<Mutex<BroadcastStats>>,
    preview_enabled: Arc<AtomicBool>,
    stopped_manually: Arc<AtomicBool>,
    unexpected_stop_reason: Arc<Mutex<Option<String>>>,
}

impl LocalBroadcastSession {
    /// Starts a local screen and optional audio broadcast using platform-native capturers.
    ///
    /// # Errors
    /// Returns [`MediaError`] if encoder initialization, capture startup, or thread spawning fails.
    pub fn start(
        sfu: &SfuClient,
        config: &StreamConfig,
        video_store: &Arc<PeerVideoStore>,
        on_preview_notify: Option<FrameNotifier>,
    ) -> Result<Self, MediaError> {
        let video_cap: Arc<dyn VideoCapturer> = Arc::new(NativeVideoCapturer::new());
        let audio_cap = default_os_audio_capturer();
        Self::start_with_capturers(
            sfu,
            config,
            &video_cap,
            &audio_cap,
            video_store,
            on_preview_notify,
        )
    }

    /// Starts a local broadcast with explicitly injected video and audio capturers (used by tests).
    ///
    /// # Errors
    /// Returns [`MediaError`] if encoder initialization, capture startup, or thread spawning fails.
    pub fn start_with_capturers(
        sfu: &SfuClient,
        config: &StreamConfig,
        video_capturer: &Arc<dyn VideoCapturer>,
        audio_capturer: &Arc<dyn AudioCapturer>,
        video_store: &Arc<PeerVideoStore>,
        on_preview_notify: Option<FrameNotifier>,
    ) -> Result<Self, MediaError> {
        let cancel = CancellationToken::new();
        let preview_enabled = Arc::new(AtomicBool::new(false));
        let stopped_manually = Arc::new(AtomicBool::new(false));
        let unexpected_stop_reason = Arc::new(Mutex::new(None));
        let clamped_fps = sanitize_video_fps(config.fps);
        let initial_range = vbr_bitrate_range(config.resolution, clamped_fps);
        let initial_bitrate = initial_range.initial_bps();
        let initial_max_bitrate = initial_range.max_bps;
        let stats = Arc::new(Mutex::new(BroadcastStats {
            backend: "initializing".to_string(),
            width: 0,
            height: 0,
            encoded_fps: 0,
            configured_fps: u32::from(clamped_fps),
            effective_fps: u32::from(clamped_fps),
            target_bitrate_kbps: initial_bitrate / 1000,
            max_bitrate_kbps: initial_max_bitrate / 1000,
            throttle_reason: ThrottleReason::None,
            dropped_frames: 0,
            warning: None,
        }));

        let (video_tx, mut video_rx) = mpsc::channel::<RawVideoFrame>(3);
        let (audio_tx, mut audio_rx) = mpsc::channel::<RawAudioFrame>(16);
        let (warning_tx, mut warning_rx) = mpsc::unbounded_channel::<String>();

        let encoder = create_best_video_encoder(clamped_fps, initial_bitrate, initial_max_bitrate)?;
        let backend_name = encoder.backend_name().to_string();
        stats.lock().backend.clone_from(&backend_name);

        video_capturer.start_capture(
            config.target.clone(),
            config.resolution,
            clamped_fps,
            video_tx,
            cancel.clone(),
        )?;

        let has_audio = !matches!(config.audio_mode, AudioCaptureMode::None);
        if has_audio {
            audio_capturer.start_capture_with_warnings(
                config.audio_mode,
                audio_tx,
                Some(warning_tx),
                cancel.clone(),
            )?;
        }

        // Metadata announcement
        sfu.start_broadcast(StreamMetadata {
            width: 1920,
            height: 1080,
            fps: clamped_fps,
            has_audio,
            codec_name: backend_name,
        });

        let video_seq = Arc::new(AtomicU32::new(1));
        let audio_seq = Arc::new(AtomicU32::new(1));

        // Warning watcher
        {
            let cancel_w = cancel.clone();
            let stats_w = Arc::clone(&stats);
            tokio::spawn(async move {
                while !cancel_w.is_cancelled() {
                    tokio::select! {
                        () = cancel_w.cancelled() => break,
                        maybe = warning_rx.recv() => {
                            let Some(w) = maybe else { break };
                            stats_w.lock().warning = Some(w);
                        }
                    }
                }
            });
        }

        // Dedicated video encoding + adaptive control + QUIC UniStream dispatch thread
        {
            let cancel_v = cancel.clone();
            let sfu_v = sfu.clone();
            let seq_v = Arc::clone(&video_seq);
            let stats_v = Arc::clone(&stats);
            let store_v = Arc::clone(video_store);
            let preview_enabled_v = Arc::clone(&preview_enabled);
            let stopped_manually_v = Arc::clone(&stopped_manually);
            let unexpected_stop_v = Arc::clone(&unexpected_stop_reason);
            let stop_notice = match config.target {
                CaptureTarget::Window { .. } => {
                    rust_i18n::t!("warnings.window_closed").into_owned()
                }
                CaptureTarget::Monitor { .. } | CaptureTarget::PortalWayland => {
                    rust_i18n::t!("warnings.capture_ended").into_owned()
                }
            };
            let config_resolution = config.resolution;
            let announce_fps = clamped_fps;

            std::thread::Builder::new()
                .name("video-encode-worker".to_string())
                .spawn(move || {
                    let mut encoder = encoder;
                    let mut controller = AdaptiveBitrateController::new(
                        config_resolution,
                        announce_fps,
                        Instant::now(),
                    );
                    let mut last_dims = (0u32, 0u32);
                    let mut fps_win = Instant::now();
                    let mut frames_in_win = 0u32;
                    let mut last_stats_sync = Instant::now();
                    let mut last_encoded_at: Option<Instant> = None;
                    let mut last_preview_update: Option<Instant> = None;
                    let mut pending_external_kf = false;
                    let mut pending_gop_recovery = false;
                    let mut dropped_frames: u64 = 0;
                    let mut packet_buf = BytesMut::with_capacity(256 * 1024);

                    while !cancel_v.is_cancelled() {
                        let Some(mut frame) = video_rx.blocking_recv() else {
                            if !stopped_manually_v.load(Ordering::Acquire)
                                && !cancel_v.is_cancelled()
                            {
                                let mut slot = unexpected_stop_v.lock();
                                if slot.is_none() {
                                    *slot = Some(stop_notice.clone());
                                }
                                drop(slot);
                                cancel_v.cancel();
                                sfu_v.stop_broadcast();
                                info!(
                                    "Broadcast terminated automatically after capture stream ended"
                                );
                            }
                            break;
                        };
                        while let Ok(newer) = video_rx.try_recv() {
                            frame = newer;
                        }

                        if sfu_v.take_force_keyframe() {
                            pending_external_kf = true;
                        }

                        // Pre-encode FPS pacing when effective FPS was stepped down dynamically by network
                        let eff_fps = controller.effective_fps();
                        if eff_fps < announce_fps && !pending_external_kf && !pending_gop_recovery {
                            let target_interval =
                                Duration::from_micros(1_000_000 / u64::from(eff_fps.max(1)));
                            if last_encoded_at.is_some_and(|t| {
                                t.elapsed() + Duration::from_millis(2) < target_interval
                            }) {
                                continue;
                            }
                        }

                        if last_dims != (frame.width, frame.height) && frame.width >= 2 {
                            let is_first = last_dims == (0, 0);
                            last_dims = (frame.width, frame.height);
                            if is_first {
                                if controller.apply_source_resolution(
                                    config_resolution,
                                    frame.width,
                                    frame.height,
                                ) {
                                    let _ = encoder.set_bitrate(
                                        controller.current_bps(),
                                        controller.vbr_max_bps(),
                                    );
                                }
                                let mut st = stats_v.lock();
                                st.width = frame.width;
                                st.height = frame.height;
                                st.target_bitrate_kbps = controller.current_bps() / 1000;
                                st.max_bitrate_kbps = controller.max_bps() / 1000;
                            }
                            sfu_v.start_broadcast(StreamMetadata {
                                width: frame.width,
                                height: frame.height,
                                fps: announce_fps,
                                has_audio,
                                codec_name: encoder.backend_name().to_string(),
                            });
                        }

                        let telemetry_pre = sfu_v.path_telemetry();
                        if pending_gop_recovery {
                            // Wait until in-flight congestion subsides before encoding a clean IDR
                            if telemetry_pre.in_flight_video > 3 {
                                dropped_frames = dropped_frames.saturating_add(1);
                                let hint = sfu_v.sfu_bitrate_hint();
                                let decision = controller.step(
                                    AdaptiveInputs {
                                        telemetry: telemetry_pre,
                                        sfu_target_max_bps: hint.and_then(|h| h.target_max_bps),
                                        sfu_min_fps_cap: hint.and_then(|h| h.min_fps_cap),
                                        sfu_source: hint
                                            .map_or(ThrottleReason::None, |h| h.congestion_source),
                                        frame_sent: false,
                                    },
                                    Instant::now(),
                                );
                                if decision.bitrate_changed {
                                    let _ = encoder
                                        .set_bitrate(decision.target_bps, decision.vbr_max_bps);
                                }
                                if decision.fps_changed {
                                    let _ = encoder.set_target_fps(decision.effective_fps);
                                }
                                continue;
                            }
                            pending_external_kf = true;
                        }

                        if pending_external_kf {
                            encoder.request_keyframe();
                            pending_external_kf = false;
                        }

                        if packet_buf.capacity() < 128 * 1024 {
                            packet_buf = BytesMut::with_capacity(256 * 1024);
                        } else {
                            packet_buf.clear();
                        }
                        packet_buf.resize(VIDEO_HEADER_LEN, 0);

                        match encoder.encode_frame_into(&frame, &mut packet_buf) {
                            Ok(is_kf) if packet_buf.len() > VIDEO_HEADER_LEN => {
                                let payload_len = packet_buf.len() - VIDEO_HEADER_LEN;
                                if payload_len > MAX_VIDEO_FRAME_BYTES {
                                    warn!(
                                        payload_len,
                                        max = MAX_VIDEO_FRAME_BYTES,
                                        "Dropping oversized encoded H.264 frame"
                                    );
                                    dropped_frames = dropped_frames.saturating_add(1);
                                    pending_gop_recovery = true;
                                    continue;
                                }

                                last_encoded_at = Some(Instant::now());

                                let seq = seq_v.fetch_add(1, Ordering::Relaxed);
                                let flags = encoder.codec_flag()
                                    | if is_kf { VIDEO_FLAG_KEYFRAME } else { 0 };
                                let hdr = VideoFrameHeader {
                                    sender_id: sfu_v.local_peer_id(),
                                    frame_seq: seq,
                                    timestamp_us: frame.timestamp_us,
                                    width: frame.width as u16,
                                    height: frame.height as u16,
                                    flags,
                                };
                                if let Err(err) =
                                    hdr.write_prefix(&mut packet_buf[..VIDEO_HEADER_LEN])
                                {
                                    warn!("Failed writing video frame header prefix: {err}");
                                    continue;
                                }
                                let packet = packet_buf.split().freeze();

                                let frame_sent = if sfu_v.send_video_packet(packet, is_kf) {
                                    if pending_gop_recovery && is_kf {
                                        pending_gop_recovery = false;
                                    }
                                    true
                                } else {
                                    dropped_frames = dropped_frames.saturating_add(1);
                                    pending_gop_recovery = true;
                                    false
                                };

                                let telemetry_now = sfu_v.path_telemetry();
                                let hint = sfu_v.sfu_bitrate_hint();
                                let decision = controller.step(
                                    AdaptiveInputs {
                                        telemetry: telemetry_now,
                                        sfu_target_max_bps: hint.and_then(|h| h.target_max_bps),
                                        sfu_min_fps_cap: hint.and_then(|h| h.min_fps_cap),
                                        sfu_source: hint
                                            .map_or(ThrottleReason::None, |h| h.congestion_source),
                                        frame_sent,
                                    },
                                    Instant::now(),
                                );

                                if decision.bitrate_changed {
                                    let _ = encoder
                                        .set_bitrate(decision.target_bps, decision.vbr_max_bps);
                                }
                                if decision.fps_changed {
                                    let _ = encoder.set_target_fps(decision.effective_fps);
                                }

                                // Update local preview at ~15fps max only when broadcaster opted in
                                if preview_enabled_v.load(Ordering::Acquire)
                                    && last_preview_update.is_none_or(|prev| {
                                        prev.elapsed() >= Duration::from_millis(66)
                                    })
                                {
                                    last_preview_update = Some(Instant::now());
                                    let preview_bgra = if frame.is_bgra {
                                        frame.rgba.into_vec_or_clone()
                                    } else {
                                        let mut b = frame.rgba.into_vec_or_clone();
                                        rgba_to_bgra_in_place(&mut b);
                                        b
                                    };
                                    store_v.update_local_preview(
                                        frame.width,
                                        frame.height,
                                        preview_bgra,
                                        stats_v.lock().encoded_fps,
                                    );
                                    if let Some(cb) = &on_preview_notify {
                                        cb();
                                    }
                                }

                                frames_in_win += 1;
                                let elapsed = fps_win.elapsed();
                                if elapsed >= Duration::from_secs(1) {
                                    let fps_now =
                                        ((f64::from(frames_in_win) / elapsed.as_secs_f64()).round()
                                            as u32)
                                            .max(1);
                                    let mut st = stats_v.lock();
                                    st.width = frame.width;
                                    st.height = frame.height;
                                    st.encoded_fps = fps_now;
                                    st.configured_fps = u32::from(decision.configured_fps);
                                    st.effective_fps = u32::from(decision.effective_fps);
                                    st.target_bitrate_kbps = decision.target_bps / 1000;
                                    st.max_bitrate_kbps = decision.max_bps / 1000;
                                    st.throttle_reason = decision.reason;
                                    st.dropped_frames = dropped_frames;
                                    frames_in_win = 0;
                                    fps_win = Instant::now();
                                    last_stats_sync = Instant::now();
                                } else if last_stats_sync.elapsed() >= Duration::from_millis(250) {
                                    let mut st = stats_v.lock();
                                    st.width = frame.width;
                                    st.height = frame.height;
                                    st.configured_fps = u32::from(decision.configured_fps);
                                    st.effective_fps = u32::from(decision.effective_fps);
                                    st.target_bitrate_kbps = decision.target_bps / 1000;
                                    st.max_bitrate_kbps = decision.max_bps / 1000;
                                    st.throttle_reason = decision.reason;
                                    st.dropped_frames = dropped_frames;
                                    last_stats_sync = Instant::now();
                                }
                            }
                            Ok(_) => {}
                            Err(err) => warn!("Video frame encode error: {err}"),
                        }
                    }
                    store_v.clear_local_preview();
                    info!("Local video encode worker stopped");
                })
                .map_err(|e| {
                    MediaError::VideoCapture(format!("Failed spawning video encode worker: {e}"))
                })?;
        }

        // Opus audio encode + QUIC datagram sender task
        if has_audio {
            let cancel_a = cancel.clone();
            let sfu_a = sfu.clone();
            let seq_a = audio_seq;
            tokio::spawn(async move {
                let mut encoder = match OpusAudioEncoder::new() {
                    Ok(e) => e,
                    Err(err) => {
                        warn!("Opus encoder init failed: {err}");
                        return;
                    }
                };
                let mut ts_ms = 0u32;
                while !cancel_a.is_cancelled() {
                    tokio::select! {
                        () = cancel_a.cancelled() => break,
                        maybe = audio_rx.recv() => {
                            let Some(frame) = maybe else { break };
                            match encoder.encode_frame(&frame) {
                                Ok(opus_bytes) => {
                                    let seq = seq_a.fetch_add(1, Ordering::Relaxed);
                                    let hdr = AudioPacketHeader {
                                        sender_id: sfu_a.local_peer_id(),
                                        audio_seq: seq,
                                        timestamp_ms: ts_ms,
                                        flags: AUDIO_FLAG_OPUS,
                                    };
                                    ts_ms = ts_ms.wrapping_add(20);
                                    if sfu_a.send_audio_packet(&hdr, &opus_bytes).is_err() {
                                        break;
                                    }
                                }
                                Err(err) => debug!("Opus encode warning: {err}"),
                            }
                        }
                    }
                }
            });
        }

        Ok(Self {
            cancel,
            stats,
            preview_enabled,
            stopped_manually,
            unexpected_stop_reason,
        })
    }

    /// Toggles publishing locally captured frames into [`PeerVideoStore`] for self-preview.
    pub fn set_local_preview_enabled(&self, enabled: bool) {
        self.preview_enabled.store(enabled, Ordering::Release);
    }

    /// Returns a snapshot of current broadcast telemetry.
    #[must_use]
    pub fn stats_snapshot(&self) -> BroadcastStats {
        self.stats.lock().clone()
    }

    /// Returns the human-readable reason if capture ended unexpectedly.
    #[must_use]
    pub fn unexpected_stop_reason(&self) -> Option<String> {
        self.unexpected_stop_reason.lock().clone()
    }

    /// Cleanly cancels local capture/encoding workers and notifies the SFU to end the broadcast.
    pub fn stop(&self, sfu: &SfuClient) {
        self.stopped_manually.store(true, Ordering::Release);
        self.cancel.cancel();
        sfu.stop_broadcast();
    }
}

impl Drop for LocalBroadcastSession {
    fn drop(&mut self) {
        self.stopped_manually.store(true, Ordering::Release);
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::mock::MockAudioCapturer;

    mod receiver_lifecycle {
        use super::*;

        #[test]
        fn drops_in_flight_audio_after_stop_peer_until_begin_peer() {
            let cancel = CancellationToken::new();
            let video_store = PeerVideoStore::new();
            let audio_mixer = PeerAudioMixer::new_headless(cancel);
            let receiver = PeerMediaReceiver::new(video_store, audio_mixer.clone());
            let peer_id = PeerId::new_v4();

            let mut encoder = OpusAudioEncoder::new().expect("init Opus encoder");
            let mut phase = 0.0f32;
            let pkt1 = Bytes::from(
                encoder
                    .encode_frame(&MockAudioCapturer::generate_sine_frame(&mut phase, 440.0))
                    .expect("encode pkt1"),
            );
            let pkt2 = Bytes::from(
                encoder
                    .encode_frame(&MockAudioCapturer::generate_sine_frame(&mut phase, 440.0))
                    .expect("encode pkt2"),
            );

            let make_hdr = |seq: u32| AudioPacketHeader {
                sender_id: peer_id,
                audio_seq: seq,
                timestamp_ms: seq * 20,
                flags: AUDIO_FLAG_OPUS,
            };

            receiver.on_audio_packet(make_hdr(1), pkt1.clone());
            assert!(
                audio_mixer.peer_audio_stats(peer_id).is_some(),
                "initial audio packet should create a peer track"
            );

            // Stop watching -> in-flight audio packets must NOT resurrect the peer track.
            receiver.stop_peer(peer_id);
            receiver.on_audio_packet(make_hdr(2), pkt2);
            assert!(
                audio_mixer.peer_audio_stats(peer_id).is_none(),
                "in-flight packet after stop_peer must be ignored"
            );

            // Re-subscribing via begin_peer re-enables audio cleanly starting from seq=1.
            receiver.begin_peer(peer_id);
            receiver.on_audio_packet(make_hdr(1), pkt1);
            let stats = audio_mixer
                .peer_audio_stats(peer_id)
                .expect("track should recreate cleanly after begin_peer");
            assert_eq!(
                stats.3, 1,
                "first post-resubscribe packet must decode immediately"
            );
        }
    }
}
