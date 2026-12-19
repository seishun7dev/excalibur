// Media Foundation part of the decoder. Windows only.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
use windows::core::Interface;

type Result<T> = std::result::Result<T, String>;

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// One decoded picture, ready for gpui.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    /// 4 bytes per pixel, blue-green-red-alpha. Empty when `shared_texture` is set.
    pub bgra: Vec<u8>,
    /// The picture is in this GPU texture, shared with the window (same GPU). Draw it with
    /// gpui's `surface(SurfaceSource::SharedTexture { .. })`.
    pub shared_texture: Option<crate::SharedPicture>,
}

pub struct Decoder {
    decoder: IMFTransform,
    /// Kept alive while the decoder uses it.
    _gpu: Option<IMFDXGIDeviceManager>,
    /// The D3D11 device the decoder uses, and our converter on it (made on the first picture).
    device: Option<ID3D11Device>,
    gpu_copy: Option<crate::gpu_copy::GpuCopy>,
    /// True when the decoder's GPU is the window's GPU, so pictures can stay on the GPU.
    on_window_gpu: bool,
    /// Which GPU decodes, for example "hardware: Intel(R) UHD Graphics", or why none does.
    pub gpu_name: String,
    /// Picture layout, read from the decoder's output type.
    plane_height: u32,
    /// How the video's numbers map to colors (read from the stream).
    colors: crate::gpu_copy::Colors,
    /// The same, as text for the stats panel, for example "limited range, BT.709".
    pub colors_text: String,
    /// The largest picture the window can show (device pixels). 0: no limit.
    size_limit: (u32, u32),
    /// Set by `request_snapshot`: copy the next picture out at full size.
    snapshot_wanted: bool,
    /// The copied picture: width, height, BGRA pixels. Taken with `take_snapshot`.
    snapshot: Option<(u32, u32, Vec<u8>)>,
    /// Set by `request_tiny`: copy the next picture out at this small size.
    tiny_wanted: Option<(u32, u32)>,
    tiny_copy: Option<crate::gpu_copy::GpuCopy>,
    tiny: Option<Vec<u8>>,
    width: u32,
    height: u32,
    /// True when the decoder hands out its own (GPU) samples.
    provides_samples: bool,
    /// Last picture: time to copy it out of the decoder, and to convert it to BGRA.
    pub last_copy: std::time::Duration,
    pub last_convert: std::time::Duration,
}

