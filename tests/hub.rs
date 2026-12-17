// Ported from test/hub.test.ts: store, read, send refusal and events. The wait and MCP tests come in later PRs.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use wawatch::api::SharedHub;
use wawatch::hub::{send_text, ChatRef, Hub, HubError, HubOptions, Incoming};

const WATCHED: &str = "111@s.whatsapp.net";
const TS: i64 = 1_700_000_000_000;

/// A temp folder, removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("wawatch-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Opens a hub that knows the four demo chats, as the TypeScript MockTransport does on start.
fn open(data_dir: Option<PathBuf>, max_messages: usize) -> Hub {
    let mut hub = Hub::new(HubOptions { data_dir, signature: "🤖 ".into(), max_messages }).unwrap();
    let demo = [("111@s.whatsapp.net", "Alice"), ("222@s.whatsapp.net", "Bob"), ("333@g.us", "Family trip"), ("444@g.us", "Book club")];
    hub.chats(&demo.map(|(id, name)| ChatRef { id: id.into(), name: name.into() }));
    hub
}

fn incoming(chat_id: &str, text: &str) -> Incoming {
    Incoming {
        id: format!("in-{text}"),
        chat_id: chat_id.into(),
        sender: "someone".into(),
        from_me: false,
        text: text.into(),
        timestamp: TS,
        history: None,
    }
}

fn texts(hub: &Hub) -> Vec<String> {
    hub.read(None, None, 1000).into_iter().map(|m| m.text).collect()
}

#[test]
fn uses_the_default_signature_when_the_configured_one_is_blank() {
    for signature in ["", "   "] {
        let hub = Hub::new(HubOptions { data_dir: None, signature: signature.into(), max_messages: 5000 }).unwrap();
        assert_eq!(hub.signature, "🤖 ");
    }
}

#[test]
fn hides_messages_from_chats_that_are_not_watched() {
    let mut hub = open(None, 5000);
    hub.message(incoming(WATCHED, "secret")).unwrap();
    assert!(texts(&hub).is_empty());
    hub.set_permissions(WATCHED, Some(true), None).unwrap();
    hub.message(incoming(WATCHED, "hello")).unwrap();
    assert_eq!(texts(&hub), ["secret", "hello"]);
}

#[test]
fn keeps_permissions_when_the_chat_list_is_sent_again() {
    let mut hub = open(None, 5000);
    hub.chats(&[ChatRef { id: WATCHED.into(), name: "Old".into() }]);
    hub.set_permissions(WATCHED, Some(true), Some(true)).unwrap();
    hub.chats(&[ChatRef { id: WATCHED.into(), name: "New".into() }]);
    let chat = hub.list_chats().into_iter().find(|c| c.id == WATCHED).unwrap();
    assert_eq!(chat.name, "New");
    assert!(chat.watched && chat.may_reply);
}

#[test]
fn reads_only_messages_after_the_cursor() {
    let mut hub = open(None, 5000);
    hub.set_permissions(WATCHED, Some(true), None).unwrap();
    hub.message(incoming(WATCHED, "one")).unwrap();
    let cursor = hub.cursor();
    hub.message(incoming(WATCHED, "two")).unwrap();
    let after: Vec<String> = hub.read(Some(cursor), None, 50).into_iter().map(|m| m.text).collect();
    assert_eq!(after, ["two"]);
}

#[test]
fn turning_watch_off_also_turns_may_reply_off() {
    let mut hub = open(None, 5000);
    hub.set_permissions(WATCHED, None, Some(true)).unwrap();
    let chat = hub.get_chat(WATCHED).unwrap();
    assert!(chat.watched && chat.may_reply);
    hub.set_permissions(WATCHED, Some(false), None).unwrap();
    let chat = hub.get_chat(WATCHED).unwrap();
    assert!(!chat.watched && !chat.may_reply);
}

#[test]
fn lets_the_user_allow_a_new_individual_chat_but_not_a_group_or_junk_id() {
    let mut hub = open(None, 5000);
    hub.set_permissions("5511234567@c.us", None, Some(true)).unwrap();
    let chat = hub.get_chat("5511234567@c.us").unwrap();
    assert_eq!(chat.name, "5511234567@c.us");
    assert!(chat.watched && chat.may_reply);
    assert!(hub.set_permissions("999111@g.us", Some(true), None).is_err());
    assert!(hub.set_permissions("junk", None, Some(true)).is_err());
}

#[test]
fn keeps_permissions_and_watched_messages_across_restarts() {
    let dir = TempDir::new();
    let mut first = open(Some(dir.0.clone()), 5000);
    first.set_permissions("222@s.whatsapp.net", None, Some(true)).unwrap();
    first.message(incoming("222@s.whatsapp.net", "kept")).unwrap();
    first.message(incoming("111@s.whatsapp.net", "not stored")).unwrap();
    drop(first);

    let second = open(Some(dir.0.clone()), 5000);
    let chat = second.get_chat("222@s.whatsapp.net").unwrap();
    assert!(chat.watched && chat.may_reply);
    assert_eq!(texts(&second), ["kept"]);
    assert!(second.cursor() >= 1);
}

