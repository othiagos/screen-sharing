use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::TryInto;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use audiopus::{
    Application, Bitrate, Channels, MutSignals, SampleRate,
    coder::{Decoder as OpusDecoder, Encoder as OpusEncoder},
    packet::Packet as OpusPacket,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use parking_lot::Mutex;
use shared_protocol::PeerId;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::media::traits::{
    AudioDeviceInfo, MediaError, RawAudioFrame, filter_fallback_cpal_devices,
};

const FRAME_SAMPLES: usize = RawAudioFrame::TOTAL_SAMPLES_20MS;
const JITTER_TARGET_SAMPLES: usize = FRAME_SAMPLES * 2; // 40ms
const JITTER_MAX_SAMPLES: usize = FRAME_SAMPLES * 7; // 140ms soft-trim threshold
const JITTER_TRIM_TO_SAMPLES: usize = FRAME_SAMPLES * 3; // 60ms after trim
const MAX_PLC_FRAMES_PER_GAP: u32 = 4;
const MAX_REORDER_WINDOW: u32 = 32; // 640ms at 20ms/packet
const DECODE_WARN_INTERVAL: Duration = Duration::from_secs(5);
const OPEN_WARN_INTERVAL: Duration = Duration::from_secs(5);
const ACTIVE_PACKET_WINDOW: Duration = Duration::from_secs(1);
const VOICE_SPEAKING_RMS_THRESHOLD: f32 = 0.008;
const VOICE_SPEAKING_HANGOVER: Duration = Duration::from_millis(280);

/// Distinguishes screen-share stream audio from room-wide microphone voice chat tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioTrackKind {
    /// Audio accompanying a participant's screen broadcast.
    Stream,
    /// Room-wide microphone voice chat from a participant.
    Voice,
}

/// Opus audio encoder configured for 48kHz, Stereo, 20ms low-delay frames.
pub struct OpusAudioEncoder {
    encoder: OpusEncoder,
    out_buf: Vec<u8>,
}

impl OpusAudioEncoder {
    /// Initializes a 48 kHz stereo low-delay Opus encoder at 96 kbps.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if `libopus` encoder initialization fails.
    pub fn new() -> Result<Self, MediaError> {
        let mut encoder =
            OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::LowDelay)
                .map_err(|e| MediaError::Codec(format!("Opus encoder init failed: {e}")))?;
        let _ = encoder.set_bitrate(Bitrate::BitsPerSecond(96_000));
        Ok(Self {
            encoder,
            out_buf: vec![0u8; 4000],
        })
    }

    /// Encodes a 20 ms stereo 48 kHz `RawAudioFrame` (1,920 interleaved `f32` samples) into Opus.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if the sample length mismatches or Opus encoding fails.
    pub fn encode_frame(&mut self, frame: &RawAudioFrame) -> Result<Vec<u8>, MediaError> {
        if frame.samples.len() != FRAME_SAMPLES {
            return Err(MediaError::Codec(format!(
                "Opus 20ms stereo frame requires {FRAME_SAMPLES} f32 samples, got {}",
                frame.samples.len()
            )));
        }

        let len = self
            .encoder
            .encode_float(&frame.samples, &mut self.out_buf)
            .map_err(|e| MediaError::Codec(format!("Opus encode_float failed: {e}")))?;

        Ok(self.out_buf[..len].to_vec())
    }
}

/// Opus audio decoder configured for 48kHz, Stereo, 20ms frames with Packet Loss Concealment (PLC).
pub struct OpusAudioDecoder {
    decoder: OpusDecoder,
    pcm_out: Vec<f32>,
}

impl OpusAudioDecoder {
    /// Initializes a 48 kHz stereo Opus decoder.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if `libopus` decoder initialization fails.
    pub fn new() -> Result<Self, MediaError> {
        let decoder = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo)
            .map_err(|e| MediaError::Codec(format!("Opus decoder init failed: {e}")))?;
        Ok(Self {
            decoder,
            pcm_out: vec![0.0f32; FRAME_SAMPLES],
        })
    }

    /// Decodes an Opus packet into 48 kHz interleaved stereo `f32` PCM samples.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if `packet_bytes` is empty or Opus decoding fails.
    pub fn decode_packet(&mut self, packet_bytes: &[u8]) -> Result<Vec<f32>, MediaError> {
        if packet_bytes.is_empty() {
            return Err(MediaError::Codec("Empty Opus packet".to_string()));
        }

        let packet: OpusPacket<'_> = packet_bytes
            .try_into()
            .map_err(|e| MediaError::Codec(format!("Invalid Opus packet slice: {e}")))?;
        let signals: MutSignals<'_, f32> = (&mut self.pcm_out[..])
            .try_into()
            .map_err(|e| MediaError::Codec(format!("Invalid Opus output slice: {e}")))?;

        let decoded_samples_per_ch = self
            .decoder
            .decode_float(Some(packet), signals, false)
            .map_err(|e| MediaError::Codec(format!("Opus decode_float failed: {e}")))?;

        let total =
            (decoded_samples_per_ch * (RawAudioFrame::CHANNELS as usize)).min(self.pcm_out.len());
        Ok(self.pcm_out[..total].to_vec())
    }

    /// Generates 20 ms of Packet Loss Concealment (PLC) audio when a packet is dropped.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if Opus PLC generation fails.
    pub fn decode_plc(&mut self) -> Result<Vec<f32>, MediaError> {
        let signals: MutSignals<'_, f32> = (&mut self.pcm_out[..])
            .try_into()
            .map_err(|e| MediaError::Codec(format!("Invalid Opus output slice: {e}")))?;

        let decoded_samples_per_ch = self
            .decoder
            .decode_float(None, signals, false)
            .map_err(|e| MediaError::Codec(format!("Opus PLC decode_float failed: {e}")))?;

        let total =
            (decoded_samples_per_ch * (RawAudioFrame::CHANNELS as usize)).min(self.pcm_out.len());
        Ok(self.pcm_out[..total].to_vec())
    }
}

struct PeerAudioTrack {
    decoder: OpusAudioDecoder,
    buffer: VecDeque<f32>,
    primed: bool,
    last_seq: Option<u32>,
    volume: f32,
    muted: bool,
    plc_generated: u64,
    decoded_packets: u64,
    last_voice_activity: Option<Instant>,
    last_decode_warn: Option<Instant>,
    suppressed_decode_errors: u64,
}

impl PeerAudioTrack {
    fn new(volume: f32, muted: bool) -> Result<Self, MediaError> {
        Ok(Self {
            decoder: OpusAudioDecoder::new()?,
            buffer: VecDeque::with_capacity(JITTER_MAX_SAMPLES),
            primed: false,
            last_seq: None,
            volume: volume.clamp(0.0, 2.0),
            muted,
            plc_generated: 0,
            decoded_packets: 0,
            last_voice_activity: None,
            last_decode_warn: None,
            suppressed_decode_errors: 0,
        })
    }

