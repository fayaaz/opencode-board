//! RED-phase tests: coordinator-chat polling must survive a tool call
//! embedded in the SAME assistant item as the first status text.
//!
//! Live bug (2026-12-13, OPENCO-18): the coordinator's first assistant
//! item streamed a short status text and then ran a `shell` tool
//! (`board get …`) for several seconds. During that execution the
//! joined texts, the total message count and the assistant count were
//! ALL unchanged (the tool part lives inside the existing item), so
//! the poll loop's "8 unchanged polls" escape hatch fired ~6 s in and
//! persisted only "Filling in OPENCO-18 — I'll check its current
//! details…". The real final step (13k chars ending in a fenced
//! `board-actions` block with an update + five creates, `finish:
//! "stop"`, followed by a trailing `type:"idle"` item) arrived ~50 s
//! later and was dropped: no cards created, OPENCO-18 unchanged.
//! `tests/chat_multistep.rs` does not catch this because its fake
//! inserts the tool step as a NEW item at poll 3 (changing the count
//! and resetting the unchanged counter).
//!
//! Contract under test (future implementation):
//! - The poll loop must NOT terminate on a stability window while the
//!   newest assistant step is still in flight: a tool part whose
//!   state is not completed, `finish:"tool-calls"`, or a real-shaped
//!   item with no `time.completed` yet.
//! - Turn completion is recognised from the real v2 terminal markers
//!   even if `/api/session/active` still lists the session: a new
//!   trailing `type:"idle"` item, or the newest new assistant item
//!   carrying `finish:"stop"`.
//! - The existing terminations keep working: session leaving the
//!   active set, and the >= 8-poll stability fallback for legacy
//!   upstreams (no recognised active set / no progress signals).
//! - The final reply is ALL new assistant texts since the pre-prompt
//!   baseline joined together; actions are parsed from the joined text.
//!
//! Fake OpenCode (poll-count driven, REAL v2 shapes, newest-first):
//! - Baseline pre-prompt `GET /api/session/{id}/message` -> `[]`.
//! - Polls 1-9: one assistant item (created 1000, no `time.completed`,
//!   no `finish`) whose content is a reasoning part, the status text
//!   "Checking the board." and a `shell` tool part in state `running`.
//!   Texts/counts unchanged across these polls; session ACTIVE.
//! - Polls 10-12: same item completes with `finish:"tool-calls"` and
//!   the tool state `completed`.
//! - Polls 13-15: + a second, tool-only assistant item
//!   (`finish:"tool-calls"`).
//! - Polls >= 16: + a final assistant item (`finish:"stop"`) whose
//!   text carries a fenced ```board-actions create_card block, plus a
//!   trailing `type:"idle"` item. The session is NEVER removed from
//!   the active set, so completion must come from the terminal
//!   markers, not the active set and not the stability fallback.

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
const FINAL_TEXT: &str = "Done — created it.";
const CREATED_TITLE: &str = "Created via real-shape chat";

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

struct FakeState {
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
    let ids = {
        let st = state.lock().expect("fake state lock");
        let mut ids: Vec<String> = st.active.iter().cloned().collect();
        ids.sort();
        ids
    };
    // NOTE: the session is NEVER removed from the active set in this
    // fake — completion must come from the terminal markers
    // (`finish:"stop"` / trailing idle item), as on the real upstream
    // where the active set can lag the finished turn.
    let mut map = serde_json::Map::new();
    for id in ids {
        map.insert(id, json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

fn assistant_item(id: &str, created: i64, completed: Option<i64>, finish: Option<&str>, content: Value) -> Value {
    let mut time = json!({ "created": created });
    if let Some(completed) = completed {
        time["completed"] = json!(completed);
    }
    let mut item = json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": {
            "id": "muse-ember-1.1-free",
            "providerID": "opencode-go",
            "variant": "high",
        },
        "time": time,
        "content": content,
    });
    if let Some(finish) = finish {
        item["finish"] = json!(finish);
    }
    item
}

