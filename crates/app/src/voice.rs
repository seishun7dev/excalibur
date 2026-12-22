// Voice: everybody in voice talks to everybody else, straight from app to app. It shares nothing
// with the stream: its own engine (its own threads, microphone, speakers and connections), so one
// cannot disturb the other.
//
// The way of the sound:
//   microphone -> echo out -> noise out -> Opus -> one link per friend -> their speakers
//
// Echo out needs to know everything our speakers play, or friends hear themselves and our film a
// second time. Three things play: the friends (this engine), the stream we watch (the other
// engine), and, while we share, the computer's own sound (the capture has it).
//
// Our patch in vendor/webrtc-sys (adm_proxy.cpp) calls `streamer_mic` and `streamer_played` below
// on the engines' sound threads, each with 10 ms of sound.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use libwebrtc::audio_frame::AudioFrame;
use libwebrtc::audio_source::AudioSourceOptions;
use libwebrtc::audio_source::native::NativeAudioSource;
use libwebrtc::native::apm::AudioProcessingModule;
use libwebrtc::native::audio_resampler::AudioResampler;
use libwebrtc::peer_connection_factory::native::PeerConnectionFactoryExt;
use libwebrtc::prelude::*;
use libwebrtc::stats::RtcStats;
use protocol::User;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::capture;
use crate::lk::{self, Error, Event, Outbox};

/// The rate of all sound here, and the samples of one 10 ms piece (one channel).
const RATE: u32 = 48_000;
const PIECE: usize = RATE as usize / 100;

/// What Opus sends each friend, in bit/s. RED sends each piece twice.
const BITRATE: u32 = 64_000;
/// How long a link may take to connect.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// A friend we have no link to is called at most this often.
const CALL_AGAIN: Duration = Duration::from_secs(5);

/// While we share, the computer's own sound comes from the capture, a little after the speakers
/// played it. The microphone and the friends' sound wait this many pieces, so it is there first.
/// ponytail: a fixed 40 ms, not measured yet. Change it if friends hear our film twice.
const SHARE_WAIT: usize = 4;

/// Louder than this (of 32768) is talking: -40 dB.
const TALKING: f64 = 327.0;
/// Pauses between words this short are still talking.
const TALK_PAUSE: Duration = Duration::from_millis(600);

/// When this sound was last loud enough to be talking.
type Loud = Arc<Mutex<Option<Instant>>>;

fn talks(loud: &Loud) -> bool {
    loud.lock().unwrap().is_some_and(|at| at.elapsed() < TALK_PAUSE)
}

/// How loud a piece is (the root of the mean square).
fn loudness(piece: &[i16]) -> f64 {
    (piece.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / piece.len().max(1) as f64).sqrt()
}

/// Pieces of 10 ms that wait for their turn.
#[derive(Default)]
struct Queue(VecDeque<Vec<i16>>);

impl Queue {
    /// Nothing is taken while the microphone is closed: then the oldest go here.
    const MOST: usize = 16;

    fn add(&mut self, piece: Vec<i16>) {
        if self.0.len() == Self::MOST {
            self.0.pop_front();
        }
        self.0.push_back(piece);
    }

    /// The next piece, once `wait` others are behind it. More than `spare` too many: the oldest go.
    fn take(&mut self, wait: usize, spare: usize) -> Option<Vec<i16>> {
        while self.0.len() > wait + 1 + spare {
            self.0.pop_front();
        }
        if self.0.len() > wait { self.0.pop_front() } else { None }
    }
}

/// What the speakers play. The microphone sets the pace: for each of its pieces one piece is taken
/// from everything that plays.
#[derive(Default)]
struct Speakers {
    /// Both engines play at their own times, so each has its own way from the speakers to the
    /// microphone. Added together the echo filter could learn neither: 10 ms apart is enough.
    friends: Queue,
    /// The stream we watch, or the computer's sound while we share it. Never both.
    film: Queue,
    convert_friends: Convert<1>,
    convert_film: Convert<2>,
}

/// The friends' voices, and the film's left and right.
const HEARD: usize = 3;

impl Speakers {
    /// They come at an even pace, but not at the microphone's: up to 20 ms may wait. More would
    /// bring a sound here after its echo.
    const SPARE: usize = 2;

    /// Everything that plays, as one piece with HEARD channels. `wait`: see SHARE_WAIT.
    fn next(&mut self, wait: usize) -> Vec<i16> {
        let mut heard = vec![0; PIECE * HEARD];
        if let Some(friends) = self.friends.take(wait, Self::SPARE) {
            heard.chunks_mut(HEARD).zip(friends).for_each(|(out, voice)| out[0] = voice);
        }
        if let Some(film) = self.film.take(0, Self::SPARE) {
            heard.chunks_mut(HEARD).zip(film.chunks(2)).for_each(|(out, film)| out[1..].copy_from_slice(film));
        }
        heard
    }
}

