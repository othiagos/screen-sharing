//! Windows GPU screen & window capture via DXGI Desktop Duplication, `Windows.Graphics.Capture`,
//! and GDI DIB fallback.

#![cfg(target_os = "windows")]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{from_mut, null_mut};
use std::sync::Arc;

use fast_image_resize::Resizer;
use shared_protocol::{CaptureTarget, TargetResolution};
use tracing::{debug, warn};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_ACCESS_DENIED, HWND, LPARAM, RECT, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClientRect, GetShellWindow, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
    IsWindow, IsWindowVisible, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};
use windows::core::{HRESULT, IInspectable, Interface};

use crate::media::traits::{FrameBufferPool, MediaError, SharedFrameBuffer};
use crate::media::video::scale_pixel_buffer_pooled;

/// Outcome of polling a Windows GPU/GDI capture source.
pub enum CapturePoll {
    /// New scaled BGRA frame produced.
    Frame(u32, u32, SharedFrameBuffer),
    /// Source screen/window had no compositor damage since the previous frame.
    Unchanged,
}

#[derive(Default)]
struct StagingTexture {
    tex: Option<ID3D11Texture2D>,
    dims: (u32, u32),
}

fn has_non_zero_sample(buf: &[u8]) -> bool {
    let step = (buf.len() / 512).max(16);
    for chunk in buf.chunks(step) {
        if chunk.len() >= 3 && (chunk[0] != 0 || chunk[1] != 0 || chunk[2] != 0) {
            return true;
        }
    }
    false
}

/// GPU DXGI Desktop Duplication monitor capturer (zero duplicate encode spam on idle ticks).
pub struct DxgiMonitorDuplicator {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    dupl: IDXGIOutputDuplication,
    staging: StagingTexture,
    last_bgra: Vec<u8>,
    width: u32,
    height: u32,
    monitor_id_hint: u32,
    monitor_name_hint: String,
}

