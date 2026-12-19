// The hand-off from Google's WebRTC engine to our own decoder (Windows).
//
// The engine on Windows has no H.265 decoder we can use. Our patch in vendor/webrtc-sys adds a
// small "decoder" that does not decode: it calls `streamer_video_frame` below with each whole
// frame. The engine still does the network work before that point (jitter buffer, resends,
// keyframe requests, timing). We send the frame to our decoder thread (gpu_decode.rs: Media
// Foundation on the GPU). On the Mac the engine decodes with VideoToolbox itself.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::metrics;

/// Where received frames go (Annex B: 0 0 0 1 before each part, VPS, SPS and PPS before keyframes).
/// None: no viewer session, frames are dropped.
static SINK: Mutex<Option<async_channel::Sender<Vec<u8>>>> = Mutex::new(None);

/// Frames that may wait for the decoder: 1 second at 60 fps. A decoder slower than the stream would
/// otherwise fall further and further behind, and the waiting frames would fill the memory.
const MAX_WAITING: usize = crate::capture::MAX_FPS as usize;

/// Frames are dropped until the next keyframe (a full picture), which the engine asks for.
static NEED_KEYFRAME: AtomicBool = AtomicBool::new(false);

/// The decoder cannot go on from here: start again at a keyframe.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn need_keyframe() {
    NEED_KEYFRAME.store(true, Relaxed);
}

/// Sets (or clears) the receiver of frames for the running viewer session.
pub fn set_sink(sink: Option<async_channel::Sender<Vec<u8>>>) {
    NEED_KEYFRAME.store(false, Relaxed);
    *SINK.lock().unwrap() = sink;
}

/// The engine asks whether we decode ourselves: 1 = H.264 and H.265 (Windows), 0 = no (Mac).
#[unsafe(no_mangle)]
pub extern "C" fn streamer_rust_codecs() -> u32 {
    u32::from(cfg!(windows))
}

/// The engine calls this on its decoding thread with one whole frame in Annex B form.
/// False: the frame was dropped and a keyframe is needed (the engine then asks for one).
///
/// # Safety
/// `data` points to `size` readable bytes for the length of the call (the engine's buffer).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streamer_video_frame(
    data: *const u8,
    size: usize,
    _rtp_timestamp: u32,
    keyframe: bool,
    _render_time_ms: i64,
) -> bool {
    if data.is_null() || size == 0 {
        return true;
    }
    // SAFETY: see the function's safety note.
    let bytes = unsafe { std::slice::from_raw_parts(data, size) };
    metrics::frame_received(size);
    if let Some(sink) = SINK.lock().unwrap().as_ref() {
        if sink.len() >= MAX_WAITING {
            NEED_KEYFRAME.store(true, Relaxed);
        } else if keyframe {
            NEED_KEYFRAME.store(false, Relaxed);
        }
        if NEED_KEYFRAME.load(Relaxed) {
            return false;
        }
        sink.try_send(bytes.to_vec()).ok();
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_decoder_restarts_at_a_keyframe() {
        let (sink, waiting) = async_channel::unbounded();
        set_sink(Some(sink));
        let frame = |keyframe| unsafe { streamer_video_frame([1u8].as_ptr(), 1, 0, keyframe, 0) };
        assert!(frame(true));
        // Nobody reads: the queue stops at its limit, even for keyframes.
        let taken = (0..1000).filter(|_| frame(false)).count() + 1;
        assert_eq!((taken, waiting.len()), (MAX_WAITING, MAX_WAITING));
        assert!(!frame(true));
        // The decoder caught up: still nothing until a keyframe.
        while waiting.try_recv().is_ok() {}
        assert!(!frame(false) && frame(true) && frame(false));
        // A decoder error: the same.
        need_keyframe();
        assert!(!frame(false) && frame(true));
        set_sink(None);
    }
}
