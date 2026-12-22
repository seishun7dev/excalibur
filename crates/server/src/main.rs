// Signalling server: rooms, user lists, signal relay and chat. Video goes app to app, so this
// can sleep (Render free plan) or restart without cutting a stream. Each app resends its own state when it joins,
// so nothing here needs to survive a restart.
// Run: PORT=3999 cargo run -p server

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::{Router, routing::get};
use protocol::{ClientMsg, JoinError, MAX_CHAT, MAX_NAME, MAX_USERS, ServerMsg, State, Update, User};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

type Tx = UnboundedSender<Message>;

struct Peer {
    name: String,
    state: State,
    /// The socket this person uses now. A reconnect replaces it.
    conn: u64,
    tx: Tx,
}

struct Room {
    password: String,
    peers: HashMap<String, Peer>,
}

// ponytail: one global lock; fine for a few hundred rooms of 10.
static ROOMS: LazyLock<Mutex<HashMap<String, Room>>> = LazyLock::new(Default::default);
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);
/// The newest app, set on Render as LATEST: "<version> <mac SHA-256> <windows SHA-256>". Not set: none is offered.
static LATEST: LazyLock<Option<Update>> = LazyLock::new(|| Update::parse(&std::env::var("LATEST").ok()?));

#[tokio::main]
async fn main() {
    let port = std::env::var("PORT").unwrap_or_else(|_| "3000".into());
    let app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/ws", get(|ws: WebSocketUpgrade| async { ws.max_message_size(256 << 10).on_upgrade(session) }));
    // 0.0.0.0 accepts connections from other computers too. Render sets PORT.
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await.unwrap();
    println!("listening on ws://0.0.0.0:{port}/ws");
    axum::serve(listener, app).await.unwrap();
}

/// One socket. Its own messages go out through `tx`, so a slow socket never holds the lock.
async fn session(mut ws: WebSocket) {
    let conn = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
    let (tx, mut rx) = unbounded_channel::<Message>();
    if let Some(update) = &*LATEST {
        send(&tx, &ServerMsg::Latest(update.clone()));
    }
    let mut me: Option<(String, String)> = None; // (room, id)
    let mut ping = tokio::time::interval(Duration::from_secs(25));
    // Each ping gets an answer: 60 s of silence means the other side is gone (no close seen).
    let mut heard = tokio::time::Instant::now();
    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(out) = out else { break };
                let close = matches!(out, Message::Close(_));
                // A socket that stops reading is dropped, instead of piling up memory.
                let sent = tokio::time::timeout(Duration::from_secs(5), ws.send(out)).await;
                if !matches!(sent, Ok(Ok(()))) || close { break }
            }
            _ = ping.tick() => {
                let sent = tokio::time::timeout(Duration::from_secs(5), ws.send(Message::Ping(Default::default()))).await;
                if !matches!(sent, Ok(Ok(()))) { break }
            }
            _ = tokio::time::sleep_until(heard + Duration::from_secs(60)) => break,
            msg = ws.recv() => {
                let Some(Ok(msg)) = msg else { break };
                heard = tokio::time::Instant::now();
                if let Message::Text(t) = msg {
                    if let Ok(m) = serde_json::from_str::<ClientMsg>(&t) {
                        handle(conn, &tx, &mut me, m);
                    }
                }
            }
        }
    }
    // A dropped socket is probably coming straight back: no PeerLeft.
    if let Some((room, id)) = me {
        leave(conn, &room, &id, false);
    }
}

fn handle(conn: u64, tx: &Tx, me: &mut Option<(String, String)>, msg: ClientMsg) {
    let (room, id) = match msg {
        ClientMsg::Join { id, room, name, password, resume, state } => {
            return join(conn, tx, me, id, room, name, password, resume.then(|| state.checked()));
        }
        _ => match me.clone() {
            Some(me) => me,
            None => return, // everything else needs a room
        },
    };
    if msg == ClientMsg::Leave {
        *me = None;
        return leave(conn, &room, &id, true);
    }
    let mut rooms = ROOMS.lock().unwrap();
    let Some(r) = rooms.get_mut(&room) else { return };
    let Some(p) = r.peers.get_mut(&id) else { return };
    if p.conn != conn {
        return; // a newer socket took over
    }
    match msg {
        ClientMsg::State(s) => {
            p.state = s.checked();
            broadcast_users(r);
        }
        ClientMsg::Signal { to, data } => {
            if let Some(target) = r.peers.get(&to) {
                send(&target.tx, &ServerMsg::Signal { from: id, data });
            }
        }
        ClientMsg::Chat { text } => {
            let text = text.trim();
            if !text.is_empty() && text.chars().count() <= MAX_CHAT {
                let m = ServerMsg::Chat { id: id.clone(), name: p.name.clone(), text: text.into() };
                broadcast(r, Some(&id), &m);
            }
        }
        _ => {} // Ka: the message itself keeps Render awake
    }
}

