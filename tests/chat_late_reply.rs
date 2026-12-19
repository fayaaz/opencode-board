//! Regression tests for silent board-actions drops when the coordinator
//! reply arrives late (ticket: "board-actions still silently fail").
//!
//! Live symptom (2026-12-13): a coordinator reply containing a fenced
//! ```board-actions create_card block was visible in the UI transcript
//! (rendered from the upstream OpenCode session) but NO coordinator
//! message was stored in `chat_messages` and no card was created.
//!
//! Two failure shapes are pinned here:
//!
//! 1. Late final step after a quiet gap (`late_final_step_after_quiet_gap_applies_actions`):
//!    step 1 is a plain completed text step (no finish marker, no
//!    tool/reasoning parts) and the session stays ACTIVE while the
//!    model thinks for >8 polls before emitting the final step that
//!    carries the board-actions block. The stability fallback must not
//!    fire at 8 unchanged polls while the session is confirmed active;
//!    the turn ends on the terminal marker instead.
//!
//! 2. Capture timeout with a partial reply (`capture_timeout_persists_partial_with_actions_and_chip`):
//!    the newest step stays in flight until `chat_reply_timeout_secs`
//!    expires, but the partial text already contains a board-actions
//!    block. The turn must be persisted (stored message + applied
//!    actions) with a visible error chip recording the capture
//!    timeout — never dropped silently behind a bare 504.
//!
//! 3. Timeout then late completion
//!    (`reconciled_after_capture_timeout_applies_remaining_actions_exactly_once`):
//!    the upstream turn finishes after the timeout with the full block.
//!    The background reconciler must apply the remaining actions exactly
//!    once, update the same stored message and clear the timeout chip.
//!
//! 4. Progressing long turn (2026-12-13 recurrence, 3d shape):
//!    (`progressing_long_turn_past_deadline_applies_terminal_actions_without_timeout_chip`):
//!    a multi-step tool-using turn keeps progressing past the capture
//!    deadline and only then emits a terminal separate message with
//!    board-actions. The idle deadline resets on progress, so the turn
//!    is captured whole in-request with no `capture_timeout` chip.
//!
//! Fake OpenCode is poll-count driven with real v2 shapes
//! (newest-first, `time.created` ascending).

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

/// `TimeoutThenComplete` partial text: the streaming prefix of the final
/// block, carrying the first action.
const TIMEOUT_THEN_COMPLETE_PARTIAL: &str = "Creating both.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Timed-out partial card\",\"list_kind\":\"ready\"}";

/// The completed reply: the partial text extended with a second action.
const TIMEOUT_THEN_COMPLETE_FINAL: &str = "Creating both.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Timed-out partial card\",\"list_kind\":\"ready\"},{\"op\":\"create_card\",\"title\":\"Late reconciled card\",\"list_kind\":\"ready\"}]}\n```";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FakeMode {
    /// Plain completed step 1 for polls 1..40 while the session stays
    /// active; final step with board-actions at poll >= 40 (well past
    /// the 8-poll stability window).
    LateFinal,
    /// One in-flight step (running tool part) whose text already
    /// carries board-actions; never terminal.
    StuckInFlight,
    /// Like `StuckInFlight` until the test flips `complete`: the same
    /// item then finishes with the full board-actions block (the
    /// partial text is its prefix) and the session leaves the active
    /// set, so the background reconciler can finalize the turn.
    TimeoutThenComplete,
    /// Real 3d shape (2026-12-13 recurrence): a multi-step tool-using
    /// turn keeps making progress (a new completed step per poll)
    /// well past the capture deadline; the board-actions arrive only
    /// in a terminal SEPARATE message after the intermediate steps.
    ProgressingLong,
}

