// The two screens, laid out as in the web page: the welcome card, and the room (top bar, people
// on the left, video, action bar). Sizes come only from the type scale in theme.rs.

use std::time::Duration;
use std::sync::atomic::Ordering::Relaxed;

use gpui::{
    AnyElement, BoxShadow, ClipboardItem, Context, Div, Entity, FontWeight, Hsla, Stateful, StyleRefinement, div, point, prelude::*, px, relative, rgb, rgba,
};

use crate::model::{CODECS, FPS, QUALITIES, SOUNDS, audios};
use crate::reactions::EMOJI;
use crate::room::LinkState;
use crate::textfield::TextField;
use crate::update::Step;
use crate::widgets::{danger_button, picker, primary_button, section_title, sign_button, small_button, switch, text_button};
use crate::{Knock, Root, capture, chat, metrics, people, sketch, theme};

fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

/// Soft light of one color around an element.
pub fn light(hex: u32, blur: f32) -> Vec<BoxShadow> {
    vec![BoxShadow { color: rgba(hex).into(), offset: point(px(0.), px(0.)), blur_radius: px(blur), spread_radius: px(0.), inset: false }]
}

/// A field with its label, an optional hint under it, and an optional button inside on the right.
fn field(label: &'static str, hint: Option<&'static str>, input: &Entity<TextField>, red: bool, inside: Option<AnyElement>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(theme::SIZE_CAPTION))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color(theme::TEXT_DIM))
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .rounded_lg()
                .border_1()
                .border_color(if red { rgba(theme::DANGER_RING) } else { rgba(theme::BORDER) })
                .bg(rgba(theme::FIELD))
                .child(div().flex_1().min_w_0().child(input.clone()))
                .children(inside),
        )
        .children(hint.map(|hint| div().text_size(px(theme::SIZE_SMALL)).text_color(color(theme::TEXT_MUTE)).child(hint)))
}

