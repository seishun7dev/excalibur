// Video glow (viewer): round lights around the video in its edge colors. 20 times a second
// the video path hands over one picture (never waiting); a thread averages the edge zones and
// `Glow` draws the lights, as blurred shadows that the GPU makes.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use gpui::{Bounds, BoxShadow, Context, Corners, Rgba, Task, Window, canvas, point, prelude::*, px, size};

use crate::metrics;

/// The Settings switch (Video glow).
pub static ON: AtomicBool = AtomicBool::new(true);
/// The time between two looks at the video.
const EVERY: Duration = Duration::from_millis(50);
/// How far the lights move to the new color each time: a cut in the video shows within 0.25 s,
/// and noise does not flicker.
const STEP: f32 = 0.4;

type Color = [f32; 3];

/// The edge zones (left, top, width, height) and where their light sits, as parts of the
/// picture: four along the top and the bottom, two on each side.
#[rustfmt::skip]
const ZONES: [([f32; 4], [f32; 2]); 12] = [
    ([0.00, 0.0, 0.25, 0.2], [0.125, 0.0]), ([0.25, 0.0, 0.25, 0.2], [0.375, 0.0]),
    ([0.50, 0.0, 0.25, 0.2], [0.625, 0.0]), ([0.75, 0.0, 0.25, 0.2], [0.875, 0.0]),
    ([0.00, 0.8, 0.25, 0.2], [0.125, 1.0]), ([0.25, 0.8, 0.25, 0.2], [0.375, 1.0]),
    ([0.50, 0.8, 0.25, 0.2], [0.625, 1.0]), ([0.75, 0.8, 0.25, 0.2], [0.875, 1.0]),
    ([0.00, 0.0, 0.12, 0.5], [0.0, 0.3]), ([0.00, 0.5, 0.12, 0.5], [0.0, 0.7]),
    ([0.88, 0.0, 0.12, 0.5], [1.0, 0.3]), ([0.88, 0.5, 0.12, 0.5], [1.0, 0.7]),
];

/// One picture to look at. Mac: the decoded GPU buffer. Windows: a tiny BGRA copy.
#[cfg(target_os = "macos")]
pub type Sample = apple_cf::cv::CVPixelBuffer;
#[cfg(not(target_os = "macos"))]
pub type Sample = Vec<u8>;
/// The tiny copy's size (Windows).
#[cfg(not(target_os = "macos"))]
pub const TINY: (u32, u32) = (32, 18);

/// The view's end: says when a picture is wanted, and takes it.
pub struct Taker {
    out: async_channel::Sender<Sample>,
    last: Mutex<Option<Instant>>,
}

impl Taker {
    /// True once every `EVERY` while the switch is on.
    pub fn wants(&self) -> bool {
        let mut last = self.last.lock().unwrap();
        let wants = ON.load(Relaxed) && last.is_none_or(|at| at.elapsed() >= EVERY);
        if wants {
            *last = Some(Instant::now());
        }
        wants
    }

    pub fn give(&self, sample: Sample) {
        self.out.force_send(sample).ok();
    }
}

/// The lights. Draw it behind the video, in a box of the same size.
pub struct Glow {
    colors: Option<[Color; ZONES.len()]>,
    _task: Task<()>,
}

impl Glow {
    pub fn new(cx: &mut Context<Self>) -> (Self, Taker) {
        let (out, samples) = async_channel::bounded::<Sample>(1);
        let (colors_out, colors) = async_channel::bounded(1);
        std::thread::spawn(move || {
            let mut shown: Option<[Color; ZONES.len()]> = None;
            while let Ok(sample) = samples.recv_blocking() {
                let began = Instant::now();
                let Some(new) = look(&sample) else { continue };
                drop(sample); // the decoder gets its buffer back
                let old = shown.unwrap_or(new);
                let mixed = std::array::from_fn(|z| std::array::from_fn(|c| old[z][c] + (new[z][c] - old[z][c]) * STEP));
                shown = Some(mixed);
                metrics::glow_took(began.elapsed());
                if colors_out.force_send(mixed).is_err() {
                    break; // the view is gone
                }
            }
        });
        let task = cx.spawn(async move |this, cx| {
            while let Ok(new) = colors.recv().await {
                let drawn = this.update(cx, |glow: &mut Glow, cx| {
                    glow.colors = Some(new);
                    cx.notify();
                });
                if drawn.is_err() {
                    break;
                }
            }
        });
        (Glow { colors: None, _task: task }, Taker { out, last: Mutex::new(None) })
    }
}

