// Run: cargo run --release -p app
// Welcome: name, room and an optional password, then "Open the room". In the room, one person
// streams at a time; the others watch. Leave room goes back to the welcome card.
// Cmd-Shift-M: microphone off or on, in voice; also while another app is in front. Cmd-I shows or hides the stats panel. Cmd-K opens the Colors window (Mac). Cmd-Q quits. Cmd-W and the X too, but in voice they only put the window away, if we do not share.
//
// Files: main.rs (Root, window), model.rs (choices), theme.rs (colors, fonts, type scale),
// widgets.rs (buttons, picker), sketch.rs (pencil lines), textfield.rs (text field), screens.rs (welcome and room), share_picker.rs (what to share),
// sound_card.rs (sound at the bottom left, and the rings on people), devices.rs (speakers and microphones),
// store.rs (saved settings), chat.rs (messages and history file), room.rs (the room: server, people, links), lk.rs (engine links),
// voice.rs (voice: its own engine and links), tray.rs (the icon in the menu bar while we are in voice),
// capture.rs + own_encoder.rs (streamer; hdr.rs on the Mac), video_view.rs (Mac view),
// reactions.rs (emoji over the video), tap.rs + gpu_decode.rs + frame_view.rs (Windows view), metrics.rs (stats).

// Windows: no terminal window with the app (main() prints into the one it was started from).
#![windows_subsystem = "windows"]

mod awake;
mod capture;
mod chat;
#[cfg(target_os = "macos")]
mod colors;
mod devices;
mod frame_view;
mod glow;
mod tap;
mod snapshot;
mod own_encoder;
mod overlay;
mod people;
mod reactions;
#[cfg(target_os = "macos")]
mod hdr;
mod lk;
#[cfg(windows)]
mod gpu_decode;
mod metrics;
mod model;
mod room;
mod screens;
mod share_picker;
mod signal;
mod sketch;
mod sound_card;
mod store;
mod textfield;
mod theme;
mod tray;
mod update;
#[cfg(target_os = "macos")]
mod tone;
#[cfg(target_os = "macos")]
mod video_view;
mod voice;
mod widgets;

use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, ClipboardItem, Context, Entity, FocusHandle, Focusable, KeyBinding, ScrollHandle, TitlebarOptions, Window, WindowBounds, WindowOptions,
    actions, div, linear_color_stop, linear_gradient, prelude::*, px, relative, rgb, size,
};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui_platform::application;
use protocol::{MAX_CHAT, MAX_NAME, User};

use capture::Capture;
use frame_view::FrameView;
use lk::Video;
use metrics::StatsView;
use model::{Audio, Codec, Fps, Quality, Settings, Sound};
use protocol::JoinError;
use room::{Cmd, LinkState, Room, RoomEvent};
use textfield::TextField;
#[cfg(target_os = "macos")]
use video_view::VideoView;

/// The main window's name. capture/mac.rs knows the window by it.
pub const TITLE: &str = "Excalibur";

actions!(streamer, [Quit, Close, ToggleStats, ToggleMic, OpenColors, Escape]);

/// What the server knock at launch found (corner text on the welcome card).
#[derive(Clone, Copy, PartialEq)]
pub enum Knock {
    Waking,
    Ready,
    Asleep,
}

struct Root {
    stats: Entity<StatsView>,
    show_stats: bool,
    /// The video alone fills the screen (worked out on each draw). The app's own full screen,
    /// from the green window button, keeps the whole room.
    full_screen: bool,
    /// "Full screen" on the video was pressed.
    video_only: bool,
    /// The app was full screen before that: leaving the video goes back there.
    app_full_screen: bool,
    /// The window was full screen at the last draw.
    window_full: bool,
    /// The mouse last moved over the video: in full screen the controls hide after 3 s.
    mouse_moved: Instant,
    /// Has the keyboard when no text field on screen has it, so the shortcuts always work.
    focus: FocusHandle,
    knock: Knock,

    // Welcome card.
    name: Entity<TextField>,
    room_name: Entity<TextField>,
    password: Entity<TextField>,
    saved: store::Saved,
    /// "Last time" card: shown until Rejoin, × or a join.
    show_rejoin: bool,
    /// A red line under the button: a missing field, a refused join, or the server asleep.
    welcome_error: Option<String>,
    /// Which field the red line is about (it gets a red border).
    missing: Option<&'static str>,