/// The first screen: a centered card, as in the web page.
pub fn welcome(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    let opening = root.opening();
    let rejoin = root.show_rejoin.then(|| {
        div()
            .flex()
            .items_center()
            .gap_3()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(rgba(theme::ACCENT_RING))
            .bg(rgba(theme::ACCENT_SUB))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_size(px(theme::SIZE_TINY)).font_weight(FontWeight::SEMIBOLD).text_color(color(theme::ACCENT)).child("LAST TIME"))
                    .child(div().truncate().child(format!("{} in {}", root.saved.name, root.saved.room))),
            )
            .child(small_button("rejoin", "Rejoin").text_color(color(theme::TEXT)).on_click(cx.listener(|this, _, window, cx| this.rejoin(window, cx))))
            .child(
                text_button("forget", "×")
                    .text_color(color(theme::TEXT_ON_AMBER))
                    .text_size(px(theme::SIZE_LARGE))
                    .on_click(cx.listener(|this, _, _, cx| this.forget_room(cx))),
            )
    });
    let eye = text_button("show-password", if root.password.read(cx).masked { "Show" } else { "Hide" })
        .text_size(px(theme::SIZE_SMALL))
        .on_click(cx.listener(|this, _, _, cx| {
            this.password.update(cx, |field, cx| {
                field.masked = !field.masked;
                cx.notify();
            });
        }));
    let corner = match root.knock {
        Knock::Waking => "Waking the server…",
        Knock::Ready => "Server ready",
        Knock::Asleep => "The server is asleep",
    };
    // An awake server answers in a second or two; more means that it wakes up.
    let waited = root.opening_since.map_or(0, |since| since.elapsed().as_secs());
    let waking = opening && waited >= 3;
    let button = match opening {
        true if waking => format!("Waking the server… {}:{:02}", waited / 60, waited % 60),
        true => "Opening…".into(),
        false => "Open the room".into(),
    };
    let waiting = waking.then(|| {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .text_size(px(theme::SIZE_SMALL))
            .text_color(color(theme::ACCENT))
            .child(div().flex_1().min_w_0().child("It sleeps while nobody uses it. This takes about a minute."))
            .child(text_button("cancel-opening", "Cancel").on_click(cx.listener(|this, _, _, cx| this.cancel_opening(cx))))
    });

    let card = div()
        .id("welcome-card")
        .w(px(420.))
        .p_8()
        .flex()
        .flex_col()
        .gap_4()
        .rounded_xl()
        .border_1()
        .border_color(rgba(theme::BORDER))
        .bg(rgb(theme::SURFACE))
        .shadow_lg()
        .when(root.saved.background_glow, |card| card.shadow(light(theme::GLOW, 140.)))
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
            if event.keystroke.key == "enter" {
                this.open_room(window, cx);
            }
        }))
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .child(div().font_family(theme::FONT_BRAND).text_size(px(theme::SIZE_DISPLAY)).line_height(px(theme::SIZE_DISPLAY * 1.1)).child("Excalibur"))
                .child(sketch::underline(150., theme::SKETCH_AMBER))
                .child(div().mt_1().text_color(color(theme::TEXT_DIM)).child("Make a room. Tell your friends the name. Stream.")),
        )
        .children(rejoin)
        .child(field("Your name", None, &root.name, root.missing == Some("name"), None))
        .child(field("Room", Some("Short, sayable. Friends type the same word."), &root.room_name, root.missing == Some("room"), None))
        .child(field(
            "Password (optional)",
            Some("Skip it if anyone you tell the room name may join."),
            &root.password,
            root.missing == Some("password"),
            Some(eye.into_any_element()),
        ))
        .child(primary_button("open", button, !opening).when(!opening, |b| b.on_click(cx.listener(|this, _, window, cx| this.open_room(window, cx)))))
        .children(waiting)
        .children(root.welcome_error.clone().map(|text| div().text_size(px(theme::SIZE_SMALL)).text_color(color(theme::DANGER)).child(text)))
        .child(
            div()
                .flex()
                .flex_col()
                .text_center()
                .text_size(px(theme::SIZE_SMALL))
                .text_color(color(theme::TEXT_MUTE))
                .child("Friends type the same room name on their computer to join.")
                .child("No accounts. Your stream goes straight from computer to computer."),
        );

    div()
        .id("screen-welcome")
        .size_full()
        .relative()
        .flex()
        .justify_center()
        .items_center()
        .child(card)
        .child(div().absolute().bottom(px(14.)).left(px(18.)).text_size(px(theme::SIZE_SMALL)).text_color(color(theme::TEXT_MUTE)).child(corner))
        .child(
            div()
                .absolute()
                .bottom(px(14.))
                .right(px(18.))
                .flex()
                .items_center()
                .gap_3()
                .children(update_button(root, cx))
                .font_family(theme::FONT_MONO)
                .text_size(px(theme::SIZE_CAPTION))
                .text_color(color(theme::TEXT_MUTE))
                .child(format!("v{}", env!("CARGO_PKG_VERSION"))),
        )
}

/// The green download icon: a newer app is out. A click installs it and restarts.
fn update_button(root: &Root, cx: &mut Context<Root>) -> Option<Stateful<Div>> {
    let (update, step) = root.update.as_ref()?;
    let label = match step {
        Step::Offered => format!("v{}", update.version),
        Step::Loading => "Updating…".into(),
        Step::Ready => "Restart".into(),
    };
    let button = div()
        .id("update")
        .h(px(32.))
        .px_3()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .rounded_md()
        .bg(rgba(theme::HOVER))
        .font_family(theme::FONT_UI)
        .text_size(px(theme::SIZE_SMALL))
        .text_color(rgb(theme::VOICE))
        .child(sketch::download())
        .child(label);
    Some(if *step == Step::Loading {
        button
    } else {
        button.cursor_pointer().hover(|s| s.bg(rgba(theme::BORDER))).on_click(cx.listener(|this, _, _, cx| this.install_update(cx)))
    })
}

