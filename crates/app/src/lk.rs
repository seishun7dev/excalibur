// Networking with Google's WebRTC engine (the one inside Chrome), through LiveKit's Rust
// bindings (`libwebrtc` crate). Mac and Windows: share and watch.
//
// What the engine does for us, the same way Chrome does:
// - decompress the video on the Mac viewer (VideoToolbox, the Mac's video chip),
// - resend lost packets (NACK) and ask for a keyframe when it must (PLI),
// - hold packets in a jitter buffer and put them back in order,
// - measure the network and change the bitrate to fit it (congestion control),
// - send packets at an even pace.
//
// What stays ours: the room (room.rs), capture, compressing the video (own_encoder.rs), the
// Windows viewer's decoder (tap.rs), and drawing.
//
// This file: one `Link` per peer connection, `Viewers` (one link per viewer), the streamer's
// `Stream` (one encoder for its `Viewers`), the viewer's `Watch` (one link) and `Forward` (a
// viewer that passes the stream on to `Viewers` of its own, with no second video encode). Links send their signals to the room, which
// passes them to the server, so a reconnect never touches a link.
//
// Order of events for one link:
// 1. The viewer sends {"type":"request_offer","link":n,"of":streamer} to the streamer, or to a
//    viewer that is to pass the stream on.
// 2. That person makes link n and an offer; the viewer answers. Network addresses follow one
//    by one as {"type":"candidate",..} (trickle ICE, as in Chrome). Every message carries n.
// 3. The engine opens a direct path (STUN only) and video starts.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::audio_stream::native::NativeAudioStream;
use libwebrtc::data_channel::{DataChannel, DataChannelInit};
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::stats::{IceCandidateType, QualityLimitationReason, RtcStats};
use libwebrtc::video_source::native::NativeVideoSource;
#[cfg(target_os = "macos")]
use libwebrtc::video_stream::native::NativeVideoStream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::capture::{self, Frame};
use crate::devices;
use crate::metrics;
use crate::model::{Codec, Sound};
use crate::room::RoomEvent;
use crate::signal::Role;

/// How long a link may take to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a person may take to accept that we watch through them.
pub const ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);

/// Bitrate: the engine starts at START and goes up to MAX while the network carries it.
const START_BITRATE: u64 = 20_000_000;
const MAX_BITRATE: u64 = 40_000_000;
/// ponytail: temporary, so the picture stays sharp when the engine cuts too deep. A network
/// slower than this fills its queues (seen: round trip 475 ms, 700 packets lost a second) and the
/// picture stops. Go back to 2 Mbps once the cause of the deep cuts is fixed.
const MIN_BITRATE: u64 = 8_000_000;
const BITRATES: BitrateSettings = BitrateSettings {
    min_bitrate_bps: Some(MIN_BITRATE),
    start_bitrate_bps: Some(START_BITRATE),
    max_bitrate_bps: Some(MAX_BITRATE),
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Viewer: where received video goes.
#[derive(Clone)]
pub enum Video {
    /// The engine decodes (VideoToolbox) and puts GPU frames here.
    #[cfg(target_os = "macos")]
    Receive(async_channel::Sender<Frame>),
    /// The engine hands each received frame (H.264 or H.265) to us (tap.rs), for our own GPU
    /// decoder.
    #[cfg(windows)]
    ReceiveEncoded(async_channel::Sender<Vec<u8>>),
}

/// How loud the stream plays here, in %. Kept over a replaced link and the next stream.
static VOLUME: Mutex<u32> = Mutex::new(100);

/// Gives a viewer link's received sound its `VOLUME`. At 0 the engine keeps receiving it, so it
/// comes back at once and in sync. The lock is held to the end: a new link and the knob cannot
/// leave an old value.
fn apply_volume(pc: &PeerConnection) {
    let volume = VOLUME.lock().unwrap();
    play_at(pc, *volume);
}

/// How loud the sound that this link receives plays, in % (100: as it comes).
pub fn play_at(pc: &PeerConnection, percent: u32) {
    for receiver in pc.receivers() {
        if let Some(MediaStreamTrack::Audio(track)) = receiver.track() {
            track.set_volume(f64::from(percent) / 100.0);
        }
    }
}

/// A signal a link sends: (to, JSON). The room passes it to the server.
pub type Outbox = mpsc::UnboundedSender<(String, Value)>;

/// What a link tells the room: the other person, the link's number (two viewers may use the
/// same one), and why it closed.
pub enum LinkEvent {
    Connected(String, u64),
    /// No packets get through now; the engine keeps trying.
    Interrupted(String, u64),
    Closed(String, u64, String),
}

/// Things the engine tells a link. Its callbacks run on its own threads, so they only send these.
pub enum Event {
    /// One of our network addresses is known: send it to the other person.
    Candidate { mid: String, index: i32, sdp: String },
    State(PeerConnectionState),
}

/// One peer connection and its task. Dropping it closes the connection.
pub struct Link {
    pub peer: String,
    pub id: u64,
    inbox: mpsc::UnboundedSender<Value>,
    pc: PeerConnection,
    task: tokio::task::JoinHandle<()>,
    /// The engine's counters a second ago (stats).
    last: Option<Totals>,
}

impl Link {
    /// A signal from the other person for this link.
    pub fn deliver(&self, json: Value) {
        self.inbox.send(json).ok();
    }

    /// Stats rows for the last second.
    pub async fn stats(&mut self, role: Role, sound: u32) -> Vec<(&'static str, String)> {
        let Ok(stats) = self.pc.get_stats().await else { return Vec::new() };
        let now = Totals::read(&stats);
        let rows = stats_rows(role, sound, &now, self.last.as_ref());
        self.last = Some(now);
        rows
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
        self.pc.close();
    }
}

/// A new peer connection (STUN only) whose engine callbacks go into the returned channel.
pub fn new_pc(factory: &PeerConnectionFactory, bitrates: Option<BitrateSettings>) -> Result<(PeerConnection, mpsc::UnboundedReceiver<Event>), Error> {
    let mut config = RtcConfiguration::default();
    config.ice_servers = vec![IceServer {
        urls: vec!["stun:stun.l.google.com:19302".to_owned()],
        username: String::new(),
        password: String::new(),
    }];
    config.continual_gathering_policy = ContinualGatheringPolicy::GatherOnce;
    let pc = factory.create_peer_connection(config)?;
    let (tx, events) = mpsc::unbounded_channel();
    let candidates = tx.clone();
    pc.on_ice_candidate(Some(Box::new(move |candidate: IceCandidate| {
        candidates
            .send(Event::Candidate { mid: candidate.sdp_mid(), index: candidate.sdp_mline_index(), sdp: candidate.candidate() })
            .ok();
    })));
    pc.on_connection_state_change(Some(Box::new(move |state| {
        tx.send(Event::State(state)).ok();
    })));
    if let Some(bitrates) = bitrates {
        pc.set_bitrate(bitrates).ok();
    }
    Ok((pc, events))
}

/// Starts the task of a link whose connection is set up. `of`: whose stream a viewer wants, `peer`'s
/// own or one that `peer` passes on.
#[allow(clippy::too_many_arguments)]
fn start_link(
    pc: PeerConnection,
    events: mpsc::UnboundedReceiver<Event>,
    role: Role,
    peer: String,
    id: u64,
    of: String,
    sound: u32,
    outbox: Outbox,
    report: mpsc::UnboundedSender<LinkEvent>,
) -> Link {
    let (inbox, from_peer) = mpsc::unbounded_channel();
    let task = {
        let (pc, peer) = (pc.clone(), peer.clone());
        tokio::spawn(async move {
            let reason = match run_link(&pc, events, from_peer, role, &peer, id, &of, sound, &outbox, &report).await {
                Ok(()) => "the connection failed".to_string(),
                Err(error) => error.to_string(),
            };
            report.send(LinkEvent::Closed(peer, id, reason)).ok();
        })
    };
    Link { peer, id, inbox, pc, task, last: None }
}

/// One link's signalling, then its state. Returns when the connection fails.
#[allow(clippy::too_many_arguments)]
async fn run_link(
    pc: &PeerConnection,
    mut events: mpsc::UnboundedReceiver<Event>,
    mut from_peer: mpsc::UnboundedReceiver<Value>,
    role: Role,
    peer: &str,
    id: u64,
    of: &str,
    sound: u32,
    outbox: &Outbox,
    report: &mpsc::UnboundedSender<LinkEvent>,
) -> Result<(), Error> {
    let send = |mut json: Value| {
        json["link"] = id.into();
        outbox.send((peer.to_string(), json)).ok();
    };
    // The streamer offers its screen, the viewer asks for that offer and answers it.
    match role {
        Role::Host => {
            let offer = pc.create_offer(OfferOptions::default()).await?;
            let sdp = offer.to_string();
            pc.set_local_description(offer).await?;
            send(json!({ "type": "offer", "sdp": sdp }));
        }
        Role::Viewer => send(json!({ "type": "request_offer", "of": of })),
    }

    // Addresses that arrive before the other description cannot be used yet: they wait here.
    let mut waiting: Vec<IceCandidate> = Vec::new();
    let mut remote_set = false;
    let mut connected = false;
    let must_accept = role == Role::Viewer && of != peer;
    let deadline = tokio::time::sleep(if must_accept { ACCEPT_TIMEOUT } else { CONNECT_TIMEOUT });
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline, if !connected => return Err("no direct path found in 15 s (network blocks it)".into()),
            event = events.recv() => match event {
                Some(Event::Candidate { mid, index, sdp }) => {
                    send(json!({ "type": "candidate", "candidate": sdp, "sdpMid": mid, "sdpMLineIndex": index }));
                }
                Some(Event::State(PeerConnectionState::Connected)) => {
                    if !connected {
                        connected = true;
                        // Set again now that the path exists: set before it, the engine ignores
                        // the start value and begins at 2 Mbps, then climbs slowly.
                        pc.set_bitrate(BITRATES).ok();
                    }
                    report.send(LinkEvent::Connected(peer.to_string(), id)).ok();
                }
                Some(Event::State(PeerConnectionState::Disconnected)) => {
                    report.send(LinkEvent::Interrupted(peer.to_string(), id)).ok();
                }
                Some(Event::State(PeerConnectionState::Failed)) | None => return Ok(()),
                Some(_) => {}
            },
            json = from_peer.recv() => {
                let Some(json) = json else { return Ok(()) };
                let text = |key: &str| json[key].as_str().unwrap_or_default().to_string();
                match json["type"].as_str() {
                    Some("candidate") => {
                        let index = json["sdpMLineIndex"].as_i64().unwrap_or(0) as i32;
                        let candidate = IceCandidate::parse(&text("sdpMid"), index, &text("candidate"))
                            .map_err(|e| format!("bad address: {e:?}"))?;
                        if remote_set {
                            pc.add_ice_candidate(candidate).await?;
                        } else {
                            waiting.push(candidate);
                        }
                    }
                    Some("offer") if role == Role::Viewer && !remote_set => {
                        if must_accept {
                            deadline.as_mut().reset(tokio::time::Instant::now() + CONNECT_TIMEOUT);
                        }
                        let offer = SessionDescription::parse(&text("sdp"), SdpType::Offer)
                            .map_err(|e| format!("bad offer: {e:?}"))?;
                        pc.set_remote_description(offer).await?;
                        apply_volume(pc); // before the first sound
                        let answer = pc.create_answer(AnswerOptions::default()).await?;
                        // Our own copy needs stereo=1 too: the engine's Opus decoder reads it
                        // from here and decodes mono without it. The streamer sets the bitrate.
                        let sdp = hifi_opus(&answer.to_string(), Sound::Best.max_bitrate());
                        let answer = SessionDescription::parse(&sdp, SdpType::Answer)
                            .map_err(|e| format!("bad answer: {e:?}"))?;
                        pc.set_local_description(answer).await?;
                        send(json!({ "type": "answer", "sdp": sdp }));
                        remote_set = true;
                    }
                    Some("answer") if role == Role::Host && !remote_set => {
                        // The viewer's answer says how we send sound: ask for the Sound setting.
                        let answer = SessionDescription::parse(&hifi_opus(&text("sdp"), sound), SdpType::Answer)
                            .map_err(|e| format!("bad answer: {e:?}"))?;
                        pc.set_remote_description(answer).await?;
                        remote_set = true;
                    }
                    _ => {}
                }
                if remote_set {
                    for candidate in waiting.drain(..) {
                        pc.add_ice_candidate(candidate).await?;
                    }
                }
            }
        }
    }
}

