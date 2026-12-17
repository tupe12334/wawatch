//! Read-only HTTP API: GET /api/state and GET /api/messages.

use std::sync::{Arc, Mutex};

use axum::extract::{Query, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::hub::{Hub, Message};

pub type SharedHub = Arc<Mutex<Hub>>;

pub fn router(hub: SharedHub) -> Router {
    Router::new()
        .route("/api/state", get(state))
        .route("/api/messages", get(messages))
        .layer(middleware::from_fn(local_host_only))
        .with_state(hub)
}

/// Refuses any Host header but localhost, so a web page cannot read the API through DNS rebinding.
async fn local_host_only(req: Request, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok());
    match host.map(host_name) {
        Some(name) if matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]") => next.run(req).await,
        _ => (StatusCode::FORBIDDEN, Json(json!({ "error": "Invalid Host header" }))).into_response(),
    }
}

/// Host without the port. IPv6 keeps its brackets.
fn host_name(host: &str) -> String {
    let name = if host.starts_with('[') {
        host.find(']').map_or(host, |i| &host[..=i])
    } else {
        host.split(':').next().unwrap_or("")
    };
    name.to_ascii_lowercase()
}

async fn state(State(hub): State<SharedHub>) -> Json<Value> {
    let h = hub.lock().unwrap();
    // shortcut: no qr field yet, because no transport is ported; add it with the first transport.
    Json(json!({
        "status": h.link_status,
        "signature": h.signature,
        "webhook": false,
        "chats": h.list_chats(),
        "messages": h.read(None, None, 200),
    }))
}

#[derive(Deserialize)]
struct MessagesQuery {
    since: Option<String>,
    chat_id: Option<String>,
    limit: Option<String>,
}

async fn messages(State(hub): State<SharedHub>, Query(q): Query<MessagesQuery>) -> Json<Value> {
    // Like the TypeScript hub: a missing, zero or non-numeric limit means 50.
    let limit = q.limit.and_then(|s| s.trim().parse::<i64>().ok()).filter(|n| *n > 0).map_or(50, |n| n as usize);
    let h = hub.lock().unwrap();
    let since = match q.since.as_deref().map(str::trim) {
        None => None,
        Some("") => Some(0),
        Some(s) => match s.parse::<u64>() {
            Ok(n) => Some(n),
            // A non-numeric cursor returns nothing, as the TypeScript hub does.
            Err(_) => return Json(json!({ "messages": [], "cursor": h.cursor() })),
        },
    };
    let msgs = h.read(since, q.chat_id.as_deref(), limit);
    let cursor = msgs.last().map_or(h.cursor(), |m| m.seq);
    Json(json!({ "messages": msgs.iter().map(view).collect::<Vec<_>>(), "cursor": cursor }))
}

/// The agent-facing shape of a message (the same fields the MCP tools return).
pub fn view(m: &Message) -> Value {
    let from = if m.from_agent {
        "agent"
    } else if m.from_me {
        "me"
    } else {
        m.sender.as_str()
    };
    let time = DateTime::from_timestamp_millis(m.timestamp)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default();
    let mut v = json!({
        "cursor": m.seq,
        "chat_id": m.chat_id,
        "chat": m.chat_name,
        "from": from,
        "text": m.text,
        "time": time,
    });
    if m.history == Some(true) {
        v["history"] = json!(true);
    }
    v
}
