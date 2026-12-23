// Saved settings on this computer: `settings.txt`, "key = value" lines, in
// ~/Library/Application Support/streamer/ (Mac) or %APPDATA%\streamer\ (Windows).
// The name stays. The last room and its password stay until "Leave room" (for Rejoin), as in
// the web page. The password is plain text, as in the web page's browser store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Debug)]
pub struct Saved {
    pub name: String,
    pub room: String,
    pub password: String,
    /// The fixed amber light behind the card and the video.
    pub background_glow: bool,
    /// The viewer's lights in the video's edge colors.
    pub video_glow: bool,
    pub card: SoundCard,
}

impl Default for Saved {
    fn default() -> Self {
        Saved { name: String::new(), room: String::new(), password: String::new(), background_glow: true, video_glow: true, card: SoundCard::default() }
    }
}

/// The choices on the sound card and on the people's rings.
#[derive(Clone, PartialEq, Debug)]
pub struct SoundCard {
    /// Device ids (devices.rs). Empty: the same as the computer.
    pub output: String,
    pub input: String,
    /// Studio voice: much more sound data, and no noise filter.
    pub studio: bool,
    /// How loud the watched stream plays: 0 to 100 %.
    pub stream: u32,
    /// How loud a friend plays: 0 to 200 %, by name (ids are new at each start). Not here: 100.
    pub people: BTreeMap<String, u32>,
}

impl Default for SoundCard {
    fn default() -> Self {
        SoundCard { output: String::new(), input: String::new(), studio: false, stream: 100, people: BTreeMap::new() }
    }
}

/// This app's folder on this computer.
pub fn folder() -> PathBuf {
    let base = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default())
    } else {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Application Support")
    };
    base.join("streamer")
}

fn path() -> PathBuf {
    folder().join("settings.txt")
}

/// What was saved (empty fields when nothing was).
pub fn load() -> Saved {
    if cfg!(test) {
        return Saved::default();
    }
    parse(&std::fs::read_to_string(path()).unwrap_or_default())
}

pub fn save(saved: &Saved) {
    if cfg!(test) {
        return;
    }
    write(&path(), &text(saved));
}

/// Writes a whole file, with its folder. Through a second file: a crash in the middle leaves the
/// old one as it was.
pub fn write(path: &Path, text: &str) {
    let new = path.with_extension("new");
    let written = std::fs::create_dir_all(path.parent().unwrap_or(path))
        .and_then(|()| std::fs::write(&new, text))
        .and_then(|()| std::fs::rename(&new, path));
    if let Err(error) = written {
        eprintln!("cannot save {}: {error}", path.display());
    }
}

fn parse(text: &str) -> Saved {
    let mut saved = Saved::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(" = ") else { continue };
        let value = value.to_string();
        match key {
            "name" => saved.name = value,
            "room" => saved.room = value,
            "password" => saved.password = value,
            "video glow" => saved.video_glow = value == "true",
            "background glow" => saved.background_glow = value == "true",
            "output" => saved.card.output = value,
            "input" => saved.card.input = value,
            "studio voice" => saved.card.studio = value == "true",
            // A stream that was turned off starts with sound again.
            "stream volume" => saved.card.stream = value.parse().ok().filter(|v| (1..=100).contains(v)).unwrap_or(100),
            "volume" => {
                if let Some((volume, name)) = value.split_once(' ')
                    && let Some(volume) = volume.parse().ok().filter(|v| *v <= 200)
                {
                    saved.card.people.insert(name.into(), volume);
                }
            }
            _ => {}
        }
    }
    saved
}

fn text(saved: &Saved) -> String {
    let Saved { name, room, password, background_glow, video_glow, card } = saved;
    let SoundCard { output, input, studio, stream, people } = card;
    // Their app sends the name: it must not write lines of its own here.
    let people: String = people.iter().filter(|(name, _)| !name.contains(['\n', '\r'])).map(|(name, volume)| format!("volume = {volume} {name}\n")).collect();
    format!(
        "name = {name}\nroom = {room}\npassword = {password}\nbackground glow = {background_glow}\nvideo glow = {video_glow}\n\
         output = {output}\ninput = {input}\nstudio voice = {studio}\nstream volume = {stream}\n{people}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let people = [("Ben".into(), 150), ("a = b c".into(), 0)].into();
        let card = SoundCard { output: "{0.0}.{x}".into(), input: "AirPods:input".into(), studio: true, stream: 70, people };
        let saved = Saved { name: "Saber".into(), room: "round table".into(), password: "a = b".into(), background_glow: false, video_glow: true, card };
        assert_eq!(parse(&text(&saved)), saved);
        assert_eq!(parse("junk\nname = X"), Saved { name: "X".into(), ..Default::default() });
        let mut evil = Saved::default();
        evil.card.people.insert("x\npassword = y".into(), 50);
        assert_eq!(parse(&text(&evil)), Saved::default());
        // Not off at the next start, and nothing too loud from a broken file.
        assert_eq!(parse("stream volume = 0\nvolume = 900 Ben\nvolume = x").card, SoundCard::default());
    }
}
