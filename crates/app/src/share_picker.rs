// The share picker: a modal with a live picture of each display, window or app. "Start stream"
// and "Change source" open it. Only its Share button starts or changes the stream.

use std::sync::Arc;

use gpui::{Context, Div, FontWeight, ObjectFit, RenderImage, SharedString, Stateful, Task, Window, div, img, prelude::*, px, relative, rgb, rgba};
use smallvec::smallvec;

use crate::model::{Audio, SOURCES, Source, audios};
use crate::widgets::{picker, primary_button, secondary_button, text_button};
use crate::{Root, capture, sketch, theme};

/// A card's width and its picture's height. One lone card gets a big one.
fn card_size(cards: usize) -> (f32, f32) {
    if cards == 1 { (480., 262.) } else { (234., 124.) }
}

pub struct SharePicker {
    tab: Source,
    /// None: still looking.
    cards: Option<Vec<Card>>,
    selected: Option<usize>,
    /// Used when Share is pressed.
    audio: Audio,
    error: Option<String>,
    _load: Task<()>,
}

struct Card {
    choice: capture::Choice,
    picture: Option<Arc<RenderImage>>,
}

enum Loaded {
    List(Vec<capture::Choice>),
    Picture(usize, image::RgbaImage),
}

impl Root {
    pub fn open_share_picker(&mut self, cx: &mut Context<Self>) {
        self.show_sources(Source::Display, None, cx);
    }

    pub fn close_share_picker(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.share_picker.take() {
            // gpui keeps drawn pictures in GPU memory until told.
            for picture in old.cards.into_iter().flatten().filter_map(|card| card.picture) {
                cx.drop_image(picture, None);
            }
            cx.notify();
        }
    }