/// Brings sound to our rate and to `CHANNELS`. It remembers the end of the last piece.
#[derive(Default)]
struct Convert<const CHANNELS: u32>(AudioResampler);

// SAFETY: no thread of its own; `&mut` for every use.
unsafe impl<const CHANNELS: u32> Send for Convert<CHANNELS> {}

impl<const CHANNELS: u32> Convert<CHANNELS> {
    fn piece(&mut self, samples: &[i16], channels: usize, rate: u32) -> Vec<i16> {
        self.0.remix_and_resample(samples, (samples.len() / channels) as u32, channels as u32, rate, CHANNELS, RATE).to_vec()
    }
}

/// Takes echo and noise out of the microphone's sound, and makes quiet voices louder.
struct Filter {
    engine: AudioProcessingModule,
    /// The microphone's pieces that wait (SHARE_WAIT).
    waiting: Queue,
}

// SAFETY: the engine's filter has no thread of its own; `&mut` for every use.
unsafe impl Send for Filter {}

impl Filter {
    fn new() -> Filter {
        Filter { engine: AudioProcessingModule::new(true, true, true, true), waiting: Queue::default() }
    }

    /// One piece from the microphone and what the speakers play. Returns the piece to send.
    fn pass(&mut self, heard: Vec<i16>, mut speakers: Vec<i16>, wait: usize) -> Option<Vec<i16>> {
        self.waiting.add(heard);
        self.engine.process_reverse_stream(&mut speakers, RATE as i32, HEARD as i32).ok()?;
        let mut piece = self.waiting.take(wait, 0)?;
        self.engine.process_stream(&mut piece, RATE as i32, 1).ok()?;
        Some(piece)
    }
}

/// From the microphone to the friends.
struct Mic {
    filter: Filter,
    convert: Convert<1>,
    /// Every link's sound.
    source: NativeAudioSource,
    muted: bool,
    /// The last piece went to the friends at.
    sent_at: Instant,
    /// The microphone gave something else than pure silence. A real one always does; one that the
    /// system does not let us use gives zeros, or nothing.
    works: bool,
    loud: Loud,
    /// For the stats: how loud the microphone, the speakers and what we send are, over a second.
    levels: [f64; 3],
}

impl Mic {
    fn hear(&mut self, samples: &[i16], channels: usize, rate: u32) {
        if self.muted {
            return; // at once, also while the system still closes the microphone
        }
        let heard = self.convert.piece(samples, channels, rate);
        if heard.len() != PIECE {
            return; // a rate that the engine cannot convert
        }
        let wait = if capture::sharing() { SHARE_WAIT } else { 0 };
        let speakers = SPEAKERS.lock().unwrap().as_mut().map_or_else(|| vec![0; PIECE * HEARD], |s| s.next(wait));
        self.works |= heard.iter().any(|&s| s != 0);
        let before = [loudness(&heard), loudness(&speakers)];
        let Some(piece) = self.filter.pass(heard, speakers, wait) else { return };
        let sent = loudness(&piece);
        for (level, now) in self.levels.iter_mut().zip([before[0], before[1], sent]) {
            *level += (now - *level) / 100.0;
        }
        if sent > TALKING {
            *self.loud.lock().unwrap() = Some(Instant::now());
        }
        self.send(piece);
    }

    fn send(&mut self, piece: Vec<i16>) {
        self.sent_at = Instant::now();
        let frame = AudioFrame { data: piece.into(), sample_rate: RATE, num_channels: 1, samples_per_channel: PIECE as u32 };
        self.source.capture_frame(&frame).now_or_never(); // without a queue it never waits
    }
}

/// While we are in voice. The microphone's thread takes MIC, then SPEAKERS; nobody the other way round.
static MIC: Mutex<Option<Mic>> = Mutex::new(None);
static SPEAKERS: Mutex<Option<Speakers>> = Mutex::new(None);
/// Held while a microphone opens or closes: also between leaving voice and joining again.
static DEVICES: Mutex<()> = Mutex::new(());

/// 10 ms from the microphone.
///
/// # Safety
/// `samples` points to `frames` x `channels` samples for the length of the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streamer_mic(samples: *const i16, frames: usize, channels: usize, rate: u32) {
    if let Some(mic) = MIC.lock().unwrap().as_mut()
        && !samples.is_null()
        && channels > 0
    {
        // SAFETY: see the function's safety note.
        mic.hear(unsafe { std::slice::from_raw_parts(samples, frames * channels) }, channels, rate);
    }
}