// The COM objects are only used from the one decoder thread that owns this value.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Call on the thread that will decode.
    pub fn new(codec: crate::Codec) -> Result<Decoder> {
        unsafe {
            start_media_foundation()?;

            let (decoder, subtype) = match codec {
                crate::Codec::H264 => (
                    CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                        .map_err(err("create H.264 decoder"))?,
                    MFVideoFormat_H264,
                ),
                crate::Codec::H265 => (find_hevc_decoder()?, MFVideoFormat_HEVC),
            };
            let attributes = decoder.GetAttributes().map_err(err("decoder attributes"))?;
            // Hand out each frame as soon as it is decoded (no reorder buffer).
            attributes.SetUINT32(&MF_LOW_LATENCY, 1).ok();

            // Hardware decoding: offer the decoder a D3D11 device on each GPU in turn (in
            // Windows' order) and keep the first one it accepts.
            let mut gpu = None;
            let mut tried = Vec::new();
            match gpus() {
                Ok(adapters) => {
                    for (adapter, name, window_gpu) in adapters {
                        match device_manager(&adapter) {
                            Ok((manager, device)) => {
                                let unknown: windows::core::IUnknown =
                                    manager.cast().map_err(err("cast"))?;
                                let message = MFT_MESSAGE_SET_D3D_MANAGER;
                                match decoder.ProcessMessage(message, unknown.as_raw() as usize) {
                                    Ok(()) => {
                                        gpu = Some((manager, device, name, window_gpu));
                                        break;
                                    }
                                    Err(e) => tried.push(format!("{name} refused: {e}")),
                                }
                            }
                            Err(e) => tried.push(format!("{name}: {e}")),
                        }
                    }
                }
                Err(e) => tried.push(e),
            }
            let gpu_name = match &gpu {
                Some((_, _, name, true)) => format!("hardware: {name} (stays on GPU)"),
                Some((_, _, name, false)) => format!("hardware: {name} (copied: not the window's GPU)"),
                None => format!("Media Foundation software ({})", tried.join("; ")),
            };
            let (gpu, device, on_window_gpu) = match gpu {
                Some((manager, device, _, window_gpu)) => (Some(manager), Some(device), window_gpu),
                None => (None, None, false),
            };

            // Input: H.264 or H.265. The size is a first guess; the stream's own size wins.
            let input = MFCreateMediaType().map_err(err("media type"))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err("major type"))?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(err("subtype"))?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1080).map_err(err("size"))?;
            decoder.SetInputType(0, &input, 0).map_err(err("set input type"))?;

            let mut this = Decoder {
                decoder,
                _gpu: gpu,
                device,
                gpu_copy: None,
                on_window_gpu,
                gpu_name,
                plane_height: 1080,
                colors: crate::gpu_copy::Colors { full_range: false, bt709: true },
                colors_text: String::new(),
                size_limit: (0, 0),
                snapshot_wanted: false,
                snapshot: None,
                tiny_wanted: None,
                tiny_copy: None,
                tiny: None,
                width: 1920,
                height: 1080,
                provides_samples: false,
                last_copy: Default::default(),
                last_convert: Default::default(),
            };
            this.choose_nv12_output()?;
            this.decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).ok();
            this.decoder.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).ok();
            Ok(this)
        }
    }

    /// Decodes one frame (Annex B, with SPS and PPS before keyframes).
    /// Returns None when the decoder needs more data first.
    pub fn decode(&mut self, annex_b: &[u8]) -> Result<Option<Picture>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(annex_b.len() as u32).map_err(err("buffer"))?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).map_err(err("lock input"))?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), data, annex_b.len());
            buffer.Unlock().ok();
            buffer.SetCurrentLength(annex_b.len() as u32).map_err(err("length"))?;
            let sample = MFCreateSample().map_err(err("sample"))?;
            sample.AddBuffer(&buffer).map_err(err("add buffer"))?;
            sample.SetSampleTime(0).ok();
            self.decoder.ProcessInput(0, &sample, 0).map_err(err("ProcessInput"))?;

            // Take every picture that is ready. Keep the newest one.
            let mut newest = None;
            loop {
                match self.take_output()? {
                    Output::Picture(picture) => newest = Some(picture),
                    Output::NoPictureYet => {}
                    Output::NeedMoreInput => break,
                    Output::FormatChanged => self.choose_nv12_output()?,
                }
            }
            Ok(newest)
        }
    }

    unsafe fn take_output(&mut self) -> Result<Output> {
        unsafe {
            // Software mode: we must bring an empty sample for the picture.
            let own_sample = if self.provides_samples {
                None
            } else {
                let info = self.decoder.GetOutputStreamInfo(0).map_err(err("stream info"))?;
                let buffer = MFCreateMemoryBuffer(info.cbSize).map_err(err("out buffer"))?;
                let sample = MFCreateSample().map_err(err("out sample"))?;
                sample.AddBuffer(&buffer).map_err(err("out add"))?;
                Some(sample)
            };
            let mut output = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(own_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = self.decoder.ProcessOutput(0, &mut output, &mut status);
            let sample = ManuallyDrop::into_inner(std::mem::replace(
                &mut output[0].pSample,
                ManuallyDrop::new(None),
            ));
            drop(ManuallyDrop::into_inner(std::mem::replace(
                &mut output[0].pEvents,
                ManuallyDrop::new(None),
            )));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(Output::NeedMoreInput),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => return Ok(Output::FormatChanged),
                Err(e) => return Err(format!("ProcessOutput: {e}")),
            }
            let sample = sample.ok_or("decoder gave no picture")?;
            match self.to_bgra(&sample)? {
                Some(picture) => Ok(Output::Picture(picture)),
                None => Ok(Output::NoPictureYet),
            }
        }
    }

    /// Copy the next decoded picture out at full size (for "Save frame").
    pub fn request_snapshot(&mut self) {
        self.snapshot_wanted = true;
    }

    /// The picture copied after `request_snapshot`: width, height, BGRA pixels.
    pub fn take_snapshot(&mut self) -> Option<(u32, u32, Vec<u8>)> {
        self.snapshot.take()
    }

    /// Copy the next GPU picture out at this small size (for the video glow).
    pub fn request_tiny(&mut self, size: (u32, u32)) {
        self.tiny_wanted = Some(size);
    }

    /// BGRA pixels of the picture from the request before the last one (the GPU had time to
    /// finish it, so nothing waits). None at first, or when this GPU cannot make it.
    pub fn take_tiny(&mut self) -> Option<Vec<u8>> {
        self.tiny.take()
    }

    /// The window can show at most this many pixels (its size times the screen scale). The
    /// GPU scales pictures down to fit, keeping the shape; never up. (0, 0): full size.
    pub fn set_size_limit(&mut self, width: u32, height: u32) {
        self.size_limit = (width, height);
    }

    /// Picks NV12 output and reads the picture layout from it.
    fn choose_nv12_output(&mut self) -> Result<()> {
        unsafe {
            let mut index = 0;
            loop {
                let kind = self
                    .decoder
                    .GetOutputAvailableType(0, index)
                    .map_err(err("no NV12 output"))?;
                if kind.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    self.decoder.SetOutputType(0, &kind, 0).map_err(err("set output type"))?;
                    let size = kind.GetUINT64(&MF_MT_FRAME_SIZE).map_err(err("frame size"))?;
                    self.width = (size >> 32) as u32;
                    self.plane_height = size as u32;
                    // The visible part can be smaller (1080 inside a 1088-row picture).
                    let mut area = MFVideoArea::default();
                    let bytes = std::slice::from_raw_parts_mut(
                        (&mut area as *mut MFVideoArea).cast::<u8>(),
                        size_of::<MFVideoArea>(),
                    );
                    self.height = match kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, bytes, None) {
                        Ok(()) if area.Area.cy > 0 => area.Area.cy as u32,
                        _ => self.plane_height,
                    };
                    // Colors: the encoder writes them into the stream (the VUI part of the SPS)
                    // and the decoder reports them here. A stream without that information means
                    // limited range (16-235); BT.709 for HD, BT.601 for smaller pictures.
                    let full_range = kind.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).ok()
                        == Some(MFNominalRange_0_255.0 as u32);
                    let bt709 = match kind.GetUINT32(&MF_MT_YUV_MATRIX).ok() {
                        Some(m) if m == MFVideoTransferMatrix_BT709.0 as u32 => true,
                        Some(m) if m == MFVideoTransferMatrix_BT601.0 as u32 => false,
                        _ => self.height >= 720,
                    };
                    self.colors = crate::gpu_copy::Colors { full_range, bt709 };
                    self.colors_text = format!(
                        "{} range, BT.{}",
                        if full_range { "full" } else { "limited" },
                        if bt709 { "709" } else { "601" }
                    );
                    let info = self.decoder.GetOutputStreamInfo(0).map_err(err("stream info"))?;
                    self.provides_samples =
                        info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
                    return Ok(());
                }
                index += 1;
            }
        }
    }

    /// Copies the NV12 picture out (from the GPU if needed) and converts it to BGRA.
    /// None when the picture is not out of the GPU yet (see gpu_copy.rs).
    unsafe fn to_bgra(&mut self, sample: &IMFSample) -> Result<Option<Picture>> {
        unsafe {
            let buffer = sample.GetBufferByIndex(0).map_err(err("picture buffer"))?;

            // Fast path: the picture is a GPU texture. Convert and copy it on the GPU.
            if let (Some(device), Ok(dxgi)) = (&self.device, buffer.cast::<IMFDXGIBuffer>()) {
                let began = std::time::Instant::now();
                let mut raw = std::ptr::null_mut();
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).map_err(err("texture"))?;
                let texture = ID3D11Texture2D::from_raw(raw);
                let index = dxgi.GetSubresourceIndex().map_err(err("texture index"))?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                texture.GetDesc(&mut desc);
                let input_size = (desc.Width, desc.Height);
                let visible = (self.width, self.height);
                let (width, height) = fit(visible, self.size_limit);
                let (shared, colors) = (self.on_window_gpu, self.colors);
                if !self.gpu_copy.as_ref().is_some_and(|c| c.fits(input_size, visible, width, height, shared, colors)) {
                    self.gpu_copy = Some(crate::gpu_copy::GpuCopy::new(
                        device, input_size, visible, width, height, shared, colors,
                    )?);
                }
                if self.snapshot_wanted {
                    // Full size, exactly as decoded (no scaling): a separate converter that
                    // copies to memory. Its first read starts the copy, the second returns it.
                    self.snapshot_wanted = false;
                    let mut copy =
                        crate::gpu_copy::GpuCopy::new(device, input_size, visible, visible.0, visible.1, false, colors)?;
                    copy.read(&texture, index)?;
                    if let crate::gpu_copy::Out::Pixels(bgra) = copy.read(&texture, index)? {
                        self.snapshot = Some((visible.0, visible.1, bgra));
                    }
                }
                if let Some((w, h)) = self.tiny_wanted.take()
                    && self.on_window_gpu
                {
                    if !self.tiny_copy.as_ref().is_some_and(|c| c.fits(input_size, visible, w, h, false, colors)) {
                        self.tiny_copy =
                            crate::gpu_copy::GpuCopy::new(device, input_size, visible, w, h, false, colors).ok();
                    }
                    // A failure only means no glow: the video goes on.
                    if let Some(Ok(crate::gpu_copy::Out::Pixels(bgra))) =
                        self.tiny_copy.as_mut().map(|c| c.read(&texture, index))
                    {
                        self.tiny = Some(bgra);
                    }
                }
                let out = self.gpu_copy.as_mut().unwrap().read(&texture, index)?;
                self.last_copy = began.elapsed();
                self.last_convert = std::time::Duration::ZERO; // done by the GPU, inside "copy"
                return Ok(match out {
                    crate::gpu_copy::Out::Shared(shared) => {
                        Some(Picture { width, height, bgra: Vec::new(), shared_texture: Some(shared) })
                    }
                    crate::gpu_copy::Out::Pixels(bgra) => {
                        Some(Picture { width, height, bgra, shared_texture: None })
                    }
                    crate::gpu_copy::Out::NotYet => None,
                });
            }

            // Slow path (software decoding): convert on the CPU.
            let (width, height) = (self.width as usize, self.height as usize);
            let mut bgra = vec![0u8; width * height * 4];

            // A 2D buffer knows its row pitch. GPU pictures are always 2D buffers.
            if let Ok(buffer_2d) = buffer.cast::<IMF2DBuffer>() {
                let mut start = std::ptr::null_mut();
                let mut pitch = 0i32;
                let began = std::time::Instant::now();
                buffer_2d.Lock2D(&mut start, &mut pitch).map_err(err("Lock2D"))?;
                self.last_copy = began.elapsed();
                let pitch = pitch as usize;
                let total = pitch * self.plane_height as usize * 3 / 2;
                let nv12 = std::slice::from_raw_parts(start, total);
                let began = std::time::Instant::now();
                crate::nv12_to_bgra(nv12, pitch, self.plane_height as usize, width, height, &mut bgra);
                self.last_convert = began.elapsed();
                buffer_2d.Unlock2D().ok();
            } else {
                let mut start = std::ptr::null_mut();
                let mut length = 0u32;
                let began = std::time::Instant::now();
                buffer.Lock(&mut start, None, Some(&mut length)).map_err(err("Lock"))?;
                self.last_copy = began.elapsed();
                let nv12 = std::slice::from_raw_parts(start, length as usize);
                let pitch = width;
                let began = std::time::Instant::now();
                crate::nv12_to_bgra(nv12, pitch, self.plane_height as usize, width, height, &mut bgra);
                self.last_convert = began.elapsed();
                buffer.Unlock().ok();
            }
            Ok(Some(Picture { width: self.width, height: self.height, bgra, shared_texture: None }))
        }
    }
}

