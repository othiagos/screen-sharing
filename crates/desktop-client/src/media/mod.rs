//! Screen/audio capture, hardware and software video codecs, Opus playback mixing, adaptive
//! bitrate control, and media pipelines.

/// Deterministic AIMD adaptive bitrate and FPS controller.
pub mod adaptive;
/// Linux `PipeWire` / `PulseAudio` loopback audio capture backend.
#[cfg(target_os = "linux")]
pub mod audio_lin;
/// Opus audio encoding, jitter-buffered decoding, and CPAL output mixing.
pub mod audio_out;
/// Windows WASAPI system and per-application loopback audio capture backend.
#[cfg(target_os = "windows")]
pub mod audio_win;
/// Linux Wayland `ScreenCast` portal + `PipeWire` video capture backend.
#[cfg(target_os = "linux")]
pub mod capture_lin;
/// Windows DXGI Desktop Duplication and WGC/GDI window capture backend.
#[cfg(target_os = "windows")]
pub mod capture_win;
/// Windows Media Foundation hardware H.264 encoder backend.
#[cfg(target_os = "windows")]
pub mod codec_win;
pub mod mock;
pub mod pipeline;
/// Lossless/near-lossless 4:4:4 dirty-tile video codec for sharp-text mode.
pub mod tile444;
pub mod traits;
/// Video scaling, SIMD color conversion, `OpenH264` codec wrapper, and native capture facade.
pub mod video;
/// Microphone capture, `RNNoise` denoising, VAD/Push-to-Talk gating, and Opus VOIP encoding.
pub mod voice;

use std::sync::Arc;

pub use audio_out::{AudioTrackKind, OpusAudioDecoder, OpusAudioEncoder, PeerAudioMixer};
pub use pipeline::{
    BroadcastStats, DecodedVideoFrame, LocalBroadcastSession, PeerMediaReceiver, PeerVideoStore,
};
pub use traits::{
    AudioCapturer, AudioDeviceInfo, FrameBufferPool, MediaError, RawAudioFrame, RawVideoFrame,
    SharedFrameBuffer, VideoCapturer,
};
pub use voice::{LocalVoiceSession, VoiceRuntimeSettings};

/// Returns the default platform-specific [`AudioCapturer`] implementation.
#[must_use]
pub fn default_os_audio_capturer() -> Arc<dyn AudioCapturer> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(audio_lin::PipeWireAudioCapturer::new())
    }
    #[cfg(target_os = "windows")]
    {
        Arc::new(audio_win::WindowsAudioCapturer::new())
    }
}
