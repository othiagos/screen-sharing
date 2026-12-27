//! Shared media capture/codec traits, pooled pixel buffers, and [`MediaError`].

use std::ops::Deref;
use std::sync::Arc;

use bytes::BytesMut;
use parking_lot::Mutex;
use shared_protocol::{AudioCaptureMode, CaptureTarget, ProtocolError, TargetResolution};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_POOLED_FRAME_BUFFERS: usize = 4;

/// Errors returned by screen capture, audio capture/playback, and video/audio codecs.
#[derive(Debug, Error)]
pub enum MediaError {
    /// Requested monitor or window no longer exists.
    #[error("Capture source not found: {0}")]
    SourceNotFound(String),
    /// User cancelled an interactive OS capture picker (e.g. Wayland portal dialog).
    #[error("Capture cancelled: {0}")]
    Cancelled(String),
    /// Screen or window video capture error.
    #[error("Video capture failed: {0}")]
    VideoCapture(String),
    /// System or per-application audio capture error.
    #[error("Audio capture failed: {0}")]
    AudioCapture(String),
    /// Video or audio encoder/decoder failure.
    #[error("Codec error: {0}")]
    Codec(String),
    /// Local audio playback device or mixer error.
    #[error("Audio playback error: {0}")]
    AudioPlayback(String),
    /// Wire protocol error while framing media packets.
    #[error("Protocol framing error: {0}")]
    Protocol(#[from] ProtocolError),
}

/// Thread-safe reusable pixel buffer pool to eliminate per-frame 8+ MB heap allocations.
#[derive(Debug, Default)]
pub struct FrameBufferPool {
    buffers: Mutex<Vec<Vec<u8>>>,
}

impl FrameBufferPool {
    /// Creates an empty [`FrameBufferPool`].
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Takes a recycled buffer sized exactly to `len` (allocating only when empty or resized).
    #[must_use]
    pub fn take_with_len(&self, len: usize) -> Vec<u8> {
        let mut guard = self.buffers.lock();
        if let Some(pos) = guard.iter().position(|b| b.len() == len) {
            return guard.swap_remove(pos);
        }
        if let Some(mut buf) = guard.pop() {
            buf.resize(len, 0);
            return buf;
        }
        drop(guard);
        vec![0u8; len]
    }

    /// Wraps an owned `Vec<u8>` in a [`SharedFrameBuffer`] bound to this pool.
    #[must_use]
    pub fn wrap(self: &Arc<Self>, buf: Vec<u8>) -> SharedFrameBuffer {
        SharedFrameBuffer {
            data: Some(Arc::new(buf)),
            pool: Some(Arc::clone(self)),
        }
    }

    fn recycle(&self, buf: Vec<u8>) {
        if buf.is_empty() {
            return;
        }
        let mut guard = self.buffers.lock();
        if guard.first().is_some_and(|first| first.len() != buf.len()) {
            guard.clear();
        }
        if guard.len() < MAX_POOLED_FRAME_BUFFERS {
            guard.push(buf);
        }
    }
}

/// Zero-copy shareable frame pixel buffer with automatic recycling back to [`FrameBufferPool`].
#[derive(Debug)]
pub struct SharedFrameBuffer {
    data: Option<Arc<Vec<u8>>>,
    pool: Option<Arc<FrameBufferPool>>,
}

impl SharedFrameBuffer {
    /// Wraps an unpooled owned byte vector into a [`SharedFrameBuffer`].
    #[must_use]
    pub fn from_vec(vec: Vec<u8>) -> Self {
        Self {
            data: Some(Arc::new(vec)),
            pool: None,
        }
    }

    /// Returns the underlying tightly-packed pixel slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.data.as_deref().map_or(&[], Vec::as_slice)
    }

    /// Consumes this handle and returns an owned `Vec<u8>`, moving zero-copy if uniquely owned.
    #[must_use]
    pub fn into_vec_or_clone(mut self) -> Vec<u8> {
        let _ = self.pool.take();
        match self.data.take() {
            Some(arc) => Arc::try_unwrap(arc).unwrap_or_else(|shared| (*shared).clone()),
            None => Vec::new(),
        }
    }
}

impl Clone for SharedFrameBuffer {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            data: self.data.clone(),
            pool: self.pool.clone(),
        }
    }
}

impl Drop for SharedFrameBuffer {
    fn drop(&mut self) {
        if let (Some(arc), Some(pool)) = (self.data.take(), self.pool.take())
            && let Ok(vec) = Arc::try_unwrap(arc)
        {
            pool.recycle(vec);
        }
    }
}