    // The room. None: the welcome card.
    room: Option<Room>,
    /// Reads the room's events; dropped with the room, so a late event never reaches the next one.
    room_events: Option<gpui::Task<()>>,
    /// "Open the room" was pressed at.
    opening_since: Option<Instant>,
    /// The server confirmed the join: the room screen shows.
    joined: bool,
    has_password: bool,
    /// A newer app is out (the server says so at launch and with a join).
    update: Option<(protocol::Update, update::Step)>,
    users: Vec<User>,
    me: String,
    /// Who passes the watched stream on to us (their id). None: straight from the streamer.
    source: Option<String>,
    /// Who wants to watch through us, and who does (their ids).
    asking: Vec<String>,
    passing_to: Vec<String>,
    people_scroll: ScrollHandle,
    /// No server connection, since.
    away: Option<Instant>,
    /// "Retry" was pressed at.
    retried: Option<Instant>,
    toasts: Vec<(u64, String)>,
    next_toast: u64,
    /// The error box: title and text.
    error: Option<(&'static str, String)>,
    /// The link to the stream we watch.
    link: LinkState,
    /// Leave or Quit was pressed while streaming: a second press soon after goes through.
    leave_asked: Option<Instant>,
    /// Our stream started, or the watched one showed its first picture, at (LIVE time).
    live_since: Option<Instant>,
    /// The screen stays on while we stream or watch.
    awake: Option<awake::Awake>,
    watching: bool,

    // Chat: the messages (history file: chat.rs), the input, and whether the panel is open.
    messages: Vec<chat::Message>,
    chat_input: Entity<TextField>,
    chat_scroll: ScrollHandle,
    chat_open: bool,
    /// The chat and the left side, kept as drawn between changes.
    chat_panel: Entity<widgets::Panel>,
    left_rail: Entity<widgets::Panel>,
    /// A message came while the panel was closed.
    unread: bool,
    /// The last message sound: at most one a second.
    rang_at: Option<Instant>,

    // Our stream (capture and preview) or the watched video. The room task only gets frames.
    frames: Option<Entity<FrameView>>,
    capture: Option<Capture>,
    /// A capture is starting (off the UI thread on the Mac).
    starting: Option<gpui::Task<()>>,
    /// The pickers changed meanwhile: start once more.
    start_again: bool,
    /// Our stream's frames, until the first capture runs: then the room gets them.
    to_room: Option<async_channel::Receiver<capture::Frame>>,
    /// Where captured frames go, kept to restart the capture (Quality, Source or Audio picker).
    capture_to: Option<async_channel::Sender<capture::Frame>>,
    /// Lights around the watched video.
    glow: Option<Entity<glow::Glow>>,
    #[cfg(target_os = "macos")]
    video: Option<Entity<VideoView>>,
    /// The streamer's preview is hidden by default.
    hide_preview: bool,
    /// This computer's speakers and microphones (devices.rs).
    devices: devices::Both,
    /// The sound card shows one of its back sides.
    card_side: Option<sound_card::Side>,
    /// A volume knob that the mouse holds now.
    turn: Option<sound_card::Turn>,
    /// How loud each silent knob was before: a second click brings it back.
    before: HashMap<sound_card::Knob, u32>,
    /// We are in voice: is our microphone off?
    voice: Option<bool>,
    /// We silenced all friends, which also turns our microphone off: was it off before?
    deaf: Option<bool>,
    /// While in voice: the microphone shortcut works in every app. None there: another app has the keys.
    shortcut: Option<GlobalHotKeyManager>,
    /// While in voice: the icon outside of our window.
    tray: Option<tray::Tray>,
    /// "Voice only" was pressed: the window goes away as soon as we are in voice.
    away_in_voice: bool,
    /// The sharer's bar (overlay.rs) follows our stream.
    bar_runs: bool,
    /// Who talks in voice (their ids, ours too).
    talking: Vec<String>,
    /// Emoji over the video, and when we last sent one.
    reactions: Entity<reactions::Reactions>,
    reacted_at: Option<Instant>,
    settings: Settings,
    settings_open: bool,
    changes_open: bool,
    /// The Tools section of the settings (stats, logs, save frame): folded at first.
    tools_open: bool,
    share_picker: Option<share_picker::SharePicker>,
    _tasks: Vec<gpui::Task<()>>,
    /// Waits for the system to end or change our capture.
    _system_events: Option<gpui::Task<()>>,
}

impl Root {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved = store::load();
        glow::ON.store(saved.video_glow, Relaxed);
        let field = |placeholder, text: &str, masked, cx: &mut Context<Self>| {
            cx.new(|cx| TextField::new(placeholder, text, masked, MAX_NAME, cx))
        };
        let name = field("Saber", &saved.name, false, cx);
        let room_name = field("roundtable", "", false, cx);
        let password = field("leave blank for open", "", true, cx);
        window.focus(&name.read(cx).focus_handle(cx), cx);
        // A field change clears the red line about it.
        for field in [&name, &room_name, &password] {
            cx.observe(field, |this, _, cx| {
                if this.missing.is_some() {
                    (this.missing, this.welcome_error) = (None, None);
                    cx.notify();
                }
            })
            .detach();
        }
        let mut root = Root {
            stats: cx.new(StatsView::new),
            show_stats: false,
            full_screen: false,
            video_only: false,
            app_full_screen: false,
            window_full: false,
            mouse_moved: Instant::now(),
            focus: cx.focus_handle(),
            knock: Knock::Waking,
            name,
            room_name,
            password,
            show_rejoin: !saved.room.is_empty(),
            saved,
            welcome_error: None,
            missing: None,
            room: None,
            room_events: None,
            opening_since: None,
            joined: false,
            has_password: false,
            update: None,
            users: Vec::new(),
            me: String::new(),
            source: None,
            asking: Vec::new(),
            passing_to: Vec::new(),
            people_scroll: ScrollHandle::new(),
            away: None,
            retried: None,
            toasts: Vec::new(),
            next_toast: 0,
            error: None,
            link: LinkState::Connecting,
            leave_asked: None,
            live_since: None,
            awake: None,
            watching: false,
            messages: Vec::new(),
            chat_input: cx.new(|cx| TextField::new("Say something…", "", false, MAX_CHAT, cx)),
            chat_scroll: ScrollHandle::new(),
            chat_open: true,
            chat_panel: widgets::Panel::new(&cx.entity(), |root, cx| screens::chat_panel(root, cx).into_any_element(), cx),
            left_rail: widgets::Panel::new(&cx.entity(), |root, cx| screens::left_rail(root, cx).into_any_element(), cx),
            unread: false,
            rang_at: None,
            frames: None,
            capture: None,
            starting: None,
            start_again: false,
            to_room: None,
            capture_to: None,
            glow: None,
            #[cfg(target_os = "macos")]
            video: None,
            hide_preview: true,
            devices: Default::default(),
            card_side: None,
            turn: None,
            before: HashMap::new(),
            voice: None,
            deaf: None,
            shortcut: None,
            tray: None,
            away_in_voice: false,
            bar_runs: false,
            talking: Vec::new(),
            reactions: cx.new(|_| reactions::Reactions::default()),
            reacted_at: None,
            settings: Settings {
                audio: Audio::System,
                quality: Quality::Full,
                fps: Fps::F60,
                codec: Codec::H264,
                sound: Sound::Best,
            },
            settings_open: false,
            changes_open: false,
            tools_open: false,
            share_picker: None,
            _tasks: Vec::new(),
            _system_events: None,
        };
        std::thread::spawn(chat::delete_old);
        std::thread::spawn(update::delete_old);
        root.knock(cx);
        root.clock(cx);
        // The shortcut's presses come from the system's message loop.
        let (press, presses) = async_channel::bounded(4);
        GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
            if event.state == HotKeyState::Pressed {
                press.try_send(()).ok();
            }
        }));
        root._tasks.push(cx.spawn(async move |this, cx| {
            while presses.recv().await.is_ok() {
                this.update(cx, |root, _| root.toggle_mic()).ok();
            }
        }));
        root._tasks.push(tray::listen(window, cx));
        cx.observe_self(|root, _| root.update_tray()).detach();
        // Windows leaves the icon of an app that is gone.
        cx.on_app_quit(|root, _| {
            root.tray = None;
            async {}
        })
        .detach();
        root
    }

    /// One request to the server at launch, so Render starts waking it (about a minute).
    fn knock(&mut self, cx: &mut Context<Self>) {
        let (done, result) = async_channel::bounded(2);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
            runtime.block_on(async {
                let url = signal::server_url();
                let socket = tokio::time::timeout(signal::WAKE, signal::connect_server(&url)).await.ok().and_then(Result::ok);
                done.try_send((socket.is_some(), None)).ok();
                // Its first message, if it knows the newest app.
                if let Some((_server, mut messages)) = socket
                    && let Ok(Some(protocol::ServerMsg::Latest(update))) = tokio::time::timeout(Duration::from_secs(5), messages.recv()).await
                {
                    done.try_send((true, Some(update))).ok();
                }
            });
        });
        self._tasks.push(cx.spawn(async move |this, cx| {
            while let Ok((answered, latest)) = result.recv().await {
                this.update(cx, |root, cx| {
                    root.knock = if answered { Knock::Ready } else { Knock::Asleep };
                    if let Some(update) = latest {
                        root.offer(update);
                    }
                    cx.notify();
                })
                .ok();
            }
        }));
    }

    /// The server named the newest app: show it if it is newer, and no update is under way.
    fn offer(&mut self, update: protocol::Update) {
        if self.update.as_ref().is_none_or(|(_, step)| *step == update::Step::Offered) {
            self.update = update.is_for(env!("CARGO_PKG_VERSION")).then_some((update, update::Step::Offered));
        }
    }

    /// The green icon: download, put in place, restart. While streaming it asks once, as Quit does.
    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        let Some((update, step)) = &mut self.update else { return };
        if *step == update::Step::Ready {
            return cx.restart();
        }
        *step = update::Step::Loading;
        let update = update.clone();
        let work = cx.background_executor().spawn(async move { update::install(&update) });
        self._tasks.push(cx.spawn(async move |this, cx| {
            let installed = work.await;
            this.update(cx, |root, cx| root.on_update_installed(installed, cx)).ok();
        }));
        cx.notify();
    }

    fn on_update_installed(&mut self, installed: Result<std::path::PathBuf, String>, cx: &mut Context<Self>) {
        let Some((_, step)) = &mut self.update else { return };
        match installed {
            Ok(app) => {
                *step = update::Step::Ready;
                cx.set_restart_path(app);
                if !self.streaming() && self.voice.is_none() {
                    cx.restart(); // a stream or a talk goes on; then the icon says Restart
                }
            }
            Err(reason) => {
                *step = update::Step::Offered;
                if self.joined {
                    self.error = Some(("Update failed", reason));
                } else {
                    self.welcome_error = Some(format!("Update failed. {reason}"));
                }
            }
        }
        cx.notify();
    }

    /// Redraws once a second while a time on screen runs (LIVE, the wait for the server), and
    /// every 30 s in a room ("5m ago").
    fn clock(&mut self, cx: &mut Context<Self>) {
        self._tasks.push(cx.spawn(async move |this, cx| {
            for second in 1u64.. {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let live = this.update(cx, |root, cx| {
                    if root.live_since.is_some() || root.opening() || root.away.is_some() || (root.joined && second.is_multiple_of(30)) {
                        cx.notify();
                    }
                });
                if live.is_err() {
                    break;
                }
            }
        }));
    }

    /// The join is on its way (no answer and no error yet).
    pub fn opening(&self) -> bool {
        self.room.is_some() && !self.joined
    }

    /// "Open the room", "Try again" or Rejoin: checks the fields, then joins.
    pub fn open_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.opening() {
            return;
        }
        let text = |field: &Entity<TextField>, cx: &App| field.read(cx).text().trim().to_string();
        let (name, room_name, password) = (text(&self.name, cx), text(&self.room_name, cx), self.password.read(cx).text().to_string());
        for (empty, field, what) in [(name.is_empty(), &self.name, "name"), (room_name.is_empty(), &self.room_name, "room")] {
            if empty {
                self.missing = Some(what);
                self.welcome_error = Some(format!("Type a {what}."));
                window.focus(&field.read(cx).focus_handle(cx), cx);
                return cx.notify();
            }
        }
        (self.welcome_error, self.missing, self.show_rejoin) = (None, None, false);
        (self.saved.name, self.saved.room, self.saved.password) = (name.clone(), room_name.clone(), password.clone());
        self.opening_since = Some(Instant::now());
        let (events, from_room) = async_channel::unbounded();
        let room = Room::open(name, room_name, password, events);
        room.send(Cmd::SoundCard(self.saved.card.clone()));
        self.room = Some(room);
        self.room_events = Some(cx.spawn_in(window, async move |this, cx| {
            while let Ok(event) = from_room.recv().await {
                if this.update_in(cx, |root, window, cx| root.on_room_event(event, window, cx)).is_err() {
                    break;
                }
            }
        }));
        cx.notify();
    }

    /// The "Last time" card's Rejoin: its name, room and password, then open.
    pub fn rejoin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.saved.clone();
        for (field, text) in [(&self.name, &saved.name), (&self.room_name, &saved.room), (&self.password, &saved.password)] {
            field.update(cx, |field, cx| field.set_text(text, cx));
        }
        self.open_room(window, cx);
    }

    /// The "Last time" card's ×: forget the room, keep the name.
    pub fn forget_room(&mut self, cx: &mut Context<Self>) {
        self.saved.room.clear();
        self.saved.password.clear();
        store::save(&self.saved);
        self.show_rejoin = false;
        cx.notify();
    }

    fn on_room_event(&mut self, event: RoomEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            RoomEvent::Latest(update) => self.offer(update),
            RoomEvent::Joined { has_password } => {
                if !self.joined {
                    self.messages = chat::load(&self.saved.room);
                    self.chat_scroll.scroll_to_bottom();
                    window.focus(&self.chat_input.read(cx).focus_handle(cx), cx);
                    store::save(&self.saved);
                    if self.away_in_voice {
                        self.set_voice(Some(false));
                    }
                }
                let noticed = self.server_away();
                self.away = None;
                if noticed && self.chat_open && !self.full_screen {
                    window.focus(&self.chat_input.read(cx).focus_handle(cx), cx); // it was hidden
                }
                (self.joined, self.has_password, self.knock) = (true, has_password, Knock::Ready);
            }
            RoomEvent::Users { users, me } => (self.users, self.me) = (users, me),
            RoomEvent::Away => {
                self.away.get_or_insert_with(Instant::now);
            }
            RoomEvent::NotReached => {
                self.close_room(cx);
                self.knock = Knock::Asleep;
                self.welcome_error = Some("The server did not answer for 2 minutes. Check your internet, then try again.".into());
            }
            RoomEvent::Refused(error) => {
                let ended = if self.streaming() { "Your stream ended. " } else { "" };
                if self.full_screen {
                    self.toggle_full_screen(window, cx); // the welcome card is not a video
                }
                if self.voice.is_some() {
                    tray::show_window(window, cx); // it may be away: nobody would see that the talk ended
                }
                self.close_room(cx);
                self.knock = Knock::Ready;
                self.welcome_error = Some(format!("{ended}{}", error.text()));
                if error == JoinError::WrongPassword {
                    self.missing = Some("password");
                    window.focus(&self.password.read(cx).focus_handle(cx), cx);
                }
            }
            RoomEvent::Toast(text) => self.toast(text, cx),
            RoomEvent::Chat { name, text } => {
                self.add_message(name, text, false);
                self.unread = !self.chat_open;
                self.ring(window);
            }
            RoomEvent::Source(source) => self.source = source,
            RoomEvent::Forwarding { asking, to } => {
                let new = asking.iter().find(|id| !self.asking.contains(id)).cloned();
                (self.asking, self.passing_to) = (asking, to);
                if let Some(id) = new {
                    self.ring(window);
                    people::scroll_to(self, &id);
                    if self.full_screen && let Some(user) = self.users.iter().find(|u| u.id == id) {
                        let text = format!("{} wants to watch from you. Press Esc to answer.", user.name);
                        self.toast(text, cx); // the people list does not show
                    }
                }
            }
            RoomEvent::Reaction(emoji) => return self.reactions.update(cx, |r, cx| r.add(emoji, cx)),
            RoomEvent::Link(state) => self.link = state,
            RoomEvent::Voice(voice) => {
                if self.voice.is_some() && voice.is_none() {
                    tray::show_window(window, cx);
                }
                self.on_voice(voice, cx);
                // Without the shortcut the window stays: it says why.
                if std::mem::take(&mut self.away_in_voice) && self.voice.is_some() && self.shortcut.is_some() {
                    self.voice_only(window, cx);
                }
            }
            RoomEvent::Talking(ids) => self.talking = ids,
            RoomEvent::Devices(devices) => self.devices = devices,
            RoomEvent::StreamStopped(text) => {
                self.stop_stream(cx);
                self.error = Some(("Stream stopped", text));
            }
            RoomEvent::WatchEnded { text, failed } => {
                self.clear_video(cx);
                if failed {
                    self.error = Some(("Stream ended", text));
                } else {
                    self.toast(text, cx);
                }
            }
        }
        cx.notify();
    }

    /// The system's bell, at most once a second.
    fn ring(&mut self, window: &Window) {
        if self.rang_at.is_none_or(|at| at.elapsed() > Duration::from_secs(1)) {
            self.rang_at = Some(Instant::now());
            window.play_system_bell();
        }
    }

    fn add_message(&mut self, name: String, text: String, mine: bool) {
        let message = chat::Message { name, text, mine, at: chat::now() };
        chat::add(&self.saved.room, &mut self.messages, message);
        self.chat_scroll.scroll_to_bottom();
    }

    /// Enter or the Send button. Off while the server is away: nobody would get it.
    pub fn send_chat(&mut self, cx: &mut Context<Self>) {
        let text = self.chat_input.read(cx).text().trim().to_string();
        let Some(room) = &self.room else { return };
        if text.is_empty() {
            return;
        }
        if self.away.is_some() {
            return self.toast("Not sent: no server connection right now. Try again in a moment.".into(), cx);
        }
        room.send(Cmd::Chat(text.clone())); // the server sends it to the others only
        self.add_message(self.saved.name.clone(), text, true);
        self.chat_input.update(cx, |input, cx| input.set_text("", cx));
        cx.notify();
    }

    /// An emoji button: over our own video, and over everyone else's.
    pub fn react(&mut self, emoji: &'static str, cx: &mut Context<Self>) {
        let Some(room) = &self.room else { return };
        if self.reacted_at.is_some_and(|at| at.elapsed() < reactions::PAUSE) {
            return;
        }
        self.reacted_at = Some(Instant::now());
        if self.away.is_some() {
            return self.toast("Not sent: no server connection right now. Try again in a moment.".into(), cx);
        }
        room.send(Cmd::React(emoji));
        self.reactions.update(cx, |r, cx| r.add(emoji, cx));
    }

    /// The room's name at the top: a friend needs it, and the password.
    pub fn copy_room(&mut self, cx: &mut Context<Self>) {
        let (text, what) = if self.has_password {
            (format!("Room: {}\nPassword: {}", self.saved.room, self.saved.password), "room name and password")
        } else {
            (self.saved.room.clone(), "room name")
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.toast(format!("Copied: {what}."), cx);
        cx.notify();
    }

    /// Join voice, turn the microphone off or on there (Some(muted)), or leave voice (None).
    pub fn set_voice(&mut self, muted: Option<bool>) {
        if let Some(room) = &self.room {
            // Who talks wants to hear the answer.
            if muted == Some(false) && self.deaf.take().is_some() {
                room.send(Cmd::Deaf(false));
            }
            room.send(Cmd::Voice(muted)); // RoomEvent::Voice says what came of it
        }
    }

    /// Deafen: all friends silent and our microphone off, or both as they were.
    pub fn toggle_deaf(&mut self, cx: &mut Context<Self>) {
        let (Some(room), Some(muted)) = (&self.room, self.voice) else { return };
        room.send(Cmd::Deaf(self.deaf.is_none()));
        let microphone_off = match self.deaf.take() {
            Some(before) => before,
            None => {
                self.deaf = Some(muted);
                true
            }
        };
        if microphone_off != muted {
            self.set_voice(Some(microphone_off));
        }
        cx.notify();
    }

    /// "Voice only", and the window's X while we are in voice: no stream, no window, only the voice. It
    /// joins first if needed. Back: the Dock or the taskbar, or the icon (tray.rs).
    pub fn voice_only(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.streaming() {
            return;
        }
        if self.voice.is_none() {
            self.away_in_voice = true;
            return self.set_voice(Some(false));
        }
        if self.watching {
            self.stop_watch(cx); // decoding goes on in a window that nobody sees
            self.video_only = false;
        }
        // Hiding also works from the Mac's full screen, and gives the keyboard to the app before.
        if cfg!(target_os = "macos") { cx.hide() } else { window.minimize_window() }
    }

    /// The window's X, and Cmd-W. True: the app may end.
    fn may_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.voice.is_some() && !self.streaming() {
            self.voice_only(window, cx);
            return false;
        }
        self.may_leave(cx)
    }

    fn toggle_mic(&mut self) {
        if let Some(muted) = self.voice {
            self.set_voice(Some(!muted));
        }
    }

    /// The room says how voice is now. The shortcut belongs to us only while we are in voice.
    fn on_voice(&mut self, voice: Option<bool>, cx: &mut Context<Self>) {
        let was_in = std::mem::replace(&mut self.voice, voice).is_some();
        if voice.is_none() {
            (self.shortcut, self.deaf, self.tray) = (None, None, None);
        } else if !was_in {
            self.tray = tray::Tray::new().map_err(|e| eprintln!("tray: {e}")).ok();
            let keys = Modifiers::SHIFT | if cfg!(windows) { Modifiers::CONTROL } else { Modifiers::META };
            let register = || {
                let manager = GlobalHotKeyManager::new()?;
                manager.register(HotKey::new(Some(keys), Code::KeyM))?;
                Ok::<_, global_hotkey::Error>(manager)
            };
            self.shortcut = register().map_err(|e| eprintln!("shortcut: {e}")).ok();
            if self.shortcut.is_none() {
                self.toast("Another app uses the microphone shortcut. It works only while Excalibur is in front.".into(), cx);
            }
        }
    }

    pub fn toggle_chat(&mut self, cx: &mut Context<Self>) {
        self.chat_open = !self.chat_open;
        self.unread = false;
        self.chat_scroll.scroll_to_bottom();
        cx.notify();
    }

    /// A toast for 5 s.
    fn toast(&mut self, text: String, cx: &mut Context<Self>) {
        let id = self.next_toast;
        self.next_toast += 1;
        self.toasts.push((id, text));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            this.update(cx, |root, cx| {
                root.toasts.retain(|(t, _)| *t != id);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Leave, Quit and closing the window end our stream for everyone: the first press only says
    /// so, a second one within 5 s goes through.
    pub fn may_leave(&mut self, cx: &mut Context<Self>) -> bool {
        const AGAIN: Duration = Duration::from_secs(5);
        if !self.streaming() || self.leave_asked.take().is_some_and(|at| at.elapsed() < AGAIN) {
            return true;
        }
        self.leave_asked = Some(Instant::now());
        self.toast("You're sharing your screen. Press again to stop and leave.".into(), cx);
        cx.notify();
        false
    }

    /// The welcome card's Cancel, while the server wakes up.
    pub fn cancel_opening(&mut self, cx: &mut Context<Self>) {
        self.close_room(cx);
        cx.notify();
    }

    /// "Leave room": back to the welcome card; Rejoin is not offered (as in the web page).
    pub fn leave_room(&mut self, cx: &mut Context<Self>) {
        if !self.may_leave(cx) {
            return;
        }
        self.close_room(cx);
        self.forget_room(cx);
    }

    /// Ends the room. Leaving waits on the network, so the room is dropped on its own thread.
    fn close_room(&mut self, cx: &mut Context<Self>) {
        self.close_share_picker(cx);
        self.clear_video(cx);
        self.room_events = None;
        if let Some(room) = self.room.take() {
            std::thread::spawn(move || drop(room));
        }
        (self.joined, self.away, self.error, self.users) = (false, None, None, Vec::new());
        (self.asking, self.passing_to) = (Vec::new(), Vec::new());
        (self.card_side, self.turn) = (None, None);
        self.on_voice(None, cx);
        self.talking = Vec::new();
        self.toasts.clear();
        self.messages.clear();
        (self.unread, self.settings_open, self.changes_open, self.video_only) = (false, false, false, false);
        (self.opening_since, self.away_in_voice) = (None, false);
        metrics::set_webrtc(Vec::new());
    }

    /// Stops our capture, preview and watched video (the room side ends on its own command).
    fn clear_video(&mut self, cx: &mut Context<Self>) {
        self.frames = None;
        // A capture that is still starting stops when its task ends.
        (self.starting, self.start_again, self.to_room, self.capture_to) = (None, false, None, None);
        if let Some(capture) = self.capture.take() {
            capture::work(cx, move || drop(capture)).detach();
        }
        self.glow = None;
        #[cfg(target_os = "macos")]
        {
            self.video = None;
        }
        (self.live_since, self.watching, self.awake, self.leave_asked) = (None, false, None, None);
        self.source = None;
    }

    /// "Retry" beside the status: the next try is now.
    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        if let Some(room) = &self.room {
            room.send(Cmd::Reconnect);
            self.retried = Some(Instant::now());
        }
        cx.notify();
    }

    /// The server is away long enough to say so. A short drop comes back by itself, unseen.
    pub fn server_away(&self) -> bool {
        self.away.is_some_and(|since| since.elapsed() >= Duration::from_secs(30))
    }

    pub fn streaming(&self) -> bool {
        self.capture_to.is_some()
    }

    /// The buttons on the video: always in the window, and after a mouse move in full screen. The
    /// live clock redraws once a second, so they hide 2 to 3 s after it.
    pub fn show_controls(&self) -> bool {
        !self.full_screen || self.mouse_moved.elapsed() < Duration::from_secs(2)
    }

    pub fn on_video_mouse_move(&mut self, cx: &mut Context<Self>) {
        let hidden = !self.show_controls();
        self.mouse_moved = Instant::now();
        if hidden {
            cx.notify();
        }
    }

    /// The video alone on the whole screen, and back to what was before: the window, or the app
    /// in full screen.
    pub fn toggle_full_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mouse_moved = Instant::now();
        if !self.full_screen {
            (self.video_only, self.app_full_screen) = (true, window.is_fullscreen());
        } else if self.app_full_screen {
            self.video_only = false;
        }
        if !self.app_full_screen {
            window.toggle_fullscreen();
        }
        cx.notify();
    }

    /// The text fields that the current screen shows.
    fn fields_on_screen(&self) -> Vec<&Entity<TextField>> {
        match (self.joined, self.full_screen) {
            (false, _) => vec![&self.name, &self.room_name, &self.password],
            (true, false) if self.chat_open && !self.server_away() => vec![&self.chat_input],
            _ => Vec::new(),
        }
    }

    /// The person streaming now, other than us.
    pub fn streamer(&self) -> Option<&User> {
        self.users.iter().find(|u| u.state.streaming && u.id != self.me)
    }

    pub fn start_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.room.is_none() {
            return;
        }
        self.error = None;
        self.start_hosting_video(window, cx);
        self.restart_capture(cx);
    }

    /// Stops our stream, or the start of one.
    pub fn stop_stream(&mut self, cx: &mut Context<Self>) {
        self.clear_video(cx);
        if let Some(room) = &self.room {
            room.send(Cmd::StopStream);
        }
        cx.notify();
    }

    /// Watches the stream, `through` a viewer who passes it on or straight from the streamer
    /// (None). Also while we watch already: then we change over.
    pub fn start_watch(&mut self, through: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.room.is_none() {
            return;
        }
        self.clear_video(cx);
        self.error = None;
        let video = self.start_watching_video(window, cx);
        if let Some(room) = &self.room {
            room.send(Cmd::Watch { video, through: through.clone() });
        }
        self.link = if through.is_some() { LinkState::Asking } else { LinkState::Connecting };
        (self.watching, self.source) = (true, through);
        self.awake = Some(awake::Awake::new());
        cx.notify();
    }

    /// The buttons beside a person who wants to watch through us, or does.
    pub fn answer(&mut self, id: String, accept: bool) {
        if let Some(room) = &self.room {
            room.send(if accept { Cmd::Accept(id) } else { Cmd::Refuse(id) });
        }
    }

    pub fn stop_watch(&mut self, cx: &mut Context<Self>) {
        self.clear_video(cx);
        if let Some(room) = &self.room {
            room.send(Cmd::StopWatch);
        }
        cx.notify();
    }

    /// The pickers' values, for the next capture.
    fn apply_capture_settings(&self) {
        capture::set_target_width(self.settings.quality.width());
        capture::set_fps(self.settings.fps.per_second());
        capture::set_audio(self.settings.audio);
    }

    /// Starts the capture, or starts it again after a change (Quality, FPS, Audio, Source). The
    /// stream stays; the encoder follows the new size (lk.rs). If the capture cannot start, the
    /// stream ends: viewers must not look at a frozen picture.
    pub fn restart_capture(&mut self, cx: &mut Context<Self>) {
        let Some(to) = self.capture_to.clone() else { return }; // not streaming
        self.apply_capture_settings();
        if self.starting.is_some() {
            self.start_again = true;
            return;
        }
        let old = self.capture.take();
        let started = capture::work(cx, move || {
            drop(old); // stop the old capture first
            Capture::start(to)
        });
        self.starting = Some(cx.spawn(async move |this, cx| {
            let started = started.await;
            this.update(cx, |root, cx| root.on_capture_started(started, cx)).ok();
        }));
        cx.notify();
    }

    fn on_capture_started(&mut self, started: Result<Capture, String>, cx: &mut Context<Self>) {
        self.starting = None;
        match started {
            Err(reason) => {
                self.stop_stream(cx);
                self.error = Some(("Cannot share", reason));
            }
            Ok(capture) => {
                self.capture = Some(capture);
                if let (Some(frames), Some(room)) = (self.to_room.take(), &self.room) {
                    room.send(Cmd::StartStream { frames, codec: self.settings.codec, sound: self.settings.sound });
                    self.live_since = Some(Instant::now());
                    self.awake = Some(awake::Awake::new());
                    if !std::mem::replace(&mut self.bar_runs, true) {
                        overlay::run(cx);
                    }
                }
                if std::mem::take(&mut self.start_again) {
                    self.restart_capture(cx);
                }
            }
        }
        cx.notify();
    }

    /// The system ended our capture, or it must start again.
    fn on_system_event(&mut self, event: capture::SystemEvent, cx: &mut Context<Self>) {
        if !self.streaming() {
            return;
        }
        match event {
            capture::SystemEvent::Changed => self.restart_capture(cx),
            capture::SystemEvent::Note(text) => self.toast(text, cx),
            capture::SystemEvent::Stopped(reason) => {
                self.stop_stream(cx);
                self.error = Some(("Stream stopped", reason));
            }
        }
    }

    /// Our preview is hidden by default; nobody needs its pictures then.
    pub fn toggle_preview(&mut self, cx: &mut Context<Self>) {
        self.hide_preview = !self.hide_preview;
        capture::seen_in_preview(!self.hide_preview);
        cx.notify();
    }

    pub fn toggle_stats(&mut self, cx: &mut Context<Self>) {
        self.show_stats = !self.show_stats;
        metrics::PANEL.store(self.show_stats, Relaxed);
        cx.notify();
    }

    /// The watched video shows something.
    pub fn has_picture(&self, cx: &gpui::App) -> bool {
        #[cfg(target_os = "macos")]
        if let Some(video) = &self.video {
            return video.read(cx).has_picture();
        }
        self.frames.as_ref().is_some_and(|frames| frames.read(cx).has_picture())
    }

    /// Streamer: the way from the capture to the encoder (`to_room`) and to our own preview.
    fn start_hosting_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (raw_tx, raw_rx) = async_channel::bounded(1);
        let (send_tx, send_rx) = async_channel::bounded(1);
        let (preview_tx, preview_rx) = async_channel::bounded(1);
        (self.capture_to, self.to_room) = (Some(raw_tx), Some(send_rx));
        capture::seen_in_preview(!self.hide_preview);
        let (event_tx, system_events) = async_channel::bounded(4);
        capture::set_on_system_event(event_tx);
        self._system_events = Some(cx.spawn(async move |this, cx| {
            while let Ok(event) = system_events.recv().await {
                if matches!(event, capture::SystemEvent::Changed) {
                    // A window being resized changes many times: at most 3 restarts a second.
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                }
                let handled = this.update(cx, |root, cx| root.on_system_event(event, cx));
                if handled.is_err() {
                    break;
                }
            }
        }));
        // A forwarding thread gives each frame to the encoder and to the preview. Mac: both are
        // the same GPU buffer, nothing is copied.
        #[cfg(target_os = "macos")]
        {
            let _ = window;
            std::thread::spawn(move || {
                while let Ok(frame) = raw_rx.recv_blocking() {
                    if snapshot::take_request() {
                        snapshot::save_420f("sent", &frame.pixels);
                    }
                    send_tx.force_send(frame.clone()).ok();
                    if preview_tx.force_send(frame).is_err() {
                        break;
                    }
                }
            });
            self.video = Some(cx.new(|cx| VideoView::new(preview_rx, None, cx)));
        }
        // Windows: the preview is a copy of the screen in a GPU texture shared with the window
        // (capture::preview), drawn like the viewer's pictures.
        #[cfg(windows)]
        {
            std::thread::spawn(move || {
                while let Ok(frame) = raw_rx.recv_blocking() {
                    let shown = frame_view::Shown::Texture(frame.preview);
                    send_tx.force_send(frame).ok();
                    if preview_tx.force_send(shown).is_err() {
                        break;
                    }
                }
            });
            self.frames = Some(cx.new(|cx| FrameView::new(preview_rx, window, cx)));
        }
    }

    /// LIVE counts from the watched video's first picture.
    fn on_picture(&mut self, cx: &mut Context<Self>) {
        if self.watching && self.live_since.is_none() && self.has_picture(cx) {
            self.live_since = Some(Instant::now());
            cx.notify();
        }
    }

    /// Viewer: network -> decoder -> view.
    fn start_watching_video(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Video {
        let mut taker = None;
        self.glow = Some(cx.new(|cx| {
            let (glow, t) = glow::Glow::new(cx);
            taker = Some(t);
            glow
        }));
        // Mac: the engine decodes (VideoToolbox) into GPU buffers, drawn as a surface.
        #[cfg(target_os = "macos")]
        {
            let _ = window;
            let (decoded_tx, decoded_rx) = async_channel::bounded(1);
            let video = cx.new(|cx| VideoView::new(decoded_rx, taker, cx));
            cx.observe(&video, |this, _, cx| this.on_picture(cx)).detach(); // ends with the view
            self.video = Some(video);
            Video::Receive(decoded_tx)
        }
        // Windows: our GPU decoder, drawn from a shared GPU texture.
        #[cfg(not(target_os = "macos"))]
        {
            let (packet_tx, packet_rx) = async_channel::unbounded();
            let (images_tx, images_rx) = async_channel::bounded(1);
            gpu_decode::start(packet_rx, images_tx, taker);
            let frames = cx.new(|cx| FrameView::new(images_rx, window, cx));
            cx.observe(&frames, |this, _, cx| this.on_picture(cx)).detach(); // ends with the view
            self.frames = Some(frames);
            Video::ReceiveEncoded(packet_tx)
        }
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let window_full = window.is_fullscreen();
        if self.window_full && !window_full {
            self.video_only = false; // however the window left full screen
        }
        self.window_full = window_full;
        self.full_screen = self.video_only && window_full;
        if !self.show_controls() && !self.settings_open && self.share_picker.is_none() {
            cx.hide_cursor_until_mouse_moves(); // with the buttons
        }
        // Keys go to the focused element. When that is a field no longer on screen, they would
        // go nowhere: take them back.
        let field_has_keys = self.fields_on_screen().iter().any(|f| f.read(cx).focus_handle(cx).is_focused(window));
        if !field_has_keys && !self.focus.is_focused(window) {
            let focus = self.focus.clone();
            window.defer(cx, move |window, cx| window.focus(&focus, cx));
        }
        let content = if self.joined { screens::room(self, cx).into_any_element() } else { screens::welcome(self, cx).into_any_element() };
        div()
            .id("root")
            .track_focus(&self.focus)
            .relative()
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                if this.full_screen {
                    this.toggle_full_screen(window, cx);
                } else if this.settings_open || this.changes_open || this.share_picker.is_some() {
                    (this.settings_open, this.changes_open) = (false, false);
                    this.close_share_picker(cx);
                } else if window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &Close, window, cx| {
                if this.may_close(window, cx) {
                    cx.quit();
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleStats, _window, cx| {
                this.toggle_stats(cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleMic, _, _| this.toggle_mic()))
            .on_key_down(|event, window, cx| {
                if event.keystroke.key == "tab" {
                    if event.keystroke.modifiers.shift { window.focus_prev(cx) } else { window.focus_next(cx) }
                }
            })
            .size_full()
            .bg(rgb(theme::BG))
            .when(self.saved.background_glow && !self.full_screen, |root| {
                root.bg(linear_gradient(
                    180.,
                    linear_color_stop(rgb(theme::BG_WARM), 0.),
                    linear_color_stop(rgb(theme::BG), 0.6),
                ))
            })
            .text_color(rgb(theme::TEXT))
            .font_family(theme::FONT_UI)
            .text_size(px(theme::SIZE_BODY))
            .line_height(relative(theme::LINE))
            .child(content)
            .when(self.show_stats, |root| root.child(self.stats.clone()))
    }
}

/// The Dock icon. The app runs as a plain program, with no bundle to take an icon from.
#[cfg(target_os = "macos")]
fn set_dock_icon() {
    use objc2::AnyThread;
    use objc2_app_kit::{NSApplication, NSImage};
    let data = objc2_foundation::NSData::with_bytes(include_bytes!("../assets/icon/icon.png"));
    let Some(main_thread) = objc2::MainThreadMarker::new() else { return };
    if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
        // SAFETY: on the main thread, with a valid image.
        unsafe { NSApplication::sharedApplication(main_thread).setApplicationIconImage(Some(&image)) };
    }
}

fn main() {
    #[cfg(windows)]
    win_media::process::use_parent_terminal();
    application().run(|cx: &mut App| {
        theme::load_fonts(cx);
        textfield::bind_keys(cx);
        #[cfg(target_os = "macos")]
        set_dock_icon();
        #[cfg(target_os = "macos")]
        cx.on_action(|_: &OpenColors, cx| colors::open(cx));
        // Cmd on the Mac, Ctrl on Windows. This gpui has no "secondary-" keys (it panics).
        let [q, w, i, m] = if cfg!(windows) { ["ctrl-q", "ctrl-w", "ctrl-i", "ctrl-shift-m"] } else { ["cmd-q", "cmd-w", "cmd-i", "cmd-shift-m"] };
        cx.bind_keys([
            KeyBinding::new(q, Quit, None),
            KeyBinding::new(w, Close, None),
            KeyBinding::new(i, ToggleStats, None),
            KeyBinding::new(m, ToggleMic, None),
            KeyBinding::new("escape", Escape, None),
        ]);
        #[cfg(target_os = "macos")]
        cx.bind_keys([KeyBinding::new("cmd-k", OpenColors, None)]);

        let bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(900.), px(680.))),
                titlebar: Some(TitlebarOptions { title: Some(TITLE.into()), ..Default::default() }),
                ..Default::default()
            },
            |window, cx| {
                let root = cx.new(|cx| Root::new(window, cx));
                // Quit (also from the Colors window) and closing the window ask first while streaming.
                let asked = root.downgrade();
                let may_leave = move |cx: &mut App| asked.update(cx, |root, cx| root.may_leave(cx)).unwrap_or(true);
                cx.on_action(move |_: &Quit, cx| {
                    if may_leave(cx) {
                        cx.quit();
                    }
                });
                let closed = root.downgrade();
                window.on_window_should_close(cx, move |window, cx| closed.update(cx, |root, cx| root.may_close(window, cx)).unwrap_or(true));
                root
            },
        )
        .detach_and_log_err(cx);

        cx.on_window_closed(|cx, _| {
            // The sharer's bar alone does not keep the app open.
            if cx.windows().iter().all(|w| w.downcast::<overlay::Bar>().is_some()) {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}