/// One viewer's video source. Each link has its own: a source keeps only its link's last
/// rate request.
struct ViewerSource {
    peer: String,
    source: NativeVideoSource,
    /// The link's last bitrate target (none yet: not counted).
    target: Option<i32>,
    /// None: the link is not up yet, and a frame for it would be lost (the first is a big
    /// keyframe). Some(false) while no packets get through: its target falls to the floor and
    /// would take the other viewers' quality with it.
    connected: Option<bool>,
    /// It has asked for its first keyframe.
    asked: bool,
    /// The lowest target of the people this viewer passes the stream on to, in bit/s (0: none).
    limit: Arc<AtomicU32>,
    /// Brings `limit`. Closed when dropped.
    _limits: DataChannel,
}

impl ViewerSource {
    /// What this viewer can take, with those behind it.
    fn wants(&self) -> Option<i32> {
        let limit = Some(self.limit.load(Relaxed) as i32).filter(|l| *l > 0);
        [self.target, limit].into_iter().flatten().min()
    }
}

/// A limit from a viewer's app, in bit/s. Not under half of what the engine itself goes down to:
/// one wrong number must not end the picture for everyone.
fn read_limit(data: &[u8]) -> Option<u32> {
    let limit: u32 = std::str::from_utf8(data).ok()?.parse().ok()?;
    Some(if limit == 0 { 0 } else { limit.clamp(MIN_BITRATE as u32 / 2, MAX_BITRATE as u32) })
}

/// The codec in a streamer's offer. None: an older app, which would not hear the limit, so its
/// stream is not passed on (Forward).
pub fn offered_codec(sdp: &str) -> Option<Codec> {
    let hears_limits = sdp.contains("m=application ");
    let codec = if sdp.contains(" H265/90000") { Codec::H265 } else { Codec::H264 };
    (hears_limits && (codec == Codec::H265 || sdp.contains(" H264/90000"))).then_some(codec)
}

/// The people we send to: one link and one video source each, and one sound track for all.
/// Where the video comes from is not its business, so it sets nothing in the capture.
pub struct Viewers {
    factory: PeerConnectionFactory,
    codec: Codec,
    /// Sound picker setting (Sound::max_bitrate), applied to each viewer's answer.
    pub sound: u32,
    sources: Arc<Mutex<Vec<ViewerSource>>>,
    /// One sound track, added to every link.
    sound_track: RtcAudioTrack,
    pub links: HashMap<String, Link>,
}

impl Viewers {
    /// No viewers yet. The sound for all of them goes into the returned source.
    fn new(factory: &PeerConnectionFactory, codec: Codec, sound: u32) -> (Viewers, NativeAudioSource) {
        use libwebrtc::audio_source::AudioSourceOptions;
        // Voice-call processing off: it cuts and pumps music.
        let options = AudioSourceOptions { echo_cancellation: false, noise_suppression: false, auto_gain_control: false };
        let source = NativeAudioSource::new(options, capture::AUDIO_RATE, capture::AUDIO_CHANNELS, 0);
        let sound_track = factory.create_audio_track("sound", source.clone());
        let (factory, sources) = (factory.clone(), Arc::default());
        (Viewers { factory, codec, sound, sources, sound_track, links: HashMap::new() }, source)
    }

    /// A viewer asked for an offer: a new link for it (in place of its old one).
    pub fn add(
        &mut self,
        peer: String,
        id: u64,
        outbox: Outbox,
        report: mpsc::UnboundedSender<LinkEvent>,
    ) -> Result<(), Error> {
        self.remove(&peer);
        let (pc, events) = new_pc(&self.factory, Some(BITRATES))?;
        let source = add_screen_track(&self.factory, &pc, self.codec)?;
        add_sound_track(&self.factory, &pc, &self.sound_track)?;
        // Between the two computers, not through our server: it changes often, and it must work
        // while the server is away.
        let limits = pc.create_data_channel("limit", DataChannelInit::default())?;
        let limit = Arc::new(AtomicU32::new(0));
        let heard = limit.clone();
        limits.on_message(Some(Box::new(move |message| {
            if let Some(limit) = read_limit(message.data) {
                heard.store(limit, Relaxed);
            }
        })));
        let viewer = ViewerSource { peer: peer.clone(), source, target: None, connected: None, asked: false, limit, _limits: limits };
        self.sources.lock().unwrap().push(viewer);
        let link = start_link(pc, events, Role::Host, peer.clone(), id, String::new(), self.sound, outbox, report);
        self.links.insert(peer, link);
        Ok(())
    }

    /// Closes a viewer's link. The bitrate follows the others' targets from the next frame.
    pub fn remove(&mut self, peer: &str) {
        self.links.remove(peer);
        let gone: Vec<_> = self.sources.lock().unwrap().extract_if(.., |s| s.peer == peer).collect();
        drop(gone); // not under the lock: it waits for the engine's threads, which may wait for the lock
    }

    /// The lowest target of the connected viewers.
    pub fn lowest(&self) -> Option<i32> {
        lowest(&self.sources.lock().unwrap())
    }

    pub fn set_connected(&self, peer: &str, connected: bool) {
        if let Some(s) = self.sources.lock().unwrap().iter_mut().find(|s| s.peer == peer) {
            s.connected = Some(connected);
        }
    }
}

fn lowest(sources: &[ViewerSource]) -> Option<i32> {
    sources.iter().filter(|s| s.connected == Some(true)).filter_map(ViewerSource::wants).min()
}

/// What the viewers want now.
struct Wants {
    /// Every source to send to: its link is up.
    outs: Vec<NativeVideoSource>,
    /// The lowest bitrate target of those connected.
    lowest: Option<i32>,
    /// One asked for a keyframe; one did for the first time. The engine loses the first frame of
    /// each link (it only starts its sender), so every new viewer asks.
    keyframe: bool,
    new_viewer: bool,
}

/// A short lock: a new viewer waits on it.
fn take_requests(sources: &Mutex<Vec<ViewerSource>>) -> Wants {
    let mut sources = sources.lock().unwrap();
    let (mut keyframe, mut new_viewer) = (false, false);
    for s in sources.iter_mut() {
        if let Some(rate) = s.source.take_rate_control_request() {
            // 0: that link paused; its last real target stays.
            let rate = rate.target_bitrate_bps.min(i32::MAX as u64) as i32;
            if rate > 0 {
                s.target = Some(rate);
            }
        }
        if s.source.take_keyframe_request() {
            keyframe = true;
            new_viewer |= !std::mem::replace(&mut s.asked, true);
        }
    }
    let outs = sources.iter().filter(|s| s.connected.is_some()).map(|s| s.source.clone()).collect();
    Wants { outs, lowest: lowest(&sources), keyframe, new_viewer }
}

