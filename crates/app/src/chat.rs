// Chat messages of the room, and their history file on this computer: one JSON file per room,
// the last 200 messages of 24 h (as the web page keeps in the browser). Never on the server.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const KEEP: usize = 200;
const KEEP_SECONDS: u64 = 24 * 60 * 60;

#[derive(Clone, PartialEq, Debug)]
pub struct Message {
    pub name: String,
    pub text: String,
    /// We wrote it.
    pub mine: bool,
    /// Seconds since 1970.
    pub at: u64,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The room's file. The name is the room name in hex: any character is safe, and two rooms
/// never share a file (also where file names ignore case).
fn path(room: &str) -> PathBuf {
    // A file name holds at most 255 bytes; a room name is up to 64 characters of 4 bytes.
    let hex: String = room.bytes().map(|b| format!("{b:02x}")).collect();
    let mut path = crate::store::folder().join("chat");
    for part in hex.as_bytes().chunks(200) {
        path.push(String::from_utf8_lossy(part).as_ref());
    }
    path.with_extension("json")
}

pub fn load(room: &str) -> Vec<Message> {
    let mut messages = parse(&std::fs::read_to_string(path(room)).unwrap_or_default());
    prune(&mut messages, now());
    messages
}

/// Adds a message and writes the room's file.
pub fn add(room: &str, messages: &mut Vec<Message>, message: Message) {
    messages.push(message);
    prune(messages, now());
    let path = path(room);
    crate::store::write(&path, &text(messages));
}

/// At launch: the files of rooms not used for 24 h. All their messages are too old to show.
pub fn delete_old() {
    delete_old_in(&crate::store::folder().join("chat"));
}

fn delete_old_in(folder: &Path) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            delete_old_in(&path); // long room names have folders
            std::fs::remove_dir(&path).ok(); // only when empty
        } else if entry.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|age| age.as_secs() > KEEP_SECONDS)) {
            std::fs::remove_file(&path).ok();
        }
    }
}

fn prune(messages: &mut Vec<Message>, now: u64) {
    messages.retain(|m| m.at + KEEP_SECONDS > now);
    messages.drain(..messages.len().saturating_sub(KEEP));
}

fn parse(text: &str) -> Vec<Message> {
    let Ok(Value::Array(rows)) = serde_json::from_str(text) else { return Vec::new() };
    rows.iter()
        .filter_map(|m| {
            Some(Message {
                name: m["name"].as_str()?.into(),
                text: m["text"].as_str()?.into(),
                mine: m["mine"].as_bool()?,
                at: m["at"].as_u64()?,
            })
        })
        .collect()
}

fn text(messages: &[Message]) -> String {
    let row = |m: &Message| json!({ "name": m.name, "text": m.text, "mine": m.mine, "at": m.at });
    Value::Array(messages.iter().map(row).collect()).to_string()
}

/// "just now", "5m ago", "3h ago".
pub fn ago(at: u64, now: u64) -> String {
    match now.saturating_sub(at) / 60 {
        0 => "just now".into(),
        minutes @ 1..60 => format!("{minutes}m ago"),
        minutes => format!("{}h ago", minutes / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history() {
        let message = |n: u64, at| Message { name: "é".into(), text: format!("\"{n}\"\nline"), mine: n == 1, at };
        let now = 1_000_000;
        let mut messages: Vec<_> = (0..300).map(|n| message(n, now - 300 + n)).collect();
        messages.insert(0, message(1, now - KEEP_SECONDS));
        prune(&mut messages, now);
        assert_eq!((messages.len(), messages[0].at), (KEEP, now - 200));
        assert_eq!(parse(&text(&messages)), messages);
        assert!(parse("broken").is_empty());
        assert_eq!([ago(now - 59, now), ago(now - 60, now), ago(now - 7200, now)], ["just now", "1m ago", "2h ago"]);
        assert_ne!(path("Room"), path("room"));
    }

    #[test]
    fn old_files_go() {
        let folder = std::env::temp_dir().join(format!("streamer-chat-test-{}", std::process::id()));
        let (old, new) = (folder.join("long/old.json"), folder.join("new.json"));
        for file in [&old, &new] {
            crate::store::write(file, "[]");
        }
        let long_ago = SystemTime::now() - std::time::Duration::from_secs(KEEP_SECONDS + 60);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(long_ago).unwrap();
        delete_old_in(&folder);
        assert!(new.exists() && !old.parent().unwrap().exists());
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "a temporary file stayed");
        std::fs::remove_dir_all(folder).unwrap();
    }
}
