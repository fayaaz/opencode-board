//! RED-phase tests: `board-actions` in replies to messages sent directly
//! to the coordinator session (OpenCode Desktop / TUI / another client)
//! must be parsed and applied exactly once, not only replies to messages
//! sent through the board's coordinator-chat endpoint.
//!
//! Background: the board coordinator session is a normal OpenCode
//! session. A user message sent from Desktop bypasses
//! `POST /api/projects/{id}/coordinator-chat`, so no durable
//! `coordinator_turns` row exists for it and
//! `finalize_coordinator_turn` / `reconcile_coordinator_turns` never see
//! its reply — today its `board-actions` block is silently dropped.
//!
//! Contract under test:
//! - a reload/poll (`GET .../coordinator-chat/messages`) syncs upstream
//!   user + assistant messages for the project's active coordinator
//!   session into board chat and applies the reply's board-actions
//!   exactly once (card created, user message persisted, coordinator
//!   message persisted with the fenced block stripped and the applied
//!   action recorded with `status:"ok"`);
//! - the coordinator tick (`POST /api/coordinator/tick`) applies a
//!   direct upstream exchange exactly once even without a prior reload;
//! - a malformed direct `board-actions` block is synced once with a
//!   `parse_block` / `status:"error"` action entry, never duplicated;
//! - a board-chat-initiated turn keeps working identically and is not
//!   duplicated when the direct-sync path later replays the same
//!   upstream transcript (a subsequent direct exchange on the same
//!   session still applies exactly once);
//! - board-actions in a ticket-agent session (not a
//!   `coordinator_chat_sessions` upstream session) are never applied,
//!   while a genuine coordinator direct exchange is.
//!
//! The fake OpenCode serves several session ids with mutable
//! transcripts in real v2 shapes (newest-first items, `time.created`,
//! user items `type:"user"` with top-level `text`, assistant items
//! `type:"assistant"` with `content:[{type:"text",...}]`,
//! `finish:"stop"` + `time.completed`, plus a trailing idle item) and
//! asserts the Basic-auth header like the other harness fakes. Direct
//! exchanges are seeded by inserting an active
//! `coordinator_chat_sessions` row pointing at the fake session — no
//! `POST .../coordinator-chat` turn is created for them.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const DESKTOP_SESSION: &str = "ses_coordinator_desktop";
const TICK_SESSION: &str = "ses_coordinator_tick";
const MALFORMED_SESSION: &str = "ses_coordinator_malformed";
const TICKET_SESSION: &str = "ses_ticket_agent";

// ---------------------------------------------------------------------------
// Real v2 upstream item constructors
// ---------------------------------------------------------------------------

fn user_item(id: &str, created: i64, text: &str) -> Value {
    json!({
        "id": id,
        "type": "user",
        "time": { "created": created },
        "text": text,
    })
}

fn assistant_item(id: &str, created: i64, completed: i64, text: &str) -> Value {
    json!({
        "id": id,
        "type": "assistant",
        "agent": "build",
        "model": {
            "id": "muse-ember-1.1-free",
            "providerID": "opencode-go",
            "variant": "high",
        },
        "time": { "created": created, "completed": completed },
        "finish": "stop",
        "content": [{ "type": "text", "text": text }],
    })
}

fn idle_item(id: &str, created: i64) -> Value {
    json!({
        "id": id,
        "type": "idle",
        "outcome": "succeeded",
        "time": { "created": created },
    })
}

/// One finished direct exchange (user + assistant + idle), chronological.
fn direct_exchange(
    user_id: &str,
    assistant_id: &str,
    idle_id: &str,
    created: i64,
    user_text: &str,
    reply_text: &str,
) -> Vec<Value> {
    vec![
        user_item(user_id, created, user_text),
        assistant_item(assistant_id, created + 1_000, created + 1_500, reply_text),
        idle_item(idle_id, created + 2_000),
    ]
}

