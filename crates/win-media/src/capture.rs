// Screen capture (Windows.Graphics.Capture). Windows only.
//
// Each new screen picture (BGRA) goes two ways on the GPU:
// - the GPU's video processor turns it into NV12 at the stream size: the encoder's input;
// - a copy goes into a texture shared with the window: the host's own preview.
// A picture arrives only when the screen changes, at most `fps` times a second.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{BOOL, IInspectable, Interface};

use crate::gpu::{Gpu, Shared, SharedPicture, Texture};

type Result<T> = std::result::Result<T, String>;

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// One captured picture.
pub struct Picture {
    /// NV12 at the stream size, for the encoder.
    pub nv12: Texture,
    /// The host's preview.
    pub preview: SharedPicture,
    pub captured_at: Instant,
}

/// What to capture.
#[derive(Clone, Copy, PartialEq)]
pub enum Target {
    Display(isize),
    Window(isize),
}

/// The displays, in Windows' order: handle, width and height in pixels.
pub fn displays() -> Vec<(isize, i32, i32)> {
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the Vec below, alive during EnumDisplayMonitors.
        unsafe { (*(list.0 as *mut Vec<isize>)).push(monitor.0 as isize) };
        true.into()
    }
    let mut handles: Vec<isize> = Vec::new();
    // SAFETY: the callback only pushes into `handles`.
    unsafe { EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut handles as *mut _ as isize)) }.ok().ok();
    handles
        .into_iter()
        .map(|handle| {
            let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            // SAFETY: `info` is a MONITORINFO with cbSize set.
            unsafe { GetMonitorInfoW(HMONITOR(handle as _), &mut info) }.ok().ok();
            let r = info.rcMonitor;
            (handle, r.right - r.left, r.bottom - r.top)
        })
        .collect()
}

/// The main display's handle.
pub fn main_display() -> isize {
    // SAFETY: plain query.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }.0 as isize
}

/// What Windows did to a running capture.
pub enum Event {
    /// The display or window is gone.
    Closed,
    /// It has another size now: the capture must start again.
    Resized,
}

/// A running capture. Dropping it stops it.
pub struct Capture {
    /// Kept: its Closed event comes only while it lives.
    _item: GraphicsCaptureItem,
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    /// The frame handler's registration (it holds the pool: removed on drop).
    token: i64,
}

// The capture objects are free-threaded (WinRT agile).
unsafe impl Send for Capture {}

/// The pixel size of `target`.
pub fn size(target: Target) -> Result<(u32, u32)> {
    let size = item(target)?.Size().map_err(err("size"))?;
    Ok((size.Width as u32, size.Height as u32))
}

fn item(target: Target) -> Result<GraphicsCaptureItem> {
    crate::gpu::start_com();
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(err("capture interop"))?;
    // SAFETY: a handle from Windows; one that is gone only gives an error.
    unsafe {
        match target {
            Target::Display(handle) => interop.CreateForMonitor(HMONITOR(handle as _)),
            Target::Window(handle) => interop.CreateForWindow(HWND(handle as _)),
        }
    }
    .map_err(err("capture item"))
}