#[allow(clippy::too_many_arguments)]
fn join(
    conn: u64,
    tx: &Tx,
    me: &mut Option<(String, String)>,
    id: String,
    room: String,
    name: String,
    password: String,
    resume: Option<State>,
) {
    let (room, name) = (room.trim().to_string(), name.trim().to_string());
    let fits = |s: &str| !s.is_empty() && s.chars().count() <= MAX_NAME;
    if id.is_empty() || id.len() > MAX_NAME || !fits(&room) || !fits(&name) {
        return send(tx, &ServerMsg::Error(JoinError::BadJoin));
    }
    // Another room, or another id on this socket: leave the old one first.
    if let Some((r, i)) = me.take_if(|(r, i)| *r != room || *i != id) {
        leave(conn, &r, &i, true);
    }
    let mut rooms = ROOMS.lock().unwrap();
    // The first one in (or the first back after a restart) sets the password.
    let r = rooms.entry(room.clone()).or_insert_with(|| Room { password: password.clone(), peers: HashMap::new() });
    let known = r.peers.contains_key(&id);
    // A room without a password lets anyone in, whatever they typed.
    let error = if !r.password.is_empty() && r.password != password {
        Some(JoinError::WrongPassword)
    } else if !known && r.peers.len() >= MAX_USERS {
        Some(JoinError::RoomFull)
    } else {
        None
    };
    if let Some(e) = error {
        if r.peers.is_empty() {
            rooms.remove(&room);
        }
        return send(tx, &ServerMsg::Error(e));
    }
    let quiet = resume.is_some();
    let peer = Peer { name: name.clone(), state: resume.unwrap_or_default(), conn, tx: tx.clone() };
    if let Some(old) = r.peers.insert(id.clone(), peer)
        && old.conn != conn
    {
        let _ = old.tx.send(Message::Close(None)); // the socket from before a reconnect
    }
    let has_password = !r.password.is_empty();
    send(tx, &ServerMsg::Joined { room: room.clone(), has_password });
    // A resume (reconnect, or back after a restart) is quiet.
    if !quiet && !known {
        broadcast(r, Some(&id), &ServerMsg::PeerJoined { id: id.clone(), name });
    }
    broadcast_users(r);
    *me = Some((room, id));
}

/// `announce`: an explicit Leave (others see PeerLeft). A dropped socket does not announce.
fn leave(conn: u64, room: &str, id: &str, announce: bool) {
    let mut rooms = ROOMS.lock().unwrap();
    let Some(r) = rooms.get_mut(room) else { return };
    if r.peers.get(id).is_none_or(|p| p.conn != conn) {
        return; // already replaced by a newer socket
    }
    let p = r.peers.remove(id).unwrap();
    if r.peers.is_empty() {
        rooms.remove(room);
        return;
    }
    if announce {
        broadcast(r, None, &ServerMsg::PeerLeft { id: id.into(), name: p.name });
    }
    broadcast_users(r);
}

fn send(tx: &Tx, m: &ServerMsg) {
    let _ = tx.send(Message::Text(serde_json::to_string(m).unwrap().into()));
}

fn broadcast(r: &Room, skip: Option<&str>, m: &ServerMsg) {
    let text: Utf8Bytes = serde_json::to_string(m).unwrap().into();
    for (id, p) in &r.peers {
        if Some(id.as_str()) != skip {
            let _ = p.tx.send(Message::Text(text.clone()));
        }
    }
}

fn broadcast_users(r: &Room) {
    let mut users: Vec<User> =
        r.peers.iter().map(|(id, p)| User { id: id.clone(), name: p.name.clone(), state: p.state.clone() }).collect();
    users.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
    broadcast(r, None, &ServerMsg::Users { users });
}