/// Hands one encoded frame to every viewer's source; the engine packs and sends it.
fn send_frame(outs: &[NativeVideoSource], codec: Codec, payload: &[u8], size: VideoResolution, is_key: bool, timestamp_us: i64) {
    use libwebrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
    let frame = EncodedVideoFrame {
        codec: match codec {
            Codec::H264 => EncodedVideoCodec::H264,
            Codec::H265 => EncodedVideoCodec::H265,
        },
        payload,
        timestamp_us,
        frame_type: if is_key { EncodedFrameType::Key } else { EncodedFrameType::Delta },
        resolution: size,
        frame_metadata: None,
    };
    for out in outs {
        out.capture_encoded_frame(&frame);
    }
}

/// The streamer's side: one encoder and the captured sound, for all viewers. Dropping it stops
/// all of it.
pub struct Stream {
    pub viewers: Viewers,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Stream {
    /// Starts the encoder on `frames` and the sound track. No viewers yet.
    pub fn new(
        factory: &PeerConnectionFactory,
        frames: async_channel::Receiver<Frame>,
        codec: Codec,
        sound: Sound,
        events: async_channel::Sender<RoomEvent>,
    ) -> Stream {
        let (viewers, source) = Viewers::new(factory, codec, sound.max_bitrate());
        let (sink, samples) = async_channel::bounded(50);
        capture::set_audio_sink(Some(sink));
        let tasks = [
            tokio::spawn(send_sound(source, samples)),
            tokio::spawn(send_encoded(viewers.sources.clone(), frames, codec, events)),
        ];
        Stream { viewers, tasks }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        // The encoder task may still be in its last pass: it must find nobody.
        let _gone = std::mem::take(&mut *self.viewers.sources.lock().unwrap());
        capture::set_audio_sink(None);
        capture::seen_by_viewers(false);
    }
}

/// The viewer's side: one link to the streamer.
pub struct Watch {
    pub link: Link,
    factory: PeerConnectionFactory,
    /// The streamer's channel for our limit, once the link is up.
    limits: Arc<Mutex<Option<DataChannel>>>,
    /// The limit the streamer knows on this link (0: none).
    limit: i32,
}

impl Watch {
    /// Asks `peer` for an offer on link `id`; the video goes to `video`, the sound to the
    /// speakers. `of`: the streamer (`peer`, or the one whose stream `peer` passes on).
    pub fn new(
        factory: &PeerConnectionFactory,
        peer: String,
        id: u64,
        of: String,
        video: Video,
        outbox: Outbox,
        report: mpsc::UnboundedSender<LinkEvent>,
    ) -> Result<Watch, Error> {
        let (pc, events) = new_pc(factory, Some(BITRATES))?;
        // The engine plays received sound on the speakers (its own jitter buffer and sync with
        // the video). Released in Drop.
        factory.acquire_platform_adm();
        devices::pick(factory, false);
        factory.set_adm_playout_enabled(true);
        match video {
            #[cfg(windows)]
            Video::ReceiveEncoded(out) => crate::tap::set_sink(Some(out)),
            #[cfg(target_os = "macos")]
            Video::Receive(out) => {
                // The engine calls this on its own thread, outside tokio: give it our runtime.
                let runtime = tokio::runtime::Handle::current();
                pc.on_track(Some(Box::new(move |event: libwebrtc::peer_connection::TrackEvent| {
                    if let MediaStreamTrack::Video(track) = event.track {
                        runtime.spawn(receive_video(NativeVideoStream::new(track), out.clone()));
                    }
                })));
            }
        }
        let limits = Arc::new(Mutex::new(None));
        let arrived = limits.clone();
        pc.on_data_channel(Some(Box::new(move |channel| *arrived.lock().unwrap() = Some(channel))));
        let link = start_link(pc, events, Role::Viewer, peer, id, of, 0, outbox, report);
        Ok(Watch { link, factory: factory.clone(), limits, limit: 0 })
    }

    /// Tells the streamer the lowest target of the people behind us (0: none), when it changed.
    pub fn send_limit(&mut self, limit: i32) {
        if limit == self.limit {
            return;
        }
        // Not under the lock: sending waits for the engine's thread, which may wait for the lock.
        let channel = self.limits.lock().unwrap().clone();
        if let Some(channel) = channel
            && channel.send(limit.to_string().as_bytes(), false).is_ok()
        {
            self.limit = limit;
        }
    }

    /// The received sound, once the streamer's offer is in.
    fn sound_track(&self) -> Option<RtcAudioTrack> {
        self.link.pc.receivers().iter().find_map(|r| match r.track() {
            Some(MediaStreamTrack::Audio(track)) => Some(track),
            _ => None,
        })
    }
}

/// Somebody who wants to watch through us, and waits for our answer.
struct Asking {
    peer: String,
    link: u64,
    since: Instant,
}

/// Passes the stream we watch on to viewers of our own: the video as it came, the sound encoded
/// again (the engine takes no ready-made sound). It outlives a replaced link to the streamer.
/// Dropping it says `stop` to everyone who watches or waits.
pub struct Forward {
    pub viewers: Viewers,
    asking: Vec<Asking>,
    /// The viewers' sound, and the task that fills it from our link.
    sound: NativeAudioSource,
    sound_task: Option<tokio::task::JoinHandle<()>>,
    outbox: Outbox,
    report: mpsc::UnboundedSender<LinkEvent>,
}

impl Forward {
    pub fn new(factory: &PeerConnectionFactory, codec: Codec, outbox: Outbox, report: mpsc::UnboundedSender<LinkEvent>) -> Forward {
        let (viewers, sound) = Viewers::new(factory, codec, Sound::Best.max_bitrate());
        crate::tap::set_pass_on(Some(pass_on(viewers.sources.clone(), codec)));
        Forward { viewers, asking: Vec::new(), sound, sound_task: None, outbox, report }
    }

    /// Takes the sound from this link from now on.
    pub fn listen(&mut self, watch: &Watch) {
        let Some(track) = watch.sound_track() else { return };
        let sound = self.sound.clone();
        let task = tokio::spawn(async move {
            // Pieces of 10 ms, the size the engine takes.
            let mut pieces = NativeAudioStream::new(track, capture::AUDIO_RATE as i32, capture::AUDIO_CHANNELS as i32);
            while let Some(piece) = pieces.next().await {
                sound.capture_frame(&piece).await.ok();
            }
        });
        if let Some(old) = self.sound_task.replace(task) {
            old.abort();
        }
    }

    /// Somebody wants to watch through us: nothing goes to them before `accept`.
    pub fn ask(&mut self, peer: String, link: u64) {
        self.viewers.remove(&peer);
        self.asking.retain(|a| a.peer != peer);
        self.asking.push(Asking { peer, link, since: Instant::now() });
    }

    pub fn accept(&mut self, peer: &str) {
        let Some(at) = self.asking.iter().position(|a| a.peer == peer) else { return };
        let Asking { peer, link, .. } = self.asking.remove(at);
        if let Err(error) = self.viewers.add(peer.clone(), link, self.outbox.clone(), self.report.clone()) {
            eprintln!("a viewer could not connect: {error}");
            say_stop(&self.outbox, peer, link);
        }
    }

    /// Our "No" or "Stop".
    pub fn refuse(&mut self, peer: &str) {
        if let Some(link) = self.link_of(peer) {
            say_stop(&self.outbox, peer.to_string(), link);
        }
        self.gone(peer);
    }

    /// They left, or do not want it any more.
    pub fn gone(&mut self, peer: &str) {
        self.asking.retain(|a| a.peer != peer);
        self.viewers.remove(peer);
    }

    /// The number of the link this person has, or asked for.
    pub fn link_of(&self, peer: &str) -> Option<u64> {
        let asked = self.asking.iter().find(|a| a.peer == peer).map(|a| a.link);
        asked.or_else(|| self.viewers.links.get(peer).map(|l| l.id))
    }

