// The room: the server connection, the people list, our stream or watch. One task owns all of
// it (`RoomTask`); the screens send commands (`Cmd`) and get events (`RoomEvent`), so the UI
// thread never waits on the network. The server may go away (Render sleeps): the links keep
// running, and the room tries again by itself until it is back.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use libwebrtc::prelude::PeerConnectionFactory;
use protocol::{ClientMsg, JoinError, ServerMsg, State, Update, User};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::capture::Frame;
use crate::devices;
use crate::lk::{self, Forward, LinkEvent, Stream, Video, Viewers, Watch};
use crate::metrics;
use crate::model::{Codec, Sound};
use crate::reactions;
use crate::signal::{self, Role, Socket};
use crate::store::SoundCard;
use crate::voice::Voice;

/// An attempt to enter the room: the open connection and the server's first messages, up to the answer. Dropping it
/// ends it.
type Attempt = Pin<Box<dyn Future<Output = Option<(Socket, Vec<ServerMsg>)>> + Send>>;

pub enum Cmd {
    /// The server is away: try now, not at the next planned time.
    Reconnect,
    StartStream { frames: async_channel::Receiver<Frame>, codec: Codec, sound: Sound },
    StopStream,
    /// `through`: the id of a viewer who is to pass the stream on. None: straight from the streamer.
    Watch { video: Video, through: Option<String> },
    StopWatch,
    /// Let this person watch through us, or not (also when they already do).
    Accept(String),
    Refuse(String),
    Chat(String),
    /// Devices, volumes and Studio voice, for us only. Also the first message.
    SoundCard(SoundCard),
    /// Join voice, or turn the microphone off or on there: Some(muted). None: leave voice.
    Voice(Option<bool>),
    /// Silence all friends, or not. Leaving voice ends it.
    Deaf(bool),
    /// One of `reactions::EMOJI`, to everyone else.
    React(&'static str),
    /// As if the link we watch on failed.
    #[cfg(test)]
    BreakLink,
}

/// The link to the stream we watch.
#[derive(Clone, Copy, PartialEq)]
pub enum LinkState {
    /// The person we want to watch through has not answered yet.
    Asking,
    Connecting,
    Connected,
    /// No packets get through, or the link failed and a new one is on its way.
    Interrupted,
}

pub enum RoomEvent {
    /// In the room: the first join, or back after a reconnect.
    Joined { has_password: bool },
    /// The newest app.
    Latest(Update),
    /// The people list. `me`: our own id.
    Users { users: Vec<User>, me: String },
    /// No server connection. Links keep running, and the room tries again by itself.
    Away,
    /// The server never answered the first join. The room is over.
    NotReached,
    /// The server refused the join. The room is over.
    Refused(JoinError),
    Toast(String),
    /// A chat message from someone else.
    Chat { name: String, text: String },
    /// Someone else's reaction.
    Reaction(&'static str),
    Link(LinkState),
    /// Who passes the stream on to us. None: straight from the streamer.
    Source(Option<String>),
    /// Who wants to watch through us, and who does.
    Forwarding { asking: Vec<String>, to: Vec<String> },
    /// Our voice now, as in `Cmd::Voice`.
    Voice(Option<bool>),
    /// Who talks now (their ids, ours too).
    Talking(Vec<String>),
    /// This computer's speakers and microphones.
    Devices(devices::Both),
    /// Our stream is over: someone else streams, or the encoder failed.
    StreamStopped(String),
    /// The stream we watched is over. `failed`: something broke, not a normal end.
    WatchEnded { text: String, failed: bool },
}

/// The running room. Dropping it leaves the room; that waits up to 2 s, so drop it off the UI
/// thread.
pub struct Room {
    cmds: Option<mpsc::UnboundedSender<Cmd>>,
    done: std::sync::mpsc::Receiver<()>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Room {
    pub fn open(name: String, room: String, password: String, events: async_channel::Sender<RoomEvent>) -> Room {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (cmds, from_ui) = mpsc::unbounded_channel();
        let (finished, done) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            RoomTask::run(name, room, password, events, from_ui).await;
            finished.send(()).ok();
        });
        Room { cmds: Some(cmds), done, runtime: Some(runtime) }
    }