enum Output {
    Picture(Picture),
    /// The decoder made a picture, but it is still on its way out of the GPU.
    NoPictureYet,
    NeedMoreInput,
    FormatChanged,
}

/// All real GPUs in Windows' order. The first one runs the screen, and gpui draws with it, so
/// only a decoder on it can share pictures with the window. The bool marks that GPU.
/// Skips Microsoft's software "Basic Render Driver".
pub(crate) fn gpus() -> Result<Vec<(IDXGIAdapter1, String, bool)>> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(err("DXGI factory"))?;
        let mut found = Vec::new();
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            let Ok(desc) = adapter.GetDesc1() else { continue };
            if desc.VendorId == 0x1414 {
                continue; // Microsoft Basic Render Driver: software, no video unit
            }
            let name_len = desc.Description.iter().position(|&c| c == 0).unwrap_or(128);
            let name = String::from_utf16_lossy(&desc.Description[..name_len]);
            found.push((adapter, name, index == 1));
        }
        if found.is_empty() {
            return Err("no GPU found".into());
        }
        Ok(found)
    }
}

/// A D3D11 device on `adapter`, wrapped for Media Foundation.
pub(crate) fn device_manager(adapter: &IDXGIAdapter1) -> Result<(IMFDXGIDeviceManager, ID3D11Device)> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .map_err(err("D3D11 device"))?;
        let device = device.ok_or("no D3D11 device")?;
        // The decoder uses the device from its own threads.
        if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
            let _ = multithread.SetMultithreadProtected(true);
        }

        let mut token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager).map_err(err("device manager"))?;
        let manager = manager.ok_or("no device manager")?;
        manager.ResetDevice(&device, token).map_err(err("ResetDevice"))?;
        Ok((manager, device))
    }
}

