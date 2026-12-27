//! Microphone capture, voice DSP (80 Hz HPF, `RNNoise` via `nnnoiseless`, VAD / Push-to-Talk),
//! and low-latency mono Opus VOIP encoding for room voice chat.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, Instant};

use audiopus::{Application, Bitrate, Channels, SampleRate, coder::Encoder as OpusEncoder};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use nnnoiseless::DenoiseState;
use parking_lot::Mutex;
use shared_protocol::{AUDIO_FLAG_MONO, AUDIO_FLAG_OPUS, AUDIO_FLAG_VOICE, AudioPacketHeader};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::config::{AppConfig, VoiceActivationMode};
use crate::media::traits::{AudioDeviceInfo, MediaError, filter_fallback_cpal_devices};
use crate::net::SfuClient;

/// Target sample rate in Hz for microphone voice chat processing and Opus VOIP encoding.
pub const VOICE_SAMPLE_RATE: u32 = 48_000;
/// Exact mono sample count for a 20 ms voice frame at 48 kHz (2 × 480-sample `RNNoise` blocks).
pub const VOICE_FRAME_SAMPLES_20MS: usize = 960;

const VOICE_BITRATE_BPS: i32 = 48_000;
const VAD_HANGOVER: Duration = Duration::from_millis(300);
const PTT_HANGOVER: Duration = Duration::from_millis(200);
const MIN_METER_DB: f32 = -70.0;
const MAX_METER_DB: f32 = -10.0;
const INPUT_QUEUE_CAPACITY: usize = 64;
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(300);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(2);
const DEVICE_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const OPEN_WARN_INTERVAL: Duration = Duration::from_secs(5);
const RNNOISE_SCALE: f32 = 32_768.0;

/// Lists available human-readable microphone input devices (`PipeWire` sources on Linux with
/// filtered ALSA fallback; WASAPI endpoints on Windows).
#[must_use]
pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
    #[cfg(target_os = "linux")]
    if let Ok(pw_devices) = crate::media::audio_lin::list_pipewire_audio_devices(true)
        && !pw_devices.is_empty()
    {
        return pw_devices;
    }

    #[cfg(target_os = "windows")]
    crate::media::audio_out::ensure_windows_cpal_com_mta_anchor();

    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let raw_names: Vec<String> = devices.filter_map(|dev| dev.name().ok()).collect();
    filter_fallback_cpal_devices(raw_names, cfg!(target_os = "linux"))
}

/// Converts a linear RMS amplitude (`0.0..=1.0+`) into decibels relative to full scale (`dBFS`).
#[must_use]
pub fn rms_to_dbfs(rms: f32) -> f32 {
    20.0 * rms.max(1e-6).log10()
}

/// Maps a level in `dBFS` onto the normalized `[0.0, 1.0]` scale used by the UI microphone meter
/// and VAD threshold marker (`-70 dB` → `0.0`, `-10 dB` → `1.0`).
///
/// # Examples
/// ```
/// use desktop_client::media::voice::db_to_meter_fraction;
///
/// assert_eq!(db_to_meter_fraction(-70.0), 0.0);
/// assert!((db_to_meter_fraction(-40.0) - 0.5).abs() < 1e-5);
/// assert_eq!(db_to_meter_fraction(-10.0), 1.0);
/// ```
#[must_use]
pub fn db_to_meter_fraction(db: f32) -> f32 {
    ((db - MIN_METER_DB) / (MAX_METER_DB - MIN_METER_DB)).clamp(0.0, 1.0)
}

/// Continuous mono downmixer and linear resampler converting any native microphone format into
/// 48 kHz mono `f32` PCM without drift.
pub struct MonoInputResampler {
    in_channels: usize,
    in_rate: u32,
    phase: f64,
    prev_sample: f32,
    has_prev: bool,
    mono_scratch: Vec<f32>,
}

impl MonoInputResampler {
    /// Creates a resampler for an input stream with `in_channels` interleaved channels at `in_rate` Hz.
    #[must_use]
    pub fn new(in_channels: usize, in_rate: u32) -> Self {
        Self {
            in_channels: in_channels.max(1),
            in_rate: in_rate.max(1),
            phase: 0.0,
            prev_sample: 0.0,
            has_prev: false,
            mono_scratch: Vec::with_capacity(VOICE_FRAME_SAMPLES_20MS * 2),
        }
    }

    /// Returns `(in_channels, in_rate)` currently configured on this resampler.
    #[must_use]
    pub const fn format(&self) -> (usize, u32) {
        (self.in_channels, self.in_rate)
    }

