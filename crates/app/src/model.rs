use std::fmt;

#[derive(Clone, Copy, PartialEq)]
pub enum Source {
    Display,
    Window,
    App,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Audio {
    Off,
    System,
    App,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Quality {
    P720,
    P1080,
    P1440,
    Full,
    P2160,
}

impl Quality {
    /// Stream width in pixels (the height follows the screen's shape). None: the screen's own.
    pub fn width(self) -> Option<u32> {
        match self {
            Quality::P720 => Some(1280),
            Quality::P1080 => Some(1920),
            Quality::P1440 => Some(2560),
            Quality::Full => None,
            Quality::P2160 => Some(3840),
        }
    }
}

/// Video codec. Read when a session starts.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Codec {
    H264,
    H265,
}

/// Sound quality. Read when a session starts.
#[derive(Clone, Copy, PartialEq)]
pub enum Sound {
    /// Opus up to 510 kbps, its highest. A lost packet is covered only by Opus's own repair.
    Best,
    /// Opus up to 192 kbps, plus RED: each packet also carries the previous piece of sound, so
    /// one lost packet costs nothing. About 384 kbps in all. Measured: at 240 kbps and up the
    /// copy no longer fits in a packet and the engine leaves it out.
    Protected,
}

impl Sound {
    pub fn max_bitrate(self) -> u32 {
        match self {
            Sound::Best => 510_000,
            Sound::Protected => 192_000,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Fps {
    F30,
    F60,
}

impl Fps {
    pub fn per_second(self) -> i32 {
        match self {
            Fps::F30 => 30,
            Fps::F60 => 60,
        }
    }
}

impl fmt::Display for Audio {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Audio::Off => "No audio",
            Audio::System => "System audio",
            Audio::App => "App audio",
        })
    }
}

impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Quality::P720 => "720p",
            Quality::P1080 => "1080p",
            Quality::P1440 => "1440p",
            Quality::Full => "Screen",
            Quality::P2160 => "4K",
        })
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Codec::H264 => "H.264",
            Codec::H265 => "H.265",
        })
    }
}

impl fmt::Display for Sound {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Sound::Best => "Best",
            Sound::Protected => "Protected",
        })
    }
}

impl fmt::Display for Fps {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{} fps", self.per_second())
    }
}

/// Windows shares a display or one window.
pub const SOURCES: &[Source] =
    if cfg!(windows) { &[Source::Display, Source::Window] } else { &[Source::Display, Source::Window, Source::App] };
pub const QUALITIES: [Quality; 5] = [Quality::P720, Quality::P1080, Quality::P1440, Quality::Full, Quality::P2160];
pub const FPS: [Fps; 2] = [Fps::F30, Fps::F60];
pub const CODECS: [Codec; 2] = [Codec::H264, Codec::H265];
pub const SOUNDS: [Sound; 2] = [Sound::Best, Sound::Protected];

/// App audio needs one window or app to take the sound of, so a whole display has none.
pub fn audios(display: bool) -> &'static [Audio] {
    if display { &[Audio::Off, Audio::System] } else { &[Audio::Off, Audio::System, Audio::App] }
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub audio: Audio,
    pub quality: Quality,
    pub fps: Fps,
    pub codec: Codec,
    pub sound: Sound,
}
