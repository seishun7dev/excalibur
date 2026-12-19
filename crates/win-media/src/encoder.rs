// H.264 and H.265 encoder (Media Foundation, the GPU's hardware encoder). Windows only.
//
// Input: NV12 GPU textures from the capture, on the same device. Output: Annex B frames with
// the parameter sets (VPS for H.265, SPS, PPS) before each keyframe, as the viewers expect.
// Hardware encoders are asynchronous: they say by events when they want a frame and when one
// is ready.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;
use windows::core::Interface;

use crate::Codec;
use crate::gpu::{Gpu, Texture};

type Result<T> = std::result::Result<T, String>;

fn err(what: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |e| format!("{what}: {e}")
}

/// A hardware encoder session, a limited resource: shut down on drop, also when the rest of the
/// setup fails.
struct Session {
    mft: IMFTransform,
    activate: IMFActivate,
}

/// An encoder takes a few ms for a picture. One with no output after this time was skipped.
const SKIPPED: Duration = Duration::from_millis(500);

pub struct Encoder {
    /// The device it runs on.
    gpu: Arc<Gpu>,
    session: Session,
    events: IMFMediaEventGenerator,
    api: ICodecAPI,
    codec: Codec,
    fps: u32,
    /// Frames the encoder asked for and has not had yet.
    wanted: u32,
    /// When each frame still in the encoder went in, oldest first.
    submitted: VecDeque<Instant>,
    /// Finished frames, oldest first: bytes, keyframe flag, time in the encoder.
    done: VecDeque<(Vec<u8>, bool, Duration)>,
    /// Parameter sets from the output type, put before a keyframe that lacks them.
    header: Vec<u8>,
    provides_samples: bool,
    started: Instant,
    /// Which hardware encoder runs, for the stats panel.
    pub name: String,
    /// Set by the caller after an encode error: the send loop then builds a new encoder.
    pub failed: bool,
    /// Set by the caller once it asked for a new capture (see `takes`).
    pub asked_for_capture: bool,
}

// The COM objects are used from one thread at a time (the runtime may move the task).
unsafe impl Send for Encoder {}

