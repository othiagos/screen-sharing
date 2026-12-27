//! Windows WASAPI system loopback and per-application process-loopback audio capture.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{from_mut, from_ref, null_mut};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use shared_protocol::AudioCaptureMode;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Foundation::{CloseHandle, E_FAIL, HANDLE, S_OK, WAIT_OBJECT_0},
        Media::{
            Audio::{
                AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
                IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
                IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
                IMMDeviceEnumerator, MMDeviceEnumerator,
                PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX, eConsole, eRender,
            },
            Multimedia::WAVE_FORMAT_IEEE_FLOAT,
        },
        System::{
            Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
            },
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::VT_BLOB,
        },
    },
    core::{GUID, IUnknown, Interface, PROPVARIANT, Result as WinResult, implement},
};

use crate::media::traits::{AudioCapturer, MediaError, RawAudioFrame};

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationCompletionHandler {
    tx: std_mpsc::SyncSender<WinResult<IAudioClient>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationCompletionHandler_Impl {
    fn ActivateCompleted(
        &self,
        activate_operation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> WinResult<()> {
        let result = (|| {
            let op = activate_operation.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            let mut activate_result = S_OK;
            let mut activated_interface: Option<IUnknown> = None;
            // SAFETY: `op` is a valid WinRT/COM interface pointer provided by Windows during
            // activation completion, and both out-parameters point to initialized stack locals.
            unsafe {
                op.GetActivateResult(&mut activate_result, &mut activated_interface)?;
            }
            activate_result.ok()?;
            let unknown = activated_interface.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
            unknown.cast::<IAudioClient>()
        })();

        let _ = self.tx.send(result);
        Ok(())
    }
}

/// Windows 10 (Build 2004+) & Windows 11 WASAPI Process-Isolated and System Global audio capturer.
#[derive(Debug, Clone, Default)]
pub struct WindowsAudioCapturer;

impl WindowsAudioCapturer {
    /// Creates a new [`WindowsAudioCapturer`].
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl AudioCapturer for WindowsAudioCapturer {
    fn start_capture(
        &self,
        mode: AudioCaptureMode,
        tx: mpsc::Sender<RawAudioFrame>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        self.start_capture_with_warnings(mode, tx, None, cancel)
    }

    fn start_capture_with_warnings(
        &self,
        mode: AudioCaptureMode,
        tx: mpsc::Sender<RawAudioFrame>,
        warning_tx: Option<mpsc::UnboundedSender<String>>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        if matches!(mode, AudioCaptureMode::None) {
            return Ok(());
        }

        std::thread::Builder::new()
            .name("wasapi-audio-capture".to_string())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_wasapi_capture_loop(mode, &tx, warning_tx.as_ref(), &cancel)
                }));
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => warn!("WASAPI audio capture loop exited: {err}"),
                    Err(_) => warn!("WASAPI audio capture thread caught panic"),
                }
            })
            .map_err(|e| {
                MediaError::AudioCapture(format!("Failed to spawn WASAPI capture thread: {e}"))
            })?;

        Ok(())
    }
}

