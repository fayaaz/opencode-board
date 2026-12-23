//! RED-phase tests: coordinator chat must persist + stream the FULL
//! upstream parts of a turn (tool / reasoning / step parts), not just
//! the joined assistant text.
//!
//! Bug under test: `post_coordinator_chat` captures replies via
//! `assistant_texts_since` (text only) and publishes `chat_partial`
//! with text only; `chat_messages` stores body + actions_json with no
//! parts and `GET .../coordinator-chat/messages` returns no parts.
//! Tool parts therefore only appear if a later reload succeeds via
//! the separate upstream transcript fetch; if that fails the stored
//! fallback loses them. Board-action chips must instead be transient header
//! results, not persistent transcript rows.
//!
//! Contract under test:
//! - New additive `parts_json` column on `chat_messages` (migration
//!   `0020_...`); a coordinator turn persists the full upstream parts
//!   (flattened in order across the turn's new assistant items:
//!   step-start, reasoning, text, tool, step-finish) and
//!   `GET .../messages` returns them as `parts` on the stored
//!   coordinator message. The `POST .../coordinator-chat` response
//!   also carries `parts` additively.
//! - Live `chat_partial` WS events carry the parts (and the new
//!   assistant items as `messages`) as they change — including
//!   tool-only progress before/without new text — so the frontend can
//!   render tool runs through the shared session transcript renderer.
//! - Reloads serve the same parts from the stored message even when
//!   the upstream transcript fetch fails, after a capture timeout,
//!   and after a board restart (fresh app, same DB, dead upstream).
//! - Frontend: `handleCoordinatorChatPartial` renders live items via
//!   the shared renderer into a live-transcript holder;
//!   `appendCoordinatorActionChips` renders chips in the coordinator header
//!   and fades them after 20 seconds (never in the transcript);
//!   `renderCoordinatorChatMessage` renders stored `parts` through
//!   `sessionMessageElement` in the fallback path.
//!
//! Fake OpenCode (multi-step, real v2 shapes, ascending time.created,
//! poll-count driven post-prompt; pre-prompt baseline returns []):
//! - poll 1: assistant step 1 = step-start + reasoning + text
//!   "Checking the board." + `shell` tool RUNNING.
//! - poll 2: step 1's tool completes (input `board move <CARD> ready`,
//!   output "moved", metadata diff) + assistant step 2 = `read` tool.
//! - poll >= 3 (unless stalled): + assistant step 3 (finish stop)
//!   with final text + board-actions; session leaves the active set.
//!   In stall mode step 3 never arrives and the session stays active,
//!   so the capture hits the reply deadline (capture_timeout path).

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-parts-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-parts-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

