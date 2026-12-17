//! Chat permissions and the message log, kept in memory and in settings.json / messages.jsonl.
//! The on-disk format matches the TypeScript hub, so both can read the same data folder.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::api::SharedHub;
use crate::chrome::ExtensionLink;

const DEFAULT_SIGNATURE: &str = "🤖 ";
const NO_TAB: &str = "The WhatsApp Web tab is not connected.";
/// Appends between checks of the file size, so compaction does not run on every write.
const COMPACT_EVERY: usize = 500;
const MAX_TEXT: usize = 4096;
/// Events waiting for a slow SSE client. Older ones are dropped for that client.
const EVENT_BUFFER: usize = 256;

/// 'connecting' is the reconnect right after a scan; 'loggedOut' means the phone unlinked this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkStatus {
    Starting,
    Qr,
    Connecting,
    Open,
    Closed,
    LoggedOut,
}

impl LinkStatus {
    /// The name the API uses, for error messages.
    fn label(self) -> &'static str {
        match self {
            LinkStatus::Starting => "starting",
            LinkStatus::Qr => "qr",
            LinkStatus::Connecting => "connecting",
            LinkStatus::Open => "open",
            LinkStatus::Closed => "closed",
            LinkStatus::LoggedOut => "loggedOut",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub id: String,
    pub name: String,
    pub watched: bool,
    pub may_reply: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_message_at: Option<i64>,
}

/// One line of messages.jsonl. `seq` is the cursor: strictly increasing across all chats.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    pub chat_id: String,
    pub sender: String,
    pub from_me: bool,
    pub text: String,
    /// ms since epoch
    pub timestamp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<bool>,
    pub seq: u64,
    pub chat_name: String,
    /// True when the agent sent this message through wawatch.
    pub from_agent: bool,
}

/// A message as a transport delivers it, before the hub assigns a cursor.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Incoming {
    pub id: String,
    pub chat_id: String,
    pub sender: String,
    pub from_me: bool,
    pub text: String,
    pub timestamp: i64,
    pub history: Option<bool>,
}

/// A chat as a transport sees it.
#[derive(Clone, Debug, Deserialize)]
pub struct ChatRef {
    pub id: String,
    pub name: String,
}

pub struct HubOptions {
    /// Folder for settings.json and messages.jsonl. None keeps everything in memory.
    pub data_dir: Option<PathBuf>,
    /// Prefix for agent messages. A blank value falls back to the default.
    pub signature: String,
    /// Newest messages kept in memory and in messages.jsonl.
    pub max_messages: usize,
}

/// What the UI and the API hear. Live updates for SSE clients.
#[derive(Clone, Debug)]
pub enum HubEvent {
    State,
    Message(Message),
}

#[derive(Debug)]
pub enum HubError {
    UnknownChat(String),
    Io(io::Error),
    EmptySignature,
    NotAllowed(String),
    EmptyText,
    TextTooLong,
    NotConnected(String),
    Transport(String),
    ImagesNotSupported,
}

impl fmt::Display for HubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HubError::UnknownChat(id) => write!(f, "Unknown chat: {id}"),
            HubError::Io(e) => write!(f, "{e}"),
            HubError::EmptySignature => write!(f, "Signature cannot be empty."),
            HubError::NotAllowed(name) => {
                write!(f, "Sending to \"{name}\" is not allowed. Ask the user to turn on \"May reply\" for it in the wawatch UI.")
            }
            HubError::EmptyText => write!(f, "Message text is empty."),
            HubError::TextTooLong => write!(f, "Message text is longer than {MAX_TEXT} characters."),
            HubError::NotConnected(status) => write!(f, "WhatsApp is not connected (status: {status})."),
            HubError::Transport(msg) => write!(f, "{msg}"),
            HubError::ImagesNotSupported => write!(f, "Sending images is not supported by the WhatsApp Web extension yet."),
        }
    }
}

impl From<io::Error> for HubError {
    fn from(e: io::Error) -> Self {
        HubError::Io(e)
    }
}

#[derive(Serialize, Deserialize)]
struct SettingsFile {
    #[serde(default)]
    chats: Vec<Chat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
}