fn create_card_reply(prefix: &str, title: &str) -> String {
    format!(
        "{prefix}\n```board-actions\n{{\"actions\":[{{\"op\":\"create_card\",\"title\":\"{title}\",\"list_kind\":\"ready\"}}]}}\n```"
    )
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (multi-session, mutable transcripts, real shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    /// Per-session transcripts in chronological (oldest-first) order;
    /// served newest-first like the real endpoint.
    transcripts: HashMap<String, Vec<Value>>,
    /// Queued assistant replies for prompt-driven (board-chat) sessions.
    replies: VecDeque<String>,
    active: HashSet<String>,
    session_counter: usize,
    prompt_counter: usize,
    prompt_texts: Vec<String>,
    worktree_dir: String,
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

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let worktree_dir = state.lock().expect("fake state lock").worktree_dir.clone();
    Ok(Json(json!({ "directory": worktree_dir })))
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
    st.transcripts.entry(id.clone()).or_default();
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
    AxumPath(id): AxumPath<String>,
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
    st.prompt_texts.push(text.clone());
    st.prompt_counter += 1;
    let n = st.prompt_counter;
    let base = 1_700_000_100_000_i64 + (n as i64) * 10_000;
    let user_id = format!("msg_u_prompt{n}");
    let reply = st.replies.pop_front();
    let transcript = st.transcripts.entry(id.clone()).or_default();
    // Record the sent prompt as a real-shaped user item, exactly like a
    // real upstream session would echo it back on later fetches.
    transcript.push(user_item(&user_id, base, &text));
    if let Some(reply) = reply {
        transcript.push(assistant_item(
            &format!("msg_a_prompt{n}"),
            base + 1_000,
            base + 1_500,
            &reply,
        ));
        transcript.push(idle_item(&format!("msg_idle_prompt{n}"), base + 2_000));
        st.active.remove(&id);
    }
    // Echo the admitted user message id (the tolerant admission lookup
    // reads `data.id`), so the board turn knows its upstream user item.
    Ok(Json(json!({ "data": { "id": user_id } })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").active.remove(&id);
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let mut map = serde_json::Map::new();
    for id in &st.active {
        map.insert(id.clone(), json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": Value::Object(map) })))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let mut data: Vec<Value> = st.transcripts.get(&id).cloned().unwrap_or_default();
    // Real OpenCode lists newest first.
    data.reverse();
    Ok(Json(json!({ "data": data })))
}

async fn fake_session_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let data: Vec<Value> = st
        .transcripts
        .keys()
        .map(|id| json!({ "id": id }))
        .collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_info(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn fake_project(
    State(_state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!([])))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        transcripts: HashMap::new(),
        replies: VecDeque::new(),
        active: HashSet::new(),
        session_counter: 0,
        prompt_counter: 0,
        prompt_texts: Vec::new(),
        worktree_dir: worktree_dir.to_owned(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route(
            "/api/session",
            post(fake_create_session).get(fake_session_list),
        )
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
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

/// Replace a fake session's transcript (chronological order).
fn set_transcript(fake: &Arc<Mutex<FakeState>>, session_id: &str, items: Vec<Value>) {
    let mut st = fake.lock().expect("fake state lock");
    st.transcripts.insert(session_id.to_owned(), items);
    st.active.remove(session_id);
}

/// Append items to a fake session's transcript (chronological order).
fn append_transcript(fake: &Arc<Mutex<FakeState>>, session_id: &str, items: Vec<Value>) {
    let mut st = fake.lock().expect("fake state lock");
    st.transcripts
        .entry(session_id.to_owned())
        .or_default()
        .extend(items);
    st.active.remove(session_id);
}

fn queue_reply(fake: &Arc<Mutex<FakeState>>, reply: &str) {
    fake.lock()
        .expect("fake state lock")
        .replies
        .push_back(reply.to_owned());
}

// ---------------------------------------------------------------------------
// Board harness (Config::for_test + build_app + oneshot)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-direct-actions-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-direct-actions-root-{}",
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
    db_url: String,
    fake: Arc<Mutex<FakeState>>,
    _root: PathBuf,
    _dir: PathBuf,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    let dir = std::fs::canonicalize(&dir).expect("project dir should canonicalize");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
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
        db_url,
        fake,
        _root: root,
        _dir: dir,
    }
}

async fn db_pool(s: &Setup) -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&s.db_url)
        .await
        .expect("test should connect to the board database")
}

/// Seed an active local coordinator chat session whose upstream session
/// id is known. No board-chat turn is created for direct messages.
async fn seed_coordinator_session(s: &Setup, local_id: &str, upstream_session_id: &str) {
    let pool = db_pool(s).await;
    sqlx::query(
        "INSERT INTO coordinator_chat_sessions \
         (id, project_id, session_id, title, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, NULL, 1, ?, ?)",
    )
    .bind(local_id)
    .bind(&s.project_id)
    .bind(upstream_session_id)
    .bind("2026-01-01T00:00:00+00:00")
    .bind("2026-01-01T00:00:00+00:00")
    .execute(&pool)
    .await
    .expect("test should seed a coordinator chat session");
    pool.close().await;
}

/// Attach an upstream (ticket-agent) session id to a card in the DB.
async fn seed_card_session(s: &Setup, card_id: &str, session_id: &str) {
    let pool = db_pool(s).await;
    sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
        .bind(session_id)
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("test should attach a session id to the card");
    pool.close().await;
}

async fn get_messages(s: &Setup) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/messages", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get coordinator-chat messages should succeed, got: {body}"
    );
    body
}

async fn tick_ok(s: &Setup) {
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
        "coordinator tick should succeed, got status {status} body: {body}"
    );
}

