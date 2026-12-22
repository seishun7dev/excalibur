// Mac capture (ScreenCaptureKit): the chosen display, window or app, with its sound.

use std::ptr::NonNull;
use std::time::Instant;

use apple_cf::cv::CVPixelBuffer;
use objc2_core_foundation::CFRetained;
use screencapturekit::prelude::*;
use screencapturekit::screenshot_manager::SCScreenshotManager;
use screencapturekit::stream::delegate_trait::ErrorHandler;
use screencapturekit::stream::configuration::{SCStreamConfigurationPreset, color_matrix, color_space};

use super::*;
use crate::metrics;
use crate::model::{Audio, Source};

/// What to capture, chosen in the share picker. None: the main display.
static SOURCE: std::sync::Mutex<Option<(SCContentFilter, Pick)>> = std::sync::Mutex::new(None);

/// One card of the share picker: a display, a window or an app.
#[derive(Clone, PartialEq)]
pub struct Choice {
    pub name: String,
    pub detail: String,
    pick: Pick,
}

#[derive(Clone, Copy, PartialEq)]
enum Pick {
    Display(u32),
    Window(u32),
    App(i32),
}

/// What the share picker offers for one kind of source: displays, or the windows (and their
/// apps) that are on screen. This app's own windows are left out.
pub fn choices(source: Source) -> Vec<Choice> {
    let Ok(content) = SCShareableContent::get() else { return Vec::new() };
    if source == Source::Display {
        return content
            .displays()
            .iter()
            .enumerate()
            .map(|(i, d)| Choice {
                name: format!("Display {}", i + 1),
                detail: format!("{}×{}", d.width(), d.height()),
                pick: Pick::Display(d.display_id()),
            })
            .collect();
    }
    let ours = std::process::id() as i32;
    let mut list = Vec::new();
    for window in content.windows() {
        let size = window.frame().size;
        let Some(app) = window.owning_application() else { continue };
        // Layer 0: normal windows (not menu bar, Dock or overlays). Tiny ones are helpers.
        if !window.is_on_screen() || window.window_layer() != 0 || size.width < 100.0 || size.height < 100.0 {
            continue;
        }
        if app.process_id() == ours {
            continue;
        }
        let name = app.application_name();
        let choice = match source {
            Source::Window => Choice {
                name: window.title().filter(|title| !title.is_empty()).unwrap_or_else(|| name.clone()),
                detail: name,
                pick: Pick::Window(window.window_id()),
            },
            _ => Choice { name, detail: "All its windows".into(), pick: Pick::App(app.process_id()) },
        };
        if !list.contains(&choice) {
            list.push(choice);
        }
    }
    list
}

/// Makes `choice` the source of the next capture. An app is captured on the main display.
pub fn choose(choice: &Choice) -> Result<(), String> {
    let content = SCShareableContent::get().map_err(|e| format!("cannot list screens: {e:?}"))?;
    *SOURCE.lock().unwrap() = Some((filter(&content, choice)?, choice.pick));
    Ok(())
}

/// A whole display. Of this app only the main window: viewers do not see the sharer's bar
/// (overlay.rs), also when it opens later.
fn whole(content: &SCShareableContent, display: &SCDisplay) -> Result<SCContentFilter, String> {
    let ours = std::process::id() as i32;
    let (apps, windows) = (content.applications(), content.windows());
    let apps: Vec<_> = apps.iter().filter(|a| a.process_id() == ours).collect();
    let main = |w: &&SCWindow| w.owning_application().is_some_and(|a| a.process_id() == ours) && w.title().as_deref() == Some(crate::TITLE);
    let windows: Vec<_> = windows.iter().filter(main).collect();
    let filter = SCContentFilter::create().with_display(display).with_excluding_applications(&apps, &windows);
    filter.build().map_err(|e| format!("filter: {e:?}"))
}

