// The people list on the left: a small tree of who gets the picture from whom. The streamer is on
// top. Who watches hangs under the person the picture comes from, on a pencil line: amber for our
// own part, dotted until a yes. The others are below, unlit.

use gpui::{Context, Div, FontWeight, SharedString, Stateful, div, prelude::*, px, rgb, rgba};

use protocol::User;

use crate::room::LinkState;
use crate::screens::light;
use crate::sketch::Branch;
use crate::widgets::{primary_button, small_button};
use crate::sound_card::{Knob, ring};
use crate::{Root, sketch, theme};

/// Row heights in pixels: a person, and a person who asks (with Accept and No).
const ROW: f32 = 44.;
const ASKS: f32 = 82.;
/// Above the first person who does not watch.
const GAP: f32 = 10.;
/// How far each level is moved to the right.
const STEP: f32 = 26.;
/// Space around the list, inside its edges: the streamer's light needs it.
const SIDE: f32 = 16.;
const ABOVE: f32 = 12.;
/// The circle with the first letter.
const FACE: f32 = 30.;

/// What this app knows itself. About the others it knows what they say (`User::state`).
struct Own<'a> {
    me: &'a str,
    streaming: bool,
    watching: bool,
    source: Option<&'a str>,
    /// `source` has not answered yet.
    waiting: bool,
    asking: &'a [String],
    passing_to: &'a [String],
}

struct Row<'a> {
    user: &'a User,
    streams: bool,
    /// The row it hangs under. None: the streamer, or a person who does not watch.
    under: Option<usize>,
    /// Waits for a yes.
    dotted: bool,
}

/// Everybody in the room, each once, from top to bottom.
fn tree<'a>(users: &'a [User], own: &Own) -> Vec<Row<'a>> {
    let alone = |user: &'a User| Row { user, streams: false, under: None, dotted: false };
    let Some(streamer) = users.iter().find(|u| if u.id == own.me { own.streaming } else { u.state.streaming }) else {
        return users.iter().map(alone).collect();
    };
    let asks = |u: &User| own.asking.contains(&u.id);
    let ours = |u: &User| asks(u) || own.passing_to.contains(&u.id);
    let watches = |u: &User| u.id != streamer.id && (ours(u) || if u.id == own.me { own.watching } else { u.state.watching });
    let source = |u: &User| {
        let id = match () {
            _ if ours(u) => own.me,
            _ if u.id == own.me => own.source?,
            _ => u.state.from.as_deref()?,
        };
        users.iter().find(|s| s.id == id && watches(s))
    };
    // Only a person who watches straight can pass it on. News can come late: then under the streamer.
    let through = |u: &User| source(u).filter(|s| source(s).is_none());
    let row = |user: &'a User, under| Row { under: Some(under), dotted: asks(user) || user.id == own.me && own.waiting, ..alone(user) };

    let mut rows = vec![Row { streams: true, ..alone(streamer) }];
    for viewer in users.iter().filter(|u| watches(u) && through(u).is_none()) {
        rows.push(row(viewer, 0));
        let at = rows.len() - 1;
        rows.extend(users.iter().filter(|u| watches(u) && through(u).is_some_and(|s| s.id == viewer.id)).map(|u| row(u, at)));
    }
    rows.extend(users.iter().filter(|u| u.id != streamer.id && !watches(u)).map(alone));
    rows
}

fn rows(root: &Root) -> Vec<Row<'_>> {
    tree(
        &root.users,
        &Own {
            me: &root.me,
            streaming: root.streaming(),
            watching: root.watching,
            source: root.source.as_deref(),
            waiting: root.source.is_some() && root.link == LinkState::Asking,
            asking: &root.asking,
            passing_to: &root.passing_to,
        },
    )
}

/// Brings a person into view: they ask something.
pub fn scroll_to(root: &Root, id: &str) {
    if let Some(at) = rows(root).iter().position(|row| row.user.id == id) {
        root.people_scroll.scroll_to_item(at);
    }
}

