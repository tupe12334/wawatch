//! The Chrome transport: a WebSocket from the wawatch extension, which relays WhatsApp Web.
//! Port of src/chrome.ts. The frames match what extension/bridge.js and content.js send and read.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{Message as WsMessage, WebSocket};
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use crate::api::SharedHub;
use crate::hub::{ChatRef, Incoming, LinkStatus};

const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a sent text is recognised when WhatsApp echoes it back.
const ECHO_WINDOW: Duration = Duration::from_secs(60);
const NOT_CONNECTED: &str = "The WhatsApp Web tab is not connected.";
const DISCONNECTED: &str = "The WhatsApp Web tab disconnected.";
const TIMED_OUT: &str = "Sending timed out.";

/// Constant-time token check. A missing or wrong token fails.
pub fn token_matches(given: Option<&str>, expected: &str) -> bool {
    match given {
        Some(g) if !g.is_empty() && !expected.is_empty() => {
            let (a, b) = (g.as_bytes(), expected.as_bytes());
            a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
        }
        _ => false,
    }
}

/// Frames from the extension. A frame that does not parse is ignored.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum Inbound {
    Chats { chats: Vec<ChatRef> },
    Message { message: Incoming },
    Sent { req_id: u64, message_id: String },
    SendError { req_id: u64, error: String },
}

/// The send frame for the extension. Field order is the wire order.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SendFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    req_id: u64,
    chat_id: &'a str,
    text: &'a str,
}

/// The one extension socket, the token, and the sends that wait for an answer.
pub struct ExtensionLink {
    pub token: String,
    state: Mutex<LinkState>,
}

#[derive(Default)]
struct LinkState {
    socket: Option<Session>,
    /// Sessions started so far. Gives each socket its own id.
    sessions: u64,
    next_req: u64,
    pending: HashMap<u64, oneshot::Sender<Result<String, String>>>,
    /// Text of each recent send, with the instant its echo window closes.
    recent_sends: HashMap<String, Vec<Instant>>,
}

struct Session {
    id: u64,
    tx: mpsc::UnboundedSender<String>,
}

impl ExtensionLink {
    /// Reads the token from the data folder, or makes one, and writes it back for the extension to read.
    pub fn start(data_dir: &Path) -> io::Result<Self> {
        let file = data_dir.join("extension-token");
        let saved = if file.exists() { fs::read_to_string(&file)?.trim().to_string() } else { String::new() };
        let token = if saved.is_empty() { random_token() } else { saved };
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&file)?;
        writeln!(f, "{token}")?;
        Ok(ExtensionLink { token, state: Mutex::new(LinkState::default()) })
    }

    /// Sends one text to a chat through the open socket, then waits up to 30 s for the extension's answer.
    pub async fn send(&self, chat_id: &str, text: &str) -> Result<String, String> {
        let (req_id, rx) = {
            let mut st = self.state.lock().unwrap();
            let tx = st.socket.as_ref().ok_or(NOT_CONNECTED)?.tx.clone();
            let now = Instant::now();
            st.recent_sends.retain(|_, expiries| {
                expiries.retain(|e| *e > now);
                !expiries.is_empty()
            });
            st.recent_sends.entry(text.to_string()).or_default().push(now + ECHO_WINDOW);
            st.next_req += 1;
            let req_id = st.next_req;
            let (done, rx) = oneshot::channel();
            st.pending.insert(req_id, done);
            let frame = serde_json::to_string(&SendFrame { kind: "send", req_id, chat_id, text }).expect("send frame is plain data");
            if tx.send(frame).is_err() {
                st.pending.remove(&req_id);
                return Err(NOT_CONNECTED.into());
            }
            (req_id, rx)
        };
        match tokio::time::timeout(SEND_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(DISCONNECTED.into()),
            Err(_) => {
                self.state.lock().unwrap().pending.remove(&req_id);
                Err(TIMED_OUT.into())
            }
        }
    }

    /// A new socket replaces the old one. The old sender drops, which closes the old socket.
    fn connect(&self, tx: mpsc::UnboundedSender<String>) -> u64 {
        let mut st = self.state.lock().unwrap();
        st.sessions += 1;
        let id = st.sessions;
        st.socket = Some(Session { id, tx });
        id
    }

    /// Ends a session. Returns true only when it was the current socket; then every pending send fails.
    fn disconnect(&self, id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.socket.as_ref().map(|s| s.id) != Some(id) {
            return false;
        }
        st.socket = None;
        for (_, done) in st.pending.drain() {
            let _ = done.send(Err(DISCONNECTED.into()));
        }
        true
    }

    fn settle(&self, req_id: u64, result: Result<String, String>) {
        if let Some(done) = self.state.lock().unwrap().pending.remove(&req_id) {
            let _ = done.send(result);
        }
    }

    /// True when this message is the echo of a text we sent. Each send is recognised once, by text only:
    /// the echo may carry the chat's @lid id instead of the @c.us id we sent to.
    fn take_echo(&self, m: &Incoming) -> bool {
        if !m.from_me {
            return false;
        }
        let mut st = self.state.lock().unwrap();
        let now = Instant::now();
        let Some(expiries) = st.recent_sends.get_mut(&m.text) else { return false };
        let Some(i) = expiries.iter().position(|e| *e > now) else { return false };
        expiries.remove(i);
        if expiries.is_empty() {
            st.recent_sends.remove(&m.text);
        }
        true
    }
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs one extension socket until it closes. Frames go to the hub; sends settle through the link.
pub async fn run_socket(hub: SharedHub, link: Arc<ExtensionLink>, ws: WebSocket) {
    let (mut sink, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let id = link.connect(tx);
    hub.lock().unwrap().set_status(LinkStatus::Open);
    // One writer task per socket. It ends when this session is replaced or closed, and then closes the socket.
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            if sink.send(WsMessage::Text(frame.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    while let Some(Ok(frame)) = stream.next().await {
        if let WsMessage::Text(text) = frame {
            receive(&hub, &link, &text);
        }
    }
    if link.disconnect(id) {
        hub.lock().unwrap().set_status(LinkStatus::Closed);
    }
}

fn receive(hub: &SharedHub, link: &ExtensionLink, raw: &str) {
    let Ok(frame) = serde_json::from_str::<Inbound>(raw) else { return };
    match frame {
        Inbound::Chats { chats } => hub.lock().unwrap().chats(&chats),
        Inbound::Message { message } => {
            if link.take_echo(&message) {
                return;
            }
            if let Err(e) = hub.lock().unwrap().message(message) {
                eprintln!("wawatch: event=message_not_saved error=\"{e}\"");
            }
        }
        Inbound::Sent { req_id, message_id } => link.settle(req_id, Ok(message_id)),
        Inbound::SendError { req_id, error } => link.settle(req_id, Err(error)),
    }
}