impl Deref for SharedFrameBuffer {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for SharedFrameBuffer {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl From<Vec<u8>> for SharedFrameBuffer {
    fn from(vec: Vec<u8>) -> Self {
        Self::from_vec(vec)
    }
}

/// Human-readable audio input or output device exposed to the settings UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    /// Stable internal identifier persisted in `AppConfig` (e.g. `PipeWire` `node.name` on Linux
    /// or WASAPI endpoint name on Windows).
    pub id: String,
    /// Clean human-friendly display name shown in device dropdowns.
    pub label: String,
}

/// Formats raw `(id, nick, description)` entries (such as `PipeWire` audio nodes) into clean,
/// deduplicated, human-readable [`AudioDeviceInfo`] items sorted by label.
#[must_use]
pub fn format_human_audio_devices(
    raw: &[(String, Option<String>, Option<String>)],
) -> Vec<AudioDeviceInfo> {
    const GENERIC_NICKS: &[&str] = &[
        "analog stereo",
        "analog mono",
        "digital stereo",
        "digital stereo (iec958)",
        "iec958",
        "stereo",
        "mono",
        "output",
        "input",
        "usb audio",
        "hd audio",
        "built-in audio",
    ];

    let mut entries: Vec<(String, String, Option<String>)> = Vec::with_capacity(raw.len());
    for (id, nick, description) in raw {
        let trimmed_id = id.trim();
        if trimmed_id.is_empty()
            || trimmed_id.eq_ignore_ascii_case("null")
            || trimmed_id.eq_ignore_ascii_case("Dummy-Driver")
            || trimmed_id.eq_ignore_ascii_case("Freewheel-Driver")
        {
            continue;
        }
        let clean_nick = nick
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|s| {
                let lower = s.to_ascii_lowercase();
                !GENERIC_NICKS.contains(&lower.as_str())
            });
        let clean_desc = description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let preferred_label = clean_nick.or(clean_desc).unwrap_or(trimmed_id).to_string();
        entries.push((
            trimmed_id.to_string(),
            preferred_label,
            clean_desc.map(str::to_string),
        ));
    }

    // Disambiguate colliding labels using the fuller description when available.
    let mut label_counts = std::collections::HashMap::<String, usize>::new();
    for (_, label, _) in &entries {
        *label_counts.entry(label.to_ascii_lowercase()).or_insert(0) += 1;
    }

    let mut out: Vec<AudioDeviceInfo> = entries
        .into_iter()
        .map(|(id, label, desc)| {
            let final_label = if label_counts
                .get(&label.to_ascii_lowercase())
                .copied()
                .unwrap_or(0)
                > 1
            {
                desc.unwrap_or(label)
            } else {
                label
            };
            AudioDeviceInfo {
                id,
                label: final_label,
            }
        })
        .collect();

    out.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// Filters noisy low-level Linux ALSA virtual plugins (`dsnoop:`, `dmix:`, `plughw:`, `hw:`,
/// `sysdefault:`, `null`, etc.) out of fallback `cpal` device lists and converts remaining entries
/// into human-readable [`AudioDeviceInfo`] items.
#[must_use]
pub fn filter_fallback_cpal_devices(
    raw_names: Vec<String>,
    is_linux: bool,
) -> Vec<AudioDeviceInfo> {
    const LINUX_IGNORED_EXACT: &[&str] = &["null", "default", "pipewire", "pulse", "jack", "oss"];
    const LINUX_IGNORED_PREFIXES: &[&str] = &[
        "hw:",
        "plughw:",
        "dmix:",
        "dsnoop:",
        "sysdefault",
        "surround",
        "front:",
        "rear:",
        "center_lfe:",
        "side:",
        "iec958:",
        "spdif:",
        "hdmi:",
        "usbstream:",
        "speex",
        "upmix",
        "vdownmix",
        "samplerate",
        "lavrate",
        "a52:",
        "dca:",
        "pipewire:",
        "pulse:",
    ];

    let mut out = Vec::new();
    for raw in raw_names {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if is_linux {
            let lower = name.to_ascii_lowercase();
            if LINUX_IGNORED_EXACT.contains(&lower.as_str())
                || LINUX_IGNORED_PREFIXES.iter().any(|p| lower.starts_with(p))
            {
                continue;
            }
            let label = if let Some(card) = name.strip_prefix("default:CARD=") {
                format!("Audio ({card})")
            } else {
                name.to_string()
            };
            out.push(AudioDeviceInfo {
                id: name.to_string(),
                label,
            });
        } else {
            out.push(AudioDeviceInfo {
                id: name.to_string(),
                label: name.to_string(),
            });
        }
    }

    out.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    out.dedup_by(|a, b| a.id == b.id);
    out
}

/// Raw video frame produced by a [`VideoCapturer`] (RGBA or BGRA pixel order).
#[derive(Debug, Clone)]
pub struct RawVideoFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Tightly-packed 4-bytes-per-pixel image buffer.
    pub rgba: SharedFrameBuffer,
    /// `true` when pixels are in BGRA byte order, `false` for RGBA.
    pub is_bgra: bool,
    /// Monotonic capture timestamp in microseconds.
    pub timestamp_us: u64,
}

