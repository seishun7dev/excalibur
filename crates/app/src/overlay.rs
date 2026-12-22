// The sharer's bar: microphone, how many people watch, Stop. The sharer looks at another app, so
// this is a small window on top of all others. It opens for 3 s when the share starts, when the
// microphone changes, and when the mouse touches the top edge of a screen in the middle (browser
// tabs and menus are beside it); it stays while the mouse is on it. Not on every mouse move: in a
// game the mouse always moves.
//
// Viewers do not see it: on the Mac the capture leaves out this app except its main window
// (capture/mac.rs), on Windows the window itself says so (win-media, overlay.rs).
// A click on it does not take the keyboard from the app in front.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, DisplayId, Pixels, PlatformDisplay, Point, Task, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, div, point, prelude::*, px, rgb, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::screens::microphone_button;
use crate::widgets::danger_button;
use crate::{Root, theme};

const STAYS: Duration = Duration::from_secs(3);
const LOOK: Duration = Duration::from_millis(200);
const SIZE: (f32, f32) = (380., 56.);

/// When the bar shows.
struct Wish {
    until: Instant,
    /// The microphone, as last seen.
    voice: Option<bool>,
}

impl Wish {
    fn shows(&mut self, now: Instant, voice: Option<bool>, mouse_asks: bool) -> bool {
        if mouse_asks || voice != self.voice {
            (self.voice, self.until) = (voice, now + STAYS);
        }
        now < self.until
    }
}

/// Opens and closes the bar until the stream ends.
pub fn run(cx: &mut Context<Root>) {
    cx.spawn(async move |root, cx| {
        let mut wish = Wish { until: Instant::now() + STAYS, voice: root.read_with(cx, |root, _| root.voice).ok().flatten() };
        let mut open: Option<(WindowHandle<Bar>, DisplayId)> = None;
        // None: the stream ended, or the main window is gone.
        while let Some(voice) = root.read_with(cx, |root, _| root.streaming().then_some(root.voice)).ok().flatten() {
            let opening = cx.update(|cx| {
                let (display, mouse) = mouse(cx)?;
                let here = open.as_ref().is_some_and(|(_, on)| *on == display.id());
                let bar = place(&*display);
                let at_top = mouse.y - display.bounds().origin.y < px(2.) && (bar.left()..bar.right()).contains(&mouse.x);
                let shows = wish.shows(Instant::now(), voice, at_top || here && bar.contains(&mouse));
                if !shows || at_top && !here {
                    close(&mut open, cx);
                }
                (shows && open.is_none()).then(|| (open_bar(&*display, root.clone(), cx), display.id()))
            });
            if let Some((bar, display)) = opening {
                match bar.await {
                    Ok(bar) => open = Some((bar, display)),
                    Err(error) => eprintln!("overlay: {error}"),
                }
            }
            cx.background_executor().timer(LOOK).await;
        }
        cx.update(|cx| close(&mut open, cx));
        root.update(cx, |root, _| root.bar_runs = false).ok();
    })
    .detach();
}

fn close(open: &mut Option<(WindowHandle<Bar>, DisplayId)>, cx: &mut App) {
    if let Some((bar, _)) = open.take() {
        bar.update(cx, |_, window, _| window.remove_window()).ok();
    }
}

/// At the top in the middle, below the Mac's menu bar.
fn place(display: &dyn PlatformDisplay) -> Bounds<Pixels> {
    let free = display.visible_bounds();
    let size = size(px(SIZE.0), px(SIZE.1));
    Bounds { origin: point(free.center().x - size.width / 2., free.origin.y + px(8.)), size }
}

fn open_bar(display: &dyn PlatformDisplay, root: WeakEntity<Root>, cx: &mut App) -> Task<gpui::Result<WindowHandle<Bar>>> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(place(display))),
        titlebar: None,
        focus: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        display_id: Some(display.id()),
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };
    cx.open_window(options, |window, cx| {
        leave_keyboard(window);
        cx.new(|cx| {
            if let Some(root) = root.upgrade() {
                cx.observe(&root, |_, _, cx| cx.notify()).detach();
            }
            Bar(root)
        })
    })
}

