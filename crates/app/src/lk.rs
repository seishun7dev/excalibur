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
// This file: one `Link` per peer connection, the streamer's `Stream` (one encoder, one link per
// viewer) and the viewer's `Watch` (one link). Links send their signals to the room, which
// passes them to the server, so a reconnect never touches a link.
//
// Order of events for one link:
// 1. The viewer sends {"type":"request_offer","link":n} to the streamer, as the web page does.
// 2. The streamer makes link n and an offer; the viewer answers. Network addresses follow one
//    by one as {"type":"candidate",..} (trickle ICE, as in Chrome). Every message carries n.
// 3. The engine opens a direct path (STUN only) and video starts.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
use futures_util::StreamExt;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::stats::{IceCandidateType, QualityLimitationReason, RtcStats};
use libwebrtc::video_source::native::NativeVideoSource;
#[cfg(target_os = "macos")]
use libwebrtc::video_stream::native::NativeVideoStream;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::capture::{self, Frame};
use crate::metrics;
use crate::model::{Codec, Sound};
use crate::room::RoomEvent;
use crate::signal::Role;

/// How long a link may take to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Bitrate: the engine starts at START and goes up to MAX while the network carries it. No
/// forced minimum: a minimum above what the network carries fills its queues (round trip
/// 475 ms, 700 packets lost a second, a storm of resends) and the picture stops.
const START_BITRATE: u64 = 20_000_000;
const MAX_BITRATE: u64 = 40_000_000;
/// Less cannot carry the picture and the sound. After heavy losses the engine went down to
/// 0.1 Mbps and the picture stood still.
const MIN_BITRATE: u64 = 2_000_000;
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
enum Event {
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
fn new_pc(factory: &PeerConnectionFactory) -> Result<(PeerConnection, mpsc::UnboundedReceiver<Event>), Error> {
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
    pc.set_bitrate(BITRATES).ok();
    Ok((pc, events))
}

/// Starts the task of a link whose connection is set up.
#[allow(clippy::too_many_arguments)]
fn start_link(
    pc: PeerConnection,
    events: mpsc::UnboundedReceiver<Event>,
    role: Role,
    peer: String,
    id: u64,
    sound: u32,
    outbox: Outbox,
    report: mpsc::UnboundedSender<LinkEvent>,
) -> Link {
    let (inbox, from_peer) = mpsc::unbounded_channel();
    let task = {
        let (pc, peer) = (pc.clone(), peer.clone());
        tokio::spawn(async move {
            let reason = match run_link(&pc, events, from_peer, role, &peer, id, sound, &outbox, &report).await {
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
        Role::Viewer => send(json!({ "type": "request_offer" })),
    }

    // Addresses that arrive before the other description cannot be used yet: they wait here.
    let mut waiting: Vec<IceCandidate> = Vec::new();
    let mut remote_set = false;
    let mut connected = false;
    let deadline = tokio::time::sleep(CONNECT_TIMEOUT);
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
                        let offer = SessionDescription::parse(&text("sdp"), SdpType::Offer)
                            .map_err(|e| format!("bad offer: {e:?}"))?;
                        pc.set_remote_description(offer).await?;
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
    /// False while no packets get through: its target falls to the floor and would take the
    /// other viewers' quality with it.
    connected: bool,
}

/// The streamer's side: one encoder, one link per viewer. Dropping it stops all of it.
pub struct Stream {
    factory: PeerConnectionFactory,
    codec: Codec,
    /// Sound picker setting (Sound::max_bitrate), applied to each viewer's answer.
    pub sound: u32,
    sources: Arc<Mutex<Vec<ViewerSource>>>,
    /// One sound track, added to every link.
    sound_track: RtcAudioTrack,
    pub links: HashMap<String, Link>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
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
        use libwebrtc::audio_source::AudioSourceOptions;
        // Voice-call processing off: it cuts and pumps music.
        let options = AudioSourceOptions { echo_cancellation: false, noise_suppression: false, auto_gain_control: false };
        let source = NativeAudioSource::new(options, capture::AUDIO_RATE, capture::AUDIO_CHANNELS, 0);
        let sound_track = factory.create_audio_track("sound", source.clone());
        let (sink, samples) = async_channel::bounded(50);
        capture::set_audio_sink(Some(sink));
        let sources = Arc::new(Mutex::new(Vec::new()));
        let tasks = vec![
            tokio::spawn(send_sound(source, samples)),
            tokio::spawn(send_encoded(sources.clone(), frames, codec, events)),
        ];
        Stream {
            factory: factory.clone(),
            codec,
            sound: sound.max_bitrate(),
            sources,
            sound_track,
            links: HashMap::new(),
            tasks,
        }
    }

    /// A viewer asked for an offer: a new link for it (in place of its old one).
    pub fn add_viewer(
        &mut self,
        peer: String,
        id: u64,
        outbox: Outbox,
        report: mpsc::UnboundedSender<LinkEvent>,
    ) -> Result<(), Error> {
        self.remove_viewer(&peer);
        let (pc, events) = new_pc(&self.factory)?;
        let source = add_screen_track(&self.factory, &pc, self.codec)?;
        add_sound_track(&self.factory, &pc, &self.sound_track)?;
        self.sources.lock().unwrap().push(ViewerSource { peer: peer.clone(), source, target: None, connected: true });
        capture::seen_by_viewers(true);
        let link = start_link(pc, events, Role::Host, peer.clone(), id, self.sound, outbox, report);
        self.links.insert(peer, link);
        Ok(())
    }

    /// Closes a viewer's link. The encoder follows the others' targets from the next frame.
    pub fn remove_viewer(&mut self, peer: &str) {
        self.links.remove(peer);
        let mut sources = self.sources.lock().unwrap();
        sources.retain(|s| s.peer != peer);
        capture::seen_by_viewers(!sources.is_empty());
    }

    pub fn set_connected(&self, peer: &str, connected: bool) {
        if let Some(s) = self.sources.lock().unwrap().iter_mut().find(|s| s.peer == peer) {
            s.connected = connected;
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.links.clear();
        for task in &self.tasks {
            task.abort();
        }
        capture::set_audio_sink(None);
        capture::seen_by_viewers(false);
    }
}

/// The viewer's side: one link to the streamer.
pub struct Watch {
    pub link: Link,
    factory: PeerConnectionFactory,
}

impl Watch {
    /// Asks `peer` (the streamer) for an offer on link `id`; the video goes to `video`, the
    /// sound to the speakers.
    pub fn new(
        factory: &PeerConnectionFactory,
        peer: String,
        id: u64,
        video: Video,
        outbox: Outbox,
        report: mpsc::UnboundedSender<LinkEvent>,
    ) -> Result<Watch, Error> {
        let (pc, events) = new_pc(factory)?;
        // The engine plays received sound on the default speaker (its own jitter buffer and
        // sync with the video). Released in Drop.
        factory.set_adm_playout_enabled(true);
        factory.acquire_platform_adm();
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
        Ok(Watch { link: start_link(pc, events, Role::Viewer, peer, id, 0, outbox, report), factory: factory.clone() })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        crate::tap::set_sink(None);
        self.factory.set_adm_playout_enabled(false);
        self.factory.release_platform_adm();
    }
}

/// Streamer: a link's screen track, fed by our encoder through its own pre-encoded source.
fn add_screen_track(factory: &PeerConnectionFactory, pc: &PeerConnection, codec: Codec) -> Result<NativeVideoSource, Error> {
    let resolution = VideoResolution { width: capture::width(), height: capture::height() };
    let source = NativeVideoSource::new_encoded(resolution);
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

/// Streamer: the stream's one sound track on a link, in the same stream as the screen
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
    // RED first: each packet also carries the previous piece of sound, so one lost packet
    // costs nothing (no gap, no made-up sound). Twice the data.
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
    let opus = sdp.lines().find_map(|line| {
        let (pt, codec) = line.strip_prefix("a=rtpmap:")?.split_once(' ')?;
        codec.to_ascii_lowercase().starts_with("opus/").then(|| format!("a=fmtp:{pt} "))
    });
    let Some(fmtp) = opus else { return sdp.to_string() };
    let params = format!("minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate={max_bitrate}");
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
    use libwebrtc::video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame};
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
    // Keyframe requests before this time are about pictures from before the last keyframe, which
    // is still on its way. A viewer that still needs one asks again.
    const KEYFRAME_TRAVEL: Duration = Duration::from_millis(500);
    let mut hear_requests = Instant::now();
    // At most `fps` frames a second (Windows may hand over pictures at the screen's rate).
    let mut next = Instant::now();
    loop {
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

        // Each viewer's requests, under a short lock (a new viewer's link waits on it).
        let (outs, lowest, keyframe) = {
            let mut sources = sources.lock().unwrap();
            let mut keyframe = false;
            for s in sources.iter_mut() {
                if let Some(rate) = s.source.take_rate_control_request() {
                    // 0: that link paused; its last real target stays.
                    let rate = rate.target_bitrate_bps.min(i32::MAX as u64) as i32;
                    if rate > 0 {
                        s.target = Some(rate);
                    }
                }
                keyframe |= s.source.take_keyframe_request();
            }
            let lowest = sources.iter().filter(|s| s.connected).filter_map(|s| s.target).min();
            (sources.iter().map(|s| s.source.clone()).collect::<Vec<_>>(), lowest, keyframe)
        };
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
        if encoder.behind() {
            hear_requests = Instant::now() + KEYFRAME_TRAVEL;
            continue; // the newest picture waits in `last`
        }
        let keyframe = keyframe && Instant::now() >= hear_requests;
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
        if is_key {
            hear_requests = Instant::now() + KEYFRAME_TRAVEL;
        }
        let encoded = EncodedVideoFrame {
            codec: match codec {
                Codec::H264 => EncodedVideoCodec::H264,
                Codec::H265 => EncodedVideoCodec::H265,
            },
            payload: &payload,
            timestamp_us: frame.captured_at.duration_since(started).as_micros() as i64,
            frame_type: if is_key { EncodedFrameType::Key } else { EncodedFrameType::Delta },
            resolution: VideoResolution { width, height },
            frame_metadata: None,
        };
        for out in &outs {
            out.capture_encoded_frame(&encoded);
        }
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
        viewer.send(Cmd::Watch(Video::Receive(out)));
        viewer
    }

    #[test]
    fn hifi_opus_sets_stereo_510k() {
        let sdp = "v=0\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:63 red/48000/2\r\n";
        let out = hifi_opus(sdp, 510_000);
        assert!(out.contains("a=fmtp:111 minptime=10;useinbandfec=1;stereo=1;sprop-stereo=1;maxaveragebitrate=510000\r\n"), "{out}");
        assert!(out.contains("a=rtpmap:63 red/48000/2"));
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