async fn board_titles(s: &Setup) -> Vec<String> {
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

fn title_count(titles: &[String], title: &str) -> usize {
    titles.iter().filter(|t| t.as_str() == title).count()
}

/// Titles in the list of the given kind (`ready`, …).
async fn board_titles_in_kind(s: &Setup, kind: &str) -> Vec<String> {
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
    let list = board["lists"]
        .as_array()
        .expect("lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"));
    list["cards"]
        .as_array()
        .expect("list cards should be an array")
        .iter()
        .map(|card| {
            card["title"]
                .as_str()
                .unwrap_or_else(|| panic!("card should have a title, got: {card}"))
                .to_owned()
        })
        .collect()
}

fn chat_messages(history: &Value) -> Vec<Value> {
    history["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("messages should be an array, got: {history}"))
        .clone()
}

/// Stored messages with the given role whose body contains `needle`.
fn messages_with(history: &Value, role: &str, needle: &str) -> Vec<Value> {
    chat_messages(history)
        .into_iter()
        .filter(|m| {
            m["role"] == json!(role) && m["body"].as_str().unwrap_or_default().contains(needle)
        })
        .collect()
}

/// Action entries across ALL stored messages matching op + status.
fn action_entries(history: &Value, op: &str, status: &str) -> Vec<Value> {
    let mut found = Vec::new();
    for message in chat_messages(history) {
        if let Some(actions) = message["actions"].as_array() {
            for action in actions {
                if action["op"] == json!(op) && action["status"] == json!(status) {
                    found.push(action.clone());
                }
            }
        }
    }
    found
}

async fn create_card_ok(s: &Setup, title: &str) -> String {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": s.project_id,
            "title": title,
            "description": "seeded ticket-agent card",
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {card}"
    );
    card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned()
}

