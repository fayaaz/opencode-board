//! RED-phase tests: coordinator-chat polling must survive a LONG tool gap.
//!
//! Bug under test: `post_coordinator_chat` breaks after ~3 stable polls
//! (~750 ms at the 250 ms poll interval) while the coordinator is
//! mid-tool-call with no new TEXT yet. Real multi-step replies are then
//! truncated to their first step (live-verified: stored reply
//! "Filling out OPENCO-17…" vs the upstream final
//! "Filled out **OPENCO-17** …" after shell/read/grep tools), and any
//! `board-actions` in the later step is lost.
//!
//! Contract under test (future implementation):
//! - The poll loop must NOT terminate while the chat session is reported
//!   active in `GET /api/session/active` (when that fetch is recognised),
//!   even if the assistant texts have been stable for several polls.
//!   It finishes once the session has left the active set and at least
//!   one new assistant text exists.
//! - Stability fallback (fakes/upstreams without a working
//!   `/api/session/active`, e.g. 404): require BOTH the assistant texts
//!   unchanged AND the total message-list content unchanged (no new
//!   messages/parts of any kind) for a sustained window (>= 8 polls
//!   ≈ 2 s) before breaking, so legacy single-step replies still
//!   complete well before the deadline instead of timing out (504).
//! - The final reply is ALL new assistant texts since the pre-prompt
//!   baseline joined together; actions are parsed from the joined text
//!   (existing bare/fenced tolerance).
//!
//! Fake OpenCode (time-based: advances by POST-PROMPT POLL COUNT with
//! LONG gaps; the backend polls every 250 ms, so polls 3-10 model
//! ~2 s of tool/thinking time with no new text). Real v2 shapes with
//! `time.created` ascending:
//! - Baseline pre-prompt `GET /api/session/{id}/message` -> `[]`
//!   (not counted as a poll).
//! - Long-gap mode: polls 1-2 -> assistant1 text "Checking the board."
//!   (`time.completed` set), session ACTIVE. Polls 3-10 -> unchanged
//!   assistant texts (assistant2's `shell` tool part appears at poll 3
//!   with NO new text), session still ACTIVE. Poll >= 11 -> assistant3
//!   text "Done — moved it.\n{\"actions\":[{\"op\":\"move_card\",…}]}"
//!   appears and the session is removed from the active set.
//!   `GET /api/session/active` reflects the active flag (true until
//!   poll >= 11).
//! - Legacy mode: `GET /api/session/active` -> 404 always; a
//!   single-step reply appears at poll 1 and is unchanged thereafter.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const FIRST_TEXT: &str = "Checking the board.";
const FINAL_TEXT: &str = "Done — moved it.";
const LEGACY_TEXT: &str = "Legacy reply — all done.";

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/coordinator_transcript.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-multistep-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-chat-multistep-root-{}",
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
// FAKE OpenCode server (poll-count driven, real shapes)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FakeMode {
    /// Long tool gap: final text only at poll >= 11; session active
    /// until then; `/api/session/active` served normally.
    LongGap,
    /// No `/api/session/active` endpoint (404); single-step reply at
    /// poll 1, unchanged thereafter.
    LegacyNoActive,
}

struct FakeState {
    mode: FakeMode,
    /// User prompt texts appended by `POST .../prompt`, in order.
    user_messages: Vec<String>,
    /// False until the first prompt lands. The pre-prompt baseline
    /// fetch (not prompted yet) returns `[]` and does not count.
    prompted: bool,
    /// Number of `GET /api/session/{id}/message` calls AFTER the prompt.
    post_prompt_polls: usize,
    /// Session ids currently reported by `GET /api/session/active`
    /// (only consulted in LongGap mode).
    active: HashSet<String>,
    session_counter: usize,
    /// Card id interpolated into the fake tool command and the bare
    /// actions JSON of the final assistant text; set by the test.
    card_id: String,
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

/// Appends only the user message and flips the fake to "prompted"; the
/// assistant steps are synthesized by the messages endpoint based on
/// the post-prompt poll count.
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
    let (mode, ids) = {
        let st = state.lock().expect("fake state lock");
        let mut ids: Vec<String> = st.active.iter().cloned().collect();
        ids.sort();
        (st.mode, ids)
    };
    if mode == FakeMode::LegacyNoActive {
        // Legacy upstream without the active endpoint at all.
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not found" })),
        ));
    }
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

