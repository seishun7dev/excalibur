// Colors, fonts and the type scale, taken from the web page's style.css (the "Excalibur" theme).
// Values with 8 hex digits are RRGGBBAA, for `rgba`. Values with 6 digits are for `rgb`.

pub const BG: u32 = 0x16140f;
/// The top of the page with the background glow on.
pub const BG_WARM: u32 = 0x241d14;
pub const BG_VIDEO: u32 = 0x0a0a0c;
pub const SURFACE: u32 = 0x22201b;
/// The sound card.
pub const CARD: u32 = 0x2c251b;
pub const TEXT: u32 = 0xf4ecdf;
pub const TEXT_DIM: u32 = 0x9a907f;
pub const TEXT_MUTE: u32 = 0x948978;
/// Dim text on the amber boxes: TEXT_DIM is too dark there (contrast 3.9, wanted 4.5).
pub const TEXT_ON_AMBER: u32 = 0xb5aa98;
pub const ACCENT: u32 = 0xe6a35f;
pub const ACCENT_HI: u32 = 0xf0b370;
pub const ACCENT_DARK_TEXT: u32 = 0x1a1612;
pub const VOICE: u32 = 0x7ec8a4;
/// The microphone's button on the sound card: its color, brighter while we talk, and its light.
pub const VOICE_SUB: u32 = 0x7ec8a41f;
pub const VOICE_HI: u32 = 0x7ec8a42e;
pub const VOICE_LIGHT: u32 = 0x7ec8a466;
pub const DANGER: u32 = 0xe07b6a;

pub const ACCENT_SUB: u32 = 0xe6a35f24;
pub const ACCENT_RING: u32 = 0xe6a35f52;
/// Background glow: soft amber light around the welcome card and the video.
pub const GLOW: u32 = 0xe6a35f2e;
/// The light around the streamer in the people list.
pub const LAMP: u32 = 0xe6a35fb0;
pub const DANGER_SUB: u32 = 0xe07b6a1f;
pub const DANGER_RING: u32 = 0xe07b6a52;
/// Pencil lines (sketch.rs): on dark, on the amber button, for the chosen option, on red.
pub const SKETCH: u32 = 0xfff0dc59;
pub const SKETCH_LIGHT: u32 = 0xffe2bdcc;
pub const SKETCH_AMBER: u32 = 0xe6a35fcc;
pub const SKETCH_RED: u32 = 0xe07b6ab3;
pub const SKETCH_GREEN: u32 = 0x7ec8a4b3;
pub const BORDER: u32 = 0xfff0dc14;
pub const BORDER_HI: u32 = 0xfff0dc2e;
pub const FIELD: u32 = 0x00000040;
pub const HOVER: u32 = 0xffffff0a;

// Fonts: built into the app (assets/fonts, OFL licence), so both systems look the same and
// the app never fetches them.
pub const FONT_UI: &str = "Inter";
pub const FONT_BRAND: &str = "Instrument Serif";
pub const FONT_MONO: &str = "JetBrains Mono";

/// Loads the fonts. Call once at start, before the first window.
pub fn load_fonts(cx: &gpui::App) {
    let fonts = [
        include_bytes!("../assets/fonts/Inter.ttf").as_slice(),
        // Weight 600 of the file above, computed from it: on Mac, gpui takes one weight from each file.
        include_bytes!("../assets/fonts/Inter-SemiBold.ttf").as_slice(),
        include_bytes!("../assets/fonts/InstrumentSerif-Regular.ttf").as_slice(),
        include_bytes!("../assets/fonts/JetBrainsMono.ttf").as_slice(),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts.map(std::borrow::Cow::Borrowed).to_vec()) {
        eprintln!("fonts: {error}");
    }
}

// Type scale in pixels (the web page's sizes). Screens use only these.
/// The welcome title.
pub const SIZE_DISPLAY: f32 = 44.;
/// An emoji that floats over the video.
pub const SIZE_REACTION: f32 = 40.;
/// The name in the top bar.
pub const SIZE_BRAND: f32 = 22.;
/// Main buttons and text fields.
pub const SIZE_LARGE: f32 = 15.;
/// Names, chat and most text.
pub const SIZE_BODY: f32 = 13.;
/// Status, hints and small buttons.
pub const SIZE_SMALL: f32 = 12.;
/// Field labels.
pub const SIZE_CAPTION: f32 = 11.;
/// Upper-case section labels.
pub const SIZE_TINY: f32 = 10.;
/// Line height, relative to the size (the web page: 1.4 to 1.5).
pub const LINE: f32 = 1.45;