/// The room, as in the web page.
pub fn room(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    let video = video_area(root, cx);
    // The video's full screen: the video alone. Esc or the green window button leaves it.
    if root.full_screen {
        return div().id("screen-room").size_full().bg(rgb(theme::BG_VIDEO)).child(video);
    }
    let main = div()
        .id("content-area")
        .flex_1()
        .min_w_0()
        .h_full()
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
        .child(video)
        .when(root.chat_open, |d| {
            let size = StyleRefinement::default().flex_none().w_full().h(px(220.));
            d.child(root.chat_panel.clone().cached(size))
        })
        .child(action_bar(root, cx));

    let rail = StyleRefinement::default().flex_none().w(px(260.)).h_full();
    let mut page = div()
        .id("screen-room")
        .size_full()
        .relative()
        // The video is drawn first: its light goes behind the top bar and the people.
        .flex()
        .flex_col_reverse()
        .child(div().id("main-row").flex_1().min_h_0().flex().flex_row_reverse().child(main).child(root.left_rail.clone().cached(rail)))
        .child(top_bar(root, cx));
    if root.settings_open {
        page = page.child(settings(root, cx));
    }
    if root.changes_open {
        page = page.child(changes(cx));
    }
    if let Some(open) = &root.share_picker {
        page = page.child(open.render(root, cx));
    }
    page
}

fn top_bar(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    let s = root.settings;
    let here = root.users.len();
    div()
        .id("top-bar")
        .h(px(60.))
        .flex_none()
        .px_6()
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(rgba(theme::BORDER))
        .child(
            div()
                .flex()
                .items_center()
                .gap_4()
                .child(div().font_family(theme::FONT_BRAND).text_size(px(theme::SIZE_BRAND)).child("Excalibur"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .border_1()
                        .border_color(rgba(theme::ACCENT_RING))
                        .bg(rgba(theme::ACCENT_SUB))
                        .text_size(px(theme::SIZE_SMALL))
                        .text_color(color(theme::ACCENT))
                        .child(div().size(px(6.)).rounded_full().bg(rgb(theme::ACCENT)))
                        .child(div().font_family(theme::FONT_MONO).child(root.saved.room.clone()))
                        .when(root.has_password, |chip| chip.child(sketch::lock()))
                        .child(div().text_color(color(theme::TEXT_ON_AMBER)).child(format!("{here} here"))),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .when(root.streaming(), |d| {
                    d.child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(theme::SIZE_CAPTION))
                            .text_color(color(theme::TEXT_DIM))
                            .child(format!("{} · {}", s.quality, s.fps)),
                    )
                })
                .child(
                    div().flex().items_center().gap_2().children(update_button(root, cx)).child(sign_button("changes-button", sketch::list()).on_click(cx.listener(|this, _, _, cx| {
                        this.changes_open = true;
                        cx.notify();
                    }))).child(sign_button("settings-button", sketch::gear()).on_click(cx.listener(|this, _, _, cx| {
                        this.settings_open = !this.settings_open;
                        cx.notify();
                    }))),
                ),
        )
}

