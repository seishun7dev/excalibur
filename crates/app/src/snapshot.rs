// "Save frame": writes the current picture to a PNG file on the Desktop, at full stream size.
// Host (Mac): the captured frame, exactly as it goes into the encoder ("sent").
// Viewer (Windows): the decoded frame, before any scaling for the window ("received").
// The two files can then be compared pixel for pixel.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

static WANTED: AtomicBool = AtomicBool::new(false);

/// The button: save the next frame.
pub fn request() {
    WANTED.store(true, Relaxed);
}

/// True once per button press.
pub fn take_request() -> bool {
    WANTED.swap(false, Relaxed)
}

fn desktop() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).unwrap_or_default();
    let desktop = PathBuf::from(home).join("Desktop");
    if desktop.is_dir() { desktop } else { std::env::temp_dir() }
}

/// Saves RGB pixels as `streamer-<kind>-<time>.png` on the Desktop, on its own thread.
fn save_rgb(kind: &'static str, width: u32, height: u32, rgb: Vec<u8>) {
    std::thread::spawn(move || {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let path = desktop().join(format!("streamer-{kind}-{width}x{height}-{seconds}.png"));
        match image::RgbImage::from_raw(width, height, rgb).map(|img| img.save(&path)) {
            Some(Ok(())) => eprintln!("[save frame] saved {}", path.display()),
            Some(Err(e)) => eprintln!("[save frame] cannot save {}: {e}", path.display()),
            None => eprintln!("[save frame] wrong picture size"),
        }
    });
}

/// Viewer (Windows): BGRA pixels from the decoder.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn save_bgra(kind: &'static str, width: u32, height: u32, bgra: &[u8]) {
    let rgb = bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect();
    save_rgb(kind, width, height, rgb);
}

/// Host (Mac): a 4:2:0 frame (420f: full range, BT.709).
#[cfg(target_os = "macos")]
pub fn save_420f(kind: &'static str, pixels: &apple_cf::cv::CVPixelBuffer) {
    if let Some(rgb) = rgb_from_420f(pixels) {
        save_rgb(kind, pixels.width() as u32, pixels.height() as u32, rgb);
    }
}

/// A 4:2:0 frame (420f: full range, BT.709) as RGB bytes.
#[cfg(target_os = "macos")]
pub fn rgb_from_420f(pixels: &apple_cf::cv::CVPixelBuffer) -> Option<Vec<u8>> {
    with_420f(pixels, |width, height, rgb| {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| rgb(x, y).map(|c| c.round().clamp(0.0, 255.0) as u8))
            .collect()
    })
}

/// Locks a 420f frame and gives `read` its size and a function for the color (red, green,
/// blue, about 0 to 255) of one pixel.
#[cfg(target_os = "macos")]
pub fn with_420f<T>(
    pixels: &apple_cf::cv::CVPixelBuffer,
    read: impl FnOnce(usize, usize, &dyn Fn(usize, usize) -> [f32; 3]) -> T,
) -> Option<T> {
    let Ok(guard) = pixels.lock_read_only() else { return None };
    let (width, height) = (pixels.width(), pixels.height());
    let (Some(luma), Some(chroma)) = (guard.base_address_of_plane(0), guard.base_address_of_plane(1)) else {
        return None;
    };
    let (luma_row, chroma_row) = (guard.bytes_per_row_of_plane(0), guard.bytes_per_row_of_plane(1));
    Some(read(width, height, &|x, y| {
        assert!(x < width && y < height);
        // SAFETY: inside the locked planes.
        let (l, u, v) = unsafe {
            let at = (y / 2) * chroma_row + (x / 2) * 2;
            (
                *luma.add(y * luma_row + x) as f32,
                *chroma.add(at) as f32 - 128.0,
                *chroma.add(at + 1) as f32 - 128.0,
            )
        };
        // BT.709 full range.
        [l + 1.5748 * v, l - 0.1873 * u - 0.4681 * v, l + 1.8556 * u]
    }))
}
