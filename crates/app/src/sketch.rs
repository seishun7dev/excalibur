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

/// The round corners.
pub const CORNER: f32 = 9.0;

/// A line of a tree: down from a circle, then right to the next one.
pub struct Branch {
    pub from: (f32, f32),
    pub to: (f32, f32),
    pub color: u32,
    pub dotted: bool,
}

/// The pencil lines of a tree, from the top left of the parent's content. They take no room, so they
/// do not make a parent scroll.
pub fn branches(branches: Vec<Branch>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            for (n, Branch { from, to, color, dotted }) in branches.iter().enumerate() {
                for pass in 0..if *dotted { 1 } else { 2 } {
                    let seed = n as u32 * 2 + pass;
                    let near = |x: f32, y: f32, n: u32| bounds.origin + point(px(x + bend(seed, n)), px(y + bend(seed, n + 1)));
                    let mut line = if *dotted { PathBuilder::stroke(px(1.6)).dash_array(&[px(3.), px(4.)]) } else { PathBuilder::stroke(px(1.1)) };
                    line.move_to(near(from.0, from.1, 0));
                    line.curve_to(near(from.0, to.1 - CORNER, 2), near(from.0, (from.1 + to.1) / 2.0, 4));
                    line.curve_to(near(to.0, to.1, 6), near(from.0, to.1, 8));
                    if let Ok(path) = line.build() {
                        window.paint_path(path, Background::from(rgba(*color)));
                    }
                }
            }
        },
    )
    .absolute()
    .size_0()
}

/// One loop around `bounds`: four bent sides with round corners. The ends do not quite meet.
fn around(line: &mut PathBuilder, bounds: Bounds<Pixels>, seed: u32) {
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

/// A small sign, `size` wide and high, in the text color. Points go from 0 to 1.
fn sign(size: f32, lines: Vec<Vec<(f32, f32)>>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let at = |&(x, y): &(f32, f32)| bounds.origin + point(px(size * x), px(size * y));
            let mut line = PathBuilder::stroke(px(1.5));
            for points in &lines {
                line.move_to(at(&points[0]));
                for p in &points[1..] {
                    line.line_to(at(p));
                }
            }
            if let Ok(path) = line.build() {
                window.paint_path(path, Background::from(window.text_style().color));
            }
        },
    )
    .flex_none()
    .size(px(size))
}

/// An arrow down into a tray.
pub fn download() -> impl IntoElement {
    sign(
        15.,
        vec![
            vec![(0.5, 0.05), (0.5, 0.65)],
            vec![(0.22, 0.4), (0.5, 0.68), (0.78, 0.4)],
            vec![(0.08, 0.7), (0.08, 0.95), (0.92, 0.95), (0.92, 0.7)],
        ],
    )
}

/// The point at `turn` (0 to 1, from the right, clockwise) of a circle around (0.5, `y`).
fn on_circle(y: f32, radius: f32, turn: f32) -> (f32, f32) {
    let (sin, cos) = (turn * std::f32::consts::TAU).sin_cos();
    (0.5 + radius * cos, y + radius * sin)
}

/// A gear with eight teeth: the settings.
pub fn gear() -> impl IntoElement {
    let teeth = (0..=8).flat_map(|tooth| {
        [(-0.29, 0.34), (-0.17, 0.48), (0.17, 0.48), (0.29, 0.34)].map(|(turn, radius)| on_circle(0.5, radius, (tooth as f32 + turn) / 8.))
    });
    let hub = (0..=16).map(|n| on_circle(0.5, 0.15, n as f32 / 16.));
    sign(17., vec![teeth.collect(), hub.collect()])
}

/// Three lines with dots: what is new.
pub fn list() -> impl IntoElement {
    sign(15., [0.18, 0.5, 0.82].iter().flat_map(|&y| [vec![(0.04, y), (0.14, y)], vec![(0.3, y), (0.96, y)]]).collect())
}

/// A closed padlock: the room has a password.
pub fn lock() -> impl IntoElement {
    let mut bow = vec![(0.26, 0.45)];
    bow.extend((0..=8).map(|n| on_circle(0.3, 0.24, 0.5 + n as f32 / 16.)));
    bow.push((0.74, 0.45));
    sign(13., vec![bow, vec![(0.12, 0.45), (0.88, 0.45), (0.88, 0.94), (0.12, 0.94), (0.12, 0.45), (0.88, 0.45)]])
}

/// A microphone on its stand; `off`: crossed out.
pub fn microphone(off: bool) -> impl IntoElement {
    let mut head: Vec<_> = (0..=8).map(|n| on_circle(0.22, 0.17, 0.5 + n as f32 / 16.)).collect();
    head.extend((0..=8).map(|n| on_circle(0.45, 0.17, n as f32 / 16.)));
    head.push(head[0]);
    let bow = (0..=8).map(|n| on_circle(0.45, 0.33, n as f32 / 16.)).collect();
    let mut lines = vec![head, bow, vec![(0.5, 0.78), (0.5, 0.96)], vec![(0.3, 0.96), (0.7, 0.96)]];
    if off {
        lines.push(vec![(0.08, 0.06), (0.92, 0.94)]);
    }
    sign(15., lines)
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
