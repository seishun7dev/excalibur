// One Media Foundation encoder session (Windows, crate win-media).

use std::time::Instant;

use crate::capture::{Frame, fps};
use crate::metrics;
use crate::model;

pub type Session = win_media::Encoder;

/// `bitrate` Some: constant bitrate (the motion encoder). None: the still encoder, which is off
/// on Windows (an error).
pub fn session(
    width: u32,
    height: u32,
    bitrate: Option<i32>,
    codec: model::Codec,
) -> Result<Session, String> {
    let codec = match codec {
        model::Codec::H264 => win_media::Codec::H264,
        model::Codec::H265 => win_media::Codec::H265,
    };
    // ponytail: no still encoder on Windows. A second hardware session used up the GPU's few
    // session slots; add it back once motion streams smoothly.
    let Some(bitrate) = bitrate else { return Err("off on Windows".into()) };
    win_media::Encoder::new(codec, (width, height), fps() as u32, bitrate as u32)
}

/// An encode error happened: the send loop builds a new encoder.
pub fn failed(session: &Session) -> bool {
    session.failed
}

/// The engine's bitrate, while streaming.
pub fn set_bitrate(session: &mut Session, bitrate: i32) -> bool {
    session.set_bitrate(bitrate as u32)
}

/// One frame in, Annex B bytes out (parameter sets before keyframes), and "is a keyframe".
/// The encoder may hand back the previous frame's bytes: it works in the background. The
/// encode time is each frame's own time in the encoder.
pub fn encode_on(
    session: &mut Session,
    _started: Instant,
    frame: &Frame,
    keyframe: bool,
    _codec: model::Codec,
) -> Option<(Vec<u8>, bool)> {
    if !session.failed && !session.takes(&frame.pixels) {
        if !std::mem::replace(&mut session.asked_for_capture, true) {
            crate::capture::system_event(crate::capture::SystemEvent::Changed);
        }
        return None;
    }
    match session.encode(&frame.pixels, keyframe) {
        Ok(Some((bytes, is_key, took))) => {
            metrics::frame_encoded(took, bytes.len(), is_key);
            Some((bytes, is_key))
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("encoder: {e}");
            session.failed = true;
            None
        }
    }
}