fn assistant_item(id: &str, created: i64, completed: i64, content: Value) -> Value {
    json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": {
            "id": "muse-ember-1.1-free",
            "providerID": "opencode",
            "variant": "high",
        },
        "time": { "created": created, "completed": completed },
        "content": content,
    })
}

/// Poll-count driven transcript (see the module doc). The pre-prompt
/// baseline fetch returns `[]` and is not counted.
async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake state lock");
    if !st.prompted {
        // Pre-prompt baseline fetch.
        return Ok(Json(json!({ "data": [] })));
    }
    st.post_prompt_polls += 1;
    let poll = st.post_prompt_polls;
    let mode = st.mode;
    if mode == FakeMode::LongGap && poll >= 11 {
        // Final step reached: the session finishes and leaves the
        // active set.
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

    match mode {
        FakeMode::LongGap => {
            // Step 1 (polls >= 1): status text, already
            // `time.completed` — what today's poll loop breaks on
            // after ~3 stable polls, truncating the reply.
            data.push(assistant_item(
                "msg_a1",
                1_700_000_001_000,
                1_700_000_001_500,
                json!([{ "type": "text", "text": FIRST_TEXT }]),
            ));

            // Step 2 (polls >= 3): mid-tool-call `shell` part — NO new
            // assistant text (texts stay ["Checking the board."])
            // while the session remains active through poll 10.
            if poll >= 3 {
                data.push(assistant_item(
                    "msg_a2",
                    1_700_000_002_000,
                    1_700_000_002_500,
                    json!([
                        {
                            "type": "tool",
                            "id": "tool_1",
                            "name": "shell",
                            "state": {
                                "status": "running",
                                "input": { "command": format!("board get {}", st.card_id) },
                            },
                            "time": { "created": 1_700_000_002_100_i64 },
                        },
                        { "type": "text", "text": "" },
                    ]),
                ));
            }

            // Step 3 (polls >= 11): final text with a BARE actions
            // object (existing bare tolerance must parse the joined
            // reply), and the session has left the active set.
            if poll >= 11 {
                let final_text = format!(
                    "{FINAL_TEXT}\n{{\"actions\":[{{\"op\":\"move_card\",\"card_id\":\"{}\",\"to\":\"ready\"}}]}}",
                    st.card_id
                );
                data.push(assistant_item(
                    "msg_a3",
                    1_700_000_003_000,
                    1_700_000_003_500,
                    json!([{ "type": "text", "text": final_text }]),
                ));
            }
        }
        FakeMode::LegacyNoActive => {
            // Single-step reply from poll 1, unchanged thereafter.
            data.push(assistant_item(
                "msg_a1",
                1_700_000_001_000,
                1_700_000_001_500,
                json!([{ "type": "text", "text": LEGACY_TEXT }]),
            ));
        }
    }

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
        card_id: String::new(),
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

fn set_fake_card_id(fake: &Arc<Mutex<FakeState>>, card_id: &str) {
    fake.lock().expect("fake state lock").card_id = card_id.to_owned();
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/coordinator_transcript.rs)
// ---------------------------------------------------------------------------

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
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

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

struct Setup {
    app: Router,
    cookie: String,
    root: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup(mode: FakeMode) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode(mode).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    // 10 s comfortably covers poll >= 11 at 250 ms/poll (~2.75 s) and
    // the >= 8-poll legacy stability window (~2.25 s), while still
    // failing fast if a loop ever runs to the deadline.
    config.chat_reply_timeout_secs = 10;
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
        root,
        project_id,
        fake,
    }
}

// ---------------------------------------------------------------------------
// Board / card helpers (mirroring tests/coordinator_transcript.rs)
// ---------------------------------------------------------------------------