pub fn left_rail(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    let copy_row = |id: &'static str, label: &'static str, value: String, shown: String| {
        div()
            .id(id)
            .px_3()
            .py_2()
            .flex()
            .items_center()
            .justify_between()
            .rounded_md()
            .border_1()
            .border_color(rgba(theme::BORDER))
            .bg(rgba(theme::FIELD))
            .cursor_pointer()
            .hover(|s| s.border_color(rgba(theme::BORDER_HI)))
            .child(
                div()
                    .min_w_0()
                    .child(div().text_size(px(theme::SIZE_TINY)).text_color(color(theme::TEXT_ON_AMBER)).child(label))
                    .child(div().truncate().font_family(theme::FONT_MONO).font_weight(FontWeight::SEMIBOLD).child(shown)),
            )
            .child(div().text_size(px(theme::SIZE_CAPTION)).text_color(color(theme::TEXT_ON_AMBER)).child("copy"))
            .on_click(move |_, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(value.clone())))
    };
    let password = root.saved.password.clone();
    let alone = root.users.len() < 2;
    let open = alone || root.invite_open;
    let tell = div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_lg()
        .border_1()
        .border_color(rgba(theme::ACCENT_RING))
        .bg(rgba(theme::ACCENT_SUB))
        .child(
            div()
                .id("invite")
                .m(px(-12.)) // the whole line can be clicked, up to the card's edge
                .p_3()
                .text_size(px(theme::SIZE_TINY))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(color(theme::ACCENT))
                .child(match () {
                    _ if alone => "TELL A FRIEND",
                    _ if open => "TELL A FRIEND  −",
                    _ => "TELL A FRIEND  +",
                })
                .when(!alone, |d| {
                    d.cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                        this.invite_open = !this.invite_open;
                        cx.notify();
                    }))
                }),
        )
        .when(open, |d| {
            d.child(div().text_size(px(theme::SIZE_SMALL)).text_color(color(theme::TEXT_ON_AMBER)).child("Say this out loud. They type it on their computer:"))
                .child(copy_row("copy-room", "ROOM", root.saved.room.clone(), root.saved.room.clone()))
        })
        .when(open && root.has_password, |d| {
            let shown = if root.show_password { password.clone() } else { "••••••••".into() };
            d.child(copy_row("copy-password", "PASSWORD", password.clone(), shown)).child(
                text_button("reveal-password", if root.show_password { "Hide password" } else { "Show password" })
                    .text_size(px(theme::SIZE_CAPTION))
                    .text_color(color(theme::TEXT_ON_AMBER))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_password = !this.show_password;
                        cx.notify();
                    })),
            )
        });

    // Only news: the rest shows in the list and on the video.
    let away = root.server_away().then(|| {
        let status = if root.retried.is_some_and(|at| at.elapsed() < Duration::from_secs(3)) { "Trying…" } else { "Server away" };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgba(theme::HOVER))
            .child(div().flex_none().size(px(6.)).rounded_full().bg(rgb(theme::ACCENT)))
            .child(div().flex_1().min_w_0().text_size(px(theme::SIZE_SMALL)).text_color(color(theme::TEXT_DIM)).child(status))
            .child(text_button("reconnect", "Retry").on_click(cx.listener(|this, _, _, cx| this.reconnect(cx))))
    });

    div()
        .id("left-rail")
        .size_full()
        .p_4()
        .flex()
        .flex_col()
        .gap_3()
        .border_r_1()
        .border_color(rgba(theme::BORDER))
        .bg(rgb(theme::SURFACE))
        .child(section_title("IN THE ROOM"))
        .child(people::list(root, cx).flex_1().min_h_0())
        .child(tell)
        .children(away)
}

/// Short messages and the error box, at the top of the video: also seen in full screen.
fn messages(root: &Root, cx: &mut Context<Root>) -> Div {
    let toasts = root.toasts.iter().map(|(_, text)| {
        div().px_4().py_2().rounded_md().shadow_lg().bg(rgb(theme::BG)).border_1().border_color(rgba(theme::BORDER_HI)).text_size(px(theme::SIZE_SMALL)).child(text.clone())
    });
    let error = root.error.clone().map(|(title, text)| {
        div()
            .flex()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(rgba(theme::DANGER_RING))
            .bg(rgb(theme::BG))
            .shadow_lg()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().font_weight(FontWeight::SEMIBOLD).text_color(color(theme::DANGER)).child(title))
                    .child(div().text_size(px(theme::SIZE_SMALL)).text_color(color(theme::TEXT_DIM)).child(text)),
            )
            .child(
                text_button("dismiss-error", "×")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.error = None;
                        cx.notify();
                    })),
            )
    });
    div()
        .absolute()
        .top(px(14.))
        .left_0()
        .right_0()
        .flex()
        .flex_col()
        .items_center()
        .gap_2()
        .children(toasts)
        .children(error.map(|error| error.max_w(px(440.))))
}

/// The emoji buttons, while there is a stream.
fn reaction_buttons(root: &Root, cx: &mut Context<Root>) -> Option<Div> {
    let stream = root.streaming() || root.streamer().is_some();
    stream.then(|| {
        div().flex().flex_none().children(EMOJI.map(|emoji| {
            div()
                .id(emoji)
                .w(px(28.))
                .h(px(32.))
                .flex()
                .justify_center()
                .items_center()
                .cursor_pointer()
                .child(emoji)
                .rounded_md()
                .text_size(px(theme::SIZE_LARGE))
                .hover(|s| s.bg(rgba(theme::BORDER)))
                .on_click(cx.listener(move |this, _, _, cx| this.react(emoji, cx)))
        }))
    })
}