    fn push_packet(&mut self, peer_id: PeerId, kind: AudioTrackKind, seq: u32, payload: &[u8]) {
        if let Some(prev) = self.last_seq {
            if seq == prev || prev.wrapping_sub(seq) < MAX_REORDER_WINDOW {
                // Late duplicate or reordered old packet within 640ms reorder window
                return;
            }
            let missed = seq.wrapping_sub(prev.wrapping_add(1));
            if missed > 0 && missed <= MAX_PLC_FRAMES_PER_GAP {
                for _ in 0..missed {
                    if let Ok(plc) = self.decoder.decode_plc() {
                        self.buffer.extend(plc);
                        self.plc_generated = self.plc_generated.wrapping_add(1);
                    }
                }
            } else if missed > MAX_PLC_FRAMES_PER_GAP {
                // Large discontinuity or broadcaster stream restart: reset pre-buffer cleanly
                debug!(
                    %peer_id,
                    ?kind,
                    prev,
                    seq,
                    missed,
                    "Audio sequence discontinuity; resetting jitter pre-buffer"
                );
                self.buffer.clear();
                self.primed = false;
            }
        }
        self.last_seq = Some(seq);

        match self.decoder.decode_packet(payload) {
            Ok(pcm) => {
                if kind == AudioTrackKind::Voice && !pcm.is_empty() {
                    let sum_sq: f32 = pcm.iter().map(|&s| s * s).sum();
                    let rms = (sum_sq / (pcm.len() as f32)).sqrt();
                    if rms >= VOICE_SPEAKING_RMS_THRESHOLD {
                        self.last_voice_activity = Some(Instant::now());
                    }
                }
                self.buffer.extend(pcm);
                self.decoded_packets = self.decoded_packets.wrapping_add(1);
            }
            Err(err) => {
                if self
                    .last_decode_warn
                    .is_none_or(|prev| prev.elapsed() >= DECODE_WARN_INTERVAL)
                {
                    let suppressed = self.suppressed_decode_errors;
                    self.suppressed_decode_errors = 0;
                    self.last_decode_warn = Some(Instant::now());
                    warn!(
                        %peer_id,
                        ?kind,
                        seq,
                        suppressed,
                        "Opus decode_packet failed: {err}"
                    );
                } else {
                    self.suppressed_decode_errors = self.suppressed_decode_errors.saturating_add(1);
                }
            }
        }

        // Soft-trim oldest samples if drift/jitter grows above 140ms
        if self.buffer.len() > JITTER_MAX_SAMPLES {
            let to_drop = self.buffer.len() - JITTER_TRIM_TO_SAMPLES;
            // Drop whole stereo sample pairs
            let aligned = to_drop & !1;
            let _ = self.buffer.drain(..aligned);
        }

        if !self.primed && self.buffer.len() >= JITTER_TARGET_SAMPLES {
            self.primed = true;
        }
    }
}

#[derive(Default)]
struct MixerState {
    tracks: HashMap<(PeerId, AudioTrackKind), PeerAudioTrack>,
    saved_prefs: HashMap<(PeerId, AudioTrackKind), (f32, bool)>,
}

/// Multi-peer dual-channel (`Stream` + `Voice`) jitter-buffer mixer and `cpal` output engine.
#[derive(Clone)]
pub struct PeerAudioMixer {
    state: Arc<Mutex<MixerState>>,
    started: Arc<AtomicBool>,
    deafened: Arc<AtomicBool>,
    preferred_output_device: Arc<Mutex<Option<String>>>,
    output_device_generation: Arc<AtomicU64>,
    created_at: Instant,
    last_packet_elapsed_ms: Arc<AtomicU64>,
    cancel: CancellationToken,
}

impl PeerAudioMixer {
    /// Creates an audio mixer that opens the OS output stream lazily on first incoming audio packet.
    #[must_use]
    pub fn new(cancel: CancellationToken) -> Self {
        Self {
            state: Arc::new(Mutex::new(MixerState::default())),
            started: Arc::new(AtomicBool::new(false)),
            deafened: Arc::new(AtomicBool::new(false)),
            preferred_output_device: Arc::new(Mutex::new(None)),
            output_device_generation: Arc::new(AtomicU64::new(0)),
            created_at: Instant::now(),
            last_packet_elapsed_ms: Arc::new(AtomicU64::new(0)),
            cancel,
        }
    }

    /// Lists available human-readable audio playback devices (`PipeWire` sinks on Linux with
    /// filtered ALSA fallback; WASAPI endpoints on Windows).
    #[must_use]
    pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
        #[cfg(target_os = "linux")]
        if let Ok(pw_devices) = crate::media::audio_lin::list_pipewire_audio_devices(false)
            && !pw_devices.is_empty()
        {
            return pw_devices;
        }

        #[cfg(target_os = "windows")]
        ensure_windows_cpal_com_mta_anchor();