#[test]
fn caps_stored_messages_after_many_appends_and_keeps_an_old_cursor_valid() {
    let dir = TempDir::new();
    let mut hub = open(Some(dir.0.clone()), 10);
    hub.set_permissions(WATCHED, Some(true), None).unwrap();
    for i in 1..=3 {
        hub.message(incoming(WATCHED, &format!("m{i}"))).unwrap();
    }
    let cursor = hub.cursor(); // taken before the first compaction (at append 500)
    for i in 4..=603 {
        hub.message(incoming(WATCHED, &format!("m{i}"))).unwrap();
    }

    assert_eq!(hub.read(None, None, 1000).len(), 10);
    let newer: Vec<u64> = hub.read(Some(cursor), None, 1000).iter().map(|m| m.seq).collect();
    assert_eq!(newer, (594..=603).collect::<Vec<u64>>());

    // A restart reloads the compacted file, which must hold only the newest 10 lines.
    let reopened = open(Some(dir.0.clone()), 10);
    let lines = fs::read_to_string(dir.0.join("messages.jsonl")).unwrap().lines().count();
    assert_eq!(lines, 10);
    let reopened_newer: Vec<u64> = reopened.read(Some(cursor), None, 1000).iter().map(|m| m.seq).collect();
    assert_eq!(reopened_newer, newer);
    assert_eq!(reopened.cursor(), 603);
}

#[test]
fn trims_the_stored_log_to_the_cap_on_load() {
    let dir = TempDir::new();
    let mut first = open(Some(dir.0.clone()), 5000);
    first.set_permissions(WATCHED, Some(true), None).unwrap();
    for i in 1..=25 {
        first.message(incoming(WATCHED, &format!("m{i}"))).unwrap();
    }
    drop(first);

    let second = open(Some(dir.0.clone()), 10);
    let expected: Vec<String> = (16..=25).map(|i| format!("m{i}")).collect();
    assert_eq!(texts(&second), expected);
    assert_eq!(fs::read_to_string(dir.0.join("messages.jsonl")).unwrap().lines().count(), 10);
}

#[test]
fn settings_file_keeps_the_typescript_format() {
    let dir = TempDir::new();
    let mut hub = open(Some(dir.0.clone()), 5000);
    hub.set_permissions(WATCHED, Some(true), Some(true)).unwrap();
    hub.message(incoming(WATCHED, "hi")).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.0.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["chats"][0]["id"], WATCHED);
    assert_eq!(settings["chats"][0]["mayReply"], true);
    assert!(settings.get("signature").is_none());
    let line: serde_json::Value = serde_json::from_str(fs::read_to_string(dir.0.join("messages.jsonl")).unwrap().lines().next().unwrap()).unwrap();
    for key in ["id", "chatId", "sender", "fromMe", "text", "timestamp", "seq", "chatName", "fromAgent"] {
        assert!(line.get(key).is_some(), "missing {key}");
    }
}

#[tokio::test]
async fn refuses_to_send_unless_the_user_allowed_replies_then_needs_a_connection() {
    let hub: SharedHub = Arc::new(Mutex::new(open(None, 5000)));
    hub.lock().unwrap().set_permissions(WATCHED, Some(true), None).unwrap();
    let denied = send_text(&hub, WATCHED, "hi").await.unwrap_err();
    assert!(denied.to_string().contains("not allowed"), "{denied}");

    hub.lock().unwrap().set_permissions(WATCHED, None, Some(true)).unwrap();
    let starting = send_text(&hub, WATCHED, "line 1\n1. line 2").await.unwrap_err();
    assert_eq!(starting.to_string(), "WhatsApp is not connected (status: starting).");
    assert!(matches!(send_text(&hub, WATCHED, "   ").await, Err(HubError::EmptyText)));
    assert!(matches!(send_text(&hub, WATCHED, &"x".repeat(4097)).await, Err(HubError::TextTooLong)));
    assert!(matches!(send_text(&hub, WATCHED, &"x".repeat(4096)).await, Err(HubError::NotConnected(_))));
    assert!(matches!(send_text(&hub, "999@g.us", "hi").await, Err(HubError::UnknownChat(_))));
}

#[test]
fn refuses_an_empty_signature_and_keeps_the_old_one() {
    let mut hub = open(None, 5000);
    assert!(hub.set_signature("   ").is_err());
    assert_eq!(hub.signature, "🤖 ");
    assert_eq!(hub.set_signature("🧪 ").unwrap(), "🧪 ");
    assert_eq!(hub.signature, "🧪 ");
}

#[test]
fn announces_only_visible_messages_to_subscribers() {
    let mut hub = open(None, 5000);
    let mut events = hub.subscribe();
    hub.message(incoming(WATCHED, "unwatched")).unwrap();
    assert!(events.try_recv().is_err(), "a message from an unwatched chat was announced");
    hub.set_permissions(WATCHED, Some(true), None).unwrap();
    hub.message(incoming(WATCHED, "live")).unwrap();
    assert!(matches!(events.try_recv(), Ok(wawatch::hub::HubEvent::State)));
    match events.try_recv() {
        Ok(wawatch::hub::HubEvent::Message(m)) => assert_eq!(m.text, "live"),
        other => panic!("expected a message event, got {other:?}"),
    }
}

#[test]
fn announces_state_changes_and_new_messages_to_subscribers() {
    let mut hub = open(None, 5000);
    let mut events = hub.subscribe();
    hub.set_permissions(WATCHED, Some(true), None).unwrap();
    assert!(matches!(events.try_recv(), Ok(wawatch::hub::HubEvent::State)));
    hub.message(incoming(WATCHED, "live")).unwrap();
    match events.try_recv() {
        Ok(wawatch::hub::HubEvent::Message(m)) => assert_eq!(m.text, "live"),
        other => panic!("expected a message event, got {other:?}"),
    }
}
