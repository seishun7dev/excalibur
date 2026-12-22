// Reactions: emoji that float up over the video, for everyone in the room. An entity of its own:
// while they move, the chat and the people list stay as drawn (widgets::Panel).

use std::time::{Duration, Instant};

use gpui::{Context, Window, div, prelude::*, px, relative};

/// The ones to choose from. Nothing else from another app is shown.
pub const EMOJI: [&str; 6] = ["❤️", "😂", "🔥", "🎉", "😮", "👏"];
/// The shortest time between two of our own.
pub const PAUSE: Duration = Duration::from_millis(250);
/// The way up takes this long.
const LIFE: Duration = Duration::from_millis(2600);
/// More at once are not shown.
const MOST: usize = 24;

#[derive(Default)]
pub struct Reactions {
    /// The emoji, its place from left (0) to right (1), and its start.
    flying: Vec<(&'static str, f32, Instant)>,
    count: u32,
}

impl Reactions {
    pub fn add(&mut self, emoji: &'static str, cx: &mut Context<Self>) {
        self.land();
        if self.flying.len() < MOST {
            // Steps of the golden ratio: spread out, and never twice the same place in a row.
            let across = 0.1 + 0.8 * (self.count as f32 * 0.618).fract();
            self.count = (self.count + 1) % 1000;
            self.flying.push((emoji, across, Instant::now()));
            cx.notify();
        }
    }

    /// Removes the ones at the top.
    fn land(&mut self) {
        self.flying.retain(|(.., since)| since.elapsed() < LIFE);
    }
}

impl Render for Reactions {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.land();
        if !self.flying.is_empty() {
            window.request_animation_frame();
        }
        div().absolute().inset_0().children(self.flying.iter().map(|&(emoji, across, since)| {
            let t = (since.elapsed().as_secs_f32() / LIFE.as_secs_f32()).min(1.0);
            let up = 1.0 - (1.0 - t) * (1.0 - t); // fast, then slower
            div()
                .absolute()
                .left(relative(across))
                .bottom(relative(0.08 + 0.7 * up))
                .ml(px(-20.))
                .text_size(px(crate::theme::SIZE_REACTION))
                .opacity((t / 0.1).min((1.0 - t) / 0.2).min(1.0))
                .child(emoji)
        }))
    }
}
