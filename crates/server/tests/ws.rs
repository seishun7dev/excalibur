//! Starts the real server binary and talks to it as apps would.
use futures_util::{SinkExt, StreamExt};
use protocol::{ClientMsg, JoinError, MAX_USERS, ServerMsg, State};
use tokio_tungstenite::tungstenite::Message;

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, m: ClientMsg) {
    ws.send(Message::text(serde_json::to_string(&m).unwrap())).await.unwrap();
}

/// The next message, or None when the socket closes.
async fn next(ws: &mut Ws) -> Option<ServerMsg> {
    loop {
        match ws.next().await? {
            Ok(Message::Text(t)) => return Some(serde_json::from_str(&t).unwrap()),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

async fn recv(ws: &mut Ws) -> ServerMsg {
    next(ws).await.expect("socket closed")
}

async fn users(ws: &mut Ws) -> Vec<protocol::User> {
    match recv(ws).await {
        ServerMsg::Users { users } => users,
        other => panic!("expected users, got {other:?}"),
    }
}

fn join(room: &str, id: &str, password: &str, resume: Option<State>) -> ClientMsg {
    ClientMsg::Join {
        id: id.into(),
        room: room.into(),
        name: id.into(),
        password: password.into(),
        resume: resume.is_some(),
        state: resume.unwrap_or_default(),
    }
}

#[tokio::test]
async fn rooms() {
    let port = 18000 + std::process::id() % 1000;
    let mut server =
        std::process::Command::new(env!("CARGO_BIN_EXE_server"))
            .env("PORT", port.to_string())
            .env("LATEST", "9.0.0 aa bb")
            .spawn().unwrap();
    let url = format!("ws://127.0.0.1:{port}/ws");
    let connect = || async {
        loop {
            match tokio_tungstenite::connect_async(&url).await {
                Ok((mut ws, _)) => {
                    assert!(matches!(recv(&mut ws).await, ServerMsg::Latest(u) if u.version == "9.0.0"));
                    break ws;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
    };
    let (mut a, mut b) = (connect().await, connect().await);

    // Join; a wrong password; a name that is too long.
    send(&mut a, join("rt", "A", "pw", None)).await;
    assert_eq!(recv(&mut a).await, ServerMsg::Joined { room: "rt".into(), has_password: true });
    assert_eq!(users(&mut a).await.len(), 1);
    send(&mut b, join("rt", "B", "nope", None)).await;
    assert_eq!(recv(&mut b).await, ServerMsg::Error(JoinError::WrongPassword));
    send(&mut b, join("rt", &"é".repeat(65), "pw", None)).await;
    assert_eq!(recv(&mut b).await, ServerMsg::Error(JoinError::BadJoin));
    send(&mut b, join(" rt ", "B", "pw", None)).await;
    assert!(matches!(recv(&mut b).await, ServerMsg::Joined { .. }));
    assert_eq!(recv(&mut a).await, ServerMsg::PeerJoined { id: "B".into(), name: "B".into() });
    assert_eq!(users(&mut a).await.len(), 2);
    users(&mut b).await;

    // State, relay (the server sets `from`), chat (not echoed to the sender).
    send(&mut b, ClientMsg::State(State { streaming: true, ..State::default() })).await;
    assert!(users(&mut a).await.iter().find(|u| u.id == "B").unwrap().state.streaming);
    users(&mut b).await;
    send(&mut a, ClientMsg::Signal { to: "B".into(), data: "hi".into() }).await;
    assert_eq!(recv(&mut b).await, ServerMsg::Signal { from: "A".into(), data: "hi".into() });
    send(&mut a, ClientMsg::Chat { text: " hello ".into() }).await;
    assert_eq!(recv(&mut b).await, ServerMsg::Chat { id: "A".into(), name: "A".into(), text: "hello".into() });

    // A reconnect: same id, new socket, resume. Quiet for the others; the old socket closes.
    let mut b2 = connect().await;
    let kept = State { watching: true, from: Some("A".into()), ..State::default() };
    send(&mut b2, join("rt", "B", "pw", Some(kept.clone()))).await;
    assert!(matches!(recv(&mut b2).await, ServerMsg::Joined { .. }));
    let list = users(&mut a).await;
    assert_eq!((list.len(), &list.iter().find(|u| u.id == "B").unwrap().state), (2, &kept));
    assert_eq!(next(&mut b).await, None);
    users(&mut b2).await;

    // A dropped socket: the others get a new list, no PeerLeft.
    drop(a);
    assert_eq!(users(&mut b2).await.len(), 1);

    // Full room: MAX_USERS in, one more refused. An open room lets anyone in.
    let mut full = Vec::new();
    for n in 0..MAX_USERS {
        let mut ws = connect().await;
        send(&mut ws, join("big", &format!("p{n}"), "", None)).await;
        assert!(matches!(recv(&mut ws).await, ServerMsg::Joined { has_password: false, .. }));
        full.push(ws);
    }
    let mut late = connect().await;
    send(&mut late, join("big", "late", "typo", None)).await;
    assert_eq!(recv(&mut late).await, ServerMsg::Error(JoinError::RoomFull));

    // An explicit Leave: the others get PeerLeft with the id.
    let mut c = connect().await;
    send(&mut c, join("rt", "C", "pw", None)).await;
    recv(&mut c).await; // joined
    recv(&mut b2).await; // peer joined
    users(&mut b2).await;
    send(&mut c, ClientMsg::Leave).await;
    assert_eq!(recv(&mut b2).await, ServerMsg::PeerLeft { id: "C".into(), name: "C".into() });
    server.kill().unwrap();
    server.wait().unwrap();
}