pub struct Hub {
    pub link_status: LinkStatus,
    pub signature: String,
    chat_map: BTreeMap<String, Chat>,
    log: Vec<Message>,
    seq: u64,
    data_dir: Option<PathBuf>,
    /// Set only after the user edits the signature; wins over the CLI value on start.
    saved_signature: Option<String>,
    max_messages: usize,
    /// Lines in messages.jsonl, as far as this process knows.
    file_lines: usize,
    appends_since_compact: usize,
    events: broadcast::Sender<HubEvent>,
    /// The WhatsApp Web socket. None until the chrome transport is started.
    link: Option<Arc<ExtensionLink>>,
}

impl Hub {
    pub fn new(opts: HubOptions) -> io::Result<Self> {
        let signature = if opts.signature.trim().is_empty() { DEFAULT_SIGNATURE.to_string() } else { opts.signature };
        let mut hub = Hub {
            link_status: LinkStatus::Starting,
            signature,
            chat_map: BTreeMap::new(),
            log: Vec::new(),
            seq: 0,
            data_dir: opts.data_dir,
            saved_signature: None,
            max_messages: opts.max_messages,
            file_lines: 0,
            appends_since_compact: 0,
            events: broadcast::channel(EVENT_BUFFER).0,
            link: None,
        };
        if let Some(dir) = hub.data_dir.clone() {
            hub.load(&dir)?;
        }
        Ok(hub)
    }

    // ---- transport side ----

    /// Adds chats from the transport. Keeps permissions when a chat list repeats.
    pub fn chats(&mut self, list: &[ChatRef]) {
        let mut changed = false;
        for c in list {
            if let Some(existing) = self.chat_map.get_mut(&c.id) {
                if !c.name.is_empty() && existing.name != c.name {
                    existing.name.clone_from(&c.name);
                    changed = true;
                }
            } else {
                let name = if c.name.is_empty() { c.id.clone() } else { c.name.clone() };
                self.chat_map.insert(
                    c.id.clone(),
                    Chat { id: c.id.clone(), name, watched: false, may_reply: false, last_message_at: None },
                );
                changed = true;
            }
        }
        if changed {
            self.emit(HubEvent::State);
        }
    }

    pub fn message(&mut self, m: Incoming) -> io::Result<()> {
        self.record(m, false).map(|_| ())
    }

    // ---- user (UI) actions ----

    /// Sorted: watched first, then newest activity, then name.
    /// shortcut: name sort is byte order, not locale order; upgrade if chat names need locale sorting.
    pub fn list_chats(&self) -> Vec<Chat> {
        let mut out: Vec<Chat> = self.chat_map.values().cloned().collect();
        out.sort_by(|a, b| {
            b.watched
                .cmp(&a.watched)
                .then(b.last_message_at.unwrap_or(0).cmp(&a.last_message_at.unwrap_or(0)))
                .then(a.name.cmp(&b.name))
                .then(a.id.cmp(&b.id))
        });
        out
    }

    pub fn get_chat(&self, id: &str) -> Option<&Chat> {
        self.chat_map.get(id)
    }

    /// Changes permissions. Turning "watch" off also turns "may reply" off.
    pub fn set_permissions(&mut self, id: &str, watched: Option<bool>, may_reply: Option<bool>) -> Result<Chat, HubError> {
        // Lets the user allow a new individual number before it has ever chatted with this account.
        if !self.chat_map.contains_key(id) && is_individual_chat(id) {
            let chat = Chat { id: id.to_string(), name: id.to_string(), watched: false, may_reply: false, last_message_at: None };
            self.chat_map.insert(id.to_string(), chat);
        }
        let chat = self.chat_map.get_mut(id).ok_or_else(|| HubError::UnknownChat(id.to_string()))?;
        if let Some(w) = watched {
            chat.watched = w;
        }
        if let Some(m) = may_reply {
            chat.may_reply = m;
        }
        if may_reply == Some(true) {
            chat.watched = true; // replying needs reading
        }
        if !chat.watched {
            chat.may_reply = false;
        }
        let out = chat.clone();
        self.save()?;
        self.emit(HubEvent::State);
        Ok(out)
    }

