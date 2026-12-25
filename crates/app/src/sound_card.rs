// The sound card at the bottom left: how loud the stream plays, our microphone, joining and leaving
// voice, silence for all friends (the headphones), and which speakers and microphone we use. A click on
// a device's name turns the card over to the list. Also the ring on a friend's row: how loud they play for us.
//
// The card never grows. The choices are kept in store.rs; the room task (room.rs) uses them.

use gpui::{
    AnyElement, App, ClickEvent, Context, Div, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Stateful, Window, canvas, div, prelude::*, px,
    rgb, rgba,
};

use crate::room::Cmd;
use crate::screens::light;
use crate::widgets::small_switch;
use crate::{Root, sketch, store, theme};

const WIDTH: f32 = 228.;
const HEIGHT: f32 = 176.;
/// The part of the front with the devices.
const STRIP: f32 = 48.;
/// The space to the left and right of the lists.
const MARGIN: f32 = 12.;

/// The two back sides.
#[derive(Clone, Copy, PartialEq)]
pub enum Side {
    HearThrough,
    SpeakInto,
}

/// Something with a volume.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Knob {
    Stream,
    /// By name, as in the saved settings.
    Friend(String),
}

impl Knob {
    /// In %. 100: as it comes.
    fn most(&self) -> u32 {
        if *self == Knob::Stream { 100 } else { 200 }
    }
}

/// The mouse holds a knob.
pub struct Turn {
    knob: Knob,
    from: Point<Pixels>,
    /// The volume then.
    first: u32,
    /// It moved: not a click.
    moved: bool,
}

/// The volume after the mouse went `by` pixels up or right.
fn turned(first: u32, by: f32, most: u32) -> u32 {
    let volume = first as f32 + by * most as f32 / 160.;
    let volume = ((volume / 5.).round() * 5.).clamp(0., most as f32) as u32;
    if most > 100 && volume.abs_diff(100) <= 5 { 100 } else { volume } // easy to find again
}

impl Root {
    /// In %.
    pub fn volume(&self, knob: &Knob) -> u32 {
        match knob {
            Knob::Stream => self.saved.card.stream,
            Knob::Friend(name) => self.saved.card.people.get(name).copied().unwrap_or(100),
        }
    }

    fn set_volume(&mut self, knob: &Knob, volume: u32) {
        match knob {
            Knob::Stream => self.saved.card.stream = volume,
            Knob::Friend(name) if volume == 100 => _ = self.saved.card.people.remove(name),
            Knob::Friend(name) => _ = self.saved.card.people.insert(name.clone(), volume),
        }
        self.use_card();
    }

    /// The room takes over what the card says now.
    fn use_card(&self) {
        if let Some(room) = &self.room {
            room.send(Cmd::SoundCard(self.saved.card.clone()));
        }
    }

    /// The mouse turns this knob now.
    pub fn turning(&self, knob: &Knob) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.moved && turn.knob == *knob)
    }

    /// A click on a knob, or Mute stream: silent, and back to how loud it was.
    pub fn silence(&mut self, knob: Knob, cx: &mut Context<Self>) {
        let volume = match self.volume(&knob) {
            0 => self.before.remove(&knob).unwrap_or(100),
            loud => {
                self.before.insert(knob.clone(), loud);
                0
            }
        };
        self.set_volume(&knob, volume);
        store::save(&self.saved);
        cx.notify();
    }

    fn turn(&mut self, to: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(turn) = &mut self.turn else { return };
        let by = (to.x - turn.from.x + turn.from.y - to.y).as_f32();
        if !turn.moved && by.abs() < 4. {
            return;
        }
        turn.moved = true;
        let (knob, volume) = (turn.knob.clone(), turned(turn.first, by, turn.knob.most()));
        if volume != self.volume(&knob) {
            self.set_volume(&knob, volume);
        }
        cx.notify();
    }

    fn let_go(&mut self, cx: &mut Context<Self>) {
        match self.turn.take() {
            Some(turn) if !turn.moved => self.silence(turn.knob, cx),
            Some(turn) => {
                if self.volume(&turn.knob) == 0 && turn.first > 0 {
                    self.before.insert(turn.knob, turn.first); // a click brings it back
                }
                store::save(&self.saved);
            }
            None => {}
        }
        cx.notify();
    }

    fn choose_device(&mut self, side: Side, id: String, cx: &mut Context<Self>) {
        match side {
            Side::HearThrough => (self.saved.card.output, self.card_side) = (id, None),
            Side::SpeakInto => self.saved.card.input = id, // Studio voice is here too: stay
        }
        self.use_card();
        store::save(&self.saved);
        cx.notify();
    }
}