/// The parent has at least `SIDE` and `ABOVE` free around it.
pub fn list(root: &Root, cx: &mut Context<Root>) -> Stateful<Div> {
    let rows = rows(root);
    // The middle of each circle, and the pencil line to it.
    let mut faces: Vec<(f32, f32)> = Vec::new();
    let mut branches: Vec<Branch> = Vec::new();
    let mut people = Vec::new();
    let mut top = 0.;
    let ours = rows.iter().position(|row| row.user.id == root.me);
    let ours = [ours, ours.and_then(|at| rows[at].under)];
    for (at, row) in rows.iter().enumerate() {
        let level = row.under.map_or(0, |under| if under == 0 { 1 } else { 2 });
        let first_unlit = at > 0 && row.under.is_none() && (rows[at - 1].streams || rows[at - 1].under.is_some());
        let gap = if first_unlit { GAP } else { 0. };
        top += gap;
        let left = level as f32 * STEP;
        let face = (left + FACE / 2., top + ROW / 2.);
        if let Some(under) = row.under {
            let color = if ours.contains(&Some(at)) || rows[under].user.id == root.me { theme::SKETCH_AMBER } else { theme::SKETCH };
            let (x, y) = faces[under];
            // It goes on from the same line to the person above, so lines never lie on each other.
            let above = branches.iter().rev().find(|b| b.from.0 == x && b.to.1 > y && (b.color, b.dotted) == (color, row.dotted));
            let from = above.map_or(y + FACE / 2. + 3., |above| above.to.1 - sketch::CORNER);
            branches.push(Branch { from: (x, from), to: (face.0 - FACE / 2. - 3., face.1), color, dotted: row.dotted });
        }
        faces.push(face);
        people.push(person(root, &rows, at, cx).ml(px(left)).mt(px(gap)));
        top += if root.asking.contains(&row.user.id) { ASKS } else { ROW };
    }
    branches.sort_by_key(|b| b.color == theme::SKETCH_AMBER);
    div()
        .id("people")
        .overflow_y_scroll()
        .track_scroll(&root.people_scroll)
        .mx(px(-SIDE))
        .px(px(SIDE))
        .mt(px(-ABOVE))
        .pt(px(ABOVE))
        .flex()
        .flex_col()
        .children(people)
        .child(sketch::branches(branches))
}

fn person(root: &Root, rows: &[Row], at: usize, cx: &mut Context<Root>) -> Stateful<Div> {
    let row = &rows[at];
    let user = row.user;
    let name = |user: &User| if user.id == root.me { "You".to_string() } else { user.name.clone() };
    let source = row.under.map(|under| rows[under].user);
    let through = source.filter(|_| row.under != Some(0));
    let asks = root.asking.contains(&user.id);
    let lamp = row.streams;
    let lit = row.under.is_some() && !row.dotted;
    let you = user.id == root.me;
    let voice = if you { root.voice } else { user.state.voice };
    // How loud they play here: only while we hear them.
    let knob = Some(Knob::Friend(user.name.clone())).filter(|_| !you && voice.is_some() && root.voice.is_some());
    let turning = knob.as_ref().is_some_and(|knob| root.turning(knob));
    let volume = knob.as_ref().map(|knob| root.volume(knob));
    let silent = volume == Some(0) && !turning && !asks && !row.dotted;
    let note: Option<SharedString> = if turning {
        volume.map(|volume| format!("{volume} %").into())
    } else if silent {
        Some("silent for you".into())
    } else if lamp {
        Some("streaming".into())
    } else if asks {
        Some("wants to watch from you".into())
    } else if row.dotted {
        source.map(|source| format!("waiting for {}…", source.name).into())
    } else {
        through.map(|source| format!("from {}", if source.id == root.me { "you".into() } else { name(source) }).into())
    };
    let face = div()
        .flex_none()
        .size(px(FACE))
        .flex()
        .justify_center()
        .items_center()
        .rounded_full()
        .font_weight(FontWeight::SEMIBOLD)
        .child(user.name.chars().next().unwrap_or('?').to_uppercase().to_string())
        .map(|face| match () {
            _ if lamp => face.bg(rgb(theme::ACCENT)).text_color(rgb(theme::ACCENT_DARK_TEXT)).shadow(light(theme::LAMP, 24.)),
            _ if lit => face.bg(rgba(theme::ACCENT_SUB)).border_1().border_color(rgba(theme::ACCENT_RING)).text_color(rgb(theme::ACCENT_HI)),
            _ => face.bg(rgba(theme::HOVER)).border_1().border_color(rgba(theme::BORDER_HI)).text_color(rgb(theme::TEXT_DIM)),
        });
    let talks = voice == Some(false) && root.talking.contains(&user.id);
    let face = face.when(talks, |face| face.border_2().border_color(rgb(theme::VOICE)));
    div()
        .id(SharedString::from(user.id.clone())) // the row moves: a click must stay with the person
        .flex_none()
        .child(
            div()
                .h(px(ROW))
                .flex()
                .items_center()
                .gap_2()
                .child(face)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_color(rgb(if lamp || row.under.is_some() || you { theme::TEXT } else { theme::TEXT_ON_AMBER }))
                                .when(you, |d| d.font_weight(FontWeight::SEMIBOLD))
                                .child(name(user)),
                        )
                        .children(note.map(|note| {
                            div()
                                .truncate()
                                .text_size(px(theme::SIZE_CAPTION))
                                .text_color(rgb(if turning || lamp && !silent || row.dotted { theme::ACCENT } else { theme::TEXT_DIM }))
                                .child(note)
                        })),
                )
                .children(voice.map(|muted| {
                    let color = if talks { theme::VOICE } else { theme::TEXT_DIM };
                    let sign = div().flex_none().w(px(32.)).flex().justify_center().text_color(rgb(color));
                    match knob {
                        Some(knob) => sign.child(ring(root, knob, muted, cx)),
                        None => sign.child(sketch::microphone(15., muted)),
                    }
                }))
                .children(button(root, row, cx)),
        )
        .when(asks, |d| {
            let answer = |button: Stateful<Div>, accept: bool, cx: &mut Context<Root>| {
                let id = user.id.clone();
                button.on_click(cx.listener(move |this, _, _, _| this.answer(id.clone(), accept)))
            };
            d.h(px(ASKS)).child(
                div()
                    .flex()
                    .gap_2()
                    .pl(px(FACE + 8.))
                    .child(answer(amber(primary_button("accept", "Accept", true)), true, cx))
                    .child(answer(small_button("no", "No"), false, cx)),
            )
        })
}

