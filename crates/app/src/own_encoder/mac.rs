// One VideoToolbox encoder session (Mac).

use std::time::Instant;

use apple_cf::cf::{AsCFType, CFArray, CFDictionary, CFNumber, CFString};
use apple_cf::cm::CMTime;
use videotoolbox::prelude::*;

use crate::capture::{Frame, fps};
use crate::metrics;
use crate::model;

/// Quality for a still screen. Measured on a picture full of fine text: 0.8 gives 47 dB
/// brightness / 50 dB color in a 1.6 MB keyframe; 0.85 and up make frames too big to send
/// (see FRAME_LIMIT). Measured with H.264. Not measured with H.265.
const STILL_QUALITY: f32 = 0.8;

/// A keyframe ignores the bitrate's cap: up to 3.3 MB at 14 Mbps, 2 s of sending and more than a
/// viewer can put together. Only settings from before a session's first frame change its size. So
/// each keyframe is the first frame of a new session (20 ms) that starts at this part of the
/// bitrate: 0.9 MB. Then the full bitrate brings the detail back.
const KEYFRAME_SHARE: i32 = 8;

pub struct Session {
    vt: CompressionSession,
    /// An encode error (for example after sleep): the send loop then makes a new encoder.
    failed: bool,
    /// The motion encoder's bitrate. None: the still encoder.
    bitrate: Option<i32>,
    /// It has made its first frame.
    used: bool,
}

/// `bitrate` Some: the motion encoder. None: the still encoder, at a fixed quality.
pub fn session(
    width: u32,
    height: u32,
    bitrate: Option<i32>,
    codec: model::Codec,
) -> Result<Session, String> {
    let (vt_codec, profile) = match codec {
        model::Codec::H264 => (Codec::H264, ProfileLevel::H264HighAutoLevel),
        model::Codec::H265 => (Codec::HEVC, ProfileLevel::HEVCMainAutoLevel),
    };
    let mut builder = CompressionSession::builder(width as i32, height as i32, vt_codec)
        .with_real_time(true)
        .with_allow_frame_reordering(false)
        .with_profile_level(profile)
        .with_expected_frame_rate(f64::from(fps()))
        // Keyframes only when needed (start, loss, still screen): they are large.
        .with_max_keyframe_interval(fps() * 600);
    // Never both: with a quality set, VideoToolbox ignores the bitrate. Measured: 31 Mbps for a
    // target of 14 and of 2.2, and 117 with a keyframe every 250 ms.
    builder = match bitrate {
        Some(bitrate) => builder.with_average_bit_rate(bitrate / KEYFRAME_SHARE),
        None => builder.with_quality(STILL_QUALITY),
    };
    let vt = builder.build().map_err(|e| format!("encoder: {e:?}"))?;
    if let Some(bitrate) = bitrate {
        apply_bitrate(&vt, bitrate / KEYFRAME_SHARE);
    }
    Ok(Session { vt, failed: false, bitrate, used: false })
}

pub fn failed(session: &Session) -> bool {
    session.failed
}

/// The bitrate after the first frame.
pub fn set_bitrate(session: &mut Session, bitrate: i32) -> bool {
    session.bitrate = Some(bitrate);
    !session.used || apply_bitrate(&session.vt, bitrate)
}

/// "AverageBitRate" alone is a soft target. "DataRateLimits" (bytes per 1 second) is a hard cap.
fn apply_bitrate(vt: &CompressionSession, bitrate: i32) -> bool {
    let (average, limits) = (CFString::new("AverageBitRate"), CFString::new("DataRateLimits"));
    let value = CFNumber::from_i64(i64::from(bitrate));
    let (bytes, seconds) = (CFNumber::from_i64(i64::from(bitrate / 8)), CFNumber::from_f64(1.0));
    let cap = CFArray::from_values(&[&bytes, &seconds]);
    let pairs: [(&dyn AsCFType, &dyn AsCFType); 2] = [(&average, &value), (&limits, &cap)];
    vt.set_properties(&CFDictionary::from_pairs(&pairs)).is_ok()
}

pub fn encode_on(
    session: &mut Session,
    started: Instant,
    frame: &Frame,
    keyframe: bool,
    codec: model::Codec,
) -> Option<(Vec<u8>, bool)> {
    let surface = frame.pixels.io_surface()?;
    let micros = frame.captured_at.saturating_duration_since(started).as_micros() as i64;
    let began = Instant::now();
    if keyframe && session.used && session.bitrate.is_some() {
        match self::session(frame.pixels.width() as u32, frame.pixels.height() as u32, session.bitrate, codec) {
            Ok(new) => *session = new,
            Err(e) => {
                eprintln!("{e}");
                session.failed = true;
                return None;
            }
        }
    }
    let encoded = session
        .vt
        .encode_with_properties(
            &surface,
            CMTime::new(micros, 1_000_000),
            FrameProperties::new().with_force_key_frame(keyframe),
        )
        .map_err(|e| {
            eprintln!("encoder: {e:?}");
            session.failed = true;
        })
        .ok()?;
    if !std::mem::replace(&mut session.used, true)
        && let Some(bitrate) = session.bitrate
    {
        apply_bitrate(&session.vt, bitrate);
    }
    if encoded.data.is_empty() {
        return None; // the encoder dropped this frame
    }
    let is_key = avcc_nals(&encoded.data).any(|nal| match codec {
        // H.264 part type: the low 5 bits. 5: a keyframe slice.
        model::Codec::H264 => nal[0] & 0x1F == 5,
        // H.265 part type: bits 1-6. 16 to 21: a keyframe (IRAP) slice.
        model::Codec::H265 => (16..=21).contains(&((nal[0] >> 1) & 0x3F)),
    });
    let params = if is_key {
        encoded
            .cm_sample_buffer()
            .and_then(|sample| sample.format_description())
            .and_then(|format| format.video_parameter_sets().ok())
            .map(|sets| sets.parameter_sets)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    metrics::frame_encoded(began.elapsed(), encoded.data.len(), is_key);
    // Annex B for the engine: 0 0 0 1 before each part, parameter sets before a keyframe.
    let mut out = Vec::with_capacity(encoded.data.len() + 64);
    for nal in params.iter().map(Vec::as_slice).chain(avcc_nals(&encoded.data)) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    Some((out, is_key))
}

/// The parts (NAL units) of AVCC data: each has a 4-byte big-endian length in front.
fn avcc_nals(mut data: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        let len = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
        let nal = data.get(4..4 + len).filter(|nal| !nal.is_empty())?;
        data = &data[4 + len..];
        Some(nal)
    })
}