fn filter(content: &SCShareableContent, choice: &Choice) -> Result<SCContentFilter, String> {
    let gone = || format!("{} is gone.", choice.name);
    let displays = content.displays();
    let builder = SCContentFilter::create();
    let builder = match choice.pick {
        Pick::Display(id) => {
            let display = displays.iter().find(|d| d.display_id() == id).ok_or_else(gone)?;
            return whole(content, display);
        }
        Pick::Window(id) => {
            let windows = content.windows();
            let window = windows.iter().find(|w| w.window_id() == id).ok_or_else(gone)?;
            builder.with_window(window)
        }
        Pick::App(pid) => {
            let apps = content.applications();
            let app = apps.iter().find(|a| a.process_id() == pid).ok_or_else(gone)?;
            // ponytail: main display only; an app on a second display needs that display here.
            let display = displays.first().ok_or("no display found")?;
            builder.with_display(display).with_including_applications(&[app], &[])
        }
    };
    builder.build().map_err(|e| format!("filter: {e:?}"))
}

/// The next capture shares a whole display: no single app to take the sound of.
pub fn shares_display() -> bool {
    matches!(*SOURCE.lock().unwrap(), None | Some((_, Pick::Display(_))))
}

/// A small picture of each choice, at most `limit` pixels, until `out` returns false.
pub fn pictures(choices: &[Choice], limit: (u32, u32), mut out: impl FnMut(usize, image::RgbaImage) -> bool) {
    let Ok(content) = SCShareableContent::get() else { return };
    for (i, choice) in choices.iter().enumerate() {
        // This thread has no autorelease pool of its own (see start_mapping_thread).
        let picture = objc2::rc::autoreleasepool(|_| picture(&filter(&content, choice).ok()?, limit));
        if let Some(picture) = picture
            && !out(i, picture)
        {
            return;
        }
    }
}

/// What `filter` shows now: blue, green, red, alpha (the order gpui draws).
fn picture(filter: &SCContentFilter, limit: (u32, u32)) -> Option<image::RgbaImage> {
    let size = filter.content_rect().size;
    let scale = (f64::from(limit.0) / size.width).min(f64::from(limit.1) / size.height);
    let (width, height) = ((size.width * scale).max(1.0) as u32, (size.height * scale).max(1.0) as u32);
    let config = SCStreamConfiguration::new()
        .with_width(width)
        .with_height(height)
        .with_pixel_format(PixelFormat::BGRA)
        .with_shows_cursor(false);
    let pixels = SCScreenshotManager::capture_sample_buffer(filter, &config).ok()?.pixel_buffer()?;
    let guard = pixels.lock_read_only().ok()?;
    let (row, base) = (guard.bytes_per_row(), guard.base_address());
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height as usize {
        // SAFETY: the locked buffer has `height` rows of `row` bytes, each at least width * 4.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(base.add(y * row), width as usize * 4) });
    }
    image::RgbaImage::from_raw(width, height, out)
}

/// One captured sound buffer (32-bit float; left and right in two buffers, or in one) as
/// 16-bit samples, left and right in turn.
fn audio_samples(sample: &CMSampleBuffer) -> Option<Vec<i16>> {
    let list = sample.audio_buffer_list().ok()?;
    let floats = |i: usize| -> Option<&[f32]> {
        let bytes = list.get(i)?.data();
        // SAFETY: ScreenCaptureKit sound is 32-bit float, 4-byte aligned.
        Some(unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast::<f32>(), bytes.len() / 4) })
    };
    let to_i16 = |x: f32| (x.clamp(-1.0, 1.0) * 32767.0) as i16;
    let out = match (list.num_buffers(), list.get(0)?.number_channels) {
        (2, _) => floats(0)?.iter().zip(floats(1)?).flat_map(|(l, r)| [to_i16(*l), to_i16(*r)]).collect(),
        (1, 2) => floats(0)?.iter().map(|x| to_i16(*x)).collect(),
        (1, 1) => floats(0)?.iter().flat_map(|x| [to_i16(*x); 2]).collect(),
        _ => return None,
    };
    Some(out)
}