impl DxgiMonitorDuplicator {
    /// Initializes DXGI Desktop Duplication for the monitor matching `monitor_id_hint` or name.
    ///
    /// # Errors
    /// Returns [`MediaError::VideoCapture`] if DXGI/D3D11 initialization or desktop duplication
    /// fails.
    pub fn new(monitor_id_hint: u32, monitor_name_hint: &str) -> Result<Self, MediaError> {
        // SAFETY: All DXGI/D3D11 calls follow Win32 COM lifetime rules; returned COM interfaces
        // are owned by `windows-rs` smart pointers and checked for `Ok`/non-null before use.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|e| MediaError::VideoCapture(format!("CreateDXGIFactory1: {e}")))?;

            let mut fallback_pair = None;
            let mut matched_pair = None;
            let mut adapter_idx = 0u32;

            while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                let mut output_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(output_idx) {
                    if let Ok(desc) = output.GetDesc()
                        && desc.AttachedToDesktop.as_bool()
                    {
                        let hmon_id = desc.Monitor.0 as usize as u32;
                        let dev_name_len = desc
                            .DeviceName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.DeviceName.len());
                        let dev_name = String::from_utf16_lossy(&desc.DeviceName[..dev_name_len]);

                        if fallback_pair.is_none() {
                            fallback_pair = Some((adapter.clone(), output.clone()));
                        }
                        if hmon_id == monitor_id_hint
                            || (!monitor_name_hint.is_empty()
                                && dev_name.contains(monitor_name_hint))
                        {
                            matched_pair = Some((adapter.clone(), output));
                            break;
                        }
                    }
                    output_idx += 1;
                }
                if matched_pair.is_some() {
                    break;
                }
                adapter_idx += 1;
            }

            let (adapter, output) = matched_pair.or(fallback_pair).ok_or_else(|| {
                MediaError::VideoCapture("No attached DXGI desktop outputs found".to_string())
            })?;

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| MediaError::VideoCapture(format!("D3D11CreateDevice failed: {e}")))?;

            let device = device.ok_or_else(|| {
                MediaError::VideoCapture("D3D11CreateDevice returned null device".to_string())
            })?;
            let context = context.ok_or_else(|| {
                MediaError::VideoCapture("D3D11CreateDevice returned null context".to_string())
            })?;

            let output1: IDXGIOutput1 = output
                .cast()
                .map_err(|e| MediaError::VideoCapture(format!("IDXGIOutput1 cast: {e}")))?;
            let dupl = output1
                .DuplicateOutput(&device)
                .map_err(|e| MediaError::VideoCapture(format!("DuplicateOutput: {e}")))?;

            let dupl_desc = dupl.GetDesc();
            let width = dupl_desc.ModeDesc.Width;
            let height = dupl_desc.ModeDesc.Height;

            Ok(Self {
                device,
                context,
                dupl,
                staging: StagingTexture::default(),
                last_bgra: Vec::new(),
                width,
                height,
                monitor_id_hint,
                monitor_name_hint: monitor_name_hint.to_string(),
            })
        }
    }

    fn recreate(&mut self) -> Result<(), MediaError> {
        *self = Self::new(self.monitor_id_hint, &self.monitor_name_hint)?;
        Ok(())
    }

    /// Acquires the next changed desktop frame, scales it into `pool`, or reports
    /// [`CapturePoll::Unchanged`].
    ///
    /// # Errors
    /// Returns [`MediaError::VideoCapture`] on fatal DXGI acquisition or scaling failures.
    pub fn poll_scaled_frame(
        &mut self,
        resizer: &mut Resizer,
        pool: &Arc<FrameBufferPool>,
        resolution: TargetResolution,
        clamp_1080p: bool,
    ) -> Result<CapturePoll, MediaError> {
        // SAFETY: `self.dupl`, `self.device`, and `self.context` are valid paired D3D11/DXGI
        // objects owned by `self`; `ReleaseFrame` is always invoked after `AcquireNextFrame` succeeds.
        unsafe {
            let timeout_ms = if self.last_bgra.is_empty() { 32 } else { 0 };
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            match self
                .dupl
                .AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
            {
                Ok(()) => {
                    let copy_res = (|| -> Result<(), MediaError> {
                        let res = resource.take().ok_or_else(|| {
                            MediaError::VideoCapture(
                                "DXGI AcquireNextFrame returned null resource".to_string(),
                            )
                        })?;
                        let src_tex: ID3D11Texture2D = res.cast().map_err(|e| {
                            MediaError::VideoCapture(format!("ID3D11Texture2D cast: {e}"))
                        })?;
                        let (w, h) = copy_texture_to_bgra_vec(
                            &self.device,
                            &self.context,
                            &mut self.staging,
                            &src_tex,
                            &mut self.last_bgra,
                        )?;
                        self.width = w;
                        self.height = h;
                        Ok(())
                    })();

                    let _ = self.dupl.ReleaseFrame();
                    copy_res?;

                    let (dst_w, dst_h, scaled) = scale_pixel_buffer_pooled(
                        resizer,
                        pool,
                        &self.last_bgra,
                        self.width,
                        self.height,
                        resolution,
                        clamp_1080p,
                    )?;
                    Ok(CapturePoll::Frame(dst_w, dst_h, scaled))
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if self.last_bgra.is_empty() {
                        Err(MediaError::VideoCapture(
                            "DXGI initial frame timed out".to_string(),
                        ))
                    } else {
                        Ok(CapturePoll::Unchanged)
                    }
                }
                Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => {
                    self.recreate()?;
                    Ok(CapturePoll::Unchanged)
                }
                Err(err) => Err(MediaError::VideoCapture(format!(
                    "DXGI AcquireNextFrame error: {err}"
                ))),
            }
        }
    }

    /// Returns the captured monitor's native dimensions if known.
    #[must_use]
    pub fn source_dims(&self) -> Option<(u32, u32)> {
        (self.width > 1 && self.height > 1).then_some((self.width, self.height))
    }
}

/// Returns `true` if `pid == 0` (unknown) or the Win32 process is still running.
#[must_use]
pub fn is_win32_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    // SAFETY: `OpenProcess` returns an owned kernel handle when `Ok`, which is closed via
    // `CloseHandle` before returning; `exit_code` is an initialized stack local.
    unsafe {
        match OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        ) {
            Ok(handle) => {
                let mut exit_code: u32 = 0;
                let still_running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT
                    && GetExitCodeProcess(handle, &mut exit_code).is_ok()
                    && exit_code == 259; // STILL_ACTIVE
                let _ = CloseHandle(handle);
                still_running
            }
            Err(err) => err.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0),
        }
    }
}

