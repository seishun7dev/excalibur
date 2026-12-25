// The icon in the Mac's menu bar or beside the Windows clock, while we are in voice: the
// microphone at a glance, and a menu for when the window is away (`Root::voice_only`).
//
// The menu's lines stay and only their words change: it may be open when a friend joins.

use gpui::{Context, Window};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use crate::{Root, sketch, theme};

const KEYS: &str = if cfg!(windows) { "Ctrl-Shift-M" } else { "Cmd-Shift-M" };

#[derive(PartialEq)]
struct Shown {
    muted: bool,
    deaf: bool,
    friends: String,
}

pub struct Tray {
    icon: TrayIcon,
    friends: MenuItem,
    microphone: MenuItem,
    deafen: MenuItem,
    shown: Option<Shown>,
}

impl Tray {
    /// On the main thread, while the app runs.
    pub fn new() -> Result<Tray, Box<dyn std::error::Error>> {
        let line = |id: &str, text: &str, on| MenuItem::with_id(id, text, on, None);
        let (friends, microphone, deafen) = (line("friends", "", false), line("microphone", "", true), line("deafen", "", true));
        let menu = Menu::with_items(&[
            &friends,
            &PredefinedMenuItem::separator(),
            &microphone,
            &deafen,
            &PredefinedMenuItem::separator(),
            &line("open", "Open Excalibur", true),
            &line("leave", "Leave voice", true),
        ])?;
        let icon = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Excalibur voice").build()?;
        Ok(Tray { icon, friends, microphone, deafen, shown: None })
    }

    fn show(&mut self, now: Shown) {
        if self.shown.as_ref() == Some(&now) {
            return;
        }
        if self.shown.as_ref().is_none_or(|before| before.muted != now.muted) {
            let icon = picture(now.muted);
            #[cfg(target_os = "macos")]
            let set = self.icon.set_icon_templated(icon);
            #[cfg(not(target_os = "macos"))]
            let set = self.icon.set_icon(icon);
            set.unwrap_or_else(|error| eprintln!("tray: {error}"));
        }
        self.friends.set_text(&now.friends);
        self.microphone.set_text(format!("Turn microphone {} ({KEYS})", if now.muted { "on" } else { "off" }));
        self.deafen.set_text(if now.deaf { "Hear friends again" } else { "Deafen" });
        self.shown = Some(now);
    }
}

/// Everybody else in voice, as one line.
fn friends<'a>(names: impl Iterator<Item = (&'a str, bool)>) -> String {
    let names: Vec<String> = names.map(|(name, muted)| format!("{}{}", name.replace('&', "&&"), if muted { " (muted)" } else { "" })).collect();
    if names.is_empty() { "Nobody else is in voice".into() } else { names.join(", ") }
}

/// The app's microphone sign as pixels. The Mac colors it to fit its menu bar.
fn picture(off: bool) -> Option<Icon> {
    const SIZE: usize = 36;
    let color = match off {
        _ if cfg!(target_os = "macos") => 0,
        true => theme::DANGER,
        false => theme::VOICE,
    };
    let [_, r, g, b] = color.to_be_bytes();
    let pixels = sketch::pixels(&sketch::microphone_lines(off), SIZE, 3.0);
    Icon::from_rgba(pixels.into_iter().flat_map(|a| [r, g, b, a]).collect(), SIZE as u32, SIZE as u32).ok()
}

/// Brings clicks in the menu to `Root`.
pub fn listen(window: &Window, cx: &mut Context<Root>) -> gpui::Task<()> {
    let (click, clicks) = async_channel::unbounded();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| _ = click.try_send(event.id))));
    cx.spawn_in(window, async move |root, cx| {
        while let Ok(id) = clicks.recv().await {
            root.update_in(cx, |root, window, cx| match id.as_ref() {
                "microphone" => root.toggle_mic(),
                "deafen" => root.toggle_deaf(cx),
                "open" => show_window(window, cx),
                "leave" => root.set_voice(None), // and the window comes back, as always when voice ends
                _ => {}
            })
            .ok();
        }
    })
}

pub fn show_window(window: &mut Window, cx: &mut Context<Root>) {
    cx.activate(true);
    window.activate_window();
}

impl Root {
    /// After every change of `Root`.
    pub fn update_tray(&mut self) {
        let (Some(tray), Some(muted)) = (&mut self.tray, self.voice) else { return };
        let others = self.users.iter().filter(|u| u.id != self.me).filter_map(|u| Some((u.name.as_str(), u.state.voice?)));
        tray.show(Shown { muted, deaf: self.deaf.is_some(), friends: friends(others) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friends_are_one_line() {
        assert_eq!(friends([].into_iter()), "Nobody else is in voice");
        assert_eq!(friends([("Ann & Bo", false), ("Cara", true)].into_iter()), "Ann && Bo, Cara (muted)");
    }

    #[test]
    fn the_crossed_out_microphone_has_more_ink() {
        let ink = |off| sketch::pixels(&sketch::microphone_lines(off), 36, 3.0).iter().map(|&a| a as u32).sum::<u32>();
        assert!(ink(false) > 0 && ink(true) > ink(false));
        assert!(picture(true).is_some() && picture(false).is_some());
    }
}