fn tool_part(name: &str, status: &str, command: &str) -> Value {
    json!({
        "type": "tool",
        "id": format!("tool_{name}"),
        "name": name,
        "state": {
            "status": status,
            "input": { "command": command },
        },
        "time": { "created": 1_700_000_001_100_i64 },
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
    let _ = &id;

    // Built oldest-first, then reversed: the real upstream lists
    // messages newest-first.
    let mut data: Vec<Value> = Vec::new();
    for (idx, user_text) in st.user_messages.iter().enumerate() {
        data.push(json!({
            "id": format!("msg_u{}", idx + 1),
            "type": "user",
            "time": { "created": 1_700_000_000_000_i64 + (idx as i64) * 1_000 },
            "text": user_text,
        }));
    }

    // Step 1 (all polls): status text + a `shell` tool in the SAME
    // item. Polls 1-9 the tool is running and the item has no
    // `time.completed`/`finish` yet — joined texts and item counts
    // are unchanged across these polls (the live OPENCO-18 gap).
    // Polls >= 10 the item completes with finish:"tool-calls".
    let (step1_completed, step1_finish, tool_status) = if poll >= 10 {
        (
            Some(1_700_000_001_500),
            Some("tool-calls"),
            "completed",
        )
    } else {
        (None, None, "running")
    };
    data.push(assistant_item(
        "msg_a1",
        1_700_000_001_000,
        step1_completed,
        step1_finish,
        json!([
            { "type": "reasoning", "text": "Checking the board first." },
            { "type": "text", "text": FIRST_TEXT },
            tool_part("shell", tool_status, &format!("board get {}", st.card_id)),
        ]),
    ));

    // Step 2 (polls >= 13): a second, tool-only assistant step.
    if poll >= 13 {
        data.push(assistant_item(
            "msg_a2",
            1_700_000_002_000,
            Some(1_700_000_002_500),
            Some("tool-calls"),
            json!([tool_part("read", "completed", "read static/app.js")]),
        ));
    }

    // Step 3 (polls >= 16): final text with a fenced board-actions
    // block, plus the trailing idle item the real upstream appends.
    if poll >= 16 {
        let final_text = format!(
            "{FINAL_TEXT}\n```board-actions\n{{\"actions\":[{{\"op\":\"create_card\",\"title\":\"{CREATED_TITLE}\",\"list_kind\":\"ready\"}}]}}\n```"
        );
        data.push(assistant_item(
            "msg_a3",
            1_700_000_003_000,
            Some(1_700_000_003_500),
            Some("stop"),
            json!([{ "type": "text", "text": final_text }]),
        ));
        data.push(json!({
            "id": "msg_idle1",
            "type": "idle",
            "outcome": "succeeded",
            "time": { "created": 1_700_000_004_000_i64 },
        }));
    }

    data.reverse();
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

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    // 15 s comfortably covers poll >= 16 at 250 ms/poll (~4 s plus
    // per-poll upstream latency), while still failing fast if a loop
    // ever runs to the deadline.
    config.chat_reply_timeout_secs = 15;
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
// 1. tool_in_first_item_gap_then_terminal_stop_applies_actions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_in_first_item_gap_then_terminal_stop_applies_actions() {
    let s = setup().await;

    // Seed a backlog card (referenced by the fake's shell tool call).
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

    // Timeline (250 ms/poll): polls 1-9 carry step 1's status text
    // plus a RUNNING shell tool inside the same item (texts/counts
    // unchanged, session active); polls 10-15 complete step 1 and
    // step 2 as finish:"tool-calls"; poll >= 16 adds the final
    // finish:"stop" step with the board-actions block and a trailing
    // idle item, while the session stays in the active set forever.
    // The current loop breaks on the stability window during polls
    // 1-9, so the reply is only step 1 and no card is created.
    let (status, body) = post_chat(&s, &s.project_id, "create the ticket").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // The reply must join ALL new assistant texts since the baseline:
    // step 1 ("Checking the board.") AND the final step
    // ("Done — created it."), with the actions block stripped.
    let reply = reply_of(&body);
    assert!(
        reply.contains("Checking the board"),
        "reply should contain the first step \"Checking the board\", got: {reply} (body: {body})"
    );
    assert!(
        reply.contains("Done — created it"),
        "reply should contain the final step \"Done — created it\" from \
         after the tool gap, got: {reply} (body: {body})"
    );
    assert!(
        !reply.contains("board-actions"),
        "reply must have the board-actions block stripped, got: {reply}"
    );

    // The actions block lives in the final step: parsing the JOINED
    // reply must find it, apply the create, and report it ok.
    let applied = actions_applied(&body);
    assert_eq!(applied.len(), 1, "actions_applied: {applied:?} body: {body}");
    assert_eq!(applied[0]["op"], json!("create_card"), "body: {body}");
    assert_eq!(applied[0]["status"], json!("ok"), "body: {body}");
    let created_id = applied[0]["card_id"]
        .as_str()
        .unwrap_or_else(|| panic!("create entry should have a card_id, got: {}", applied[0]));

    // Board: the created card is in ready; the seed card is untouched.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert!(
        find_card_in_kind(&board, "ready", created_id).is_some(),
        "created card {created_id} should be in ready after the chat, board: {board}"
    );
    assert!(
        find_card_in_kind(&board, "backlog", &card_id).is_some(),
        "seeded card {card_id} should still be in backlog, board: {board}"
    );

    let _ = &s.root;
}