    /// Downmixes `interleaved` input samples to mono and appends 48 kHz samples into `out_48k_mono`.
    pub fn push_interleaved(&mut self, interleaved: &[f32], out_48k_mono: &mut Vec<f32>) {
        let frames = interleaved.len() / self.in_channels;
        if frames == 0 {
            return;
        }

        self.mono_scratch.clear();
        if self.in_channels == 1 {
            self.mono_scratch.extend_from_slice(&interleaved[..frames]);
        } else {
            let inv = 1.0 / (self.in_channels as f32);
            self.mono_scratch.reserve(frames);
            for frame in interleaved.chunks_exact(self.in_channels) {
                let sum: f32 = frame.iter().copied().sum();
                self.mono_scratch.push(sum * inv);
            }
        }

        if self.in_rate == VOICE_SAMPLE_RATE {
            out_48k_mono.extend_from_slice(&self.mono_scratch);
            if let Some(&last) = self.mono_scratch.last() {
                self.prev_sample = last;
                self.has_prev = true;
            }
            return;
        }

        if !self.has_prev {
            self.prev_sample = self.mono_scratch[0];
            self.has_prev = true;
        }

        let step = f64::from(self.in_rate) / f64::from(VOICE_SAMPLE_RATE);
        let total_in = self.mono_scratch.len();
        let prev = self.prev_sample;
        let sample_at = |idx: usize| -> f32 {
            if idx == 0 {
                prev
            } else {
                self.mono_scratch[(idx - 1).min(total_in - 1)]
            }
        };

        while self.phase < total_in as f64 {
            let idx = self.phase.floor() as usize;
            let frac = (self.phase - (idx as f64)) as f32;
            let a = sample_at(idx);
            let b = sample_at(idx + 1);
            out_48k_mono.push(a + (b - a) * frac);
            self.phase += step;
        }

        self.phase -= total_in as f64;
        self.prev_sample = self.mono_scratch[total_in - 1];
    }
}

/// First-order 80 Hz high-pass filter removing DC offset, desk thumps, and low-frequency rumble.
#[derive(Debug, Clone, Default)]
pub struct HighPassFilter80Hz {
    prev_in: f32,
    prev_out: f32,
}

impl HighPassFilter80Hz {
    /// Alpha coefficient for `fc = 80 Hz` at `fs = 48,000 Hz`: `RC / (RC + dt)`.
    const ALPHA: f32 = 0.989_635;

    /// Filters `samples` in-place.
    pub fn process_in_place(&mut self, samples: &mut [f32]) {
        for sample in samples.iter_mut() {
            let x = *sample;
            let y = Self::ALPHA * (self.prev_out + x - self.prev_in);
            self.prev_in = x;
            self.prev_out = y;
            *sample = y;
        }
    }
}

/// Pure-Rust `RNNoise` denoiser (`nnnoiseless`) processing 20 ms 48 kHz mono frames in two exact
/// 10 ms (480-sample) blocks.
pub struct VoiceDenoiser {
    state: Box<DenoiseState<'static>>,
    in_block: Vec<f32>,
    out_block: Vec<f32>,
}

impl Default for VoiceDenoiser {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceDenoiser {
    /// Allocates and initializes a fresh `RNNoise` state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DenoiseState::new(),
            in_block: vec![0.0; DenoiseState::FRAME_SIZE],
            out_block: vec![0.0; DenoiseState::FRAME_SIZE],
        }
    }

    /// Denoises a 20 ms 48 kHz mono frame (`960` samples in `[-1.0, 1.0]`) in-place and returns the
    /// maximum neural speech probability (`0.0..=1.0`) reported across the two 10 ms sub-frames.
    pub fn process_frame_20ms(&mut self, frame: &mut [f32; VOICE_FRAME_SAMPLES_20MS]) -> f32 {
        let mut max_vad = 0.0f32;
        for chunk in frame.as_chunks_mut::<{ DenoiseState::FRAME_SIZE }>().0 {
            for (dst, &src) in self.in_block.iter_mut().zip(chunk.iter()) {
                *dst = (src * RNNOISE_SCALE).clamp(-RNNOISE_SCALE, RNNOISE_SCALE - 1.0);
            }
            let vad = self
                .state
                .process_frame(&mut self.out_block, &self.in_block);
            if vad.is_finite() {
                max_vad = max_vad.max(vad);
            }
            for (dst, &src) in chunk.iter_mut().zip(self.out_block.iter()) {
                let scaled = src / RNNOISE_SCALE;
                *dst = if scaled.is_finite() {
                    scaled.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
            }
        }
        max_vad
    }
}

/// Result of evaluating a single 20 ms microphone frame through [`VoiceGateState`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceGateDecision {
    /// Whether this frame should be encoded and transmitted to the room.
    pub should_transmit: bool,
    /// Measured RMS level of the frame in `dBFS`.
    pub level_db: f32,
    /// Normalized level in `[0.0, 1.0]` for the live UI meter.
    pub meter_fraction: f32,
}