/// GPU window capturer backed by `Windows.Graphics.Capture` (WGC) for tear-free game capture
/// without Alt-Tab desktop leaks, with automatic GDI DIB fallback on older Windows 10 builds.
pub struct Win32WindowCapturer {
    id: u32,
    title: String,
    pid: u32,
    wgc: Option<WgcSession>,
    wgc_attempted: bool,
    gdi_fallback: GdiDibSurface,
    last_source_dims: Option<(u32, u32)>,
}

struct WgcSession {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    frame_pool: Direct3D11CaptureFramePool,
    _session: GraphicsCaptureSession,
    staging: StagingTexture,
    last_bgra: Vec<u8>,
    width: u32,
    height: u32,
    pool_size: SizeInt32,
}

type PolledBgra<'a> = (u32, u32, &'a [u8]);

impl WgcSession {
    fn new(hwnd: HWND) -> Result<Self, MediaError> {
        // SAFETY: Initializes WinRT MTA on this capture thread and constructs owned D3D11/WGC
        // COM interfaces for a validated `hwnd`.
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                None,
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| MediaError::VideoCapture(format!("WGC D3D11CreateDevice failed: {e}")))?;

            let device = device
                .ok_or_else(|| MediaError::VideoCapture("WGC D3D11 device was null".to_string()))?;
            let context = context.ok_or_else(|| {
                MediaError::VideoCapture("WGC D3D11 context was null".to_string())
            })?;

            let dxgi_device: IDXGIDevice = device
                .cast()
                .map_err(|e| MediaError::VideoCapture(format!("WGC IDXGIDevice cast: {e}")))?;
            let inspectable: IInspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                .map_err(|e| {
                    MediaError::VideoCapture(format!(
                        "CreateDirect3D11DeviceFromDXGIDevice failed: {e}"
                    ))
                })?;
            let winrt_device: IDirect3DDevice = inspectable
                .cast()
                .map_err(|e| MediaError::VideoCapture(format!("IDirect3DDevice cast: {e}")))?;

            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(|e| {
                        MediaError::VideoCapture(format!("WGC GraphicsCaptureItem factory: {e}"))
                    })?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd).map_err(|e| {
                MediaError::VideoCapture(format!("WGC CreateForWindow failed: {e}"))
            })?;
            let item_size = item.Size().map_err(|e| {
                MediaError::VideoCapture(format!("WGC GraphicsCaptureItem::Size: {e}"))
            })?;
            let pool_size = SizeInt32 {
                Width: item_size.Width.max(2),
                Height: item_size.Height.max(2),
            };

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                pool_size,
            )
            .map_err(|e| MediaError::VideoCapture(format!("WGC CreateFreeThreaded failed: {e}")))?;

            let session = frame_pool.CreateCaptureSession(&item).map_err(|e| {
                MediaError::VideoCapture(format!("WGC CreateCaptureSession failed: {e}"))
            })?;
            // Suppress yellow capture border on Win11 and keep game cursor visible if supported.
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            session
                .StartCapture()
                .map_err(|e| MediaError::VideoCapture(format!("WGC StartCapture failed: {e}")))?;

            Ok(Self {
                device,
                context,
                winrt_device,
                frame_pool,
                _session: session,
                staging: StagingTexture::default(),
                last_bgra: Vec::new(),
                width: 0,
                height: 0,
                pool_size,
            })
        }
    }

    fn poll_bgra(&mut self) -> Result<Option<PolledBgra<'_>>, MediaError> {
        let mut latest_frame = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            latest_frame = Some(frame);
        }

        let Some(frame) = latest_frame else {
            return Ok(None);
        };

        let content_size = frame.ContentSize().unwrap_or(self.pool_size);
        if content_size.Width > 1
            && content_size.Height > 1
            && (content_size.Width != self.pool_size.Width
                || content_size.Height != self.pool_size.Height)
        {
            self.pool_size = content_size;
            let _ = self.frame_pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_size,
            );
        }

        let surface = frame
            .Surface()
            .map_err(|e| MediaError::VideoCapture(format!("WGC frame.Surface(): {e}")))?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
            MediaError::VideoCapture(format!("WGC IDirect3DDxgiInterfaceAccess: {e}"))
        })?;
        // SAFETY: `surface` was produced by `Direct3D11CaptureFramePool`, whose underlying DXGI
        // surface implements `ID3D11Texture2D`.
        let src_tex: ID3D11Texture2D = unsafe {
            access.GetInterface().map_err(|e| {
                MediaError::VideoCapture(format!("WGC GetInterface<ID3D11Texture2D>: {e}"))
            })?
        };

        // SAFETY: `self.device`, `self.context`, and `src_tex` belong to the same D3D11 device.
        let (w, h) = unsafe {
            copy_texture_to_bgra_vec(
                &self.device,
                &self.context,
                &mut self.staging,
                &src_tex,
                &mut self.last_bgra,
            )?
        };
        self.width = w;
        self.height = h;

        Ok(Some((self.width, self.height, &self.last_bgra)))
    }
}