    pub fn send(&self, cmd: Cmd) {
        if let Some(cmds) = &self.cmds {
            cmds.send(cmd).ok();
        }
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.cmds = None; // the task leaves the room, closes its links and ends
        self.done.recv_timeout(Duration::from_secs(2)).ok();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// This app's id in the room, for this room only. Unique enough for 10 people.
fn new_id() -> String {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{nanos:x}-{:x}-{n}", std::process::id())
}

/// The stream we want to see. It stays while its link is being replaced.
struct Watching {
    /// The streamer.
    peer: String,
    name: String,
    /// Who sends it to us: the streamer, or a viewer who passes it on.
    source: String,
    video: Video,
    /// The link failed and this is its replacement: a second failure ends the watch.
    replaced: bool,
    /// No link, and the streamer is not in the people list, since.
    missing: Option<Instant>,
    /// The stream's codec, when we can pass it on: it comes straight from the streamer, whose app
    /// hears our limit.
    codec: Option<Codec>,
    /// Passes it on to others, from the first one who asks.
    forward: Option<Forward>,
}

impl Watching {
    fn straight(&self) -> bool {
        self.source == self.peer
    }
}

/// The people we send to, as the streamer or as one who passes the stream on.
fn viewers<'a>(stream: &'a mut Option<Stream>, watching: &'a mut Option<Watching>) -> Option<&'a mut Viewers> {
    match stream {
        Some(stream) => Some(&mut stream.viewers),
        None => Some(&mut watching.as_mut()?.forward.as_mut()?.viewers),
    }
}

struct RoomTask {
    me: String,
    name: String,
    room: String,
    password: String,
    events: async_channel::Sender<RoomEvent>,
    /// The stream's engine: every link of a stream comes from it, and it is dropped after them. Voice
    /// has its own. Made by the first stream: its threads run also when nothing plays.
    /// ponytail: it then stays until we leave the room.
    factory: LazyLock<PeerConnectionFactory>,
    to_server: Option<mpsc::UnboundedSender<ClientMsg>>,
    from_server: Option<mpsc::UnboundedReceiver<ServerMsg>>,
    attempt: Option<Attempt>,
    /// Failed attempts to come back since we were last in.
    tries: u32,
    /// The server confirmed us once: later joins are resumes (quiet, state kept).
    joined: bool,
    state: State,
    users: Vec<User>,
    /// `users` came over the present connection (after a reconnect the old list may be wrong).
    users_fresh: bool,
    stream: Option<Stream>,
    watching: Option<Watching>,
    /// The link for `watching`. None: waiting to ask for a new one.
    watch: Option<Watch>,
    /// Apart from all of the above: its own engine and links.
    voice: Option<Voice>,
    /// How loud each friend plays here (`SoundCard::people`).
    volumes: BTreeMap<String, u32>,
    deaf: bool,
    talking: Vec<String>,
    /// What the screen knows of `Forwarding`.
    told: (Vec<String>, Vec<String>),
    next_link: u64,
    /// Links send their signals here; the room passes them to the current socket.
    outbox: mpsc::UnboundedSender<(String, Value)>,
    report: mpsc::UnboundedSender<LinkEvent>,
}

impl RoomTask {
    fn new(
        name: String,
        room: String,
        password: String,
        events: async_channel::Sender<RoomEvent>,
        outbox: mpsc::UnboundedSender<(String, Value)>,
        report: mpsc::UnboundedSender<LinkEvent>,
    ) -> RoomTask {
        RoomTask {
            me: new_id(),
            name,
            room,
            password,
            events,
            factory: LazyLock::new(PeerConnectionFactory::default),
            to_server: None,
            from_server: None,
            attempt: None,
            tries: 0,
            joined: false,
            state: State::default(),
            users: Vec::new(),
            users_fresh: false,
            stream: None,
            watching: None,
            watch: None,
            voice: None,
            volumes: BTreeMap::new(),
            deaf: false,
            talking: Vec::new(),
            told: Default::default(),
            next_link: 1,
            outbox,
            report,
        }
    }

    fn say(&self, event: RoomEvent) {
        self.events.try_send(event).ok();
    }

    async fn run(
        name: String,
        room: String,
        password: String,
        events: async_channel::Sender<RoomEvent>,
        mut from_ui: mpsc::UnboundedReceiver<Cmd>,
    ) {
        let (outbox, mut outgoing) = mpsc::unbounded_channel();
        let (report, mut reports) = mpsc::unbounded_channel();
        let mut this = RoomTask::new(name, room, password, events, outbox, report);
        // Render puts a server to sleep after 15 min without a message.
        let mut keep_awake = tokio::time::interval(Duration::from_secs(5 * 60));
        let mut stats = tokio::time::interval(Duration::from_secs(1));
        let mut forwarding = tokio::time::interval(Duration::from_millis(200));
        let mut devices = devices::changes();
        let mut used = None;
        let join = this.join();
        this.attempt = Some(Box::pin(signal::until_awake(move || enter(join.clone()))));
        loop {
            tokio::select! {
                cmd = from_ui.recv() => match cmd {
                    Some(cmd) => this.command(cmd),
                    None => break, // the Room was dropped: leave
                },
                message = recv(&mut this.from_server), if this.from_server.is_some() => match message {
                    Some(message) => {
                        if !this.server(message) {
                            break; // refused
                        }
                    }
                    None => this.lost(),
                },
                entered = run_attempt(&mut this.attempt), if this.attempt.is_some() => {
                    this.attempt = None;
                    if !this.entered(entered) {
                        break; // refused, or the server never woke up
                    }
                }
                Some((to, json)) = outgoing.recv() => {
                    if let Some(server) = &this.to_server {
                        server.send(ClientMsg::Signal { to, data: json.to_string() }).ok();
                    }
                }
                Some(event) = reports.recv() => this.link_event(event),
                _ = keep_awake.tick() => {
                    if let Some(server) = &this.to_server {
                        server.send(ClientMsg::Ka).ok();
                    }
                }
                _ = stats.tick() => {
                    this.give_up_missing();
                    this.stats().await;
                }
                _ = forwarding.tick() => {
                    this.forwarding();
                    this.follow_voice();
                }
                Some(now) = devices.recv() => {
                    let of = |devices: &devices::Devices| (devices.used.clone(), devices.chosen);
                    let new = (of(&now.output), of(&now.input));
                    let old = used.replace(new.clone()).unwrap_or_else(|| new.clone());
                    if old.0 != new.0 && let Some(watch) = &this.watch {
                        watch.reopen_speakers();
                    }
                    if old != new && let Some(voice) = &mut this.voice {
                        voice.reopen();
                    }
                    this.say(RoomEvent::Devices(now));
                }
            }
        }
        // Links first (the factory must outlive them), then the Leave, sent before the socket closes.
        this.stream = None;
        (this.watch, this.watching, this.voice) = (None, None, None);
        metrics::set_webrtc(Vec::new());
        if let (Some(server), Some(mut from_server)) = (this.to_server.take(), this.from_server.take()) {
            server.send(ClientMsg::Leave).ok();
            drop(server);
            timeout(Duration::from_secs(1), async { while from_server.recv().await.is_some() {} }).await.ok();
        }
    }

    fn join(&self) -> ClientMsg {
        ClientMsg::Join {
            id: self.me.clone(),
            room: self.room.clone(),
            name: self.name.clone(),
            password: self.password.clone(),
            resume: self.joined,
            state: self.state.clone(),
        }
    }

    /// An attempt's result. False: the room is over.
    fn entered(&mut self, entered: Option<(Socket, Vec<ServerMsg>)>) -> bool {
        let Some(((server, from_server), messages)) = entered else {
            if !self.joined {
                self.say(RoomEvent::NotReached);
                return false;
            }
            self.come_back();
            return true;
        };
        (self.to_server, self.from_server) = (Some(server), Some(from_server));
        if !messages.into_iter().all(|m| self.server(m)) {
            return false;
        }
        self.tries = 0;
        self.send_state(); // it may have changed since the attempt began
        true
    }

    /// The connection dropped.
    fn lost(&mut self) {
        (self.to_server, self.from_server, self.users_fresh) = (None, None, false);
        self.come_back();
    }

    /// The next attempt: after 1, 2, 4, 8, 16, 32, 64, then every 120 s, for as long as we are in the room.
    fn come_back(&mut self) {
        let wait = self.next_wait();
        self.try_after(wait);
    }

    fn next_wait(&mut self) -> Duration {
        let wait = Duration::from_secs((1 << self.tries.min(7)).min(120));
        self.tries += 1;
        wait
    }

    fn try_after(&mut self, wait: Duration) {
        let join = self.join();
        self.attempt = Some(Box::pin(async move {
            tokio::time::sleep(wait).await;
            timeout(signal::TRY, enter(join)).await.ok()?
        }));
        self.say(RoomEvent::Away);
    }

    fn send_state(&self) {
        if let Some(server) = &self.to_server {
            server.send(ClientMsg::State(self.state.clone())).ok();
        }
    }

    fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Reconnect => {
                if self.joined && self.to_server.is_none() {
                    self.tries = 0;
                    self.try_after(Duration::ZERO);
                }
            }
            Cmd::StartStream { frames, codec, sound } => {
                // The old ones go first: their drop clears the sound and video outputs.
                (self.watch, self.watching, self.stream) = (None, None, None);
                self.stream = Some(Stream::new(&self.factory, frames, codec, sound, self.events.clone()));
                self.state = State { streaming: true, voice: self.state.voice, ..State::default() };
                self.send_state();
            }
            Cmd::StopStream => {
                self.stream = None;
                self.state.streaming = false;
                self.send_state();
            }
            Cmd::Watch { video, through } => {
                self.stop_watching(); // the old ones go first, as above
                let host = self.users.iter().find(|u| u.state.streaming && u.id != self.me);
                let Some(host) = host else {
                    self.end_watch("Nobody is streaming now.".into(), false);
                    return;
                };
                self.watching = Some(Watching {
                    peer: host.id.clone(),
                    name: host.name.clone(),
                    source: through.clone().unwrap_or_else(|| host.id.clone()),
                    video,
                    replaced: false,
                    missing: None,
                    codec: None,
                    forward: None,
                });
                self.set_source(through);
                self.ask_for_stream();
            }
            Cmd::Accept(peer) => {
                if let Some(forward) = self.forward() {
                    forward.accept(&peer);
                }
            }
            Cmd::Refuse(peer) => {
                if let Some(forward) = self.forward() {
                    forward.refuse(&peer);
                }
            }
            Cmd::Chat(text) => {
                if let Some(server) = &self.to_server {
                    server.send(ClientMsg::Chat { text }).ok();
                }
            }
            Cmd::SoundCard(card) => {
                devices::choose(&card.output, &card.input); // `changes` answers
                lk::set_volume(card.stream, self.watch.as_ref());
                Voice::set_studio(card.studio);
                self.volumes = card.people;
                self.follow_voice();
            }
            // Through the signal relay, so the server needs no change. An app without reactions
            // drops it: it names no link.
            Cmd::React(emoji) => {
                for user in self.users.iter().filter(|u| u.id != self.me) {
                    self.outbox.send((user.id.clone(), json!({ "type": "reaction", "emoji": emoji }))).ok();
                }
            }
            Cmd::Voice(muted) => self.set_voice(muted),
            Cmd::Deaf(deaf) => {
                self.deaf = deaf;
                self.follow_voice();
            }
            #[cfg(test)]
            Cmd::BreakLink => {
                let link = &self.watch.as_ref().expect("a link").link;
                self.link_event(LinkEvent::Closed(link.peer.clone(), link.id, "test".into()));
            }
            Cmd::StopWatch => {
                self.stop_watching();
                (self.state.watching, self.state.from) = (false, None);
                self.send_state();
            }
        }
    }

