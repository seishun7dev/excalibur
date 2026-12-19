// The room: the server connection, the people list, our stream or watch. One task owns all of
// it (`RoomTask`); the screens send commands (`Cmd`) and get events (`RoomEvent`), so the UI
// thread never waits on the network. The server may go away (Render sleeps): the links keep
// running, and the room tries again by itself until it is back.

use std::pin::Pin;
use std::time::{Duration, Instant};

use libwebrtc::prelude::PeerConnectionFactory;
use protocol::{ClientMsg, JoinError, ServerMsg, State, Update, User};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::capture::Frame;
use crate::lk::{LinkEvent, Stream, Video, Watch};
use crate::metrics;
use crate::model::{Codec, Sound};
use crate::signal::{self, Role, Socket};

/// An attempt to enter the room: the open connection and the server's first messages, up to the answer. Dropping it
/// ends it.
type Attempt = Pin<Box<dyn Future<Output = Option<(Socket, Vec<ServerMsg>)>> + Send>>;

pub enum Cmd {
    /// The server is away: try now, not at the next planned time.
    Reconnect,
    StartStream { frames: async_channel::Receiver<Frame>, codec: Codec, sound: Sound },
    StopStream,
    Watch(Video),
    StopWatch,
    Chat(String),
}

/// The link to the stream we watch.
#[derive(Clone, Copy, PartialEq)]
pub enum LinkState {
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
    Link(LinkState),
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
    peer: String,
    name: String,
    video: Video,
    /// The link failed and this is its replacement: a second failure ends the watch.
    replaced: bool,
    /// No link, and the streamer is not in the people list, since.
    missing: Option<Instant>,
}