/// 20 ms stereo PCM frame at 48,000 Hz (960 samples per channel = 1,920 interleaved `f32` samples).
#[derive(Debug, Clone)]
pub struct RawAudioFrame {
    /// PCM sample rate in Hz (always [`Self::SAMPLE_RATE`]).
    pub sample_rate: u32,
    /// Channel count (always [`Self::CHANNELS`]).
    pub channels: u16,
    /// Interleaved `f32` PCM samples.
    pub samples: Vec<f32>,
}

impl RawAudioFrame {
    /// Target Opus/PCM sample rate in Hz.
    pub const SAMPLE_RATE: u32 = 48_000;
    /// Stereo channel count.
    pub const CHANNELS: u16 = 2;
    /// Samples per channel in a 20 ms frame at 48 kHz.
    pub const SAMPLES_PER_CHANNEL_20MS: usize = 960;
    /// Total interleaved `f32` samples per 20 ms stereo frame.
    pub const TOTAL_SAMPLES_20MS: usize =
        Self::SAMPLES_PER_CHANNEL_20MS * (Self::CHANNELS as usize);
}

/// Platform-agnostic video capture boundary (implemented by native OS capturers and test mocks).
pub trait VideoCapturer: Send + Sync + 'static {
    /// Starts capturing frames at `fps` and `resolution`, sending scaled frames to `tx`
    /// until `cancel` is triggered.
    ///
    /// # Errors
    /// Returns [`MediaError`] if the capture source cannot be opened or cancelled by the user.
    fn start_capture(
        &self,
        target: CaptureTarget,
        resolution: TargetResolution,
        fps: u8,
        tx: mpsc::Sender<RawVideoFrame>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError>;
}

/// Platform-agnostic audio capture boundary (implemented by WASAPI/PipeWire capturers and mocks).
pub trait AudioCapturer: Send + Sync + 'static {
    /// Starts capturing 20 ms 48 kHz stereo PCM frames according to `mode`, sending them to `tx`
    /// until `cancel` is triggered.
    ///
    /// # Errors
    /// Returns [`MediaError`] if the capture thread or OS audio backend fails to start.
    fn start_capture(
        &self,
        mode: AudioCaptureMode,
        tx: mpsc::Sender<RawAudioFrame>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError>;

    /// Starts capturing audio and surfaces non-fatal fallback notices via `warning_tx`.
    ///
    /// # Errors
    /// Returns [`MediaError`] if the capture thread or OS audio backend fails to start.
    fn start_capture_with_warnings(
        &self,
        mode: AudioCaptureMode,
        tx: mpsc::Sender<RawAudioFrame>,
        _warning_tx: Option<mpsc::UnboundedSender<String>>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        self.start_capture(mode, tx, cancel)
    }
}

/// Uniform video encoder interface implemented by hardware MFT, tuned `OpenH264`, and `Tile444`.
pub trait VideoEncoder: Send + 'static {
    /// Appends encoded bitstream bytes directly into `out_annex_b` and returns `true` if keyframe.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if pixel conversion or encoding fails.
    fn encode_frame_into(
        &mut self,
        frame: &RawVideoFrame,
        out_annex_b: &mut BytesMut,
    ) -> Result<bool, MediaError>;
    /// Requests that the next encoded frame be emitted as an independently decodable keyframe.
    fn request_keyframe(&mut self);
    /// Updates target and peak VBR bitrate ceilings in bits per second.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if the encoder rejects the bitrate update.
    fn set_bitrate(&mut self, target_bps: u32, max_bps: u32) -> Result<(), MediaError>;
    /// Updates target frame rate in frames per second.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if the encoder rejects the frame-rate update.
    fn set_target_fps(&mut self, _fps: u8) -> Result<(), MediaError> {
        Ok(())
    }
    /// Wire codec flag written into `VideoFrameHeader.flags` (defaults to `VIDEO_FLAG_H264`).
    fn codec_flag(&self) -> u8 {
        shared_protocol::VIDEO_FLAG_H264
    }
    /// Short identifier of the active encoder backend for telemetry and metadata.
    fn backend_name(&self) -> &'static str;
}