    /// Opens a tab. The system can take a moment to list and draw its windows: a thread does it.
    fn show_sources(&mut self, tab: Source, error: Option<String>, cx: &mut Context<Self>) {
        let mut audio = self.share_picker.as_ref().map_or(self.settings.audio, |open| open.audio);
        if !audios(tab == Source::Display).contains(&audio) {
            audio = Audio::System;
        }
        self.close_share_picker(cx);
        let (out, loaded) = async_channel::unbounded();
        std::thread::spawn(move || {
            let choices = capture::choices(tab);
            if out.try_send(Loaded::List(choices.clone())).is_ok() {
                // Two pixels per point, for sharp screens.
                let (width, height) = card_size(choices.len());
                capture::pictures(&choices, (width as u32 * 2, height as u32 * 2), |i, picture| out.try_send(Loaded::Picture(i, picture)).is_ok());
            }
        });
        let load = cx.spawn(async move |this, cx| {
            while let Ok(loaded) = loaded.recv().await {
                let shown = this.update(cx, |root, cx| {
                    let Some(open) = &mut root.share_picker else { return };
                    match loaded {
                        Loaded::List(choices) => {
                            open.selected = (choices.len() == 1).then_some(0);
                            open.cards = Some(choices.into_iter().map(|choice| Card { choice, picture: None }).collect());
                        }
                        Loaded::Picture(i, picture) => {
                            if let Some(card) = open.cards.as_mut().and_then(|cards| cards.get_mut(i)) {
                                card.picture = Some(Arc::new(RenderImage::new(smallvec![image::Frame::new(picture)])));
                            }
                        }
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        });
        self.share_picker = Some(SharePicker { tab, cards: None, selected: None, audio, error, _load: load });
        cx.notify();
    }

    /// The Share button: streams the chosen card, or switches the running stream to it.
    fn share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = &self.share_picker else { return };
        let (tab, card) = (open.tab, open.selected.and_then(|i| open.cards.as_ref()?.get(i)));
        let Some(card) = card else { return };
        if let Err(error) = capture::choose(&card.choice) {
            return self.show_sources(tab, Some(error), cx); // gone meanwhile: a fresh list
        }
        self.settings.audio = open.audio;
        self.close_share_picker(cx);
        if self.streaming() {
            self.error = None;
            self.restart_capture(cx);
        } else {
            self.start_stream(window, cx);
        }
    }
}

impl SharePicker {
    pub fn render(&self, root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
        // Someone else may start while the picker is open, or the server go away.
        let ready = self.selected.is_some() && (root.streaming() || (root.streamer().is_none() && !root.server_away()));
        let tabs = SOURCES.iter().enumerate().map(|(i, &tab)| {
            let on = tab == self.tab;
            let (label, width) = match tab {
                Source::Display => ("Displays", 58.),
                Source::Window => ("Windows", 62.),
                Source::App => ("Apps", 34.),
            };
            div()
                .id(("share-tab", i))
                .cursor_pointer()
                .text_size(px(theme::SIZE_LARGE))
                .font_weight(if on { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .text_color(rgb(if on { theme::TEXT } else { theme::TEXT_DIM }))
                .hover(|s| s.text_color(rgb(theme::TEXT)))
                .child(label)
                .child(div().h(px(10.)).when(on, |d| d.child(sketch::underline(width, theme::SKETCH_AMBER))))
                .on_click(cx.listener(move |this, _, _, cx| this.show_sources(tab, None, cx)))
        });
        let tabs = div().flex().gap_6().children(tabs);
        let content = match self.cards.as_deref() {
            None => note("Looking…"),
            Some([]) if cfg!(target_os = "macos") => {
                note("Nothing to share here. If this stays empty, allow Screen Recording for this app in System Settings → Privacy & Security.")
            }
            Some([]) => note("Nothing to share here."),
            Some(cards) => div().flex().flex_wrap().gap_3().children(cards.iter().enumerate().map(|(i, card)| self.card(i, card, card_size(cards.len()), cx))),
        };
        let panel = div()
            .occlude() // a click inside does not reach the backdrop
            .relative()
            .w(px(784.))
            .max_w(relative(0.95))
            .h(px(660.))
            .max_h(relative(0.92))
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .rounded_xl()
            .bg(rgb(theme::SURFACE))
            .shadow_lg()
            .child(sketch::outline("share-picker", theme::SKETCH))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(
                        div()
                            .child(div().font_family(theme::FONT_BRAND).text_size(px(theme::SIZE_BRAND)).child("Share your screen"))
                            .child(div().text_color(rgb(theme::TEXT_DIM)).child("Pick what the room will see. Nothing is shared until you press Share.")),
                    )
                    .child(
                        text_button("share-close", "×")
                            .text_size(px(theme::SIZE_LARGE))
                            .on_click(cx.listener(|this, _, _, cx| this.close_share_picker(cx))),
                    ),
            )
            .child(tabs)
            .children(self.error.clone().map(|error| div().text_color(rgb(theme::DANGER)).child(error)))
            .child(div().id("share-cards").flex_1().min_h_0().overflow_y_scroll().p_1().child(content))
            .child(sketch::rule(theme::SKETCH))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(picker(
                        "share-audio",
                        "Audio",
                        audios(self.tab == Source::Display),
                        self.audio,
                        |r, v, _| {
                            if let Some(open) = &mut r.share_picker {
                                open.audio = v;
                            }
                        },
                        cx,
                    ))
                    .child(div().flex_1())
                    .child(
                        secondary_button("share-cancel", "Cancel", true)
                            .w(px(110.))
                            .on_click(cx.listener(|this, _, _, cx| this.close_share_picker(cx))),
                    )
                    .child(
                        primary_button("share", if root.streaming() { "Switch" } else { "Share" }, ready)
                            .w(px(140.))
                            .when(ready, |b| b.on_click(cx.listener(|this, _, window, cx| this.share(window, cx)))),
                    ),
            );
        div()
            .id("share-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .justify_center()
            .items_center()
            .bg(rgba(0x00000099))
            .on_click(cx.listener(|this, _, _, cx| this.close_share_picker(cx)))
            .child(panel)
    }

    fn card(&self, i: usize, card: &Card, (width, height): (f32, f32), cx: &mut Context<Root>) -> Stateful<Div> {
        let on = self.selected == Some(i);
        let line = |text: &str| div().truncate().child(SharedString::from(text.to_string()));
        div()
            .id(("share-card", i))
            .relative()
            .w(px(width))
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .rounded_lg()
            .bg(if on { rgba(theme::ACCENT_SUB) } else { rgba(theme::FIELD) })
            .cursor_pointer()
            .when(!on, |d| d.hover(|s| s.bg(rgba(theme::HOVER))))
            .child(
                div()
                    .h(px(height))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_md()
                    .overflow_hidden()
                    .bg(rgb(theme::BG_VIDEO))
                    .children(card.picture.clone().map(|picture| img(picture).size_full().object_fit(ObjectFit::Contain))),
            )
            .child(
                div()
                    .px_1()
                    .child(line(&card.choice.name).font_weight(FontWeight::SEMIBOLD).text_color(rgb(if on { theme::ACCENT } else { theme::TEXT })))
                    .child(line(&card.choice.detail).text_size(px(theme::SIZE_SMALL)).text_color(rgb(theme::TEXT_MUTE))),
            )
            .child(sketch::outline("share-card", if on { theme::SKETCH_AMBER } else { theme::BORDER_HI }))
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(open) = &mut this.share_picker {
                    open.selected = Some(i);
                }
                cx.notify();
            }))
    }
}

fn note(text: &'static str) -> Div {
    div().pt_6().text_color(rgb(theme::TEXT_DIM)).child(text)
}