        let host = cpal::default_host();
        let Ok(devices) = host.output_devices() else {
            return Vec::new();
        };
        let raw_names: Vec<String> = devices.filter_map(|dev| dev.name().ok()).collect();
        filter_fallback_cpal_devices(raw_names, cfg!(target_os = "linux"))
    }

    /// Selects a preferred output device by name (`None` follows the OS default output device)
    /// and signals the output supervisor to hot-swap immediately if changed.
    pub fn set_output_device(&self, device_name: Option<String>) {
        let normalized = device_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut guard = self.preferred_output_device.lock();
        if *guard != normalized {
            *guard = normalized;
            self.output_device_generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Returns the currently preferred output device name, or `None` for OS default.
    #[must_use]
    pub fn preferred_output_device(&self) -> Option<String> {
        self.preferred_output_device.lock().clone()
    }

    fn output_device_generation(&self) -> u64 {
        self.output_device_generation.load(Ordering::Acquire)
    }

    /// Globally silences all playback while continuing to drain active jitter buffers cleanly.
    pub fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Release);
    }

    /// Returns `true` when global deafen is currently active.
    #[must_use]
    pub fn is_deafened(&self) -> bool {
        self.deafened.load(Ordering::Acquire)
    }

    /// Sets per-peer stream-audio output gain (`0.0..=2.0`).
    pub fn set_peer_volume(&self, peer_id: PeerId, volume: f32) {
        self.set_peer_track_volume(peer_id, AudioTrackKind::Stream, volume);
    }

    /// Mutes or unmutes `peer_id`'s stream audio track.
    pub fn set_peer_muted(&self, peer_id: PeerId, muted: bool) {
        self.set_peer_track_muted(peer_id, AudioTrackKind::Stream, muted);
    }

    /// Sets per-peer output gain (`0.0..=2.0`) for the given [`AudioTrackKind`].
    pub fn set_peer_track_volume(&self, peer_id: PeerId, kind: AudioTrackKind, volume: f32) {
        let clamped = volume.clamp(0.0, 2.0);
        let key = (peer_id, kind);
        let mut st = self.state.lock();
        let prev_muted = st.saved_prefs.get(&key).is_some_and(|p| p.1);
        st.saved_prefs.insert(key, (clamped, prev_muted));
        if let Some(track) = st.tracks.get_mut(&key) {
            track.volume = clamped;
        }
    }

    /// Mutes or unmutes `peer_id`'s track for `kind` without disrupting jitter-buffer draining.
    pub fn set_peer_track_muted(&self, peer_id: PeerId, kind: AudioTrackKind, muted: bool) {
        let key = (peer_id, kind);
        let mut st = self.state.lock();
        let prev_vol = st.saved_prefs.get(&key).map_or(1.0, |p| p.0);
        st.saved_prefs.insert(key, (prev_vol, muted));
        if let Some(track) = st.tracks.get_mut(&key) {
            track.muted = muted;
        }
    }

    /// Removes only the specified [`AudioTrackKind`] jitter buffer for `peer_id`.
    pub fn remove_peer_track(&self, peer_id: PeerId, kind: AudioTrackKind) {
        self.state.lock().tracks.remove(&(peer_id, kind));
    }

    /// Removes both stream and voice jitter buffers for `peer_id`.
    pub fn remove_peer(&self, peer_id: PeerId) {
        let mut st = self.state.lock();
        st.tracks.remove(&(peer_id, AudioTrackKind::Stream));
        st.tracks.remove(&(peer_id, AudioTrackKind::Voice));
    }

    /// Clears all active peer audio tracks from the mixer.
    pub fn clear_all(&self) {
        self.state.lock().tracks.clear();
    }

    /// Pushes an incoming screen-share Opus packet into `peer_id`'s [`AudioTrackKind::Stream`]
    /// jitter buffer.
    pub fn push_opus_packet(&self, peer_id: PeerId, seq: u32, payload: &[u8]) {
        self.push_opus_packet_for(peer_id, AudioTrackKind::Stream, seq, payload);
    }

    /// Pushes an incoming encoded Opus packet into `peer_id`'s jitter buffer for `kind`.
    pub fn push_opus_packet_for(
        &self,
        peer_id: PeerId,
        kind: AudioTrackKind,
        seq: u32,
        payload: &[u8],
    ) {
        if self.cancel.is_cancelled() || payload.is_empty() {
            return;
        }
        let elapsed_ms = (self.created_at.elapsed().as_millis() as u64).saturating_add(1);
        self.last_packet_elapsed_ms
            .store(elapsed_ms, Ordering::Release);
        self.ensure_started();

        let key = (peer_id, kind);
        let mut st = self.state.lock();
        if !st.tracks.contains_key(&key) {
            let (vol, muted) = st.saved_prefs.get(&key).copied().unwrap_or((1.0, false));
            match PeerAudioTrack::new(vol, muted) {
                Ok(track) => {
                    info!(%peer_id, ?kind, "Created audio track for peer");
                    st.tracks.insert(key, track);
                }
                Err(err) => {
                    warn!(%peer_id, ?kind, "Failed initializing Opus decoder track: {err}");
                    return;
                }
            }
        }
        if let Some(track) = st.tracks.get_mut(&key) {
            track.push_packet(peer_id, kind, seq, payload);
        }
    }

    /// Returns the set of remote peers whose [`AudioTrackKind::Voice`] track had active speech
    /// within the hangover window (excluding locally muted peers or when deafened).
    #[must_use]
    pub fn speaking_peers(&self) -> HashSet<PeerId> {
        if self.is_deafened() {
            return HashSet::new();
        }
        let st = self.state.lock();
        st.tracks
            .iter()
            .filter_map(|(&(peer_id, kind), track)| {
                if kind == AudioTrackKind::Voice
                    && !track.muted
                    && track
                        .last_voice_activity
                        .is_some_and(|ts| ts.elapsed() < VOICE_SPEAKING_HANGOVER)
                {
                    Some(peer_id)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Mixes up to `out_stereo.len()` interleaved stereo `f32` samples across all primed peers.
    pub fn mix_stereo_into(&self, out_stereo: &mut [f32]) {
        out_stereo.fill(0.0);
        let deafened = self.deafened.load(Ordering::Acquire);
        let mut st = self.state.lock();
        for track in st.tracks.values_mut() {
            if !track.primed {
                continue;
            }
            if track.buffer.len() < 2 {
                track.primed = false;
                continue;
            }

            let gain = if deafened || track.muted {
                0.0
            } else {
                track.volume
            };
            let available = track.buffer.len().min(out_stereo.len()) & !1;
            for (dst, sample) in out_stereo[..available]
                .iter_mut()
                .zip(track.buffer.drain(..available))
            {
                if gain > 0.0 {
                    *dst += sample * gain;
                }
            }
            // Drain unread remainder matching out_stereo length if unaligned, or leave for next callback
            if track.buffer.is_empty() {
                track.primed = false;
            }
        }

        // Soft limiter prevents harsh digital clipping when multiple streams are loud
        for sample in out_stereo.iter_mut() {
            let v = *sample;
            if v > 0.95 || v < -0.95 {
                *sample = v.tanh();
            }
        }
    }

    /// Returns `(buffered_samples, primed, plc_generated, decoded_packets)` for `peer_id`'s
    /// [`AudioTrackKind::Stream`] track.
    #[must_use]
    pub fn peer_audio_stats(&self, peer_id: PeerId) -> Option<(usize, bool, u64, u64)> {
        self.peer_track_audio_stats(peer_id, AudioTrackKind::Stream)
    }

    /// Returns `(buffered_samples, primed, plc_generated, decoded_packets)` for `(peer_id, kind)`.
    #[must_use]
    pub fn peer_track_audio_stats(
        &self,
        peer_id: PeerId,
        kind: AudioTrackKind,
    ) -> Option<(usize, bool, u64, u64)> {
        self.state
            .lock()
            .tracks
            .get(&(peer_id, kind))
            .map(|t| (t.buffer.len(), t.primed, t.plc_generated, t.decoded_packets))
    }

    /// Creates a mixer with hardware audio output suppressed for headless integration and unit
    /// tests (decodes, jitters, and mixes audio in memory without opening an OS audio device).
    #[must_use]
    pub fn new_headless(cancel: CancellationToken) -> Self {
        Self {
            state: Arc::new(Mutex::new(MixerState::default())),
            started: Arc::new(AtomicBool::new(true)),
            deafened: Arc::new(AtomicBool::new(false)),
            preferred_output_device: Arc::new(Mutex::new(None)),
            output_device_generation: Arc::new(AtomicU64::new(0)),
            created_at: Instant::now(),
            last_packet_elapsed_ms: Arc::new(AtomicU64::new(0)),
            cancel,
        }
    }

    /// Returns diagnostic buffered sample count and PLC frame count for `peer_id`'s stream track.
    #[cfg(test)]
    #[must_use]
    pub fn track_diagnostics(&self, peer_id: PeerId) -> Option<(usize, bool, u64)> {
        self.state
            .lock()
            .tracks
            .get(&(peer_id, AudioTrackKind::Stream))
            .map(|t| (t.buffer.len(), t.primed, t.plc_generated))
    }

    fn has_recent_packet(&self, window: Duration) -> bool {
        let stored = self.last_packet_elapsed_ms.load(Ordering::Acquire);
        if stored == 0 {
            return false;
        }
        let now_ms = self.created_at.elapsed().as_millis() as u64;
        now_ms.saturating_sub(stored - 1) < (window.as_millis() as u64)
    }

    fn has_active_buffered_audio(&self) -> bool {
        if !self.has_recent_packet(ACTIVE_PACKET_WINDOW) {
            return false;
        }
        let st = self.state.lock();
        st.tracks.values().any(|t| !t.buffer.is_empty())
    }

    pub(crate) fn has_any_tracks(&self) -> bool {
        !self.state.lock().tracks.is_empty()
    }

    fn ensure_started(&self) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let mixer = self.clone();
        let cancel = self.cancel.clone();
        let started = Arc::clone(&self.started);
        let spawn_res = std::thread::Builder::new()
            .name("audio-output-mixer".to_string())
            .spawn(move || {
                let _reset_guard = ResetFlagOnDrop(started);
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(target_os = "linux")]
                    run_linux_output_supervisor(&mixer, &cancel);

                    #[cfg(not(target_os = "linux"))]
                    {
                        let mut backend = CpalOutputBackend::new();
                        run_output_supervisor(
                            &mut backend,
                            &mixer,
                            &cancel,
                            SupervisorTimings::PRODUCTION,
                        );
                    }
                })) {
                    let msg = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("unknown panic payload");
                    error!("audio output mixer thread panicked: {msg}");
                }
            });
        if let Err(err) = spawn_res {
            self.started.store(false, Ordering::Release);
            warn!("Failed to spawn audio output mixer thread: {err}");
        }
    }
}

struct ResetFlagOnDrop(Arc<AtomicBool>);

impl Drop for ResetFlagOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy)]
struct SupervisorTimings {
    poll_interval: Duration,
    initial_retry_backoff: Duration,
    max_retry_backoff: Duration,
    stall_timeout: Duration,
    device_check_interval: Duration,
    idle_release_timeout: Duration,
    open_warn_interval: Duration,
}

impl SupervisorTimings {
    const PRODUCTION: Self = Self {
        poll_interval: Duration::from_millis(50),
        initial_retry_backoff: Duration::from_millis(250),
        max_retry_backoff: Duration::from_secs(2),
        stall_timeout: Duration::from_millis(1_500),
        device_check_interval: Duration::from_secs(2),
        idle_release_timeout: Duration::from_secs(2),
        open_warn_interval: OPEN_WARN_INTERVAL,
    };
}

struct OpenedOutputStream<S> {
    _stream: S,
    device_name: Option<String>,
    errored: Arc<AtomicBool>,
    callback_ticks: Arc<AtomicU64>,
}