    fn set_voice(&mut self, mut muted: Option<bool>) {
        if muted.is_none() {
            (self.voice, self.deaf) = (None, false);
        } else if self.voice.is_none() {
            match Voice::new(self.me.clone(), self.outbox.clone()) {
                Ok(voice) => self.voice = Some(voice),
                Err(error) => {
                    muted = None;
                    self.say(RoomEvent::Toast(format!("Voice could not start: {error}.")));
                }
            }
        }
        if let (Some(voice), Some(muted)) = (&mut self.voice, muted) {
            voice.set_muted(muted);
        }
        self.state.voice = muted;
        self.send_state(); // before any call of ours: the others take calls only from people in voice
        self.say(RoomEvent::Voice(muted));
        self.follow_voice();
    }

    /// Five times a second, and when the people list changes.
    fn follow_voice(&mut self) {
        let mut talking = Vec::new();
        if let Some(voice) = &mut self.voice {
            if self.users_fresh {
                voice.follow(&self.users);
            }
            voice.set_volumes(&self.volumes, self.deaf, &self.users);
            talking = voice.talking();
            if voice.no_sound() {
                self.say(RoomEvent::Toast("Your microphone gives no sound. Is it connected, and may Excalibur use it (system settings, Privacy)?".into()));
            }
        }
        if self.talking != talking {
            self.talking = talking.clone();
            self.say(RoomEvent::Talking(talking));
        }
    }

    /// Lets go of the stream we watch, and tells the person who sends it.
    fn stop_watching(&mut self) {
        if let Some(watch) = self.watch.take() {
            lk::say_stop(&self.outbox, watch.link.peer.clone(), watch.link.id);
        }
        self.watching = None;
    }

    fn forward(&mut self) -> Option<&mut Forward> {
        self.watching.as_mut()?.forward.as_mut()
    }

    /// We watch, through this person or straight from the streamer (None).
    fn set_source(&mut self, through: Option<String>) {
        let link = if through.is_some() { LinkState::Asking } else { LinkState::Connecting };
        (self.state.watching, self.state.from) = (true, None); // `from` once they accept
        self.send_state();
        self.say(RoomEvent::Source(through));
        self.say(RoomEvent::Link(link));
    }

