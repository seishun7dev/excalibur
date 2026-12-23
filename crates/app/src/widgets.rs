use std::fmt;

use gpui::{
    AnyElement, App, Context, Div, Entity, FontWeight, SharedString, Stateful, WeakEntity, Window, div, prelude::*, px, rgb, rgba,
};

use crate::{Root, sketch, theme};

// Big amber button (the web page's "welcome-btn").
pub fn primary_button(id: &'static str, label: impl Into<SharedString>, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .w_full()
        .py_3()
        .flex()
        .justify_center()
        .rounded_lg()
        .bg(rgb(theme::ACCENT))
        .text_color(rgb(theme::ACCENT_DARK_TEXT))
        .text_size(px(theme::SIZE_LARGE))
        .font_weight(FontWeight::SEMIBOLD)
        .opacity(if enabled { 1.0 } else { 0.5 })
        .when(enabled, |b| {
            b.cursor_pointer()
                .hover(|s| s.bg(rgb(theme::ACCENT_HI)))
        })
        .child(sketch::outline(id, theme::SKETCH_LIGHT))
        .child(label.into())
}

/// A bare "×" or word that can be clicked: at least 24 px each way.
pub fn text_button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .min_w(px(24.))
        .h(px(24.))
        .flex()
        .justify_center()
        .items_center()
        .text_color(rgb(theme::TEXT_DIM))
        .cursor_pointer()
        .hover(|s| s.text_color(rgb(theme::TEXT)))
        .child(label)
}

/// A part of the room that gpui keeps as drawn until `Root` changes. Each video picture draws
/// the window again: without this, up to 200 chat messages were laid out for every picture.
/// Use it with `cached` and a fixed size.
pub struct Panel {
    root: WeakEntity<Root>,
    draw: fn(&Root, &mut Context<Root>) -> AnyElement,
}

impl Panel {
    pub fn new(root: &Entity<Root>, draw: fn(&Root, &mut Context<Root>) -> AnyElement, cx: &mut App) -> Entity<Panel> {
        cx.new(|cx| {
            cx.observe(root, |_, _, cx| cx.notify()).detach();
            Panel { root: root.downgrade(), draw }
        })
    }
}

impl Render for Panel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let draw = self.draw;
        div().size_full().children(self.root.update(cx, |root, cx| draw(root, cx)).ok())
    }
}

// Outlined button.
pub fn secondary_button(id: &'static str, label: &'static str, enabled: bool) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .w_full()
        .py_3()
        .flex()
        .justify_center()
        .rounded_lg()
        .text_color(rgb(theme::TEXT))
        .text_size(px(theme::SIZE_LARGE))
        .font_weight(FontWeight::MEDIUM)
        .opacity(if enabled { 1.0 } else { 0.5 })
        .when(enabled, |b| {
            b.cursor_pointer().hover(|s| s.bg(rgba(theme::HOVER)))
        })
        .child(sketch::outline(id, theme::SKETCH))
        .child(label)
}

// Red outlined button (the web page's "btn-stop").
pub fn danger_button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .px_4()
        .py_2()
        .rounded_lg()
        .bg(rgba(theme::DANGER_SUB))
        .text_color(rgb(theme::DANGER))
        .text_size(px(theme::SIZE_BODY))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(rgba(theme::DANGER_RING)))
        .child(sketch::outline(id, theme::SKETCH_RED))
        .child(label)
}

// Small button: bars, cards and the stage.
pub fn small_button(id: &'static str, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .h(px(32.))
        .px_3()
        .flex()
        .flex_none()
        .items_center()
        .rounded_md()
        .bg(rgba(theme::HOVER))
        .text_size(px(theme::SIZE_SMALL))
        .text_color(rgb(theme::TEXT_DIM))
        .cursor_pointer()
        .hover(|s| s.bg(rgba(theme::BORDER)).text_color(rgb(theme::TEXT)))
        .child(sketch::outline(id, theme::SKETCH))
        .child(label)
}

/// A small button with a drawn sign (sketch.rs).
pub fn sign_button(id: &'static str, sign: impl IntoElement) -> Stateful<Div> {
    small_button(id, "").w(px(32.)).px_0().justify_center().child(sign)
}

// An on/off row: the label, and a small switch on the right.
pub fn switch(id: &'static str, label: &'static str, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .text_color(rgb(theme::TEXT_DIM))
        .child(label)
        .child(small_switch(id, on))
}

/// The switch alone.
pub fn small_switch(id: &'static str, on: bool) -> Div {
    div()
        .flex_none()
        .relative()
        .w(px(34.))
        .h(px(20.))
        .p(px(3.))
        .flex()
        .when(on, |track| track.justify_end())
        .rounded_full()
        .bg(if on { rgb(theme::ACCENT) } else { rgba(theme::BORDER) })
        .child(sketch::outline(id, if on { theme::SKETCH_LIGHT } else { theme::SKETCH }))
        .child(div().size(px(14.)).rounded_full().bg(rgb(if on { theme::ACCENT_DARK_TEXT } else { theme::TEXT_DIM })))
}

// Small uppercase label above a group of controls.
pub fn section_title(text: &'static str) -> Div {
    div()
        .text_size(px(theme::SIZE_TINY))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(theme::TEXT_MUTE))
        .child(text)
}

pub fn picker<T: Copy + PartialEq + fmt::Display + 'static>(
    id: &'static str,
    title: &'static str,
    options: &[T],
    selected: T,
    set: fn(&mut Root, T, &mut Context<Root>),
    cx: &mut Context<Root>,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(56.))
                .text_size(px(theme::SIZE_CAPTION))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT_DIM))
                .child(title),
        )
        .child(
            div().flex().flex_wrap().gap_1().children(
                options.iter().enumerate().map(|(i, &option)| {
                    let on = option == selected;
                    div()
                        .id((id, i))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .relative()
                        .when(on, |d| d.child(sketch::outline(id, theme::SKETCH_AMBER)))
                        .bg(if on {
                            rgba(theme::ACCENT_SUB)
                        } else {
                            rgba(theme::FIELD)
                        })
                        .text_color(if on {
                            rgb(theme::ACCENT)
                        } else {
                            rgb(theme::TEXT_DIM)
                        })
                        .text_size(px(theme::SIZE_SMALL))
                        .cursor_pointer()
                        .child(option.to_string())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            set(this, option, cx);
                            cx.notify();
                        }))
                }),
            ),
        )
}