/// The video box: our preview or the watched stream, or a line that says what to press. Only the buttons start and stop.
fn video_area(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    #[allow(unused_mut)] // set again on the Mac
    let mut view: Option<AnyElement> = root.frames.clone().map(|f| div().size_full().child(f).into_any_element());
    #[cfg(target_os = "macos")]
    if let Some(video) = &root.video {
        view = Some(div().size_full().child(video.clone()).into_any_element());
    }
    let streaming = root.streaming();
    let stage = |title: String, line: String, line_color: u32| {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_1()
            .justify_center()
            .items_center()
            .child(div().text_size(px(theme::SIZE_LARGE)).child(title))
            .child(div().text_size(px(theme::SIZE_SMALL)).text_color(color(line_color)).child(line))
            .into_any_element()
    };
    let streamer = root.streamer().map_or("the streamer", |u| &u.name);
    let source = root.source.as_ref().and_then(|id| root.users.iter().find(|u| u.id == *id)).map_or(streamer, |u| &u.name);
    // Over the watched video: what we wait for.
    let mut waiting = None;
    let content = if streaming && root.live_since.is_none() {
        stage("Starting…".into(), "Your stream begins in a moment.".into(), theme::TEXT_MUTE)
    } else if streaming && root.hide_preview {
        let viewers = match root.users.iter().filter(|u| u.state.watching).count() {
            0 => "Nobody is watching yet.".into(),
            1 => "1 person is watching.".into(),
            n => format!("{n} people are watching."),
        };
        stage("You're live".into(), viewers, theme::TEXT_DIM)
    } else if let Some(view) = view {
        if root.watching {
            waiting = match root.link {
                LinkState::Interrupted => Some("Connection interrupted. Trying to get it back…".into()),
                LinkState::Asking => Some(format!("Waiting for {source} to accept…")),
                LinkState::Connecting => Some(format!("Connecting to {source}…")),
                LinkState::Connected if !root.has_picture(cx) => Some("Waiting for the first picture…".to_string()),
                LinkState::Connected => None,
            };
            // The view itself says why no picture will come.
            waiting = waiting.filter(|_| !root.frames.as_ref().is_some_and(|f| f.read(cx).failed()));
        }
        view
    } else if root.streamer().is_some() {
        let line = if root.server_away() { "You can watch when the server is back" } else { "Press Watch stream to see it" };
        stage(format!("{streamer} is streaming"), line.into(), theme::ACCENT)
    } else {
        let line = if root.server_away() { "You can share when the server is back" } else { "Press Start stream to share your screen" };
        stage("Nothing is streaming yet".into(), line.into(), theme::ACCENT)
    };
    let waiting = waiting.map(|text| {
        div().absolute().inset_0().flex().justify_center().items_center().child(
            div().px_4().py_2().rounded_full().bg(rgba(0x000000b3)).text_color(rgb(0xffffff)).child(text),
        )
    });
    let live = root.live_since.map(|since| {
        let s = since.elapsed().as_secs();
        if s >= 3600 { format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{:02}:{:02}", s / 60, s % 60) }
    });

    // The video's own light replaces the amber one, and shows through the empty bars too.
    let glow = root.glow.clone().filter(|_| root.saved.video_glow);
    let frame = div()
        .id("video-wrapper")
        .size_full()
        .relative()
        .overflow_hidden()
        .rounded_xl()
        .border_1()
        .border_color(rgba(theme::BORDER))
        .when(glow.is_none(), |d| {
            d.bg(rgb(theme::BG_VIDEO))
                .when(root.saved.background_glow && !root.full_screen, |d| d.shadow(light(theme::GLOW, 60.)))
        })
        .child(content)
        .children(waiting)
        .child(root.reactions.clone())
        .children(live.filter(|_| root.show_controls()).map(|time| {
            div()
                .absolute()
                .top(px(14.))
                .left(px(14.))
                .px_3()
                .py_1()
                .flex()
                .items_center()
                .gap_2()
                .rounded_full()
                .bg(rgba(0x00000099))
                .font_family(theme::FONT_MONO)
                .text_size(px(theme::SIZE_CAPTION))
                .text_color(rgb(0xffffff))
                .child(div().size(px(6.)).rounded_full().bg(rgb(0xff5a4f)))
                .child("LIVE")
                .child(div().text_color(rgba(0xffffffb3)).child(time))
        }))
        .when(root.show_controls(), |d| {
            let preview = streaming.then(|| {
                small_button("preview-button", if root.hide_preview { "Show preview" } else { "Hide preview" })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_preview(cx)))
            });
            let picture = root.watching || (streaming && !root.hide_preview);
            let full_screen = (picture || root.full_screen).then(|| {
                small_button("full-screen", if root.full_screen { "Exit full screen (Esc)" } else { "Full screen" })
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_full_screen(window, cx)))
            });
            let mute = root.watching.then(|| {
                small_button("mute", if root.muted { "Unmute stream" } else { "Mute stream" }).on_click(cx.listener(|this, _, _, cx| this.toggle_mute(cx)))
            });
            // In the window these two are in the action bar.
            let reactions = root.full_screen.then(|| reaction_buttons(root, cx)).flatten();
            let microphone = root.voice.filter(|_| root.full_screen).map(|muted| own_microphone(root, muted, cx));
            let on_video = |button: AnyElement| div().rounded_md().bg(rgba(0x00000099)).child(button);
            let buttons = [reactions.map(Div::into_any_element), preview.map(Stateful::into_any_element), microphone.map(Stateful::into_any_element), mute.map(Stateful::into_any_element), full_screen.map(Stateful::into_any_element)];
            d.child(
                div()
                    .absolute()
                    .bottom(px(12.))
                    .right(px(12.))
                    .flex()
                    .gap_2()
                    .children(buttons.into_iter().flatten().map(on_video)),
            )
        })
        .child(messages(root, cx))
        .on_mouse_move(cx.listener(|this, _, _, cx| this.on_video_mouse_move(cx)));
    div().id("video-area").flex_1().size_full().min_h_0().relative().children(glow).child(frame)
}

