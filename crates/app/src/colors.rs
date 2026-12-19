// The Colors window (Cmd-K): one row per setting in tone.rs. Click - or + to change it
// (Shift-click: 10 steps), click the value to reset it. The next captured frame uses it, so
// the stream (and the Windows viewer) changes at once.

use gpui::{App, AppContext, Bounds, Context, TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::*, px, rgb, size};

use crate::theme;
use crate::tone::{self, PARAMS};

pub struct Colors;

/// Opens the Colors window.
pub fn open(cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(320.), px(560.)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("Colors".into()), ..Default::default() }),
            ..Default::default()
        },
        |_, cx| cx.new(|_| Colors),
    )
    .detach_and_log_err(cx);
}

fn button(id: (&'static str, usize), label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w(px(28.))
        .flex()
        .justify_center()
        .rounded_md()
        .border_1()
        .border_color(gpui::rgba(theme::BORDER_HI))
        .cursor_pointer()
        .hover(|s| s.bg(gpui::rgba(theme::HOVER)))
        .child(label)
}

impl Render for Colors {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let values = tone::current();
        let rows = PARAMS.iter().enumerate().map(|(i, param)| {
            let change = move |sign: f64| {
                move |_: &mut Colors, event: &gpui::ClickEvent, _: &mut Window, cx: &mut Context<Colors>| {
                    let steps = if event.modifiers().shift { 10.0 } else { 1.0 };
                    tone::set(i, tone::current()[i] + sign * steps * param.step);
                    cx.notify();
                }
            };
            let changed = (values[i] - param.default).abs() > 1e-9;
            div()
                .flex()
                .items_center()
                .gap_2()
                .py(px(3.))
                .child(div().flex_1().child(param.name))
                .child(button(("minus", i), "-").on_click(cx.listener(change(-1.0))))
                .child(
                    div()
                        .id(("value", i))
                        .w(px(64.))
                        .flex()
                        .justify_center()
                        .cursor_pointer()
                        .font_family(theme::FONT_MONO)
                        .text_color(rgb(if changed { theme::ACCENT } else { theme::TEXT }))
                        .on_click(cx.listener(move |_, _, _, cx| {
                            tone::set(i, param.default);
                            cx.notify();
                        }))
                        .child(format!("{:.3}", values[i])),
                )
                .child(button(("plus", i), "+").on_click(cx.listener(change(1.0))))
        });
        div()
            .size_full()
            .p_3()
            .bg(rgb(theme::BG))
            .text_color(rgb(theme::TEXT))
            .text_size(px(13.))
            .children(rows)
            .child(
                div()
                    .pt_2()
                    .text_color(rgb(theme::TEXT_DIM))
                    .child("Shift-click: 10 steps. Click a value: reset."),
            )
    }
}