struct FakeState {
    mode: FakeMode,
    user_messages: Vec<String>,
    prompted: bool,
    post_prompt_polls: usize,
    active: HashSet<String>,
    session_counter: usize,
    /// `TimeoutThenComplete`: flipped by the test once the capture has
    /// timed out, to let the upstream turn finish.
    complete: bool,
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
    // The session is NEVER removed from the active set in either mode.
    let ids: Vec<String> = {
        let st = state.lock().expect("fake state lock");
        st.active.iter().cloned().collect()
    };
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

fn assistant_item(
    id: &str,
    created: i64,
    completed: Option<i64>,
    finish: Option<&str>,
    content: Value,
) -> Value {
    let mut time = json!({ "created": created });
    if let Some(completed) = completed {
        time["completed"] = json!(completed);
    }
    let mut item = json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": { "id": "muse-ember-1.1-free", "providerID": "opencode-go", "variant": "high" },
        "time": time,
        "content": content,
    });
    if let Some(finish) = finish {
        item["finish"] = json!(finish);
    }
    item
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    if !st.prompted {
        return Ok(Json(json!({ "data": [] })));
    }
    st.post_prompt_polls += 1;
    let poll = st.post_prompt_polls;
    let mode = st.mode;

    let mut data: Vec<Value> = Vec::new();
    for (idx, user_text) in st.user_messages.iter().enumerate() {
        data.push(json!({
            "id": format!("msg_u{}", idx + 1),
            "type": "user",
            "time": { "created": 1_700_000_000_000_i64 + (idx as i64) * 1_000 },
            "text": user_text,
        }));
    }

    match mode {
        FakeMode::LateFinal => {
            // Step 1: plain completed text — no finish, no tool or
            // reasoning parts (no progress signals), unchanged for
            // polls 1..40 while the session remains active.
            data.push(assistant_item(
                "msg_a1",
                1_700_000_001_000,
                Some(1_700_000_001_500),
                None,
                json!([{ "type": "text", "text": "Checking the board." }]),
            ));
            if poll >= 40 {
                let final_text = "Done — created it.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Late final card\",\"list_kind\":\"ready\"}]}\n```";
                data.push(assistant_item(
                    "msg_a2",
                    1_700_000_002_000,
                    Some(1_700_000_002_500),
                    Some("stop"),
                    json!([{ "type": "text", "text": final_text }]),
                ));
                data.push(json!({
                    "id": "msg_idle1",
                    "type": "idle",
                    "outcome": "succeeded",
                    "time": { "created": 1_700_000_003_000_i64 },
                }));
            }
        }
        FakeMode::StuckInFlight => {
            // Text (already carrying board-actions) plus a tool part
            // stuck in `running` inside the same item: the step never
            // completes, so only the capture deadline can end the turn.
            let text = "Creating it now.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Timed-out partial card\",\"list_kind\":\"ready\"}]}\n```";
            data.push(assistant_item(
                "msg_a1",
                1_700_000_001_000,
                None,
                None,
                json!([
                    { "type": "text", "text": text },
                    { "type": "tool", "id": "tool_shell", "name": "shell",
                      "state": { "status": "running", "input": { "command": "board list" } } },
                ]),
            ));
        }
        FakeMode::ProgressingLong => {
            // One new completed tool step per poll (progress the
            // capture must notice), none carrying actions; the
            // terminal step (poll >= 20, well past a 2s deadline at
            // ~250ms/poll) is a separate message carrying the block.
            let steps = poll.min(19);
            for i in 1..=steps {
                let created = 1_700_000_001_000_i64 + (i as i64) * 1_000;
                data.push(assistant_item(
                    &format!("msg_step{i}"),
                    created,
                    Some(created + 500),
                    None,
                    json!([
                        { "type": "text", "text": format!("Working step {i}.") },
                        { "type": "tool", "id": format!("tool_{i}"), "name": "shell",
                          "state": { "status": "completed", "input": { "command": format!("step {i}") } } },
                    ]),
                ));
            }
            if poll >= 20 {
                let final_text = "Done after the long turn.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Progressing long card\",\"list_kind\":\"ready\"}]}\n```";
                data.push(assistant_item(
                    "msg_final",
                    1_700_000_100_000,
                    Some(1_700_000_100_500),
                    Some("stop"),
                    json!([{ "type": "text", "text": final_text }]),
                ));
                data.push(json!({
                    "id": "msg_idle1",
                    "type": "idle",
                    "outcome": "succeeded",
                    "time": { "created": 1_700_000_101_000_i64 },
                }));
            }
        }
        FakeMode::TimeoutThenComplete => {
            // The partial text is a PREFIX of the final text (streaming),
            // so the final block extends the action list instead of
            // rewriting it.
            if st.complete {
                data.push(assistant_item(
                    "msg_a1",
                    1_700_000_001_000,
                    Some(1_700_000_002_500),
                    Some("stop"),
                    json!([{ "type": "text", "text": TIMEOUT_THEN_COMPLETE_FINAL }]),
                ));
                data.push(json!({
                    "id": "msg_idle1",
                    "type": "idle",
                    "outcome": "succeeded",
                    "time": { "created": 1_700_000_003_000_i64 },
                }));
            } else {
                data.push(assistant_item(
                    "msg_a1",
                    1_700_000_001_000,
                    None,
                    None,
                    json!([
                        { "type": "text", "text": TIMEOUT_THEN_COMPLETE_PARTIAL },
                        { "type": "tool", "id": "tool_shell", "name": "shell",
                          "state": { "status": "running", "input": { "command": "board list" } } },
                    ]),
                ));
            }
        }
    }

    data.reverse();
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode(mode: FakeMode) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        mode,
        user_messages: Vec::new(),
        prompted: false,
        post_prompt_polls: 0,
        active: HashSet::new(),
        session_counter: 0,
        complete: false,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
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