/// Parameters evaluated by [`VoiceGateState::evaluate`] for each 20 ms microphone frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceGateInputs {
    /// Active input mode (`VoiceActivity` or `PushToTalk`).
    pub mode: VoiceActivationMode,
    /// VAD sensitivity threshold in `dBFS` (`-70..=-10`).
    pub vad_threshold_db: i32,
    /// Whether the local microphone is muted.
    pub muted: bool,
    /// Whether local output is deafened (always blocks transmission).
    pub deafened: bool,
    /// Whether the Push-to-Talk key is currently held.
    pub ptt_held: bool,
}

/// Stateful Voice Activity Detection (VAD) and Push-to-Talk (PTT) transmission gate with smooth
/// release hangover.
#[derive(Debug, Default)]
pub struct VoiceGateState {
    last_active_at: Option<Instant>,
}

impl VoiceGateState {
    /// Evaluates whether a 20 ms mono frame should transmit given current mode, threshold, mute,
    /// deafen, and Push-to-Talk key state.
    #[must_use]
    pub fn evaluate(
        &mut self,
        samples: &[f32],
        inputs: VoiceGateInputs,
        now: Instant,
    ) -> VoiceGateDecision {
        let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
        let rms = if samples.is_empty() {
            0.0
        } else {
            (sum_sq / (samples.len() as f32)).sqrt()
        };
        let level_db = rms_to_dbfs(rms);
        let meter_fraction = db_to_meter_fraction(level_db);

        if inputs.muted || inputs.deafened {
            self.last_active_at = None;
            return VoiceGateDecision {
                should_transmit: false,
                level_db,
                meter_fraction,
            };
        }

        let should_transmit = match inputs.mode {
            VoiceActivationMode::PushToTalk => {
                if inputs.ptt_held {
                    self.last_active_at = Some(now);
                    true
                } else {
                    self.last_active_at
                        .is_some_and(|prev| now.saturating_duration_since(prev) < PTT_HANGOVER)
                }
            }
            VoiceActivationMode::VoiceActivity => {
                if level_db >= (inputs.vad_threshold_db as f32) {
                    self.last_active_at = Some(now);
                    true
                } else {
                    self.last_active_at
                        .is_some_and(|prev| now.saturating_duration_since(prev) < VAD_HANGOVER)
                }
            }
        };

        VoiceGateDecision {
            should_transmit,
            level_db,
            meter_fraction,
        }
    }
}

/// Mono 48 kHz Opus VOIP encoder tuned for low-latency speech with in-band FEC.
pub struct OpusVoiceEncoder {
    encoder: OpusEncoder,
    out_buf: Vec<u8>,
}

impl OpusVoiceEncoder {
    /// Initializes a 48 kHz mono `Application::Voip` Opus encoder at 48 kbps with in-band FEC.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if `libopus` encoder creation fails.
    pub fn new() -> Result<Self, MediaError> {
        let mut encoder = OpusEncoder::new(SampleRate::Hz48000, Channels::Mono, Application::Voip)
            .map_err(|e| MediaError::Codec(format!("Opus VOIP encoder init failed: {e}")))?;
        let _ = encoder.set_bitrate(Bitrate::BitsPerSecond(VOICE_BITRATE_BPS));
        let _ = encoder.set_inband_fec(true);
        let _ = encoder.set_packet_loss_perc(5);
        Ok(Self {
            encoder,
            out_buf: vec![0u8; 2000],
        })
    }

    /// Encodes a 20 ms 48 kHz mono PCM frame (`960` `f32` samples) into an Opus packet.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if `samples.len() != 960` or Opus encoding fails.
    pub fn encode_frame(&mut self, samples: &[f32]) -> Result<Vec<u8>, MediaError> {
        if samples.len() != VOICE_FRAME_SAMPLES_20MS {
            return Err(MediaError::Codec(format!(
                "Opus 20ms mono voice frame requires {VOICE_FRAME_SAMPLES_20MS} f32 samples, got {}",
                samples.len()
            )));
        }
        let len = self
            .encoder
            .encode_float(samples, &mut self.out_buf)
            .map_err(|e| MediaError::Codec(format!("Opus VOIP encode_float failed: {e}")))?;
        Ok(self.out_buf[..len].to_vec())
    }
}

/// Live mutable voice settings applied immediately to an active [`LocalVoiceSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceRuntimeSettings {
    /// Preferred microphone device name (`None` = OS default).
    pub input_device: Option<String>,
    /// Voice Activity vs. Push-to-Talk mode.
    pub activation_mode: VoiceActivationMode,
    /// VAD threshold in `dBFS` (`-70..=-10`).
    pub vad_threshold_db: i32,
    /// Enables or bypasses `RNNoise` noise suppression.
    pub noise_suppression: bool,
    /// Input gain percentage (`0..=200`).
    pub input_gain_pct: u32,
    /// Local self-mute toggle.
    pub muted: bool,
    /// Local self-deafen toggle (implies muted).
    pub deafened: bool,
}

