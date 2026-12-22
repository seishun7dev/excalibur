// Live stats panel (tooling). Counters are global atomics, so any thread can bump them with
// no plumbing. `StatsView` reads them once per second and draws a small panel.
// Toggle the panel with Cmd-I.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use gpui::{Context, SharedString, Task, Window, div, prelude::*, px, rgb, rgba};

use crate::theme;

// --- Counters (bumped from any thread) ---

static CAPTURED: AtomicU64 = AtomicU64::new(0);
static REPLACED: AtomicU64 = AtomicU64::new(0);
static SHOWN: AtomicU64 = AtomicU64::new(0);
static DELAY_US_SUM: AtomicU64 = AtomicU64::new(0);
static DELAY_US_MAX: AtomicU64 = AtomicU64::new(0);
static ENCODED: AtomicU64 = AtomicU64::new(0);
static ENCODE_US_SUM: AtomicU64 = AtomicU64::new(0);
static ENCODED_BYTES: AtomicU64 = AtomicU64::new(0);
static KEYFRAMES: AtomicU64 = AtomicU64::new(0);
static DECODED: AtomicU64 = AtomicU64::new(0);
static DECODE_US_SUM: AtomicU64 = AtomicU64::new(0);
/// Which decoder the viewer uses, for example "hardware: NVIDIA GeForce RTX 3060".
static DECODER: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Where the viewer's decode time goes (Windows hardware decoder).
static DECODER_DETAIL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Numbers from Google's WebRTC engine (lk.rs), as label and value.
static WEBRTC: std::sync::Mutex<Vec<(&'static str, String)>> = std::sync::Mutex::new(Vec::new());
/// Stats lines in the terminal: off until the "Logs" button turns them on.
pub static LOGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The panel is on screen.
pub static PANEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Somebody reads the numbers: the panel or the terminal.
pub fn wanted() -> bool {
    PANEL.load(Relaxed) || LOGS.load(Relaxed)
}

static RECEIVED: AtomicU64 = AtomicU64::new(0);
/// Freezes the viewer sees: gaps between shown pictures over FREEZE (a still screen still gets
/// 10 pictures a second), and their total time.
static FREEZES: AtomicU64 = AtomicU64::new(0);
static FROZEN_US: AtomicU64 = AtomicU64::new(0);
static LAST_SHOWN: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
const FREEZE: Duration = Duration::from_millis(200);
static RECEIVED_BYTES: AtomicU64 = AtomicU64::new(0);

/// The capture callback got a frame. `replaced` is true when it pushed out an unread frame
/// (the UI was too slow to take it).
pub fn frame_captured(replaced: bool) {
    CAPTURED.fetch_add(1, Relaxed);
    if replaced {
        REPLACED.fetch_add(1, Relaxed);
    }
}

/// A frame reached the UI thread. `captured_at` is when the capture callback got it.
pub fn frame_shown(captured_at: Instant) {
    let us = captured_at.elapsed().as_micros() as u64;
    let now = Instant::now();
    if let Some(gap) = LAST_SHOWN.lock().unwrap().replace(now).map(|last| now - last)
        && gap > FREEZE
    {
        FREEZES.fetch_add(1, Relaxed);
        FROZEN_US.fetch_add(gap.as_micros() as u64, Relaxed);
    }
    SHOWN.fetch_add(1, Relaxed);
    DELAY_US_SUM.fetch_add(us, Relaxed);
    DELAY_US_MAX.fetch_max(us, Relaxed);
}

/// A new picture view starts: the gap since the last view's picture is no freeze.
pub fn view_started() {
    GLOW_US.store(0, Relaxed);
    *LAST_SHOWN.lock().unwrap() = None;
}

/// Our encoder: frames encoded, and microseconds spent, since the app started.
pub fn own_encode() -> (u64, u64) {
    (ENCODED.load(Relaxed), ENCODE_US_SUM.load(Relaxed))
}

/// The encoder made one packet of `bytes` bytes in `took`.
pub fn frame_encoded(took: Duration, bytes: usize, keyframe: bool) {
    ENCODED.fetch_add(1, Relaxed);
    ENCODE_US_SUM.fetch_add(took.as_micros() as u64, Relaxed);
    ENCODED_BYTES.fetch_add(bytes as u64, Relaxed);
    if keyframe {
        KEYFRAMES.fetch_add(1, Relaxed);
    }
}

/// HDR capture: how much brighter than normal white the screen shows now (bits of an f64).
static HDR_HEADROOM: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// HDR mapping time of the last frame, in microseconds.
static HDR_MAP_US: AtomicU64 = AtomicU64::new(0);

/// Video glow: time of the last look at the picture's edges, in microseconds.
static GLOW_US: AtomicU64 = AtomicU64::new(0);

pub fn glow_took(took: Duration) {
    GLOW_US.store(took.as_micros() as u64, Relaxed);
}

/// HDR capture: one frame mapped into the stream's range.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn hdr_mapped(took: Duration, headroom: f64) {
    HDR_HEADROOM.store(headroom.to_bits(), Relaxed);
    HDR_MAP_US.store(took.as_micros() as u64, Relaxed);
}

