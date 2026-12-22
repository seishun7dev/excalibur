//! App <-> server messages: JSON over one WebSocket, `{"type": "...", "payload": {...}}`.
//! The server only introduces people, relays signals and chat. Video goes app to app.
use serde::{Deserialize, Serialize};

pub const MAX_USERS: usize = 10;
/// Room and person names, in characters.
pub const MAX_NAME: usize = 64;
/// Chat message, in characters.
pub const MAX_CHAT: usize = 500;

/// What a person is doing. The app owns it and sends it with each join, so a server
/// that just woke up rebuilds the room.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub streaming: bool,
    pub watching: bool,
    /// The id of the person who passes the stream on to them. None: straight from the streamer
    /// (or an older app or server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// In voice: is the microphone off? None: not in voice (or an older app or server).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<bool>,
}

impl State {
    /// As the server keeps it: `from` only while watching, and no longer than an id.
    pub fn checked(mut self) -> State {
        self.from = self.from.filter(|id| self.watching && id.len() <= MAX_NAME);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub name: String,
    pub state: State,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ClientMsg {
    /// `id`: made by the app. A join with a known id replaces that person's old socket.
    /// `resume`: keep `state` (a reconnect); otherwise the state starts empty.
    Join { id: String, room: String, name: String, password: String, resume: bool, state: State },
    Leave,
    State(State),
    /// To one person in the room. `data` is the app's own JSON (offer, answer, address...).
    Signal { to: String, data: String },
    Chat { text: String },
    /// Keeps the Render server from sleeping while someone is in a room.
    Ka,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinError {
    BadJoin,
    WrongPassword,
    RoomFull,
}

impl JoinError {
    pub fn text(self) -> String {
        match self {
            JoinError::BadJoin => "Name and room are required.".into(),
            JoinError::WrongPassword => "Incorrect room password.".into(),
            JoinError::RoomFull => format!("Room is full (max {MAX_USERS})."),
        }
    }
}

/// The newest app: its version, and the SHA-256 of the two files on GitHub.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Update {
    pub version: String,
    pub mac: String,
    pub windows: String,
}

impl Update {
    /// From "0.39.0 <mac SHA-256> <windows SHA-256>".
    pub fn parse(text: &str) -> Option<Update> {
        let [version, mac, windows] = text.split_whitespace().collect::<Vec<_>>().try_into().ok()?;
        Some(Update { version: version.into(), mac: mac.into(), windows: windows.into() })
    }

    /// A well-formed version, newer than the app version `have` ("0.38.0" > "0.9.1").
    pub fn is_for(&self, have: &str) -> bool {
        let numbers = |v: &str| v.split('.').map(|n| n.parse::<u32>().ok()).collect::<Option<Vec<_>>>();
        numbers(&self.version).is_some_and(|new| Some(new) > numbers(have))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ServerMsg {
    /// The first message on a connection, when the server knows the newest app.
    Latest(Update),
    Joined { room: String, has_password: bool },
    Users { users: Vec<User> },
    PeerJoined { id: String, name: String },
    /// An explicit Leave only. A dropped socket sends none: that person is probably coming back.
    PeerLeft { id: String, name: String },
    /// `from` is set by the server.
    Signal { from: String, data: String },
    Chat { id: String, name: String, text: String },
    Error(JoinError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_version_is_an_update() {
        let is = |version: &str| Update::parse(&format!("{version} aa bb")).unwrap().is_for("0.38.0");
        assert!(is("0.38.1") && is("0.100.0") && is("1.0.0"));
        assert!(!is("0.38.0") && !is("0.9.0") && !is("v0.39") && !is("0.39/../x"));
        assert!(Update::parse("").is_none() && Update::parse("0.39.0 aa").is_none());
    }

    /// Apps and servers without `from` or `voice` must understand the others, and the other way round.
    #[test]
    fn state_works_with_older_versions() {
        let straight = State { watching: true, ..State::default() };
        let old = r#"{"streaming":false,"watching":true}"#;
        assert_eq!(serde_json::to_string(&straight).unwrap(), old);
        assert_eq!(serde_json::from_str::<State>(old).unwrap(), straight);
        let through = State { from: Some("b".into()), ..straight.clone() };
        assert_eq!(through.clone().checked(), through);
        assert_eq!(State { from: Some("b".repeat(65)), ..straight.clone() }.checked(), straight);
        assert_eq!(State { watching: false, ..through }.checked(), State::default());
        let muted = State { voice: Some(true), ..straight.clone() };
        let text = serde_json::to_string(&muted).unwrap();
        assert_eq!(text, r#"{"streaming":false,"watching":true,"voice":true}"#);
        assert_eq!(serde_json::from_str::<State>(&text).unwrap().checked(), muted);
    }

    #[test]
    fn wire_shape() {
        let m = ClientMsg::Signal { to: "b".into(), data: "{\"type\":\"request_offer\"}".into() };
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(s, r#"{"type":"signal","payload":{"to":"b","data":"{\"type\":\"request_offer\"}"}}"#);
        assert_eq!(serde_json::from_str::<ClientMsg>(&s).unwrap(), m);
        assert_eq!(serde_json::from_str::<ClientMsg>(r#"{"type":"ka"}"#).unwrap(), ClientMsg::Ka);
        let e = serde_json::to_string(&ServerMsg::Error(JoinError::RoomFull)).unwrap();
        assert_eq!(e, r#"{"type":"error","payload":"room_full"}"#);
        let sdp = ServerMsg::Signal { from: "a".into(), data: "v=0\r\no=- 1 2 IN IP4 1.2.3.4\r\n".into() };
        assert_eq!(serde_json::from_str::<ServerMsg>(&serde_json::to_string(&sdp).unwrap()).unwrap(), sdp);
    }
}