/// Follows the mouse while it holds a knob, also outside of the knob. Always there: a quick click
/// ends before the next picture is drawn.
pub fn follow_mouse(cx: &mut Context<Root>) -> impl IntoElement + use<> {
    let root = cx.entity();
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let of = root.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase.bubble() && of.read(cx).turn.is_some() {
                    of.update(cx, |root, cx| match event.pressed_button {
                        Some(MouseButton::Left) => root.turn(event.position, cx),
                        _ => root.let_go(cx), // we did not see the button go up
                    });
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if phase.bubble() && event.button == MouseButton::Left && root.read(cx).turn.is_some() {
                    root.update(cx, |root, cx| root.let_go(cx));
                }
            });
        },
    )
    .absolute()
    .size_0()
}

/// Makes a round knob of `d`: drag up or right for louder, click for silence.
fn knob(d: Stateful<Div>, knob: Knob, cx: &mut Context<Root>) -> Stateful<Div> {
    d.cursor_ns_resize().on_mouse_down(
        MouseButton::Left,
        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
            this.turn = Some(Turn { knob: knob.clone(), from: event.position, first: this.volume(&knob), moved: false });
            cx.notify();
        }),
    )
}

/// A friend's microphone with the volume around it.
pub fn ring(root: &Root, of: Knob, muted: bool, cx: &mut Context<Root>) -> Stateful<Div> {
    const RADIUS: f32 = 14.;
    let (volume, turning) = (root.volume(&of), root.turning(&of));
    let scale = |to: f32, width, color| sketch::arc("ring", RADIUS, sketch::on_scale(0.), sketch::on_scale(to), width, color);
    let to = volume as f32 / of.most() as f32;
    knob(div().id("volume"), of, cx)
        .flex_none()
        .relative()
        .size(px(32.))
        .flex()
        .items_center()
        .justify_center()
        .child(scale(1., 1.1, if turning { theme::SKETCH } else { theme::BORDER_HI }))
        // 100 % needs no color: nothing was changed.
        .when(volume > 0 && (turning || volume != 100), |d| d.child(scale(to, 1.7, theme::SKETCH_AMBER)))
        .child(sketch::microphone(13., muted))
}

pub fn card(root: &Root, cx: &mut Context<Root>) -> Div {
    div()
        .flex_none()
        .relative()
        .w(px(WIDTH))
        .h(px(HEIGHT))
        .rounded(px(sketch::CORNER))
        .bg(rgb(theme::CARD))
        .text_color(rgb(theme::TEXT_ON_AMBER))
        .child(sketch::outline("sound-card", theme::SKETCH))
        .child(match root.card_side {
            None => front(root, cx),
            Some(side) => back(root, side, cx),
        })
}