    /// Who waits for our answer. The other side gave up on those older than ACCEPT_TIMEOUT.
    pub fn asking(&mut self) -> Vec<String> {
        self.asking.retain(|a| a.since.elapsed() < ACCEPT_TIMEOUT);
        self.asking.iter().map(|a| a.peer.clone()).collect()
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        crate::tap::set_pass_on(None);
        if let Some(task) = &self.sound_task {
            task.abort();
        }
        let waiting = self.asking.iter().map(|a| (&a.peer, a.link));
        for (peer, link) in waiting.chain(self.viewers.links.iter().map(|(peer, l)| (peer, l.id))) {
            say_stop(&self.outbox, peer.clone(), link);
        }
    }
}

pub fn say_stop(outbox: &Outbox, to: String, link: u64) {
    outbox.send((to, json!({ "type": "stop", "link": link }))).ok();
}

/// Hands each received frame to the viewers behind us (tap.rs calls it on the engine's thread).
fn pass_on(sources: Arc<Mutex<Vec<ViewerSource>>>, codec: Codec) -> crate::tap::PassOn {
    let mut hear_requests = Instant::now();
    Box::new(move |payload, (width, height), is_key, render_time_ms| {
        let wants = take_requests(&sources);
        send_frame(&wants.outs, codec, payload, VideoResolution { width, height }, is_key, render_time_ms * 1000);
        let ask = !is_key && wants.keyframe && Instant::now() >= hear_requests;
        if is_key || ask {
            hear_requests = Instant::now() + crate::own_encoder::KEYFRAME_TRAVEL;
        }
        ask
    })
}

/// The stream's knob, in %: for the running watch, if any, and every later one.
pub fn set_volume(percent: u32, watch: Option<&Watch>) {
    *VOLUME.lock().unwrap() = percent;
    if let Some(watch) = watch {
        apply_volume(&watch.link.pc);
    }
}

impl Watch {
    /// Plays on the speakers that we or the system chose now (devices.rs).
    pub fn reopen_speakers(&self) {
        let factory = self.factory.clone();
        // It takes a while. If the watch ends meanwhile, it is released: nothing opens.
        tokio::task::spawn_blocking(move || {
            let _one = crate::voice::DEVICES.lock().unwrap();
            factory.set_adm_playout_enabled(false);
            devices::pick(&factory, false);
            factory.set_adm_playout_enabled(true);
        });
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        crate::tap::set_sink(None);
        self.factory.set_adm_playout_enabled(false);
        self.factory.release_platform_adm();
    }
}

/// A viewer link's screen track, fed with encoded frames through its own source.
fn add_screen_track(factory: &PeerConnectionFactory, pc: &PeerConnection, codec: Codec) -> Result<NativeVideoSource, Error> {
    let source = NativeVideoSource::new_encoded(VideoResolution { width: 0, height: 0 }); // each frame brings its own
    let track = factory.create_video_track("screen", source.clone());
    let transceiver = pc.add_transceiver(
        MediaStreamTrack::Video(track),
        RtpTransceiverInit {
            direction: RtpTransceiverDirection::SendOnly,
            stream_ids: vec!["screen".to_owned()],
            send_encodings: Vec::new(),
        },
    )?;
    // Only the codec our encoder makes. H.264: the "constrained high" version (profile 640c)
    // with packetization mode 1 first, the one the Mac's video chip makes.
    let mime = match codec {
        Codec::H264 => "video/H264",
        Codec::H265 => "video/H265",
    };
    let mut codecs = factory.get_rtp_sender_capabilities(MediaType::Video).codecs;
    codecs.retain(|c| c.mime_type.eq_ignore_ascii_case(mime));
    codecs.sort_by_key(|c| {
        let fmtp = c.sdp_fmtp_line.as_deref().unwrap_or_default();
        (!fmtp.contains("profile-level-id=640c"), !fmtp.contains("packetization-mode=1"))
    });
    if codecs.is_empty() {
        return Err(format!("this WebRTC engine cannot send {codec}").into());
    }
    transceiver.set_codec_preferences(codecs)?;
    let sender = transceiver.sender();
    sender.set_video_encoder_backend(VideoEncoderBackend::PreEncoded);
    // Allow up to MAX_BITRATE and 60 fps. The engine still lowers both when the network
    // cannot carry them.
    let mut parameters = sender.parameters();
    for encoding in &mut parameters.encodings {
        encoding.max_bitrate = Some(MAX_BITRATE);
        encoding.max_framerate = Some(capture::MAX_FPS as f64);
    }
    sender.set_parameters(parameters)?;
    Ok(source)
}

/// The one sound track on a viewer's link, in the same stream as the screen
/// ("screen"), so the viewer's engine plays them in sync.
fn add_sound_track(factory: &PeerConnectionFactory, pc: &PeerConnection, track: &RtcAudioTrack) -> Result<(), Error> {
    let transceiver = pc.add_transceiver(
        MediaStreamTrack::Audio(track.clone()),
        RtpTransceiverInit {
            direction: RtpTransceiverDirection::SendOnly,
            stream_ids: vec!["screen".to_owned()],
            send_encodings: Vec::new(),
        },
    )?;
    prefer_red(factory, &transceiver)
}

/// RED first: each packet also carries the previous piece of sound, so one lost packet
/// costs nothing (no gap, no made-up sound). Twice the data.
pub fn prefer_red(factory: &PeerConnectionFactory, transceiver: &RtpTransceiver) -> Result<(), Error> {
    let mut codecs = factory.get_rtp_sender_capabilities(MediaType::Audio).codecs;
    codecs.retain(|codec| ["audio/red", "audio/opus"].iter().any(|m| codec.mime_type.eq_ignore_ascii_case(m)));
    codecs.sort_by_key(|codec| !codec.mime_type.eq_ignore_ascii_case("audio/red"));
    transceiver.set_codec_preferences(codecs)?;
    Ok(())
}

/// Opus for system sound: stereo, up to `max_bitrate` (Sound picker), loss repair (FEC).
/// Variable bitrate: Opus spends more bits on hard parts (drums, cymbals) and fewer on quiet
/// ones, so hard parts sound better than at a constant rate. The engine's defaults are for
/// voice: mono, about 32 kbps. Applied to the viewer's answer on both sides: the host sends
/// by it, and the viewer's decoder is stereo only with it.
/// The rate must be set here: a cap on the sender instead stopped the RED copy.
fn hifi_opus(sdp: &str, max_bitrate: u32) -> String {
    opus(sdp, &format!("minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate={max_bitrate}"))
}

/// The description with these settings for Opus.
pub fn opus(sdp: &str, params: &str) -> String {
    let opus = sdp.lines().find_map(|line| {
        let (pt, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
        codec.to_ascii_lowercase().starts_with("opus/").then(|| format!("a=fmtp:{pt} "))
    });
    let Some(fmtp) = opus else { return sdp.to_string() };
    sdp.split("\r\n")
        .map(|line| if line.starts_with(&fmtp) { format!("{fmtp}{params}") } else { line.to_string() })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Hands the captured sound to the engine in 10 ms pieces (the size it takes).
async fn send_sound(
    source: libwebrtc::audio_source::native::NativeAudioSource,
    samples: async_channel::Receiver<Vec<i16>>,
) {
    use libwebrtc::audio_frame::AudioFrame;
    let per_channel = capture::AUDIO_RATE / 100;
    let piece = (per_channel * capture::AUDIO_CHANNELS) as usize;
    let mut pending: Vec<i16> = Vec::new();
    while let Ok(more) = samples.recv().await {
        pending.extend_from_slice(&more);
        let whole = pending.len() / piece * piece;
        for chunk in pending[..whole].chunks(piece) {
            let frame = AudioFrame {
                data: chunk.into(),
                sample_rate: capture::AUDIO_RATE,
                num_channels: capture::AUDIO_CHANNELS,
                samples_per_channel: per_channel,
            };
            source.capture_frame(&frame).await.ok();
            crate::voice::shared(chunk);
        }
        pending.drain(..whole);
    }
}

/// Streamer, our own encoder: encodes each frame once (own_encoder.rs) and hands the bytes to
/// every viewer's source; the engine packs and sends them. Bitrate: the lowest viewer target.
/// A keyframe when any viewer asks. With no viewers it takes frames and encodes nothing.
async fn send_encoded(
    sources: Arc<Mutex<Vec<ViewerSource>>>,
    frames: async_channel::Receiver<Frame>,
    codec: Codec,
    events: async_channel::Sender<RoomEvent>,
) {
    // An encoder that cannot start or keeps failing ends the stream: the reason stays on screen.
    let fail = |e: String| {
        eprintln!("{e}");
        events.try_send(RoomEvent::StreamStopped(e)).ok();
    };
    let (mut width, mut height, mut fps) = (capture::width(), capture::height(), capture::fps());
    // The bitrate the encoder runs at (the lowest viewer target), kept for a new encoder.
    let mut target = START_BITRATE as i32;
    let mut encoder = match crate::own_encoder::Encoder::new(width, height, target, codec) {
        Ok(encoder) => encoder,
        Err(e) => return fail(e),
    };
    // The last time a failed encoder was replaced: twice within 5 s ends the video.
    let mut replaced_at: Option<Instant> = None;
    let started = Instant::now();
    let mut last: Option<Frame> = None;
    // Still screen: after STILL_REFRESH without change, one near-lossless keyframe makes the
    // picture a near-exact copy of the screen (repeats of an unchanged picture add no detail).
    const STILL_REFRESH: Duration = Duration::from_millis(500);
    /// After that the unchanged picture goes out only this often: enough to carry requests.
    const STILL_REPEAT: Duration = Duration::from_millis(100);
    let mut still_since: Option<Instant> = None;
    let (mut tried, mut refreshed) = (false, false); // the sharp frame: made, and sent
    // At most `fps` frames a second (Windows may hand over pictures at the screen's rate).
    let mut next = Instant::now();
    loop {
        // Before the wait for a picture: the Mac hands over none while nobody sees it. One
        // statement, so under the lock: a stream that ends now has the last word (Drop).
        capture::seen_by_viewers(!sources.lock().unwrap().is_empty());
        let wanted_fps = capture::fps();
        let frame_time = Duration::from_micros(1_000_000 / wanted_fps as u64);
        let tick = if tried { STILL_REPEAT } else { frame_time };
        let (mut frame, repeat) = match tokio::time::timeout(tick, frames.recv()).await {
            Ok(Ok(frame)) => (frame, false),
            Ok(Err(_)) => break, // capture stopped
            Err(_) => match &last {
                Some(frame) => (Frame { captured_at: Instant::now(), ..frame.clone() }, true),
                None => continue,
            },
        };
        if !repeat && let Some(wait) = next.checked_duration_since(Instant::now()) {
            // Too soon: wait out the gap, then take the newest picture (never drop the newest).
            tokio::time::sleep(wait).await;
            while let Ok(newer) = frames.try_recv() {
                frame = newer;
            }
        }
        // A little early is fine: capture timing wobbles around the screen's rate.
        next = Instant::now() + frame_time.mul_f32(0.9);
        last = Some(frame.clone());
        if !repeat {
            (still_since, tried, refreshed) = (None, false, false);
        }

        let Wants { outs, lowest, keyframe, new_viewer } = take_requests(&sources);
        if outs.is_empty() {
            continue; // nobody watches
        }
        // The engine's last target: a new encoder starts with it.
        if let Some(lowest) = lowest
            && lowest != target
        {
            target = lowest;
            encoder.set_bitrate(target);
        }
        let behind = encoder.behind();
        let keyframe = encoder.keyframe_due(keyframe, new_viewer);
        if behind {
            continue; // the newest picture waits in `last`
        }
        let mut lossless = false;
        if repeat {
            let since = *still_since.get_or_insert_with(Instant::now);
            if !refreshed && since.elapsed() >= STILL_REFRESH {
                lossless = true;
            }
        }
        // The size or rate changed (Quality, FPS or Source picker), or the encoder failed (Windows: a lost
        // GPU): a new encoder, which starts with a keyframe.
        let size = (frame.pixels.width() as u32, frame.pixels.height() as u32);
        if encoder.failed() {
            if replaced_at.is_some_and(|at| at.elapsed() < Duration::from_secs(5)) {
                return fail("the encoder keeps failing".into());
            }
            replaced_at = Some(Instant::now());
        }
        if (size, wanted_fps) != ((width, height), fps) || encoder.failed() {
            // Old sessions go first: a GPU runs only a few at once (Intel: 0x8000FFFF).
            drop(encoder);
            // After a graphics driver restart this waits for the driver (Windows).
            match tokio::task::block_in_place(|| crate::own_encoder::Encoder::new(size.0, size.1, target, codec)) {
                Ok(new) => (encoder, (width, height), fps) = (new, size, wanted_fps),
                Err(e) => return fail(e),
            }
        }
        // The encoder may wait for the GPU: let the runtime move the sound task elsewhere.
        let encoded = tokio::task::block_in_place(|| {
            // No still frame (too big, or no still encoder): a normal one, so a keyframe the
            // viewer asked for in this pass still goes out.
            let still = if lossless { encoder.encode_still_keyframe(&frame) } else { None };
            if lossless {
                // Not sent (the network is busy): again after STILL_REFRESH.
                (still_since, tried, refreshed) = (Some(Instant::now()), true, still.is_some());
            }
            still.or_else(|| encoder.encode(&frame, keyframe))
        });
        let Some((payload, is_key)) = encoded else { continue };
        let timestamp_us = frame.captured_at.duration_since(started).as_micros() as i64;
        send_frame(&outs, codec, &payload, VideoResolution { width, height }, is_key, timestamp_us);
    }
}

#[cfg(target_os = "macos")]
/// Viewer: takes each decoded frame from the engine and passes it to the view.
/// VideoToolbox decodes into a GPU pixel buffer, which gpui draws directly.
async fn receive_video(mut stream: NativeVideoStream, out: async_channel::Sender<Frame>) {
    let mut warned = false;
    loop {
        // Also ends when the view is gone: after Stop no more frames come to show it.
        let frame = tokio::select! {
            frame = stream.next() => frame,
            _ = out.closed() => None,
        };
        let Some(frame) = frame else { break };
        // The engine's Objective-C call leaves a temporary reference to the picture, freed only
        // when an "autorelease pool" ends. This thread has none of its own: without this pool
        // every picture stayed in memory until the link closed (87 GB in 10 minutes, and the
        // app's own memory number did not show it).
        let pixels = objc2::rc::autoreleasepool(|_| {
            let pointer = frame.buffer.as_native()?.get_cv_pixel_buffer();
            // SAFETY: the engine's frame keeps the buffer alive while we add our own reference.
            unsafe { apple_cf::cv::CVPixelBuffer::from_raw_borrowed(pointer) }
        });
        let Some(pixels) = pixels else {
            if !warned {
                eprintln!("[video] decoded frame is not a GPU pixel buffer ({:?}); skipped", frame.buffer.buffer_type());
                warned = true;
            }
            continue;
        };
        if out.force_send(Frame { pixels, captured_at: Instant::now() }).is_err() {
            break;
        }
    }
}

/// The engine's counters at one moment. Most of them only ever go up (totals since the start),
/// so the panel shows the change over the last second, not the average since the start.
#[derive(Default)]
struct Totals {
    at: Option<Instant>,
    // Sending (host).
    sent_size: (u32, u32),
    frames_encoded: u64,
    /// Our own encoder (the engine only passes its bytes on): frames, and seconds spent.
    own_encoded: u64,
    encode_time: f64,
    bytes_sent: u64,
    resent_packets: u64,
    keyframes_asked: u64,
    target_bitrate: f64,
    limited_by: &'static str,
    // Receiving (viewer).
    receiving: bool,
    received_size: (u32, u32),
    frames_received: u64,
    bytes_received: u64,
    jitter_delay: f64,
    jitter_frames: u64,
    packets_lost: i64,
    nacks: u64,
    frames_dropped: u64,
    decoder: String,
    // Path.
    round_trip_ms: f64,
    /// The network path in use, for example "host 192.168.1.101 -> host 192.168.1.105".
    /// "host" is a direct local address. "srflx" goes out through the router and back.
    path: String,
    send_estimate: f64,
    /// Codec in use, for example "H265".
    codec: String,
    // Sound.
    audio_bytes_sent: u64,
    audio_bytes_received: u64,
    /// For example "opus 2 ch".
    audio_codec: String,
    /// Samples the engine made up to cover late or lost sound, and all samples played.
    concealed_samples: u64,
    total_samples: u64,
}

impl Totals {
    fn read(stats: &[RtcStats]) -> Totals {
        let mut t = Totals { at: Some(Instant::now()), ..Default::default() };
        let mut candidates = std::collections::HashMap::new();
        let mut pair_ids = None;
        let mut codec_names = std::collections::HashMap::new();
        let mut codec_id = String::new();
        let mut audio_codec_id = String::new();
        for stat in stats {
            match stat {
                RtcStats::Codec(c) => {
                    let name = match c.codec.mime_type.split_once('/') {
                        Some(("audio", "red")) => format!("opus + RED {} ch", c.codec.channels),
                        Some(("audio", name)) => format!("{} {} ch", name.to_lowercase(), c.codec.channels),
                        Some((_, name)) => name.to_string(),
                        None => c.codec.mime_type.clone(),
                    };
                    codec_names.insert(c.rtc.id.clone(), name);
                }
                RtcStats::OutboundRtp(o) if o.stream.kind == "audio" => audio_codec_id = o.stream.codec_id.clone(),
                RtcStats::InboundRtp(i) if i.stream.kind == "audio" => audio_codec_id = i.stream.codec_id.clone(),
                RtcStats::OutboundRtp(o) => codec_id = o.stream.codec_id.clone(),
                RtcStats::InboundRtp(i) if i.received.packets_received > 0 => codec_id = i.stream.codec_id.clone(),
                RtcStats::LocalCandidate(c) => {
                    candidates.insert(c.rtc.id.clone(), c.local_candidate.clone());
                }
                RtcStats::RemoteCandidate(c) => {
                    candidates.insert(c.rtc.id.clone(), c.remote_candidate.clone());
                }
                RtcStats::CandidatePair(p) if p.candidate_pair.nominated => {
                    pair_ids = Some((p.candidate_pair.local_candidate_id.clone(), p.candidate_pair.remote_candidate_id.clone()));
                }
                _ => {}
            }
        }
        let (encoded, encode_us) = metrics::own_encode();
        t.own_encoded = encoded;
        t.encode_time = encode_us as f64 / 1e6;
        t.codec = codec_names.get(&codec_id).cloned().unwrap_or_default();
        t.audio_codec = codec_names.get(&audio_codec_id).cloned().unwrap_or_default();
        if let Some((local, remote)) = pair_ids {
            let describe = |id: &String| {
                candidates.get(id).map(|c| {
                    let kind = match c.candidate_type {
                        Some(IceCandidateType::Host) => "host",
                        Some(IceCandidateType::Srflx) => "srflx",
                        Some(IceCandidateType::Prflx) => "prflx",
                        Some(IceCandidateType::Relay) => "relay",
                        None => "?",
                    };
                    format!("{kind} {}:{} {}", c.address, c.port, c.protocol)
                })
                .unwrap_or_else(|| "?".into())
            };
            t.path = format!("{} -> {}", describe(&local), describe(&remote));
        }
        for stat in stats {
            match stat {
                RtcStats::OutboundRtp(s) if s.stream.kind == "audio" => t.audio_bytes_sent += s.sent.bytes_sent,
                RtcStats::InboundRtp(s) if s.stream.kind == "audio" => {
                    t.audio_bytes_received += s.inbound.bytes_received;
                    t.concealed_samples += s.inbound.concealed_samples;
                    t.total_samples += s.inbound.total_samples_received;
                }
                RtcStats::OutboundRtp(s) => {
                    let o = &s.outbound;
                    t.sent_size = (o.frame_width, o.frame_height);
                    t.frames_encoded += u64::from(o.frames_encoded);
                    t.bytes_sent += s.sent.bytes_sent;
                    t.resent_packets += o.retransmitted_packets_sent;
                    t.keyframes_asked += u64::from(o.pli_count + o.fir_count);
                    t.target_bitrate += o.target_bitrate;
                    t.limited_by = match o.quality_limitation_reason {
                        QualityLimitationReason::None => "none",
                        QualityLimitationReason::Cpu => "cpu",
                        QualityLimitationReason::Bandwidth => "bandwidth",
                        QualityLimitationReason::Other => "other",
                    };
                }
                RtcStats::InboundRtp(s) if s.received.packets_received > 0 => {
                    let i = &s.inbound;
                    t.receiving = true;
                    t.received_size = (i.frame_width, i.frame_height);
                    t.frames_received += i.frames_received;
                    t.bytes_received += i.bytes_received;
                    t.jitter_delay += i.jitter_buffer_delay;
                    t.jitter_frames += i.jitter_buffer_emitted_count;
                    t.packets_lost += s.received.packets_lost;
                    t.nacks += u64::from(i.nack_count);
                    t.frames_dropped += u64::from(i.frames_dropped);
                    t.decoder = i.decoder_implementation.clone();
                }
                RtcStats::CandidatePair(s) if s.candidate_pair.nominated => {
                    t.round_trip_ms = s.candidate_pair.current_round_trip_time * 1000.0;
                    t.send_estimate = s.candidate_pair.available_outgoing_bitrate;
                }
                _ => {}
            }
        }
        t
    }
}

/// Rows for this machine's role, for the last second (`last` is the reading a second ago).
fn stats_rows(role: Role, sound: u32, now: &Totals, last: Option<&Totals>) -> Vec<(&'static str, String)> {
    let empty = Totals::default();
    let last = last.unwrap_or(&empty);
    let seconds = match (now.at, last.at) {
        (Some(now), Some(then)) => now.duration_since(then).as_secs_f64().max(0.001),
        _ => 1.0,
    };
    let per_second = |now: u64, then: u64| now.saturating_sub(then) as f64 / seconds;
    let mbps = |now: u64, then: u64| per_second(now, then) * 8.0 / 1e6;
    let mut rows = Vec::new();

    if role == Role::Host && now.frames_encoded > 0 {
        let frames = now.own_encoded.saturating_sub(last.own_encoded);
        rows.push(("sent", format!("{}x{}", now.sent_size.0, now.sent_size.1)));
        rows.push(("sent fps", format!("{:.0}", per_second(now.frames_encoded, last.frames_encoded))));
        rows.push(("sent bitrate", format!("{:.1} Mbps", mbps(now.bytes_sent, last.bytes_sent))));
        rows.push(("engine allows", format!("{:.1} Mbps", now.target_bitrate / 1e6)));
        // The engine's estimate of what the network carries from here to the viewer.
        rows.push(("network estimate", format!("{:.1} Mbps", now.send_estimate / 1e6)));
        if frames > 0 {
            rows.push(("encode", format!("{:.1} ms", 1000.0 * (now.encode_time - last.encode_time) / frames as f64)));
        }
        rows.push(("limited by", now.limited_by.to_string()));
        rows.push(("resent packets / s", format!("{:.0}", per_second(now.resent_packets, last.resent_packets))));
        rows.push(("keyframes asked", now.keyframes_asked.to_string()));
    }

    if role == Role::Viewer && now.receiving {
        // With the hand-off (tap.rs) the engine only sees a 2x2 stand-in picture: our own
        // decoder's rows show the real size.
        if now.received_size.0 > 2 {
            rows.push(("received", format!("{}x{}", now.received_size.0, now.received_size.1)));
        }
        rows.push(("received fps", format!("{:.0}", per_second(now.frames_received, last.frames_received))));
        rows.push(("received bitrate", format!("{:.1} Mbps", mbps(now.bytes_received, last.bytes_received))));
        let jitter_frames = now.jitter_frames.saturating_sub(last.jitter_frames);
        if jitter_frames > 0 {
            let ms = 1000.0 * (now.jitter_delay - last.jitter_delay) / jitter_frames as f64;
            rows.push(("jitter buffer", format!("{ms:.0} ms")));
        }
        let lost = (now.packets_lost - last.packets_lost).max(0);
        rows.push(("packets lost / s", format!("{:.0}", lost as f64 / seconds)));
        rows.push(("resends asked / s", format!("{:.0}", per_second(now.nacks, last.nacks))));
        rows.push(("frames dropped / s", format!("{:.0}", per_second(now.frames_dropped, last.frames_dropped))));
        rows.push(("decoder", now.decoder.clone()));
    }

    let kbps = |now: u64, then: u64| per_second(now, then) * 8.0 / 1e3;
    if role == Role::Host && !now.audio_codec.is_empty() {
        let setting = if sound == Sound::Best.max_bitrate() { "Best" } else { "Protected" };
        let sent = kbps(now.audio_bytes_sent, last.audio_bytes_sent);
        rows.push(("sound", format!("{}, {setting}, {sent:.0} kbps", now.audio_codec)));
    }
    if role == Role::Viewer && !now.audio_codec.is_empty() {
        let played = now.total_samples.saturating_sub(last.total_samples).max(1);
        let concealed = now.concealed_samples.saturating_sub(last.concealed_samples);
        rows.push((
            "sound",
            format!(
                "{}, {:.0} kbps, {:.1}% concealed",
                now.audio_codec,
                kbps(now.audio_bytes_received, last.audio_bytes_received),
                100.0 * concealed as f64 / played as f64
            ),
        ));
    }

    if now.round_trip_ms > 0.0 || now.at.is_some() {
        rows.push(("round trip", format!("{:.0} ms", now.round_trip_ms)));
    }
    if !now.codec.is_empty() {
        rows.push(("codec", now.codec.clone()));
    }
    if !now.path.is_empty() {
        rows.push(("path", now.path.clone()));
    }
    rows
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::room::{Cmd, Room, RoomEvent};

    /// Opens `room` on the local server (port 3999) as `name`.
    fn open(name: &str, room: &str) -> (Room, async_channel::Receiver<RoomEvent>) {
        if std::env::var_os("STREAMER_SERVER").is_none() {
            unsafe { std::env::set_var("STREAMER_SERVER", "ws://127.0.0.1:3999/ws") };
        }
        let (events, from_room) = async_channel::unbounded();
        (Room::open(name.into(), room.into(), String::new(), events), from_room)
    }

    /// Streams `frames` into `room`.
    fn stream(room: &str, frames: async_channel::Receiver<Frame>, codec: Codec) -> Room {
        let (host, _) = open("host", room);
        host.send(Cmd::StartStream { frames, codec, sound: Sound::Best });
        host
    }

    /// Joins `room` and, once the people list shows the stream, watches it into `out`.
    fn watch(room: &str, out: async_channel::Sender<Frame>) -> Room {
        let (viewer, events) = open("viewer", room);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "no stream in room {room}");
            if let Ok(RoomEvent::Users { users, me }) = events.try_recv()
                && users.iter().any(|u| u.state.streaming && u.id != me)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        viewer.send(Cmd::Watch { video: Video::Receive(out), through: None });
        viewer
    }

    #[test]
    fn hifi_opus_sets_stereo_510k() {
        let sdp = "v=0\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:63 red/48000/2\r\n";
        let out = hifi_opus(sdp, 510_000);
        assert!(out.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate=510000\r\n"), "{out}");
        assert!(out.contains("a=rtpmap:63 red/48000/2"));
    }

    /// A stream whose sound is a quiet tone (and no video).
    fn tone_stream(factory: &PeerConnectionFactory) -> Stream {
        let (_frames, frames) = async_channel::bounded(1);
        let (events, _events) = async_channel::unbounded();
        let mut stream = Stream::new(factory, frames, Codec::H264, Sound::Best, events);
        let (tone, samples) = async_channel::bounded(50);
        capture::set_audio_sink(None);
        let source = NativeAudioSource::new(Default::default(), capture::AUDIO_RATE, capture::AUDIO_CHANNELS, 0);
        stream.viewers.sound_track = factory.create_audio_track("tone", source.clone());
        tokio::spawn(send_sound(source, samples));
        tokio::spawn(async move {
            for n in 0u32.. {
                let piece = (0..960).map(|i| (((n * 480 + i / 2) as f32 * 0.0576).sin() * 200.0) as i16).collect();
                if tone.send(piece).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        stream
    }

    /// Links a new watch to `viewers`, up to connected on both sides. Also returns the offer.
    async fn link_up(factory: &PeerConnectionFactory, viewers: &mut Viewers, id: u64) -> (Watch, String) {
        let (to_host, mut for_host) = mpsc::unbounded_channel::<(String, Value)>();
        let (to_viewer, mut for_viewer) = mpsc::unbounded_channel::<(String, Value)>();
        let (report, mut reports) = mpsc::unbounded_channel();
        let (host_report, _host_reports) = mpsc::unbounded_channel();
        let (video, _video) = async_channel::bounded(1);
        viewers.add("viewer".into(), id, to_viewer, host_report).unwrap();
        let watch = Watch::new(factory, "host".into(), id, "host".into(), Video::Receive(video), to_host, report).unwrap();
        let mut offer = String::new();
        loop {
            tokio::select! {
                Some((_, json)) = for_host.recv() => viewers.links["viewer"].deliver(json),
                Some((_, json)) = for_viewer.recv() => {
                    if json["type"] == "offer" {
                        offer = json["sdp"].as_str().unwrap().into();
                    }
                    watch.link.deliver(json);
                }
                Some(event) = reports.recv() => match event {
                    LinkEvent::Connected(..) => {
                        viewers.set_connected("viewer", true);
                        return (watch, offer);
                    }
                    LinkEvent::Closed(.., why) => panic!("{why}"),
                    LinkEvent::Interrupted(..) => {}
                },
            }
        }
    }

    /// How loud one second of a link is, once it is connected.
    async fn loudness(watch: &Watch) -> f64 {
        let energy = async || {
            let stats = watch.link.pc.get_stats().await.unwrap();
            stats.iter().find_map(|s| match s {
                RtcStats::InboundRtp(i) if i.stream.kind == "audio" => Some((i.inbound.total_audio_energy, i.inbound.bytes_received)),
                _ => None,
            })
        };
        tokio::time::sleep(Duration::from_millis(500)).await; // what was on its way
        let before = energy().await.expect("no sound link");
        tokio::time::sleep(Duration::from_secs(1)).await;
        let after = energy().await.unwrap();
        assert!(after.1 > before.1, "no sound data arrives");
        after.0 - before.0
    }

    /// The knob: a quiet tone arrives, plays as loud as it says (also on a new link), and at 0 not at all.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "plays a quiet tone on the speakers"]
    async fn the_knob_sets_the_volume() {
        let factory = PeerConnectionFactory::default();
        let mut stream = tone_stream(&factory);
        for (id, volumes) in [(1, [100, 0, 50]), (2, [0, 50, 100])] {
            set_volume(volumes[0], None);
            let (watch, _) = link_up(&factory, &mut stream.viewers, id).await;
            let mut results = HashMap::new();
            for volume in volumes {
                set_volume(volume, Some(&watch));
                results.insert(volume, loudness(&watch).await);
            }
            println!("{results:?}");
            let half = results[&50] / results[&100]; // energy: a quarter
            assert!(results[&0] == 0.0 && (0.2..0.3).contains(&half), "{results:?}");
        }
        set_volume(100, None);
    }

    /// A -> B -> C, the sound: C hears the tone as loud as it was sent, also while B is muted, and
    /// again after B's link to A is replaced. B's limit reaches A.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "plays a quiet tone on the speakers"]
    async fn sound_and_limit_pass_through() {
        let factory = PeerConnectionFactory::default();
        let mut stream = tone_stream(&factory);
        let (outbox, _out) = mpsc::unbounded_channel();
        let (report, _reports) = mpsc::unbounded_channel();
        let (mut ben, offer) = link_up(&factory, &mut stream.viewers, 1).await;
        assert!(offered_codec(&offer) == Some(Codec::H264), "{offer}");
        let direct = loudness(&ben).await;
        let mut forward = Forward::new(&factory, Codec::H264, outbox, report);
        forward.listen(&ben);
        let (cara, _) = link_up(&factory, &mut forward.viewers, 1).await;
        let passed = loudness(&cara).await;
        set_volume(0, Some(&ben));
        let muted = (loudness(&ben).await, loudness(&cara).await);
        set_volume(100, None);
        drop(ben);
        (ben, _) = link_up(&factory, &mut stream.viewers, 2).await;
        forward.listen(&ben);
        let replaced = loudness(&cara).await;
        println!("loudness: straight {direct:e}, passed on {passed:e}, B muted {muted:?}, link replaced {replaced:e}");
        assert!([passed, muted.1, replaced].iter().all(|l| (0.5..2.0).contains(&(l / direct))) && muted.0 == 0.0);

        // No video here, so no target of the engine's own: only the limit counts.
        for (limit, heard) in [(9_000_000, Some(9_000_000)), (1, Some(MIN_BITRATE as i32 / 2)), (0, None)] {
            ben.send_limit(limit);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(stream.viewers.lowest(), heard);
        }
    }

    #[test]
    fn limits_and_offers_are_read_with_care() {
        assert_eq!(read_limit(b"9000000"), Some(9_000_000));
        assert_eq!([read_limit(b"0"), read_limit(b"4294967295")], [Some(0), Some(MAX_BITRATE as u32)]);
        assert!([&b"-5"[..], b"", b"\xff", b"99999999999"].iter().all(|bad| read_limit(bad).is_none()));
        let offer = "m=video 9\r\na=rtpmap:96 H265/90000\r\n";
        assert!(offered_codec(offer).is_none(), "an older streamer does not hear limits");
        assert!(offered_codec(&format!("{offer}m=application 9\r\n")) == Some(Codec::H265));
    }

    /// A -> B -> C, the video, over the real server. A and B are here; C is a second process
    /// (tap.rs serves one viewer per process), which prints the time of each picture.
    #[test]
    #[ignore = "needs the signalling server on port 3999"]
    fn passes_4k_on() {
        // 20 rows of noise are an easy picture. 200 are harder than any real screen: about 90 kB a
        // frame at the least, so not all 60 a second fit, and A is always behind.
        for (codec, room, noise) in [(Codec::H265, "PASSON", 20), (Codec::H264, "PASSOH", 20), (Codec::H265, "PASSBUSY", 200)] {
            passes_on(codec, room, noise);
        }
    }

    fn unix_ms() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    fn passes_on(codec: Codec, room: &str, band: usize) {
        let busy = band > 100;
        let (longest_pause, a_second) = if busy { (600, 10) } else { (300, 40) };
        let (frames_tx, frames_rx) = async_channel::bounded(1);
        let (width, height) = (capture::width(), capture::height());
        let _anna = stream(room, frames_rx, codec);
        std::thread::spawn(move || {
            let pool = apple_cf::cv::CVPixelBufferPool::create(width as usize, height as usize, u32::from_be_bytes(*b"420f"), 0).unwrap();
            // A band of noise that moves.
            let mut random = 1u32;
            let noise: Vec<u8> = std::iter::repeat_with(|| {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (random >> 24) as u8
            })
            .take(8 << 20)
            .collect();
            let mut next = Instant::now();
            for n in 0usize.. {
                let pixels = pool.create_pixel_buffer().unwrap();
                {
                    let mut plane = pixels.lock_read_write().unwrap();
                    let row = plane.bytes_per_row_of_plane(0);
                    let at = n * 8 % (height as usize - band) * row;
                    let luma = plane.base_address_of_plane_mut(0).unwrap();
                    // SAFETY: the whole plane, then `band` rows from row `at / row` inside it.
                    unsafe { std::ptr::write_bytes(luma, 60, height as usize * row) }; // a used buffer has an old band
                    unsafe { std::ptr::copy_nonoverlapping(noise[n * 4099 % (noise.len() - band * row)..].as_ptr(), luma.add(at), band * row) };
                }
                if frames_tx.force_send(Frame { pixels, captured_at: Instant::now() }).is_err() {
                    break;
                }
                next += Duration::from_micros(16_667);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });

        let (ben, events) = open("ben", room);
        let (pictures, bens) = async_channel::unbounded();
        let wait = |what: &str, wanted: &mut dyn FnMut(&RoomEvent) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "{codec}: no {what}");
                match events.try_recv() {
                    Ok(event) if wanted(&event) => break,
                    Ok(_) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
        };
        wait("stream", &mut |e| matches!(e, RoomEvent::Users { users, .. } if users.iter().any(|u| u.state.streaming)));
        ben.send(Cmd::Watch { video: Video::Receive(pictures), through: None });
        wait("link", &mut |e| matches!(e, RoomEvent::Link(crate::room::LinkState::Connected)));
        let linked = Instant::now();
        while bens.try_recv().is_err() {
            assert!(linked.elapsed() < Duration::from_secs(3), "{codec}: B got no picture");
            std::thread::sleep(Duration::from_millis(2));
        }
        println!("{codec}: B's first picture {:?} after the link", linked.elapsed());

        let cara = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lk::tests::cara", "--ignored", "--nocapture"])
            .env("CARA_ROOM", room)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut who = String::new();
        wait("request", &mut |e| match e {
            RoomEvent::Forwarding { asking, .. } => asking.first().inspect(|id| who = id.to_string()).is_some(),
            _ => false,
        });
        std::thread::sleep(Duration::from_secs(1)); // nothing goes to C before the yes
        // Ben's pictures: the longest pause while C joins.
        while bens.try_recv().is_ok() {}
        let ben_pauses = std::thread::spawn(move || {
            let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
            let end = Instant::now() + Duration::from_millis(2500);
            while Instant::now() < end {
                if bens.try_recv().is_ok() {
                    longest = longest.max(last.elapsed());
                    last = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            longest.max(last.elapsed())
        });
        let accepted = unix_ms();
        ben.send(Cmd::Accept(who));
        let ben_pause = ben_pauses.join().unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let broken = unix_ms();
        ben.send(Cmd::BreakLink);
        std::thread::sleep(Duration::from_secs(3));
        let left = unix_ms();
        ben.send(Cmd::StopWatch);
        std::thread::sleep(Duration::from_secs(3));
        let end = unix_ms();

        let out = String::from_utf8(cara.wait_with_output().unwrap().stdout).unwrap();
        let shown: Vec<u64> = out.lines().filter_map(|l| l.strip_prefix("picture ")?.parse().ok()).collect();
        let first = *shown.first().unwrap_or_else(|| panic!("{codec}: C got no picture\n{out}"));
        let within = |from: u64, to: u64| shown.iter().filter(|t| (from..to).contains(*t)).count();
        let pause = |from: u64, to: u64| shown.windows(2).filter(|w| w[1] > from && w[0] < to).map(|w| w[1] - w[0]).max().unwrap_or(u64::MAX);
        println!(
            "{codec}, {band} rows of noise: C's first picture {} ms after the yes; {} pictures through B, longest pause {} ms; B paused {ben_pause:?}; C paused {} ms when B's link broke, {} ms when B left; {} pictures then from A, longest pause {} ms; {:#?}",
            first as i64 - accepted as i64,
            within(accepted, left),
            pause(accepted + 1500, broken),
            pause(broken, left),
            pause(left, end),
            within(left + 1500, end),
            pause(left + 1500, end),
            out.lines().filter(|l| l.starts_with("event")).collect::<Vec<_>>(),
        );
        assert!((accepted..accepted + 2000).contains(&first), "{codec}: the first picture came at the wrong time");
        assert!(ben_pause < Duration::from_millis(longest_pause), "{codec}: B's picture stopped when C joined");
        assert!(within(broken - 1000, broken) > a_second, "{codec}: too few pictures through B");
        assert!(within(left - 1000, left) > a_second, "{codec}: C lost the picture when B's link broke");
        assert!(within(end - 1000, end) > a_second, "{codec}: C did not go on from A");
        assert!(out.contains("event straight"), "{codec}: C never went to A");
    }

    /// The C of `passes_4k_on`, in a process of its own.
    #[test]
    #[ignore = "started by passes_4k_on"]
    fn cara() {
        let Ok(room) = std::env::var("CARA_ROOM") else { return };
        let (cara, events) = open("cara", &room);
        let (pictures, shown) = async_channel::unbounded::<Frame>();
        let mut pictures = Some(pictures);
        metrics::PANEL.store(true, Relaxed);
        let mut rows = Vec::new();
        let end = Instant::now() + Duration::from_secs(12);
        while Instant::now() < end {
            match events.try_recv() {
                Ok(RoomEvent::Users { users, .. }) => {
                    if let Some(ben) = users.iter().find(|u| u.state.watching && u.name == "ben")
                        && let Some(pictures) = pictures.take()
                    {
                        cara.send(Cmd::Watch { video: Video::Receive(pictures), through: Some(ben.id.clone()) });
                    }
                }
                Ok(RoomEvent::Source(source)) => println!("event {}", if source.is_some() { "through" } else { "straight" }),
                Ok(RoomEvent::Toast(text)) => println!("event toast {text}"),
                Ok(RoomEvent::WatchEnded { text, .. }) => println!("event ended {text}"),
                _ => {}
            }
            let now: Vec<_> = metrics::webrtc().into_iter().filter(|(name, _)| ["from", "received bitrate", "jitter buffer", "round trip"].contains(name)).collect();
            if now != rows {
                println!("event {now:?}");
                rows = now;
            }
            while let Ok(frame) = shown.try_recv() {
                assert_eq!((frame.pixels.width() as u32, frame.pixels.height() as u32), (capture::width(), capture::height()));
                println!("picture {}", unix_ms());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The streamer sends made-up 4K frames at 60 fps through the engine to two viewers at
    /// once (one encoder); each must get GPU pixel buffers of the same size back. The second
    /// viewer leaves halfway: the first must not notice.
    /// Needs `PORT=3999 cargo run -p server`.
    #[test]
    #[ignore = "needs the signalling server on port 3999"]
    fn engine_sends_4k_to_two_viewers() {
        for (codec, room) in [(Codec::H265, "ENGINE"), (Codec::H264, "ENGINH")] {
            sends_4k(codec, room);
        }
    }

    /// How many picture buffers (IOSurfaces) the whole Mac holds. Kept pictures show up only
    /// here, not in the app's own memory number.
    fn picture_buffers() -> i32 {
        let out = std::process::Command::new("/usr/sbin/ioclasscount").arg("IOSurface").output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        text.trim().rsplit(' ').next().unwrap().parse().expect(&text)
    }

    fn sends_4k(codec: Codec, room: &str) {
        env_logger::builder().is_test(true).try_init().ok();
        let buffers_before = picture_buffers();
        let (width, height) = (capture::width(), capture::height());

        let (frames_tx, frames_rx) = async_channel::bounded(1);
        let _host = stream(room, frames_rx, codec);
        let (decoded_tx, decoded_rx) = async_channel::unbounded();
        let (decoded2_tx, decoded2_rx) = async_channel::unbounded();
        let _viewer = watch(room, decoded_tx);
        let mut viewer2 = Some(watch(room, decoded2_tx));

        // 6 s of frames at 60 fps. A pool makes GPU (IOSurface) buffers, like ScreenCaptureKit.
        let feeder = std::thread::spawn(move || {
            let pool = apple_cf::cv::CVPixelBufferPool::create(
                width as usize,
                height as usize,
                u32::from_be_bytes(*b"420f"),
                0,
            )
            .expect("pool");
            let began = Instant::now();
            for n in 0..360u32 {
                let pixels = pool.create_pixel_buffer().expect("pixel buffer");
                frames_tx.force_send(Frame { pixels, captured_at: Instant::now() }).ok();
                let next = began + Duration::from_micros(16_667 * (n as u64 + 1));
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });

        let (mut decoded, mut decoded2, mut after_leave) = (0, 0, 0);
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(8) {
            if began.elapsed() > Duration::from_secs(3)
                && let Some(viewer) = viewer2.take()
            {
                std::thread::spawn(move || drop(viewer));
            }
            for (rx, count) in [(&decoded_rx, &mut decoded), (&decoded2_rx, &mut decoded2)] {
                while let Ok(frame) = rx.try_recv() {
                    assert_eq!((frame.pixels.width(), frame.pixels.height()), (width as usize, height as usize));
                    if *count == 0 {
                        // The video glow reads the decoder's own buffers.
                        let began = Instant::now();
                        assert!(crate::glow::look(&frame.pixels).is_some());
                        println!("{codec}: glow looked at {:?} in {:?}", frame.pixels.pixel_format().to_be_bytes().map(char::from), began.elapsed());
                    }
                    *count += 1;
                }
            }
            if began.elapsed() < Duration::from_secs(4) {
                after_leave = decoded; // what came before the leave has settled
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        after_leave = decoded - after_leave;
        feeder.join().unwrap();
        let kept = picture_buffers() - buffers_before;
        println!("{codec}: viewers got {decoded} and {decoded2} frames of {width}x{height}, {after_leave} after one left; {kept} more picture buffers");
        assert!(kept < 100, "{codec}: {kept} pictures stay in memory");
        assert!(decoded > 120 && decoded2 > 40, "{codec}: only {decoded} and {decoded2} frames reached the viewers");
        assert!(after_leave > 30, "{codec}: the other viewer stopped when one left ({after_leave} frames)");
    }

    /// The real screen through capture -> our encoder -> engine -> decoder, on this Mac.
    /// Compares the last captured frame with the last decoded one (screen kept still).
    #[test]
    #[ignore = "captures the real screen; needs the signalling server on port 3999"]
    fn real_screen_detail() {
        let out = std::env::var("STREAMER_TEST_OUT").unwrap_or_else(|_| "/tmp".into());
        let (raw_tx, raw_rx) = async_channel::bounded(1);
        let capture = crate::capture::Capture::start(raw_tx).expect("capture");
        let (send_tx, send_rx) = async_channel::bounded(1);
        let last_sent = std::sync::Arc::new(std::sync::Mutex::new(None::<Frame>));
        let keep = last_sent.clone();
        std::thread::spawn(move || {
            while let Ok(frame) = raw_rx.recv_blocking() {
                *keep.lock().unwrap() = Some(frame.clone());
                if send_tx.force_send(frame).is_err() {
                    break;
                }
            }
        });
        let _host = stream("REALSC", send_rx, Codec::H265);
        let (decoded_tx, decoded_rx) = async_channel::unbounded::<Frame>();
        let _viewer = watch("REALSC", decoded_tx);
        let mut last = None;
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(6) {
            if let Ok(frame) = decoded_rx.try_recv() {
                last = Some(frame);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(capture);
        let decoded = last.expect("nothing decoded");
        let sent = last_sent.lock().unwrap().take().expect("nothing captured");
        let (w, h) = (sent.pixels.width() as u32, sent.pixels.height() as u32);
        println!("decoded {}x{} {:?}", decoded.pixels.width(), decoded.pixels.height(), decoded.pixels.pixel_format().to_be_bytes().map(|b| b as char));
        let a = image::RgbImage::from_raw(w, h, crate::snapshot::rgb_from_420f(&sent.pixels).unwrap()).unwrap();
        let b = image::RgbImage::from_raw(w, h, crate::snapshot::rgb_from_420f(&decoded.pixels).unwrap()).unwrap();
        let mut sum = 0f64;
        for (pa, pb) in a.pixels().zip(b.pixels()) {
            for c in 0..3 {
                let d = pa[c] as f64 - pb[c] as f64;
                sum += d * d;
            }
        }
        let mse = sum / (w as f64 * h as f64 * 3.0);
        println!("decoded vs captured: PSNR {:.1} dB", 10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10());
        let (cx, cy) = (w / 2 - 300, h / 2 - 200);
        image::imageops::crop_imm(&a, cx, cy, 600, 400).to_image().save(format!("{out}/crop_sent.png")).unwrap();
        image::imageops::crop_imm(&b, cx, cy, 600, 400).to_image().save(format!("{out}/crop_decoded.png")).unwrap();
    }


    /// The Quality picker while sharing: the capture restarts at a new size and the viewer
    /// keeps getting pictures, now at the new size.
    #[test]
    #[ignore = "captures the real screen; needs the signalling server on port 3999"]
    fn size_change_while_streaming() {
        capture::seen_in_preview(false); // as in the app: only a viewer wakes the capture
        let (raw_tx, raw_rx) = async_channel::bounded(1);
        let mut capture = Some(crate::capture::Capture::start(raw_tx.clone()).expect("capture"));
        let _host = stream("RESIZE", raw_rx, Codec::H265);
        let (decoded_tx, decoded_rx) = async_channel::unbounded::<Frame>();
        let _viewer = watch("RESIZE", decoded_tx);
        let mut sizes = Vec::new();
        let began = Instant::now();
        let mut resized = false;
        while began.elapsed() < Duration::from_secs(12) {
            if !resized && began.elapsed() > Duration::from_secs(5) {
                drop(capture.take()); // stop the old capture first
                crate::capture::set_target_width(Some(1920));
                capture = Some(crate::capture::Capture::start(raw_tx.clone()).expect("capture"));
                resized = true;
            }
            if let Ok(frame) = decoded_rx.try_recv() {
                let size = (frame.pixels.width(), frame.pixels.height());
                if sizes.last() != Some(&size) {
                    println!("viewer: {}x{} at {:.1} s", size.0, size.1, began.elapsed().as_secs_f64());
                    sizes.push(size);
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(capture);
        assert_eq!(sizes.last(), Some(&(1920, 1246)), "sizes seen: {sizes:?}");
    }
}