/// One frame: a GPU-backed NV12 (420f) pixel buffer, and the time the capture callback got it
/// (for the delay stat). Capture makes these, and the decoder makes them too.
#[derive(Clone)]
pub struct Frame {
    pub pixels: CVPixelBuffer,
    pub captured_at: Instant,
}

impl Frame {
    /// The same buffer as the type gpui's `surface()` takes. Adds a reference, copies no pixels.
    pub fn surface(&self) -> CFRetained<objc2_core_video::CVPixelBuffer> {
        let ptr = NonNull::new(self.pixels.as_ptr().cast()).expect("pixel buffer is never null");
        // SAFETY: ptr is a live CVPixelBuffer owned by `self.pixels`. retain adds our own reference.
        unsafe { CFRetained::retain(ptr) }
    }
}

/// A running capture. Dropping it stops the stream.
pub struct Capture {
    stream: SCStream,
    /// System audio while one window or app is shared: a second stream of the whole display,
    /// for its sound only (a window's stream carries only its own app's sound).
    sound_stream: Option<SCStream>,
}

impl Capture {
    /// Captures the main display at full pixel size (see `pixel_size`) and `fps()`, and sends frames to `frames`.
    pub fn start(frames: async_channel::Sender<Frame>) -> Result<Self, String> {
        // HDR capture: normal capture cuts everything brighter than white to plain white, which
        // wipes out detail in HDR videos and photos (measured: petals went flat white).
        Self::start_with(frames.clone(), true).or_else(|e| {
            eprintln!("capture: HDR capture failed ({e}); using normal capture");
            Self::start_with(frames, false)
        })
    }