// ---------------------------------------------------------------------------
// FAKE OpenCode server (multi-step tool replies, real shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    user_messages: Vec<String>,
    prompted: bool,
    post_prompt_polls: usize,
    active: HashSet<String>,
    session_counter: usize,
    card_id: String,
    fail_messages: bool,
    /// Stall mode: step 3 never arrives; session stays active.
    stall: bool,
}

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

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    st.session_counter += 1;
    let id = format!("chat_ses_{}", st.session_counter);
    st.active.insert(id.clone());
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_session_agent(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.user_messages.push(text);
    st.prompted = true;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let ids = {
        let st = state.lock().expect("fake state lock");
        let mut ids: Vec<String> = st.active.iter().cloned().collect();
        ids.sort();
        ids
    };
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

fn assistant_item(id: &str, created: i64, completed: i64, finish: &str, content: Value) -> Value {
    json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": { "id": "muse-ember-1.1-free", "providerID": "opencode", "variant": "high" },
        "finish": finish,
        "time": { "created": created, "completed": completed },
        "content": content,
    })
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    if st.fail_messages {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "message fetch failed" })),
        ));
    }
    if !st.prompted {
        return Ok(Json(json!({ "data": [] })));
    }
    st.post_prompt_polls += 1;
    let poll = st.post_prompt_polls;
    if poll >= 3 && !st.stall {
        st.active.remove(&id);
    }

    let mut data: Vec<Value> = Vec::new();
    for (idx, user_text) in st.user_messages.iter().enumerate() {
        data.push(json!({
            "id": format!("msg_u{}", idx + 1),
            "type": "user",
            "time": { "created": 1_700_000_000_000_i64 + (idx as i64) * 1_000 },
            "text": user_text,
        }));
    }

    // Step 1 (all polls): step-start + reasoning + status text + shell
    // tool (running on poll 1, completed from poll 2 with a diff).
    let (tool_status, tool_state_extra) = if poll >= 2 {
        (
            "completed",
            json!({
                "content": [{ "type": "text", "text": "moved" }],
                "metadata": { "files": [{ "path": "src/lib.rs", "patch": "@@ -1 +1 @@\n+moved-marker" }] },
            }),
        )
    } else {
        ("running", json!({}))
    };
    let mut shell_state = json!({
        "status": tool_status,
        "input": { "command": format!("board move {} ready", st.card_id) },
    });
    if let (Some(obj), Some(extra)) = (shell_state.as_object_mut(), tool_state_extra.as_object()) {
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    data.push(assistant_item(
        "msg_a1",
        1_700_000_001_000,
        1_700_000_001_500,
        "tool-calls",
        json!([
            { "type": "step-start", "id": "step1_start" },
            { "type": "reasoning", "text": "Looking up the card first." },
            { "type": "text", "text": "Checking the board." },
            {
                "type": "tool",
                "id": "tool_1",
                "name": "shell",
                "state": shell_state,
                "time": { "created": 1_700_000_001_100_i64 },
            },
        ]),
    ));

    // Step 2 (poll >= 2): a read tool step.
    if poll >= 2 {
        data.push(assistant_item(
            "msg_a2",
            1_700_000_002_000,
            1_700_000_002_500,
            "tool-calls",
            json!([
                { "type": "step-start", "id": "step2_start" },
                {
                    "type": "tool",
                    "id": "tool_2",
                    "name": "read",
                    "state": {
                        "status": "completed",
                        "input": { "path": "static/app.js" },
                        "content": [{ "type": "text", "text": "read output" }],
                    },
                    "time": { "created": 1_700_000_002_100_i64 },
                },
                { "type": "step-finish", "reason": "tool-calls" },
            ]),
        ));
    }

    // Step 3 (poll >= 3, unless stalled): final text + board-actions.
    if poll >= 3 && !st.stall {
        let actions_block = format!(
            "```board-actions\n{{\"actions\":[{{\"op\":\"move_card\",\"card_id\":\"{}\",\"to\":\"ready\"}}]}}\n```",
            st.card_id
        );
        data.push(assistant_item(
            "msg_a3",
            1_700_000_003_000,
            1_700_000_003_500,
            "stop",
            json!([
                { "type": "text", "text": format!("Moved it to Ready.\n{actions_block}") },
                { "type": "step-finish", "reason": "stop" },
            ]),
        ));
    }

    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        user_messages: Vec::new(),
        prompted: false,
        post_prompt_polls: 0,
        active: HashSet::new(),
        session_counter: 0,
        card_id: String::new(),
        fail_messages: false,
        stall: false,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

fn set_fake_card_id(fake: &Arc<Mutex<FakeState>>, card_id: &str) {
    fake.lock().expect("fake state lock").card_id = card_id.to_owned();
}

// ---------------------------------------------------------------------------
// In-process app helpers (mirroring tests/coordinator_transcript.rs)
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("response should have a Set-Cookie header")
        .to_str()
        .expect("Set-Cookie should be valid UTF-8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain a session= cookie")
        .to_owned()
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(payload) => {
            Body::from(serde_json::to_string(payload).expect("payload should serialize"))
        }
        None => Body::empty(),
    };
    let request = builder.body(body).expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, cookie, Some(payload)).await
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

async fn get_text(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let request = builder.body(Body::empty()).expect("request should build");
    let (status, _h, bytes) = send(app, request).await;
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

struct Setup {
    app: Router,
    cookie: String,
    #[allow(dead_code)]
    root: PathBuf,
    db_url: String,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup_with_chat_timeout(chat_reply_timeout_secs: u64, stall: bool) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;
    if stall {
        fake.lock().expect("fake state lock").stall = true;
    }
    let db_url = temp_database_url();

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.chat_reply_timeout_secs = chat_reply_timeout_secs;
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "bootstrap should succeed, got: {body}"
    );
    let cookie = session_cookie_pair(&headers);
    let project_id = create_project_ok(&app, &cookie, &dir, "Alpha").await;

    Setup {
        app,
        cookie,
        root,
        db_url,
        project_id,
        fake,
    }
}