struct RoomTask {
    me: String,
    name: String,
    room: String,
    password: String,
    events: async_channel::Sender<RoomEvent>,
    /// The engine's threads. Every link comes from it; it is dropped after them.
    factory: PeerConnectionFactory,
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
            factory: PeerConnectionFactory::default(),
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
            }
        }
        // Links first (the factory must outlive them), then the Leave, sent before the socket closes.
        this.stream = None;
        (this.watch, this.watching) = (None, None);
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
            state: self.state,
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
            server.send(ClientMsg::State(self.state)).ok();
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
                self.state = State { streaming: true, watching: false };
                self.send_state();
            }
            Cmd::StopStream => {
                self.stream = None;
                self.state.streaming = false;
                self.send_state();
            }
            Cmd::Watch(video) => {
                let host = self.users.iter().find(|u| u.state.streaming && u.id != self.me);
                let Some(host) = host else {
                    let text = "Nobody is streaming now.".into();
                    return self.say(RoomEvent::WatchEnded { text, failed: false });
                };
                self.watching = Some(Watching { peer: host.id.clone(), name: host.name.clone(), video, replaced: false, missing: None });
                self.state.watching = true;
                self.send_state();
                self.say(RoomEvent::Link(LinkState::Connecting));
                self.ask_for_stream();
            }
            Cmd::Chat(text) => {
                if let Some(server) = &self.to_server {
                    server.send(ClientMsg::Chat { text }).ok();
                }
            }
            Cmd::StopWatch => {
                if let Some(watch) = self.watch.take() {
                    let stop = json!({ "type": "stop", "link": watch.link.id });
                    self.outbox.send((watch.link.peer.clone(), stop)).ok();
                }
                self.watching = None;
                self.state.watching = false;
                self.send_state();
            }
        }
    }

    /// A new link to the streamer we watch, as soon as a fresh people list shows them streaming.
    fn ask_for_stream(&mut self) {
        let Some(watching) = &self.watching else { return };
        let listed = self.users.iter().any(|u| u.id == watching.peer && u.state.streaming);
        if !self.users_fresh || !listed {
            return; // follow_users calls again
        }
        self.watch = None; // first: its drop clears the sound and video outputs
        let id = self.next_link;
        self.next_link += 1;
        let (peer, video) = (watching.peer.clone(), watching.video.clone());
        match Watch::new(&self.factory, peer, id, video, self.outbox.clone(), self.report.clone()) {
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
        self.state.watching = false;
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
            }
            ServerMsg::PeerJoined { name, .. } => self.say(RoomEvent::Toast(format!("{name} joined the room"))),
            ServerMsg::PeerLeft { id, name } => {
                self.say(RoomEvent::Toast(format!("{name} left the room")));
                if let Some(stream) = &mut self.stream {
                    stream.remove_viewer(&id);
                }
                if self.watching.as_ref().is_some_and(|w| w.peer == id) {
                    self.end_watch(format!("The stream ended: {name} left the room."), false);
                }
            }
            ServerMsg::Signal { from, data } => self.signal(from, &data),
            ServerMsg::Chat { name, text, .. } => self.say(RoomEvent::Chat { name, text }),
        }
        true
    }

    /// The people list changed. Links close only on what the list shows, never on who is
    /// missing from it (after a server restart, people come back one by one).
    fn follow_users(&mut self) {
        let person = |id: &str| self.users.iter().find(|u| u.id == id);
        if let Some(stream) = &mut self.stream {
            let gone: Vec<String> = stream
                .links
                .keys()
                .filter(|peer| person(peer).is_some_and(|u| !u.state.watching))
                .cloned()
                .collect();
            for peer in gone {
                stream.remove_viewer(&peer);
            }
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
            if person(&watching.peer).is_some_and(|u| !u.state.streaming) {
                self.end_watch(format!("{} stopped sharing.", watching.name), false);
            } else if self.watch.is_none() {
                self.ask_for_stream();
            }
        }
    }

    /// A signal for one of our links: by sender and link number. Others are dropped.
    fn signal(&mut self, from: String, data: &str) {
        let json: Value = serde_json::from_str(data).unwrap_or_default();
        let Some(link) = json["link"].as_u64() else { return };
        if let Some(stream) = &mut self.stream {
            match json["type"].as_str() {
                Some("request_offer") => {
                    if let Err(error) = stream.add_viewer(from, link, self.outbox.clone(), self.report.clone()) {
                        eprintln!("a viewer could not connect: {error}"); // the viewer sees it and asks again
                    }
                }
                Some("stop") => {
                    if stream.links.get(&from).is_some_and(|l| l.id == link) {
                        stream.remove_viewer(&from);
                    }
                }
                _ => {
                    if let Some(l) = stream.links.get(&from).filter(|l| l.id == link) {
                        l.deliver(json);
                    }
                }
            }
        } else if let Some(watch) = &self.watch
            && watch.link.peer == from
            && watch.link.id == link
        {
            watch.link.deliver(json);
        }
    }

    fn link_event(&mut self, event: LinkEvent) {
        let (peer, id, state) = match &event {
            LinkEvent::Connected(peer, id) => (peer, *id, Some(LinkState::Connected)),
            LinkEvent::Interrupted(peer, id) => (peer, *id, Some(LinkState::Interrupted)),
            LinkEvent::Closed(peer, id, _) => (peer, *id, None),
        };
        if let Some(stream) = &mut self.stream
            && stream.links.get(peer).is_some_and(|l| l.id == id)
        {
            match state {
                Some(state) => stream.set_connected(peer, state == LinkState::Connected),
                None => stream.remove_viewer(peer),
            }
        }
        if self.watch.as_ref().is_none_or(|w| w.link.peer != *peer || w.link.id != id) {
            return;
        }
        let Some(watching) = &mut self.watching else { return };
        match event {
            LinkEvent::Connected(..) => {
                watching.replaced = false;
                self.say(RoomEvent::Link(LinkState::Connected));
            }
            LinkEvent::Interrupted(..) => self.say(RoomEvent::Link(LinkState::Interrupted)),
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
        let mut rows = Vec::new();
        if let Some(stream) = &mut self.stream {
            let sound = stream.sound;
            for link in stream.links.values_mut() {
                let name = self.users.iter().find(|u| u.id == link.peer).map_or("?".to_string(), |u| u.name.clone());
                rows.push(("viewer", name));
                rows.extend(link.stats(Role::Host, sound).await);
            }
        }
        if let Some(watch) = &mut self.watch {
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
            users: vec![User { id: "a".into(), name: "Anna".into(), state: State { streaming, watching: false } }],
        };
        let ended = || std::iter::from_fn(|| said.try_recv().ok()).find_map(|e| match e {
            RoomEvent::WatchEnded { failed, .. } => Some(failed),
            _ => None,
        });
        let id = |room: &RoomTask| room.watch.as_ref().map(|w| w.link.id);
        let closed = |id: u64| LinkEvent::Closed("a".into(), id, "test".into());
        let (video, _frames) = async_channel::bounded(1);
        assert!(room.server(anna(true)));
        room.command(Cmd::Watch(Video::Receive(video.clone())));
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
        room.command(Cmd::Watch(Video::Receive(video.clone())));
        assert!(room.server(ServerMsg::Users { users: Vec::new() }));
        room.link_event(closed(3));
        room.give_up_missing();
        assert_eq!((id(&room), ended()), (None, None));
        room.watching.as_mut().unwrap().missing = Instant::now().checked_sub(Duration::from_secs(61));
        room.give_up_missing();
        assert_eq!((ended(), room.state.watching), (Some(true), false));
        assert!(room.server(anna(true)));

        // The streamer stops: a normal end, and the video sender is let go.
        room.command(Cmd::Watch(Video::Receive(video.clone())));
        assert!(room.server(anna(false)));
        assert_eq!((id(&room), ended()), (None, Some(false)));
        assert!(room.watching.is_none());

        // Tries to come back: 1, 2, 4 and so on, then every 2 minutes.
        room.tries = 0;
        let waits: Vec<_> = (0..9).map(|_| room.next_wait().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 64, 120, 120]);
    }

    /// Two people in one room: a message reaches the other one only, with the sender's name.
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
        std::thread::sleep(Duration::from_millis(200));
        while let Ok(event) = anna_events.try_recv() {
            assert!(!matches!(event, RoomEvent::Chat { .. }), "the sender got its own message back");
        }
    }
}
