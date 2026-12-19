// Color settings for the HDR mapping (hdr.rs). Changed live in the Colors window (Cmd-K,
// colors.rs); hdr.rs reads them for every frame. Saved to
// ~/Library/Application Support/streamer/colors.txt ("name = value" lines) on each change.
//
// Order of work on each pixel (on the GPU, in hdr.rs):
// 1. Apple's tone mapper brings HDR brightness down to hdr_target.
// 2. Blend: dark and normal pixels keep their captured value; Apple's mapping fades in from
//    0.3 and is used fully from 1.0 (brightness, linear).
// 3. Photo-style controls: exposure, warmth, tint, saturation (on light values), then
//    contrast, shadows, highlights (on gamma-2.2 values, where steps look even).

use std::sync::{LazyLock, RwLock};

/// One setting: name, default, step of one click, lowest, highest.
pub struct Param {
    pub name: &'static str,
    pub default: f64,
    pub step: f64,
    pub min: f64,
    pub max: f64,
}

const fn p(name: &'static str, default: f64, step: f64, min: f64, max: f64) -> Param {
    Param { name, default, step, min, max }
}

pub const PARAMS: [Param; 8] = [
    p("hdr_target", 1.5, 0.05, 1.0, 4.0),
    p("exposure", 0.0, 0.05, -3.0, 3.0),
    p("contrast", 0.0, 0.02, -1.0, 1.0),
    p("highlights", 0.0, 0.02, -1.0, 1.0),
    p("shadows", 0.0, 0.02, -1.0, 1.0),
    p("warmth", 0.0, 0.02, -1.0, 1.0),
    p("tint", 0.0, 0.02, -1.0, 1.0),
    p("saturation", 0.0, 0.02, -1.0, 1.0),
];

pub type Values = [f64; PARAMS.len()];

static CURRENT: LazyLock<RwLock<Values>> = LazyLock::new(|| RwLock::new(load()));

pub fn current() -> Values {
    *CURRENT.read().unwrap()
}

/// Sets one setting (kept within its range) and saves all of them.
pub fn set(index: usize, value: f64) {
    let param = &PARAMS[index];
    let mut values = CURRENT.write().unwrap();
    values[index] = value.clamp(param.min, param.max);
    if cfg!(test) {
        return; // tests never touch this computer's settings file
    }
    let text: String = PARAMS.iter().zip(values.iter()).map(|(p, v)| format!("{} = {v:.3}\n", p.name)).collect();
    std::fs::create_dir_all(path().parent().unwrap()).ok();
    std::fs::write(path(), text).ok();
}

fn path() -> std::path::PathBuf {
    let home = std::env::var_os("HOME").unwrap_or_default();
    std::path::Path::new(&home).join("Library/Application Support/streamer/colors.txt")
}

/// The saved settings; missing file or lines: defaults.
fn load() -> Values {
    let mut values = PARAMS.map(|p| p.default);
    if cfg!(test) {
        return values; // tests check the defaults, not this computer's settings
    }
    for line in std::fs::read_to_string(path()).unwrap_or_default().lines() {
        let Some((name, value)) = line.split_once('=') else { continue };
        if let (Some(i), Ok(value)) = (PARAMS.iter().position(|p| p.name == name.trim()), value.trim().parse::<f64>()) {
            values[i] = value.clamp(PARAMS[i].min, PARAMS[i].max);
        }
    }
    values
}