impl Drop for WgcSession {
    fn drop(&mut self) {
        let _ = self._session.Close();
        let _ = self.frame_pool.Close();
    }
}

impl Win32WindowCapturer {
    /// Creates a new window capturer targeting `(id, title, pid)`.
    #[must_use]
    pub fn new(id: u32, title: String, pid: u32) -> Self {
        Self {
            id,
            title,
            pid,
            wgc: None,
            wgc_attempted: false,
            gdi_fallback: GdiDibSurface::default(),
            last_source_dims: None,
        }
    }

    /// Returns the most recently observed native dimensions of the captured window.
    #[must_use]
    pub fn last_source_dims(&self) -> Option<(u32, u32)> {
        self.last_source_dims
    }

    /// Polls the target window via WGC (or GDI DIB fallback) and scales into `pool`.
    ///
    /// # Errors
    /// Returns [`MediaError::SourceNotFound`] if the window/process exited, or
    /// [`MediaError::VideoCapture`] on capture/scaling failures.
    pub fn poll_scaled_frame(
        &mut self,
        resizer: &mut Resizer,
        pool: &Arc<FrameBufferPool>,
        resolution: TargetResolution,
        clamp_1080p: bool,
    ) -> Result<CapturePoll, MediaError> {
        let hwnd = resolve_hwnd(self.id, &self.title, self.pid)?;
        let resolved_id = hwnd.0 as usize as u32;
        if resolved_id != self.id {
            self.id = resolved_id;
            self.wgc = None;
            self.wgc_attempted = false;
        }
        // SAFETY: `hwnd` was just validated by `resolve_hwnd`.
        if unsafe { IsIconic(hwnd).as_bool() } {
            // Minimized windows don't produce compositor surfaces until restored.
            return Ok(CapturePoll::Unchanged);
        }

        if !self.wgc_attempted {
            self.wgc_attempted = true;
            match WgcSession::new(hwnd) {
                Ok(session) => {
                    debug!(id = self.id, title = %self.title, "Activated Windows.Graphics.Capture for window");
                    self.wgc = Some(session);
                }
                Err(err) => {
                    warn!(id = self.id, title = %self.title, "WGC unavailable ({err}); using PrintWindow DIB fallback");
                }
            }
        }

        if let Some(wgc) = self.wgc.as_mut() {
            match wgc.poll_bgra() {
                Ok(Some((w, h, bgra))) => {
                    self.last_source_dims = Some((w, h));
                    let (dst_w, dst_h, scaled) = scale_pixel_buffer_pooled(
                        resizer,
                        pool,
                        bgra,
                        w,
                        h,
                        resolution,
                        clamp_1080p,
                    )?;
                    return Ok(CapturePoll::Frame(dst_w, dst_h, scaled));
                }
                Ok(None) => return Ok(CapturePoll::Unchanged),
                Err(err) => {
                    debug!("WGC poll failed ({err}), recreating session");
                    self.wgc = None;
                    self.wgc_attempted = false;
                }
            }
        }

        let hwnd = resolve_hwnd(self.id, &self.title, self.pid)?;
        self.capture_gdi_fallback(hwnd, resizer, pool, resolution, clamp_1080p)
    }

