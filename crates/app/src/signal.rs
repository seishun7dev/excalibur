// Finding the other person (plumbing): the WebSocket connection to our signalling server.
// The server only passes small messages between the two apps (who joined, offer, answer,
// network addresses). Video never goes through it.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use protocol::{ClientMsg, ServerMsg};
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// Server address: the Render server. Set STREAMER_SERVER=ws://127.0.0.1:3000/ws for a local one.
pub fn server_url() -> String {
    std::env::var("STREAMER_SERVER").unwrap_or_else(|_| "wss://excalibur-server.onrender.com/ws".to_string())
}

#[derive(Clone, Copy, PartialEq)]
pub enum Role {
    Host,
    Viewer,
}

pub type Socket = (mpsc::UnboundedSender<ClientMsg>, mpsc::UnboundedReceiver<ServerMsg>);

/// How long a sleeping Render server may take to wake up (about a minute, says Render).
pub const WAKE: Duration = Duration::from_secs(120);

/// The time limit of one attempt to come back to a server that was just awake.
pub const TRY: Duration = Duration::from_secs(30);

/// Runs `attempt` until one works, for at most `WAKE`. Render holds a request while the server
/// wakes, so one is enough (90 s, then a second). After a quick error the pauses grow (5, 10,
/// 20, 40 s): at most 6 requests.
pub async fn until_awake<T, F: Future<Output = Option<T>>>(mut attempt: impl FnMut() -> F) -> Option<T> {
    let tries = async {
        let mut pause = Duration::from_secs(5);
        loop {
            if let Ok(Some(done)) = timeout(Duration::from_secs(90), attempt()).await {
                return done;
            }
            sleep(pause).await;
            pause *= 2;
        }
    };
    timeout(WAKE, tries).await.ok()
}

/// Connects to the signalling server. One task owns the WebSocket and does
/// the JSON work. The caller sends `ClientMsg` and receives `ServerMsg` values.
pub async fn connect_server(url: &str) -> Result<Socket, Error> {
    let (mut ws, _response) = tokio_tungstenite::connect_async(url)
        .await
        .map_err(|e| format!("cannot reach server {url}: {e}"))?;
    let (to_server_tx, mut to_server_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let (from_server_tx, from_server_rx) = mpsc::unbounded_channel::<ServerMsg>();

    tokio::spawn(async move {
        // The server pings every 25 s: 60 s of silence means the connection is dead, even when
        // nothing closed it (sleep, a Wi-Fi change). Ending here shows "Server away".
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                _ = sleep_until(heard + Duration::from_secs(60)) => break,
                frame = ws.next() => {
                    let Some(Ok(frame)) = frame else { break };
                    heard = Instant::now();
                    if let WsMessage::Text(text) = frame
                        && let Ok(message) = serde_json::from_str::<ServerMsg>(text.as_str())
                        && from_server_tx.send(message).is_err()
                    {
                        break;
                    }
                }
                out = to_server_rx.recv() => match out {
                    Some(m) => {
                        let json = serde_json::to_string(&m).unwrap();
                        if ws.send(WsMessage::text(json)).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    });

    Ok((to_server_tx, from_server_rx))
}