/// The average color of each zone, from 8 x 8 points. `pixel(x, y)`: x and y from 0 to 1.
fn zones(pixel: impl Fn(f32, f32) -> Color) -> [Color; ZONES.len()] {
    ZONES.map(|([left, top, width, height], _)| {
        let mut sum = [0.0; 3];
        for n in 0..64 {
            let (x, y) = ((n % 8) as f32 + 0.5, (n / 8) as f32 + 0.5);
            let color = pixel(left + width * x / 8.0, top + height * y / 8.0);
            for c in 0..3 {
                sum[c] += color[c] / 64.0;
            }
        }
        sum
    })
}

#[cfg(target_os = "macos")]
pub fn look(picture: &Sample) -> Option<[Color; ZONES.len()]> {
    crate::snapshot::with_420f(picture, |width, height, rgb| {
        zones(|x, y| rgb((x * width as f32) as usize, (y * height as f32) as usize).map(|c| c.clamp(0.0, 255.0) / 255.0))
    })
}

#[cfg(not(target_os = "macos"))]
fn look(picture: &Sample) -> Option<[Color; ZONES.len()]> {
    let (width, height) = (TINY.0 as usize, TINY.1 as usize);
    if picture.len() != width * height * 4 {
        return None;
    }
    Some(zones(|x, y| {
        let at = ((y * height as f32) as usize * width + (x * width as f32) as usize) * 4;
        [picture[at + 2], picture[at + 1], picture[at]].map(|c| c as f32 / 255.0)
    }))
}

/// A light's size as parts of the video's width: the round middle, and how soft its edge is.
/// Two lights are at most a quarter of the width apart, so each runs into the next one.
const RADIUS: f32 = 0.14;
const SOFT: f32 = 0.07;

impl Render for Glow {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let colors = self.colors;
        canvas(
            |_, _, _| {},
            move |video, _, window, _| {
                let radius = video.size.width * RADIUS;
                for ([r, g, b], (_, [x, y])) in colors.iter().flatten().zip(ZONES) {
                    let middle = video.origin + point(video.size.width * x, video.size.height * y);
                    let light = BoxShadow {
                        color: Rgba { r: *r, g: *g, b: *b, a: 0.75 }.into(),
                        offset: point(px(0.), px(0.)),
                        blur_radius: video.size.width * SOFT,
                        spread_radius: px(0.),
                        inset: false,
                    };
                    let square = Bounds::centered_at(middle, size(radius * 2., radius * 2.));
                    window.paint_drop_shadows(square, Corners::all(radius), &[light]);
                }
            },
        )
        .absolute()
        .inset_0()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_take_their_own_edge() {
        // Left half red, right half blue, with a green middle that no zone may see.
        let colors = zones(|x, y| match (x, y) {
            (x, y) if (0.15..0.85).contains(&x) && (0.21..0.79).contains(&y) => [0.0, 1.0, 0.0],
            (x, _) if x < 0.5 => [1.0, 0.0, 0.0],
            _ => [0.0, 0.0, 1.0],
        });
        for (color, (_, [x, _])) in colors.iter().zip(ZONES) {
            let wanted = if x < 0.5 { [1.0, 0.0, 0.0] } else { [0.0, 0.0, 1.0] };
            assert!(color.iter().zip(wanted).all(|(a, b)| (a - b).abs() < 0.001), "{x}: {color:?}");
        }
    }
}