/// The viewer's decoder says what it is (Windows).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn set_decoder(name: String) {
    *DECODER.lock().unwrap() = name;
}

/// The Windows decoder reports where its time went for the last picture.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn set_decoder_detail(text: String) {
    *DECODER_DETAIL.lock().unwrap() = text;
}

/// The engine's latest numbers (empty when no session).
pub fn set_webrtc(rows: Vec<(&'static str, String)>) {
    *WEBRTC.lock().unwrap() = rows;
}

#[cfg(test)]
pub fn webrtc() -> Vec<(&'static str, String)> {
    WEBRTC.lock().unwrap().clone()
}

/// The viewer got one whole frame of `bytes` bytes from the network.
pub fn frame_received(bytes: usize) {
    RECEIVED.fetch_add(1, Relaxed);
    RECEIVED_BYTES.fetch_add(bytes as u64, Relaxed);
}

/// The decoder turned one packet back into a picture in `took` (Windows).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn frame_decoded(took: Duration) {
    DECODED.fetch_add(1, Relaxed);
    DECODE_US_SUM.fetch_add(took.as_micros() as u64, Relaxed);
}

// --- Process stats (CPU, memory) ---

/// Total CPU time (user + system) this process used so far.
#[cfg(target_os = "macos")]
fn cpu_time() -> Duration {
    // SAFETY: getrusage writes into the zeroed struct we pass.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(usage.ru_utime) + tv(usage.ru_stime)
}

/// Physical footprint in bytes: the "Memory" column of Activity Monitor.
#[cfg(target_os = "macos")]
fn memory_bytes() -> u64 {
    // SAFETY: proc_pid_rusage fills the zeroed rusage_info_v2 we pass for our own pid.
    unsafe {
        let mut info: libc::rusage_info_v2 = std::mem::zeroed();
        let ok = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2).cast(),
        );
        if ok == 0 { info.ri_phys_footprint } else { 0 }
    }
}

// Windows: from the win-media crate (it holds the app's Windows-only code).
#[cfg(windows)]
fn cpu_time() -> Duration {
    win_media::process::cpu_time()
}
#[cfg(windows)]
fn memory_bytes() -> u64 {
    win_media::process::memory_bytes()
}

// Other systems: not measured. The rows show 0.
#[cfg(not(any(target_os = "macos", windows)))]
fn cpu_time() -> Duration {
    Duration::ZERO
}
#[cfg(not(any(target_os = "macos", windows)))]
fn memory_bytes() -> u64 {
    0
}

// --- One sample per second ---

#[derive(Default)]
struct Sample {
    capture_fps: f64,
    shown_fps: f64,
    freezes: u64,
    frozen_ms: f64,
    replaced_per_s: f64,
    delay_avg_ms: f64,
    delay_max_ms: f64,
    cpu_percent: f64,
    memory_mb: f64,
    encode_avg_ms: f64,
    decode_avg_ms: f64,
    bitrate_mbps: f64,
    keyframes_per_s: f64,
    received_fps: f64,
    received_mbps: f64,
}

struct Totals {
    at: Instant,
    cpu: Duration,
    captured: u64,
    replaced: u64,
    shown: u64,
    freezes: u64,
    frozen_us: u64,
    delay_us: u64,
    encoded: u64,
    encode_us: u64,
    encoded_bytes: u64,
    keyframes: u64,
    decoded: u64,
    decode_us: u64,
    received: u64,
    received_bytes: u64,
}

impl Totals {
    fn now() -> Self {
        Self {
            at: Instant::now(),
            cpu: cpu_time(),
            captured: CAPTURED.load(Relaxed),
            replaced: REPLACED.load(Relaxed),
            shown: SHOWN.load(Relaxed),
            freezes: FREEZES.load(Relaxed),
            frozen_us: FROZEN_US.load(Relaxed),
            delay_us: DELAY_US_SUM.load(Relaxed),
            encoded: ENCODED.load(Relaxed),
            encode_us: ENCODE_US_SUM.load(Relaxed),
            encoded_bytes: ENCODED_BYTES.load(Relaxed),
            keyframes: KEYFRAMES.load(Relaxed),
            decoded: DECODED.load(Relaxed),
            decode_us: DECODE_US_SUM.load(Relaxed),
            received: RECEIVED.load(Relaxed),
            received_bytes: RECEIVED_BYTES.load(Relaxed),
        }
    }