fn front(root: &Root, cx: &mut Context<Root>) -> Div {
    let controls = div().h(px(HEIGHT - STRIP)).px_2().flex().items_center().justify_between().children(root.watching.then(|| stream(root, cx)));
    let controls = match root.voice {
        Some(muted) => controls
            .child(microphone(root, muted, cx))
            .when(!root.watching && !root.streaming(), |d| {
                // While we watch, the knob has this place; the X does the same.
                d.child(small("voice-only", sketch::away(), "Voice only", cx.listener(|this, _, window, cx| this.voice_only(window, cx))))
            })
            .child(small("leave-voice", sketch::door(), "Leave voice", cx.listener(|this, _, _, _| this.set_voice(None)))),
        None => controls.child(div().flex_1().flex().flex_col().child(join(cx)).child(join_only(root, cx))),
    };
    let mut device = |side: Side| {
        let (id, devices, none) = match side {
            Side::HearThrough => ("hear-through", &root.devices.output, "No speakers"),
            Side::SpeakInto => ("speak-into", &root.devices.input, "No microphone"),
        };
        let name = devices.all.iter().find(|(id, _)| *id == devices.used).map_or(none.into(), |(_, name)| name.clone());
        let deaf = side == Side::HearThrough && root.deaf.is_some();
        let studio = side == Side::SpeakInto && root.saved.card.studio;
        div()
            .id(id)
            .flex_1()
            .min_w_0()
            .h_full()
            .pl(px(8.))
            .pr(px(6.))
            .flex()
            .items_center()
            .gap(px(6.))
            .text_size(px(theme::SIZE_SMALL))
            .when(studio, |d| d.text_color(rgb(theme::ACCENT)))
            .cursor_pointer()
            .hover(|s| s.bg(rgba(theme::HOVER)))
            .child(match side {
                Side::HearThrough if root.voice.is_some() => deafen(root.deaf.is_some(), cx).into_any_element(),
                Side::HearThrough => sketch::headphones(false).into_any_element(),
                Side::SpeakInto if studio => sketch::star(15.).into_any_element(),
                Side::SpeakInto => sketch::microphone(15., false).into_any_element(),
            })
            .child(if deaf { div().whitespace_nowrap().text_color(rgb(theme::DANGER)).child("Deafened") } else { div().min_w_0().truncate().child(name) })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.card_side = Some(side);
                cx.notify();
            }))
    };
    div().relative().size_full().child(controls).child(
        div()
            .relative()
            .h(px(STRIP))
            .flex()
            .items_center()
            .child(line_on_top())
            .child(device(Side::HearThrough))
            .child(div().h(px(36.)).child(sketch::post(theme::SKETCH)))
            .child(device(Side::SpeakInto)),
    )
}

/// The headphones as a button of their own: all friends silent, and our microphone off.
fn deafen(deaf: bool, cx: &mut Context<Root>) -> Stateful<Div> {
    round("deafen", 28.)
        .flex_none()
        .bg(rgba(if deaf { theme::DANGER_SUB } else { theme::HOVER }))
        .when(deaf, |d| d.text_color(rgb(theme::DANGER)))
        .hover(|s| s.bg(rgba(theme::BORDER_HI)))
        .child(sketch::circle("deafen", 14., 1.1, if deaf { theme::SKETCH_RED } else { theme::SKETCH }))
        .child(sketch::headphones(deaf))
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation(); // not the list behind it
            this.toggle_deaf(cx);
        }))
}

/// The pencil line above a part of the card.
fn line_on_top() -> Div {
    div().absolute().top(px(-3.)).left_0().w_full().child(sketch::rule(theme::SKETCH))
}

/// One of the round things, with its word below.
fn column(round: impl IntoElement, word: impl IntoElement, color: u32) -> Div {
    div()
        .w(px(68.))
        .flex_none()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.))
        .child(div().h(px(62.)).flex().items_center().child(round))
        .child(div().h(px(16.)).whitespace_nowrap().text_size(px(theme::SIZE_CAPTION)).text_color(rgb(color)).child(word))
}

fn round(id: &'static str, size: f32) -> Stateful<Div> {
    div().id(id).relative().size(px(size)).rounded_full().flex().items_center().justify_center()
}

