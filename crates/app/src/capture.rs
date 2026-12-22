// Screen capture (plumbing). Starts a capture of the chosen source (the main display, or a
// choice from the Source list) and sends each frame into a channel. The channel holds one
// frame: a new frame replaces an unread one. Sound comes too (see `set_audio_sink`).
// This file: what both systems share. mac.rs: ScreenCaptureKit. windows.rs: Windows' own
// capture (crate win-media).

use crate::model::Audio;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// Which sound the next capture takes (Audio picker).
static AUDIO: std::sync::Mutex<Audio> = std::sync::Mutex::new(Audio::System);

pub fn set_audio(audio: Audio) {
    *AUDIO.lock().unwrap() = audio;
}

/// Frames a second (FPS picker): 30 or 60. At the same bitrate, 30 gives each frame twice the bits.
static FPS: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(60);
pub const MAX_FPS: i32 = 60;

/// Sets the rate of the next capture. The encoder follows (lk.rs).
pub fn set_fps(fps: i32) {
    FPS.store(fps, std::sync::atomic::Ordering::Relaxed);
}

pub fn fps() -> i32 {
    FPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Widest picture we send: 4K (3840). Smaller screens go at their own full pixel size (fine
/// detail needs every pixel). STREAMER_SIZE (for example 1920x1246) overrides it.
const MAX_WIDTH: f32 = 3840.0;

/// Size of the running capture: the screen's pixel size, at most MAX_WIDTH wide. Set by
/// `Capture::start`, read by the network side.
static SIZE: std::sync::Mutex<(u32, u32)> = std::sync::Mutex::new((3840, 2160));

/// STREAMER_SIZE=1920x1080 forces a size (for tests and comparisons).
fn forced_size() -> Option<(u32, u32)> {
    let text = std::env::var("STREAMER_SIZE").ok()?;
    let (w, h) = text.split_once('x')?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// Width chosen with the Quality picker; 0: the screen's own size.
static TARGET_WIDTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Sets the width of the next capture (None: the screen's own size). Keeps the screen's shape.
pub fn set_target_width(width: Option<u32>) {
    TARGET_WIDTH.store(width.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
}

fn size() -> (u32, u32) {
    forced_size().unwrap_or_else(|| *SIZE.lock().unwrap())
}

/// The display's size in pixels (points x scale), at most MAX_WIDTH wide, even numbers (the
/// encoder needs them).
fn pixel_size(points: (u32, u32), scale: f32, target: u32) -> (u32, u32) {
    let (mut w, mut h) = (points.0 as f32 * scale, points.1 as f32 * scale);
    let want = if target == 0 { w.min(MAX_WIDTH) } else { target as f32 };
    h *= want / w;
    w = want;
    ((w.round() as u32) & !1, (h.round() as u32) & !1)
}
pub fn width() -> u32 {
    size().0
}
pub fn height() -> u32 {
    size().1
}

/// Sound: 48 kHz stereo, the rate and channels Opus sends.
pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;

/// Where captured sound goes: 16-bit samples, left and right in turn. None: sound is dropped.
/// Set by the network side, so a capture restart (Quality, Source or Audio picker) keeps the sound going.
static AUDIO_SINK: std::sync::Mutex<Option<async_channel::Sender<Vec<i16>>>> = std::sync::Mutex::new(None);

/// What the system did to a running capture, without us.
pub enum SystemEvent {
    /// It ended (the shared window closed, the screen is gone, "Stop sharing" in the menu bar):
    /// the reason, for the user.
    Stopped(String),
    /// Windows: another display size, or a new graphics device. The capture must start again.
    #[cfg_attr(not(windows), allow(dead_code))]
    Changed,
    /// Windows: something the user must know; the capture goes on.
    #[cfg_attr(not(windows), allow(dead_code))]
    Note(String),
}

static ON_SYSTEM_EVENT: std::sync::Mutex<Option<async_channel::Sender<SystemEvent>>> = std::sync::Mutex::new(None);

pub fn set_on_system_event(to: async_channel::Sender<SystemEvent>) {
    *ON_SYSTEM_EVENT.lock().unwrap() = Some(to);
}

pub(crate) fn system_event(event: SystemEvent) {
    if let Some(to) = ON_SYSTEM_EVENT.lock().unwrap().as_ref() {
        to.try_send(event).ok();
    }
}

/// Who sees the captured picture now: a viewer, our own preview. While nobody does, the Mac does
/// not map its pictures (mac.rs).
static SEEN: std::sync::Mutex<(bool, bool)> = std::sync::Mutex::new((false, true));
static SEEN_CHANGED: std::sync::Condvar = std::sync::Condvar::new();

pub fn seen_by_viewers(seen: bool) {
    SEEN.lock().unwrap().0 = seen;
    SEEN_CHANGED.notify_all();
}

pub fn seen_in_preview(seen: bool) {
    SEEN.lock().unwrap().1 = seen;
    SEEN_CHANGED.notify_all();
}

/// Waits until somebody sees the picture, at most 1 s. False: still nobody.
#[cfg(target_os = "macos")]
fn wait_until_seen() -> bool {
    let nobody = |seen: &mut (bool, bool)| *seen == (false, false);
    let second = std::time::Duration::from_secs(1);
    !SEEN_CHANGED.wait_timeout_while(SEEN.lock().unwrap(), second, nobody).unwrap().1.timed_out()
}

/// Our stream runs.
pub fn sharing() -> bool {
    AUDIO_SINK.lock().unwrap().is_some()
}

pub fn set_audio_sink(sink: Option<async_channel::Sender<Vec<i16>>>) {
    *AUDIO_SINK.lock().unwrap() = sink;
}

#[cfg(test)]
mod tests {
    use super::pixel_size;

    #[test]
    fn pixel_size_follows_the_screen() {
        assert_eq!(pixel_size((1512, 982), 2.0, 0), (3024, 1964)); // this MacBook: full size
        assert_eq!(pixel_size((2560, 1440), 2.0, 0), (3840, 2160)); // 5K screen: capped at 4K
        assert_eq!(pixel_size((1920, 1080), 1.0, 0), (1920, 1080));
        assert_eq!(pixel_size((1512, 982), 2.0, 1920), (1920, 1246)); // Quality 1080p
        assert_eq!(pixel_size((1512, 982), 2.0, 3840), (3840, 2494)); // Quality 4K
    }
}