/// The sound for "microphone on" (true: two notes up) or off (down). In a game nobody sees the button.
struct Sign {
    on: bool,
    since: Instant,
    /// Samples (of one channel) that went out already.
    played: usize,
}

static SIGN: Mutex<Option<Sign>> = Mutex::new(None);
/// Each of its two notes, in seconds.
const NOTE: f32 = 0.07;

/// Adds the piece of the sign that is due to what our speakers play. Friends do not hear it: like
/// everything that plays, it is taken out of the microphone.
fn add_sign(samples: &mut [i16], channels: usize, rate: u32) {
    let mut sign = SIGN.lock().unwrap();
    // Alone in voice the speakers do not run: an old sign is not played later.
    let Some(Sign { on, played, .. }) = sign.as_mut().filter(|s| s.played > 0 || s.since.elapsed() < Duration::from_millis(300)) else {
        *sign = None;
        return;
    };
    for frame in samples.chunks_mut(channels) {
        let at = *played as f32 / rate as f32;
        if at >= 2.0 * NOTE {
            *sign = None;
            return;
        }
        *played += 1;
        let note = at % NOTE;
        let tone = if (at < NOTE) == *on { 587.0 } else { 880.0 };
        let loud = 2500.0 * (note / NOTE * std::f32::consts::PI).sin(); // swells and fades: no click
        let add = (loud * (note * tone * std::f32::consts::TAU).sin()) as i16;
        frame.iter_mut().for_each(|sample| *sample = sample.saturating_add(add));
    }
}

/// 10 ms that an engine gives to the speakers: the voice engine, or the one with the stream.
///
/// # Safety
/// As `streamer_mic`; and nobody else uses them during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streamer_played(voice: bool, samples: *mut i16, frames: usize, channels: usize, rate: u32) {
    if let Some(speakers) = SPEAKERS.lock().unwrap().as_mut()
        && !samples.is_null()
        && channels > 0
    {
        // SAFETY: see the function's safety note.
        let samples = unsafe { std::slice::from_raw_parts_mut(samples, frames * channels) };
        if voice {
            add_sign(samples, channels, rate);
        }
        let Speakers { friends, film, .. } = speakers;
        if voice {
            friends.add(speakers.convert_friends.piece(samples, channels, rate));
        } else {
            film.add(speakers.convert_film.piece(samples, channels, rate));
        }
    }
}

/// 10 ms of the computer's own sound, which we share now (left and right in turn, 48 kHz).
pub fn shared(piece: &[i16]) {
    if let Some(speakers) = SPEAKERS.lock().unwrap().as_mut() {
        speakers.film.add(piece.to_vec());
    }
}

/// The engine's own echo and noise filters are off: `Filter` knows all that the speakers play.
fn plain() -> AudioSourceOptions {
    AudioSourceOptions { echo_cancellation: false, noise_suppression: false, auto_gain_control: false }
}

/// The connection to one friend. Dropping it closes it.
struct Link {
    id: u64,
    inbox: mpsc::UnboundedSender<Value>,
    pc: PeerConnection,
    /// Ends when the connection fails.
    task: tokio::task::JoinHandle<()>,
    connected: Arc<AtomicBool>,
    loud: Loud,
}

impl Link {
    /// Calls `peer`, or answers their `offer`.
    fn new(factory: &PeerConnectionFactory, track: &RtcAudioTrack, peer: String, id: u64, offer: Option<Value>, outbox: Outbox) -> Result<Link, Error> {
        let (pc, events) = lk::new_pc(factory, None)?;
        // Both sides send, so both ask for RED.
        pc.add_track(MediaStreamTrack::Audio(track.clone()), &["voice"])?;
        let transceiver = pc.transceivers().pop().ok_or("no voice track")?;
        lk::prefer_red(factory, &transceiver)?;
        let calls = offer.is_none();
        let (inbox, from_peer) = mpsc::unbounded_channel();
        inbox.send(offer.unwrap_or_default()).ok();
        let (connected, loud) = (Arc::<AtomicBool>::default(), Loud::default());
        let task = {
            let (pc, connected, loud) = (pc.clone(), connected.clone(), loud.clone());
            tokio::spawn(async move {
                let send = |mut json: Value| {
                    json["voice"] = id.into(); // not "link": older apps drop it
                    outbox.send((peer.clone(), json)).ok();
                };
                if let Err(error) = run_link(&pc, events, from_peer, calls, send, &connected, &loud).await {
                    eprintln!("voice: {error}");
                }
                connected.store(false, Relaxed);
            })
        };
        Ok(Link { id, inbox, pc, task, connected, loud })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
        self.pc.close();
    }
}

