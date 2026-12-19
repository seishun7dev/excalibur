// The Windows viewer's decoder (plumbing): received frame -> Media Foundation on the GPU (crate
// win-media) -> the view.
//
// When the decoder runs on the window's GPU, each picture stays in a shared GPU texture and
// the view only redraws (nothing is copied). On another GPU, the picture comes back as BGRA
// pixels and the view uploads it as an image.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::Instant;

use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smallvec::smallvec;

use crate::frame_view::Shown;
use crate::glow::{TINY, Taker};
use crate::metrics;

/// The largest picture the window can show, in device pixels (width << 32 | height). The view
/// sets it on every draw; the decoder's GPU scaler shrinks pictures to it. 0: no limit.
static SIZE_LIMIT: AtomicU64 = AtomicU64::new(0);

/// A new window size counts once it has not changed for this long.
const STEADY: std::time::Duration = std::time::Duration::from_millis(150);

/// Called by the view with the space it has for the picture.
pub fn set_size_limit(width: u32, height: u32) {
    SIZE_LIMIT.store((u64::from(width) << 32) | u64::from(height), Relaxed);
}

/// Starts the decoder thread. It ends when `frames` closes (the session ended) or the view
/// goes away. Only the newest picture waits in `pictures`: a new one replaces an unread one.
/// `glow`: gets a tiny copy of a picture now and then.
pub fn start(frames: async_channel::Receiver<Vec<u8>>, pictures: async_channel::Sender<Shown>, glow: Option<Taker>) {
    thread::spawn(move || {
        // Made at the first keyframe, for its codec (the host picks H.264 or H.265).
        let mut current: Option<(win_media::Codec, win_media::Decoder)> = None;
        // The picture size in use, and the one the view asked for last (and when): while the
        // window is being resized, each step would otherwise make a new converter and texture.
        let mut limit = 0;
        let mut asked = (0, Instant::now());
        // Errors since the last good picture.
        let mut errors = 0;
        let fail = |e: String| {
            eprintln!("decoder: {e}");
            pictures.force_send(Shown::Failed(format!("This PC cannot show the video: {e}"))).ok();
        };
        while let Ok(annex_b) = frames.recv_blocking() {
            if let Some(codec) = win_media::Codec::of_keyframe(&annex_b)
                && current.as_ref().map(|(c, _)| *c) != Some(codec)
            {
                match win_media::Decoder::new(codec) {
                    Ok(decoder) => {
                        metrics::set_decoder(format!("{codec:?} {}", decoder.gpu_name));
                        current = Some((codec, decoder));
                    }
                    Err(e) => {
                        metrics::set_decoder(format!("none: {e}"));
                        return fail(e);
                    }
                }
            }
            let Some((_, decoder)) = current.as_mut() else { continue }; // wait for a keyframe
            if crate::snapshot::take_request() {
                decoder.request_snapshot();
            }
            let wants_glow = glow.as_ref().filter(|g| g.wants());
            if wants_glow.is_some() {
                decoder.request_tiny(TINY);
            }
            let began = Instant::now();
            let wanted = SIZE_LIMIT.load(Relaxed);
            if wanted != asked.0 {
                asked = (wanted, began);
            }
            if limit == 0 || asked.1.elapsed() >= STEADY {
                limit = wanted;
            }
            decoder.set_size_limit((limit >> 32) as u32, limit as u32);
            let picture = match decoder.decode(&annex_b) {
                Ok(Some(picture)) => picture,
                Ok(None) => continue, // no picture yet (for example before the first keyframe)
                Err(e) => {
                    // Damaged data or a lost GPU (driver restart): a new decoder at a new keyframe.
                    errors += 1;
                    if errors == 5 {
                        return fail(e);
                    }
                    eprintln!("decoder: {e}");
                    current = None;
                    crate::tap::need_keyframe();
                    continue;
                }
            };
            errors = 0;
            if let Some((width, height, bgra)) = decoder.take_snapshot() {
                crate::snapshot::save_bgra("received", width, height, &bgra);
            }
            if let Some(glow) = wants_glow {
                // On the GPU: its own tiny copy. Pixels in memory: pick them from the picture.
                let tiny = if picture.bgra.is_empty() { decoder.take_tiny() } else { Some(tiny_of(&picture)) };
                if let Some(tiny) = tiny {
                    glow.give(tiny);
                }
            }
            let total = began.elapsed();
            metrics::frame_decoded(total);
            let (copy, convert) = (decoder.last_copy, decoder.last_convert);
            metrics::set_decoder_detail(format!(
                "decode {:.1} + copy {:.1} + convert {:.1} ms, {}",
                total.saturating_sub(copy + convert).as_secs_f64() * 1000.0,
                copy.as_secs_f64() * 1000.0,
                convert.as_secs_f64() * 1000.0,
                decoder.colors_text,
            ));
            let shown = match picture.shared_texture {
                // On the window's GPU: the picture is in the shared texture; the view redraws.
                Some(texture) => pictures.force_send(Shown::Texture(texture)),
                None => match RgbaImage::from_raw(picture.width, picture.height, picture.bgra) {
                    Some(buffer) => {
                        pictures.force_send(Shown::Image(Arc::new(RenderImage::new(smallvec![Frame::new(buffer)]))))
                    }
                    None => continue, // wrong size: skip this picture
                },
            };
            if shown.is_err() {
                break; // the view is gone
            }
        }
    });
}

/// `TINY` pixels picked evenly from a BGRA picture.
fn tiny_of(picture: &win_media::Picture) -> Vec<u8> {
    let (width, height) = (picture.width as usize, picture.height as usize);
    let (tiny_width, tiny_height) = (TINY.0 as usize, TINY.1 as usize);
    (0..tiny_width * tiny_height)
        .flat_map(|n| {
            let (x, y) = (n % tiny_width * width / tiny_width, n / tiny_width * height / tiny_height);
            let at = (y * width + x) * 4;
            picture.bgra[at..at + 4].iter().copied()
        })
        .collect()
}