fn stream(root: &Root, cx: &mut Context<Root>) -> Div {
    const RADIUS: f32 = 22.;
    let (volume, turning) = (root.volume(&Knob::Stream), root.turning(&Knob::Stream));
    let to = volume as f32 / 100.;
    let scale = |to: f32, width, color| sketch::arc("knob", RADIUS, sketch::on_scale(0.), sketch::on_scale(to), width, color);
    let (sin, cos) = (sketch::on_scale(to) * std::f32::consts::TAU).sin_cos();
    let dot = div().absolute().size(px(8.)).left(px(26. + RADIUS * cos - 4.)).top(px(26. + RADIUS * sin - 4.)).rounded_full().bg(rgb(theme::ACCENT_HI));
    let face = knob(round("stream-volume", 52.), Knob::Stream, cx)
        .bg(rgb(theme::BG))
        .text_color(rgb(if volume > 0 { theme::ACCENT_HI } else { theme::TEXT_ON_AMBER }))
        // The louder, the more light.
        .when(volume > 0, |d| d.shadow(light(theme::ACCENT << 8 | (110. * to) as u32, 26. * to)))
        .child(scale(1., 1.1, theme::SKETCH))
        .when(volume > 0, |d| d.child(scale(to, 2., theme::SKETCH_AMBER)))
        .child(dot)
        .child(sketch::speaker(volume == 0));
    let word = match volume {
        _ if turning => format!("{volume} %"),
        0 => "Stream off".into(),
        _ => "Stream".into(),
    };
    column(face, word, if turning { theme::ACCENT } else { theme::TEXT_ON_AMBER })
}

fn microphone(root: &Root, muted: bool, cx: &mut Context<Root>) -> Div {
    let talks = !muted && root.talking.contains(&root.me);
    let (word, color, back, line, width) = match () {
        _ if muted => ("Mic off", theme::DANGER, theme::DANGER_SUB, theme::SKETCH_RED, 1.1),
        _ if talks => ("Mic on", theme::VOICE, theme::VOICE_HI, theme::VOICE << 8 | 0xff, 1.8),
        _ => ("Mic on", theme::VOICE, theme::VOICE_SUB, theme::SKETCH_GREEN, 1.1),
    };
    let face = round("card-microphone", 62.)
        .bg(rgba(back))
        .text_color(rgb(color))
        .when(talks, |d| d.shadow(light(theme::VOICE_LIGHT, 26.)))
        .cursor_pointer()
        .hover(|s| s.opacity(0.85))
        .child(sketch::circle("microphone", 31., width, line))
        .child(sketch::microphone(24., muted))
        .on_click(cx.listener(move |this, _, _, _| this.set_voice(Some(!muted))));
    column(face, word, if muted || talks { color } else { theme::TEXT })
}