impl VoiceRuntimeSettings {
    /// Constructs runtime settings from persisted [`AppConfig`].
    #[must_use]
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            input_device: config.voice_input_device.clone(),
            activation_mode: config.voice_activation_mode,
            vad_threshold_db: config.voice_vad_threshold_db.clamp(-70, -10),
            noise_suppression: config.voice_noise_suppression,
            input_gain_pct: config.voice_input_gain_pct.clamp(0, 200),
            muted: config.voice_muted || config.voice_deafened,
            deafened: config.voice_deafened,
        }
    }
}

struct InputChunk {
    sample_rate: u32,
    channels: usize,
    samples: Vec<f32>,
}

/// Active local microphone capture, DSP, and optional QUIC voice transmission session.
///
/// When started with `sfu = None`, captures and meters locally (for the Lobby Audio Settings test);
/// when started with `sfu = Some(client)`, transmits encoded Opus VOIP frames to the room.
pub struct LocalVoiceSession {
    cancel: CancellationToken,
    settings: Arc<Mutex<VoiceRuntimeSettings>>,
    device_generation: Arc<AtomicU64>,
    ptt_held: Arc<AtomicBool>,
    local_speaking: Arc<AtomicBool>,
    input_level_bits: Arc<AtomicU32>,
    device_error: Arc<Mutex<Option<String>>>,
}