// ---------------------------------------------------------------------------
// Harness helpers
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-late-reply-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-chat-late-reply-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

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

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup(mode: FakeMode, chat_reply_timeout_secs: u64) -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");

    let mut config = Config::for_test(&temp_database_url());
    let (opencode_url, fake) = spawn_fake_opencode(mode).await;
    config.opencode_url = opencode_url;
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
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("bootstrap should set a cookie")
        .to_str()
        .expect("cookie should be UTF-8");
    let cookie = raw
        .split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain session=")
        .to_owned();

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

    Setup {
        app,
        cookie,
        project_id,
        fake,
    }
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

async fn board_card_titles(s: &Setup) -> Vec<String> {
    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get board should succeed, got: {board}"
    );
    let mut titles = Vec::new();
    for list in board["lists"].as_array().expect("lists should be an array") {
        for card in list["cards"].as_array().expect("cards should be an array") {
            titles.push(
                card["title"]
                    .as_str()
                    .unwrap_or_else(|| panic!("card should have a title, got: {card}"))
                    .to_owned(),
            );
        }
    }
    titles
}

async fn chat_history(s: &Setup) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/messages", s.project_id),
        Some(&s.cookie),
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

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

async fn tick(s: &Setup) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator tick should succeed, got: {body}"
    );
}