impl Encoder {
    /// An encoder for `size` (even sides) at `fps`.
    pub fn new(codec: Codec, size: (u32, u32), fps: u32, bitrate: u32) -> Result<Encoder> {
        crate::gpu::start_com();
        let gpu = crate::gpu::gpu()?;
        let subtype = match codec {
            Codec::H264 => MFVideoFormat_H264,
            Codec::H265 => MFVideoFormat_HEVC,
        };
        unsafe {
            let (session, name) = find_encoder(subtype, codec, gpu.vendor)?;
            let mft = session.mft.clone();
            eprintln!("encoder: {name}");
            let attributes = mft.GetAttributes().map_err(err("encoder attributes"))?;
            attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(err("unlock encoder"))?;
            attributes.SetUINT32(&MF_LOW_LATENCY, 1).ok();
            let manager: windows::core::IUnknown = gpu.manager.cast().map_err(err("cast"))?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .map_err(err("give the encoder the GPU"))?;

            // Rate settings go in before the formats: some encoders read them only then.
            let api: ICodecAPI = mft.cast().map_err(err("codec settings"))?;
            let set = |key: &windows::core::GUID, value: u32, what: &str| {
                api.SetValue(key, &VARIANT::from(value)).map_err(err(what))
            };
            set(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32, "CBR")?;
            set(&CODECAPI_AVEncCommonMeanBitRate, bitrate, "bitrate")?;
            api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true)).ok();
            // No B-frames: they reorder frames (Intel H.265 held 5 frames, 150 ms), and WebRTC
            // sends frames in the order they are made.
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, 0, "no B-frames").ok();

            let frame_size = (u64::from(size.0) << 32) | u64::from(size.1);
            let frame_rate = (u64::from(fps) << 32) | 1;
            let output = MFCreateMediaType().map_err(err("media type"))?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err("major type"))?;
            output.SetGUID(&MF_MT_SUBTYPE, &subtype).map_err(err("subtype"))?;
            output.SetUINT64(&MF_MT_FRAME_SIZE, frame_size).map_err(err("size"))?;
            output.SetUINT64(&MF_MT_FRAME_RATE, frame_rate).map_err(err("frame rate"))?;
            output.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1).ok();
            output.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ok();
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate).map_err(err("bitrate"))?;
            let profile = match codec {
                Codec::H264 => eAVEncH264VProfile_High.0 as u32,
                Codec::H265 => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).ok();
            // Full range, BT.709 matrix, primaries and curve: the app's color rule. The viewers
            // read these tags from the stream.
            output.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32).ok();
            output.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).ok();
            output.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).ok();
            output.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32).ok();
            mft.SetOutputType(0, &output, 0).map_err(err("encoder output format"))?;

            let mut input = None;
            for i in 0.. {
                let Ok(candidate) = mft.GetInputAvailableType(0, i) else { break };
                if candidate.GetGUID(&MF_MT_SUBTYPE).is_ok_and(|s| s == MFVideoFormat_NV12) {
                    input = Some(candidate);
                    break;
                }
            }
            let input = input.ok_or("the encoder takes no NV12")?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, frame_size).map_err(err("input size"))?;
            input.SetUINT64(&MF_MT_FRAME_RATE, frame_rate).map_err(err("input frame rate"))?;
            input.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_0_255.0 as u32).ok();
            input.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32).ok();
            input.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32).ok();
            input.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32).ok();
            mft.SetInputType(0, &input, 0).map_err(err("encoder input format"))?;

            let header = mft
                .GetOutputCurrentType(0)
                .ok()
                .and_then(|t| blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER))
                .unwrap_or_default();
            let info = mft.GetOutputStreamInfo(0).map_err(err("stream info"))?;
            let provides_samples = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            let events: IMFMediaEventGenerator = mft.cast().map_err(err("encoder events"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(err("begin streaming"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(err("start of stream"))?;
            Ok(Encoder {
                gpu,
                session,
                events,
                api,
                codec,
                fps,
                wanted: 0,
                submitted: VecDeque::new(),
                done: VecDeque::new(),
                header,
                provides_samples,
                started: Instant::now(),
                name,
                failed: false,
                asked_for_capture: false,
            })
        }
    }

    /// New bitrate (bits per second) while streaming. False: refused.
    pub fn set_bitrate(&mut self, bitrate: u32) -> bool {
        // SAFETY: a plain setting on our own encoder.
        unsafe { self.api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate)) }.is_ok()
    }

    /// False: the picture is from before a graphics driver restart, on a device that is gone.
    /// The capture must start again.
    pub fn takes(&self, picture: &Texture) -> bool {
        // SAFETY: plain query.
        unsafe { picture.0.GetDevice() }.is_ok_and(|device| device == self.gpu.device)
    }

    /// Encodes one picture. Returns its finished frame (bytes, keyframe, time in the encoder);
    /// None when none is ready. A busy encoder (no room for one frame time) skips the picture.
    pub fn encode(&mut self, picture: &Texture, keyframe: bool) -> Result<Option<(Vec<u8>, bool, Duration)>> {
        crate::gpu::start_com();
        if self.gpu.lost() {
            return Err("the graphics driver restarted".into());
        }
        unsafe {
            if keyframe {
                // Frames still queued from before are not sent: the keyframe replaces them.
                self.done.clear();
                self.api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32)).ok();
            }
            let frame = Duration::from_micros(1_000_000 / u64::from(self.fps));
            self.wait(frame, |e| e.wanted > 0)?;
            if self.wanted > 0 {
                let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &picture.0, 0, false)
                    .map_err(err("frame buffer"))?;
                let sample = MFCreateSample().map_err(err("frame sample"))?;
                sample.AddBuffer(&buffer).map_err(err("add buffer"))?;
                let duration = 10_000_000 / i64::from(self.fps);
                sample.SetSampleTime(self.started.elapsed().as_nanos() as i64 / 100).ok();
                sample.SetSampleDuration(duration).ok();
                self.session.mft.ProcessInput(0, &sample, 0).map_err(err("ProcessInput"))?;
                self.submitted.push_back(Instant::now());
                self.wanted -= 1;
                // Wait for this picture's own frame (a few ms for a hardware encoder): a frame
                // left in the encoder would go out only with the next picture, late by a
                // varying amount (jitter), and the encode time would measure that gap.
                if keyframe {
                    // Hand back the keyframe itself, not an older frame still in the encoder.
                    self.wait(Duration::from_millis(150), |e| e.done.iter().any(|f| f.1))?;
                    while self.done.front().is_some_and(|f| !f.1) {
                        self.done.pop_front();
                    }
                } else {
                    // Every picture given so far: a frame left inside would go out one call
                    // late, with the next picture's time.
                    // ponytail: past 100 ms a frame can still stay behind until the next keyframe.
                    self.wait(Duration::from_millis(100), |e| e.submitted.is_empty())?;
                    // A skipped picture never comes: waiting for it would cost 100 ms each time.
                    self.submitted.retain(|at| at.elapsed() < SKIPPED);
                }
            }
            Ok(self.done.pop_front())
        }
    }

    /// Handles the encoder's events until `ready` holds or `limit` passes.
    fn wait(&mut self, limit: Duration, ready: impl Fn(&Self) -> bool) -> Result<()> {
        let until = Instant::now() + limit;
        loop {
            self.take_events()?;
            if ready(self) || Instant::now() >= until {
                return Ok(());
            }
            std::thread::sleep(Duration::from_micros(500));
        }
    }

    fn take_events(&mut self) -> Result<()> {
        unsafe {
            loop {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(event) => event,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(format!("encoder event: {e}")),
                };
                match event.GetType().map_err(err("event type"))? {
                    t if t == METransformNeedInput.0 as u32 => self.wanted += 1,
                    t if t == METransformHaveOutput.0 as u32 => self.take_output()?,
                    t if t == MEError.0 as u32 => {
                        return Err(format!("encoder failed: {:?}", event.GetStatus()));
                    }
                    _ => {}
                }
            }
        }
    }

    unsafe fn take_output(&mut self) -> Result<()> {
        unsafe {
            let own_sample = if self.provides_samples {
                None
            } else {
                let info = self.session.mft.GetOutputStreamInfo(0).map_err(err("stream info"))?;
                let buffer = MFCreateMemoryBuffer(info.cbSize.max(1 << 20)).map_err(err("out buffer"))?;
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
            let result = self.session.mft.ProcessOutput(0, &mut output, &mut status);
            let sample = ManuallyDrop::into_inner(std::mem::replace(&mut output[0].pSample, ManuallyDrop::new(None)));
            drop(ManuallyDrop::into_inner(std::mem::replace(&mut output[0].pEvents, ManuallyDrop::new(None))));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The encoder changed its output format (Intel does at the start): take the
                    // new one. The frame comes with its next HaveOutput event: asking again
                    // before that fails (async encoders: 0x8000FFFF).
                    let format = self.session.mft.GetOutputAvailableType(0, 0).map_err(err("new output format"))?;
                    self.session.mft.SetOutputType(0, &format, 0).map_err(err("set new output format"))?;
                    if let Some(header) = blob(&format, &MF_MT_MPEG_SEQUENCE_HEADER) {
                        self.header = header;
                    }
                    return Ok(());
                }
                Err(e) => return Err(format!("encoder output: {e}")),
            }
            let took = self.submitted.pop_front().map_or(Duration::ZERO, |t| t.elapsed());
            let sample = sample.ok_or("encoder gave no frame")?;
            let keyframe = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buffer = sample.ConvertToContiguousBuffer().map_err(err("frame bytes"))?;
            let mut data = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut data, None, Some(&mut length)).map_err(err("lock frame"))?;
            let bytes = std::slice::from_raw_parts(data, length as usize).to_vec();
            buffer.Unlock().ok();
            self.done.push_back((self.annex_b(bytes, keyframe), keyframe, took));
            Ok(())
        }
    }

    /// Drops access unit delimiters, and puts the parameter sets first on a keyframe: the
    /// viewers tell the codec from a keyframe's first part.
    fn annex_b(&self, bytes: Vec<u8>, keyframe: bool) -> Vec<u8> {
        let mut out = crate::strip_delimiters(self.codec, &bytes);
        if keyframe && Codec::of_keyframe(&out).is_none() {
            let mut with_header = self.header.clone();
            with_header.extend_from_slice(&out);
            out = with_header;
        }
        out
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: ends our own encoder's stream.
        unsafe {
            self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).ok();
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0).ok();
            self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0).ok();
            // An async encoder must be shut down, or its threads keep the hardware.
            if let Ok(shutdown) = self.mft.cast::<IMFShutdown>() {
                shutdown.Shutdown().ok();
            }
            self.activate.ShutdownObject().ok();
        }
    }
}