    fn start_with(frames: async_channel::Sender<Frame>, hdr: bool) -> Result<Self, String> {
        let content = SCShareableContent::get().map_err(|e| {
            eprintln!("capture: cannot list screens: {e:?}");
            if objc2_core_graphics::CGPreflightScreenCaptureAccess() {
                "macOS did not list the screens. Try again."
            } else {
                "macOS does not let this app record the screen. Allow it in System Settings → Privacy & Security → Screen & System Audio Recording, then open the app again."
            }
        })?;
        let display = content
            .displays()
            .into_iter()
            .next()
            .ok_or("no display found")?;
        let whole_display = || whole(&content, &display);
        let chosen = SOURCE.lock().unwrap();
        let main_display;
        let filter = match chosen.as_ref() {
            Some((filter, _)) => filter,
            None => {
                main_display = whole_display()?;
                &main_display
            }
        };
        // The chosen content's size in points (a window's size, or the display's).
        let rect = filter.content_rect();
        *SIZE.lock().unwrap() = pixel_size(
            (rect.size.width as u32, rect.size.height as u32),
            filter.point_pixel_scale(),
            TARGET_WIDTH.load(std::sync::atomic::Ordering::Relaxed),
        );
        // Sound: a display stream carries all sound, a window's or app's stream only its app's.
        let audio = *AUDIO.lock().unwrap();
        let shares_display = matches!(chosen.as_ref(), None | Some((_, Pick::Display(_))));
        let separate_sound = audio == Audio::System && !shares_display;
        // HDR: capture the screen's full brightness range as linear half-floats (1.0 = normal
        // white, HDR parts go higher), then hdr.rs maps it into the stream's range. Without
        // this, HDR photos and videos are cut off at white (pinks turn white, hues shift).
        // HDR: Apple's own HDR preset (10-bit, PQ). The earlier half-float "extended linear"
        // setup was cut off at white: measured, no value above 1.0 with a 6.95x HDR screen.
        let base = if hdr {
            SCStreamConfiguration::from_preset(SCStreamConfigurationPreset::CaptureHDRStreamLocalDisplay)
                .map_err(|e| format!("HDR preset: {e:?}"))?
        } else {
            SCStreamConfiguration::new()
        };
        let mut config = base
            .with_width(width())
            .with_height(height())
            .with_minimum_frame_interval(&CMTime::new(1, fps()))
            .with_queue_depth(5)
            .with_shows_cursor(true)
            .with_captures_audio(audio != Audio::Off && !separate_sound)
            .with_sample_rate(AUDIO_RATE as i32)
            .with_channel_count(AUDIO_CHANNELS as i32)
            // A viewer on this Mac would play the sound again: an echo.
            .with_excludes_current_process_audio(true);
        // HDR: captured frames go to a mapping thread first (raw), then on to `frames`.
        let mut to_mapper = None;
        if hdr {
            let mapper = crate::hdr::ToneMapper::new(width(), height())?;
            let (raw_tx, raw_rx) = async_channel::bounded::<Frame>(1);
            start_mapping_thread(mapper, raw_rx, frames.clone());
            to_mapper = Some(raw_tx);
        } else {
            config = config
                .with_pixel_format(PixelFormat::YCbCr_420f)
                // Standard colors (sRGB, BT.709), not the Mac screen's wider Display P3: other
                // screens show the colors as sRGB, so P3 numbers would look wrong there.
                .with_color_space_name(color_space::SRGB)
                .and_then(|config| config.with_color_matrix(color_matrix::ITU_R_709_2))
                .map_err(|_| "color settings".to_string())?;
        }

        let on_error = ErrorHandler::new(|e| {
            eprintln!("capture: {e}");
            system_event(SystemEvent::Stopped(
                "The shared window or screen closed, or macOS stopped the sharing.".into(),
            ));
        });
        let mut stream = SCStream::new_with_delegate(filter, &config, on_error)
            .map_err(|e| format!("stream: {e:?}"))?;
        stream
            .add_output_handler(
                // Runs on ScreenCaptureKit's queue: only hand the frame on, never wait here
                // (a slow callback makes macOS deliver fewer frames).
                move |sample: CMSampleBuffer, _kind: SCStreamOutputType| {
                    let Some(pixels) = sample.pixel_buffer() else {
                        return; // status frames (idle, blank) carry no pixels
                    };
                    let frame = Frame { pixels, captured_at: Instant::now() };
                    let target = to_mapper.as_ref().unwrap_or(&frames);
                    let replaced = matches!(target.force_send(frame), Ok(Some(_)));
                    metrics::frame_captured(replaced);
                },
                SCStreamOutputType::Screen,
            )
            .map_err(|e| format!("output handler: {e:?}"))?;
        stream
            .add_output_handler(on_sound, SCStreamOutputType::Audio)
            .map_err(|e| format!("audio handler: {e:?}"))?;
        stream
            .start_capture()
            .map_err(|e| format!("start capture: {e:?}"))?;
        let sound_stream = if separate_sound { Some(start_sound_only(&whole_display()?)?) } else { None };
        Ok(Self { stream, sound_stream })
    }
}

/// HDR: maps each captured frame into the stream's range (hdr.rs) on its own thread, so the
/// capture callback stays free. Ends when the capture stops.
fn start_mapping_thread(
    mut mapper: crate::hdr::ToneMapper,
    raw: async_channel::Receiver<Frame>,
    frames: async_channel::Sender<Frame>,
) {
    std::thread::spawn(move || {
        while let Ok(mut frame) = raw.recv_blocking() {
            // Nobody sees it: keep only the newest picture, not mapped. It is ready for the next
            // viewer, also when the screen stays still.
            while !wait_until_seen() {
                if raw.is_closed() {
                    return;
                }
            }
            while let Ok(newer) = raw.try_recv() {
                frame = newer;
            }
            let ptr = NonNull::new(frame.pixels.as_ptr().cast::<objc2_core_video::CVPixelBuffer>())
                .expect("pixel buffer is never null");
            let (began, captured_at) = (Instant::now(), frame.captured_at);
            // Core Image makes temporary objects that are freed only when an "autorelease
            // pool" ends. This thread has none of its own: without this pool, each captured
            // screen buffer stays in use, and after 5 of them macOS stops sending frames.
            // SAFETY: `frame` keeps the buffer alive for this call.
            let mapped = objc2::rc::autoreleasepool(|_| mapper.map(unsafe { ptr.as_ref() }));
            drop(frame);
            let Some(mapped) = mapped else { continue };
            metrics::hdr_mapped(began.elapsed(), mapper.headroom());
            if frames.force_send(Frame { pixels: mapped, captured_at }).is_err() {
                return;
            }
        }
    });
}