/// The bar stays while another app is in front, and a click on it leaves the keyboard with that
/// app. Windows: viewers do not see it.
fn leave_keyboard(window: &Window) {
    match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
        #[cfg(target_os = "macos")]
        Ok(RawWindowHandle::AppKit(handle)) => {
            use objc2::{msg_send, runtime::AnyObject};
            let view = handle.ns_view.as_ptr().cast::<AnyObject>();
            // SAFETY: gpui's view and its panel (WindowKind::PopUp is an NSPanel), on the main thread.
            unsafe {
                let panel: *mut AnyObject = msg_send![view, window];
                let _: () = msg_send![panel, setHidesOnDeactivate: false];
                let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: true];
            }
        }
        #[cfg(windows)]
        Ok(RawWindowHandle::Win32(handle)) => win_media::overlay::prepare(handle.hwnd.get()),
        _ => {}
    }
}

/// The screen with the mouse, and where the mouse is in that screen's own `bounds`.
#[cfg(target_os = "macos")]
fn mouse(cx: &App) -> Option<(Rc<dyn PlatformDisplay>, Point<Pixels>)> {
    use objc2_core_graphics::{CGDisplayBounds, CGEvent};
    let at = CGEvent::location(CGEvent::new(None).as_deref());
    cx.displays().into_iter().find_map(|display| {
        // gpui gives each Mac screen the origin 0, 0. These are the real places.
        let real = CGDisplayBounds(u64::from(display.id()) as u32);
        let (x, y) = (at.x - real.origin.x, at.y - real.origin.y);
        let inside = (0.0..real.size.width).contains(&x) && (0.0..real.size.height).contains(&y);
        inside.then(|| (display, point(px(x as f32), px(y as f32))))
    })
}

#[cfg(windows)]
fn mouse(cx: &App) -> Option<(Rc<dyn PlatformDisplay>, Point<Pixels>)> {
    let (monitor, x, y) = win_media::overlay::mouse()?;
    let display = cx.displays().into_iter().find(|display| u64::from(display.id()) == monitor as u64)?;
    let Bounds { origin, size } = display.bounds();
    Some((display, point(origin.x + size.width * x, origin.y + size.height * y)))
}

pub struct Bar(WeakEntity<Root>);

impl Render for Bar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(root) = self.0.upgrade() else { return div() };
        let root = root.read(cx);
        let watching = root.users.iter().filter(|u| u.state.watching).count();
        let (for_mic, for_stop) = (self.0.clone(), self.0.clone());
        div()
            .size_full()
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .rounded_lg()
            .bg(rgb(theme::SURFACE))
            .font_family(theme::FONT_UI)
            .text_size(px(theme::SIZE_BODY))
            .text_color(rgb(theme::TEXT))
            .children(root.voice.map(|muted| {
                microphone_button(root, muted).on_click(move |_, _, cx| _ = for_mic.update(cx, |root, _| root.set_voice(Some(!muted))))
            }))
            .child(format!("{watching} watching"))
            .child(danger_button("stop-stream", "Stop stream").on_click(move |_, _, cx| _ = for_stop.update(cx, |root, cx| root.stop_stream(cx))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bar_shows_for_3_s() {
        let start = Instant::now();
        let at = |s: f32| start + Duration::from_secs_f32(s);
        let mut wish = Wish { until: at(3.), voice: None };
        assert!(wish.shows(at(2.9), None, false)); // the share started
        assert!(!wish.shows(at(3.), None, false));
        assert!(wish.shows(at(10.), Some(false), false)); // joined voice
        assert!(!wish.shows(at(13.), Some(false), false));
        assert!(wish.shows(at(20.), Some(true), false)); // muted
        assert!(wish.shows(at(22.), Some(true), true)); // the mouse is on it: longer
        assert!(wish.shows(at(24.9), Some(true), false));
        assert!(!wish.shows(at(25.), Some(true), false));
    }
}