    /// The person we wanted to watch through does not pass it on (any more): straight from the
    /// streamer. This does not use up the one replacement of that link.
    fn go_straight(&mut self) {
        let name = |id: &str| self.users.iter().find(|u| u.id == id).map_or("The other person", |u| &u.name).to_string();
        let Some(watching) = &mut self.watching else { return };
        let text = format!("{} is not passing it on. Now straight from {}.", name(&watching.source), watching.name);
        watching.source = watching.peer.clone();
        if let Some(watch) = self.watch.take() {
            lk::say_stop(&self.outbox, watch.link.peer.clone(), watch.link.id);
        }
        self.say(RoomEvent::Toast(text));
        self.set_source(None);
        self.ask_for_stream();
    }

    /// Five times a second: tells the streamer what our viewers can take, and the screen who asks.
    fn forwarding(&mut self) {
        let mut now = (Vec::new(), Vec::new());
        let mut lowest = None;
        if let Some(forward) = self.forward() {
            lowest = forward.viewers.lowest();
            now = (forward.asking(), forward.viewers.links.keys().cloned().collect());
            now.1.sort();
        }
        if let Some(watch) = &mut self.watch {
            watch.send_limit(lowest.unwrap_or(0));
        }
        if self.told != now {
            self.told = now.clone();
            self.say(RoomEvent::Forwarding { asking: now.0, to: now.1 });
        }
    }

    /// A new link for the stream we watch, as soon as a fresh people list shows the streamer
    /// streaming.
    fn ask_for_stream(&mut self) {
        let Some(watching) = &self.watching else { return };
        let listed = self.users.iter().any(|u| u.id == watching.peer && u.state.streaming);
        if !self.users_fresh || !listed {
            return; // follow_users calls again
        }
        self.watch = None; // first: its drop clears the sound and video outputs
        let id = self.next_link;
        self.next_link += 1;
        let (from, of, video) = (watching.source.clone(), watching.peer.clone(), watching.video.clone());
        match Watch::new(&self.factory, from, id, of, video, self.outbox.clone(), self.report.clone()) {
            Ok(watch) => self.watch = Some(watch),
            Err(error) => self.end_watch(format!("The stream could not start: {error}."), true),
        }
    }

    /// Once a second. A streamer whose connection dropped may come back, but not for ever: a
    /// crashed app or a closed laptop never says goodbye.
    fn give_up_missing(&mut self) {
        const COME_BACK: Duration = Duration::from_secs(60);
        let Some(watching) = &mut self.watching else { return };
        if self.watch.is_some() || !self.users_fresh {
            watching.missing = None; // while we have no server, the list says nothing
        } else if watching.missing.get_or_insert_with(Instant::now).elapsed() >= COME_BACK {
            let text = format!("The stream ended: {} lost the connection.", watching.name);
            self.end_watch(text, true);
        }
    }

    fn end_watch(&mut self, text: String, failed: bool) {
        (self.watch, self.watching) = (None, None);
        (self.state.watching, self.state.from) = (false, None);
        self.send_state();
        self.say(RoomEvent::WatchEnded { text, failed });
    }

    /// One message from the server. False: the room is over (refused).
    fn server(&mut self, message: ServerMsg) -> bool {
        match message {
            ServerMsg::Latest(update) => self.say(RoomEvent::Latest(update)),
            ServerMsg::Joined { has_password, .. } => {
                self.joined = true;
                self.say(RoomEvent::Joined { has_password });
            }
            ServerMsg::Error(error) => {
                self.say(RoomEvent::Refused(error));
                return false;
            }
            ServerMsg::Users { users } => {
                (self.users, self.users_fresh) = (users, true);
                self.say(RoomEvent::Users { users: self.users.clone(), me: self.me.clone() });
                self.follow_users();
                self.follow_voice();
            }
            ServerMsg::PeerJoined { name, .. } => self.say(RoomEvent::Toast(format!("{name} joined the room"))),
            ServerMsg::PeerLeft { id, name } => {
                self.say(RoomEvent::Toast(format!("{name} left the room")));
                self.viewer_gone(&id);
                if let Some(voice) = &mut self.voice {
                    voice.left(&id);
                }
                if self.watching.as_ref().is_some_and(|w| w.peer == id) {
                    self.end_watch(format!("The stream ended: {name} left the room."), false);
                } else if self.watching.as_ref().is_some_and(|w| w.source == id) {
                    self.go_straight();
                }
                self.users.retain(|u| u.id != id); // else voice calls them once more
            }
            ServerMsg::Signal { from, data } => self.signal(from, &data),
            ServerMsg::Chat { name, text, .. } => self.say(RoomEvent::Chat { name, text }),
        }
        true
    }

    /// The people list changed. Links close only on what the list shows, never on who is
    /// missing from it (after a server restart, people come back one by one).
    fn follow_users(&mut self) {
        let idle: Vec<String> = self.users.iter().filter(|u| !u.state.watching).map(|u| u.id.clone()).collect();
        for id in &idle {
            self.viewer_gone(id);
        }
        if self.stream.is_some() {
            // Two streamers (both pressed Start, or a server restart): the higher id stops.
            if let Some(other) = self.users.iter().find(|u| u.state.streaming && u.id < self.me) {
                let text = format!("{} is already streaming.", other.name);
                self.stream = None;
                self.state.streaming = false;
                self.send_state();
                self.say(RoomEvent::StreamStopped(text));
            }
        }
        if let Some(watching) = &self.watching {
            let streamer = self.users.iter().find(|u| u.id == watching.peer);
            if streamer.is_some_and(|u| !u.state.streaming) {
                self.end_watch(format!("{} stopped sharing.", watching.name), false);
            } else if !watching.straight() && idle.contains(&watching.source) {
                self.go_straight();
            } else if self.watch.is_none() {
                self.ask_for_stream();
            }
        }
    }