fn explicit_48khz_stereo_float_format() -> WAVEFORMATEX {
    let channels = RawAudioFrame::CHANNELS;
    let sample_rate = RawAudioFrame::SAMPLE_RATE;
    let bits_per_sample = 32u16;
    let block_align = channels * (bits_per_sample / 8);
    let avg_bytes_per_sec = sample_rate * u32::from(block_align);

    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: avg_bytes_per_sec,
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

fn activate_process_loopback_client(pid: u32) -> Result<IAudioClient, MediaError> {
    if pid == 0 {
        return Err(MediaError::AudioCapture(
            "Target window PID is 0; process loopback requires a valid process ID".to_string(),
        ));
    }

    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: windows::Win32::Media::Audio::AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };

    // IMPORTANT: `PROPVARIANT`'s `Drop` implementation calls `PropVariantClear`, which calls
    // `CoTaskMemFree` on `blob.pBlobData` when `vt == VT_BLOB`. Because `activation_params`
    // lives on the stack, allowing `PROPVARIANT::drop` to run corrupts the Windows heap
    // (`STATUS_HEAP_CORRUPTION` 0xC0000374) and crashes the process!
    // Wrapping in `ManuallyDrop` ensures `PropVariantClear` is never called on stack memory.
    let mut prop_variant = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: `PROPVARIANT` on 64-bit Windows is 8-byte aligned (24 bytes total = 3 × `u64`),
    // with `vt` (`u16`) at offset 0, `blob.cbSize` (`u32`) at offset 8 (`+1` `u64`), and
    // `blob.pBlobData` (`*mut c_void`) at offset 16 (`+2` `u64`). `activation_params` outlives
    // `ActivateAudioInterfaceAsync` and `ManuallyDrop` suppresses `PropVariantClear`.
    unsafe {
        let base = from_mut(&mut *prop_variant).cast::<u64>();
        *base.cast::<u16>() = VT_BLOB.0;
        *base.add(1).cast::<u32>() = size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        *base.add(2).cast::<*mut c_void>() = from_mut(&mut activation_params).cast();
    }

    let (tx, rx) = std_mpsc::sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler =
        ActivationCompletionHandler { tx }.into();

    // SAFETY: COM is initialized as MTA on this thread; `prop_variant` points to live stack
    // `activation_params` and `handler` stays alive while `_operation` runs.
    let _operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            from_ref::<GUID>(&IAudioClient::IID),
            Some(from_ref(&*prop_variant)),
            &handler,
        )
    }
    .map_err(|e| MediaError::AudioCapture(format!("ActivateAudioInterfaceAsync failed: {e}")))?;

    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|e| MediaError::AudioCapture(format!("WASAPI activation timeout: {e}")))?
        .map_err(|e| MediaError::AudioCapture(format!("WASAPI activation error: {e}")))
}

fn activate_system_loopback_client() -> Result<IAudioClient, MediaError> {
    // SAFETY: COM MTA is initialized on this capture thread; MMDeviceEnumerator and
    // GetDefaultAudioEndpoint return ref-counted COM interfaces managed by `windows-rs`.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| MediaError::AudioCapture(format!("CoCreateInstance failed: {e}")))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| {
                MediaError::AudioCapture(format!("GetDefaultAudioEndpoint failed: {e}"))
            })?;
        device
            .Activate::<IAudioClient>(CLSCTX_ALL, None)
            .map_err(|e| MediaError::AudioCapture(format!("Device Activate failed: {e}")))
    }
}