/// Chat under the video, as in the web page. Enter sends.
pub fn chat_panel(root: &Root, cx: &mut Context<Root>) -> Div {
    let now = chat::now();
    let messages = root.messages.iter().map(|m| {
        div()
            .flex_none()
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(theme::SIZE_SMALL))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color(if m.mine { theme::VOICE } else { theme::ACCENT }))
                            .child(if m.mine { format!("{} (you)", m.name) } else { m.name.clone() }),
                    )
                    .child(
                        div()
                            .font_family(theme::FONT_MONO)
                            .text_size(px(theme::SIZE_TINY))
                            .text_color(color(theme::TEXT_MUTE))
                            .child(chat::ago(m.at, now)),
                    ),
            )
            .child(m.text.clone())
    });
    let away = root.server_away();
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded_xl()
        .border_1()
        .border_color(rgba(theme::BORDER))
        .bg(rgb(theme::SURFACE))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(rgba(theme::BORDER))
                .text_size(px(theme::SIZE_SMALL))
                .text_color(color(theme::TEXT_DIM))
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Chat"))
                .child(text_button("chat-close", "Hide").on_click(cx.listener(|this, _, _, cx| this.toggle_chat(cx)))),
        )
        .child(
            div()
                .id("chat-messages")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&root.chat_scroll)
                .px_4()
                .py_2()
                .flex()
                .flex_col()
                .gap_2()
                .when(root.messages.is_empty(), |d| {
                    d.child(div().text_size(px(theme::SIZE_SMALL)).text_color(color(theme::TEXT_MUTE)).child("No messages yet. Say hello!"))
                })
                .children(messages),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .border_t_1()
                .border_color(rgba(theme::BORDER))
                .when(away, |d| d.child(div().text_color(color(theme::TEXT_MUTE)).child("Chat is paused until the server is back.")))
                .when(!away, |d| {
                    d.on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.key == "enter" {
                            this.send_chat(cx);
                        }
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .border_1()
                            .border_color(rgba(theme::BORDER))
                            .bg(rgba(theme::FIELD))
                            .child(root.chat_input.clone()),
                    )
                    .child(small_button("chat-send", "Send").on_click(cx.listener(|this, _, _, cx| this.send_chat(cx))))
                }),
        )
}