    fn sample_since(&self, old: &Totals) -> Sample {
        let secs = (self.at - old.at).as_secs_f64().max(0.001);
        let shown = self.shown - old.shown;
        Sample {
            capture_fps: (self.captured - old.captured) as f64 / secs,
            shown_fps: shown as f64 / secs,
            freezes: self.freezes - old.freezes,
            frozen_ms: (self.frozen_us - old.frozen_us) as f64 / 1000.0,
            replaced_per_s: (self.replaced - old.replaced) as f64 / secs,
            delay_avg_ms: if shown > 0 {
                (self.delay_us - old.delay_us) as f64 / shown as f64 / 1000.0
            } else {
                0.0
            },
            delay_max_ms: DELAY_US_MAX.swap(0, Relaxed) as f64 / 1000.0,
            cpu_percent: (self.cpu - old.cpu).as_secs_f64() / secs * 100.0,
            memory_mb: memory_bytes() as f64 / 1_048_576.0,
            encode_avg_ms: avg_ms(self.encode_us - old.encode_us, self.encoded - old.encoded),
            decode_avg_ms: avg_ms(self.decode_us - old.decode_us, self.decoded - old.decoded),
            bitrate_mbps: (self.encoded_bytes - old.encoded_bytes) as f64 * 8.0 / secs / 1e6,
            keyframes_per_s: (self.keyframes - old.keyframes) as f64 / secs,
            received_fps: (self.received - old.received) as f64 / secs,
            received_mbps: (self.received_bytes - old.received_bytes) as f64 * 8.0 / secs / 1e6,
        }
    }
}

/// One line per second in the terminal, with the numbers that matter most.
fn log_line(s: &Sample) {
    if !LOGS.load(Relaxed) {
        return;
    }
    let webrtc = WEBRTC.lock().unwrap().clone();
    if !webrtc.is_empty() {
        // Only what applies to this machine: capture when sharing, our decoder when watching.
        let mut parts = Vec::new();
        if s.capture_fps > 0.0 {
            parts.push(format!("capture {:.0} fps", s.capture_fps));
            let headroom = f64::from_bits(HDR_HEADROOM.load(Relaxed));
            if headroom > 0.0 {
                let map_ms = HDR_MAP_US.load(Relaxed) as f64 / 1000.0;
                parts.push(format!("HDR range {headroom:.1}x white, map {map_ms:.1} ms"));
            }
        }
        parts.push(format!("shown {:.0} fps", s.shown_fps));
        parts.push(format!("freezes {} ({:.0} ms)", s.freezes, s.frozen_ms));
        parts.extend(webrtc.iter().map(|(label, value)| format!("{label} {value}")));
        if s.received_fps > 0.0 {
            parts.push(format!(
                "our decoder: {:.0} fps, {:.1} ms ({}), {}",
                s.received_fps,
                s.decode_avg_ms,
                DECODER_DETAIL.lock().unwrap(),
                DECODER.lock().unwrap()
            ));
        }
        parts.push(format!("cpu {:.0}%", s.cpu_percent));
        eprintln!("[stats:{}] {}", version(), parts.join(" | "));
        return;
    }
    // Nothing happens on the Home screen: stay quiet.
    if s.capture_fps == 0.0 && s.received_fps == 0.0 && s.shown_fps == 0.0 {
        return;
    }
    eprintln!(
        "[stats:{}] capture {:.0} fps | received {:.0} fps {:.2} Mbps | shown {:.0} fps | \
         encode {:.1} ms | decode {:.1} ms ({}) | decoder: {} | cpu {:.0}%",
        version(),
        s.capture_fps,
        s.received_fps,
        s.received_mbps,
        s.shown_fps,
        s.encode_avg_ms,
        s.decode_avg_ms,
        DECODER_DETAIL.lock().unwrap(),
        DECODER.lock().unwrap(),
        s.cpu_percent,
    );
}

fn avg_ms(total_us: u64, count: u64) -> f64 {
    if count > 0 { total_us as f64 / count as f64 / 1000.0 } else { 0.0 }
}

// --- The panel ---

pub struct StatsView {
    sample: Sample,
    _task: Task<()>,
}

