// Shows the live frames from `capture.rs`.
// A task waits for each frame, stores it, and asks gpui to redraw. `render` draws the newest frame.

use gpui::{Context, Task, Window, div, prelude::*, surface};

use crate::capture::Frame;
use crate::glow::Taker;
use crate::metrics;

// 1. struct VideoView: the newest frame (or none yet), and the task.
pub struct VideoView {
    latest: Option<Frame>,
    _task: Task<()>,
}

// 2. VideoView::new(frames, cx): start the task, return the view.
impl VideoView {
    /// `glow`: gets a picture now and then (viewer only).
    pub fn new(frames: async_channel::Receiver<Frame>, glow: Option<Taker>, cx: &mut Context<Self>) -> Self {
        metrics::view_started();
        let task = cx.spawn(async move |this, cx| {
            while let Ok(frame) = frames.recv().await {
                metrics::frame_shown(frame.captured_at);
                if let Some(glow) = glow.as_ref().filter(|g| g.wants()) {
                    glow.give(frame.pixels.clone());
                }
                let result = this.update(cx, |view, cx| {
                    view.latest = Some(frame);
                    cx.notify();
                });
                if result.is_err() {
                    break;
                }
            }
        });
        Self {
            latest: None,
            _task: task,
        }
    }
}

impl VideoView {
    pub fn has_picture(&self) -> bool {
        self.latest.is_some()
    }
}

// 3. impl Render for VideoView: draw the frame. Before the first one the screen says why (screens.rs).
impl Render for VideoView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("video")
            .size_full()
            .children(self.latest.as_ref().map(|frame| surface(frame.surface()).size_full()))
    }
}