async fn create_project_ok(app: &Router, cookie: &str, dir: &Path, name: &str) -> String {
    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": name, "directory": dir.display().to_string() }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned()
}

async fn create_card_ok(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    description: &str,
) -> Value {
    let (status, _h, body) = post_json(
        app,
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": title,
            "description": description,
        }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {body}"
    );
    body
}

async fn post_chat(s: &Setup, message: &str) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

async fn seed_card_and_chat(s: &Setup) -> (String, StatusCode, Value) {
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Move me please",
        "seeded in backlog for the parts chat",
    )
    .await;
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("seed card should have a string id, got: {card}"))
        .to_owned();
    set_fake_card_id(&s.fake, &card_id);
    let (status, body) = post_chat(s, "move it").await;
    (card_id, status, body)
}

async fn chat_history(app: Router, cookie: &str, project_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/coordinator-chat/messages"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get chat history should succeed, got: {body}"
    );
    body["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("messages should be an array, got: {body}"))
        .clone()
}

fn coordinator_message(history: &[Value]) -> &Value {
    history
        .iter()
        .find(|m| m["role"] == json!("coordinator"))
        .unwrap_or_else(|| panic!("history should contain a coordinator message, got: {history:?}"))
}

/// Assert the persisted `parts` array carries reasoning, tool and
/// step parts (and both text steps) from the fake multi-step reply.
fn assert_parts_carry_tool_history(parts: &[Value], context: &str) {
    let types: Vec<&str> = parts
        .iter()
        .filter_map(|p| p.get("type").and_then(Value::as_str))
        .collect();
    assert!(
        types.contains(&"reasoning"),
        "{context}: parts should include a reasoning part, types: {types:?} parts: {parts:?}"
    );
    assert!(
        types.iter().any(|t| t.starts_with("step-")),
        "{context}: parts should include a step-start/step-finish part, types: {types:?} parts: {parts:?}"
    );
    let shell = parts.iter().find(|p| {
        p.get("type").and_then(Value::as_str) == Some("tool")
            && p.get("name").and_then(Value::as_str) == Some("shell")
    });
    let shell = shell.unwrap_or_else(|| {
        panic!("{context}: parts should include the shell tool part, got: {parts:?}")
    });
    assert_eq!(
        shell["state"]["status"],
        json!("completed"),
        "{context}: shell tool state.status should be completed, got: {shell}"
    );
    assert!(
        shell["state"]["input"]["command"]
            .as_str()
            .is_some_and(|c| c.contains("board move")),
        "{context}: shell tool input should carry the board command, got: {shell}"
    );
    let joined: String = parts
        .iter()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        joined.contains("Checking the board"),
        "{context}: parts text should contain the first step, got: {joined:?} parts: {parts:?}"
    );
    assert!(
        joined.contains("Looking up the card"),
        "{context}: parts should carry the reasoning text, got: {joined:?} parts: {parts:?}"
    );
}

// ---------------------------------------------------------------------------
// 1. Coordinator turns persist full parts; messages endpoint returns them;
//    they survive upstream failure + board restart.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn coordinator_turn_persists_full_parts_and_survives_restart() {
    let s = setup_with_chat_timeout(10, false).await;
    let (_card_id, status, body) = seed_card_and_chat(&s).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // The POST response carries parts additively.
    let response_parts = body["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("POST response should carry a parts array, got: {body}"));
    assert_parts_carry_tool_history(response_parts, "POST response");

    // The stored coordinator message returns the same parts.
    let history = chat_history(s.app.clone(), &s.cookie, &s.project_id).await;
    let stored = coordinator_message(&history);
    let parts = stored["parts"].as_array().unwrap_or_else(|| {
        panic!(
            "stored coordinator message should carry a parts array from parts_json, got: {stored}"
        )
    });
    assert_parts_carry_tool_history(parts, "stored messages endpoint");

    // Upstream transcript now fails (502): stored parts must still serve.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_messages = true;
    }
    let (status, _h, _body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/transcript", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "transcript with a failing upstream should be 502 (stored fallback is what reload uses)"
    );
    let history = chat_history(s.app.clone(), &s.cookie, &s.project_id).await;
    let stored = coordinator_message(&history);
    let parts = stored["parts"].as_array().unwrap_or_else(|| {
        panic!("stored parts should survive upstream transcript failure, got: {stored}")
    });
    assert_parts_carry_tool_history(parts, "stored after upstream failure");

    // Board restart: fresh app on the same DB with a dead upstream URL.
    let mut config2 = Config::for_test(&s.db_url);
    config2.opencode_url = "http://127.0.0.1:1".to_owned();
    config2.opencode_password = Some("testpw".to_owned());
    let app2 = build_app(config2)
        .await
        .expect("restarted app should build");
    let history2 = chat_history(app2.clone(), &s.cookie, &s.project_id).await;
    let stored2 = coordinator_message(&history2);
    let parts2 = stored2["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("stored parts should survive a board restart, got: {stored2}"));
    assert_parts_carry_tool_history(parts2, "stored after board restart");
}