/// The first hardware encoder for NV12 in, `subtype` out, made by `vendor` (the capture GPU's
/// maker: on a laptop with two GPUs the other GPU's encoder cannot read its pictures).
fn find_encoder(subtype: windows::core::GUID, codec: Codec, vendor: u32) -> Result<(Session, String)> {
    let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: subtype };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    unsafe {
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&input), Some(&output), &mut list, &mut count)
            .map_err(err("search for an encoder"))?;
        // Take each entry out of the list, so each is released; then free the list.
        let found: Vec<IMFActivate> = (0..count as usize).filter_map(|i| std::ptr::read(list.add(i))).collect();
        if !list.is_null() {
            CoTaskMemFree(Some(list as *const _));
        }
        let mut notes = Vec::new();
        // Each hardware encoder names its maker, for example "VEN_10DE" (NVIDIA).
        let maker = format!("VEN_{vendor:04X}");
        for activate in found {
            let name = string(&activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "hardware encoder".into());
            if !string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).is_some_and(|v| v.eq_ignore_ascii_case(&maker)) {
                notes.push(format!("{name}: other GPU"));
                continue;
            }
            match activate.ActivateObject::<IMFTransform>() {
                Ok(mft) => return Ok((Session { mft, activate }, name)),
                Err(e) => notes.push(format!("{name}: {e}")),
            }
        }
        let codec = match codec {
            Codec::H264 => "H.264",
            Codec::H265 => "H.265",
        };
        Err(format!("this PC has no hardware {codec} encoder {}", notes.join("; ")))
    }
}

unsafe fn blob(attributes: &IMFMediaType, key: &windows::core::GUID) -> Option<Vec<u8>> {
    unsafe {
        let size = attributes.GetBlobSize(key).ok()?;
        let mut out = vec![0u8; size as usize];
        attributes.GetBlob(key, &mut out, None).ok()?;
        Some(out)
    }
}

unsafe fn string(activate: &IMFActivate, key: &windows::core::GUID) -> Option<String> {
    unsafe {
        let mut text = windows::core::PWSTR::null();
        let mut length = 0;
        activate.GetAllocatedString(key, &mut text, &mut length).ok()?;
        let out = text.to_string().ok();
        CoTaskMemFree(Some(text.0 as *const _));
        out
    }
}