    /// A reaction, or a signal for one of our links: by sender and link number. Others are dropped.
    fn signal(&mut self, from: String, data: &str) {
        let json: Value = serde_json::from_str(data).unwrap_or_default();
        if json["type"] == "reaction" {
            if let Some(emoji) = reactions::EMOJI.into_iter().find(|e| json["emoji"] == *e) {
                self.say(RoomEvent::Reaction(emoji));
            }
            return;
        }
        if !json["voice"].is_null() {
            if let Some(voice) = &mut self.voice {
                voice.signal(from, json, &self.users);
            }
            return;
        }
        let Some(link) = json["link"].as_u64() else { return };
        let kind = json["type"].as_str().unwrap_or_default().to_string();
        // The link we watch on.
        if self.watch.as_ref().is_some_and(|w| w.link.peer == from && w.link.id == link) {
            return self.signal_from_source(&kind, json);
        }
        match kind.as_str() {
            "request_offer" => self.asked(from, link, json["of"].as_str()),
            "stop" => {
                let theirs = match (&self.stream, &self.watching) {
                    (Some(stream), _) => stream.viewers.links.get(&from).map(|l| l.id),
                    (None, Some(Watching { forward: Some(forward), .. })) => forward.link_of(&from),
                    _ => None,
                };
                if theirs == Some(link) {
                    self.viewer_gone(&from);
                }
            }
            _ => {
                if let Some(viewers) = viewers(&mut self.stream, &mut self.watching)
                    && let Some(l) = viewers.links.get(&from).filter(|l| l.id == link)
                {
                    l.deliver(json);
                }
            }
        }
    }

    /// A signal from the person who sends us the stream.
    fn signal_from_source(&mut self, kind: &str, json: Value) {
        let (Some(watch), Some(watching)) = (&self.watch, &mut self.watching) else { return };
        let (straight, from) = (watching.straight(), watching.source.clone());
        match kind {
            // Only somebody who passes a stream on says it.
            "stop" if !straight => return self.go_straight(),
            "offer" if straight => {
                let codec = lk::offered_codec(json["sdp"].as_str().unwrap_or_default());
                if codec != watching.codec {
                    watching.forward = None; // our viewers' links are for the old codec
                }
                watching.codec = codec;
            }
            _ => {}
        }
        watch.link.deliver(json);
        if kind == "offer" && !straight {
            // They accepted.
            self.state.from = Some(from);
            self.send_state();
            self.say(RoomEvent::Link(LinkState::Connecting));
        }
    }

    /// Somebody asks for a link: to our own stream, or through us to the one we watch (`of`, the
    /// streamer; an older app names nobody and means our own).
    fn asked(&mut self, from: String, link: u64, of: Option<&str>) {
        let (outbox, report) = (self.outbox.clone(), self.report.clone());
        if of.is_none_or(|of| of == self.me) {
            if let Some(stream) = &mut self.stream
                && let Err(error) = stream.viewers.add(from, link, outbox, report)
            {
                eprintln!("a viewer could not connect: {error}"); // the viewer sees it and asks again
            }
            return;
        }
        if let Some(watching) = &mut self.watching
            && watching.straight()
            && of == Some(&watching.peer)
            && let Some(codec) = watching.codec
        {
            let forward = watching.forward.get_or_insert_with(|| {
                let mut forward = Forward::new(&self.factory, codec, outbox, report);
                if let Some(watch) = &self.watch {
                    forward.listen(watch);
                }
                forward
            });
            return forward.ask(from, link);
        }
        lk::say_stop(&outbox, from, link);
    }

    /// A viewer of ours is gone, or one who asked.
    fn viewer_gone(&mut self, peer: &str) {
        if let Some(stream) = &mut self.stream {
            stream.viewers.remove(peer);
        } else if let Some(forward) = self.forward() {
            forward.gone(peer);
        }
    }

    fn link_event(&mut self, event: LinkEvent) {
        let (peer, id, state) = match &event {
            LinkEvent::Connected(peer, id) => (peer, *id, Some(LinkState::Connected)),
            LinkEvent::Interrupted(peer, id) => (peer, *id, Some(LinkState::Interrupted)),
            LinkEvent::Closed(peer, id, _) => (peer, *id, None),
        };
        if let Some(viewers) = viewers(&mut self.stream, &mut self.watching)
            && viewers.links.get(peer).is_some_and(|l| l.id == id)
        {
            match state {
                Some(state) => viewers.set_connected(peer, state == LinkState::Connected),
                None => viewers.remove(peer),
            }
        }
        let Some(watch) = self.watch.as_ref().filter(|w| w.link.peer == *peer && w.link.id == id) else { return };
        let Some(watching) = &mut self.watching else { return };
        match event {
            LinkEvent::Connected(..) => {
                watching.replaced = false;
                if let Some(forward) = &mut watching.forward {
                    forward.listen(watch); // a new link brings a new sound track
                }
                self.say(RoomEvent::Link(LinkState::Connected));
            }
            LinkEvent::Interrupted(..) => self.say(RoomEvent::Link(LinkState::Interrupted)),
            LinkEvent::Closed(..) if !watching.straight() => self.go_straight(),
            LinkEvent::Closed(.., reason) if watching.replaced => {
                self.end_watch(format!("The stream stopped: {reason}."), true);
            }
            // The streamer may be fine (a network change): ask for a new link, once.
            LinkEvent::Closed(..) => {
                watching.replaced = true;
                self.watch = None;
                self.say(RoomEvent::Link(LinkState::Interrupted));
                self.ask_for_stream();
            }
        }
    }