/// Uniform H.264 decoder outputting tightly-packed BGRA pixels for direct `RenderImage` upload.
pub trait VideoDecoder: Send + 'static {
    /// Decodes an Annex-B H.264 access unit into `(width, height, bgra_pixels)`.
    ///
    /// # Errors
    /// Returns [`MediaError::Codec`] if the bitstream is corrupted or cannot be decoded.
    fn decode_annex_b_bgra(
        &mut self,
        annex_b: &[u8],
    ) -> Result<Option<(u32, u32, Vec<u8>)>, MediaError>;
    /// Short identifier of the decoder backend.
    fn backend_name(&self) -> &'static str;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_frame_buffer_pool_recycling() {
        let pool = FrameBufferPool::new();
        let len = 640 * 360 * 4;
        let vec = pool.take_with_len(len);
        let ptr_before = vec.as_ptr();
        let shared = pool.wrap(vec);

        // O(1) clone shares the exact same backing allocation without copying
        let cloned = shared.clone();
        assert_eq!(shared.as_ptr(), ptr_before);
        assert_eq!(cloned.as_ptr(), ptr_before);

        // Dropping one handle keeps the buffer alive; dropping the last returns it to the pool
        drop(shared);
        assert!(pool.buffers.lock().is_empty());
        drop(cloned);
        assert_eq!(pool.buffers.lock().len(), 1);

        let reused = pool.take_with_len(len);
        assert_eq!(reused.as_ptr(), ptr_before);
        assert_eq!(reused.len(), len);

        // Changing resolution clears stale-sized buffers instead of hoarding memory
        let small = pool.wrap(vec![1u8; 256]);
        drop(small);
        assert_eq!(pool.buffers.lock().len(), 1);
        let big = pool.wrap(reused);
        drop(big);
        assert_eq!(pool.buffers.lock().len(), 1);
        assert_eq!(pool.buffers.lock()[0].len(), len);
    }

    mod audio_device_labels {
        use super::*;

        #[test]
        fn formats_pipewire_nodes_into_clean_human_labels_and_disambiguates_collisions() {
            let raw = vec![
                (
                    "alsa_output.pci.Speaker".to_string(),
                    Some("Speaker".to_string()),
                    Some("Tiger Lake-LP Audio Controller Speaker".to_string()),
                ),
                (
                    "alsa_output.usb1".to_string(),
                    Some("Analog Stereo".to_string()),
                    Some("HyperX Cloud II Headset".to_string()),
                ),
                (
                    "alsa_output.hdmi1".to_string(),
                    Some("HDMI Output".to_string()),
                    Some("GPU HDMI 1".to_string()),
                ),
                (
                    "alsa_output.hdmi2".to_string(),
                    Some("HDMI Output".to_string()),
                    Some("GPU HDMI 2".to_string()),
                ),
                ("Dummy-Driver".to_string(), None, Some("Dummy".to_string())),
            ];

            let formatted = format_human_audio_devices(&raw);
            let labels: Vec<&str> = formatted.iter().map(|d| d.label.as_str()).collect();
            assert_eq!(
                labels,
                vec![
                    "GPU HDMI 1",
                    "GPU HDMI 2",
                    "HyperX Cloud II Headset",
                    "Speaker",
                ],
                "generic nicks should use description, colliding nicks should disambiguate, and dummy nodes must be dropped"
            );
        }

        #[test]
        fn filters_alsa_virtual_plugins_in_linux_fallback_while_keeping_windows_names() {
            let alsa_raw = vec![
                "null".to_string(),
                "pipewire".to_string(),
                "default".to_string(),
                "sysdefault:CARD=sofhdadsp".to_string(),
                "hw:CARD=sofhdadsp,DEV=0".to_string(),
                "plughw:CARD=sofhdadsp,DEV=0".to_string(),
                "dmix:CARD=sofhdadsp,DEV=0".to_string(),
                "dsnoop:CARD=sofhdadsp,DEV=0".to_string(),
                "default:CARD=sofhdadsp".to_string(),
            ];
            let linux_filtered = filter_fallback_cpal_devices(alsa_raw, true);
            assert_eq!(
                linux_filtered,
                vec![AudioDeviceInfo {
                    id: "default:CARD=sofhdadsp".to_string(),
                    label: "Audio (sofhdadsp)".to_string(),
                }],
                "ALSA virtual plugins like dsnoop/dmix/plughw/hw must be filtered out"
            );

            let win_raw = vec![
                "Speakers (Realtek(R) Audio)".to_string(),
                "Microphone (HyperX Cloud II)".to_string(),
            ];
            let win_filtered = filter_fallback_cpal_devices(win_raw, false);
            assert_eq!(
                win_filtered.len(),
                2,
                "Windows WASAPI human-readable names must be preserved verbatim"
            );
        }
    }
}
