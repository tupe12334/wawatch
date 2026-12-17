// Ported from test/server.test.ts: the HTTP API safety, reply signature, send refusal and events parts.
// The MCP, pairing and webhook tests come in later PRs.

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::time::timeout;
use tower::ServiceExt;
use wawatch::api::{router, SharedHub};
use wawatch::hub::{ChatRef, Hub, HubOptions, Incoming, LinkStatus};

const WATCHED: &str = "333@g.us";
const ALICE: &str = "111@s.whatsapp.net";
const HOST: &str = "127.0.0.1:4747";
const JSON: (&str, &str) = ("content-type", "application/json");
const TS: i64 = 1_700_000_000_000; // 2023-11-14T22:13:20.000Z

/// A temp folder, removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("wawatch-api-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn shared_hub() -> SharedHub {
    let hub = Hub::new(HubOptions { data_dir: None, signature: "[bot] ".into(), max_messages: 5000 }).unwrap();
    Arc::new(Mutex::new(hub))
}

/// Makes the group known and lets the agent read it, as a transport and the UI would.
fn watch_family_trip(h: &mut Hub) {
    h.chats(&[ChatRef { id: WATCHED.into(), name: "Family trip".into() }]);
    h.set_permissions(WATCHED, Some(true), None).unwrap();
}

fn incoming(chat_id: &str, text: &str) -> Incoming {
    Incoming {
        id: format!("in-{text}"),
        chat_id: chat_id.into(),
        sender: "Dana".into(),
        from_me: false,
        text: text.into(),
        timestamp: TS,
        history: None,
    }
}

/// A request with the local Host header, plus any extra headers.
fn local(method: &str, uri: &str, extra: &[(&str, &str)], body: &str) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri).header("host", HOST).header("content-length", body.len().to_string());
    for (k, v) in extra {
        b = b.header(*k, *v);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

async fn send_request(hub: &SharedHub, req: Request<Body>) -> (StatusCode, Value) {
    let res = router(hub.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn get(hub: &SharedHub, uri: &str, host: &str) -> (StatusCode, Value) {
    let req = Request::builder().uri(uri).header("host", host).body(Body::empty()).unwrap();
    send_request(hub, req).await
}

#[tokio::test]
async fn state_reports_status_chats_and_recent_messages() {
    let hub = shared_hub();
    {
        let mut h = hub.lock().unwrap();
        h.link_status = LinkStatus::Open;
        watch_family_trip(&mut h);
        h.message(incoming(WATCHED, "When is the train?")).unwrap();
    }
    let (status, body) = get(&hub, "/api/state", "127.0.0.1:4747").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "open");
    assert_eq!(body["signature"], "[bot] ");
    assert_eq!(body["webhook"], false);
    assert!(body.get("qr").is_none());
    assert_eq!(body["chats"][0]["name"], "Family trip");
    assert_eq!(body["chats"][0]["watched"], true);
    assert_eq!(body["messages"][0]["text"], "When is the train?");
    assert_eq!(body["messages"][0]["seq"], 1);
}

#[tokio::test]
async fn messages_page_forward_from_a_cursor_with_the_agent_view() {
    let hub = shared_hub();
    {
        let mut h = hub.lock().unwrap();
        watch_family_trip(&mut h);
        for text in ["one", "two", "three"] {
            h.message(incoming(WATCHED, text)).unwrap();
        }
    }
    let (status, body) = get(&hub, "/api/messages?since=1&limit=10", "localhost:4747").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["cursor"], 3);
    assert_eq!(
        body["messages"][0],
        json!({
            "cursor": 2,
            "chat_id": WATCHED,
            "chat": "Family trip",
            "from": "Dana",
            "text": "two",
            "time": "2023-11-14T22:13:20.000Z",
        })
    );
    assert_eq!(body["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn messages_without_a_cursor_return_the_newest_and_limit_defaults_to_50() {
    let hub = shared_hub();
    {
        let mut h = hub.lock().unwrap();
        watch_family_trip(&mut h);
        for i in 1..=60 {
            h.message(incoming(WATCHED, &format!("m{i}"))).unwrap();
        }
    }
    let (_, body) = get(&hub, "/api/messages", "127.0.0.1:4747").await;
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 50);
    assert_eq!(msgs[0]["text"], "m11");
    assert_eq!(body["cursor"], 60);

    let (_, two) = get(&hub, "/api/messages?limit=2", "127.0.0.1:4747").await;
    assert_eq!(two["messages"][1]["text"], "m60");
}

#[tokio::test]
async fn messages_mark_agent_and_history_entries() {
    let hub = shared_hub();
    {
        let mut h = hub.lock().unwrap();
        watch_family_trip(&mut h);
        let mut old = incoming(WATCHED, "old");
        old.history = Some(true);
        h.message(old).unwrap();
    }
    let (_, body) = get(&hub, "/api/messages", "127.0.0.1:4747").await;
    assert_eq!(body["messages"][0]["history"], true);
}

#[tokio::test]
async fn non_numeric_cursor_returns_nothing_and_the_current_cursor() {
    let hub = shared_hub();
    {
        let mut h = hub.lock().unwrap();
        watch_family_trip(&mut h);
        h.message(incoming(WATCHED, "hi")).unwrap();
    }
    let (status, body) = get(&hub, "/api/messages?since=abc", "127.0.0.1:4747").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "messages": [], "cursor": 1 }));
}

