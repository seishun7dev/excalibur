// Our own H.264 / H.265 encoder for the engine's "pre-encoded" input.
//
// Why: the engine's own encoder sends almost nothing for a still screen after the first
// frame, so a still picture keeps the quality of that first frame (made while the bitrate is
// still low: soft text). With our encoder we choose: the bitrate the engine allows, and a fresh
// full-quality frame (keyframe) once the screen has been still for a moment.
//
// This file: the two encoders and when to use which. mac.rs (VideoToolbox) and windows.rs
// (Media Foundation, crate win-media): one encoder session each.

use std::time::{Duration, Instant};

use crate::capture::Frame;
use crate::model;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac::{Session, encode_on, failed, session, set_bitrate};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{Session, encode_on, failed, session, set_bitrate};

/// Largest frame we send, in bytes. The viewer's engine cannot put together a frame of more
/// than about 2,400 packets (2.9 MB): it then asks for a keyframe again and again.
const FRAME_LIMIT: usize = 1_800_000;

/// How far what we made may run ahead of the network, in seconds at its bitrate. Past it nothing
/// new is made.
const MAX_WAIT: f64 = 0.5;
/// The same for a frame of the still encoder, itself included: it has no bitrate of its own, and
/// its first frame is big (1.6 MB). A longer one would hold up the sound and the next pictures.
const MAX_STILL_WAIT: f64 = 1.0;

/// Keyframe requests this soon after a keyframe are about pictures from before it: it is still on
/// its way. A viewer that still needs one asks again.
pub const KEYFRAME_TRAVEL: Duration = Duration::from_millis(500);
/// A request also waits while the network is busy with what we made, but no longer than this after
/// the last keyframe: a busy picture keeps the network busy all the time, and a new viewer would
/// never get its first picture.
const KEYFRAME_WAIT: Duration = Duration::from_secs(2);

/// Two encoders. Quality is fixed when an encoder starts (changing it later is ignored), so
/// one is for motion (follows the bitrate) and one for a still screen (near-lossless).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Active {
    Motion,
    Still,
}

pub struct Encoder {
    motion: Session,
    /// None: this PC's encoder has no fixed-quality mode; a still screen stays as it is.
    still: Option<Session>,
    active: Active,
    started: Instant,
    bitrate: i32,
    codec: model::Codec,
    /// Bytes the network has not had time to carry yet, as of the Instant.
    waiting: (f64, Instant),
    /// A viewer asked for a keyframe and has not got one yet; a new viewer did.
    asked: bool,
    new_viewer: bool,
    /// The last keyframe, and the last time the network was behind.
    key_at: Instant,
    behind_at: Instant,
}