fn run_wasapi_capture_loop(
    mode: AudioCaptureMode,
    tx: &mpsc::Sender<RawAudioFrame>,
    warning_tx: Option<&mpsc::UnboundedSender<String>>,
    cancel: &CancellationToken,
) -> Result<(), MediaError> {
    // SAFETY: Initializes COM MTA for this dedicated capture thread; paired with `CoUninitialize`
    // after all COM interfaces drop at the end of the closure below.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    let result = (|| -> Result<(), MediaError> {
        let audio_client = match mode {
            AudioCaptureMode::ApplicationOnly { pid } => {
                debug!(pid, "Activating Windows WASAPI Process Loopback");
                match activate_process_loopback_client(pid) {
                    Ok(client) => client,
                    Err(err) => {
                        warn!(
                            pid,
                            %err,
                            "WASAPI process loopback unavailable; falling back to system global audio"
                        );
                        if let Some(wtx) = warning_tx {
                            let _ = wtx
                                .send(rust_i18n::t!("warnings.audio_fallback_system").into_owned());
                        }
                        activate_system_loopback_client()?
                    }
                }
            }
            AudioCaptureMode::SystemGlobal => {
                debug!("Activating Windows WASAPI System Global Loopback");
                activate_system_loopback_client()?
            }
            AudioCaptureMode::None => return Ok(()),
        };

        // Note: VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK returns E_NOTIMPL on GetMixFormat().
        // Always pass an explicit 48kHz 2-channel float WAVEFORMATEX with AUTOCONVERTPCM.
        let wave_format = explicit_48khz_stereo_float_format();
        let stream_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

        // SAFETY: `audio_client` is a valid initialized `IAudioClient` and `wave_format` is a
        // valid stack `WAVEFORMATEX` describing 48 kHz stereo IEEE float PCM.
        unsafe {
            audio_client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    stream_flags,
                    200_000, // 20ms in 100-ns units
                    0,
                    &wave_format,
                    None,
                )
                .map_err(|e| {
                    MediaError::AudioCapture(format!("IAudioClient::Initialize failed: {e}"))
                })?;
        }

        // SAFETY: Creates an anonymous auto-reset Win32 event closed before exiting this closure.
        let event_handle: HANDLE = unsafe {
            CreateEventW(None, false, false, None)
                .map_err(|e| MediaError::AudioCapture(format!("CreateEventW failed: {e}")))?
        };

        // SAFETY: `event_handle` is a valid Win32 event handle that outlives `audio_client.Stop()`.
        unsafe {
            audio_client
                .SetEventHandle(event_handle)
                .map_err(|e| MediaError::AudioCapture(format!("SetEventHandle failed: {e}")))?;
        }

        // SAFETY: `audio_client` has been successfully initialized and supports `IAudioCaptureClient`.
        let capture_client: IAudioCaptureClient = unsafe {
            audio_client
                .GetService::<IAudioCaptureClient>()
                .map_err(|e| {
                    MediaError::AudioCapture(format!("GetService<IAudioCaptureClient> failed: {e}"))
                })?
        };

        // SAFETY: `audio_client` is initialized and bound to `event_handle`.
        unsafe {
            audio_client.Start().map_err(|e| {
                MediaError::AudioCapture(format!("IAudioClient::Start failed: {e}"))
            })?;
        }

        let mut sample_accum = Vec::with_capacity(RawAudioFrame::TOTAL_SAMPLES_20MS * 2);

        while !cancel.is_cancelled() {
            // SAFETY: `event_handle` is a valid Win32 event handle created above.
            let wait_res = unsafe { WaitForSingleObject(event_handle, 50) };
            if wait_res != WAIT_OBJECT_0 {
                continue;
            }

            loop {
                // SAFETY: `capture_client` is active on this thread until `audio_client.Stop()`.
                let packet_frames = unsafe { capture_client.GetNextPacketSize().unwrap_or(0) };
                if packet_frames == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = null_mut();
                let mut frames_to_read = 0u32;
                let mut flags = 0u32;

                // SAFETY: Out-pointers are valid stack locals; buffer is released before next call.
                let get_buf_res = unsafe {
                    capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut frames_to_read,
                        &mut flags,
                        None,
                        None,
                    )
                };
                if get_buf_res.is_err() {
                    break;
                }

                let total_samples =
                    (frames_to_read as usize) * usize::from(RawAudioFrame::CHANNELS);
                if (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null() {
                    sample_accum.extend(std::iter::repeat_n(0.0f32, total_samples));
                } else {
                    // SAFETY: WASAPI initialized with 32-bit stereo float guarantees `data_ptr` is
                    // valid for `total_samples * size_of::<f32>()` bytes until `ReleaseBuffer`.
                    let raw_bytes = unsafe {
                        std::slice::from_raw_parts(data_ptr, total_samples * size_of::<f32>())
                    };
                    let (chunks, _) = raw_bytes.as_chunks::<4>();
                    sample_accum.extend(chunks.iter().copied().map(f32::from_ne_bytes));
                }

                // SAFETY: Releases the exact `frames_to_read` returned by the paired `GetBuffer`.
                unsafe {
                    let _ = capture_client.ReleaseBuffer(frames_to_read);
                }

                while sample_accum.len() >= RawAudioFrame::TOTAL_SAMPLES_20MS {
                    let chunk: Vec<f32> = sample_accum
                        .drain(..RawAudioFrame::TOTAL_SAMPLES_20MS)
                        .collect();
                    let frame = RawAudioFrame {
                        sample_rate: RawAudioFrame::SAMPLE_RATE,
                        channels: RawAudioFrame::CHANNELS,
                        samples: chunk,
                    };
                    if tx.blocking_send(frame).is_err() {
                        break;
                    }
                }
            }
        }

        // SAFETY: Stops the active audio client and closes `event_handle` once after exiting the loop.
        unsafe {
            let _ = audio_client.Stop();
            let _ = CloseHandle(event_handle);
        }
        Ok(())
    })();

    // SAFETY: Matches the `CoInitializeEx` call at the start of `run_wasapi_capture_loop`, after
    // all COM objects inside `result`'s closure have been dropped.
    unsafe {
        CoUninitialize();
    }
    result
}