/// In voice: turns our microphone off or on.
fn own_microphone(root: &Root, muted: bool, cx: &mut Context<Root>) -> Stateful<Div> {
    microphone_button(root, muted).on_click(cx.listener(move |this, _, _, _| this.set_voice(Some(!muted))))
}

/// Red: off. Green: it hears us talk.
pub fn microphone_button(root: &Root, muted: bool) -> Stateful<Div> {
    small_button("microphone", if muted { "Mic off" } else { "Mic on" })
        .gap_2()
        .when(muted, |b| b.text_color(rgb(theme::DANGER)))
        .when(!muted && root.talking.contains(&root.me), |b| b.text_color(rgb(theme::VOICE)))
        .child(sketch::microphone(muted))
}

fn action_bar(root: &Root, cx: &mut Context<Root>) -> Div {
    let away = root.server_away();
    let main = if root.streaming() {
        danger_button("stop-stream", "Stop stream").on_click(cx.listener(|this, _, _, cx| this.stop_stream(cx))).into_any_element()
    } else if root.watching {
        danger_button("stop-watch", "Stop watching").on_click(cx.listener(|this, _, _, cx| this.stop_watch(cx))).into_any_element()
    } else if root.streamer().is_some() {
        primary_button("watch", "Watch stream", !away)
            .w(px(180.))
            .when(!away, |b| b.on_click(cx.listener(|this, _, window, cx| this.start_watch(None, window, cx))))
            .into_any_element()
    } else {
        // While the server is away nobody could reach a new stream.
        primary_button("start", "Start stream", !away)
            .w(px(180.))
            .when(!away, |b| b.on_click(cx.listener(|this, _, _, cx| this.open_share_picker(cx))))
            .into_any_element()
    };
    // A small window: the right half goes on a second line.
    let right = div()
        .ml_auto()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .children(reaction_buttons(root, cx))
        .when(!root.chat_open, |d| {
            d.child(
                small_button("chat-open", "Chat")
                    .gap_2()
                    .when(root.unread, |b| b.child(div().size(px(8.)).rounded_full().bg(rgb(theme::DANGER))))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_chat(cx))),
            )
        })
        .child(small_button("leave", "Leave room").on_click(cx.listener(|this, _, _, cx| this.leave_room(cx))));
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(main)
        .when(root.streaming(), |d| {
            d.child(small_button("change-source", "Change source").on_click(cx.listener(|this, _, _, cx| this.open_share_picker(cx))))
        })
        .map(|d| match root.voice {
            None => d.child(small_button("join-voice", "Join voice").on_click(cx.listener(|this, _, _, _| this.set_voice(Some(false))))),
            Some(muted) => d
                .child(own_microphone(root, muted, cx))
                .child(small_button("leave-voice", "Leave voice").on_click(cx.listener(|this, _, _, _| this.set_voice(None)))),
        })
        .child(right)
}

