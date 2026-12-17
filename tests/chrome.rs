// Ported from test/chrome.test.ts: the token check, the echo rule, and the socket with a fake extension client.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use wawatch::api::{router, SharedHub};
use wawatch::chrome::{token_matches, ExtensionLink};
use wawatch::hub::{send_text, Hub, HubError, HubOptions, LinkStatus};

const CHAT: &str = "5511234567@c.us";
const LID: &str = "98765432100@lid";
/// The text we send: the default signature, then the message.
const SENT: &str = "🤖 hi";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A temp folder, removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("wawatch-chrome-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Starts the API on 127.0.0.1:0 with a link. Returns the hub, the port and the token.
async fn serve(dir: &TempDir) -> (SharedHub, u16, String) {
    let mut hub = Hub::new(HubOptions { data_dir: None, signature: "🤖 ".into(), max_messages: 5000 }).unwrap();
    let link = Arc::new(ExtensionLink::start(&dir.0).unwrap());
    let token = link.token.clone();
    hub.set_link(link);
    let hub: SharedHub = Arc::new(Mutex::new(hub));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = router(hub.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (hub, port, token)
}

async fn connect(port: u16, token: &str) -> Ws {
    connect_async(format!("ws://127.0.0.1:{port}/extension?token={token}")).await.unwrap().0
}

async fn next_text(ws: &mut Ws) -> Value {
    loop {
        let frame = timeout(Duration::from_secs(5), ws.next()).await.expect("no frame in 5 s").expect("socket ended").unwrap();
        if let Message::Text(text) = frame {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn send_frame(ws: &mut Ws, frame: Value) {
    ws.send(Message::Text(frame.to_string().into())).await.unwrap();
}

/// A message the WhatsApp Web tab reports, as bridge.js builds it.
fn echo(id: &str, chat_id: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "message": { "id": id, "chatId": chat_id, "sender": "me", "fromMe": true, "text": text, "timestamp": 1_700_000_000_000i64 },
    })
}

async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !check() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} not reached in 5 s"));
}

#[test]
fn token_matches_only_the_exact_token() {
    assert!(token_matches(Some("abc123"), "abc123"));
    assert!(!token_matches(Some("abc124"), "abc123"));
    assert!(!token_matches(Some("abc"), "abc123"));
    assert!(!token_matches(None, "abc123"));
    assert!(!token_matches(Some(""), ""));
}

#[tokio::test]
async fn a_wrong_token_gets_no_socket() {
    let dir = TempDir::new("token");
    let (hub, port, _token) = serve(&dir).await;
    let result = connect_async(format!("ws://127.0.0.1:{port}/extension?token=wrong")).await;
    assert!(result.is_err());
    assert_eq!(hub.lock().unwrap().link_status, LinkStatus::Starting);
}

#[tokio::test]
async fn an_echo_of_our_send_is_dropped_once_then_the_next_one_is_recorded() {
    let dir = TempDir::new("echo-once");
    let (hub, port, token) = serve(&dir).await;
    hub.lock().unwrap().set_permissions(CHAT, None, Some(true)).unwrap();
    let mut ws = connect(port, &token).await;
    wait_until("open", || hub.lock().unwrap().link_status == LinkStatus::Open).await;

    let hub2 = hub.clone();
    let sending = tokio::spawn(async move { send_text(&hub2, CHAT, "hi").await });
    let sent = next_text(&mut ws).await;
    assert_eq!(sent["type"], "send");
    assert_eq!(sent["chatId"], CHAT);
    assert_eq!(sent["text"], SENT);

    send_frame(&mut ws, echo("echo-1", CHAT, SENT)).await; // dropped: the hub recorded this send
    send_frame(&mut ws, echo("echo-2", CHAT, SENT)).await; // recorded: the send was only echoed once
    send_frame(&mut ws, json!({ "type": "sent", "reqId": sent["reqId"], "messageId": "wa-1" })).await;

    let message = sending.await.unwrap().unwrap();
    assert_eq!(message.id, "wa-1");
    let log = hub.lock().unwrap().read(None, None, 10);
    let ids: Vec<(&str, bool)> = log.iter().map(|m| (m.id.as_str(), m.from_agent)).collect();
    assert_eq!(ids, vec![("echo-2", false), ("wa-1", true)]);
}

#[tokio::test]
async fn an_echo_under_the_lid_chat_id_is_dropped_too() {
    let dir = TempDir::new("echo-lid");
    let (hub, port, token) = serve(&dir).await;
    hub.lock().unwrap().set_permissions(CHAT, None, Some(true)).unwrap();
    let mut ws = connect(port, &token).await;
    wait_until("open", || hub.lock().unwrap().link_status == LinkStatus::Open).await;

    let hub2 = hub.clone();
    let sending = tokio::spawn(async move { send_text(&hub2, CHAT, "hi").await });
    let sent = next_text(&mut ws).await;

    send_frame(&mut ws, echo("echo-1", LID, SENT)).await; // matched by text, not chat id: not recorded
    send_frame(&mut ws, json!({ "type": "sent", "reqId": sent["reqId"], "messageId": "wa-1" })).await;

    sending.await.unwrap().unwrap();
    assert!(hub.lock().unwrap().get_chat(LID).is_none());
}

#[tokio::test]
async fn a_send_without_a_socket_fails_and_a_socket_closing_fails_the_pending_send() {
    let dir = TempDir::new("socket");
    let (hub, port, token) = serve(&dir).await;
    hub.lock().unwrap().set_permissions(CHAT, None, Some(true)).unwrap();

    // Starting, with no socket yet: the send is refused before it reaches the transport.
    let refused = send_text(&hub, CHAT, "hi").await;
    assert!(matches!(refused, Err(HubError::NotConnected(_))));

    let mut ws = connect(port, &token).await;
    wait_until("open", || hub.lock().unwrap().link_status == LinkStatus::Open).await;

    let hub2 = hub.clone();
    let sending = tokio::spawn(async move { send_text(&hub2, CHAT, "hi").await });
    next_text(&mut ws).await; // the send reached the extension
    ws.close(None).await.unwrap();

    let err = sending.await.unwrap().unwrap_err();
    assert_eq!(err.to_string(), "The WhatsApp Web tab disconnected.");
    wait_until("closed", || hub.lock().unwrap().link_status == LinkStatus::Closed).await;
}
