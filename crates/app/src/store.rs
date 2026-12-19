// Saved settings on this computer: `settings.txt`, "key = value" lines, in
// ~/Library/Application Support/streamer/ (Mac) or %APPDATA%\streamer\ (Windows).
// The name stays. The last room and its password stay until "Leave room" (for Rejoin), as in
// the web page. The password is plain text, as in the web page's browser store.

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
}

impl Default for Saved {
    fn default() -> Self {
        Saved { name: String::new(), room: String::new(), password: String::new(), background_glow: true, video_glow: true }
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
            _ => {}
        }
    }
    saved
}

fn text(saved: &Saved) -> String {
    format!(
        "name = {}\nroom = {}\npassword = {}\nbackground glow = {}\nvideo glow = {}\n",
        saved.name, saved.room, saved.password, saved.background_glow, saved.video_glow
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let saved = Saved { name: "Saber".into(), room: "round table".into(), password: "a = b".into(), background_glow: false, video_glow: true };
        assert_eq!(parse(&text(&saved)), saved);
        assert_eq!(parse("junk\nname = X"), Saved { name: "X".into(), ..Default::default() });
    }
}