// ---------------------------------------------------------------------------
// 1. Late final step after a quiet gap (session still active)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn late_final_step_after_quiet_gap_applies_actions() {
    let s = setup(FakeMode::LateFinal, 15).await;

    let (status, body) = post_chat(&s, "create the late ticket").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let applied = actions_applied(&body);
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("create_card") && a["status"] == json!("ok")),
        "the late final step's board-actions must be applied, got: {applied:?} body: {body}"
    );

    let titles = board_card_titles(&s).await;
    assert!(
        titles.iter().any(|t| t == "Late final card"),
        "board should contain the card created by the late final step, titles: {titles:?}"
    );

    // The coordinator turn must be persisted with its actions recorded.
    let history = chat_history(&s).await;
    let coordinator: Vec<&Value> = history
        .iter()
        .filter(|m| m["role"] == json!("coordinator"))
        .collect();
    assert_eq!(
        coordinator.len(),
        1,
        "one coordinator message should be stored, got: {history:?}"
    );
    let stored = coordinator[0]["actions"].as_array().unwrap_or_else(|| {
        panic!(
            "stored coordinator actions should be an array, got: {}",
            coordinator[0]
        )
    });
    assert!(
        stored
            .iter()
            .any(|a| a["op"] == json!("create_card") && a["status"] == json!("ok")),
        "stored actions_json must record the applied create_card, got: {stored:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Capture timeout with partial text carrying board-actions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn capture_timeout_persists_partial_with_actions_and_chip() {
    let s = setup(FakeMode::StuckInFlight, 2).await;

    let (status, body) = post_chat(&s, "create the ticket").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a capture timeout with a captured partial reply should persist and return 200, got status {status} body: {body}"
    );

    let applied = actions_applied(&body);
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("create_card") && a["status"] == json!("ok")),
        "actions in the captured partial text must be applied, got: {applied:?} body: {body}"
    );
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("capture_timeout") && a["status"] == json!("error")),
        "the capture timeout must surface as a visible error chip, got: {applied:?} body: {body}"
    );

    let titles = board_card_titles(&s).await;
    assert!(
        titles.iter().any(|t| t == "Timed-out partial card"),
        "board should contain the card from the partial reply, titles: {titles:?}"
    );

    // The turn is always persisted once captured — never silently dropped.
    let history = chat_history(&s).await;
    let coordinator: Vec<&Value> = history
        .iter()
        .filter(|m| m["role"] == json!("coordinator"))
        .collect();
    assert_eq!(
        coordinator.len(),
        1,
        "the timed-out turn must still be stored, got: {history:?}"
    );
    let stored = coordinator[0]["actions"].as_array().unwrap_or_else(|| {
        panic!(
            "stored coordinator actions should be an array, got: {}",
            coordinator[0]
        )
    });
    assert!(
        !stored.is_empty(),
        "stored actions_json must not be [] with no trace, got: {stored:?}"
    );
    assert!(
        stored
            .iter()
            .any(|a| a["op"] == json!("capture_timeout") && a["status"] == json!("error")),
        "stored message must record the capture-timeout error, got: {stored:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Capture timeout reconciled by the late terminal reply
// ---------------------------------------------------------------------------

/// Recurrence (2026-12-13 evening): the capture timed out and persisted a
/// partial reply carrying one action plus a `capture_timeout` chip; the
/// upstream turn then finished with the full block (one more action). The
/// background reconciler must apply the remaining action exactly once,
/// update the SAME stored coordinator message and clear the timeout chip.
#[tokio::test]
async fn reconciled_after_capture_timeout_applies_remaining_actions_exactly_once() {
    let s = setup(FakeMode::TimeoutThenComplete, 2).await;

    let (status, body) = post_chat(&s, "create both cards").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a capture timeout with a captured partial reply should persist and return 200, got status {status} body: {body}"
    );
    let applied = actions_applied(&body);
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("create_card") && a["status"] == json!("ok")),
        "the partial action must be applied, got: {applied:?} body: {body}"
    );
    assert!(
        applied
            .iter()
            .any(|a| a["op"] == json!("capture_timeout") && a["status"] == json!("error")),
        "the capture timeout must surface as a visible error chip, got: {applied:?} body: {body}"
    );

    // The upstream turn finishes AFTER the capture deadline.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.complete = true;
        st.active.clear();
    }

    // First tick reconciles the partial turn; the second must be a no-op.
    tick(&s).await;
    tick(&s).await;

    let titles = board_card_titles(&s).await;
    for title in ["Timed-out partial card", "Late reconciled card"] {
        assert_eq!(
            titles.iter().filter(|t| *t == title).count(),
            1,
            "{title} must exist exactly once across the reconcile passes, titles: {titles:?}"
        );
    }

    let history = chat_history(&s).await;
    let coordinator: Vec<&Value> = history
        .iter()
        .filter(|m| m["role"] == json!("coordinator"))
        .collect();
    assert_eq!(
        coordinator.len(),
        1,
        "the reconciled turn must keep exactly one stored message, got: {history:?}"
    );
    let stored = coordinator[0]["actions"].as_array().unwrap_or_else(|| {
        panic!(
            "stored coordinator actions should be an array, got: {}",
            coordinator[0]
        )
    });
    assert_eq!(
        stored
            .iter()
            .filter(|a| a["op"] == json!("create_card") && a["status"] == json!("ok"))
            .count(),
        2,
        "both actions must be recorded exactly once, got: {stored:?}"
    );
    assert!(
        !stored.iter().any(|a| a["op"] == json!("capture_timeout")),
        "the timeout chip must clear once the turn is fully reconciled, got: {stored:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Progressing long turn past the capture deadline (2026-12-13, 3d shape)
// ---------------------------------------------------------------------------

/// RED (recurrence): a multi-step tool-using turn still progressing
/// past `chat_reply_timeout_secs` must NOT be finalized as a truncated
/// partial at the fixed deadline. The deadline extends on progress;
/// the terminal separate message's board-actions apply exactly once
/// in the same request, with no `capture_timeout` chip and no tick.
#[tokio::test]
async fn progressing_long_turn_past_deadline_applies_terminal_actions_without_timeout_chip() {
    let s = setup(FakeMode::ProgressingLong, 2).await;

    // The fake only reaches its terminal step at poll >= 20 (~5s at
    // 250ms/poll), well past the 2s capture deadline: reaching it in
    // this same request at all proves progress extended the deadline.
    let (status, body) = post_chat(&s, "do the long investigation").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    let applied = actions_applied(&body);
    assert!(
        !applied.iter().any(|a| a["op"] == json!("capture_timeout")),
        "a progressing turn must not be finalized with a capture_timeout chip, got: {applied:?} body: {body}"
    );
    assert_eq!(
        applied
            .iter()
            .filter(|a| a["op"] == json!("create_card") && a["status"] == json!("ok"))
            .count(),
        1,
        "the terminal message's action must apply exactly once in-request, got: {applied:?} body: {body}"
    );

    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles
            .iter()
            .filter(|t| *t == "Progressing long card")
            .count(),
        1,
        "the terminal action's card must exist exactly once, titles: {titles:?}"
    );

    let history = chat_history(&s).await;
    let coordinator: Vec<&Value> = history
        .iter()
        .filter(|m| m["role"] == json!("coordinator"))
        .collect();
    assert_eq!(
        coordinator.len(),
        1,
        "one coordinator message should be stored, got: {history:?}"
    );
    let stored = coordinator[0]["actions"].as_array().unwrap_or_else(|| {
        panic!(
            "stored coordinator actions should be an array, got: {}",
            coordinator[0]
        )
    });
    assert!(
        !stored.iter().any(|a| a["op"] == json!("capture_timeout")),
        "stored message must carry no capture_timeout chip, got: {stored:?}"
    );
    assert_eq!(
        stored
            .iter()
            .filter(|a| a["op"] == json!("create_card") && a["status"] == json!("ok"))
            .count(),
        1,
        "stored actions must record the action exactly once, got: {stored:?}"
    );
}