#[tokio::test]
async fn refuses_foreign_host_headers_and_accepts_local_ones() {
    let hub = shared_hub();
    for host in ["evil.example", "evil.example:4747", "127.0.0.1.evil.example", ""] {
        assert_eq!(get(&hub, "/api/state", host).await.0, StatusCode::FORBIDDEN, "host {host:?}");
    }
    for host in ["localhost", "localhost:4747", "127.0.0.1:4747", "[::1]:4747"] {
        assert_eq!(get(&hub, "/api/state", host).await.0, StatusCode::OK, "host {host:?}");
    }
}

#[tokio::test]
async fn rejects_non_json_and_foreign_origin_writes_and_foreign_hosts() {
    let hub = shared_hub();
    hub.lock().unwrap().chats(&[ChatRef { id: ALICE.into(), name: "Alice".into() }]);
    let url = "/api/chats/111%40s.whatsapp.net";
    let body = r#"{"watched":true}"#;

    let plain = local("PATCH", url, &[("content-type", "text/plain")], body);
    assert_eq!(send_request(&hub, plain).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let foreign = local("PATCH", url, &[JSON, ("origin", "https://evil.example")], body);
    assert_eq!(send_request(&hub, foreign).await.0, StatusCode::FORBIDDEN);

    let local_origin = local("PATCH", url, &[JSON, ("origin", "http://localhost:5173")], body);
    let (status, ok) = send_request(&hub, local_origin).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ok, json!({ "id": ALICE, "name": "Alice", "watched": true, "mayReply": false }));

    // A web page cannot choose its Host header, so a rebinding page is refused here.
    let rebind = Request::builder()
        .method("PATCH")
        .uri(url)
        .header("host", "evil.example")
        .header(JSON.0, JSON.1)
        .body(Body::from(body))
        .unwrap();
    assert_eq!(send_request(&hub, rebind).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn patch_chat_sets_permissions_and_creates_only_individual_chats() {
    let hub = shared_hub();
    hub.lock().unwrap().chats(&[ChatRef { id: ALICE.into(), name: "Alice".into() }]);
    let url = "/api/chats/111%40s.whatsapp.net";

    let (_, may) = send_request(&hub, local("PATCH", url, &[JSON], r#"{"mayReply":true}"#)).await;
    assert_eq!((may["watched"].clone(), may["mayReply"].clone()), (json!(true), json!(true)));

    let (_, off) = send_request(&hub, local("PATCH", url, &[JSON], r#"{"watched":false}"#)).await;
    assert_eq!((off["watched"].clone(), off["mayReply"].clone()), (json!(false), json!(false)));

    let (status, bad) = send_request(&hub, local("PATCH", url, &[JSON], r#"{"watched":"yes"}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["error"], "watched and mayReply must be booleans");

    let (status, _) = send_request(&hub, local("PATCH", "/api/chats/333%40g.us", &[JSON], r#"{"watched":true}"#)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, new) = send_request(&hub, local("PATCH", "/api/chats/5511234567%40c.us", &[JSON], r#"{"mayReply":true}"#)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((new["watched"].clone(), new["mayReply"].clone()), (json!(true), json!(true)));
}

#[tokio::test]
async fn bodiless_writes_get_415() {
    let hub = shared_hub();
    // No Content-Length and no Transfer-Encoding: the request has no body at all.
    let bodiless = Request::builder().method("PATCH").uri("/api/signature").header("host", HOST).header(JSON.0, JSON.1).body(Body::empty()).unwrap();
    assert_eq!(send_request(&hub, bodiless).await.0, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn bad_json_gets_a_400_with_a_json_error() {
    let hub = shared_hub();
    let (status, body) = send_request(&hub, local("PATCH", "/api/signature", &[JSON], "{not json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, json!({ "error": "Request body is not valid JSON." }));

    let (status, empty) = send_request(&hub, local("POST", "/api/send", &[JSON], "")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(empty, json!({ "error": "Request body is not valid JSON." }));
}

#[tokio::test]
async fn signature_saves_over_http_refuses_empty_and_keeps_the_saved_one_after_restart() {
    let dir = TempDir::new();
    let opts = || HubOptions { data_dir: Some(dir.0.clone()), signature: "🤖 ".into(), max_messages: 5000 };
    let hub: SharedHub = Arc::new(Mutex::new(Hub::new(opts()).unwrap()));
    let patch = |body: &str| local("PATCH", "/api/signature", &[JSON], body);

    assert_eq!(send_request(&hub, patch(r#"{"signature":"   "}"#)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(send_request(&hub, patch(r#"{"signature":42}"#)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(hub.lock().unwrap().signature, "🤖 ");

    let (status, body) = send_request(&hub, patch(r#"{"signature":"🧪 "}"#)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "signature": "🧪 " }));

    // After a restart the saved value wins over the CLI value.
    let restarted = Hub::new(HubOptions { data_dir: Some(dir.0.clone()), signature: "🤖 ".into(), max_messages: 5000 }).unwrap();
    assert_eq!(restarted.signature, "🧪 ");
}

#[tokio::test]
async fn send_is_refused_until_the_user_allows_replies_then_needs_a_connection() {
    let hub = shared_hub();
    hub.lock().unwrap().chats(&[ChatRef { id: ALICE.into(), name: "Alice".into() }]);
    let send = |body: &str| local("POST", "/api/send", &[JSON], body);
    let body = format!(r#"{{"chat_id":"{ALICE}","text":"hi"}}"#);

    assert_eq!(send_request(&hub, send(r#"{"chat_id":"111@s.whatsapp.net"}"#)).await.0, StatusCode::BAD_REQUEST);

    let (status, denied) = send_request(&hub, send(&body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(denied["error"].as_str().unwrap().contains("not allowed"));

    hub.lock().unwrap().set_permissions(ALICE, None, Some(true)).unwrap();
    let (status, not_connected) = send_request(&hub, send(&body)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(not_connected["error"], "WhatsApp is not connected (status: starting).");

    let image = |body: &str| local("POST", "/api/send-image", &[JSON], body);
    assert_eq!(send_request(&hub, image(r#"{"chat_id":7}"#)).await.0, StatusCode::BAD_REQUEST);
    let (status, refused) = send_request(&hub, image(&format!(r#"{{"chat_id":"{ALICE}"}}"#))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(refused["error"], "Sending images is not supported by the WhatsApp Web extension yet.");
}

/// Reads the stream until `marker` appears, and returns everything read.
async fn read_until(body: &mut (impl futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin), marker: &str) -> String {
    let mut acc = String::new();
    while !acc.contains(marker) {
        let chunk = timeout(Duration::from_secs(5), body.next()).await.expect("no event in 5 s").expect("stream ended").unwrap();
        acc.push_str(&String::from_utf8_lossy(&chunk));
    }
    acc
}

#[tokio::test]
async fn events_send_state_changes_and_only_visible_messages() {
    let hub = shared_hub();
    let req = local("GET", "/api/events", &[], "");
    let res = router(hub.clone()).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "text/event-stream");
    let mut body = Box::pin(res.into_body().into_data_stream());

    {
        let mut h = hub.lock().unwrap();
        h.chats(&[ChatRef { id: WATCHED.into(), name: "Family trip".into() }]);
        h.message(incoming(ALICE, "secret")).unwrap(); // not watched: not sent
        h.set_permissions(WATCHED, Some(true), None).unwrap();
        h.message(incoming(WATCHED, "hello")).unwrap();
    }
    let seen = read_until(&mut body, "event: message\n").await;
    assert!(seen.starts_with("event: state\ndata: {}\n\n"), "{seen}");
    assert!(!seen.contains("secret"), "{seen}");
    assert!(seen.contains(r#""text":"hello""#), "{seen}");
}