impl LocalVoiceSession {
    /// Starts microphone capture and voice DSP threads immediately.
    #[must_use]
    pub fn start(sfu: Option<SfuClient>, settings: VoiceRuntimeSettings) -> Self {
        let cancel = CancellationToken::new();
        let settings = Arc::new(Mutex::new(settings));
        let device_generation = Arc::new(AtomicU64::new(0));
        let ptt_held = Arc::new(AtomicBool::new(false));
        let local_speaking = Arc::new(AtomicBool::new(false));
        let input_level_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let device_error = Arc::new(Mutex::new(None));

        let (chunk_tx, chunk_rx) = std_mpsc::sync_channel::<InputChunk>(INPUT_QUEUE_CAPACITY);

        // 1. Dedicated voice DSP + Opus VOIP encode + QUIC send thread
        {
            let cancel_w = cancel.clone();
            let settings_w = Arc::clone(&settings);
            let ptt_w = Arc::clone(&ptt_held);
            let speaking_w = Arc::clone(&local_speaking);
            let level_w = Arc::clone(&input_level_bits);

            let _ = std::thread::Builder::new()
                .name("voice-tx-worker".to_string())
                .spawn(move || {
                    run_voice_tx_worker(
                        &chunk_rx,
                        sfu.as_ref(),
                        &settings_w,
                        &ptt_w,
                        &speaking_w,
                        &level_w,
                        &cancel_w,
                    );
                });
        }

        // 2. Resilient cpal microphone capture supervisor thread
        {
            let cancel_in = cancel.clone();
            let settings_in = Arc::clone(&settings);
            let dev_gen_in = Arc::clone(&device_generation);
            let dev_err_in = Arc::clone(&device_error);

            let _ = std::thread::Builder::new()
                .name("cpal-voice-in".to_string())
                .spawn(move || {
                    if let Err(payload) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_voice_input_supervisor(
                                &chunk_tx,
                                &settings_in,
                                &dev_gen_in,
                                &dev_err_in,
                                &cancel_in,
                            );
                        }))
                    {
                        let msg = payload
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unknown panic payload");
                        error!("cpal voice input supervisor panicked: {msg}");
                    }
                });
        }

        Self {
            cancel,
            settings,
            device_generation,
            ptt_held,
            local_speaking,
            input_level_bits,
            device_error,
        }
    }

    /// Updates live voice settings, triggering an immediate microphone hot-swap if `input_device`
    /// changed.
    pub fn update_settings(&self, mut next: VoiceRuntimeSettings) {
        next.input_device = next
            .input_device
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        next.vad_threshold_db = next.vad_threshold_db.clamp(-70, -10);
        next.input_gain_pct = next.input_gain_pct.clamp(0, 200);
        if next.deafened {
            next.muted = true;
        }
        let mut guard = self.settings.lock();
        let device_changed = guard.input_device != next.input_device;
        *guard = next;
        drop(guard);
        if device_changed {
            self.device_generation.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Updates whether the Push-to-Talk key is currently held.
    pub fn set_ptt_held(&self, held: bool) {
        self.ptt_held.store(held, Ordering::Release);
    }

    /// Returns `true` when the local microphone is actively transmitting voice.
    #[must_use]
    pub fn is_speaking(&self) -> bool {
        self.local_speaking.load(Ordering::Acquire)
    }

    /// Returns the latest normalized live microphone input level (`0.0..=1.0`).
    #[must_use]
    pub fn input_level_normalized(&self) -> f32 {
        f32::from_bits(self.input_level_bits.load(Ordering::Acquire))
    }

    /// Returns the most recent microphone open error if no input device is currently available.
    #[must_use]
    pub fn device_error(&self) -> Option<String> {
        self.device_error.lock().clone()
    }

    /// Stops background microphone capture and DSP threads cleanly.
    pub fn stop(&self) {
        self.cancel.cancel();
        self.local_speaking.store(false, Ordering::Release);
        self.input_level_bits
            .store(0.0f32.to_bits(), Ordering::Release);
    }
}

impl Drop for LocalVoiceSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_voice_tx_worker(
    chunk_rx: &std_mpsc::Receiver<InputChunk>,
    sfu: Option<&SfuClient>,
    settings: &Mutex<VoiceRuntimeSettings>,
    ptt_held: &AtomicBool,
    local_speaking: &AtomicBool,
    input_level_bits: &AtomicU32,
    cancel: &CancellationToken,
) {
    let mut resampler = MonoInputResampler::new(1, VOICE_SAMPLE_RATE);
    let mut hpf = HighPassFilter80Hz::default();
    let mut denoiser = VoiceDenoiser::new();
    let mut gate = VoiceGateState::default();
    let mut encoder = sfu.and_then(|_| match OpusVoiceEncoder::new() {
        Ok(enc) => Some(enc),
        Err(err) => {
            warn!("Failed initializing Opus VOIP encoder: {err}");
            None
        }
    });

    let mut pcm_accum: Vec<f32> = Vec::with_capacity(VOICE_FRAME_SAMPLES_20MS * 4);
    let mut frame_buf = [0.0f32; VOICE_FRAME_SAMPLES_20MS];
    let mut audio_seq: u32 = 1;
    let mut timestamp_ms: u32 = 0;

    while !cancel.is_cancelled() {
        let chunk = match chunk_rx.recv_timeout(POLL_INTERVAL) {
            Ok(c) => c,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                // Decay meter & speaking indicator smoothly when microphone stream is offline.
                let prev = f32::from_bits(input_level_bits.load(Ordering::Acquire));
                if prev > 0.001 {
                    input_level_bits.store((prev * 0.5).to_bits(), Ordering::Release);
                } else {
                    input_level_bits.store(0.0f32.to_bits(), Ordering::Release);
                }
                local_speaking.store(false, Ordering::Release);
                continue;
            }
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        };

        if resampler.format() != (chunk.channels, chunk.sample_rate) {
            resampler = MonoInputResampler::new(chunk.channels, chunk.sample_rate);
            pcm_accum.clear();
        }
        resampler.push_interleaved(&chunk.samples, &mut pcm_accum);

        let mut offset = 0usize;
        while pcm_accum.len().saturating_sub(offset) >= VOICE_FRAME_SAMPLES_20MS {
            if cancel.is_cancelled() {
                break;
            }
            frame_buf.copy_from_slice(&pcm_accum[offset..offset + VOICE_FRAME_SAMPLES_20MS]);
            offset += VOICE_FRAME_SAMPLES_20MS;

            let cfg = settings.lock().clone();
            hpf.process_in_place(&mut frame_buf);

            let gain = (cfg.input_gain_pct as f32) / 100.0;
            if (gain - 1.0).abs() > 1e-4 {
                for s in &mut frame_buf {
                    let v = *s * gain;
                    *s = if v > 0.95 || v < -0.95 { v.tanh() } else { v };
                }
            }

            if cfg.noise_suppression {
                let _ = denoiser.process_frame_20ms(&mut frame_buf);
            }

            let held = ptt_held.load(Ordering::Acquire);
            let decision = gate.evaluate(
                &frame_buf,
                VoiceGateInputs {
                    mode: cfg.activation_mode,
                    vad_threshold_db: cfg.vad_threshold_db,
                    muted: cfg.muted,
                    deafened: cfg.deafened,
                    ptt_held: held,
                },
                Instant::now(),
            );

            input_level_bits.store(decision.meter_fraction.to_bits(), Ordering::Release);
            let transmitting = decision.should_transmit && sfu.is_some();
            local_speaking.store(transmitting, Ordering::Release);

            if transmitting && let (Some(client), Some(enc)) = (sfu, encoder.as_mut()) {
                match enc.encode_frame(&frame_buf) {
                    Ok(opus_bytes) => {
                        let hdr = AudioPacketHeader {
                            sender_id: client.local_peer_id(),
                            audio_seq,
                            timestamp_ms,
                            flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
                        };
                        audio_seq = audio_seq.wrapping_add(1);
                        timestamp_ms = timestamp_ms.wrapping_add(20);
                        if client.send_audio_packet(&hdr, &opus_bytes).is_err() {
                            break;
                        }
                    }
                    Err(err) => debug!("Opus VOIP encode warning: {err}"),
                }
            }
        }
        if offset > 0 {
            pcm_accum.drain(..offset);
        }
    }

    local_speaking.store(false, Ordering::Release);
    input_level_bits.store(0.0f32.to_bits(), Ordering::Release);
}

