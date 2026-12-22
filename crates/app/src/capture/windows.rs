// Windows capture (crate win-media): the chosen display or window, and the sound of the PC or of
// the window's program.

use std::sync::Mutex;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

use win_media::capture as screen;

use super::*;
use crate::model::Source;

/// Chosen in the share picker. None: the main display.
static TARGET: Mutex<Option<screen::Target>> = Mutex::new(None);

/// One card of the share picker: a display or a window.
#[derive(Clone)]
pub struct Choice {
    pub name: String,
    pub detail: String,
    target: screen::Target,
}

/// The displays, or the windows on screen.
pub fn choices(source: Source) -> Vec<Choice> {
    match source {
        Source::Display => screen::displays()
            .into_iter()
            .enumerate()
            .map(|(i, (handle, width, height))| Choice {
                name: format!("Display {}", i + 1),
                detail: format!("{width}×{height}"),
                target: screen::Target::Display(handle),
            })
            .collect(),
        _ => win_media::picker::windows()
            .into_iter()
            .map(|w| Choice { name: w.title, detail: w.app, target: screen::Target::Window(w.handle) })
            .collect(),
    }
}

/// A small picture of each choice, at most `limit` pixels, until `out` returns false.
pub fn pictures(choices: &[Choice], limit: (u32, u32), mut out: impl FnMut(usize, image::RgbaImage) -> bool) {
    for (i, choice) in choices.iter().enumerate() {
        let picture = win_media::picker::picture(choice.target, limit);
        if let Some(picture) = picture.and_then(|(w, h, bgra)| image::RgbaImage::from_raw(w, h, bgra))
            && !out(i, picture)
        {
            return;
        }
    }
}

/// The next capture shares a whole display: no single app to take the sound of.
pub fn shares_display() -> bool {
    !matches!(*TARGET.lock().unwrap(), Some(screen::Target::Window(_)))
}

/// Makes `choice` the source of the next capture.
pub fn choose(choice: &Choice) -> Result<(), String> {
    screen::size(choice.target).map_err(|_| format!("{} is gone.", choice.name))?;
    *TARGET.lock().unwrap() = Some(choice.target);
    Ok(())
}

/// One frame: an NV12 GPU texture at the stream size, and the time the capture got it.
#[derive(Clone)]
pub struct Frame {
    pub pixels: win_media::Texture,
    /// The host's own preview of it, for the view (frame_view.rs).
    pub preview: win_media::SharedPicture,
    pub captured_at: Instant,
}

/// Runs `work` (a capture's start or stop) on the UI thread, which has the message loop.
// ponytail: whether Windows reports a closed window to a thread without one is not known; if it
// does, this can run in the background as on the Mac.
pub fn work<T: Send + 'static>(_: &gpui::App, work: impl FnOnce() -> T + Send + 'static) -> gpui::Task<T> {
    gpui::Task::ready(work())
}

/// A running capture. Dropping it stops the picture and the sound.
pub struct Capture {
    _screen: screen::Capture,
    _sound: Option<win_media::audio::Loopback>,
}

impl Capture {
    /// Captures the chosen display or window at its pixel size (or the Quality picker's width) and `fps()`,
    /// and sends frames to `frames`. The chosen sound goes to the sound sink.
    pub fn start(frames: async_channel::Sender<Frame>) -> Result<Self, String> {
        let target = TARGET.lock().unwrap().unwrap_or_else(|| screen::Target::Display(screen::main_display()));
        let pixels = screen::size(target)?;
        *SIZE.lock().unwrap() = pixel_size(pixels, 1.0, TARGET_WIDTH.load(Relaxed));
        let running = screen::Capture::start(target, (width(), height()), fps() as u32, move |picture| {
            crate::metrics::frame_captured(false);
            let frame = Frame { pixels: picture.nv12, preview: picture.preview, captured_at: picture.captured_at };
            frames.force_send(frame).ok();
        }, |event| {
            system_event(match event {
                screen::Event::Closed => SystemEvent::Stopped("The shared window or screen closed.".into()),
                screen::Event::Resized => SystemEvent::Changed,
            })
        })?;
        let to_sink = |samples| {
            if let Some(sink) = AUDIO_SINK.lock().unwrap().as_ref() {
                sink.try_send(samples).ok();
            }
        };
        use win_media::audio::Of;
        let audio = *AUDIO.lock().unwrap();
        let sound = match (audio, target) {
            (Audio::Off, _) => None,
            // Never all the PC's sound instead: the user chose to keep the rest private.
            (Audio::App, screen::Target::Window(window)) => {
                Some(win_media::audio::Loopback::start(Of::Program(win_media::picker::process(window)), to_sink)?)
            }
            // No sound (no speakers, or Windows refuses) still shares the screen.
            // Without this app: it plays the friends' voices, and they would hear themselves.
            _ => win_media::audio::Loopback::start(Of::AllBut(std::process::id()), to_sink)
                .or_else(|e| {
                    eprintln!("{e}");
                    system_event(SystemEvent::Note("This Windows cannot leave Excalibur out of the shared sound. In voice, friends may hear themselves.".into()));
                    win_media::audio::Loopback::start(Of::All, to_sink)
                })
                .map_err(|e| eprintln!("{e}"))
                .ok(),
        };
        Ok(Capture { _screen: running, _sound: sound })
    }
}