    fn capture_gdi_fallback(
        &mut self,
        hwnd: HWND,
        resizer: &mut Resizer,
        pool: &Arc<FrameBufferPool>,
        resolution: TargetResolution,
        clamp_1080p: bool,
    ) -> Result<CapturePoll, MediaError> {
        // SAFETY: `hwnd` is validated by `resolve_hwnd`; `hdc_src` is always released via
        // `ReleaseDC`, and `self.gdi_fallback.dib_ptr` is guaranteed non-null and sized to
        // `w * h * 4` bytes whenever `ensure_size` returns `true`.
        unsafe {
            let mut client = RECT::default();
            let mut use_window_dc = false;
            if GetClientRect(hwnd, &mut client).is_err()
                || (client.right - client.left) <= 1
                || (client.bottom - client.top) <= 1
            {
                GetWindowRect(hwnd, &mut client)
                    .map_err(|e| MediaError::VideoCapture(format!("GetWindowRect failed: {e}")))?;
                use_window_dc = true;
            }
            let w = (client.right - client.left).max(2) as u32;
            let h = (client.bottom - client.top).max(2) as u32;
            self.last_source_dims = Some((w, h));

            let hdc_src = GetDC(hwnd);
            if hdc_src.is_invalid() {
                return Ok(CapturePoll::Unchanged);
            }

            if !self.gdi_fallback.ensure_size(hdc_src, w, h) {
                ReleaseDC(hwnd, hdc_src);
                return Err(MediaError::VideoCapture(
                    "GDI DIB allocation failed".to_string(),
                ));
            }

            let ok_blt = BitBlt(
                self.gdi_fallback.hdc_mem,
                0,
                0,
                w as i32,
                h as i32,
                hdc_src,
                0,
                0,
                SRCCOPY,
            )
            .is_ok();
            ReleaseDC(hwnd, hdc_src);

            let total_bytes = (w as usize) * (h as usize) * 4;
            let raw = std::slice::from_raw_parts(self.gdi_fallback.dib_ptr, total_bytes);
            if !ok_blt || !has_non_zero_sample(raw) {
                let flags = if use_window_dc {
                    PRINT_WINDOW_FLAGS(2)
                } else {
                    PRINT_WINDOW_FLAGS(3)
                };
                let _ = PrintWindow(hwnd, self.gdi_fallback.hdc_mem, flags);
            }

            let raw_after = std::slice::from_raw_parts(self.gdi_fallback.dib_ptr, total_bytes);
            let (dst_w, dst_h, scaled) =
                scale_pixel_buffer_pooled(resizer, pool, raw_after, w, h, resolution, clamp_1080p)?;
            Ok(CapturePoll::Frame(dst_w, dst_h, scaled))
        }
    }
}

unsafe fn copy_texture_to_bgra_vec(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    staging: &mut StagingTexture,
    src_tex: &ID3D11Texture2D,
    out_bgra: &mut Vec<u8>,
) -> Result<(u32, u32), MediaError> {
    // SAFETY: Caller guarantees `device`, `context`, and `src_tex` belong to the same D3D11
    // device; staging texture matches `w x h` BGRA8, `mapped.pData` is valid for `h * RowPitch`
    // bytes until `Unmap`, and `out_bgra` is resized to `w * h * 4` before copying.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        src_tex.GetDesc(&mut desc);
        let w = desc.Width;
        let h = desc.Height;
        if w == 0 || h == 0 {
            return Err(MediaError::VideoCapture(
                "Captured D3D11 texture has zero dimensions".to_string(),
            ));
        }

        if staging.tex.is_none() || staging.dims != (w, h) {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut new_tex: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut new_tex))
                .map_err(|e| MediaError::VideoCapture(format!("CreateTexture2D staging: {e}")))?;
            staging.tex = new_tex;
            staging.dims = (w, h);
        }

        let Some(staging_tex) = staging.tex.as_ref() else {
            return Err(MediaError::VideoCapture(
                "CreateTexture2D returned null staging texture".to_string(),
            ));
        };
        context.CopyResource(staging_tex, src_tex);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| MediaError::VideoCapture(format!("ID3D11DeviceContext::Map: {e}")))?;

        let row_bytes = (w as usize) * 4;
        let total_bytes = row_bytes * (h as usize);
        if out_bgra.len() != total_bytes {
            out_bgra.resize(total_bytes, 0);
        }
        let src_pitch = mapped.RowPitch as usize;
        let src_ptr = mapped.pData.cast::<u8>();
        if src_pitch == row_bytes {
            std::ptr::copy_nonoverlapping(src_ptr, out_bgra.as_mut_ptr(), total_bytes);
        } else {
            for row in 0..(h as usize) {
                std::ptr::copy_nonoverlapping(
                    src_ptr.add(row * src_pitch),
                    out_bgra.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
        }

        context.Unmap(staging_tex, 0);
        Ok((w, h))
    }
}