/// Runs `work` (a capture's start or stop) off the UI thread: ScreenCaptureKit answers slowly.
pub fn work<T: Send + 'static>(cx: &gpui::App, work: impl FnOnce() -> T + Send + 'static) -> gpui::Task<T> {
    cx.background_executor().spawn(async move { work() })
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stream.stop_capture().ok();
        if let Some(stream) = &self.sound_stream {
            stream.stop_capture().ok();
        }
    }
}

/// Captured sound goes to the network side (`set_audio_sink`). Runs on ScreenCaptureKit's queue.
fn on_sound(sample: CMSampleBuffer, _kind: SCStreamOutputType) {
    if let Some(sink) = AUDIO_SINK.lock().unwrap().as_ref()
        && let Some(samples) = audio_samples(&sample)
    {
        sink.try_send(samples).ok();
    }
}

/// A stream of the whole display for its sound only: a tiny picture once a second, unused.
fn start_sound_only(display: &SCContentFilter) -> Result<SCStream, String> {
    let config = SCStreamConfiguration::new()
        .with_width(2)
        .with_height(2)
        .with_minimum_frame_interval(&CMTime::new(1, 1))
        .with_captures_audio(true)
        .with_sample_rate(AUDIO_RATE as i32)
        .with_channel_count(AUDIO_CHANNELS as i32)
        .with_excludes_current_process_audio(true);
    let mut stream = SCStream::new(display, &config).map_err(|e| format!("sound stream: {e:?}"))?;
    stream
        .add_output_handler(|_: CMSampleBuffer, _: SCStreamOutputType| {}, SCStreamOutputType::Screen)
        .map_err(|e| format!("sound stream: {e:?}"))?;
    stream
        .add_output_handler(on_sound, SCStreamOutputType::Audio)
        .map_err(|e| format!("sound stream: {e:?}"))?;
    stream.start_capture().map_err(|e| format!("sound stream: {e:?}"))?;
    Ok(stream)
}

#[cfg(test)]
mod hdr_tests {
    use super::*;