// ---------------------------------------------------------------------------
// 2. A capture-timeout turn still persists its tool/step parts.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn timed_out_turn_persists_tool_parts() {
    let s = setup_with_chat_timeout(2, true).await;
    let (_card_id, status, body) = seed_card_and_chat(&s).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "stalled turn with captured text should persist (capture_timeout), got status {status} body: {body}"
    );
    let history = chat_history(s.app.clone(), &s.cookie, &s.project_id).await;
    let stored = coordinator_message(&history);
    let parts = stored["parts"].as_array().unwrap_or_else(|| {
        panic!("timed-out turn should persist its captured parts, got stored message: {stored}")
    });
    // The final text step never arrived in stall mode, so only the
    // reasoning + shell tool history is asserted here.
    let types: Vec<&str> = parts
        .iter()
        .filter_map(|p| p.get("type").and_then(Value::as_str))
        .collect();
    assert!(
        types.contains(&"reasoning") && types.contains(&"tool"),
        "timed-out turn parts should include reasoning + tool parts, types: {types:?} parts: {parts:?}"
    );
    assert!(
        stored["actions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|x| x["op"] == json!("capture_timeout"))),
        "timed-out turn should carry the capture_timeout chip, got: {stored}"
    );
}

// ---------------------------------------------------------------------------
// 3. Frontend: live partials render via the shared renderer; board-action
//    results live in the coordinator header and fade after 20 seconds;
//    stored fallback renders parts.
// ---------------------------------------------------------------------------

fn function_body<'a>(js: &'a str, signature: &str) -> &'a str {
    let start = js
        .find(signature)
        .unwrap_or_else(|| panic!("app.js should contain {signature:?}"));
    let rest = &js[start + signature.len()..];
    let end = rest
        .find("\nfunction ")
        .map(|i| start + signature.len() + i)
        .unwrap_or(js.len());
    &js[start..end]
}