    /// Changes the signature and saves it. Empty text is refused: every agent message must say it is AI.
    pub fn set_signature(&mut self, text: &str) -> Result<String, HubError> {
        if text.trim().is_empty() {
            return Err(HubError::EmptySignature);
        }
        self.signature = text.to_string();
        self.saved_signature = Some(text.to_string());
        self.save()?;
        self.emit(HubEvent::State);
        Ok(text.to_string())
    }

    pub fn set_link(&mut self, link: Arc<ExtensionLink>) {
        self.link = Some(link);
    }

    pub fn link(&self) -> Option<Arc<ExtensionLink>> {
        self.link.clone()
    }

    pub fn set_status(&mut self, status: LinkStatus) {
        self.link_status = status;
        self.emit(HubEvent::State);
    }

    fn may_reply_to(&self, chat_id: &str) -> Result<(), HubError> {
        let chat = self.chat_map.get(chat_id).ok_or_else(|| HubError::UnknownChat(chat_id.to_string()))?;
        if !chat.may_reply {
            return Err(HubError::NotAllowed(chat.name.clone()));
        }
        Ok(())
    }

    /// Live updates for SSE clients. Each subscriber sees the events sent after it subscribed.
    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }

    // ---- agent reads ----

    /// Messages in watched chats with seq > since (optionally one chat), oldest first.
    /// With no cursor, returns the newest `limit` messages; with a cursor, the next `limit`.
    pub fn read(&self, since: Option<u64>, chat_id: Option<&str>, limit: usize) -> Vec<Message> {
        let from = since.unwrap_or(0);
        let out: Vec<&Message> = self
            .log
            .iter()
            .filter(|m| {
                m.seq > from
                    && chat_id.is_none_or(|c| m.chat_id == c)
                    && self.chat_map.get(&m.chat_id).is_some_and(|c| c.watched)
            })
            .collect();
        let picked = if since.is_none() { &out[out.len().saturating_sub(limit)..] } else { &out[..limit.min(out.len())] };
        picked.iter().map(|m| (*m).clone()).collect()
    }

    pub fn cursor(&self) -> u64 {
        self.seq
    }

    // ---- internals ----

    fn record(&mut self, m: Incoming, from_agent: bool) -> io::Result<Message> {
        let chat = self.chat_map.entry(m.chat_id.clone()).or_insert_with(|| Chat {
            id: m.chat_id.clone(),
            name: m.chat_id.clone(),
            watched: false,
            may_reply: false,
            last_message_at: None,
        });
        chat.last_message_at = Some(chat.last_message_at.unwrap_or(0).max(m.timestamp));
        let (watched, chat_name) = (chat.watched, chat.name.clone());
        self.seq += 1;
        let msg = Message {
            id: m.id,
            chat_id: m.chat_id,
            sender: m.sender,
            from_me: m.from_me,
            text: m.text,
            timestamp: m.timestamp,
            history: m.history,
            seq: self.seq,
            chat_name,
            from_agent,
        };
        self.log.push(msg.clone());
        if self.log.len() > self.max_messages {
            let excess = self.log.len() - self.max_messages;
            self.log.drain(..excess);
        }
        // Only watched chats and agent messages reach the disk and the SSE clients.
        if watched || from_agent {
            if let Some(dir) = self.data_dir.clone() {
                self.append_line(&dir, &msg)?;
            }
            self.emit(HubEvent::Message(msg.clone()));
        }
        Ok(msg)
    }

    fn emit(&self, event: HubEvent) {
        // No subscriber is fine: nobody is watching the UI.
        let _ = self.events.send(event);
    }

    fn append_line(&mut self, dir: &Path, msg: &Message) -> io::Result<()> {
        let file = dir.join("messages.jsonl");
        let mut f = OpenOptions::new().create(true).append(true).open(&file)?;
        writeln!(f, "{}", serde_json::to_string(msg).map_err(io::Error::other)?)?;
        self.file_lines += 1;
        self.appends_since_compact += 1;
        if self.appends_since_compact >= COMPACT_EVERY {
            self.appends_since_compact = 0;
            if self.file_lines > self.max_messages {
                self.compact(&file)?;
            }
        }
        Ok(())
    }

    fn load(&mut self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let settings = dir.join("settings.json");
        if settings.exists() {
            let data: SettingsFile = serde_json::from_str(&fs::read_to_string(&settings)?).map_err(io::Error::other)?;
            for c in data.chats {
                self.chat_map.insert(c.id.clone(), c);
            }
            if let Some(sig) = data.signature.filter(|s| !s.trim().is_empty()) {
                self.signature = sig.clone();
                self.saved_signature = Some(sig);
            }
        }
        let messages = dir.join("messages.jsonl");
        if messages.exists() {
            let text = fs::read_to_string(&messages)?;
            let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
            for line in &lines {
                let m: Message = serde_json::from_str(line).map_err(io::Error::other)?;
                self.seq = self.seq.max(m.seq);
                self.log.push(m);
            }
            self.file_lines = lines.len();
            if self.log.len() > self.max_messages {
                let excess = self.log.len() - self.max_messages;
                self.log.drain(..excess);
            }
            if lines.len() > self.max_messages {
                self.compact(&messages)?;
            }
        }
        Ok(())
    }

    /// Keeps the newest max_messages lines. Writes a temp file, then renames it over the original.
    fn compact(&mut self, file: &Path) -> io::Result<()> {
        let text = fs::read_to_string(file)?;
        let lines: Vec<&str> = text.split('\n').filter(|l| !l.is_empty()).collect();
        let kept = &lines[lines.len().saturating_sub(self.max_messages)..];
        let mut out = String::new();
        for line in kept {
            out.push_str(line);
            out.push('\n');
        }
        let mut tmp = file.as_os_str().to_owned();
        tmp.push(".tmp");
        fs::write(&tmp, out)?;
        fs::rename(&tmp, file)?;
        self.file_lines = kept.len();
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        let Some(dir) = &self.data_dir else { return Ok(()) };
        // Persist only chats with a permission, so the file holds no full chat list.
        let chats: Vec<Chat> = self.chat_map.values().filter(|c| c.watched || c.may_reply).cloned().collect();
        let settings = SettingsFile { chats, signature: self.saved_signature.clone() };
        fs::write(dir.join("settings.json"), serde_json::to_string_pretty(&settings).map_err(io::Error::other)?)
    }
}