impl StatsView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let task = cx.spawn(async move |this, cx| {
            let mut last = Totals::now();
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let now = Totals::now();
                let sample = now.sample_since(&last);
                last = now;
                log_line(&sample);
                if this
                    .update(cx, |view, cx| {
                        view.sample = sample;
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            sample: Sample::default(),
            _task: task,
        }
    }
}

/// A small heading inside the panel.
fn section(title: &'static str) -> impl IntoElement {
    div().mt_1().text_color(rgb(theme::TEXT_MUTE)).child(title)
}

fn row(label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex()
        .justify_between()
        .gap_4()
        .child(div().flex_none().text_color(rgb(theme::TEXT_DIM)).child(label))
        // Long values (decoder errors) wrap onto more lines instead of being cut off.
        .child(div().min_w_0().text_right().child(SharedString::from(value)))
}

impl Render for StatsView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.sample;
        let webrtc = WEBRTC.lock().unwrap().clone();
        let engine = !webrtc.is_empty();
        // With the WebRTC engine, its own numbers replace our sending and receiving rows.
        let hosting = !engine && (s.capture_fps > 0.0 || s.encode_avg_ms > 0.0);
        // Our own decoder (Windows, or the hand-off): its rows stay next to the engine's.
        let viewing = s.received_fps > 0.0 || s.decode_avg_ms > 0.0;
        let detail = DECODER_DETAIL.lock().unwrap().clone();
        let draws = window.frame_duration_snapshot().draw_duration_histogram;
        let draw_mean = if !draws.is_empty() {
            draws.mean() / 1e6
        } else {
            0.0
        };
        let draw_p99 = if !draws.is_empty() {
            draws.value_at_quantile(0.99) as f64 / 1e6
        } else {
            0.0
        };

        div()
            .id("stats")
            .absolute()
            .top_2()
            .right_2()
            .w(px(480.))
            .p_2()
            .rounded_md()
            .bg(rgba(0x000000c0))
            .font_family(theme::FONT_MONO)
            .text_xs()
            .text_color(rgb(theme::TEXT))
            // Rows for this machine's role only: a host captures and encodes, a viewer
            // receives and decodes. A row that cannot apply would only show 0.
            .when(hosting, |panel| {
                panel
                    .child(section("sending"))
                    .child(row("capture fps", format!("{:.1}", s.capture_fps)))
                    .child(row("dropped / s", format!("{:.1}", s.replaced_per_s)))
                    .child(row("encode avg", format!("{:.1} ms", s.encode_avg_ms)))
                    .child(row("bitrate", format!("{:.2} Mbps", s.bitrate_mbps)))
                    .child(row("keyframes / s", format!("{:.1}", s.keyframes_per_s)))
            })
            .when(viewing, |panel| {
                panel
                    .child(section("receiving"))
                    .child(row("received fps", format!("{:.1}", s.received_fps)))
                    .child(row("received", format!("{:.2} Mbps", s.received_mbps)))
                    .child(row("decode avg", format!("{:.1} ms", s.decode_avg_ms)))
                    .child(row("decoder", DECODER.lock().unwrap().clone()))
                    .when(!detail.is_empty(), |panel| panel.child(row("decode parts", detail)))
            })
            .when(engine, |panel| {
                let panel = panel
                    .child(section("network (Chrome's WebRTC engine)"))
                    .when(s.capture_fps > 0.0, |panel| {
                        panel.child(row("capture fps", format!("{:.1}", s.capture_fps)))
                    });
                webrtc.into_iter().fold(panel, |panel, (label, value)| panel.child(row(label, value)))
            })
            .child(section("screen"))
            .child(row("ui fps", format!("{:.1}", s.shown_fps)))
            .child(row(
                "frame→screen avg/max",
                format!("{:.1} / {:.1} ms", s.delay_avg_ms, s.delay_max_ms),
            ))
            .child(row("draw mean / p99", format!("{draw_mean:.2} / {draw_p99:.2} ms")))
            .when(GLOW_US.load(Relaxed) > 0, |panel| {
                panel.child(row("video glow, 20 a second", format!("{:.2} ms", GLOW_US.load(Relaxed) as f64 / 1e3)))
            })
            .child(section("this app"))
            .child(row("cpu", format!("{:.0} % of 1 core", s.cpu_percent)))
            .child(row("memory", format!("{:.0} MB", s.memory_mb)))
            .when(!hosting && !viewing && !engine, |panel| {
                panel.child(section("Share or join to see video numbers"))
            })
    }
}

/// The app version for the stats line, for example "0.1" (from Cargo.toml).
fn version() -> &'static str {
    let full = env!("CARGO_PKG_VERSION");
    match full.rfind('.') {
        Some(at) => &full[..at],
        None => full,
    }
}
