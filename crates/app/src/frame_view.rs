// Shows decoded pictures (the Windows viewer), one of two ways:
// - Texture: the decoder wrote the picture into a GPU texture it shares with the window.
//   gpui draws it directly (our patch in vendor/gpui). Nothing is copied.
// - Image: pixels from the CPU (software decoding). gpui uploads each one as an image, so old
//   ones are freed with `drop_image` after the next one is on screen.

/// One decoded picture for the view.
#[cfg_attr(not(windows), allow(dead_code))] // Image: Windows software decoding and tests
pub enum Shown {
    Image(Arc<RenderImage>),
    /// A shared D3D11 texture. Each new frame is written into the same texture, so the view
    /// only needs to redraw.
    #[cfg(windows)]
    Texture(win_media::SharedPicture),
    /// No picture will come: the reason, for the user.
    Failed(String),
}

use std::sync::Arc;

use gpui::{Context, ObjectFit, RenderImage, Task, Window, div, img, prelude::*, rgb};

use crate::theme;

pub struct FrameView {
    #[cfg(windows)]
    texture: Option<win_media::SharedPicture>,
    failed: Option<String>,
    latest: Option<Arc<RenderImage>>,
    current: Option<Arc<RenderImage>>,
    previous: Option<Arc<RenderImage>>,
    _maker: Task<()>,
}

impl FrameView {
    #[cfg_attr(target_os = "macos", allow(dead_code))] // Windows viewer only
    pub fn new(
        pictures: async_channel::Receiver<Shown>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::metrics::view_started();
        let window_handle = window.window_handle();
        cx.on_release(move |this, cx| {
            let previous = this.previous.take();
            let mut old = Vec::new();
            if let Some(current) = this.current.take()
                && previous.as_ref().is_none_or(|p| p.id != current.id) {
                    old.push(current);
                }
            old.extend(previous);
            window_handle
                .update(cx, |_, window, _| {
                    for frame in old {
                        window.drop_image(frame).ok();
                    }
                })
                .ok();
        })
        .detach();

        Self {
            #[cfg(windows)]
            texture: None,
            failed: None,
            latest: None,
            current: None,
            previous: None,
            _maker: cx.spawn(async move |this, cx| {
                while let Ok(picture) = pictures.recv().await {
                    // Count frames that reach the window (the "ui fps" row), as the Mac view does.
                    crate::metrics::frame_shown(std::time::Instant::now());
                    let result = this.update(cx, |this, cx| {
                        match picture {
                            Shown::Image(image) => this.latest = Some(image),
                            Shown::Failed(reason) => this.failed = Some(reason),
                            #[cfg(windows)]
                            Shown::Texture(texture) => this.texture = Some(texture),
                        }
                        cx.notify();
                    });
                    if result.is_err() {
                        break;
                    }
                }
            }),
        }
    }
}

impl FrameView {
    pub fn has_picture(&self) -> bool {
        #[cfg(windows)]
        if self.texture.is_some() {
            return true;
        }
        self.latest.is_some()
    }

    /// No picture will come; the view says why.
    pub fn failed(&self) -> bool {
        self.failed.is_some()
    }
}

impl Render for FrameView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(current) = self.current.take() {
            if let Some(previous) = self.previous.take()
                && previous.id != current.id {
                    window.drop_image(previous).ok();
                }
            self.previous = Some(current);
        }
        self.current = self.latest.clone();

        #[cfg(windows)]
        if self.failed.is_none()
            && let Some(win_media::SharedPicture { handle, id, width, height }) = self.texture
        {
            let source = gpui::SurfaceSource::SharedTexture { handle, id, width, height };
            return div()
                .id("frame-view")
                .relative()
                .size_full()
                .child(sizer())
                .child(gpui::surface(source).size_full().object_fit(ObjectFit::Contain))
                .into_any_element();
        }

        div()
            .id("frame-view")
            .relative()
            .size_full()
            .child(sizer())
            .child(match self.current.as_ref().filter(|_| self.failed.is_none()) {
                Some(frame) => img(frame.clone())
                    .id("frame")
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
                None => div()
                    .id("waiting")
                    .size_full()
                    .flex()
                    .justify_center()
                    .items_center()
                    .text_color(rgb(theme::TEXT_DIM))
                    .children(self.failed.clone())
                    .into_any_element(),
            })
            .into_any_element()
    }
}

/// Tells the decoder the video area's size in pixels (not the whole window's), so the GPU
/// scales each picture once, to exactly that (sharp text).
fn sizer() -> impl IntoElement {
    gpui::canvas(
        |bounds, window, _| {
            #[cfg(windows)]
            crate::gpu_decode::set_size_limit(
                (bounds.size.width.as_f32() * window.scale_factor()) as u32,
                (bounds.size.height.as_f32() * window.scale_factor()) as u32,
            );
            #[cfg(not(windows))]
            let _ = (bounds, window);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}
