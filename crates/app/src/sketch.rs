// Hand-drawn touches: a pencil outline (buttons, the settings modal), an underline for titles
// and a line between sections. Drawn as
// GPU paths, two passes of slightly bent lines. The bends come from a fixed number per
// element, so a line never moves between redraws.

use gpui::{Background, Bounds, PathBuilder, Pixels, Point, canvas, point, prelude::*, px, rgba};

/// Bend number `n` of the drawing with this `seed`: -1 to 1, always the same.
fn bend(seed: u32, n: u32) -> f32 {
    let mut x = seed.wrapping_mul(0x9e37_79b9) ^ n.wrapping_mul(0x85eb_ca6b);
    x = (x ^ (x >> 15)).wrapping_mul(0x2c1b_3c6d);
    x ^= x >> 12;
    (x % 2001) as f32 / 1000.0 - 1.0
}

fn seed(id: &str) -> u32 {
    id.bytes().fold(7, |seed, b| seed.wrapping_mul(31).wrapping_add(b.into()))
}

/// A pencil line around the parent (which must be `relative`). Add it before the label.
pub fn outline(id: &'static str, color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            for pass in 0..2 {
                let mut line = PathBuilder::stroke(px(1.1));
                around(&mut line, bounds, seed(id) + pass);
                if let Ok(path) = line.build() {
                    window.paint_path(path, Background::from(rgba(color)));
                }
            }
        },
    )
    .absolute()
    .inset_0()
}

/// One loop around `bounds`: four bent sides with round corners. The ends do not quite meet.
fn around(line: &mut PathBuilder, bounds: Bounds<Pixels>, seed: u32) {
    const CORNER: f32 = 9.0;
    let (w, h) = (bounds.size.width.as_f32(), bounds.size.height.as_f32());
    let mut n = 0;
    let mut near = |x: f32, y: f32| -> Point<Pixels> {
        n += 2;
        bounds.origin + point(px(x + bend(seed, n) * 1.2), px(y + bend(seed, n + 1) * 1.2))
    };
    line.move_to(near(CORNER - 3.0, 0.0));
    for (middle, end, corner, next) in [
        ((w / 2.0, 0.0), (w - CORNER, 0.0), (w, 0.0), (w, CORNER)),
        ((w, h / 2.0), (w, h - CORNER), (w, h), (w - CORNER, h)),
        ((w / 2.0, h), (CORNER, h), (0.0, h), (0.0, h - CORNER)),
        ((0.0, h / 2.0), (0.0, CORNER), (0.0, 0.0), (CORNER + 4.0, 0.0)),
    ] {
        line.curve_to(near(end.0, end.1), near(middle.0, middle.1));
        line.curve_to(near(next.0, next.1), near(corner.0, corner.1));
    }
}

/// A quick pencil stroke, there and back, `width` wide: under a title.
pub fn underline(width: f32, color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let (w, h) = (bounds.size.width, bounds.size.height);
            let at = |x: f32, y: f32| bounds.origin + point(w * x, h * y);
            let mut line = PathBuilder::stroke(px(1.6));
            line.move_to(at(0.0, 0.55));
            line.cubic_bezier_to(at(1.0, 0.25), at(0.3, 0.0), at(0.7, 0.5));
            line.cubic_bezier_to(at(0.18, 0.95), at(0.75, 0.45), at(0.4, 0.6));
            if let Ok(path) = line.build() {
                window.paint_path(path, Background::from(rgba(color)));
            }
        },
    )
    .w(px(width))
    .h(px(10.))
}

/// A download sign: an arrow down into a tray.
pub fn download(color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let (w, h) = (bounds.size.width, bounds.size.height);
            let at = |x: f32, y: f32| bounds.origin + point(w * x, h * y);
            let lines: [&[(f32, f32)]; 3] = [
                &[(0.5, 0.05), (0.5, 0.65)],
                &[(0.22, 0.4), (0.5, 0.68), (0.78, 0.4)],
                &[(0.08, 0.7), (0.08, 0.95), (0.92, 0.95), (0.92, 0.7)],
            ];
            let mut line = PathBuilder::stroke(px(1.8));
            for points in lines {
                line.move_to(at(points[0].0, points[0].1));
                for p in &points[1..] {
                    line.line_to(at(p.0, p.1));
                }
            }
            if let Ok(path) = line.build() {
                window.paint_path(path, Background::from(rgba(color)));
            }
        },
    )
    .size(px(15.))
}

/// One slightly wavy pencil line over the full width: between sections.
pub fn rule(color: u32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let (w, h) = (bounds.size.width, bounds.size.height);
            let at = |x: f32, y: f32| bounds.origin + point(w * x, h * y);
            let mut line = PathBuilder::stroke(px(1.1));
            line.move_to(at(0.0, 0.5));
            line.cubic_bezier_to(at(1.0, 0.4), at(0.35, 0.0), at(0.6, 1.0));
            if let Ok(path) = line.build() {
                window.paint_path(path, Background::from(rgba(color)));
            }
        },
    )
    .w_full()
    .h(px(6.))
}