/// Checks the send rules, sends through the WhatsApp Web tab, then records the agent's message.
/// The hub lock is never held across the await.
pub async fn send_text(hub: &SharedHub, chat_id: &str, text: &str) -> Result<Message, HubError> {
    let (link, full) = {
        let h = hub.lock().unwrap();
        h.may_reply_to(chat_id)?;
        if text.trim().is_empty() {
            return Err(HubError::EmptyText);
        }
        // Counts UTF-16 units, as the TypeScript hub does with string length.
        if text.encode_utf16().count() > MAX_TEXT {
            return Err(HubError::TextTooLong);
        }
        if h.link_status != LinkStatus::Open {
            return Err(HubError::NotConnected(h.link_status.label().into()));
        }
        let link = h.link.clone().ok_or_else(|| HubError::Transport(NO_TAB.into()))?;
        (link, format!("{}{text}", h.signature))
    };
    let message_id = link.send(chat_id, &full).await.map_err(HubError::Transport)?;
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    let sent = Incoming {
        id: message_id,
        chat_id: chat_id.into(),
        sender: "me".into(),
        from_me: true,
        text: full,
        timestamp,
        history: None,
    };
    Ok(hub.lock().unwrap().record(sent, true)?)
}

/// Same chat rules as `send_text`. No extension message exists for images, so every image is refused.
pub async fn send_image(hub: &SharedHub, chat_id: &str) -> Result<Message, HubError> {
    hub.lock().unwrap().may_reply_to(chat_id)?;
    Err(HubError::ImagesNotSupported)
}

/// An individual chat (phone number), not a group: 6 to 15 digits, then "@c.us".
fn is_individual_chat(id: &str) -> bool {
    match id.strip_suffix("@c.us") {
        Some(num) => (6..=15).contains(&num.len()) && num.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}
