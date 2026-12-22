// Received video, one whole frame at a time, straight from Google's WebRTC engine.
//
// Our patch in vendor/webrtc-sys calls `streamer_video_frame` below with each frame. The engine
// still does the network work before that point (jitter buffer, resends, keyframe requests,
// timing). Two may want the frames:
// - whoever passes the stream on to others (lk.rs, `Forward`), on both systems;
// - our own decoder (gpu_decode.rs: Media Foundation on the GPU), on Windows, where the engine
//   has no H.265 decoder we can use. On the Mac the engine decodes with VideoToolbox itself.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::metrics;

/// Where received frames go (Annex B: 0 0 0 1 before each part, VPS, SPS and PPS before keyframes).
/// None: no viewer session, frames are dropped.
static SINK: Mutex<Option<async_channel::Sender<Vec<u8>>>> = Mutex::new(None);

/// Passes one frame on: the bytes, the picture's size, is it a keyframe, and when to show it in ms.
/// True: somebody needs a keyframe.
pub type PassOn = Box<dyn FnMut(&[u8], (u32, u32), bool, i64) -> bool + Send>;
static PASS_ON: Mutex<Option<PassOn>> = Mutex::new(None);

/// The picture's size: the engine tells it only with a keyframe.
static SIZE: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// Sets (or clears) who passes the received frames on. After it returns the old one runs no more.
pub fn set_pass_on(pass_on: Option<PassOn>) {
    *PASS_ON.lock().unwrap() = pass_on;
}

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

/// The engine's own result codes (video_error_codes.h).
const OK: i32 = 0;
/// The frame was dropped. The engine asks for a keyframe, again and again until one comes.
const NOT_TAKEN: i32 = -1;
/// The frame is fine, and the engine asks for a keyframe once.
const OK_ASK_KEYFRAME: i32 = 4;

/// The engine calls this on its decoding thread with one whole frame in Annex B form.
///
/// # Safety
/// `data` points to `size` readable bytes for the length of the call (the engine's buffer).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streamer_video_frame(
    data: *const u8,
    size: usize,
    width: u32,
    height: u32,
    keyframe: bool,
    render_time_ms: i64,
) -> i32 {
    if data.is_null() || size == 0 {
        return OK;
    }
    // SAFETY: see the function's safety note.
    let bytes = unsafe { std::slice::from_raw_parts(data, size) };
    let size_now = {
        let mut known = SIZE.lock().unwrap();
        if width > 0 && height > 0 {
            *known = (width, height);
        }
        *known
    };
    // First, so a slow decoder here makes no hole for the others.
    let ask = PASS_ON.lock().unwrap().as_mut().is_some_and(|pass_on| pass_on(bytes, size_now, keyframe, render_time_ms));
    if let Some(sink) = SINK.lock().unwrap().as_ref() {
        metrics::frame_received(size);
        if sink.len() >= MAX_WAITING {
            NEED_KEYFRAME.store(true, Relaxed);
        } else if keyframe {
            NEED_KEYFRAME.store(false, Relaxed);
        }
        if NEED_KEYFRAME.load(Relaxed) {
            return NOT_TAKEN;
        }
        sink.try_send(bytes.to_vec()).ok();
    }
    if ask { OK_ASK_KEYFRAME } else { OK }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_decoder_restarts_at_a_keyframe() {
        let (sink, waiting) = async_channel::unbounded();
        set_sink(Some(sink));
        let frame = |keyframe| unsafe { streamer_video_frame([1u8].as_ptr(), 1, 0, 0, keyframe, 0) == OK };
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
        // Whoever passes the stream on gets every frame, also those our decoder cannot take.
        unsafe { streamer_video_frame([1u8].as_ptr(), 1, 640, 360, true, 0) };
        let passed = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = passed.clone();
        set_pass_on(Some(Box::new(move |_, size, _, _| {
            assert_eq!(size, (640, 360), "the last keyframe's size");
            count.fetch_add(1, Relaxed) == 0
        })));
        assert!(!frame(false), "it asks for a keyframe once");
        need_keyframe();
        assert!(!frame(false) && frame(true));
        assert_eq!(passed.load(Relaxed), 3);
        set_pass_on(None);
        set_sink(None);
    }
}