// ---------------------------------------------------------------------------
// 1. Direct Desktop reply is applied on reload/poll, exactly once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn direct_desktop_reply_applied_once_on_reload_poll() {
    let s = setup().await;
    seed_coordinator_session(&s, "local_coord_desktop", DESKTOP_SESSION).await;
    set_transcript(
        &s.fake,
        DESKTOP_SESSION,
        direct_exchange(
            "msg_u_desktop",
            "msg_a_desktop",
            "msg_idle_desktop",
            1_700_000_001_000,
            "Create a card from Desktop",
            &create_card_reply("Done.", "From Desktop"),
        ),
    );

    // A plain reload/poll must sync the direct exchange (there was no
    // POST .../coordinator-chat turn for it) and apply its actions.
    let history = get_messages(&s).await;

    let titles = board_titles(&s).await;
    assert_eq!(
        title_count(&titles, "From Desktop"),
        1,
        "reload must apply the direct board-actions create_card exactly once, titles: {titles:?}"
    );
    let ready = board_titles_in_kind(&s, "ready").await;
    assert_eq!(
        title_count(&ready, "From Desktop"),
        1,
        "the direct-created card must land in the ready list, ready titles: {ready:?}"
    );

    let user_messages = messages_with(&history, "user", "Create a card from Desktop");
    assert_eq!(
        user_messages.len(),
        1,
        "the direct user message must be synced into board chat exactly once, got: {history}"
    );

    let coordinator = messages_with(&history, "coordinator", "Done.");
    assert_eq!(
        coordinator.len(),
        1,
        "the direct assistant reply must be stored as exactly one coordinator message, got: {history}"
    );
    let body = coordinator[0]["body"].as_str().unwrap_or_else(|| {
        panic!(
            "coordinator body should be a string, got: {}",
            coordinator[0]
        )
    });
    assert!(
        !body.contains("board-actions") && !body.contains("create_card"),
        "the stored coordinator reply must have the board-actions block stripped, got body: {body}"
    );
    let ok_creates = action_entries(&history, "create_card", "ok");
    assert_eq!(
        ok_creates.len(),
        1,
        "the stored coordinator message must record exactly one create_card action with status ok, got: {history}"
    );

    // Re-polling / reloading and ticking must not re-apply anything.
    let history2 = get_messages(&s).await;
    tick_ok(&s).await;
    let history3 = get_messages(&s).await;

    for replay in [&history2, &history3] {
        assert_eq!(
            messages_with(replay, "user", "Create a card from Desktop").len(),
            1,
            "replay must not duplicate the synced direct user message, got: {replay}"
        );
        assert_eq!(
            messages_with(replay, "coordinator", "Done.").len(),
            1,
            "replay must not duplicate the synced coordinator reply, got: {replay}"
        );
        assert_eq!(
            action_entries(replay, "create_card", "ok").len(),
            1,
            "replay must not duplicate the recorded create_card action, got: {replay}"
        );
    }
    let titles_after = board_titles(&s).await;
    assert_eq!(
        title_count(&titles_after, "From Desktop"),
        1,
        "replay must not duplicate the direct-created card, titles: {titles_after:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. The coordinator tick applies a direct exchange without a reload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn direct_desktop_reply_applied_once_on_tick() {
    let s = setup().await;
    seed_coordinator_session(&s, "local_coord_tick", TICK_SESSION).await;
    set_transcript(
        &s.fake,
        TICK_SESSION,
        direct_exchange(
            "msg_u_desktop_tick",
            "msg_a_desktop_tick",
            "msg_idle_desktop_tick",
            1_700_000_011_000,
            "Create a card from Desktop via tick",
            &create_card_reply("Done via tick.", "From Desktop Via Tick"),
        ),
    );

    // Drive ONLY the tick reconciler (no prior GET .../messages).
    tick_ok(&s).await;
    let titles = board_titles(&s).await;
    assert_eq!(
        title_count(&titles, "From Desktop Via Tick"),
        1,
        "one tick must apply the direct board-actions create_card exactly once, titles: {titles:?}"
    );

    tick_ok(&s).await;
    let titles_after = board_titles(&s).await;
    assert_eq!(
        title_count(&titles_after, "From Desktop Via Tick"),
        1,
        "a second tick must not duplicate the direct-created card, titles: {titles_after:?}"
    );

    // The tick must also have persisted the synced transcript exactly once.
    let history = get_messages(&s).await;
    assert_eq!(
        messages_with(&history, "user", "Create a card from Desktop via tick").len(),
        1,
        "tick sync must persist the direct user message exactly once, got: {history}"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Done via tick.").len(),
        1,
        "tick sync must persist exactly one coordinator reply for the direct turn, got: {history}"
    );
    assert_eq!(
        action_entries(&history, "create_card", "ok").len(),
        1,
        "tick sync must record exactly one create_card ok action across replays, got: {history}"
    );
}