trait AudioOutputBackend {
    type Stream;

    fn target_device_name(&self, preferred: Option<&str>) -> Option<String>;
    fn open_stream(
        &mut self,
        mixer: PeerAudioMixer,
        preferred: Option<&str>,
    ) -> Result<OpenedOutputStream<Self::Stream>, MediaError>;
}

/// Continuous linear resampler converting 48 kHz interleaved stereo PCM into any target sample
/// rate and channel layout without draining the jitter buffer faster than real time.
struct StereoResampler {
    out_channels: usize,
    out_rate: u32,
    phase: f64,
    prev: (f32, f32),
    curr: (f32, f32),
    scratch_stereo: Vec<f32>,
}

impl StereoResampler {
    fn new(out_channels: usize, out_rate: u32) -> Self {
        Self {
            out_channels: out_channels.max(1),
            out_rate: out_rate.max(1),
            phase: 0.0,
            prev: (0.0, 0.0),
            curr: (0.0, 0.0),
            scratch_stereo: Vec::with_capacity(FRAME_SAMPLES * 2),
        }
    }

    fn write_frame<T: SizedSample + FromSample<f32>>(frame_out: &mut [T], left: f32, right: f32) {
        if frame_out.len() == 1 {
            frame_out[0] = T::from_sample(f32::midpoint(left, right));
        } else if frame_out.len() >= 2 {
            frame_out[0] = T::from_sample(left);
            frame_out[1] = T::from_sample(right);
            for extra in &mut frame_out[2..] {
                *extra = T::EQUILIBRIUM;
            }
        }
    }

    fn render_into<T, F>(&mut self, out: &mut [T], mut pull_stereo: F)
    where
        T: SizedSample + FromSample<f32>,
        F: FnMut(&mut [f32]),
    {
        let out_frames = out.len() / self.out_channels;
        if out_frames == 0 {
            return;
        }

        if self.out_rate == RawAudioFrame::SAMPLE_RATE {
            self.scratch_stereo.resize(out_frames * 2, 0.0);
            pull_stereo(&mut self.scratch_stereo);
            for (idx, frame_out) in out.chunks_exact_mut(self.out_channels).enumerate() {
                let base = idx * 2;
                let left = self.scratch_stereo.get(base).copied().unwrap_or(0.0);
                let right = self.scratch_stereo.get(base + 1).copied().unwrap_or(left);
                Self::write_frame(frame_out, left, right);
            }
            return;
        }

        let step = f64::from(RawAudioFrame::SAMPLE_RATE) / f64::from(self.out_rate);
        let end_phase = self.phase + (out_frames as f64) * step;
        let consume_frames = end_phase.floor() as usize;

        self.scratch_stereo.resize(consume_frames * 2, 0.0);
        if consume_frames > 0 {
            pull_stereo(&mut self.scratch_stereo);
        }

        let prev_frame = self.prev;
        let curr_frame = self.curr;
        let sample_at = |frame_idx: usize| -> (f32, f32) {
            match frame_idx {
                0 => prev_frame,
                1 => curr_frame,
                n => {
                    let base = (n - 2) * 2;
                    let left = self.scratch_stereo.get(base).copied().unwrap_or(0.0);
                    let right = self.scratch_stereo.get(base + 1).copied().unwrap_or(left);
                    (left, right)
                }
            }
        };

        for (out_idx, frame_out) in out.chunks_exact_mut(self.out_channels).enumerate() {
            let pos = self.phase + (out_idx as f64) * step;
            let idx = (pos.floor() as usize).min(consume_frames);
            let frac = (pos - (idx as f64)).clamp(0.0, 1.0) as f32;
            let (left_a, right_a) = sample_at(idx);
            let (left_b, right_b) = sample_at(idx + 1);
            let left = left_a + (left_b - left_a) * frac;
            let right = right_a + (right_b - right_a) * frac;
            Self::write_frame(frame_out, left, right);
        }

        self.prev = sample_at(consume_frames);
        self.curr = sample_at(consume_frames + 1);
        self.phase = (end_phase - (consume_frames as f64)).clamp(0.0, 1.0 - f64::EPSILON);
    }
}

/// Ensures `cpal`'s process-global WASAPI `IMMDeviceEnumerator` is initialized inside a
/// long-lived Windows COM MTA apartment rather than an ephemeral worker thread's STA.
///
/// Without this anchor, if the first thread that touches `cpal` exits and calls
/// `CoUninitialize()`, its STA apartment is destroyed while `cpal`'s static `ENUMERATOR` still
/// points to it, causing `STATUS_ACCESS_VIOLATION` (`0xc0000005`) on subsequent cross-thread
/// WASAPI device queries.
#[cfg(target_os = "windows")]
pub(crate) fn ensure_windows_cpal_com_mta_anchor() {
    use std::sync::OnceLock;

    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    static MTA_ANCHOR: OnceLock<()> = OnceLock::new();
    MTA_ANCHOR.get_or_init(|| {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let spawned = std::thread::Builder::new()
            .name("wasapi-com-mta-anchor".to_string())
            .spawn(move || {
                // SAFETY: Initializes the process-wide COM MTA on this daemon thread and keeps
                // the MTA reference count alive for the lifetime of the process while priming
                // `cpal`'s static `IMMDeviceEnumerator` inside the MTA.
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let _ = cpal::default_host().default_output_device();
                let _ = ready_tx.send(());
                loop {
                    std::thread::park();
                }
            });
        if spawned.is_ok() {
            let _ = ready_rx.recv();
        }
    });
}

/// RAII guard joining a background Windows audio thread to the process-wide COM MTA before
/// interacting with `cpal` WASAPI.
#[cfg(target_os = "windows")]
pub(crate) struct WindowsComMtaGuard {
    initialized: bool,
}

#[cfg(target_os = "windows")]
impl WindowsComMtaGuard {
    pub(crate) fn enter() -> Self {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

        ensure_windows_cpal_com_mta_anchor();
        // SAFETY: Joins this background thread to the process-wide COM MTA; `Drop` calls
        // `CoUninitialize` only when `CoInitializeEx` succeeded on this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            initialized: hr.is_ok(),
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WindowsComMtaGuard {
    fn drop(&mut self) {
        use windows::Win32::System::Com::CoUninitialize;

        if self.initialized {
            // SAFETY: Balances the successful `CoInitializeEx` on this exact thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct CpalOutputBackend {
    host: cpal::Host,
    #[cfg(target_os = "windows")]
    _com_guard: WindowsComMtaGuard,
}

impl CpalOutputBackend {
    fn new() -> Self {
        #[cfg(target_os = "windows")]
        let com_guard = WindowsComMtaGuard::enter();
        Self {
            host: cpal::default_host(),
            #[cfg(target_os = "windows")]
            _com_guard: com_guard,
        }
    }

    fn resolve_output_device(&self, preferred: Option<&str>) -> Option<cpal::Device> {
        if let Some(target_name) = preferred
            && let Ok(mut devices) = self.host.output_devices()
            && let Some(found) =
                devices.find(|d| d.name().is_ok_and(|n| n.trim() == target_name.trim()))
        {
            return Some(found);
        }
        self.host.default_output_device()
    }
}

fn build_typed_output_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mixer: PeerAudioMixer,
    errored: Arc<AtomicBool>,
    callback_ticks: Arc<AtomicU64>,
) -> Result<cpal::Stream, MediaError>
where
    T: SizedSample + FromSample<f32>,
{
    let mut resampler = StereoResampler::new(config.channels as usize, config.sample_rate.0);
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                callback_ticks.fetch_add(1, Ordering::Relaxed);
                resampler.render_into(data, |stereo| mixer.mix_stereo_into(stereo));
            },
            move |err| {
                errored.store(true, Ordering::Release);
                warn!("cpal output stream error: {err}");
            },
            None,
        )
        .map_err(|err| MediaError::AudioPlayback(format!("build_output_stream failed: {err}")))?;
    Ok(stream)
}

fn build_direct_f32_stereo_stream(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mixer: PeerAudioMixer,
    errored: Arc<AtomicBool>,
    callback_ticks: Arc<AtomicU64>,
) -> Result<cpal::Stream, MediaError> {
    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                callback_ticks.fetch_add(1, Ordering::Relaxed);
                mixer.mix_stereo_into(data);
            },
            move |err| {
                errored.store(true, Ordering::Release);
                warn!("cpal output stream error: {err}");
            },
            None,
        )
        .map_err(|err| MediaError::AudioPlayback(format!("build_output_stream failed: {err}")))?;
    Ok(stream)
}