/// The largest size of the same shape as `picture` that fits in `limit`, never larger than
/// the picture, in even numbers. A (0, 0) limit means no limit.
fn fit(picture: (u32, u32), limit: (u32, u32)) -> (u32, u32) {
    if limit.0 == 0 || limit.1 == 0 || (picture.0 <= limit.0 && picture.1 <= limit.1) {
        return picture;
    }
    let scale = (limit.0 as f64 / picture.0 as f64).min(limit.1 as f64 / picture.1 as f64);
    let even = |v: f64| ((v as u32) & !1).max(2);
    (even(picture.0 as f64 * scale), even(picture.1 as f64 * scale))
}

/// Microsoft's H.265 decoder. It comes with the "HEVC Video Extensions" app and is found by
/// search, not by a fixed ID. Only simple ("sync") decoders: the GPU makers' async ones need
/// event handling we do not have.
fn find_hevc_decoder() -> Result<IMFTransform> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_HEVC };
    let flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    unsafe {
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None, &mut list, &mut count)
            .map_err(err("search for an H.265 decoder"))?;
        // Take each entry out of the list, so each is released; then free the list.
        let found: Vec<IMFActivate> =
            (0..count as usize).filter_map(|i| std::ptr::read(list.add(i))).collect();
        if !list.is_null() {
            CoTaskMemFree(Some(list as *const _));
        }
        let mut notes = Vec::new();
        for activate in found {
            match activate.ActivateObject::<IMFTransform>() {
                Ok(decoder) => return Ok(decoder),
                Err(e) => notes.push(e.to_string()),
            }
        }
        Err(format!("no H.265 decoder (is the HEVC Video Extensions app installed?) {}", notes.join("; ")))
    }
}

/// Starts COM and Media Foundation on this thread (safe to call again).
pub(crate) fn start_media_foundation() -> Result<()> {
    unsafe {
        // S_FALSE ("already started") is fine.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(err("MFStartup"))
    }
}
