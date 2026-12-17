//! HTTP API: state, messages, chat permissions, signature, send, and live events (SSE).

use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat};
use futures_util::stream;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::chrome;
use crate::hub::{self, Hub, HubEvent, Message};

pub type SharedHub = Arc<Mutex<Hub>>;

pub fn router(hub: SharedHub) -> Router {
    Router::new()
        .route("/api/state", get(state))
        .route("/api/messages", get(messages))
        .route("/api/chats/{id}", patch(set_chat))
        .route("/api/signature", patch(set_signature))
        .route("/api/send", post(send))
        .route("/api/send-image", post(send_image))
        .route("/api/events", get(events))
        .route("/extension", get(extension))
        .layer(middleware::from_fn(same_origin_writes))
        .layer(middleware::from_fn(local_host_only))
        .with_state(hub)
}

/// Refuses any Host header but localhost, so a web page cannot read the API through DNS rebinding.
async fn local_host_only(req: Request, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok());
    match host.map(host_name) {
        Some(name) if matches!(name.as_str(), "localhost" | "127.0.0.1" | "[::1]") => next.run(req).await,
        _ => error(StatusCode::FORBIDDEN, "Invalid Host header"),
    }
}

/// Blocks cross-site writes: a foreign Origin is refused, and writes must be JSON (which forces a CORS preflight a page cannot pass).
async fn same_origin_writes(req: Request, next: Next) -> Response {
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    if let Some(origin) = req.headers().get(header::ORIGIN).filter(|o| !o.as_bytes().is_empty()) {
        if !origin.to_str().is_ok_and(is_local_origin) {
            return error(StatusCode::FORBIDDEN, "Foreign origin");
        }
    }
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"));
    // A write with no body has no Content-Length or Transfer-Encoding, and gets 415 as in the TypeScript hub.
    let has_body = req.headers().contains_key(header::CONTENT_LENGTH) || req.headers().contains_key(header::TRANSFER_ENCODING);
    if !has_body || !is_json {
        return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Use Content-Type: application/json");
    }
    next.run(req).await
}

/// http or https, to localhost, 127.0.0.1 or [::1], with an optional port.
fn is_local_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("http://").or_else(|| origin.strip_prefix("https://")) else {
        return false;
    };
    let (host, port) = if rest.starts_with('[') {
        match rest.find(']') {
            Some(i) => (&rest[..=i], &rest[i + 1..]),
            None => return false,
        }
    } else {
        match rest.find(':') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        }
    };
    let port_ok = port.is_empty() || port.strip_prefix(':').is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    matches!(host, "localhost" | "127.0.0.1" | "[::1]") && port_ok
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

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

/// Parses a write's JSON body. Empty or invalid JSON is a 400 with the same error shape as the other API errors.
fn json_body(bytes: &[u8]) -> Result<Value, Response> {
    serde_json::from_slice(bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "Request body is not valid JSON."))
}

async fn state(State(hub): State<SharedHub>) -> Json<Value> {
    let h = hub.lock().unwrap();
    // No qr field: the chrome transport has no QR code to show.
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

/// Reads a boolean field. Absent is None; any other type is an error, as in the TypeScript hub.
fn flag(body: &Value, key: &str) -> Result<Option<bool>, Response> {
    match body.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(error(StatusCode::BAD_REQUEST, "watched and mayReply must be booleans")),
    }
}

async fn set_chat(State(hub): State<SharedHub>, Path(id): Path<String>, bytes: Bytes) -> Response {
    let body = match json_body(&bytes) {
        Ok(body) => body,
        Err(r) => return r,
    };
    let (watched, may_reply) = match (flag(&body, "watched"), flag(&body, "mayReply")) {
        (Ok(w), Ok(m)) => (w, m),
        (Err(r), _) | (_, Err(r)) => return r,
    };
    let result = hub.lock().unwrap().set_permissions(&id, watched, may_reply);
    match result {
        Ok(chat) => Json(chat).into_response(),
        Err(e) => error(StatusCode::NOT_FOUND, e.to_string()),
    }
}

async fn set_signature(State(hub): State<SharedHub>, bytes: Bytes) -> Response {
    let body = match json_body(&bytes) {
        Ok(body) => body,
        Err(r) => return r,
    };
    let Some(signature) = body.get("signature").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "signature must be a string");
    };
    let result = hub.lock().unwrap().set_signature(signature);
    match result {
        Ok(saved) => Json(json!({ "signature": saved })).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

async fn send(State(hub): State<SharedHub>, bytes: Bytes) -> Response {
    let body = match json_body(&bytes) {
        Ok(body) => body,
        Err(r) => return r,
    };
    let (Some(chat_id), Some(text)) = (body.get("chat_id").and_then(Value::as_str), body.get("text").and_then(Value::as_str)) else {
        return error(StatusCode::BAD_REQUEST, "chat_id and text must be strings");
    };
    match hub::send_text(&hub, chat_id, text).await {
        Ok(sent) => Json(json!({ "sent": view(&sent) })).into_response(),
        Err(e) => error(StatusCode::FORBIDDEN, e.to_string()),
    }
}

async fn send_image(State(hub): State<SharedHub>, bytes: Bytes) -> Response {
    let body = match json_body(&bytes) {
        Ok(body) => body,
        Err(r) => return r,
    };
    let Some(chat_id) = body.get("chat_id").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "chat_id must be a string");
    };
    match hub::send_image(&hub, chat_id).await {
        Ok(sent) => Json(json!({ "sent": view(&sent) })).into_response(),
        Err(e) => error(StatusCode::FORBIDDEN, e.to_string()),
    }
}

#[derive(Deserialize)]
struct ExtensionQuery {
    token: Option<String>,
}

/// The WhatsApp Web extension connects here. Without the right token it gets no socket.
async fn extension(State(hub): State<SharedHub>, Query(q): Query<ExtensionQuery>, ws: WebSocketUpgrade) -> Response {
    let link = hub.lock().unwrap().link();
    let Some(link) = link else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !chrome::token_matches(q.token.as_deref(), &link.token) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.on_upgrade(move |socket| chrome::run_socket(hub, link, socket))
}

/// Live updates for the UI: a "state" event on every change, and a "message" event for each visible message.
async fn events(State(hub): State<SharedHub>) -> impl IntoResponse {
    let rx = hub.lock().unwrap().subscribe();
    let stream = stream::unfold((rx, hub), |(mut rx, hub)| async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                // A slow client misses events. It keeps the ones after the gap.
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            };
            let out = match &event {
                HubEvent::State => Event::default().event("state").data("{}"),
                HubEvent::Message(m) => {
                    // Other people's messages show only in watched chats. The agent's own messages always show.
                    let visible = m.from_agent || hub.lock().unwrap().get_chat(&m.chat_id).is_some_and(|c| c.watched);
                    if !visible {
                        continue;
                    }
                    Event::default().event("message").data(serde_json::to_string(m).unwrap())
                }
            };
            return Some((Ok::<_, Infallible>(out), (rx, hub)));
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping"))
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
