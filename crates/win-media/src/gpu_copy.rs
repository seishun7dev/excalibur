// Turns a decoded picture into something the window can draw. Windows only.
//
// The GPU's video processor converts the decoder's NV12 texture to BGRA (and crops 1088 rows
// to 1080). Then, one of two ways:
//
// - Shared (the decoder runs on the window's GPU): the BGRA texture is shared with gpui, which
//   draws it directly. The picture never leaves the GPU. A keyed mutex (key 0) makes sure the
//   window never draws a half-written frame.
// - Readback (the decoder runs on another GPU): the GPU copies the BGRA texture into one of two
//   staging textures, and the CPU reads the one that holds the previous, finished frame.
//
// The textures are made once and reused while the picture size stays the same.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::gpu::{Shared, SharedPicture};

type Result<T> = std::result::Result<T, String>;

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// How the video's numbers map to colors.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Colors {
    /// Full range (0-255) or limited range (16-235, the default).
    pub full_range: bool,
    /// BT.709 (HD) or BT.601 (older, smaller video) color matrix.
    pub bt709: bool,
}

impl Colors {
    fn input_color_space(self) -> DXGI_COLOR_SPACE_TYPE {
        match (self.full_range, self.bt709) {
            (true, true) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
            (false, true) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            (true, false) => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601,
            (false, false) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
        }
    }
}

/// What `GpuCopy::read` produced.
pub enum Out {
    /// The frame is in this shared texture.
    Shared(SharedPicture),
    /// The previous frame's BGRA pixels.
    Pixels(Vec<u8>),
    /// Nothing to show: the first frame in readback mode, or the window still draws the last one.
    NotYet,
}

enum Mode {
    Shared(Shared),
    Readback {
        staging: [ID3D11Texture2D; 2],
        /// Which staging texture gets the next frame, and whether the other holds a frame.
        next: usize,
        previous_ready: bool,
    },
}

pub struct GpuCopy {
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_view: ID3D11VideoProcessorOutputView,
    bgra: ID3D11Texture2D,
    mode: Mode,
    /// Decoder texture size (may be 1088 rows) and visible size (1080 rows).
    input_size: (u32, u32),
    visible: (u32, u32),
    /// Output size: the visible picture scaled by the GPU to the window's size.
    width: u32,
    height: u32,
    colors: Colors,
}

impl GpuCopy {
    /// Makes the converter for decoder textures of `input_size`: takes the `visible` part and
    /// scales it to `width` x `height` (the video processor's scaler keeps fine detail such as
    /// text far better than drawing a large picture into a small window).
    /// `shared`: the device is on the window's GPU, so the result can be shared with gpui.
    pub fn new(
        device: &ID3D11Device,
        input_size: (u32, u32),
        visible: (u32, u32),
        width: u32,
        height: u32,
        shared: bool,
        colors: Colors,
    ) -> Result<GpuCopy> {
        unsafe {
            let context = device.GetImmediateContext().map_err(err("immediate context"))?;
            let video_device: ID3D11VideoDevice = device.cast().map_err(err("video device"))?;
            let video_context: ID3D11VideoContext = context.cast().map_err(err("video context"))?;

            let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
            let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: input_size.0,
                InputHeight: input_size.1,
                OutputFrameRate: rate,
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&content)
                .map_err(err("video processor enumerator"))?;
            let processor = video_device
                .CreateVideoProcessor(&enumerator, 0)
                .map_err(err("video processor"))?;

            let texture = |usage, bind: u32, cpu: u32| {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: usage,
                    BindFlags: bind,
                    CPUAccessFlags: cpu,
                    MiscFlags: 0,
                };
                let mut texture = None;
                device.CreateTexture2D(&desc, None, Some(&mut texture)).map_err(err("texture"))?;
                texture.ok_or_else(|| "no texture".to_string())
            };

