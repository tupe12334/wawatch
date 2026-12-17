// Ported from test/server.test.ts: the state and messages parts, and the Host check.

use std::sync::{Arc, Mutex};

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use wawatch::api::{router, SharedHub};
use wawatch::hub::{ChatRef, Hub, HubOptions, Incoming, LinkStatus};

const WATCHED: &str = "333@g.us";
const TS: i64 = 1_700_000_000_000; // 2023-11-14T22:13:20.000Z

fn shared_hub() -> SharedHub {
    let hub = Hub::new(HubOptions { data_dir: None, signature: "[bot] ".into(), max_messages: 5000 }).unwrap();
    Arc::new(Mutex::new(hub))
}

/// Makes the group known and lets the agent read it, as a transport and the UI would.
fn watch_family_trip(h: &mut Hub) {
    h.chats(&[ChatRef { id: WATCHED.into(), name: "Family trip".into() }]);
    h.set_permissions(WATCHED, Some(true), None).unwrap();
}

fn incoming(text: &str, sender: &str) -> Incoming {
    Incoming {
        id: format!("in-{text}"),
        chat_id: WATCHED.into(),
        sender: sender.into(),
        from_me: false,
        text: text.into(),
        timestamp: TS,
        history: None,
    }
}

async fn get(hub: &SharedHub, uri: &str, host: &str) -> (StatusCode, Value) {
    let req = Request::builder().uri(uri).header("host", host).body(Body::empty()).unwrap();
    let res = router(hub.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn state_reports_status_chats_and_recent_messages() {
    let hub = shared_hub();
    {
        let mut h = hub.lock().unwrap();
        h.link_status = LinkStatus::Open;
        watch_family_trip(&mut h);
        h.message(incoming("When is the train?", "Dana")).unwrap();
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
            h.message(incoming(text, "Dana")).unwrap();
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
            h.message(incoming(&format!("m{i}"), "Dana")).unwrap();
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
        let mut old = incoming("old", "Dana");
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
        h.message(incoming("hi", "Dana")).unwrap();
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