// ---------------------------------------------------------------------------
// 3. Malformed direct board-actions are reported once, never duplicated
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_direct_board_actions_reported_once_on_reload() {
    let s = setup().await;
    seed_coordinator_session(&s, "local_coord_malformed", MALFORMED_SESSION).await;
    set_transcript(
        &s.fake,
        MALFORMED_SESSION,
        direct_exchange(
            "msg_u_desktop_bad",
            "msg_a_desktop_bad",
            "msg_idle_desktop_bad",
            1_700_000_021_000,
            "Create a card from Desktop (broken)",
            "Broken reply.\n```board-actions\n{\"actions\":[not json at all !!!]}\n```",
        ),
    );

    let history = get_messages(&s).await;
    let coordinator = messages_with(&history, "coordinator", "Broken reply.");
    assert_eq!(
        coordinator.len(),
        1,
        "the malformed direct reply must be synced as exactly one coordinator message, got: {history}"
    );
    let body = coordinator[0]["body"].as_str().unwrap_or_else(|| {
        panic!(
            "coordinator body should be a string, got: {}",
            coordinator[0]
        )
    });
    assert!(
        !body.contains("board-actions"),
        "the stored malformed reply must have the board-actions block stripped, got body: {body}"
    );
    let parse_errors = action_entries(&history, "parse_block", "error");
    assert_eq!(
        parse_errors.len(),
        1,
        "the malformed direct block must be reported exactly once as a parse_block error, got: {history}"
    );
    assert!(
        parse_errors[0]["error"]
            .as_str()
            .is_some_and(|error| !error.trim().is_empty()),
        "the parse_block entry must carry error text, got: {}",
        parse_errors[0]
    );
    assert_eq!(
        messages_with(&history, "user", "Create a card from Desktop (broken)").len(),
        1,
        "the malformed direct user message must be synced exactly once, got: {history}"
    );
    let titles = board_titles(&s).await;
    assert!(
        titles.is_empty(),
        "a malformed board-actions block with no recoverable action must create no cards, titles: {titles:?}"
    );

    // Reloading and ticking must not duplicate the message or the error.
    let history2 = get_messages(&s).await;
    tick_ok(&s).await;
    let history3 = get_messages(&s).await;
    for replay in [&history2, &history3] {
        assert_eq!(
            messages_with(replay, "coordinator", "Broken reply.").len(),
            1,
            "replay must not duplicate the malformed coordinator message, got: {replay}"
        );
        assert_eq!(
            action_entries(replay, "parse_block", "error").len(),
            1,
            "replay must not duplicate the parse_block error entry, got: {replay}"
        );
    }
    let titles_after = board_titles(&s).await;
    assert!(
        titles_after.is_empty(),
        "replay must still have created no cards, titles: {titles_after:?}"
    );
}

// ---------------------------------------------------------------------------
// 4. Board-chat turns keep working and are not duplicated by direct sync
// ---------------------------------------------------------------------------