/// The one button on a person's row: watch from them, or stop passing it on to them.
fn button(root: &Root, row: &Row, cx: &mut Context<Root>) -> Option<Stateful<Div>> {
    let user = row.user;
    let watch = |button: Stateful<Div>, through: Option<String>, cx: &mut Context<Root>| {
        Some(button.on_click(cx.listener(move |this, _, window, cx| this.start_watch(through.clone(), window, cx))))
    };
    let may_watch = !root.streaming() && !root.server_away() && user.id != root.me;
    if root.asking.contains(&user.id) {
        None // Accept and No
    } else if root.passing_to.contains(&user.id) {
        let id = user.id.clone();
        Some(small_button("stop", "Stop").on_click(cx.listener(move |this, _, _, _| this.answer(id.clone(), false))))
    } else if row.streams && may_watch && !(root.watching && root.source.is_none()) {
        watch(small_button("watch-row", "Watch"), None, cx)
    } else if row.under == Some(0) && user.state.from.is_none() && may_watch && root.source.as_ref() != Some(&user.id) {
        watch(small_button("watch-from", "Watch from").px_2(), Some(user.id.clone()), cx)
    } else {
        None
    }
}

/// The big amber button, as small as the others on a row.
fn amber(button: Stateful<Div>) -> Stateful<Div> {
    button.flex_none().w_auto().h(px(32.)).py_0().px_3().items_center().rounded_md().text_size(px(theme::SIZE_SMALL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::State;

    const NOBODY: Own = Own { me: "", streaming: false, watching: false, source: None, waiting: false, asking: &[], passing_to: &[] };

    /// "id" does nothing, "id!" streams, "id*" watches, "id<b" watches from b.
    fn room(people: &str) -> Vec<User> {
        let user = |text: &str| {
            let (id, state) = text.split_at(1);
            let from = state.strip_prefix('<').map(String::from);
            let state = State { streaming: state == "!", watching: state == "*" || from.is_some(), from, voice: None };
            User { id: id.into(), name: id.into(), state }
        };
        people.split(' ').map(user).collect()
    }

    /// The tree as text: a "-" for each level, "?" for a dotted line.
    fn shape(people: &str, own: Own) -> String {
        let users = room(people);
        let rows = tree(&users, &own);
        let line = |row: &Row| {
            let level = row.under.map_or("", |under| if under == 0 { "-" } else { "--" });
            format!("{level}{}{}", row.user.id, if row.dotted { "?" } else { "" })
        };
        rows.iter().map(line).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn each_person_hangs_under_their_source() {
        assert_eq!(shape("a b c", NOBODY), "a b c");
        assert_eq!(shape("d a! c<b b* e*", NOBODY), "a -b --c -e d");
        // We asked b, and b said yes. The server may not have our news yet.
        let c = Own { me: "c", watching: true, source: Some("b"), ..NOBODY };
        assert_eq!(shape("a! b* c d", Own { waiting: true, ..c }), "a -b --c? d");
        assert_eq!(shape("a! b* c* d", c), "a -b --c d");
        // At b: c asks, d gets it from us.
        let (asking, passing_to) = (["c".to_string()], ["d".to_string()]);
        let b = Own { me: "b", watching: true, asking: &asking, passing_to: &passing_to, ..NOBODY };
        assert_eq!(shape("a! b* c d*", b), "a -b --c? --d");
    }

    #[test]
    fn late_news_never_hides_or_doubles_a_person() {
        assert_eq!(shape("a! c<x", NOBODY), "a -c"); // x left
        assert_eq!(shape("a! b c<b", NOBODY), "a -c b"); // b stopped watching
        assert_eq!(shape("a! b<c c<b", NOBODY), "a -b -c"); // each from the other
        assert_eq!(shape("a! b* c<b d<c", NOBODY), "a -b --c -d");
        assert_eq!(shape("a! b<b c<a", NOBODY), "a -b -c");
        assert_eq!(shape("a* b<a", NOBODY), "a b"); // the stream ended
        assert_eq!(shape("a! b! c*", NOBODY), "a -c b"); // two started at the same moment
        // We just started, or just stopped: the list comes later.
        assert_eq!(shape("a b*", Own { me: "a", streaming: true, ..NOBODY }), "a -b");
        assert_eq!(shape("a! b*", Own { me: "a", ..NOBODY }), "a b");
        // We stopped watching while c still asks.
        let asking = ["c".to_string()];
        assert_eq!(shape("a! b c", Own { me: "b", asking: &asking, ..NOBODY }), "a -c? b");
    }
}