impl AudioOutputBackend for CpalOutputBackend {
    type Stream = cpal::Stream;

    fn target_device_name(&self, preferred: Option<&str>) -> Option<String> {
        self.resolve_output_device(preferred)?.name().ok()
    }

    fn open_stream(
        &mut self,
        mixer: PeerAudioMixer,
        preferred: Option<&str>,
    ) -> Result<OpenedOutputStream<Self::Stream>, MediaError> {
        let device = self.resolve_output_device(preferred).ok_or_else(|| {
            MediaError::AudioPlayback("No audio output device available".to_string())
        })?;
        let device_name = device.name().ok();

        let (config, sample_format) = match device.default_output_config() {
            Ok(def) => {
                let format = def.sample_format();
                let cfg = cpal::StreamConfig {
                    channels: def.channels().max(1),
                    sample_rate: def.sample_rate(),
                    buffer_size: cpal::BufferSize::Default,
                };
                (cfg, format)
            }
            Err(_) => (
                cpal::StreamConfig {
                    channels: RawAudioFrame::CHANNELS,
                    sample_rate: cpal::SampleRate(RawAudioFrame::SAMPLE_RATE),
                    buffer_size: cpal::BufferSize::Default,
                },
                SampleFormat::F32,
            ),
        };

        let errored = Arc::new(AtomicBool::new(false));
        let callback_ticks = Arc::new(AtomicU64::new(0));
        let is_direct_48k_stereo = config.channels == RawAudioFrame::CHANNELS
            && config.sample_rate.0 == RawAudioFrame::SAMPLE_RATE;

        let stream = match sample_format {
            SampleFormat::F32 if is_direct_48k_stereo => build_direct_f32_stereo_stream(
                &device,
                &config,
                mixer,
                Arc::clone(&errored),
                Arc::clone(&callback_ticks),
            )?,
            SampleFormat::F32 => build_typed_output_stream::<f32>(
                &device,
                &config,
                mixer,
                Arc::clone(&errored),
                Arc::clone(&callback_ticks),
            )?,
            SampleFormat::I16 => build_typed_output_stream::<i16>(
                &device,
                &config,
                mixer,
                Arc::clone(&errored),
                Arc::clone(&callback_ticks),
            )?,
            SampleFormat::U16 => build_typed_output_stream::<u16>(
                &device,
                &config,
                mixer,
                Arc::clone(&errored),
                Arc::clone(&callback_ticks),
            )?,
            SampleFormat::I32 => build_typed_output_stream::<i32>(
                &device,
                &config,
                mixer,
                Arc::clone(&errored),
                Arc::clone(&callback_ticks),
            )?,
            SampleFormat::F64 => build_typed_output_stream::<f64>(
                &device,
                &config,
                mixer,
                Arc::clone(&errored),
                Arc::clone(&callback_ticks),
            )?,
            other => {
                warn!(
                    format = %other,
                    "Unsupported cpal sample format; attempting f32 fallback"
                );
                build_typed_output_stream::<f32>(
                    &device,
                    &config,
                    mixer,
                    Arc::clone(&errored),
                    Arc::clone(&callback_ticks),
                )?
            }
        };

        stream.play().map_err(|err| {
            MediaError::AudioPlayback(format!("cpal stream.play() failed: {err}"))
        })?;

        info!(
            device = device_name.as_deref().unwrap_or("<unnamed>"),
            sample_rate = config.sample_rate.0,
            channels = config.channels,
            format = %sample_format,
            "Opened cpal audio output stream"
        );

        Ok(OpenedOutputStream {
            _stream: stream,
            device_name,
            errored,
            callback_ticks,
        })
    }
}

fn sleep_until_or_cancel(duration: Duration, poll: Duration, cancel: &CancellationToken) -> bool {
    let deadline = Instant::now() + duration;
    while !cancel.is_cancelled() {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(poll.min(deadline.saturating_duration_since(now)));
    }
    true
}

#[cfg(target_os = "linux")]
fn run_linux_output_supervisor(mixer: &PeerAudioMixer, cancel: &CancellationToken) {
    let mut consecutive_pw_errors = 0u32;
    while !cancel.is_cancelled() {
        if !mixer.has_any_tracks() {
            std::thread::sleep(SupervisorTimings::PRODUCTION.poll_interval);
            continue;
        }

        let active_gen = mixer.output_device_generation();
        let preferred = mixer.preferred_output_device();
        match crate::media::audio_lin::run_pipewire_playback_stream(
            preferred.as_deref(),
            mixer,
            &mixer.output_device_generation,
            active_gen,
            cancel,
        ) {
            Ok(()) => {
                consecutive_pw_errors = 0;
            }
            Err(err) => {
                consecutive_pw_errors = consecutive_pw_errors.saturating_add(1);
                if consecutive_pw_errors >= 2 {
                    warn!(
                        "PipeWire playback unavailable ({err}); falling back to cpal/ALSA output"
                    );
                    let mut backend = CpalOutputBackend::new();
                    run_output_supervisor(
                        &mut backend,
                        mixer,
                        cancel,
                        SupervisorTimings::PRODUCTION,
                    );
                    return;
                }
                debug!("PipeWire playback open attempt failed (retrying): {err}");
                if sleep_until_or_cancel(
                    Duration::from_millis(250),
                    SupervisorTimings::PRODUCTION.poll_interval,
                    cancel,
                ) {
                    return;
                }
            }
        }
    }
}