fn resolve_input_device(host: &cpal::Host, preferred: Option<&str>) -> Option<cpal::Device> {
    if let Some(target_name) = preferred
        && let Ok(mut devices) = host.input_devices()
        && let Some(found) =
            devices.find(|d| d.name().is_ok_and(|n| n.trim() == target_name.trim()))
    {
        return Some(found);
    }
    host.default_input_device()
}

fn build_typed_input_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    chunk_tx: std_mpsc::SyncSender<InputChunk>,
    errored: Arc<AtomicBool>,
) -> Result<cpal::Stream, MediaError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let sample_rate = config.sample_rate.0;
    let channels = config.channels.max(1) as usize;
    device
        .build_input_stream(
            config,
            move |data: &[T], _: &cpal::InputCallbackInfo| {
                let samples: Vec<f32> = data.iter().copied().map(f32::from_sample).collect();
                let _ = chunk_tx.try_send(InputChunk {
                    sample_rate,
                    channels,
                    samples,
                });
            },
            move |err| {
                errored.store(true, Ordering::Release);
                warn!("cpal voice input stream error: {err}");
            },
            None,
        )
        .map_err(|err| MediaError::AudioCapture(format!("build_input_stream failed: {err}")))
}

fn open_input_stream(
    host: &cpal::Host,
    preferred: Option<&str>,
    chunk_tx: &std_mpsc::SyncSender<InputChunk>,
) -> Result<(cpal::Stream, Option<String>, Arc<AtomicBool>), MediaError> {
    let device = resolve_input_device(host, preferred).ok_or_else(|| {
        MediaError::AudioCapture("No microphone input device available".to_string())
    })?;
    let device_name = device.name().ok();

    let (config, sample_format) = match device.default_input_config() {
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
                channels: 1,
                sample_rate: cpal::SampleRate(VOICE_SAMPLE_RATE),
                buffer_size: cpal::BufferSize::Default,
            },
            SampleFormat::F32,
        ),
    };

    let errored = Arc::new(AtomicBool::new(false));
    let stream = match sample_format {
        SampleFormat::F32 => build_typed_input_stream::<f32>(
            &device,
            &config,
            chunk_tx.clone(),
            Arc::clone(&errored),
        )?,
        SampleFormat::I16 => build_typed_input_stream::<i16>(
            &device,
            &config,
            chunk_tx.clone(),
            Arc::clone(&errored),
        )?,
        SampleFormat::U16 => build_typed_input_stream::<u16>(
            &device,
            &config,
            chunk_tx.clone(),
            Arc::clone(&errored),
        )?,
        SampleFormat::I32 => build_typed_input_stream::<i32>(
            &device,
            &config,
            chunk_tx.clone(),
            Arc::clone(&errored),
        )?,
        SampleFormat::F64 => build_typed_input_stream::<f64>(
            &device,
            &config,
            chunk_tx.clone(),
            Arc::clone(&errored),
        )?,
        other => {
            warn!(
                format = %other,
                "Unsupported cpal input sample format; attempting f32 fallback"
            );
            build_typed_input_stream::<f32>(
                &device,
                &config,
                chunk_tx.clone(),
                Arc::clone(&errored),
            )?
        }
    };

    stream.play().map_err(|err| {
        MediaError::AudioCapture(format!("cpal input stream.play() failed: {err}"))
    })?;

    info!(
        device = device_name.as_deref().unwrap_or("<unnamed>"),
        sample_rate = config.sample_rate.0,
        channels = config.channels,
        format = %sample_format,
        "Opened cpal microphone input stream"
    );

    Ok((stream, device_name, errored))
}

fn sleep_until_or_cancel(duration: Duration, cancel: &CancellationToken) -> bool {
    let deadline = Instant::now() + duration;
    while !cancel.is_cancelled() {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
    }
    true
}