async fn get_board_ok(app: Router, cookie: &str, project_id: &str) -> Value {
    let (status, _h, body) = get_json(
        app,
        &format!("/api/projects/{project_id}/board"),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get board should succeed, got body: {body}"
    );
    body
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

fn cards_in_kind(board: &Value, kind: &str) -> Vec<Value> {
    list_by_kind(board, kind)["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .clone()
}

fn find_card_in_kind(board: &Value, kind: &str, card_id: &str) -> Option<Value> {
    cards_in_kind(board, kind)
        .into_iter()
        .find(|card| card["id"].as_str() == Some(card_id))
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

fn id_of(value: &Value, what: &str) -> String {
    value["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{what} should have a string id, got: {value}"))
        .to_owned()
}

// ---------------------------------------------------------------------------
// Coordinator-chat helpers
// ---------------------------------------------------------------------------

async fn post_chat(
    s: &Setup,
    project_id: &str,
    message: &str,
) -> (StatusCode, Value) {
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{project_id}/coordinator-chat"),
        &json!({ "message": message }),
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

fn actions_applied(body: &Value) -> &Vec<Value> {
    body["actions_applied"]
        .as_array()
        .unwrap_or_else(|| panic!("actions_applied should be an array, got: {body}"))
}

fn reply_of(body: &Value) -> &str {
    body["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("response should have a string reply, got: {body}"))
}

// ---------------------------------------------------------------------------
// 1. long_tool_gap_still_collects_final_reply
// ---------------------------------------------------------------------------

#[tokio::test]
async fn long_tool_gap_still_collects_final_reply() {
    let s = setup(FakeMode::LongGap).await;

    // Seed a backlog card; the fake's final step moves it to ready.
    let card = create_card_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Move me please",
        "seeded in backlog for the long-gap chat",
    )
    .await;
    let card_id = id_of(&card, "seed card");
    set_fake_card_id(&s.fake, &card_id);

    // Timeline (250 ms/poll): assistant1 text at polls 1-2, a tool
    // part with no new text at polls 3-10 (session reported active
    // throughout — ~2 s of tool/thinking time), final text plus
    // active-set removal at poll >= 11. Today the loop breaks after
    // ~3 stable polls (~poll 4), so the reply is only step 1.
    let (status, body) = post_chat(&s, &s.project_id, "move it").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // The reply must join ALL new assistant texts since the baseline:
    // step 1 ("Checking the board.") AND step 3 ("Done — moved it.").
    let reply = reply_of(&body);
    assert!(
        reply.contains("Checking the board"),
        "reply should contain the first step \"Checking the board\", got: {reply} (body: {body})"
    );
    assert!(
        reply.contains("Done — moved it"),
        "reply should contain the final step \"Done — moved it\" from \
         after the long tool gap, got: {reply} (body: {body})"
    );
    assert!(
        !reply.contains("\"actions\""),
        "reply must have the bare actions JSON stripped, got: {reply}"
    );

    // The bare actions object lives in the final step: parsing the
    // JOINED reply must find it, apply the move, and report it ok.
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?} body: {body}");
    assert_eq!(applied[0]["op"], json!("move_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");

    // Board: the seeded backlog card is now in ready.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "ready", &card_id).is_some(),
        "seeded card {card_id} should be in ready after the long-gap chat, board: {board}"
    );
    assert!(
        find_card_in_kind(&board, "backlog", &card_id).is_none(),
        "seeded card {card_id} should have left backlog, board: {board}"
    );

    let _ = &s.root;
}

// ---------------------------------------------------------------------------
// 2. legacy_no_active_endpoint_still_completes
// ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_no_active_endpoint_still_completes() {
    let s = setup(FakeMode::LegacyNoActive).await;

    // Single-step reply appears at poll 1 and never changes;
    // `GET /api/session/active` is 404 in this fake, so completion
    // must come from the stability fallback (texts AND total content
    // unchanged for a sustained window) — not from the active set,
    // and not from running into the deadline (504).
    let (status, body) = post_chat(&s, &s.project_id, "move it").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat without a working /api/session/active should \
         still complete via the stability fallback (not 504), \
         got status {status} body: {body}"
    );

    let reply = reply_of(&body);
    assert!(
        reply.contains("Legacy reply"),
        "reply should contain the single-step legacy text \"Legacy reply\", got: {reply} (body: {body})"
    );

    let applied = actions_applied(&body);
    assert!(
        applied.is_empty(),
        "plain legacy reply should apply no actions, got: {applied:?} (body: {body})"
    );

    let _ = &s.root;
}
