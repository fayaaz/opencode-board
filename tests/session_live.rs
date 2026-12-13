//! RED-phase tests for the session-live event relay feature.
//!
//! Contract under test (future implementation):
//! - Backend: `build_app` spawns an event-relay task:
//!   `GET {opencode_url}/api/event` (Basic auth), parse SSE `data:` JSON
//!   lines, for session-related events publish
//!   `{"type":"session_update","session_id":<sid>}` on the existing WS
//!   broadcast. Extract sessionID tolerantly. Reconnect with backoff on
//!   disconnect/error (never crash app). Publish for event types starting
//!   with `"session."` (and `permission.asked` if it carries a session id).
//! - Frontend: `app.js` WS handler: on `"session_update"` matching the
//!   open viewer's card session -> debounced
//!   `loadSessionMessages(currentCard.id)`. Clicking Jump into session
//!   calls `viewer.scrollIntoView(...)`. `renderSessionTranscript` sorts
//!   messages ascending by `time.created` when present.
//! - CSS: `.session-viewer[hidden] { display: none; }`
//!
//! Harness: spawned REAL board server bound to a socket, reqwest REST
//! calls, bootstrap cookie, raw tungstenite WS — same harness pattern as
//! `tests/realtime_ws.rs`. Fake OpenCode serves `/api/info` and a
//! ticking SSE `/api/event` stream.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const LIVE_SESSION_ID: &str = "ses_live_1";
const SSE_LINE: &[u8] = b"data: {\"type\":\"session.text.delta\",\"sessionID\":\"ses_live_1\",\"data\":{\"text\":\"hi\"}}\n\n";

const WS_TIMEOUT: Duration = Duration::from_secs(8);

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Temp DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-live-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

// ---------------------------------------------------------------------------
// Minimal fake OpenCode: /api/info + ticking SSE /api/event
// ---------------------------------------------------------------------------

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        ))
    }
}

async fn fake_info(
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({})))
}

/// SSE stream: yield the same session event line shortly after connect
/// (first tick 500ms so a WS client connecting right after the relay
/// starts still receives it) and then every 2 seconds indefinitely.
/// The connection is kept open (pending forever between ticks), so a
/// relay that connects at `build_app` time — before any WS client —
/// still republishes the event to late-joining clients on later ticks.
async fn fake_event(headers: HeaderMap) -> Response {
    if let Err((status, Json(payload))) = require_auth(&headers) {
        return Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .expect("401 response should build");
    }
    let stream = futures_util::stream::unfold(0u64, |n| async move {
        let delay = if n == 0 {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(2)
        };
        tokio::time::sleep(delay).await;
        Some((
            Ok::<Bytes, Infallible>(Bytes::from_static(SSE_LINE)),
            n + 1,
        ))
    });
    let body = Body::from_stream(stream);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .expect("SSE response should build")
}

async fn spawn_fake_opencode() -> String {
    let app = Router::new()
        .route("/api/info", get(fake_info))
        .route("/api/event", get(fake_event));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{}", addr.port())
}

// ---------------------------------------------------------------------------
// Real-server harness (reqwest REST + raw WS over a bound socket)
// ---------------------------------------------------------------------------

struct Harness {
    base_url: String,
    ws_url: String,
    client: reqwest::Client,
    cookie: String,
}

/// Spawn the real board server on an ephemeral port (coordinator
/// disabled). When `with_fake_opencode` is set, point it at the fake
/// OpenCode with password `testpw`. Bootstrap the first admin via
/// reqwest and capture the `session=...` cookie pair.
async fn spawn_harness(with_fake_opencode: bool) -> Harness {
    let mut config = Config::for_test(&temp_database_url());
    config.coordinator_enabled = false;
    if with_fake_opencode {
        config.opencode_url = spawn_fake_opencode().await;
        config.opencode_password = Some("testpw".to_owned());
    }

    let app = build_app(config).await.expect("build_app should succeed");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board server should bind");
    let addr = listener
        .local_addr()
        .expect("board server should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let ws_url = format!("ws://127.0.0.1:{}/api/ws", addr.port());
    let client = reqwest::Client::new();

    // Bootstrap via real HTTP; capture cookie from Set-Cookie header.
    let response = client
        .post(format!("{base_url}/api/auth/bootstrap"))
        .json(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }))
        .send()
        .await
        .expect("bootstrap request should be sent");
    let status = response.status();
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_else(|| panic!("bootstrap response should have Set-Cookie, status: {status}"))
        .to_owned();
    let body_text = response.text().await.unwrap_or_default();
    assert_eq!(
        status.as_u16(),
        201,
        "bootstrap should succeed (201), got status {status} body: {body_text}"
    );
    let cookie = set_cookie
        .split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .unwrap_or_else(|| panic!("Set-Cookie should contain session=..., got: {set_cookie}"))
        .to_owned();

    Harness {
        base_url,
        ws_url,
        client,
        cookie,
    }
}

// ---------------------------------------------------------------------------
// WS helpers (copied from tests/realtime_ws.rs)
// ---------------------------------------------------------------------------