fn run_voice_input_supervisor(
    chunk_tx: &std_mpsc::SyncSender<InputChunk>,
    settings: &Mutex<VoiceRuntimeSettings>,
    device_generation: &Arc<AtomicU64>,
    device_error: &Mutex<Option<String>>,
    cancel: &CancellationToken,
) {
    #[cfg(target_os = "linux")]
    if run_linux_pipewire_mic_supervisor(
        chunk_tx,
        settings,
        device_generation,
        device_error,
        cancel,
    ) {
        return;
    }

    #[cfg(target_os = "windows")]
    let _com_guard = crate::media::audio_out::WindowsComMtaGuard::enter();

    let host = cpal::default_host();
    let mut retry_backoff = INITIAL_RETRY_BACKOFF;
    let mut last_open_warn: Option<Instant> = None;

    while !cancel.is_cancelled() {
        let active_gen = device_generation.load(Ordering::Acquire);
        let preferred = settings.lock().input_device.clone();

        let (stream, active_name, errored) =
            match open_input_stream(&host, preferred.as_deref(), chunk_tx) {
                Ok(opened) => {
                    retry_backoff = INITIAL_RETRY_BACKOFF;
                    last_open_warn = None;
                    *device_error.lock() = None;
                    opened
                }
                Err(err) => {
                    *device_error.lock() = Some(err.to_string());
                    if last_open_warn.is_none_or(|prev| prev.elapsed() >= OPEN_WARN_INTERVAL) {
                        warn!(
                            retry_ms = retry_backoff.as_millis(),
                            "Failed opening microphone input stream (will retry): {err}"
                        );
                        last_open_warn = Some(Instant::now());
                    }
                    if sleep_until_or_cancel(retry_backoff, cancel) {
                        return;
                    }
                    retry_backoff = (retry_backoff * 2).min(MAX_RETRY_BACKOFF);
                    continue;
                }
            };

        let mut last_device_check = Instant::now();
        while !cancel.is_cancelled() {
            std::thread::sleep(POLL_INTERVAL);
            if cancel.is_cancelled() {
                break;
            }
            if device_generation.load(Ordering::Acquire) != active_gen {
                info!("Preferred microphone device updated; rebuilding input stream");
                break;
            }
            if errored.load(Ordering::Acquire) {
                warn!("Microphone input stream reported runtime error; rebuilding stream");
                break;
            }
            if last_device_check.elapsed() >= DEVICE_CHECK_INTERVAL {
                last_device_check = Instant::now();
                let current_target =
                    resolve_input_device(&host, preferred.as_deref()).and_then(|d| d.name().ok());
                if let (Some(active), Some(current)) =
                    (active_name.as_deref(), current_target.as_deref())
                    && active != current
                {
                    info!(
                        previous_device = active,
                        new_device = current,
                        "Active microphone device changed; rebuilding input stream"
                    );
                    break;
                }
            }
        }
        drop(stream);
    }
}