    /// Source list: the first window and the first app it offers. Frames must arrive at the
    /// window's own size (both sides even, at most 4K wide). System audio is on, so the window
    /// share also starts the display's sound-only stream.
    #[test]
    #[ignore = "captures the real screen"]
    fn window_and_app_sources() {
        // A window filter needs the window server connection the app's UI opens; a test has none.
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGMainDisplayID() -> u32;
        }
        // SAFETY: no arguments; opens the connection as a side effect.
        unsafe { CGMainDisplayID() };
        set_audio(Audio::System);
        for source in [Source::Display, Source::Window, Source::App] {
            let list = choices(source);
            println!("{} choices, first {:?}", list.len(), list.first().map(|c| &c.name));
            let mut picture = None;
            pictures(&list[..1], (480, 270), |_, p| picture.replace(p).is_none());
            let (w, h) = picture.expect("a picture for the share picker").dimensions();
            assert!(w <= 480 && h <= 270 && (w == 480 || h == 270), "{w}x{h}");
            choose(list.first().expect("a choice")).expect("choose");
            let (tx, rx) = async_channel::bounded(1);
            let capture = Capture::start(tx).expect("capture");
            assert_eq!(source == Source::Window || source == Source::App, capture.sound_stream.is_some());
            let frame = rx.recv_blocking().expect("a frame");
            let (w, h) = (frame.pixels.width() as u32, frame.pixels.height() as u32);
            println!("  {w}x{h}, stream size {}x{}", width(), height());
            assert_eq!((w, h), (width(), height()));
            assert!(w % 2 == 0 && h % 2 == 0 && w <= 3840 && w >= 100);
            drop(capture);
        }
        *SOURCE.lock().unwrap() = None;
    }

    /// Captures the real screen with HDR on and checks frames arrive as normal 4:2:0 pictures.
    /// Needs the Screen Recording permission for the process running the test.
    #[test]
    #[ignore = "captures the real screen"]
    fn hdr_capture_gives_frames() {
        let (tx, rx) = async_channel::bounded(1);
        let capture = Capture::start(tx).expect("capture");
        let began = Instant::now();
        let mut count = 0;
        while began.elapsed().as_secs() < 2 {
            if let Ok(frame) = rx.recv_blocking() {
                count += 1;
                if count == 1 {
                    let lag = frame.captured_at.elapsed();
                    println!(
                        "first frame {}x{} format {:?} after {:?}",
                        frame.pixels.width(),
                        frame.pixels.height(),
                        frame.pixels.pixel_format().to_be_bytes().map(|b| b as char),
                        lag
                    );
                }
            }
        }
        drop(capture);
        println!("{count} frames in 2 s");
        assert!(count > 0);
    }

    /// Detail check on the real screen: one captured frame next to a macOS screenshot taken
    /// right after. Saves crops of both for viewing and prints a sharpness number for each
    /// (mean size of brightness changes between neighbouring pixels: lower = blurrier).
    #[test]
    #[ignore = "captures the real screen"]
    fn capture_vs_screenshot() {
        let out = std::env::var("STREAMER_TEST_OUT").unwrap_or_else(|_| "/tmp".into());
        let (tx, rx) = async_channel::bounded(1);
        let capture = Capture::start(tx).expect("capture");
        let mut frame = None;
        let began = Instant::now();
        while began.elapsed().as_millis() < 1500 {
            if let Ok(f) = rx.recv_blocking() {
                frame = Some(f);
            }
        }
        let shot_path = format!("{out}/shot.png");
        std::process::Command::new("screencapture").args(["-x", "-t", "png", &shot_path]).status().unwrap();
        // The screenshot comes in Display P3 colors; the stream uses sRGB. Convert it.
        std::process::Command::new("sips")
            .args(["-m", "/System/Library/ColorSync/Profiles/sRGB Profile.icc", &shot_path, "--out", &shot_path])
            .output()
            .unwrap();
        drop(capture);
        let frame = frame.expect("no frame");
        let (w, h) = (frame.pixels.width() as u32, frame.pixels.height() as u32);
        let captured = image::RgbImage::from_raw(w, h, crate::snapshot::rgb_from_420f(&frame.pixels).unwrap()).unwrap();
        let shot = image::open(&shot_path).expect("screenshot").to_rgb8();
        println!("captured {}x{}, screenshot {}x{}", w, h, shot.width(), shot.height());
        let sharpness = |img: &image::RgbImage| {
            let luma = |x: u32, y: u32| {
                let p = img.get_pixel(x, y);
                0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64
            };
            let mut sum = 0.0;
            let mut n = 0.0;
            for y in 0..img.height() - 1 {
                for x in 0..img.width() - 1 {
                    sum += (luma(x + 1, y) - luma(x, y)).abs() + (luma(x, y + 1) - luma(x, y)).abs();
                    n += 1.0;
                }
            }
            sum / n
        };
        println!("sharpness: captured {:.3}, screenshot {:.3}", sharpness(&captured), sharpness(&shot));
        let (cx, cy, cw, ch) = (w / 2 - 300, h / 2 - 200, 600, 400);
        image::imageops::crop_imm(&captured, cx, cy, cw, ch).to_image().save(format!("{out}/crop_captured.png")).unwrap();
        image::imageops::crop_imm(&shot, cx, cy, cw, ch).to_image().save(format!("{out}/crop_shot.png")).unwrap();
        captured.save(format!("{out}/captured.png")).unwrap();
        // Whole screen: average brightness and match (catches dimmed or shifted colors).
        let mean = |img: &image::RgbImage| img.as_raw().iter().map(|v| *v as f64).sum::<f64>() / img.as_raw().len() as f64;
        let mse = captured.as_raw().iter().zip(shot.as_raw()).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / shot.as_raw().len() as f64;
        println!("whole screen: mean captured {:.1}, screenshot {:.1}, PSNR {:.1} dB", mean(&captured), mean(&shot), 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10());
        // Bright area of the cherry-blossom/lantern scene (petals, lantern paper).
        let (rx, ry, rw, rh) = (1000, 300, 900, 500);
        let ca = image::imageops::crop_imm(&captured, rx, ry, rw, rh).to_image();
        let sa = image::imageops::crop_imm(&shot, rx, ry, rw, rh).to_image();
        let mse = ca.as_raw().iter().zip(sa.as_raw()).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / sa.as_raw().len() as f64;
        println!("bright area: mean captured {:.1}, screenshot {:.1}, PSNR {:.1} dB", mean(&ca), mean(&sa), 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10());
        // Normal page content (Chrome's left tab bar): must stay as it is.
        let cu = image::imageops::crop_imm(&captured, 20, 300, 440, 1200).to_image();
        let su = image::imageops::crop_imm(&shot, 20, 300, 440, 1200).to_image();
        let mse = cu.as_raw().iter().zip(su.as_raw()).map(|(a, b)| (*a as f64 - *b as f64).powi(2)).sum::<f64>() / su.as_raw().len() as f64;
        println!("page area: mean captured {:.1}, screenshot {:.1}, PSNR {:.1} dB", mean(&cu), mean(&su), 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10());
        ca.save(format!("{out}/area_captured.png")).unwrap();
        sa.save(format!("{out}/area_shot.png")).unwrap();
        let small = |img: &image::RgbImage| image::imageops::resize(img, 1008, 655, image::imageops::FilterType::Triangle);
        small(&captured).save(format!("{out}/small_captured.png")).unwrap();
        small(&shot).save(format!("{out}/small_shot.png")).unwrap();
    }

    /// The shared window closes: we hear about it. A capture we stop ourselves: no message.
    #[test]
    #[ignore = "captures a real window (it opens for a few seconds)"]
    fn a_closed_window_is_reported() {
        // A plain window of another process.
        const WINDOW: &str = r#"ObjC.import("Cocoa"); const app = $.NSApplication.sharedApplication;
            app.setActivationPolicy(0);
            const w = $.NSWindow.alloc.initWithContentRectStyleMaskBackingDefer($.NSMakeRect(200, 200, 400, 300), 1, 2, false);
            w.title = "streamer test window"; w.makeKeyAndOrderFront(null); app.run;"#;
        let mut window = std::process::Command::new("osascript")
            .args(["-l", "JavaScript", "-e", WINDOW])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Start macOS's window system in this process, as the real app does.
        objc2_core_graphics::CGMainDisplayID();
        let began = Instant::now();
        let shared = loop {
            // Not from `choices`: the window may open on another desktop than the one in view.
            let windows = SCShareableContent::get().unwrap().windows();
            let found = windows.into_iter().find(|w| w.title().is_some_and(|t| t == "streamer test window"));
            if found.is_some() || began.elapsed().as_secs() > 8 {
                break found;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        };
        let Some(shared) = shared else {
            window.kill().ok();
            panic!("the test window did not open");
        };
        let filter = SCContentFilter::create().with_window(&shared).build().unwrap();
        *SOURCE.lock().unwrap() = Some((filter, Pick::Window(shared.window_id())));
        let (stopped_tx, stopped) = async_channel::bounded(1);
        set_on_system_event(stopped_tx);
        let (tx, _frames) = async_channel::bounded(1);
        let start = || Capture::start(tx.clone()).expect("capture");

        drop(start());
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(stopped.try_recv().is_err(), "our own stop was reported");

        let _capture = start();
        std::thread::sleep(std::time::Duration::from_secs(1));
        window.kill().ok();
        window.wait().ok();
        std::thread::sleep(std::time::Duration::from_secs(3));
        *SOURCE.lock().unwrap() = None;
        assert!(matches!(stopped.try_recv(), Ok(SystemEvent::Stopped(_))), "the closed window was not reported");
    }
}