async fn connect_ws_ok(ws_url: &str, cookie: &str, context: &str) -> WsStream {
    // A manually built tungstenite client request must also carry the
    // standard upgrade headers (Host/Connection/Upgrade/Version/Key);
    // without Sec-WebSocket-Key the client handshake fails locally with
    // Protocol(InvalidHeader(..)) before ever reaching the server.
    let host = ws_url
        .strip_prefix("ws://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let mut builder = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(ws_url)
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
    builder = builder.header("Cookie", cookie);
    let request = builder
        .body(())
        .unwrap_or_else(|err| panic!("WS handshake request for {ws_url} should build: {err}"));
    match connect_async(request).await {
        Ok((stream, _response)) => stream,
        Err(err) => panic!(
            "{context}: authenticated WS connect to {ws_url} should succeed, \
             got handshake error: {err:?}"
        ),
    }
}

/// Read WS text messages until one contains "session_update" and the
/// session id `ses_live_1`; fails after a single 8s deadline. Non-text
/// frames (ping/pong) are skipped. Panic messages carry the context and
/// every message seen so far.
async fn wait_for_session_update(ws: &mut WsStream, context: &str) -> String {
    let deadline = Instant::now() + WS_TIMEOUT;
    let mut seen: Vec<String> = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!(
                "{context}: timed out after {WS_TIMEOUT:?} waiting for a WS \
                 session_update message containing {LIVE_SESSION_ID:?} \
                 (event relay should GET {{opencode_url}}/api/event and \
                 publish {{\"type\":\"session_update\",\"session_id\":...}} \
                 on the WS broadcast); seen: {seen:?}"
            );
        }
        let next = tokio::time::timeout(remaining, ws.next()).await;
        let text = match next {
            Err(_) => panic!(
                "{context}: timed out after {WS_TIMEOUT:?} waiting for a WS \
                 session_update message containing {LIVE_SESSION_ID:?}; seen: {seen:?}"
            ),
            Ok(None) => panic!(
                "{context}: WS stream ended while waiting for session_update \
                 containing {LIVE_SESSION_ID:?}; seen: {seen:?}"
            ),
            Ok(Some(Err(err))) => panic!(
                "{context}: WS stream error while waiting for session_update \
                 containing {LIVE_SESSION_ID:?}: {err:?}; seen: {seen:?}"
            ),
            Ok(Some(Ok(Message::Text(text)))) => text.as_str().to_owned(),
            Ok(Some(Ok(Message::Binary(bytes)))) => {
                String::from_utf8_lossy(&bytes).into_owned()
            }
            Ok(Some(Ok(Message::Ping(_))))
            | Ok(Some(Ok(Message::Pong(_))))
            | Ok(Some(Ok(Message::Frame(_)))) => continue,
            Ok(Some(Ok(Message::Close(frame)))) => panic!(
                "{context}: WS closed while waiting for session_update containing \
                 {LIVE_SESSION_ID:?}: {frame:?}; seen: {seen:?}"
            ),
        };

        let is_match = text.contains("session_update") && text.contains(LIVE_SESSION_ID);
        seen.push(text.clone());
        if is_match {
            return text;
        }
    }
}

#[allow(dead_code)]
fn _assert_ws_error_type(_: WsError) {}

// ---------------------------------------------------------------------------
// 1. Upstream SSE session event is relayed to WS clients as session_update
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ws_receives_session_update_from_upstream_event() {
    let h = spawn_harness(true).await;

    let mut ws = connect_ws_ok(
        &h.ws_url,
        &h.cookie,
        "ws_receives_session_update_from_upstream_event",
    )
    .await;

    let message = wait_for_session_update(
        &mut ws,
        "ws_receives_session_update_from_upstream_event",
    )
    .await;
    assert!(
        message.contains("session_update"),
        "WS message should contain \"session_update\" (relayed from upstream \
         GET /api/event session.* event), got: {message}"
    );
    assert!(
        message.contains(LIVE_SESSION_ID),
        "WS message should contain session id {LIVE_SESSION_ID:?}, got: {message}"
    );
}

// ---------------------------------------------------------------------------
// 2. Frontend hooks in app.js / style.css (no auth needed for assets)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn frontend_hooks() {
    let h = spawn_harness(false).await;

    let response = h
        .client
        .get(format!("{}/app.js", h.base_url))
        .send()
        .await
        .expect("GET /app.js should be sent");
    let status = response.status();
    let app_js = response
        .text()
        .await
        .expect("GET /app.js body should be readable");
    assert!(
        status.is_success(),
        "GET /app.js should succeed, got status {status}"
    );

    assert!(
        app_js.contains("session_update"),
        "app.js should contain \"session_update\" (WS handler must react to \
         relayed session events by debounced-loading the open viewer's \
         session messages)"
    );
    assert!(
        app_js.contains("scrollIntoView"),
        "app.js should contain \"scrollIntoView\" (Jump into session should \
         call viewer.scrollIntoView(...))"
    );
    // Transcript ordering by time.created: the sort call and the created
    // handling must both be present in app.js.
    assert!(
        app_js.contains("sort(") && app_js.contains("created"),
        "app.js should sort transcript messages by time.created \
         (expected both \"sort(\" and \"created\" present)"
    );

    let response = h
        .client
        .get(format!("{}/style.css", h.base_url))
        .send()
        .await
        .expect("GET /style.css should be sent");
    let status = response.status();
    let css = response
        .text()
        .await
        .expect("GET /style.css body should be readable");
    assert!(
        status.is_success(),
        "GET /style.css should succeed, got status {status}"
    );
    assert!(
        css.contains(".session-viewer[hidden]"),
        "style.css should contain \".session-viewer[hidden]\" \
         (today .session-viewer{{display:flex}} overrides the hidden attribute)"
    );
}