/// A small round button beside the microphone.
fn small(id: &'static str, sign: impl IntoElement, word: &'static str, click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Div {
    let face = round(id, 44.)
        .bg(rgba(theme::HOVER))
        .cursor_pointer()
        .hover(|s| s.bg(rgba(theme::BORDER_HI)).text_color(rgb(theme::TEXT)))
        .child(sketch::circle(id, 22., 1.1, theme::SKETCH))
        .child(sign)
        .on_click(click);
    column(face, word, theme::TEXT_ON_AMBER)
}

/// "Voice only" below "Join voice". As high as the word below the knob, also while we share and it is not there.
fn join_only(root: &Root, cx: &mut Context<Root>) -> Div {
    let link = div()
        .id("join-voice-only")
        .cursor_pointer()
        .text_size(px(theme::SIZE_SMALL))
        .hover(|s| s.text_color(rgb(theme::TEXT)))
        .child("Voice only")
        .on_click(cx.listener(|this, _, window, cx| this.voice_only(window, cx)));
    div().h(px(22.)).flex().justify_center().items_end().when(!root.streaming(), |d| d.child(link))
}

fn join(cx: &mut Context<Root>) -> Stateful<Div> {
    div()
        .id("join-voice")
        .relative()
        .h(px(48.))
        .ml(px(10.))
        .mr(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(px(sketch::CORNER))
        .bg(rgb(theme::ACCENT))
        .text_color(rgb(theme::ACCENT_DARK_TEXT))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .hover(|s| s.bg(rgb(theme::ACCENT_HI)))
        .child(sketch::outline("join-voice", theme::SKETCH_LIGHT))
        .child(sketch::microphone(15., false))
        .child("Join voice")
        .on_click(cx.listener(|this, _, _, _| this.set_voice(Some(false))))
}

fn back(root: &Root, side: Side, cx: &mut Context<Root>) -> Div {
    let card = &root.saved.card;
    let (title, devices, chosen, row) = match side {
        Side::HearThrough => ("Hear through", &root.devices.output, &card.output, 30.),
        Side::SpeakInto => ("Speak into", &root.devices.input, &card.input, 25.),
    };
    // A chosen device that is not here now: we use the computer's until it comes back.
    let chosen = devices.all.iter().map(|(id, _)| id).find(|id| *id == chosen).cloned().unwrap_or_default();
    let same = (String::new(), "Same as computer".to_string());
    let rows = std::iter::once(&same).chain(&devices.all).enumerate().map(|(n, (id, name))| {
        let (on, id) = (*id == chosen, id.clone());
        div()
            .id(("device", n))
            .flex_none()
            .relative()
            .h(px(row))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded_md()
            .cursor_pointer()
            .map(|d| match on {
                true => d.bg(rgba(theme::ACCENT_SUB)).text_color(rgb(theme::ACCENT_HI)).child(sketch::outline("device", theme::SKETCH_AMBER)),
                false => d.hover(|s| s.bg(rgba(theme::HOVER)).text_color(rgb(theme::TEXT))),
            })
            .child(div().min_w_0().truncate().child(name.clone()))
            .on_click(cx.listener(move |this, _, _, cx| this.choose_device(side, id.clone(), cx)))
    });
    let rows: Vec<AnyElement> = rows.map(IntoElement::into_any_element).collect();
    div()
        .relative()
        .size_full()
        .py_1()
        .flex()
        .flex_col()
        .child(
            div()
                .id("card-front")
                .flex_none()
                .h(px(36.))
                .px(px(MARGIN))
                .flex()
                .items_center()
                .gap_2()
                .text_size(px(theme::SIZE_SMALL))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(theme::TEXT))
                .cursor_pointer()
                .child(sketch::back())
                .child(title)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.card_side = None;
                    cx.notify();
                })),
        )
        .child(div().id("devices").flex_1().min_h_0().overflow_y_scroll().px(px(MARGIN)).py(px(2.)).flex().flex_col().gap(px(2.)).children(rows))
        .when(side == Side::SpeakInto, |d| d.child(studio(card.studio, cx)))
}

fn studio(on: bool, cx: &mut Context<Root>) -> Stateful<Div> {
    div()
        .id("studio-voice")
        .flex_none()
        .relative()
        .h(px(STRIP))
        .px(px(MARGIN))
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(line_on_top())
        .child(div().text_color(rgb(theme::ACCENT)).child(sketch::star(13.)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(div().text_color(rgb(theme::TEXT)).child("Studio voice"))
                .child(div().text_size(px(theme::SIZE_CAPTION)).child("No noise filter")),
        )
        .child(small_switch("studio", on))
        .on_click(cx.listener(|this, _, _, cx| {
            this.saved.card.studio = !this.saved.card.studio;
            this.use_card();
            store::save(&this.saved);
            cx.notify();
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_knob_turns_in_steps_and_stops_at_its_ends() {
        // A friend: 160 pixels are the whole way, and 100 % is easy to find again.
        let friend = [0., 80., 800., -800., 4., -5., 9.].map(|by| turned(100, by, 200));
        assert_eq!(friend, [100, 200, 200, 0, 100, 100, 110]);
        let stream = [0., 16., 160., -160., 7.].map(|by| turned(70, by, 100));
        assert_eq!(stream, [70, 80, 100, 0, 75]);
        assert_eq!(turned(95, 0., 100), 95);
    }
}