#[tokio::test]
async fn frontend_live_parts_render_and_action_chips_use_header() {
    let s = setup_with_chat_timeout(10, false).await;
    let (status, js) = get_text(s.app.clone(), "/app.js", None).await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should succeed");
    let (status, html) = get_text(s.app.clone(), "/", None).await;
    assert_eq!(status, StatusCode::OK, "GET / should succeed");
    let (status, css) = get_text(s.app.clone(), "/style.css", None).await;
    assert_eq!(status, StatusCode::OK, "GET /style.css should succeed");

    // Live partial handling renders through the shared renderer using
    // the streamed messages/parts, in a live holder (not text-only typing).
    let partial_body = function_body(&js, "function handleCoordinatorChatPartial");
    assert!(
        partial_body.contains("renderChatMessages("),
        "handleCoordinatorChatPartial should render live items via renderChatMessages (shared renderer), got: {partial_body}"
    );
    assert!(
        partial_body.contains("data.messages") || partial_body.contains("data.parts"),
        "handleCoordinatorChatPartial should consume streamed messages/parts, got: {partial_body}"
    );
    assert!(
        js.contains("coordinator-chat-live-transcript"),
        "app.js should have a coordinator-chat-live-transcript holder for live tool rendering"
    );

    // Board-action results are header chrome, not transcript messages. The
    // header host sits next to the title and before the collapsible body.
    let header_start = html
        .find("coordinator-chat-header")
        .expect("index.html should keep the coordinator chat header");
    let body_pos = html
        .find(r#"id="coordinator-chat-body-wrap""#)
        .expect("index.html should keep the coordinator chat body wrapper");
    assert!(
        header_start < body_pos,
        "the coordinator chat header must precede its body wrapper"
    );
    let header = &html[header_start..body_pos];
    let actions_offset = [
        "coordinator-chat-actions",
        "coordinator-chat-action-results",
        "chat-shell-header-actions",
    ]
    .iter()
    .filter_map(|needle| header.find(needle))
    .min();
    assert!(
        actions_offset.is_some(),
        "index.html should provide a board-action results container in the Coordinator chat header next to the title"
    );
    let title_pos = html
        .find("Coordinator Chat")
        .expect("index.html should keep the Coordinator Chat title");
    let actions_pos =
        header_start + actions_offset.expect("the header action container should exist");
    assert!(
        title_pos < actions_pos && actions_pos < body_pos,
        "board-action results must be between the Coordinator Chat title and its transcript body (title={title_pos}, actions={actions_pos}, body={body_pos})"
    );

    // Neither the transcript renderer nor the stored-message fallback may
    // append action chips to a message node. The header renderer schedules
    // the automatic fade after exactly 20 seconds.
    let chips_body = function_body(&js, "function appendCoordinatorActionChips");
    assert!(
        !chips_body.contains(".after(") && !chips_body.contains("listEl.appendChild(chips)"),
        "appendCoordinatorActionChips must not insert board-action chips into the chat transcript, got: {chips_body}"
    );
    assert!(
        chips_body.contains("setTimeout")
            && ["20000", "20_000", "20 * 1000", "20*1000"]
                .iter()
                .any(|delay| chips_body.contains(delay)),
        "appendCoordinatorActionChips should schedule the header chip fade after 20 seconds, got: {chips_body}"
    );
    let render_body = function_body(&js, "function renderCoordinatorChatMessage");
    assert!(
        !render_body.contains("el.appendChild(chips)"),
        "renderCoordinatorChatMessage must not append board-action chips to the transcript message, got: {render_body}"
    );
    assert!(
        js.contains("action.error") && js.contains("action.status"),
        "header chips must retain action status labels and error details"
    );
    let action_css = css
        .split('}')
        .filter(|rule| rule.contains("coordinator-chat-action"))
        .collect::<String>();
    assert!(
        action_css.contains("opacity")
            && (action_css.contains("transition") || action_css.contains("animation")),
        "style.css should style the header action chips with an opacity fade, got action rules: {action_css}"
    );

    // The stored-message fallback renders persisted parts through the
    // shared session renderer helpers.
    assert!(
        render_body.contains("message.parts"),
        "renderCoordinatorChatMessage should render stored message.parts, got: {render_body}"
    );
    assert!(
        render_body.contains("sessionMessageElement"),
        "renderCoordinatorChatMessage should render parts via sessionMessageElement (shared renderer), got: {render_body}"
    );

    // Reload cleanup removes the live holder so a completed turn is
    // not duplicated by the full transcript render.
    assert!(
        js.contains("coordinator-chat-live-transcript"),
        "app.js should clean up coordinator-chat-live-transcript on reload/provisional clear"
    );
}

// ---------------------------------------------------------------------------
// 4. Live WS: chat_partial streams tool parts before the POST completes.
// ---------------------------------------------------------------------------

async fn connect_ws_raw(ws_url: &str, cookie: Option<&str>) -> Result<WsStream, WsError> {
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
    if let Some(cookie) = cookie {
        builder = builder.header("Cookie", cookie);
    }
    let request = builder
        .body(())
        .unwrap_or_else(|err| panic!("WS handshake request for {ws_url} should build: {err}"));
    let (stream, _response) = connect_async(request).await?;
    Ok(stream)
}

#[tokio::test]
async fn ws_chat_partial_streams_tool_parts_before_reply() {
    // Real board server so the WS upgrade goes over a socket.
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;
    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.chat_reply_timeout_secs = 15;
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

    let response = client
        .post(format!("{base_url}/api/auth/bootstrap"))
        .json(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }))
        .send()
        .await
        .expect("bootstrap request should be sent");
    assert_eq!(response.status().as_u16(), 201, "bootstrap should succeed");
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("bootstrap should set a cookie")
        .to_owned();
    let cookie = set_cookie
        .split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain session=")
        .to_owned();
    let _ = response.text().await;

    let response = client
        .post(format!("{base_url}/api/projects"))
        .header("Cookie", &cookie)
        .json(&json!({ "name": "Alpha", "directory": dir.display().to_string() }))
        .send()
        .await
        .expect("create project request should be sent");
    assert_eq!(
        response.status().as_u16(),
        201,
        "create project should succeed"
    );
    let project: Value = response.json().await.expect("project body should parse");
    let project_id = project["id"].as_str().expect("project id").to_owned();

    // Seed a card so the fake tool command / actions reference it.
    let response = client
        .post(format!("{base_url}/api/cards"))
        .header("Cookie", &cookie)
        .json(&json!({ "project_id": project_id, "title": "Move me", "description": "seed" }))
        .send()
        .await
        .expect("create card request should be sent");
    assert_eq!(
        response.status().as_u16(),
        201,
        "create card should succeed"
    );
    let card: Value = response.json().await.expect("card body should parse");
    set_fake_card_id(
        &fake,
        card["id"].as_str().expect("card id should be a string"),
    );

    let mut ws = match connect_ws_raw(&ws_url, Some(&cookie)).await {
        Ok(stream) => stream,
        Err(err) => panic!("authenticated WS connect should succeed: {err:?}"),
    };

    let chat_completed = Arc::new(AtomicBool::new(false));
    let chat_completed_in_task = chat_completed.clone();
    let post_url = format!("{base_url}/api/projects/{project_id}/coordinator-chat");
    let cookie_for_post = cookie.clone();
    let chat_handle = tokio::spawn(async move {
        let client = reqwest::Client::new();
        let response = client
            .post(&post_url)
            .header("Cookie", &cookie_for_post)
            .json(&json!({ "message": "move it" }))
            .send()
            .await
            .expect("coordinator-chat request should be sent");
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        chat_completed_in_task.store(true, Ordering::SeqCst);
        (status, text)
    });

    // Wait for a chat_partial carrying the shell tool part.
    let context = "ws_chat_partial_streams_tool_parts_before_reply";
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen: Vec<String> = Vec::new();
    let mut tool_partial: Option<String> = None;
    let mut post_completed_at_partial = true;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let next = tokio::time::timeout(remaining, ws.next()).await;
        let frame = match next {
            Err(_) => break,
            Ok(None) => panic!(
                "{context}: WS stream ended while waiting for tool chat_partial; seen: {seen:?}"
            ),
            Ok(Some(Err(err))) => panic!("{context}: WS stream error: {err:?}; seen: {seen:?}"),
            Ok(Some(Ok(frame))) => frame,
        };
        let text = match frame {
            Message::Text(t) => t.as_str().to_owned(),
            Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
            Message::Close(f) => panic!("{context}: WS closed: {f:?}; seen: {seen:?}"),
        };
        if text.is_empty() {
            continue;
        }
        let is_tool_partial = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
            .as_deref()
            == Some("chat_partial")
            && text.contains("\"shell\"")
            && text.contains("\"tool\"");
        seen.push(text.clone());
        if is_tool_partial {
            post_completed_at_partial = chat_completed.load(Ordering::SeqCst);
            tool_partial = Some(text);
            break;
        }
    }
    let partial = tool_partial.unwrap_or_else(|| {
        panic!(
            "{context}: timed out waiting for a WS chat_partial carrying the shell tool part (parts/messages) before/at the reply; seen: {seen:?}"
        )
    });
    assert!(
        !post_completed_at_partial,
        "{context}: tool chat_partial should arrive BEFORE the coordinator-chat POST completes; partial: {partial}; seen: {seen:?}"
    );
    let value: Value = serde_json::from_str(&partial)
        .unwrap_or_else(|err| panic!("chat_partial should be JSON ({err}): {partial}"));
    assert!(
        value["parts"]
            .as_array()
            .is_some_and(|p| p.iter().any(|part| {
                part.get("type").and_then(Value::as_str) == Some("tool")
                    && part.get("name").and_then(Value::as_str) == Some("shell")
            })),
        "{context}: chat_partial should carry parts including the shell tool part, got: {partial}"
    );
    assert!(
        value["messages"].as_array().is_some_and(|ms| {
            ms.iter().any(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| parts.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("tool")
                    }))
            })
        }),
        "{context}: chat_partial should carry messages (full new assistant items) for the shared renderer, got: {partial}"
    );

    let (status, text) = tokio::time::timeout(Duration::from_secs(15), chat_handle)
        .await
        .unwrap_or_else(|_| panic!("{context}: coordinator-chat POST should complete after the tool partial; seen: {seen:?}"))
        .expect("coordinator-chat background task should not panic");
    assert_eq!(
        status, 200,
        "{context}: coordinator-chat POST should return 200, got status {status} body: {text}"
    );
}