// The sessions are used from one task at a time.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(width: u32, height: u32, bitrate: i32, codec: model::Codec) -> Result<Encoder, String> {
        let mut encoder = Encoder {
            motion: session(width, height, Some(bitrate), codec)?,
            still: session(width, height, None, codec)
                .map_err(|e| eprintln!("still-screen encoder: {e}"))
                .ok(),
            active: Active::Motion,
            started: Instant::now(),
            bitrate: 0,
            codec,
            waiting: (0.0, Instant::now()),
            asked: false,
            new_viewer: false,
            key_at: Instant::now(),
            behind_at: Instant::now(),
        };
        encoder.set_bitrate(bitrate);
        // The session started at this rate, even if the change above was refused.
        encoder.bitrate = bitrate;
        Ok(encoder)
    }

    /// The engine's target bitrate (it follows the network). For the motion encoder, as a
    /// hard cap: a soft target let a detailed HDR video send 42 Mbps while the engine asked
    /// for 20, and over Wi-Fi the stream fell behind and hung.
    pub fn set_bitrate(&mut self, bitrate: i32) {
        if bitrate <= 0 || bitrate == self.bitrate {
            return;
        }
        if set_bitrate(&mut self.motion, bitrate) {
            self.bitrate = bitrate;
        } else {
            eprintln!("encoder refused bitrate {bitrate}");
        }
    }

    /// True while the network is still busy with what we made: make nothing now. A keyframe is
    /// far bigger than the bitrate allows for one frame, and a viewer with losses asks for one
    /// after another. Sending them all fills the line: more losses, more requests.
    pub fn behind(&mut self) -> bool {
        let behind = self.wait_with(0) > MAX_WAIT;
        if behind {
            self.behind_at = Instant::now();
        }
        behind
    }

    /// Whether the next frame is to be a keyframe. `asked`: a viewer asked just now; `new_viewer`:
    /// for the first time, which counts at once (one keyframe per link is no burst). Kept until a
    /// keyframe goes out, so call it also for a picture that is not sent.
    pub fn keyframe_due(&mut self, asked: bool, new_viewer: bool) -> bool {
        let since_key = self.key_at.elapsed();
        self.asked |= asked && since_key >= KEYFRAME_TRAVEL;
        self.new_viewer |= new_viewer;
        self.new_viewer || self.asked && (self.behind_at.elapsed() >= KEYFRAME_TRAVEL || since_key >= KEYFRAME_WAIT)
    }

    /// How long the network needs for what is waiting and `bytes` more, in seconds.
    fn wait_with(&mut self, bytes: usize) -> f64 {
        let rate = f64::from(self.bitrate.max(1)) / 8.0;
        let (waiting, at) = self.waiting;
        self.waiting = ((waiting - at.elapsed().as_secs_f64() * rate).max(0.0), Instant::now());
        (self.waiting.0 + bytes as f64) / rate
    }

    /// An encode error: the encoders need replacing.
    pub fn failed(&self) -> bool {
        failed(&self.motion) || self.still.as_ref().is_some_and(failed)
    }

    /// The screen has been still for a moment: switch to the near-lossless encoder with a
    /// keyframe. Later frames of the unchanged screen refer to it and cost almost nothing.
    pub fn encode_still_keyframe(&mut self, frame: &Frame) -> Option<(Vec<u8>, bool)> {
        let still = self.still.as_mut()?;
        let out = encode_on(still, self.started, frame, true, self.codec)?;
        if !self.still_fits(out.0.len()) {
            // Too big to send now: stay on the motion encoder (the viewer never saw this frame).
            return None;
        }
        self.active = Active::Still;
        Some(self.record(out))
    }

    fn still_fits(&mut self, bytes: usize) -> bool {
        bytes <= FRAME_LIMIT && self.wait_with(bytes) <= MAX_STILL_WAIT
    }

    fn record(&mut self, out: (Vec<u8>, bool)) -> (Vec<u8>, bool) {
        self.waiting.0 += out.0.len() as f64;
        if out.1 {
            (self.asked, self.new_viewer, self.key_at) = (false, false, Instant::now());
        }
        out
    }

    /// One frame in, Annex B bytes out (parameter sets before keyframes), and "is a keyframe".
    pub fn encode(&mut self, frame: &Frame, keyframe: bool) -> Option<(Vec<u8>, bool)> {
        match self.active {
            Active::Still => {
                // Small changes (typing, a cursor) stay near-lossless. A big change (scroll,
                // video) would make huge frames: hand over to the motion encoder.
                let out = encode_on(self.still.as_mut()?, self.started, frame, keyframe, self.codec)?;
                if !self.still_fits(out.0.len()) {
                    // Over the engine's bitrate: this frame is not sent. The motion encoder
                    // takes over with a keyframe (the viewer last saw the still encoder).
                    self.active = Active::Motion;
                    let out = encode_on(&mut self.motion, self.started, frame, true, self.codec)?;
                    return Some(self.record(out));
                }
                Some(self.record(out))
            }
            Active::Motion => {
                let out = encode_on(&mut self.motion, self.started, frame, keyframe, self.codec)?;
                Some(self.record(out))
            }
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A detailed picture that scrolls: `n` moves it. 3840x2494, like the Mac's Full size.
    fn picture(pool: &apple_cf::cv::CVPixelBufferPool, (w, h): (usize, usize), n: usize) -> Frame {
        let pixels = pool.create_pixel_buffer().expect("pixel buffer");
        let guard = pixels.lock(apple_cf::cv::CVPixelBufferLockFlags::NONE).expect("lock");
        for (plane, rows) in [(0, h), (1, h / 2)] {
            let row = guard.bytes_per_row_of_plane(plane);
            let base = guard.base_address_of_plane(plane).expect("plane").cast_mut();
            for y in 0..rows {
                // SAFETY: the locked plane has `rows` rows of at least `w` bytes.
                let line = unsafe { std::slice::from_raw_parts_mut(base.add(y * row), w) };
                let block = (y + n * 12) / 3;
                for (x, pixel) in line.iter_mut().enumerate() {
                    // Small blocks of made-up brightness: as hard as fine text or film grain.
                    let hash = ((x / 3) * 7919 + block * 104_729).wrapping_mul(2_654_435_761) >> 13;
                    *pixel = if plane == 0 { 60 + (hash & 127) as u8 } else { 128 };
                }
            }
        }
        drop(guard);
        Frame { pixels, captured_at: Instant::now() }
    }

    /// A viewer with losses asks for a keyframe four times a second: what we make still fits the
    /// network. Before, this was 117 Mbps for every target.
    #[test]
    #[ignore = "needs the Mac's video chip"]
    fn keyframe_requests_stay_within_the_bitrate() {
        let size = (3840usize, 2494usize);
        let pool = apple_cf::cv::CVPixelBufferPool::create(size.0, size.1, u32::from_be_bytes(*b"420f"), 0).unwrap();
        let pictures: Vec<_> = (0..20).map(|n| picture(&pool, size, n)).collect();
        for codec in [model::Codec::H265, model::Codec::H264] {
            for rate in [14_000_000, 2_200_000] {
                let mut encoder = Encoder::new(size.0 as u32, size.1 as u32, rate, codec).unwrap();
                let (mut bytes, mut key, mut other, mut sent) = (0, 0, 0, 0);
                let began = Instant::now();
                for i in 0..240u32 {
                    let next = began + Duration::from_micros(16_667 * u64::from(i));
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                    let behind = encoder.behind();
                    let asked = encoder.keyframe_due(i % 15 == 0, false);
                    if behind {
                        continue;
                    }
                    let at = (i as usize % 38).min(38 - i as usize % 38); // there and back
                    let frame = Frame { pixels: pictures[at].pixels.clone(), captured_at: Instant::now() };
                    if let Some((data, is_key)) = encoder.encode(&frame, asked) {
                        (bytes, sent) = (bytes + data.len(), sent + 1);
                        let largest = if is_key { &mut key } else { &mut other };
                        *largest = data.len().max(*largest);
                    }
                }
                let seconds = began.elapsed().as_secs_f64();
                println!("{codec}, target {:.1} Mbps: made {:.1} Mbps, {sent} of 240 frames, largest keyframe {} kB, other {} kB",
                    f64::from(rate) / 1e6, bytes as f64 * 8.0 / seconds / 1e6, key / 1000, other / 1000);
                assert!(key < FRAME_LIMIT, "a keyframe of {key} bytes");
                // One frame can start just before the limit.
                let room = f64::from(rate) / 8.0 * (seconds + MAX_WAIT) + key.max(other) as f64;
                assert!(bytes as f64 <= room, "{codec} at {rate}: {bytes} bytes, room for {room}");
            }
        }
    }
}