            let (bgra, mode) = if shared {
                let shared = Shared::new(device, (width, height))?;
                (shared.texture.clone(), Mode::Shared(shared))
            } else {
                let bgra = texture(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0)?;
                let staging = [
                    texture(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?,
                    texture(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)?,
                ];
                (bgra, Mode::Readback { staging, next: 0, previous_ready: false })
            };

            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view = None;
            video_device
                .CreateVideoProcessorOutputView(&bgra, &enumerator, &view_desc, Some(&mut output_view))
                .map_err(err("output view"))?;
            let output_view = output_view.ok_or("no output view")?;

            // Take only the visible part of the input, and scale it to fill the whole output.
            let source = RECT { left: 0, top: 0, right: visible.0 as i32, bottom: visible.1 as i32 };
            let output = RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&source));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&output));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&output));
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // No "enhancements" (sharpening, noise filters): they cost time and change the picture.
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            // The video's own color range and matrix (from the stream), so colors look right.
            if let Ok(context1) = video_context.cast::<ID3D11VideoContext1>() {
                context1.VideoProcessorSetStreamColorSpace1(&processor, 0, colors.input_color_space());
                context1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            }

            Ok(GpuCopy {
                context,
                video_device,
                video_context,
                enumerator,
                processor,
                output_view,
                bgra,
                mode,
                input_size,
                visible,
                width,
                height,
                colors,
            })
        }
    }

    /// True if this converter fits pictures of these sizes and mode.
    #[allow(clippy::too_many_arguments)]
    pub fn fits(
        &self,
        input_size: (u32, u32),
        visible: (u32, u32),
        width: u32,
        height: u32,
        shared: bool,
        colors: Colors,
    ) -> bool {
        self.colors == colors
            && self.visible == visible
            && self.input_size == input_size
            && self.width == width
            && self.height == height
            && matches!(self.mode, Mode::Shared(_)) == shared
    }

    /// Converts slice `index` of the decoder's NV12 `texture`.
    pub fn read(&mut self, texture: &ID3D11Texture2D, index: u32) -> Result<Out> {
        unsafe {
            let view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: index },
                },
            };
            let mut input_view = None;
            self.video_device
                .CreateVideoProcessorInputView(texture, &self.enumerator, &view_desc, Some(&mut input_view))
                .map_err(err("input view"))?;
            let convert = || {
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    pInputSurface: std::mem::ManuallyDrop::new(input_view.clone()),
                    ..Default::default()
                };
                let mut streams = [stream];
                let result = self
                    .video_context
                    .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams);
                std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                result.map_err(err("convert to BGRA"))
            };

            match &mut self.mode {
                // Wait while the window draws the previous frame. A window busy for 100 ms costs
                // this one picture; the decoder goes on.
                Mode::Shared(shared) => {
                    Ok(if shared.write(100, convert)? { Out::Shared(shared.picture) } else { Out::NotYet })
                }
                Mode::Readback { staging, next, previous_ready } => {
                    convert()?;
                    let this_frame = *next;
                    let previous_frame = 1 - this_frame;
                    self.context.CopyResource(&staging[this_frame], &self.bgra);
                    *next = previous_frame;
                    if !*previous_ready {
                        *previous_ready = true;
                        return Ok(Out::NotYet);
                    }
                    // The previous frame's GPU work finished long ago, so this does not wait.
                    let staging = &staging[previous_frame];
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(err("map"))?;
                    let row = self.width as usize * 4;
                    let pitch = mapped.RowPitch as usize;
                    let mut pixels = vec![0u8; row * self.height as usize];
                    let source =
                        std::slice::from_raw_parts(mapped.pData as *const u8, pitch * self.height as usize);
                    for (y, out) in pixels.chunks_exact_mut(row).enumerate() {
                        out.copy_from_slice(&source[y * pitch..y * pitch + row]);
                    }
                    self.context.Unmap(staging, 0);
                    Ok(Out::Pixels(pixels))
                }
            }
        }
    }
}