    /// Once a second: the engine's numbers for the stats panel, one group per link.
    async fn stats(&mut self) {
        if !metrics::wanted() {
            return metrics::set_webrtc(Vec::new());
        }
        let mut rows: Vec<_> = self.voice.iter().map(Voice::stats).collect();
        let name = |id: &str| self.users.iter().find(|u| u.id == id).map_or("?".to_string(), |u| u.name.clone());
        let through = self.watching.as_ref().filter(|w| !w.straight()).map(|w| name(&w.source));
        if let Some(viewers) = viewers(&mut self.stream, &mut self.watching) {
            let sound = viewers.sound;
            for link in viewers.links.values_mut() {
                rows.push(("viewer", name(&link.peer)));
                rows.extend(link.stats(Role::Host, sound).await);
            }
        }
        if let Some(watch) = &mut self.watch {
            rows.extend(through.map(|name| ("from", name)));
            rows.extend(watch.link.stats(Role::Viewer, 0).await);
        }
        metrics::set_webrtc(rows);
    }
}

/// Connects, sends the Join and waits for the answer (Joined or an error).
async fn enter(join: ClientMsg) -> Option<(Socket, Vec<ServerMsg>)> {
    let (server, mut from_server) = signal::connect_server(&signal::server_url()).await.ok()?;
    server.send(join).ok()?;
    let mut messages = vec![from_server.recv().await?];
    while matches!(messages.last(), Some(ServerMsg::Latest(_))) {
        messages.push(from_server.recv().await?);
    }
    Some(((server, from_server), messages))
}

/// The running attempt's result (only polled while there is one).
async fn run_attempt(attempt: &mut Option<Attempt>) -> Option<(Socket, Vec<ServerMsg>)> {
    match attempt {
        Some(attempt) => attempt.await,
        None => std::future::pending().await,
    }
}

/// The next server message (only polled while a socket is open).
async fn recv(from_server: &mut Option<mpsc::UnboundedReceiver<ServerMsg>>) -> Option<ServerMsg> {
    match from_server {
        Some(from_server) => from_server.recv().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server connection is cut (a full line, a Wi-Fi change): the room comes back by itself.
    #[test]
    #[ignore = "needs the signalling server on port 3999"]
    fn a_cut_connection_comes_back() {
        // A relay in front of the server, whose first connection we can cut.
        let relay = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", relay.local_addr().unwrap());
        let (first, cut) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for app in relay.incoming().map_while(Result::ok) {
                let server = std::net::TcpStream::connect("127.0.0.1:3999").unwrap();
                first.send(app.try_clone().unwrap()).ok();
                for (mut from, mut to) in
                    [(app.try_clone().unwrap(), server.try_clone().unwrap()), (server, app)]
                {
                    std::thread::spawn(move || std::io::copy(&mut from, &mut to).ok());
                }
            }
        });
        let before = std::env::var("STREAMER_SERVER").ok();
        unsafe { std::env::set_var("STREAMER_SERVER", url) };
        let (events, from_room) = async_channel::unbounded();
        let _room = Room::open("Anna".into(), "CUTCUT".into(), String::new(), events);
        let wait = |wanted: &dyn Fn(&RoomEvent) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                match from_room.try_recv() {
                    Ok(event) if wanted(&event) => return true,
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            false
        };
        let joined = |e: &RoomEvent| matches!(e, RoomEvent::Joined { .. });
        assert!(wait(&joined));
        cut.recv().unwrap().shutdown(std::net::Shutdown::Both).unwrap();
        assert!(wait(&|e| matches!(e, RoomEvent::Away)));
        assert!(wait(&joined), "it did not come back");
        match before {
            Some(url) => unsafe { std::env::set_var("STREAMER_SERVER", url) },
            None => unsafe { std::env::remove_var("STREAMER_SERVER") },
        }
    }

    /// A failed link to the streamer is replaced once, and only when a fresh people list shows
    /// them streaming. A second failure ends the watch.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_link_is_replaced_once() {
        let (events, said) = async_channel::unbounded();
        let (outbox, _out) = mpsc::unbounded_channel();
        let (report, _reports) = mpsc::unbounded_channel();
        let mut room = RoomTask::new("Ben".into(), "R".into(), String::new(), events, outbox, report);
        let anna = |streaming| ServerMsg::Users {
            users: vec![User { id: "a".into(), name: "Anna".into(), state: State { streaming, ..State::default() } }],
        };
        let ended = || std::iter::from_fn(|| said.try_recv().ok()).find_map(|e| match e {
            RoomEvent::WatchEnded { failed, .. } => Some(failed),
            _ => None,
        });
        let id = |room: &RoomTask| room.watch.as_ref().map(|w| w.link.id);
        let closed = |id: u64| LinkEvent::Closed("a".into(), id, "test".into());
        let (video, _frames) = async_channel::bounded(1);
        assert!(room.server(anna(true)));
        room.command(Cmd::Watch { video: Video::Receive(video.clone()), through: None });
        assert_eq!(id(&room), Some(1));

        // The server is away when the link fails: the new link waits for the list.
        room.lost();
        room.link_event(closed(1));
        assert_eq!((id(&room), room.state.watching), (None, true));
        assert!(room.server(anna(true)));
        assert_eq!((id(&room), ended()), (Some(2), None));
        room.link_event(closed(1)); // late news of the old link
        assert_eq!(id(&room), Some(2));
        room.link_event(closed(2));
        assert_eq!((id(&room), ended(), room.state.watching), (None, Some(true), false));

        // The streamer vanished without a goodbye: wait a minute, then end.
        room.command(Cmd::Watch { video: Video::Receive(video.clone()), through: None });
        assert!(room.server(ServerMsg::Users { users: Vec::new() }));
        room.link_event(closed(3));
        room.give_up_missing();
        assert_eq!((id(&room), ended()), (None, None));
        room.watching.as_mut().unwrap().missing = Instant::now().checked_sub(Duration::from_secs(61));
        room.give_up_missing();
        assert_eq!((ended(), room.state.watching), (Some(true), false));
        assert!(room.server(anna(true)));

        // The streamer stops: a normal end, and the video sender is let go.
        room.command(Cmd::Watch { video: Video::Receive(video.clone()), through: None });
        assert!(room.server(anna(false)));
        assert_eq!((id(&room), ended()), (None, Some(false)));
        assert!(room.watching.is_none());