#[cfg(target_os = "linux")]
fn run_linux_pipewire_mic_supervisor(
    chunk_tx: &std_mpsc::SyncSender<InputChunk>,
    settings: &Mutex<VoiceRuntimeSettings>,
    device_generation: &Arc<AtomicU64>,
    device_error: &Mutex<Option<String>>,
    cancel: &CancellationToken,
) -> bool {
    let mut consecutive_errors = 0u32;
    while !cancel.is_cancelled() {
        let active_gen = device_generation.load(Ordering::Acquire);
        let preferred = settings.lock().input_device.clone();
        let tx_clone = chunk_tx.clone();
        *device_error.lock() = None;

        match crate::media::audio_lin::run_pipewire_mic_stream(
            preferred.as_deref(),
            move |samples| {
                let _ = tx_clone.try_send(InputChunk {
                    sample_rate: VOICE_SAMPLE_RATE,
                    channels: 1,
                    samples,
                });
            },
            device_generation,
            active_gen,
            cancel,
        ) {
            Ok(()) => {
                consecutive_errors = 0;
            }
            Err(err) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors >= 2 {
                    warn!(
                        "PipeWire microphone capture unavailable ({err}); falling back to cpal/ALSA input"
                    );
                    return false;
                }
                debug!("PipeWire microphone open attempt failed (retrying): {err}");
                if sleep_until_or_cancel(INITIAL_RETRY_BACKOFF, cancel) {
                    return true;
                }
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::audio_out::OpusAudioDecoder;

    mod voice_dsp {
        use super::*;

        #[test]
        fn resamples_44100_and_16000_mono_input_to_exact_48khz_frames() {
            for in_rate in [16_000u32, 44_100, 48_000, 96_000] {
                let mut resampler = MonoInputResampler::new(2, in_rate);
                let chunk_frames = (in_rate / 100) as usize; // 10 ms stereo input blocks
                let stereo_chunk = vec![0.4f32; chunk_frames * 2];
                let mut out = Vec::new();

                // Feed 1.0 full second (100 × 10 ms blocks).
                for _ in 0..100 {
                    resampler.push_interleaved(&stereo_chunk, &mut out);
                }

                let expected = VOICE_SAMPLE_RATE as usize;
                let diff = out.len().abs_diff(expected);
                assert!(
                    diff <= 2,
                    "input rate {in_rate} Hz produced {} 48 kHz samples in 1 s, expected ~{expected}",
                    out.len()
                );
                assert!(
                    out.iter().all(|&s| (s - 0.4).abs() < 0.01),
                    "constant 0.4 stereo signal should downmix and resample cleanly at {in_rate} Hz"
                );
            }
        }

        #[test]
        fn denoiser_processes_960_sample_frame_without_nan_or_clipping() {
            let mut denoiser = VoiceDenoiser::new();
            let mut frame = [0.0f32; VOICE_FRAME_SAMPLES_20MS];
            for (i, sample) in frame.iter_mut().enumerate() {
                let t = (i as f32) / (VOICE_SAMPLE_RATE as f32);
                *sample = (2.0 * std::f32::consts::PI * 300.0 * t).sin() * 0.35;
            }

            let vad = denoiser.process_frame_20ms(&mut frame);
            assert!(
                (0.0..=1.0).contains(&vad),
                "RNNoise VAD probability must stay in [0, 1], got {vad}"
            );
            assert!(
                frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
                "denoised samples must be finite and within [-1.0, 1.0]"
            );
        }

        #[test]
        fn vad_gate_triggers_above_threshold_and_holds_during_hangover() {
            let mut gate = VoiceGateState::default();
            let t0 = Instant::now();
            let loud = vec![0.2f32; VOICE_FRAME_SAMPLES_20MS]; // ~ -14 dBFS
            let quiet = vec![0.0001f32; VOICE_FRAME_SAMPLES_20MS]; // ~ -80 dBFS

            let vad_inputs = VoiceGateInputs {
                mode: VoiceActivationMode::VoiceActivity,
                vad_threshold_db: -45,
                muted: false,
                deafened: false,
                ptt_held: false,
            };

            let quiet_initial = gate.evaluate(&quiet, vad_inputs, t0);
            assert!(
                !quiet_initial.should_transmit,
                "quiet frame below -45 dB must not open VAD gate"
            );

            let loud_hit = gate.evaluate(&loud, vad_inputs, t0 + Duration::from_millis(20));
            assert!(
                loud_hit.should_transmit,
                "loud frame above -45 dB must open VAD gate"
            );

            let during_hangover =
                gate.evaluate(&quiet, vad_inputs, t0 + Duration::from_millis(200));
            assert!(
                during_hangover.should_transmit,
                "VAD gate must stay open during 300 ms release hangover"
            );

            let after_hangover = gate.evaluate(&quiet, vad_inputs, t0 + Duration::from_millis(400));
            assert!(
                !after_hangover.should_transmit,
                "VAD gate must close once hangover expires"
            );
        }

        #[test]
        fn ptt_gate_transmits_only_while_key_held_and_during_hangover() {
            let mut gate = VoiceGateState::default();
            let t0 = Instant::now();
            let loud = vec![0.25f32; VOICE_FRAME_SAMPLES_20MS];
            let base = VoiceGateInputs {
                mode: VoiceActivationMode::PushToTalk,
                vad_threshold_db: -45,
                muted: false,
                deafened: false,
                ptt_held: false,
            };

            let released = gate.evaluate(&loud, base, t0);
            assert!(
                !released.should_transmit,
                "PTT must not transmit when key is not held, even with loud mic input"
            );
            assert!(
                released.meter_fraction > 0.5,
                "live meter must still reflect mic input while PTT key is released"
            );

            let held = gate.evaluate(
                &loud,
                VoiceGateInputs {
                    ptt_held: true,
                    ..base
                },
                t0 + Duration::from_millis(20),
            );
            assert!(held.should_transmit, "PTT must transmit while key is held");

            let muted = gate.evaluate(
                &loud,
                VoiceGateInputs {
                    muted: true,
                    ptt_held: true,
                    ..base
                },
                t0 + Duration::from_millis(40),
            );
            assert!(
                !muted.should_transmit,
                "self-mute must override Push-to-Talk"
            );
        }

        #[test]
        fn opus_voice_encoder_roundtrips_mono_frame_through_stereo_decoder() {
            let mut encoder = OpusVoiceEncoder::new().expect("init Opus VOIP encoder");
            let mut decoder = OpusAudioDecoder::new().expect("init Opus stereo decoder");

            let mut mono = [0.0f32; VOICE_FRAME_SAMPLES_20MS];
            for (i, sample) in mono.iter_mut().enumerate() {
                let t = (i as f32) / (VOICE_SAMPLE_RATE as f32);
                *sample = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.4;
            }

            let packet = encoder.encode_frame(&mono).expect("encode mono voice");
            assert!(
                !packet.is_empty(),
                "Opus VOIP encoder must emit non-empty packet bytes"
            );

            let decoded_stereo = decoder
                .decode_packet(&packet)
                .expect("stereo Opus decoder must decode mono VOIP packets natively");
            assert_eq!(
                decoded_stereo.len(),
                VOICE_FRAME_SAMPLES_20MS * 2,
                "decoded stereo 20 ms frame must contain 1,920 interleaved f32 samples"
            );
        }
    }
}