struct GdiDibSurface {
    hdc_mem: HDC,
    hbitmap: HBITMAP,
    old_obj: HGDIOBJ,
    dib_ptr: *mut u8,
    width: u32,
    height: u32,
}

impl Default for GdiDibSurface {
    fn default() -> Self {
        Self {
            hdc_mem: HDC::default(),
            hbitmap: HBITMAP::default(),
            old_obj: HGDIOBJ::default(),
            dib_ptr: null_mut(),
            width: 0,
            height: 0,
        }
    }
}

impl GdiDibSurface {
    unsafe fn cleanup(&mut self) {
        // SAFETY: Restores the original GDI object before deleting the owned DIB bitmap and
        // memory DC, then resets all handles and raw pointers to null/invalid.
        unsafe {
            if !self.hdc_mem.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.hdc_mem, self.old_obj);
                    self.old_obj = HGDIOBJ::default();
                }
                if !self.hbitmap.is_invalid() {
                    let _ = DeleteObject(self.hbitmap);
                    self.hbitmap = HBITMAP::default();
                }
                let _ = DeleteDC(self.hdc_mem);
                self.hdc_mem = HDC::default();
            }
            self.dib_ptr = null_mut();
            self.width = 0;
            self.height = 0;
        }
    }

    unsafe fn ensure_size(&mut self, hdc_ref: HDC, width: u32, height: u32) -> bool {
        // SAFETY: `hdc_ref` is a valid device context; `CreateDIBSection` allocates a top-down
        // 32-bpp BGRA buffer of `width * height * 4` bytes valid while `hbitmap` is alive.
        unsafe {
            if !self.hdc_mem.is_invalid()
                && !self.dib_ptr.is_null()
                && self.width == width
                && self.height == height
            {
                return true;
            }
            self.cleanup();

            let hdc_mem = CreateCompatibleDC(hdc_ref);
            if hdc_mem.is_invalid() {
                return false;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits: *mut c_void = null_mut();
            let hbitmap = match CreateDIBSection(
                hdc_mem,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                windows::Win32::Foundation::HANDLE::default(),
                0,
            ) {
                Ok(hbmp) if !hbmp.is_invalid() && !bits.is_null() => hbmp,
                _ => {
                    let _ = DeleteDC(hdc_mem);
                    return false;
                }
            };

            let old_obj = SelectObject(hdc_mem, hbitmap);
            self.hdc_mem = hdc_mem;
            self.hbitmap = hbitmap;
            self.old_obj = old_obj;
            self.dib_ptr = bits.cast::<u8>();
            self.width = width;
            self.height = height;
            true
        }
    }
}

impl Drop for GdiDibSurface {
    fn drop(&mut self) {
        // SAFETY: `cleanup` releases only the GDI resources owned by `self`.
        unsafe {
            self.cleanup();
        }
    }
}