fn run_output_supervisor<B: AudioOutputBackend>(
    backend: &mut B,
    mixer: &PeerAudioMixer,
    cancel: &CancellationToken,
    timings: SupervisorTimings,
) {
    let mut retry_backoff = timings.initial_retry_backoff;
    let mut last_open_warn: Option<Instant> = None;

    while !cancel.is_cancelled() {
        if !mixer.has_any_tracks() {
            std::thread::sleep(timings.poll_interval);
            continue;
        }

        let active_device_gen = mixer.output_device_generation();
        let preferred_device = mixer.preferred_output_device();

        let opened = match backend.open_stream(mixer.clone(), preferred_device.as_deref()) {
            Ok(stream) => {
                retry_backoff = timings.initial_retry_backoff;
                last_open_warn = None;
                stream
            }
            Err(err) => {
                if last_open_warn.is_none_or(|prev| prev.elapsed() >= timings.open_warn_interval) {
                    warn!(
                        retry_ms = retry_backoff.as_millis(),
                        "Failed opening audio output stream (will retry): {err}"
                    );
                    last_open_warn = Some(Instant::now());
                }
                if sleep_until_or_cancel(retry_backoff, timings.poll_interval, cancel) {
                    return;
                }
                retry_backoff = (retry_backoff * 2).min(timings.max_retry_backoff);
                continue;
            }
        };

        let mut last_ticks = opened.callback_ticks.load(Ordering::Relaxed);
        let mut stall_since: Option<Instant> = None;
        let mut idle_since: Option<Instant> = None;
        let mut last_device_check = Instant::now();

        while !cancel.is_cancelled() {
            std::thread::sleep(timings.poll_interval);
            if cancel.is_cancelled() {
                break;
            }

            if mixer.output_device_generation() != active_device_gen {
                info!("Preferred audio output device updated; rebuilding output stream");
                break;
            }

            if opened.errored.load(Ordering::Acquire) {
                warn!("Audio output stream reported runtime error; rebuilding stream");
                break;
            }

            if mixer.has_any_tracks() {
                idle_since = None;
            } else {
                let start = *idle_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= timings.idle_release_timeout {
                    debug!("Audio mixer idle with no active tracks; releasing output stream");
                    break;
                }
            }

            let current_ticks = opened.callback_ticks.load(Ordering::Relaxed);
            if current_ticks != last_ticks {
                last_ticks = current_ticks;
                stall_since = None;
            } else if mixer.has_active_buffered_audio() {
                let start = *stall_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= timings.stall_timeout {
                    warn!(
                        stalled_ms = start.elapsed().as_millis(),
                        "Audio output callback stalled with buffered audio; rebuilding stream"
                    );
                    break;
                }
            } else {
                stall_since = None;
            }

            if last_device_check.elapsed() >= timings.device_check_interval {
                last_device_check = Instant::now();
                if let (Some(active), Some(current)) = (
                    opened.device_name.as_deref(),
                    backend.target_device_name(preferred_device.as_deref()),
                ) && active != current
                {
                    info!(
                        previous_device = active,
                        new_device = %current,
                        "Active audio output device changed; rebuilding output stream"
                    );
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::mock::MockAudioCapturer;

    fn test_mixer_without_hardware(cancel: CancellationToken) -> PeerAudioMixer {
        PeerAudioMixer::new_headless(cancel)
    }

    fn encode_test_packet(enc: &mut OpusAudioEncoder, phase: &mut f32) -> Vec<u8> {
        enc.encode_frame(&MockAudioCapturer::generate_sine_frame(phase, 440.0))
            .expect("encode test Opus packet")
    }

    #[test]
    fn test_opus_encode_decode_and_plc_roundtrip() {
        let mut encoder = OpusAudioEncoder::new().expect("init Opus encoder");
        let mut decoder = OpusAudioDecoder::new().expect("init Opus decoder");

        let mut phase = 0.0f32;
        let raw_frame = MockAudioCapturer::generate_sine_frame(&mut phase, 440.0);
        let opus_packet = encoder.encode_frame(&raw_frame).expect("encode Opus");
        let decoded_pcm = decoder.decode_packet(&opus_packet).expect("decode Opus");
        assert_eq!(decoded_pcm.len(), FRAME_SAMPLES);

        let plc = decoder.decode_plc().expect("decode PLC");
        assert_eq!(plc.len(), FRAME_SAMPLES);
    }

    #[test]
    fn test_peer_audio_mixer_jitter_plc_trim_and_volume_mute() {
        let cancel = CancellationToken::new();
        let mixer = test_mixer_without_hardware(cancel);

        let mut enc = OpusAudioEncoder::new().expect("init encoder");
        let mut phase = 0.0f32;
        let pkt0 = encode_test_packet(&mut enc, &mut phase);
        let pkt2 = encode_test_packet(&mut enc, &mut phase);

        let peer = PeerId::new_v4();
        mixer.push_opus_packet(peer, 0, &pkt0);
        // 20ms alone should not prime yet (40ms target)
        let diag0 = mixer.track_diagnostics(peer).expect("track exists");
        assert!(!diag0.1);

        // Skipping seq=1 triggers 1 PLC frame + pkt2 => 60ms buffered & primed
        mixer.push_opus_packet(peer, 2, &pkt2);
        let diag2 = mixer.track_diagnostics(peer).expect("track exists");
        assert!(diag2.1);
        assert_eq!(diag2.2, 1);

        // Mix out 20ms at 50% volume -> non-zero audio
        mixer.set_peer_volume(peer, 0.5);
        let mut out = vec![0.0f32; FRAME_SAMPLES];
        mixer.mix_stereo_into(&mut out);
        assert!(out.iter().any(|&s| s.abs() > 0.001));

        // Muting should output silence while still draining track smoothly
        mixer.set_peer_muted(peer, true);
        mixer.mix_stereo_into(&mut out);
        assert!(out.iter().all(|&s| s == 0.0));

        // Pushing burst > 140ms triggers soft trim to <= 60ms
        for seq in 3..15 {
            let pkt = encode_test_packet(&mut enc, &mut phase);
            mixer.push_opus_packet(peer, seq, &pkt);
        }
        let diag_trim = mixer.track_diagnostics(peer).expect("track exists");
        assert!(diag_trim.0 <= JITTER_MAX_SAMPLES);
    }

    mod jitter_track {
        use super::*;

        #[test]
        fn recovers_immediately_on_fast_broadcast_restart_sequence_reset() {
            let mut enc = OpusAudioEncoder::new().expect("init encoder");
            let mut phase = 0.0f32;
            let peer = PeerId::new_v4();
            let mut track = PeerAudioTrack::new(1.0, false).expect("init track");

            // Simulate ~10 seconds of streaming (seq 1..=500), then sudden restart at seq 1
            for seq in 1..=500 {
                let pkt = encode_test_packet(&mut enc, &mut phase);
                track.push_packet(peer, AudioTrackKind::Stream, seq, &pkt);
            }
            let decoded_before = track.decoded_packets;

            let pkt_r1 = encode_test_packet(&mut enc, &mut phase);
            let pkt_r2 = encode_test_packet(&mut enc, &mut phase);
            track.push_packet(peer, AudioTrackKind::Stream, 1, &pkt_r1);
            track.push_packet(peer, AudioTrackKind::Stream, 2, &pkt_r2);

            assert_eq!(
                track.decoded_packets,
                decoded_before + 2,
                "restart at seq=1 after seq=500 must be decoded immediately instead of dropped for 20s"
            );
            assert!(
                track.primed,
                "track should re-prime cleanly after two post-restart 20ms packets"
            );
        }

        #[test]
        fn handles_u32_sequence_wraparound_without_overflow_or_drop() {
            let mut enc = OpusAudioEncoder::new().expect("init encoder");
            let mut phase = 0.0f32;
            let peer = PeerId::new_v4();
            let mut track = PeerAudioTrack::new(1.0, false).expect("init track");

            let pkt_max = encode_test_packet(&mut enc, &mut phase);
            let pkt_zero = encode_test_packet(&mut enc, &mut phase);
            let pkt_one = encode_test_packet(&mut enc, &mut phase);

            track.push_packet(peer, AudioTrackKind::Stream, u32::MAX, &pkt_max);
            track.push_packet(peer, AudioTrackKind::Stream, 0, &pkt_zero);
            track.push_packet(peer, AudioTrackKind::Stream, 1, &pkt_one);

            assert_eq!(
                track.decoded_packets, 3,
                "u32::MAX -> 0 -> 1 wraparound must decode all packets contiguously"
            );
            assert_eq!(
                track.plc_generated, 0,
                "contiguous wraparound should not trigger false PLC frames"
            );
        }
    }

    mod stereo_resampler {
        use super::*;

        #[test]
        fn preserves_48khz_consumption_rate_at_44100_48000_96000_and_192000_hz() {
            for rate in [44_100u32, 48_000, 96_000, 192_000] {
                let mut resampler = StereoResampler::new(2, rate);
                let callback_frames = (rate / 100) as usize; // 10ms output blocks
                let mut out = vec![0.0f32; callback_frames * 2];
                let mut total_consumed_48k_frames = 0usize;

                // Render 1.0 full second (100 callbacks of 10ms)
                for _ in 0..100 {
                    resampler.render_into(&mut out, |stereo| {
                        total_consumed_48k_frames += stereo.len() / 2;
                        stereo.fill(0.5);
                    });
                }

                let expected = RawAudioFrame::SAMPLE_RATE as usize;
                let diff = total_consumed_48k_frames.abs_diff(expected);
                assert!(
                    diff <= 2,
                    "rate={rate} Hz consumed {total_consumed_48k_frames} 48kHz frames in 1s, expected ~{expected}"
                );
                assert!(
                    out.iter().all(|&s| (s - 0.5).abs() < 0.01),
                    "constant 0.5 stereo input should reproduce ~0.5 output at {rate} Hz"
                );
            }
        }

        #[test]
        fn downmixes_stereo_to_mono_and_zeroes_extra_surround_channels() {
            let mut mono = StereoResampler::new(1, 48_000);
            let mut mono_out = vec![0.0f32; 4];
            mono.render_into(&mut mono_out, |stereo| {
                for pair in stereo.as_chunks_mut::<2>().0 {
                    pair[0] = 0.2;
                    pair[1] = 0.6;
                }
            });
            assert!(
                mono_out.iter().all(|&s| (s - 0.4).abs() < 1e-5),
                "mono downmix should average left and right channels"
            );

            let mut surround = StereoResampler::new(6, 48_000);
            let mut surround_out = vec![1.0f32; 24];
            surround.render_into(&mut surround_out, |stereo| {
                for pair in stereo.as_chunks_mut::<2>().0 {
                    pair[0] = 0.25;
                    pair[1] = -0.25;
                }
            });
            for frame in surround_out.as_chunks::<6>().0 {
                assert!(
                    (frame[0] - 0.25).abs() < 1e-5,
                    "front-left channel mismatch"
                );
                assert!(
                    (frame[1] + 0.25).abs() < 1e-5,
                    "front-right channel mismatch"
                );
                assert!(
                    frame[2..].iter().all(|&s| s == 0.0),
                    "extra surround channels must be silent equilibrium"
                );
            }
        }
    }

    mod output_supervisor {
        use std::sync::atomic::AtomicUsize;

        use super::*;

        const FAST_TIMINGS: SupervisorTimings = SupervisorTimings {
            poll_interval: Duration::from_millis(5),
            initial_retry_backoff: Duration::from_millis(10),
            max_retry_backoff: Duration::from_millis(40),
            stall_timeout: Duration::from_millis(45),
            device_check_interval: Duration::from_millis(20),
            idle_release_timeout: Duration::from_millis(35),
            open_warn_interval: Duration::from_secs(60),
        };

        struct FakeStream {
            drops: Arc<AtomicUsize>,
        }

        impl Drop for FakeStream {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::AcqRel);
            }
        }

        struct FakeBackendState {
            fail_first_opens: AtomicUsize,
            open_count: AtomicUsize,
            drop_count: Arc<AtomicUsize>,
            default_device: Mutex<Option<String>>,
            latest_errored: Mutex<Option<Arc<AtomicBool>>>,
            latest_ticks: Mutex<Option<Arc<AtomicU64>>>,
        }

        impl FakeBackendState {
            fn new(fail_first_opens: usize, device_name: &str) -> Arc<Self> {
                Arc::new(Self {
                    fail_first_opens: AtomicUsize::new(fail_first_opens),
                    open_count: AtomicUsize::new(0),
                    drop_count: Arc::new(AtomicUsize::new(0)),
                    default_device: Mutex::new(Some(device_name.to_string())),
                    latest_errored: Mutex::new(None),
                    latest_ticks: Mutex::new(None),
                })
            }
        }

        struct FakeBackend {
            shared: Arc<FakeBackendState>,
        }

        impl AudioOutputBackend for FakeBackend {
            type Stream = FakeStream;

            fn target_device_name(&self, preferred: Option<&str>) -> Option<String> {
                preferred
                    .map(str::to_string)
                    .or_else(|| self.shared.default_device.lock().clone())
            }

            fn open_stream(
                &mut self,
                _mixer: PeerAudioMixer,
                preferred: Option<&str>,
            ) -> Result<OpenedOutputStream<Self::Stream>, MediaError> {
                let attempt = self.shared.open_count.fetch_add(1, Ordering::AcqRel);
                if attempt < self.shared.fail_first_opens.load(Ordering::Acquire) {
                    return Err(MediaError::AudioPlayback(
                        "transient fake open error".to_string(),
                    ));
                }
                let errored = Arc::new(AtomicBool::new(false));
                let callback_ticks = Arc::new(AtomicU64::new(1));
                *self.shared.latest_errored.lock() = Some(Arc::clone(&errored));
                *self.shared.latest_ticks.lock() = Some(Arc::clone(&callback_ticks));
                Ok(OpenedOutputStream {
                    _stream: FakeStream {
                        drops: Arc::clone(&self.shared.drop_count),
                    },
                    device_name: self.target_device_name(preferred),
                    errored,
                    callback_ticks,
                })
            }
        }

        fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if pred() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            pred()
        }

        fn push_two_packets(mixer: &PeerAudioMixer, peer: PeerId) {
            let mut enc = OpusAudioEncoder::new().expect("init encoder");
            let mut phase = 0.0f32;
            let p1 = encode_test_packet(&mut enc, &mut phase);
            let p2 = encode_test_packet(&mut enc, &mut phase);
            mixer.push_opus_packet(peer, 1, &p1);
            mixer.push_opus_packet(peer, 2, &p2);
        }

        #[test]
        fn retries_until_stream_opens_after_transient_failures() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel.clone());
            push_two_packets(&mixer, PeerId::new_v4());

            let shared = FakeBackendState::new(2, "Headset");
            let mut backend = FakeBackend {
                shared: Arc::clone(&shared),
            };
            let cancel_bg = cancel.clone();
            let handle = std::thread::spawn(move || {
                run_output_supervisor(&mut backend, &mixer, &cancel_bg, FAST_TIMINGS);
            });

            let opened = wait_until(Duration::from_millis(600), || {
                shared.open_count.load(Ordering::Acquire) >= 3
                    && shared.latest_ticks.lock().is_some()
            });
            cancel.cancel();
            handle.join().expect("supervisor thread join");

            assert!(
                opened,
                "supervisor must retry transient open failures until stream succeeds on 3rd attempt"
            );
        }

        #[test]
        fn rebuilds_stream_after_runtime_error_signal() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel.clone());
            push_two_packets(&mixer, PeerId::new_v4());

            let shared = FakeBackendState::new(0, "Headset");
            let mut backend = FakeBackend {
                shared: Arc::clone(&shared),
            };
            let cancel_bg = cancel.clone();
            let handle = std::thread::spawn(move || {
                run_output_supervisor(&mut backend, &mixer, &cancel_bg, FAST_TIMINGS);
            });

            assert!(
                wait_until(Duration::from_millis(300), || {
                    shared.open_count.load(Ordering::Acquire) == 1
                }),
                "initial stream should open"
            );

            shared
                .latest_errored
                .lock()
                .as_ref()
                .expect("errored handle")
                .store(true, Ordering::Release);

            let recovered = wait_until(Duration::from_millis(400), || {
                shared.open_count.load(Ordering::Acquire) >= 2
                    && shared.drop_count.load(Ordering::Acquire) >= 1
            });
            cancel.cancel();
            handle.join().expect("supervisor thread join");

            assert!(
                recovered,
                "runtime error callback must drop the dead stream and reopen a fresh one"
            );
        }

        #[test]
        fn rebuilds_stream_when_callback_stalls_during_active_audio() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel.clone());
            let peer = PeerId::new_v4();
            push_two_packets(&mixer, peer);

            let shared = FakeBackendState::new(0, "Headset");
            let mut backend = FakeBackend {
                shared: Arc::clone(&shared),
            };
            let cancel_bg = cancel.clone();
            let handle = std::thread::spawn(move || {
                run_output_supervisor(&mut backend, &mixer, &cancel_bg, FAST_TIMINGS);
            });

            // Never increment callback_ticks while active audio sits buffered -> watchdog fires.
            let rebuilt = wait_until(Duration::from_millis(500), || {
                shared.open_count.load(Ordering::Acquire) >= 2
            });
            cancel.cancel();
            handle.join().expect("supervisor thread join");

            assert!(
                rebuilt,
                "stall watchdog must rebuild stream when callback stops ticking during active audio"
            );
        }

        #[test]
        fn migrates_stream_when_default_output_device_changes() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel.clone());
            push_two_packets(&mixer, PeerId::new_v4());

            let shared = FakeBackendState::new(0, "Speakers");
            let mut backend = FakeBackend {
                shared: Arc::clone(&shared),
            };
            let cancel_bg = cancel.clone();
            let handle = std::thread::spawn(move || {
                run_output_supervisor(&mut backend, &mixer, &cancel_bg, FAST_TIMINGS);
            });

            assert!(
                wait_until(Duration::from_millis(300), || {
                    shared.open_count.load(Ordering::Acquire) == 1
                }),
                "initial stream should open on Speakers"
            );

            // Keep callback ticks healthy while switching default output device to Headset.
            *shared.default_device.lock() = Some("Headset".to_string());
            let migrated = wait_until(Duration::from_millis(400), || {
                if let Some(ticks) = shared.latest_ticks.lock().as_ref() {
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
                shared.open_count.load(Ordering::Acquire) >= 2
                    && shared.drop_count.load(Ordering::Acquire) >= 1
            });
            cancel.cancel();
            handle.join().expect("supervisor thread join");

            assert!(
                migrated,
                "supervisor must drop old stream and reopen on new default output device"
            );
        }

        #[test]
        fn releases_stream_when_idle_and_reopens_on_new_audio() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel.clone());
            let peer = PeerId::new_v4();
            push_two_packets(&mixer, peer);

            let shared = FakeBackendState::new(0, "Headset");
            let mut backend = FakeBackend {
                shared: Arc::clone(&shared),
            };
            let mixer_bg = mixer.clone();
            let cancel_bg = cancel.clone();
            let handle = std::thread::spawn(move || {
                run_output_supervisor(&mut backend, &mixer_bg, &cancel_bg, FAST_TIMINGS);
            });

            assert!(
                wait_until(Duration::from_millis(300), || {
                    shared.open_count.load(Ordering::Acquire) == 1
                }),
                "stream should open when track exists"
            );

            mixer.remove_peer(peer);
            assert!(
                wait_until(Duration::from_millis(400), || {
                    shared.drop_count.load(Ordering::Acquire) >= 1
                }),
                "idle stream with no tracks must be released after idle_release_timeout"
            );
            assert_eq!(
                shared.open_count.load(Ordering::Acquire),
                1,
                "supervisor must stay idle without reopening while no tracks exist"
            );

            push_two_packets(&mixer, peer);
            let reopened = wait_until(Duration::from_millis(300), || {
                shared.open_count.load(Ordering::Acquire) >= 2
            });
            cancel.cancel();
            handle.join().expect("supervisor thread join");

            assert!(
                reopened,
                "stream must reopen automatically when a new audio track arrives"
            );
        }

        #[test]
        fn rebuilds_output_stream_immediately_when_preferred_device_changes() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel.clone());
            push_two_packets(&mixer, PeerId::new_v4());

            let shared = FakeBackendState::new(0, "Speakers");
            let mut backend = FakeBackend {
                shared: Arc::clone(&shared),
            };
            let mixer_bg = mixer.clone();
            let cancel_bg = cancel.clone();
            let handle = std::thread::spawn(move || {
                run_output_supervisor(&mut backend, &mixer_bg, &cancel_bg, FAST_TIMINGS);
            });

            assert!(
                wait_until(Duration::from_millis(300), || {
                    shared.open_count.load(Ordering::Acquire) == 1
                }),
                "initial stream should open on default Speakers"
            );

            mixer.set_output_device(Some("USB Studio Headset".to_string()));
            let swapped = wait_until(Duration::from_millis(250), || {
                if let Some(ticks) = shared.latest_ticks.lock().as_ref() {
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
                shared.open_count.load(Ordering::Acquire) >= 2
                    && shared.drop_count.load(Ordering::Acquire) >= 1
            });
            cancel.cancel();
            handle.join().expect("supervisor thread join");

            assert!(
                swapped,
                "explicit output device change must hot-swap the output stream immediately"
            );
        }
    }

    mod dual_channel_mixer {
        use super::*;

        #[test]
        fn mixes_stream_and_voice_independently_per_peer_and_preserves_voice_on_stream_stop() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel);
            let mut enc = OpusAudioEncoder::new().expect("init encoder");
            let mut phase = 0.0f32;
            let peer = PeerId::new_v4();

            for seq in 1..=2 {
                let pkt_s = encode_test_packet(&mut enc, &mut phase);
                let pkt_v = encode_test_packet(&mut enc, &mut phase);
                mixer.push_opus_packet_for(peer, AudioTrackKind::Stream, seq, &pkt_s);
                mixer.push_opus_packet_for(peer, AudioTrackKind::Voice, seq, &pkt_v);
            }

            // Mute stream audio only -> voice track must still produce audible output.
            mixer.set_peer_track_muted(peer, AudioTrackKind::Stream, true);
            let mut out = vec![0.0f32; FRAME_SAMPLES];
            mixer.mix_stereo_into(&mut out);
            assert!(
                out.iter().any(|&s| s.abs() > 0.01),
                "muting stream track must not silence the peer's voice track"
            );

            // Stopping the stream track must keep the peer's voice track alive.
            mixer.remove_peer_track(peer, AudioTrackKind::Stream);
            assert!(
                mixer
                    .peer_track_audio_stats(peer, AudioTrackKind::Stream)
                    .is_none(),
                "stream track should be removed"
            );
            assert!(
                mixer
                    .peer_track_audio_stats(peer, AudioTrackKind::Voice)
                    .is_some(),
                "voice track must survive stream track removal"
            );
        }

        #[test]
        fn silences_output_while_draining_buffers_when_deafened() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel);
            let mut enc = OpusAudioEncoder::new().expect("init encoder");
            let mut phase = 0.0f32;
            let peer = PeerId::new_v4();

            for seq in 1..=2 {
                let pkt = encode_test_packet(&mut enc, &mut phase);
                mixer.push_opus_packet_for(peer, AudioTrackKind::Voice, seq, &pkt);
            }

            let buffered_before = mixer
                .peer_track_audio_stats(peer, AudioTrackKind::Voice)
                .expect("voice track exists")
                .0;
            mixer.set_deafened(true);

            let mut out = vec![0.0f32; FRAME_SAMPLES];
            mixer.mix_stereo_into(&mut out);
            assert!(
                out.iter().all(|&s| s == 0.0),
                "deafened mixer must output complete silence"
            );
            let buffered_after = mixer
                .peer_track_audio_stats(peer, AudioTrackKind::Voice)
                .expect("voice track exists")
                .0;
            assert!(
                buffered_after < buffered_before,
                "deafened mixer must continue draining jitter buffers so undeafen has no stale audio"
            );
        }

        #[test]
        fn detects_remote_speaking_activity_with_hangover() {
            let cancel = CancellationToken::new();
            let mixer = test_mixer_without_hardware(cancel);
            let mut enc = OpusAudioEncoder::new().expect("init encoder");
            let mut phase = 0.0f32;
            let peer = PeerId::new_v4();

            let loud_pkt = encode_test_packet(&mut enc, &mut phase);
            mixer.push_opus_packet_for(peer, AudioTrackKind::Voice, 1, &loud_pkt);
            assert!(
                mixer.speaking_peers().contains(&peer),
                "audible voice packet must mark peer as speaking"
            );

            mixer.set_peer_track_muted(peer, AudioTrackKind::Voice, true);
            assert!(
                !mixer.speaking_peers().contains(&peer),
                "locally muted peer must not appear as actively speaking"
            );

            mixer.set_peer_track_muted(peer, AudioTrackKind::Voice, false);
            mixer.set_deafened(true);
            assert!(
                mixer.speaking_peers().is_empty(),
                "deafened listener must not report active remote speakers"
            );
        }
    }
}