        // Tries to come back: 1, 2, 4 and so on, then every 2 minutes.
        room.tries = 0;
        let waits: Vec<_> = (0..9).map(|_| room.next_wait().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 120, 120]);
    }

    #[cfg(target_os = "macos")]
    fn person(id: &str, state: State) -> User {
        User { id: id.into(), name: id.to_uppercase(), state }
    }

    /// The signals a room sent: to whom, what kind, and the link number.
    #[cfg(target_os = "macos")]
    fn sent(out: &mut mpsc::UnboundedReceiver<(String, Value)>) -> Vec<(String, String, u64)> {
        std::iter::from_fn(|| out.try_recv().ok())
            .filter(|(_, json)| json["type"] != "candidate" && json["type"] != "offer")
            .map(|(to, json)| (to, json["type"].as_str().unwrap().into(), json["link"].as_u64().unwrap()))
            .collect()
    }

    /// We are B: c gets nothing before our yes, and has to ask again after our no.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn passing_a_stream_on_needs_a_yes() {
        let (events, _said) = async_channel::unbounded();
        let (outbox, mut out) = mpsc::unbounded_channel();
        let (report, _reports) = mpsc::unbounded_channel();
        let mut room = RoomTask::new("Ben".into(), "R".into(), String::new(), events, outbox, report);
        let watching = State { watching: true, ..State::default() };
        let list = vec![person("a", State { streaming: true, ..State::default() }), person("c", watching.clone()), person("d", watching)];
        let ask = |of: &str, link: u64| format!(r#"{{"type":"request_offer","link":{link},"of":"{of}"}}"#);
        let stop = |to: &str, link: u64| (to.to_string(), "stop".to_string(), link);
        let told = |room: &mut RoomTask| {
            room.forwarding();
            room.told.clone()
        };
        let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
        let (video, _frames) = async_channel::bounded(1);
        room.server(ServerMsg::Users { users: list.clone() });
        room.command(Cmd::Watch { video: Video::Receive(video), through: None });
        // No offer from the streamer yet, or an older streamer: we cannot pass it on.
        room.signal("c".into(), &ask("a", 7));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(sent(&mut out).contains(&stop("c", 7)));
        room.signal("a".into(), r#"{"type":"offer","link":1,"sdp":"m=application 9\r\na=rtpmap:96 H264/90000"}"#);

        room.signal("c".into(), &ask("a", 8));
        room.signal("d".into(), &ask("a", 1));
        assert_eq!(told(&mut room), (ids(&["c", "d"]), ids(&[])), "nobody gets it before the yes");
        room.signal("c".into(), &ask("x", 9)); // somebody else's stream
        assert_eq!(sent(&mut out), [stop("c", 9)]);
        room.command(Cmd::Accept("c".into()));
        assert_eq!(told(&mut room), (ids(&["d"]), ids(&["c"])));
        room.command(Cmd::Accept("nobody".into()));

        // Our own link is replaced: c's stays.
        room.command(Cmd::BreakLink);
        assert_eq!((room.watch.as_ref().unwrap().link.id, told(&mut room).1), (2, ids(&["c"])));
        room.signal("c".into(), r#"{"type":"stop","link":7}"#); // an old link of theirs
        assert_eq!(told(&mut room).1, ids(&["c"]));

        tokio::time::sleep(Duration::from_millis(50)).await; // our new link's request goes out
        sent(&mut out);
        room.command(Cmd::Refuse("c".into()));
        assert_eq!((told(&mut room), sent(&mut out)), ((ids(&["d"]), ids(&[])), vec![stop("c", 8)]));
        room.signal("c".into(), &ask("a", 10));
        assert_eq!(told(&mut room), (ids(&["d", "c"]), ids(&[])), "a yes does not last");
        // d gives up; c is no longer watching.
        room.signal("d".into(), r#"{"type":"stop","link":1}"#);
        assert_eq!(told(&mut room).0, ids(&["c"]));
        room.server(ServerMsg::Users { users: vec![list[0].clone(), person("c", State::default()), list[2].clone()] });
        assert_eq!(told(&mut room), Default::default());

        // We stop, or start our own stream: whoever watches or waits goes to the streamer.
        room.signal("c".into(), &ask("a", 11));
        room.command(Cmd::Accept("c".into()));
        room.signal("d".into(), &ask("a", 2));
        sent(&mut out);
        room.command(Cmd::StopWatch);
        assert_eq!(sent(&mut out), [stop("a", 2), stop("d", 2), stop("c", 11)]);
        assert_eq!(told(&mut room), Default::default());
        let (_frames, frames) = async_channel::bounded(1);
        room.command(Cmd::StartStream { frames, codec: Codec::H264, sound: Sound::Best });
        room.signal("c".into(), &ask("a", 12));
        assert_eq!(sent(&mut out), [stop("c", 12)], "c must not get our screen instead");
        room.signal("c".into(), &ask(&room.me.clone(), 13));
        assert_eq!(room.stream.as_ref().unwrap().viewers.links["c"].id, 13);
    }

    /// We are C: whatever goes wrong with b, we go to a, once, and b hears that we left.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_forwarder_leads_to_the_streamer() {
        let (events, said) = async_channel::unbounded();
        let (outbox, mut out) = mpsc::unbounded_channel();
        let (report, _reports) = mpsc::unbounded_channel();
        let mut room = RoomTask::new("Cara".into(), "R".into(), String::new(), events, outbox, report);
        let a = person("a", State { streaming: true, ..State::default() });
        let b = person("b", State { watching: true, ..State::default() });
        let all = ServerMsg::Users { users: vec![a.clone(), b.clone()] };
        let (video, _frames) = async_channel::bounded(1);
        type Trouble = fn(&mut RoomTask, u64);
        let troubles: [(&str, Trouble); 4] = [
            ("stop", |room, link| room.signal("b".into(), &format!(r#"{{"type":"stop","link":{link}}}"#))),
            ("link", |room, link| room.link_event(LinkEvent::Closed("b".into(), link, "test".into()))),
            ("left", |room, _| _ = room.server(ServerMsg::PeerLeft { id: "b".into(), name: "B".into() })),
            ("list", |room, _| {
                let a = person("a", State { streaming: true, ..State::default() });
                room.server(ServerMsg::Users { users: vec![a, person("b", State::default())] });
            }),
        ];
        for (what, trouble) in troubles {
            room.server(all.clone());
            room.command(Cmd::Watch { video: Video::Receive(video.clone()), through: Some("b".into()) });
            let link = room.watch.as_ref().unwrap().link.id;
            assert_eq!((room.watch.as_ref().unwrap().link.peer.as_str(), &room.state.from), ("b", &None), "not accepted yet");
            room.signal("b".into(), &format!(r#"{{"type":"offer","link":{link},"sdp":""}}"#));
            assert_eq!(room.state.from.as_deref(), Some("b"));
            // b is missing from the list (a server restart): that alone means nothing.
            room.server(ServerMsg::Users { users: vec![a.clone()] });
            assert_eq!(room.watch.as_ref().unwrap().link.id, link, "{what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            sent(&mut out);
            while said.try_recv().is_ok() {}
            trouble(&mut room, link);
            let now = &room.watch.as_ref().unwrap().link;
            assert_eq!((now.peer.as_str(), now.id, &room.state.from), ("a", link + 1, &None), "{what}");
            assert!(!room.watching.as_ref().unwrap().replaced, "{what}: the streamer's link keeps its second try");
            tokio::time::sleep(Duration::from_millis(50)).await;
            let signals = sent(&mut out);
            assert_eq!(signals, [("b".into(), "stop".into(), link), ("a".into(), "request_offer".into(), link + 1)], "{what}");
            let toasts = std::iter::from_fn(|| said.try_recv().ok()).filter(|e| matches!(e, RoomEvent::Toast(t) if t.contains("Now straight from A"))).count();
            assert_eq!(toasts, 1, "{what}");
            room.signal("a".into(), &format!(r#"{{"type":"stop","link":{}}}"#, link + 1)); // as today: no meaning
            assert_eq!(room.watch.as_ref().unwrap().link.id, link + 1);
        }
    }

    /// Voice is apart from the stream and the server: neither ends it. Only Leave voice does.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a sound device"]
    async fn voice_goes_on() {
        let (events, said) = async_channel::unbounded();
        let (outbox, mut out) = mpsc::unbounded_channel();
        let (report, _reports) = mpsc::unbounded_channel();
        let mut room = RoomTask::new("Ben".into(), "R".into(), String::new(), events, outbox, report);
        // Higher than any id of ours: we call z.
        let z = |voice| ServerMsg::Users { users: vec![person("zz", State { streaming: true, voice, ..State::default() })] };
        let calls = |out: &mut mpsc::UnboundedReceiver<(String, Value)>| {
            std::iter::from_fn(|| out.try_recv().ok()).filter(|(_, json)| json["type"] == "offer" && json["voice"].is_u64()).count()
        };
        let voice = || std::iter::from_fn(|| said.try_recv().ok()).filter_map(|e| if let RoomEvent::Voice(v) = e { Some(v) } else { None }).last();
        room.server(z(Some(false)));
        room.command(Cmd::Voice(Some(true))); // muted: the test opens no microphone
        assert_eq!((voice(), room.state.voice), (Some(Some(true)), Some(true)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(calls(&mut out), 1);

        let (_frames, frames) = async_channel::bounded(1);
        room.command(Cmd::StartStream { frames, codec: Codec::H264, sound: Sound::Best });
        assert_eq!((room.state.streaming, room.state.voice), (true, Some(true)));
        room.command(Cmd::StopStream);
        assert_eq!((room.state.streaming, room.state.voice), (false, Some(true)));
        let (video, _pictures) = async_channel::bounded(1);
        room.command(Cmd::Watch { video: Video::Receive(video), through: None });
        room.command(Cmd::StopWatch);
        room.lost();
        room.follow_voice();
        assert!(room.voice.is_some() && room.state.voice == Some(true));
        room.server(z(Some(false)));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(calls(&mut out), 0, "the first link stays");

        room.command(Cmd::Voice(None));
        assert!(room.voice.is_none() && voice() == Some(None) && room.state.voice.is_none());
    }

    /// Another app's data: only our own emoji go on screen.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn an_unknown_reaction_is_dropped() {
        let (events, said) = async_channel::unbounded();
        let (outbox, _out) = mpsc::unbounded_channel();
        let (report, _reports) = mpsc::unbounded_channel();
        let mut room = RoomTask::new("Ben".into(), "R".into(), String::new(), events, outbox, report);
        for data in [r#"{"type":"reaction","emoji":"any text"}"#, r#"{"type":"reaction"}"#, "junk"] {
            room.signal("a".into(), data);
        }
        assert!(said.try_recv().is_err());
        room.signal("a".into(), r#"{"type":"reaction","emoji":"🔥"}"#);
        assert!(matches!(said.try_recv(), Ok(RoomEvent::Reaction("🔥"))));
    }

    /// Two people in one room: a message reaches the other one only, with the sender's name. So
    /// does a reaction.
    #[test]
    #[ignore = "needs the signalling server on port 3999"]
    fn chat_reaches_the_other() {
        if std::env::var_os("STREAMER_SERVER").is_none() {
            unsafe { std::env::set_var("STREAMER_SERVER", "ws://127.0.0.1:3999/ws") };
        }
        let open = |name: &str| {
            let (events, from_room) = async_channel::unbounded();
            (Room::open(name.into(), "CHATTT".into(), String::new(), events), from_room)
        };
        let wait = |events: &async_channel::Receiver<RoomEvent>, wanted: &dyn Fn(&RoomEvent) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if events.try_recv().is_ok_and(|e| wanted(&e)) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        };
        let ((anna, anna_events), (_ben, ben_events)) = (open("Anna"), open("Ben"));
        let both = |e: &RoomEvent| matches!(e, RoomEvent::Users { users, .. } if users.len() == 2);
        assert!(wait(&anna_events, &both) && wait(&ben_events, &both));
        anna.send(Cmd::Chat("hello é".into()));
        assert!(wait(&ben_events, &|e| matches!(e, RoomEvent::Chat { name, text } if name == "Anna" && text == "hello é")));
        anna.send(Cmd::React("🎉"));
        assert!(wait(&ben_events, &|e| matches!(e, RoomEvent::Reaction("🎉"))));
        std::thread::sleep(Duration::from_millis(200));
        while let Ok(event) = anna_events.try_recv() {
            assert!(!matches!(event, RoomEvent::Chat { .. } | RoomEvent::Reaction(_)), "the sender got its own message back");
        }
    }
}