/// The gear's modal. Nothing here starts a stream.
fn settings(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    let s = root.settings;
    let content = div()
        .flex()
        .flex_col()
        .gap_3()
        .child(section_title("STREAM"))
        .child(picker(
            "audio",
            "Audio",
            audios(capture::shares_display()),
            s.audio,
            |r, v, cx| {
                r.settings.audio = v;
                r.restart_capture(cx);
            },
            cx,
        ))
        .child(picker(
            "quality",
            "Quality",
            &QUALITIES,
            s.quality,
            |r, v, cx| {
                r.settings.quality = v;
                r.restart_capture(cx);
            },
            cx,
        ))
        .child(picker(
            "fps",
            "FPS",
            &FPS,
            s.fps,
            |r, v, cx| {
                r.settings.fps = v;
                r.restart_capture(cx);
            },
            cx,
        ))
        .child(picker("sound", "Sound", &SOUNDS, s.sound, |r, v, _| r.settings.sound = v, cx))
        .child(picker("codec", "Codec", &CODECS, s.codec, |r, v, _| r.settings.codec = v, cx))
        .child(
            div()
                .text_size(px(theme::SIZE_SMALL))
                .text_color(color(theme::TEXT_MUTE))
                .child("Sound and Codec count from the next Start stream."),
        )
        .child(sketch::rule(theme::SKETCH))
        .child(section_title("LOOK"))
        .child(switch("video-glow", "Video glow (while watching)", root.saved.video_glow).on_click(cx.listener(|this, _, _, cx| {
            this.saved.video_glow = !this.saved.video_glow;
            crate::glow::ON.store(this.saved.video_glow, Relaxed);
            crate::store::save(&this.saved);
            cx.notify();
        })))
        .child(switch("background-glow", "Background glow", root.saved.background_glow).on_click(cx.listener(|this, _, _, cx| {
            this.saved.background_glow = !this.saved.background_glow;
            crate::store::save(&this.saved);
            cx.notify();
        })))
        .child(sketch::rule(theme::SKETCH))
        .child(
            section_title(if root.tools_open { "TOOLS  −" } else { "TOOLS  +" })
                .id("tools")
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.tools_open = !this.tools_open;
                    cx.notify();
                })),
        )
        .when(root.tools_open, |d| {
            d.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(small_button("save-frame", "Save frame").on_click(|_, _, _| crate::snapshot::request()))
                    .child(small_button("logs", if metrics::LOGS.load(Relaxed) { "Logs: on" } else { "Logs: off" }).on_click(cx.listener(|_, _, _, cx| {
                        metrics::LOGS.fetch_xor(true, Relaxed);
                        cx.notify();
                    })))
                    .child(small_button("stats", if root.show_stats { "Hide stats" } else { "Show stats" }).on_click(cx.listener(|this, _, _, cx| this.toggle_stats(cx)))),
            )
        });
    modal("Settings", 74., content, cx)
}

/// What is new in each version, from CHANGELOG.md.
fn changes(cx: &mut Context<Root>) -> Stateful<Div> {
    let lines = include_str!("../../../CHANGELOG.md").lines().filter_map(|line| {
        let version = line.strip_prefix("## ").map(|version| section_title(version).pt_2());
        version.or_else(|| Some(div().flex().gap_2().child("•").child(div().flex_1().min_w_0().child(line.strip_prefix("- ")?))))
    });
    modal("What's new", 94., div().flex().flex_col().gap_1().children(lines), cx)
}

/// A window over the room. A click outside, × or Esc closes it.
fn modal(title: &'static str, title_width: f32, content: Div, cx: &mut Context<Root>) -> Stateful<Div> {
    let close = |this: &mut Root, _: &gpui::ClickEvent, _: &mut gpui::Window, cx: &mut Context<Root>| {
        (this.settings_open, this.changes_open) = (false, false);
        cx.notify();
    };
    let head = div()
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .child(div().font_family(theme::FONT_BRAND).text_size(px(theme::SIZE_BRAND)).child(title))
                .child(sketch::underline(title_width, theme::SKETCH_AMBER)),
        )
        .child(text_button("modal-close", "×").text_size(px(theme::SIZE_LARGE)).on_click(cx.listener(close)));
    // The pencil frame stays in place while the content scrolls.
    let panel = div()
        .occlude() // a click inside does not reach the backdrop
        .relative()
        .w(px(440.))
        .max_h(relative(0.9))
        .flex()
        .flex_col()
        .rounded_xl()
        .bg(rgb(theme::SURFACE))
        .shadow_lg()
        .child(div().id(title).min_h_0().overflow_y_scroll().p_6().flex().flex_col().gap_3().child(head).child(content))
        .child(sketch::outline("settings", theme::SKETCH));
    div()
        .id("modal-backdrop")
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .justify_center()
        .items_center()
        .bg(rgba(0x00000099))
        .on_click(cx.listener(close))
        .child(panel)
}