impl Capture {
    /// Captures `target` at most `fps` times a second. Each picture is scaled to `size` (even
    /// sides) and handed to `out` on Windows' capture thread.
    pub fn start(
        target: Target,
        size: (u32, u32),
        fps: u32,
        out: impl Fn(Picture) + Send + Sync + 'static,
        on_event: impl Fn(Event) + Send + Sync + 'static,
    ) -> Result<Capture> {
        let gpu = &*crate::gpu::gpu()?;
        let item = item(target)?;
        let screen = item.Size().map_err(err("display size"))?;
        let screen_size = (screen.Width as u32, screen.Height as u32);
        let preview = Shared::new(&gpu.device, screen_size)?;
        let preview_picture = preview.picture;
        let converter = Mutex::new(Converter::new(gpu, screen_size, size)?);
        // SAFETY: plain query. Each device has one immediate context.
        let context = unsafe { gpu.device.GetImmediateContext() }.map_err(err("immediate context"))?;
        let preview_copy = Mutex::new((preview, context));
        // The encoder uses the same device: hold it for each picture's whole set of GPU calls.
        let device_lock: ID3D11Multithread = gpu.device.cast().map_err(err("device lock"))?;

        unsafe {
            let dxgi: IDXGIDevice = gpu.device.cast().map_err(err("DXGI device"))?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .and_then(|d: IInspectable| d.cast())
                .map_err(err("WinRT device"))?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                screen,
            )
            .map_err(err("frame pool"))?;
            let session = pool.CreateCaptureSession(&item).map_err(err("capture session"))?;
            session.SetIsCursorCaptureEnabled(true).ok();
            // No yellow border around the shared screen (Windows 11; Windows 10 keeps it).
            session.SetIsBorderRequired(false).ok();

            // Windows hands over the newest picture at most every `gap` (Windows 11 24H2 and
            // later; earlier: at the screen's rate). The send loop paces to `fps` either way.
            let gap = Duration::from_micros(1_000_000 / fps as u64);
            // TimeSpan counts 100 ns steps.
            session.SetMinUpdateInterval(windows::Foundation::TimeSpan { duration: gap.as_nanos() as i64 / 100 }).ok();
            let handler_pool = pool.clone();
            let on_event = Arc::new(on_event);
            let on_resize = on_event.clone();
            let resized = AtomicBool::new(false);
            let warned = Mutex::new(false);
            let token = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                let Ok(frame) = handler_pool.TryGetNextFrame() else { return Ok(()) };
                let now = Instant::now();
                if frame.ContentSize().is_ok_and(|size| size != screen) {
                    frame.Close().ok();
                    if !resized.swap(true, Relaxed) {
                        on_resize(Event::Resized);
                    }
                    return Ok(());
                }
                let picture = frame
                    .Surface()
                    .and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>())
                    .and_then(|access| access.GetInterface::<ID3D11Texture2D>())
                    .map_err(err("frame texture"))
                    .and_then(|bgra| {
                        device_lock.Enter();
                        {
                            // Skipped while the window draws: the capture never waits for the preview.
                            let preview = preview_copy.lock().unwrap();
                            // Both textures have the screen's size (checked above).
                            let copy = || {
                                preview.1.CopyResource(&preview.0.texture, &bgra);
                                Ok(())
                            };
                            preview.0.write(0, copy).ok();
                        }
                        let nv12 = converter.lock().unwrap().convert(&bgra);
                        device_lock.Leave();
                        nv12
                    });
                frame.Close().ok();
                match picture {
                    Ok(nv12) => out(Picture { nv12, preview: preview_picture, captured_at: now }),
                    Err(e) => {
                        let mut warned = warned.lock().unwrap();
                        if !*warned {
                            eprintln!("capture: {e}");
                            *warned = true;
                        }
                    }
                }
                Ok(())
            }))
            .map_err(err("frame handler"))?;
            // From here on its drop removes the handler (which holds the pool), also if the start fails.
            let capture = Capture { _item: item, session, pool, token };
            let on_closed = TypedEventHandler::new(move |_, _| {
                on_event(Event::Closed);
                Ok(())
            });
            capture._item.Closed(&on_closed).map_err(err("closed handler"))?;
            capture.session.StartCapture().map_err(err("start capture"))?;
            Ok(capture)
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.pool.RemoveFrameArrived(self.token).ok();
        self.session.Close().ok();
        self.pool.Close().ok();
    }
}

/// BGRA screen picture -> NV12 at the stream size, on the GPU's video processor. Full range,
/// BT.709 (the app's color rule).
struct Converter {
    device: ID3D11Device,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    size: (u32, u32),
}

unsafe impl Send for Converter {}

impl Converter {
    fn new(gpu: &Gpu, input: (u32, u32), size: (u32, u32)) -> Result<Converter> {
        unsafe {
            let context = gpu.device.GetImmediateContext().map_err(err("immediate context"))?;
            let video_device: ID3D11VideoDevice = gpu.device.cast().map_err(err("video device"))?;
            let video_context: ID3D11VideoContext = context.cast().map_err(err("video context"))?;
            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: input.0,
                InputHeight: input.1,
                OutputFrameRate: rate,
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
            };
            let enumerator =
                video_device.CreateVideoProcessorEnumerator(&content).map_err(err("video processor enumerator"))?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0).map_err(err("video processor"))?;
            let source = RECT { left: 0, top: 0, right: input.0 as i32, bottom: input.1 as i32 };
            let output = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&output));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&output));
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // Colors in both APIs: the older one works on every driver; without it, a driver that
            // lacks the newer one writes BT.601 limited range (washed out, shifted hues).
            // Bits: RGB_Range (bit 1, 0 = full), YCbCr_Matrix (bit 2, 1 = BT.709), Nominal_Range
            // (bits 4-5, 2 = 0-255).
            let rgb_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 };
            let yuv_709_full = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (2 << 4) };
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &rgb_full);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &yuv_709_full);
            if let Ok(context1) = video_context.cast::<ID3D11VideoContext1>() {
                context1.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
                context1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709);
            }
            Ok(Converter { device: gpu.device.clone(), video_device, video_context, enumerator, processor, size })
        }
    }

    /// A new NV12 texture for each picture: the encoder may still read the previous one.
    // ponytail: one texture per frame; a small pool if texture creation shows up in timing.
    fn convert(&self, bgra: &ID3D11Texture2D) -> Result<Texture> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: self.size.0,
                Height: self.size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut nv12 = None;
            self.device.CreateTexture2D(&desc, None, Some(&mut nv12)).map_err(err("NV12 texture"))?;
            let nv12 = nv12.ok_or("no NV12 texture")?;

            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut output_view = None;
            self.video_device
                .CreateVideoProcessorOutputView(&nv12, &self.enumerator, &out_desc, Some(&mut output_view))
                .map_err(err("output view"))?;
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let mut input_view = None;
            self.video_device
                .CreateVideoProcessorInputView(bgra, &self.enumerator, &in_desc, Some(&mut input_view))
                .map_err(err("input view"))?;
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(input_view),
                ..Default::default()
            }];
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                output_view.as_ref().ok_or("no output view")?,
                0,
                &streams,
            );
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result.map_err(err("convert to NV12"))?;
            Ok(Texture(nv12))
        }
    }
}