/// Opus for a voice: one channel, loss repair. Set in the other side's description, which says how
/// we send to them.
fn voice_opus(sdp: &str) -> String {
    lk::opus(sdp, &format!("minptime=10;useinbandfec=1;maxaveragebitrate={BITRATE}"))
}

/// One link's signals, then how loud the friend is. Returns when the connection fails.
async fn run_link(
    pc: &PeerConnection,
    mut events: mpsc::UnboundedReceiver<Event>,
    mut from_peer: mpsc::UnboundedReceiver<Value>,
    calls: bool,
    send: impl Fn(Value),
    connected: &AtomicBool,
    loud: &Loud,
) -> Result<(), Error> {
    if calls {
        // Without this the offer says "send only", and the friend stays silent.
        let offer = pc.create_offer(OfferOptions { offer_to_receive_audio: Some(true), ..OfferOptions::default() }).await?;
        let sdp = offer.to_string();
        pc.set_local_description(offer).await?;
        send(json!({ "type": "offer", "sdp": sdp }));
    }
    // Addresses that arrive before the other description cannot be used yet.
    let mut waiting: Vec<IceCandidate> = Vec::new();
    let mut remote_set = false;
    let deadline = tokio::time::sleep(CONNECT_TIMEOUT);
    tokio::pin!(deadline);
    let mut listen = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            _ = &mut deadline, if !connected.load(Relaxed) => return Err("no direct path found in 15 s".into()),
            event = events.recv() => match event {
                Some(Event::Candidate { mid, index, sdp }) => {
                    send(json!({ "type": "candidate", "candidate": sdp, "sdpMid": mid, "sdpMLineIndex": index }));
                }
                Some(Event::State(PeerConnectionState::Connected)) => connected.store(true, Relaxed),
                Some(Event::State(PeerConnectionState::Failed)) | None => return Err("the connection failed".into()),
                Some(_) => {}
            },
            json = from_peer.recv() => {
                let Some(json) = json else { return Ok(()) };
                let text = |key: &str| json[key].as_str().unwrap_or_default();
                match json["type"].as_str() {
                    Some("candidate") => {
                        let index = json["sdpMLineIndex"].as_i64().unwrap_or(0) as i32;
                        waiting.push(IceCandidate::parse(text("sdpMid"), index, text("candidate")).map_err(|e| format!("bad address: {e:?}"))?);
                    }
                    Some("offer") if !calls && !remote_set => {
                        let offer = SessionDescription::parse(&voice_opus(text("sdp")), SdpType::Offer).map_err(|e| format!("bad offer: {e:?}"))?;
                        pc.set_remote_description(offer).await?;
                        let answer = pc.create_answer(AnswerOptions::default()).await?;
                        let sdp = answer.to_string();
                        pc.set_local_description(answer).await?;
                        send(json!({ "type": "answer", "sdp": sdp }));
                        remote_set = true;
                    }
                    Some("answer") if calls && !remote_set => {
                        let answer = SessionDescription::parse(&voice_opus(text("sdp")), SdpType::Answer).map_err(|e| format!("bad answer: {e:?}"))?;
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
            _ = listen.tick(), if connected.load(Relaxed) => {
                let level = pc.get_stats().await?.iter().find_map(|s| match s {
                    RtcStats::InboundRtp(i) => Some(i.inbound.audio_level),
                    _ => None,
                });
                if level.is_some_and(|level| level * 32768.0 > TALKING) {
                    *loud.lock().unwrap() = Some(Instant::now());
                }
            }
        }
    }
}

/// We are in voice. Dropping it leaves.
pub struct Voice {
    me: String,
    /// By the friend's id.
    links: HashMap<String, Link>,
    /// When we last called each friend.
    called: HashMap<String, Instant>,
    track: RtcAudioTrack,
    factory: PeerConnectionFactory,
    outbox: Outbox,
    loud: Loud,
    /// The microphone should be open. Opening can take a second (Bluetooth), so it happens on
    /// other threads, one at a time (DEVICES). The last one finds the last wish here.
    open: Arc<AtomicBool>,
    /// The last change of the microphone, for `no_sound`.
    on_since: Instant,
    told: bool,
    silence: tokio::task::JoinHandle<()>,
}

impl Voice {
    /// Joins, with an open microphone. The system may ask the user to allow it.
    pub fn new(me: String, outbox: Outbox) -> Result<Voice, Error> {
        let factory = PeerConnectionFactory::default();
        factory.set_adm_playout_enabled(true);
        factory.set_adm_recording_enabled(false); // closed until `set_muted`; and tells our patch that this is the voice engine
        if !factory.acquire_platform_adm() {
            return Err("this computer has no sound device".into());
        }
        let source = NativeAudioSource::new(plain(), RATE, 1, 0);
        let track = factory.create_audio_track("voice", source.clone());
        let loud = Loud::default();
        *SPEAKERS.lock().unwrap() = Some(Speakers::default());
        *MIC.lock().unwrap() = Some(Mic {
            filter: Filter::new(),
            convert: Convert::default(),
            source,
            muted: true,
            sent_at: Instant::now(),
            works: false,
            loud: loud.clone(),
            levels: [0.0; 3],
        });
        // Without the microphone (muted, or still opening) the friends get silence: after a hole
        // their engine would take the next sound for late, and play everything later.
        let silence = tokio::spawn(async {
            let mut clock = tokio::time::interval(Duration::from_millis(10));
            loop {
                clock.tick().await;
                if let Some(mic) = MIC.lock().unwrap().as_mut()
                    && (mic.muted || mic.sent_at.elapsed() > Duration::from_millis(100))
                {
                    let sent_at = mic.sent_at;
                    mic.send(vec![0; PIECE]);
                    mic.sent_at = sent_at; // of the microphone's own pieces
                }
            }
        });
        let voice = Voice {
            me,
            links: HashMap::new(),
            called: HashMap::new(),
            track,
            factory,
            outbox,
            loud,
            open: Arc::default(),
            on_since: Instant::now(),
            told: false,
            silence,
        };
        Ok(voice)
    }

    /// Muted means closed: the system's microphone light goes off.
    pub fn set_muted(&mut self, muted: bool) {
        if let Some(mic) = MIC.lock().unwrap().as_mut() {
            (mic.muted, mic.works) = (muted, false);
            mic.filter.waiting.0.clear();
        }
        (self.on_since, self.told) = (Instant::now(), false);
        *SIGN.lock().unwrap() = Some(Sign { on: !muted, since: Instant::now(), played: 0 });
        self.open.store(!muted, Relaxed);
        let (open, factory) = (self.open.clone(), self.factory.clone());
        tokio::task::spawn_blocking(move || {
            let _one = DEVICES.lock().unwrap();
            factory.set_adm_recording_enabled(open.load(Relaxed));
        });
    }

    /// Makes the links fit the people list: one to everybody in voice. The lower id calls, so two
    /// calls never cross. Who is only missing from the list keeps the link (after a server restart
    /// people come back one by one).
    pub fn follow(&mut self, users: &[User]) {
        let out = |peer: &String| users.iter().any(|u| u.id == *peer && u.state.voice.is_none());
        self.links.retain(|peer, link| !link.task.is_finished() && !out(peer));
        self.called.retain(|peer, _| !out(peer));
        for user in users.iter().filter(|u| u.state.voice.is_some()) {
            let waits = self.called.get(&user.id).is_some_and(|at| at.elapsed() < CALL_AGAIN);
            if user.id <= self.me || self.links.contains_key(&user.id) || waits {
                continue;
            }
            // Never used again while the app runs: a late answer finds no other link.
            static NEXT: AtomicU64 = AtomicU64::new(1);
            self.called.insert(user.id.clone(), Instant::now());
            self.connect(user.id.clone(), NEXT.fetch_add(1, Relaxed), None);
        }
    }

    /// They said goodbye.
    pub fn left(&mut self, peer: &str) {
        self.links.remove(peer);
        self.called.remove(peer);
    }

    /// A signal with a "voice" number. A call counts only from somebody whom the list shows in
    /// voice: nobody listens unseen.
    pub fn signal(&mut self, from: String, json: Value, users: &[User]) {
        let Some(id) = json["voice"].as_u64() else { return };
        let link = self.links.get(&from);
        if json["type"] == "offer" {
            let in_voice = users.iter().any(|u| u.id == from && u.state.voice.is_some());
            if in_voice && from < self.me && link.is_none_or(|l| l.id < id) {
                self.connect(from, id, Some(json));
            }
        } else if let Some(link) = link.filter(|l| l.id == id) {
            link.inbox.send(json).ok();
        }
    }

    fn connect(&mut self, peer: String, id: u64, offer: Option<Value>) {
        match Link::new(&self.factory, &self.track, peer.clone(), id, offer, self.outbox.clone()) {
            Ok(link) => _ = self.links.insert(peer, link),
            Err(error) => eprintln!("voice: {error}"),
        }
    }

    /// The ids of those who talk now, sorted.
    pub fn talking(&self) -> Vec<String> {
        let friends = self.links.iter().filter(|(_, link)| talks(&link.loud)).map(|(peer, _)| peer);
        let mut ids: Vec<String> = friends.chain(talks(&self.loud).then_some(&self.me)).cloned().collect();
        ids.sort();
        ids
    }

    /// True once: the microphone is on for 5 s and gave no sound at all.
    pub fn no_sound(&mut self) -> bool {
        let works = MIC.lock().unwrap().as_ref().is_none_or(|mic| mic.muted || mic.works);
        let tell = !works && !self.told && self.on_since.elapsed() > Duration::from_secs(5);
        self.told |= tell;
        tell
    }

    /// A row for the stats panel.
    pub fn stats(&self) -> (&'static str, String) {
        let levels = MIC.lock().unwrap().as_ref().map_or([0.0; 3], |mic| mic.levels);
        let [mic, speakers, sent] = levels.map(|level| 20.0 * (level / 32768.0).max(1e-5).log10());
        let connected = self.links.values().filter(|l| l.connected.load(Relaxed)).count();
        ("voice", format!("{connected} connected, microphone {mic:.0} dB, speakers {speakers:.0} dB, sent {sent:.0} dB"))
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.silence.abort();
        self.open.store(false, Relaxed);
        // Nothing goes out from here on. Closing the sound devices takes a while: not on the
        // room's thread, which the stream needs too.
        let mic = MIC.lock().unwrap().take();
        let speakers = SPEAKERS.lock().unwrap().take();
        let (links, factory) = (std::mem::take(&mut self.links), self.factory.clone());
        tokio::task::spawn_blocking(move || {
            // The devices first: if we join again at once, they would play into the new voice.
            let _one = DEVICES.lock().unwrap();
            factory.set_adm_recording_enabled(false);
            factory.set_adm_playout_enabled(false);
            drop((links, mic, speakers));
            factory.release_platform_adm();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::State;

    /// Sound like speech or music: noise with a changing loudness, cut into syllables.
    struct Sound {
        random: u32,
        low: f64,
        at: usize,
        /// Syllables a second.
        pace: f64,
    }

    impl Sound {
        fn new(seed: u32) -> Sound {
            Sound { random: seed, low: 0.0, at: 0, pace: 2.0 + f64::from(seed) * 0.7 }
        }

        fn next(&mut self) -> f64 {
            self.random = self.random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = f64::from(self.random >> 16) / 32768.0 - 1.0;
            self.low += (noise - self.low) * 0.3;
            self.at += 1;
            let syllable = (self.at as f64 / f64::from(RATE) * self.pace * std::f64::consts::TAU).sin().max(0.0);
            self.low * syllable * 9000.0
        }
    }

    /// A friend talks and a film plays. The microphone hears it `air` pieces after the engines
    /// handed it over. The film's copy comes `film_late` pieces after the friend's.
    /// Returns how much quieter the echo leaves us in the last 2 s, in dB.
    fn echo_left(sharing: bool, air: usize, film_late: usize) -> f64 {
        let (mut speakers, mut filter) = (Speakers::default(), Filter::new());
        let (mut friend, mut left, mut right) = (Sound::new(1), Sound::new(2), Sound::new(3));
        let wait = if sharing { SHARE_WAIT } else { 0 };
        let mut on_the_way: VecDeque<Vec<i16>> = (0..air).map(|_| vec![0; PIECE]).collect();
        let mut film_way: VecDeque<Vec<i16>> = (0..film_late).map(|_| vec![0; PIECE * 2]).collect();
        let (mut echo, mut sent) = (0.0, 0.0);
        const ALL: usize = 1500;
        for n in 0..ALL {
            let (mut voice, mut film, mut heard) = (Vec::new(), Vec::new(), Vec::new());
            for _ in 0..PIECE {
                let (v, l, r) = (friend.next(), left.next(), right.next());
                voice.push(v as i16);
                film.extend([l as i16, r as i16]);
                heard.push((0.35 * (v + l) + 0.15 * (v + r)) as i16); // the left speaker is nearer
            }
            speakers.friends.add(voice);
            film_way.push_back(film);
            speakers.film.add(film_way.pop_front().unwrap());
            on_the_way.push_back(heard);
            let heard = on_the_way.pop_front().unwrap();
            let loud = loudness(&heard);
            if let Some(piece) = filter.pass(heard, speakers.next(wait), wait)
                && n > ALL - 200
            {
                (echo, sent) = (echo + loud, sent + loudness(&piece));
            }
        }
        20.0 * (sent / echo).log10()
    }

    #[test]
    fn what_the_speakers_play_is_not_sent() {
        // Watching: the two engines are up to 20 ms apart. Sharing: the capture is late.
        let watching = [4, 8, 20].into_iter().flat_map(|air| [0, 1, 2].map(|late| (false, air, late)));
        let sharing = [4, 8, 20].into_iter().flat_map(|air| [2, 4, 6].map(|late| (true, air, late)));
        std::thread::scope(|scope| {
            let runs: Vec<_> = watching.chain(sharing).map(|(sharing, air, late)| ((sharing, air, late), scope.spawn(move || echo_left(sharing, air, late)))).collect();
            let results: Vec<_> = runs.into_iter().map(|(what, run)| (what, run.join().unwrap().round())).collect();
            println!("(sharing, air, film late), dB: {results:?}");
            assert!(results.iter().all(|(_, less)| *less < -35.0), "{results:?}");
        });
    }

    #[test]
    fn our_own_voice_is_sent() {
        // Alone, and over a film from our speakers that is as loud as we are.
        for film_loud in [0.0, 1.0] {
            let (mut filter, mut voice, mut film) = (Filter::new(), Sound::new(7), Sound::new(2));
            let (mut said, mut sent) = (0.0, 0.0);
            for n in 0..1500 {
                let (mut own, mut heard, mut speakers) = (Vec::new(), Vec::new(), vec![0; PIECE * HEARD]);
                for at in 0..PIECE {
                    let (v, f) = (voice.next(), film.next() * film_loud);
                    // The first 10 s: only the film.
                    own.push(if n < 1000 { 0 } else { v as i16 });
                    heard.push(own[at].saturating_add(f as i16));
                    speakers[at * HEARD + 1] = f as i16;
                }
                let out = filter.pass(heard, speakers, 0).unwrap();
                if n >= 1100 {
                    (said, sent) = (said + loudness(&own), sent + loudness(&out));
                }
            }
            println!("film {film_loud}: said {said:.0}, sent {sent:.0}");
            assert!(sent > said / 4.0);
        }
    }

    #[test]
    fn the_sign_plays_once_and_softly() {
        let play = |on: bool, since: Instant| {
            *SIGN.lock().unwrap() = Some(Sign { on, since, played: 0 });
            let mut all = Vec::new();
            for _ in 0..20 {
                let mut piece = vec![0; PIECE * 2];
                add_sign(&mut piece, 2, RATE);
                assert!(piece.chunks(2).all(|f| f[0] == f[1]));
                all.extend(piece.chunks(2).map(|f| f[0]));
            }
            assert!(SIGN.lock().unwrap().is_none());
            all
        };
        let (on, off) = (play(true, Instant::now()), play(false, Instant::now()));
        let crossings = |s: &[i16]| s.windows(2).filter(|w| (w[0] < 0) != (w[1] < 0)).count();
        let note = (NOTE * RATE as f32) as usize;
        assert!(crossings(&on[..note]) < crossings(&on[note..2 * note]));
        assert!(crossings(&off[..note]) > crossings(&off[note..2 * note]));
        for sound in [&on, &off] {
            assert!((1000..=2500).contains(sound.iter().max().unwrap()));
            assert!(sound.windows(2).all(|w| (w[0] - w[1]).abs() < 400), "a click");
            assert!(sound[2 * note + 1..].iter().all(|&s| s == 0));
        }
        let old = Instant::now() - Duration::from_secs(1);
        assert!(play(true, old).iter().all(|&s| s == 0));
    }

    #[test]
    fn a_queue_waits_and_never_grows() {
        let mut queue = Queue::default();
        let push = |queue: &mut Queue, n: i16| queue.add(vec![n]);
        // Sharing starts: nothing for 2 pieces, then all in order.
        let taken: Vec<_> = (0..5).map(|n| { push(&mut queue, n); queue.take(2, 0).map(|p| p[0]) }).collect();
        assert_eq!(taken, [None, None, Some(0), Some(1), Some(2)]);
        // Sharing ends: the old ones go.
        push(&mut queue, 5);
        assert_eq!((queue.take(0, 0), queue.0.len()), (Some(vec![5]), 0));
        // The speakers were faster, or the microphone was closed for a while.
        (0..100).for_each(|n| push(&mut queue, n));
        assert_eq!(queue.0.len(), Queue::MOST);
        assert_eq!((queue.take(0, 2), queue.0.len()), (Some(vec![97]), 2));
    }

    fn person(id: &str, voice: Option<bool>) -> User {
        User { id: id.into(), name: id.to_uppercase(), state: State { voice, ..State::default() } }
    }

    /// Without a sound device open: only who calls whom, and which number counts.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a sound device"]
    async fn links_follow_the_people() {
        let (outbox, mut out) = mpsc::unbounded_channel();
        let mut voice = Voice::new("m".into(), outbox).unwrap();
        let ids = |voice: &Voice| {
            let mut ids: Vec<_> = voice.links.iter().map(|(peer, l)| (peer.clone(), l.id)).collect();
            ids.sort();
            ids
        };
        let offer = |n: u64| json!({ "type": "offer", "voice": n, "sdp": "" });
        // z is after us: we call. a is before us: a calls. y is not in voice.
        let all = [person("a", Some(false)), person("m", Some(false)), person("y", None), person("z", Some(true))];
        voice.follow(&all);
        voice.follow(&all);
        let first = ids(&voice);
        assert_eq!((first.len(), first[0].0.as_str()), (1, "z"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let sent: Vec<_> = std::iter::from_fn(|| out.try_recv().ok()).filter(|(_, json)| json["type"] == "offer").collect();
        assert_eq!((sent.len(), sent[0].0.as_str(), sent[0].1["voice"].as_u64()), (1, "z", Some(first[0].1)));
        assert!(sent[0].1["link"].is_null());

        // Calls from those who may not: not in voice, not in the list, or the wrong way round.
        for from in ["y", "b", "z"] {
            voice.signal(from.into(), offer(100), &all);
        }
        assert_eq!(ids(&voice), first);
        voice.signal("a".into(), offer(7), &all);
        voice.signal("a".into(), offer(6), &all); // late
        assert_eq!(ids(&voice)[0], ("a".into(), 7));
        voice.signal("a".into(), offer(8), &all); // a tries again
        assert_eq!(ids(&voice)[0], ("a".into(), 8));

        // Missing from the list: nothing. z leaves voice and comes back at once: a new number.
        voice.follow(&[person("m", Some(false))]);
        assert!(voice.links.contains_key("z"));
        voice.follow(&[person("z", None)]);
        assert!(!voice.links.contains_key("z"));
        voice.follow(&all);
        assert!(voice.links["z"].id > first[0].1);
        // Lost: called again, but not at once.
        voice.links["z"].task.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        voice.follow(&all);
        assert!(!voice.links.contains_key("z"));
        *voice.called.get_mut("z").unwrap() -= CALL_AGAIN;
        voice.follow(&all);
        assert!(voice.links.contains_key("z"));
        voice.left("z");
        assert!(!voice.links.contains_key("z") && voice.called.is_empty());
    }

    /// Two friends, one engine each, no microphone: a sound goes both ways, in RED, and each sees the other talk.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a sound device"]
    async fn two_friends_hear_each_other() {
        let factories = [PeerConnectionFactory::default(), PeerConnectionFactory::default()];
        let sources = [(); 2].map(|_| NativeAudioSource::new(plain(), RATE, 1, 0));
        let tracks = [0, 1].map(|n| factories[n].create_audio_track("voice", sources[n].clone()));
        let ((to_b, mut for_b), (to_a, mut for_a)) = (mpsc::unbounded_channel(), mpsc::unbounded_channel());
        let a = Link::new(&factories[0], &tracks[0], "b".into(), 1, None, to_b).unwrap();
        let (_, offer) = for_b.recv().await.unwrap();
        let b = Link::new(&factories[1], &tracks[1], "a".into(), 1, Some(offer), to_a).unwrap();
        let (a_in, b_in) = (a.inbox.clone(), b.inbox.clone());
        tokio::spawn(async move { while let Some((_, json)) = for_a.recv().await { a_in.send(json).ok(); } });
        tokio::spawn(async move { while let Some((_, json)) = for_b.recv().await { b_in.send(json).ok(); } });
        let mut sound = [Sound::new(1), Sound::new(2)];
        let mut clock = tokio::time::interval(Duration::from_millis(10));
        for _ in 0..500 {
            clock.tick().await;
            for (source, sound) in sources.iter().zip(&mut sound) {
                let data: Vec<i16> = (0..PIECE).map(|_| (sound.next() * 0.5) as i16).collect();
                let frame = AudioFrame { data: data.into(), sample_rate: RATE, num_channels: 1, samples_per_channel: PIECE as u32 };
                source.capture_frame(&frame).now_or_never();
            }
        }
        for link in [&a, &b] {
            assert!(link.connected.load(Relaxed) && talks(&link.loud));
            let stats = link.pc.get_stats().await.unwrap();
            let size = stats.iter().find_map(|s| match s {
                RtcStats::OutboundRtp(o) => Some(o.sent.bytes_sent / o.sent.packets_sent),
                _ => None,
            });
            // About 97 without RED. The stats name only the codec inside it.
            assert!(size.unwrap() > 150, "no RED: {size:?} bytes in a packet");
        }
    }
}