fn is_ignored_system_title(title: &str) -> bool {
    matches!(
        title,
        "Program Manager"
            | "Windows Input Experience"
            | "Microsoft Text Input Application"
            | "MSCTFIME UI"
            | "Default IME"
    )
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `EnumWindows` invokes this callback synchronously on the calling thread with the
    // `lparam` pointer constructed in `list_windows_win32_with_dims` from a live `Vec`.
    unsafe {
        let out = &mut *(lparam.0 as *mut Vec<(CaptureTarget, Option<(u32, u32)>)>);

        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }

        let shell_hwnd = GetShellWindow();
        if !shell_hwnd.0.is_null() && hwnd == shell_hwnd {
            return BOOL(1);
        }

        let is_minimized = IsIconic(hwnd).as_bool();
        if !is_minimized {
            let mut cloaked: u32 = 0;
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                from_mut(&mut cloaked).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                return BOOL(1);
            }
        }

        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let is_app_window = (ex_style & WS_EX_APPWINDOW.0) != 0;
        let is_tool_window = (ex_style & WS_EX_TOOLWINDOW.0) != 0;
        let is_no_activate = (ex_style & WS_EX_NOACTIVATE.0) != 0;

        if (is_tool_window || is_no_activate) && !is_app_window {
            return BOOL(1);
        }

        if let Ok(owner) = GetWindow(hwnd, GW_OWNER)
            && !owner.0.is_null()
            && !is_app_window
        {
            return BOOL(1);
        }

        let text_len = GetWindowTextLengthW(hwnd);
        if text_len <= 0 {
            return BOOL(1);
        }

        let mut buf = vec![0u16; (text_len as usize) + 1];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return BOOL(1);
        }

        let title = String::from_utf16_lossy(&buf[..copied as usize])
            .trim()
            .to_string();
        if title.is_empty() || is_ignored_system_title(&title) {
            return BOOL(1);
        }

        let mut dims = None;
        if !is_minimized {
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok() {
                let w = rect.right - rect.left;
                let h = rect.bottom - rect.top;
                if w <= 1 || h <= 1 {
                    return BOOL(1);
                }
                dims = Some((w as u32, h as u32));
            }
        }

        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));

        out.push((
            CaptureTarget::Window {
                id: hwnd.0 as usize as u32,
                title,
                pid,
            },
            dims,
        ));

        BOOL(1)
    }
}

/// Enumerates visible capturable Win32 application windows along with optional `(width, height)`.
#[must_use]
pub fn list_windows_win32_with_dims() -> Vec<(CaptureTarget, Option<(u32, u32)>)> {
    let mut windows: Vec<(CaptureTarget, Option<(u32, u32)>)> = Vec::new();
    // SAFETY: `EnumWindows` completes synchronously before `windows` is moved or returned, so
    // `enum_windows_proc` has exclusive mutable access to `windows` during enumeration.
    unsafe {
        let lparam = LPARAM(from_mut(&mut windows) as isize);
        let _ = EnumWindows(Some(enum_windows_proc), lparam);
    }
    windows
}

/// Enumerates visible capturable Win32 application windows.
#[must_use]
pub fn list_windows_win32() -> Vec<CaptureTarget> {
    list_windows_win32_with_dims()
        .into_iter()
        .map(|(target, _)| target)
        .collect()
}

/// Resolves and validates a live Win32 `HWND` matching `(id, title_hint, pid_hint)`.
///
/// # Errors
/// Returns [`MediaError::SourceNotFound`] if the process exited or no matching window exists.
pub fn resolve_hwnd(id: u32, title_hint: &str, pid_hint: u32) -> Result<HWND, MediaError> {
    if pid_hint > 0 && !is_win32_process_alive(pid_hint) {
        return Err(MediaError::SourceNotFound(format!(
            "Process pid={pid_hint} for window id={id} ({title_hint}) terminated"
        )));
    }

    let candidate = HWND(id as usize as *mut c_void);
    // SAFETY: `IsWindow` safely validates arbitrary handle values without dereferencing memory.
    if unsafe { IsWindow(candidate).as_bool() } {
        if pid_hint == 0 {
            return Ok(candidate);
        }
        let mut actual_pid: u32 = 0;
        // SAFETY: `candidate` was validated by `IsWindow` and `actual_pid` is a valid stack local.
        unsafe { GetWindowThreadProcessId(candidate, Some(&mut actual_pid)) };
        if actual_pid == 0 || actual_pid == pid_hint {
            return Ok(candidate);
        }
    }

    for target in list_windows_win32() {
        if let CaptureTarget::Window {
            id: win_id,
            title,
            pid: win_process_id,
        } = target
            && crate::media::video::matches_window_candidate(
                id,
                title_hint,
                pid_hint,
                win_id,
                &title,
                win_process_id,
            )
        {
            return Ok(HWND(win_id as usize as *mut c_void));
        }
    }

    Err(MediaError::SourceNotFound(format!(
        "Window id={id} pid={pid_hint} ({title_hint}) closed or not found"
    )))
}