#[tokio::test]
async fn board_chat_turn_not_duplicated_by_direct_sync() {
    let s = setup().await;
    queue_reply(
        &s.fake,
        &create_card_reply("Done via board chat.", "From Board Chat"),
    );

    let (status, _h, post_body) = post_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat", s.project_id),
        &json!({ "message": "Create a card via board chat" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "board-chat turn should succeed, got status {status} body: {post_body}"
    );
    let upstream_session_id = post_body["session_id"]
        .as_str()
        .unwrap_or_else(|| {
            panic!("board-chat response should name the upstream session, got: {post_body}")
        })
        .to_owned();

    let titles = board_titles(&s).await;
    assert_eq!(
        title_count(&titles, "From Board Chat"),
        1,
        "the board-chat turn must create its card exactly once, titles: {titles:?}"
    );

    // Reload + tick twice: the direct-sync path must not re-apply the
    // board-chat turn's upstream items (its recorded prompt user item
    // and its assistant reply) as a new direct exchange.
    let _ = get_messages(&s).await;
    tick_ok(&s).await;
    let _ = get_messages(&s).await;
    tick_ok(&s).await;
    let history = get_messages(&s).await;

    assert_eq!(
        title_count(&board_titles(&s).await, "From Board Chat"),
        1,
        "reload/tick after a board-chat turn must not duplicate its card"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Done via board chat.").len(),
        1,
        "reload/tick must not duplicate the board-chat coordinator message, got: {history}"
    );
    assert_eq!(
        messages_with(&history, "user", "Create a card via board chat").len(),
        1,
        "reload/tick must not duplicate the board-chat user message, got: {history}"
    );
    assert_eq!(
        action_entries(&history, "create_card", "ok").len(),
        1,
        "reload/tick must not duplicate the board-chat create_card action, got: {history}"
    );

    // A NEW direct exchange on the same upstream session (sent from
    // Desktop after the board-chat turn) must then apply exactly once,
    // without replaying/duplicating the earlier board-chat turn.
    append_transcript(
        &s.fake,
        &upstream_session_id,
        direct_exchange(
            "msg_u_desktop_after_chat",
            "msg_a_desktop_after_chat",
            "msg_idle_desktop_after_chat",
            1_700_000_900_000,
            "Create a card from Desktop after board chat",
            &create_card_reply(
                "Done from Desktop after chat.",
                "From Desktop After Board Chat",
            ),
        ),
    );
    let _ = get_messages(&s).await;
    tick_ok(&s).await;
    let history = get_messages(&s).await;

    let titles = board_titles(&s).await;
    assert_eq!(
        title_count(&titles, "From Board Chat"),
        1,
        "the later direct sync must not re-apply the board-chat turn, titles: {titles:?}"
    );
    assert_eq!(
        title_count(&titles, "From Desktop After Board Chat"),
        1,
        "the later direct exchange on the same session must apply exactly once, titles: {titles:?}"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Done via board chat.").len(),
        1,
        "the board-chat coordinator message must still appear exactly once, got: {history}"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Done from Desktop after chat.").len(),
        1,
        "the later direct reply must be stored exactly once, got: {history}"
    );
    assert_eq!(
        messages_with(&history, "user", "Create a card via board chat").len(),
        1,
        "the board-chat user message must still appear exactly once, got: {history}"
    );
    assert_eq!(
        messages_with(
            &history,
            "user",
            "Create a card from Desktop after board chat"
        )
        .len(),
        1,
        "the later direct user message must be stored exactly once, got: {history}"
    );
    assert_eq!(
        action_entries(&history, "create_card", "ok").len(),
        2,
        "exactly one create_card action per turn (board-chat + direct), got: {history}"
    );
}

// ---------------------------------------------------------------------------
// 5. Ticket-agent sessions are ignored; coordinator direct turns apply
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ticket_agent_session_board_actions_ignored_while_coordinator_direct_applied() {
    let s = setup().await;

    // A genuine coordinator session with a direct Desktop exchange.
    seed_coordinator_session(&s, "local_coord_ticket_guard", DESKTOP_SESSION).await;
    set_transcript(
        &s.fake,
        DESKTOP_SESSION,
        direct_exchange(
            "msg_u_coord_guard",
            "msg_a_coord_guard",
            "msg_idle_coord_guard",
            1_700_000_031_000,
            "Create a card from Desktop (coordinator)",
            &create_card_reply("Done from coordinator.", "From Desktop Coordinator"),
        ),
    );

    // A ticket-agent session (attached to a card, NOT present in
    // coordinator_chat_sessions) whose reply also carries board-actions.
    let ticket_card_id = create_card_ok(&s, "Ticket work card").await;
    seed_card_session(&s, &ticket_card_id, TICKET_SESSION).await;
    set_transcript(
        &s.fake,
        TICKET_SESSION,
        direct_exchange(
            "msg_u_ticket_guard",
            "msg_a_ticket_guard",
            "msg_idle_ticket_guard",
            1_700_000_041_000,
            "Create a card from the ticket session",
            &create_card_reply("Done from ticket.", "From Ticket Agent"),
        ),
    );

    // Drive both sync paths: tick, then a coordinator-chat reload.
    tick_ok(&s).await;
    let _ = get_messages(&s).await;
    tick_ok(&s).await;
    let history = get_messages(&s).await;

    let titles = board_titles(&s).await;
    assert_eq!(
        title_count(&titles, "From Ticket Agent"),
        0,
        "board-actions from a ticket-agent session must never be applied, titles: {titles:?}"
    );
    assert_eq!(
        title_count(&titles, "From Desktop Coordinator"),
        1,
        "the genuine coordinator direct exchange must apply exactly once, titles: {titles:?}"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Done from ticket.").len(),
        0,
        "the ticket-agent reply must not be synced into coordinator chat, got: {history}"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Done from coordinator.").len(),
        1,
        "the coordinator direct reply must be synced exactly once, got: {history}"
    );
    assert_eq!(
        action_entries(&history, "create_card", "ok").len(),
        1,
        "only the coordinator direct create_card action may be recorded, got: {history}"
    );
}

// ---------------------------------------------------------------------------
// 5. Re-prime prompts imported by direct sync stay clean in the board chat
// ---------------------------------------------------------------------------

/// Full coordinator priming context as the board sends it on a re-prime
/// after upstream compaction (instructions + board snapshot + context note).
const REPRIME_PROMPT_CONTEXT: &str = "You are the board coordinator. Help the user manage this board and respond naturally. To create/update/move/assign/comment/delete cards include exactly one fenced block in this exact shape:\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Fix login bug\",\"list_kind\":\"backlog\"}]}\n```\nEach action is a flat JSON object with an \"op\" field. Valid list_kind values backlog,ready,in_progress,review,done,blocked.\nProject: Alpha (/tmp/alpha)\nLists/cards:\n- [backlog] CARD-1 \"Surviving card\"\nBoard URL: http://127.0.0.1:8787/ — share this link with the user when they ask for a link to the board.\nContext note: this coordinator session was re-primed with the current board snapshot above because the upstream context was compacted/reset or its priming turn is no longer in the upstream transcript. Retained: the board still stores 2 earlier chat message(s) for this session, and the snapshot above is the current board state. Lost: earlier upstream-only context (including the original priming turn) may no longer be available to you upstream; do not rely on remembering details that are not in this prompt or the retained transcript.";

#[tokio::test]
async fn direct_reprime_prompt_is_stored_as_clean_user_text() {
    // Recurrence of OPENCO-143: the direct-sync path (reload/tick for a
    // session driven from Desktop/TUI, or a recovered turn) stores the raw
    // upstream user prompt. For a re-prime turn that raw text is the whole
    // coordinator instructions block, and the stored-message fallback then
    // renders it as a visible chat message. The stored body must be the
    // user's text; the upstream transcript stays the authoritative copy of
    // the full prompt.
    let s = setup().await;
    seed_coordinator_session(&s, "local-direct-reprime", DESKTOP_SESSION).await;
    let prompt = format!("{REPRIME_PROMPT_CONTEXT}\nUser message: second turn");
    set_transcript(
        &s.fake,
        DESKTOP_SESSION,
        vec![
            user_item("msg_u_direct_reprime", 1_700_000_500_000, &prompt),
            assistant_item(
                "msg_a_direct_reprime",
                1_700_000_501_000,
                1_700_000_501_500,
                "Direct reply.",
            ),
            idle_item("msg_idle_direct_reprime", 1_700_000_502_000),
        ],
    );

    let history = get_messages(&s).await;
    let leaked = messages_with(&history, "user", "You are the board coordinator");
    assert!(
        leaked.is_empty(),
        "the imported re-prime prompt must not be stored as a visible user message, got: {leaked:?}"
    );
    let stored_users = messages_with(&history, "user", "second turn");
    assert_eq!(
        stored_users.len(),
        1,
        "the user's own text is stored exactly once, got: {history}"
    );
    assert_eq!(
        stored_users[0]["body"].as_str().unwrap_or_default(),
        "second turn",
        "the stored body must be the user's text, not the full priming prompt, got: {history}"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Direct reply.").len(),
        1,
        "the direct reply is still synced, got: {history}"
    );

    // A reload must not re-import the same exchange or resurrect the prompt.
    let history2 = get_messages(&s).await;
    assert!(
        messages_with(&history2, "user", "You are the board coordinator").is_empty(),
        "reload must not re-import the priming prompt, got: {history2}"
    );
    assert_eq!(
        messages_with(&history2, "user", "second turn").len(),
        1,
        "reload must not duplicate the direct user message, got: {history2}"
    );
}
