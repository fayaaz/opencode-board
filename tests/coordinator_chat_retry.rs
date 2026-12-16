//! Automatic coordinator-chat retry on board-actions parse errors (ticket
//! "auto-retry coordinator chat on board-actions parse errors without
//! requiring a human follow-up", observed 2026-12-16).
//!
//! A finalized turn with a `parse_block` error entry used to need a second
//! human message ("that didn't work") before the coordinator re-emitted the
//! lost board actions. The contract these tests pin:
//!
//! - after a coordinator turn is finalized with a `parse_block` error, the
//!   board automatically POSTs a follow-up prompt to the SAME upstream
//!   OpenCode session, carrying the parse error plus the correction rules
//!   (flat `{"op":"..."}` actions, valid JSON, no literal triple backticks
//!   inside strings, re-emit only the failed operations);
//! - no second human message is needed, no duplicate user bubble is stored,
//!   the original failed reply stays visible, and a retry/system note is
//!   recorded in the transcript;
//! - corrected actions apply exactly once, the `parse_block` entry is not
//!   duplicated, and retries are bounded (small fixed cap) with a persistent
//!   note when exhausted;
//! - the same auto-retry happens from the blocking
//!   `POST /api/projects/{id}/coordinator-chat` path, the durable turn
//!   reconciler/direct-session sync path, and never double-triggers.
//!
//! The fake OpenCode server mirrors `tests/coordinator_direct_actions.rs`
//! (real v2 item shapes, newest-first transcript, active set, queued prompt
//! replies appended to the transcript) so both prompt-driven board-chat
//! turns and transcript-driven direct exchanges are covered by one harness.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const DIRECT_SESSION: &str = "ses_coordinator_direct_retry";

// ---------------------------------------------------------------------------
// Real v2 upstream item constructors (mirroring coordinator_direct_actions.rs)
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

/// A reply whose ```board-actions fence contains unrecoverable invalid JSON:
/// serde cannot salvage any operation, so this must produce a `parse_block`
/// error entry (and no applied action) and trigger the automatic retry.
/// This mirrors `malformed_actions_block` in tests/coordinator_chat.rs.
fn malformed_reply(lead: &str) -> String {
    format!("{lead}\n```board-actions\n{{not valid json - unrecoverable\n```")
}

/// A valid corrected reply re-emitting the single failed `create_card` op.
/// `list_kind` is explicit so a test can avoid creating a Ready card that the
/// coordinator tick would dispatch (an unrelated implementer prompt would
/// otherwise inflate the fake's global prompt counter).
fn corrected_reply(lead: &str, title: &str, list_kind: &str) -> String {
    format!(
        "{lead}\n```board-actions\n{{\"actions\":[{{\"op\":\"create_card\",\"title\":\"{title}\",\"list_kind\":\"{list_kind}\"}}]}}\n```"
    )
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (multi-session, mutable transcripts, real shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    /// Per-session transcripts in chronological (oldest-first) order;
    /// served newest-first like the real endpoint.
    transcripts: HashMap<String, Vec<Value>>,
    /// Queued assistant replies for prompt-driven turns, popped on prompt.
    replies: VecDeque<String>,
    active: HashSet<String>,
    session_counter: usize,
    prompt_counter: usize,
    /// Every prompt's text, in order (index 0 = human turn, rest = retries).
    prompt_texts: Vec<String>,
    /// The upstream session each prompt went to, in order.
    prompt_session_ids: Vec<String>,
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
    Ok(Json(json!({})))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let text = serde_json::from_str::<Value>(&body_text(&body))
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake state lock");
    st.prompt_texts.push(text.clone());
    st.prompt_session_ids.push(id.clone());
    st.prompt_counter += 1;
    let n = st.prompt_counter;
    let base = 1_700_000_100_000_i64 + (n as i64) * 10_000;
    let user_id = format!("msg_u_prompt{n}");
    let reply = st.replies.pop_front();
    let transcript = st.transcripts.entry(id.clone()).or_default();
    // Echo the sent prompt as a real-shaped user item, like upstream does.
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
    Ok(Json(json!({ "data": { "id": user_id } })))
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

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        transcripts: HashMap::new(),
        replies: VecDeque::new(),
        active: HashSet::new(),
        session_counter: 0,
        prompt_counter: 0,
        prompt_texts: Vec::new(),
        prompt_session_ids: Vec::new(),
    }));
    let app = Router::new()
        .route(
            "/api/session",
            post(fake_create_session).get(fake_session_list),
        )
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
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

fn set_transcript(fake: &Arc<Mutex<FakeState>>, session_id: &str, items: Vec<Value>) {
    let mut st = fake.lock().expect("fake state lock");
    st.transcripts.insert(session_id.to_owned(), items);
    st.active.remove(session_id);
}

fn queue_reply(fake: &Arc<Mutex<FakeState>>, reply: &str) {
    fake.lock()
        .expect("fake state lock")
        .replies
        .push_back(reply.to_owned());
}

fn prompt_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").prompt_counter
}

fn prompt_texts(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").prompt_texts.clone()
}

fn prompt_session_ids(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock()
        .expect("fake state lock")
        .prompt_session_ids
        .clone()
}

fn session_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake.lock().expect("fake state lock").session_counter
}

// ---------------------------------------------------------------------------
// Board harness (Config::for_test + build_app + oneshot)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-retry-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-retry-root-{}",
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
    let (status, headers, bytes) = send(app, builder.body(body).expect("request builds")).await;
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
    project_id: String,
    db_url: String,
    fake: Arc<Mutex<FakeState>>,
    _root: PathBuf,
    dir: PathBuf,
}

async fn setup() -> Setup {
    setup_with_timeout(3).await
}

/// Same harness as `setup()` but with an explicit idle capture timeout. Tests
/// that deliberately leave an upstream turn in flight (the race case) need a
/// comfortable window so the scenario is deterministic rather than timed.
async fn setup_with_timeout(chat_reply_timeout_secs: u64) -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;
    let db_url = temp_database_url();

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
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
        db_url,
        fake,
        _root: root,
        dir,
    }
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

async fn db_pool(s: &Setup) -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&s.db_url)
        .await
        .expect("test should connect to the board database")
}

/// Seed an active local coordinator chat session pointing at a known
/// upstream session (the direct Desktop/TUI path: no board-chat turn row).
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
    assert_eq!(status, StatusCode::OK, "get board should succeed: {board}");
    let mut titles = Vec::new();
    for list in board["lists"].as_array().expect("board.lists") {
        for card in list["cards"].as_array().expect("list.cards") {
            titles.push(
                card["title"]
                    .as_str()
                    .expect("card title")
                    .to_owned(),
            );
        }
    }
    titles
}

fn chat_messages(history: &Value) -> &Vec<Value> {
    history["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("chat messages should be an array, got: {history}"))
}

fn action_entries<'a>(history: &'a Value, op: &str, status: &str) -> Vec<&'a Value> {
    chat_messages(history)
        .iter()
        .flat_map(|m| m["actions"].as_array().into_iter().flatten())
        .filter(|a| a["op"].as_str() == Some(op) && a["status"].as_str() == Some(status))
        .collect()
}

/// Whether an in-flight automatic retry turn has settled (finalized its own
/// reply, or failed). Used by the race test to give a polling retry chain a
/// deterministic chance to interfere with a newer human turn before checking
/// that it did not steal that turn's reply.
async fn retry_turn_settled(pool: &sqlx::SqlitePool) -> bool {
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT status, reply_text FROM coordinator_turns \
         WHERE id LIKE 'coordinator-auto-retry:%'",
    )
    .fetch_all(pool)
    .await
    .expect("coordinator_turns should be queryable");
    rows.iter()
        .any(|(status, reply)| status != "pending" || !reply.trim().is_empty())
}

async fn retry_turn_create_card_actions(s: &Setup) -> i64 {
    let pool = db_pool(s).await;
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM coordinator_turn_actions \
         WHERE turn_id LIKE 'coordinator-auto-retry:%' AND op = 'create_card'",
    )
    .fetch_one(&pool)
    .await
    .expect("coordinator_turn_actions should be queryable");
    pool.close().await;
    count
}

/// Stored coordinator messages whose prose contains `part`, with the turn row
/// that owns each message. `(body, turn_id)` pairs make attribution checkable:
/// a reply to a second human turn must be stored under that human turn, not
/// duplicated under a concurrent automatic retry turn.
async fn coordinator_messages_with(s: &Setup, part: &str) -> Vec<(String, Option<String>)> {
    let pool = db_pool(s).await;
    let rows = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT body, turn_id FROM chat_messages \
         WHERE role = 'coordinator' AND body LIKE ? ORDER BY created_at, id",
    )
    .bind(format!("%{part}%"))
    .fetch_all(&pool)
    .await
    .expect("chat_messages should be queryable");
    pool.close().await;
    rows
}

fn messages_with<'a>(history: &'a Value, role: &str, body_part: &str) -> Vec<&'a Value> {
    chat_messages(history)
        .iter()
        .filter(|m| {
            m["role"].as_str() == Some(role)
                && m["body"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(body_part)
        })
        .collect()
}

/// The retry indicator is deliberately pinned to two realistic forms so the
/// implementation may use either:
///   (a) a `role:"system"` chat message whose body explains the auto-retry
///       (what the board records today: retry and exhaustion notes), or
///   (b) an action entry on a stored message whose `op` names the retry
///       (e.g. `auto_retry` / `board_actions_retry`).
fn retry_indicators(history: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for message in chat_messages(history) {
        let role = message["role"].as_str().unwrap_or_default();
        let body = message["body"].as_str().unwrap_or_default();
        let lowered = body.to_lowercase();
        if role == "system"
            && (lowered.contains("retry") || lowered.contains("re-emit") || lowered.contains("retries"))
        {
            out.push(format!("system note: {body}"));
        }
        if let Some(actions) = message["actions"].as_array() {
            for action in actions {
                let op = action["op"].as_str().unwrap_or_default();
                if op.to_lowercase().contains("retry") {
                    out.push(format!("{op} action on a {role} message"));
                }
            }
        }
    }
    out
}

/// Wait until at least `expected` prompts have been POSTed upstream (the
/// retry may be driven synchronously by the POST handler or asynchronously
/// by the reconciler — polling makes the contract agnostic to that choice).
async fn wait_for_prompts(s: &Setup, expected: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if prompt_count(&s.fake) >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: expected at least {expected} upstream prompt(s), got {}",
            prompt_count(&s.fake)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait until `predicate` matches the chat transcript.
async fn wait_for_messages(
    s: &Setup,
    predicate: impl Fn(&Value) -> bool,
    what: &str,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let history = get_messages(s).await;
        if predicate(&history) {
            return history;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}, last transcript: {history}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn assert_correction_prompt(text: &str, context: &str) {
    let lower = text.to_lowercase();
    assert!(
        lower.contains("parse") || lower.contains("did not apply") || lower.contains("invalid"),
        "{context}: follow-up prompt must carry the parse-error context, got: {text}"
    );
    assert!(
        lower.contains("re-emit") || lower.contains("reemit"),
        "{context}: follow-up prompt must ask the coordinator to re-emit the failed operation(s), got: {text}"
    );
    assert!(
        lower.contains("valid json"),
        "{context}: follow-up prompt must ask for valid JSON, got: {text}"
    );
    assert!(
        lower.contains("triple backtick"),
        "{context}: follow-up prompt must warn about literal triple backticks inside strings, got: {text}"
    );
    assert!(
        text.contains("\"op\""),
        "{context}: follow-up prompt must describe flat {{\"op\":\"...\"}} actions, got: {text}"
    );
}

// ---------------------------------------------------------------------------
// 1. Blocking POST /api/coordinator/chat auto-retries a malformed block.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn blocking_chat_auto_retries_parse_error_and_applies_correction_once() {
    let s = setup().await;
    queue_reply(&s.fake, &malformed_reply("First attempt: please create a card."));
    queue_reply(
        &s.fake,
        &corrected_reply("Corrected attempt.", "Retry-corrected card", "ready"),
    );

    let (status, body) = post_chat(&s, "Create a card called Retry-corrected card").await;
    assert!(
        status == StatusCode::OK || status == StatusCode::ACCEPTED,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // First, the automatic follow-up prompt itself must be sent to upstream
    // with no second human message.
    wait_for_prompts(&s, 2, "the blocking chat's automatic retry prompt").await;

    // The corrected create_card action must land without a second human
    // message; poll because the retry may be finalized asynchronously.
    let history = wait_for_messages(
        &s,
        |h| !action_entries(h, "create_card", "ok").is_empty(),
        "the automatic retry's corrected create_card action",
    )
    .await;

    // Exactly one follow-up prompt went to the SAME upstream session, no new
    // session was created, and no second human message was sent.
    let prompts = prompt_texts(&s.fake);
    let sessions = prompt_session_ids(&s.fake);
    assert_eq!(
        prompts.len(),
        2,
        "one human prompt plus exactly one automatic retry prompt expected, got: {prompts:?}"
    );
    assert_eq!(
        session_create_count(&s.fake),
        1,
        "the retry must reuse the session, not create a new one"
    );
    assert!(
        sessions.iter().all(|id| id == "chat_ses_1"),
        "both prompts must go to the same upstream session chat_ses_1, got: {sessions:?}"
    );

    // The follow-up prompt carries the precise parse error + correction rules.
    assert_correction_prompt(&prompts[1], "blocking auto-retry");

    // The corrected action applied exactly once and no card was duplicated.
    let ok_creates = action_entries(&history, "create_card", "ok");
    assert_eq!(
        ok_creates.len(),
        1,
        "the corrected create_card must be applied exactly once, got: {ok_creates:?} transcript: {history}"
    );
    let titles = board_titles(&s).await;
    assert_eq!(
        titles
            .iter()
            .filter(|t| t.as_str() == "Retry-corrected card")
            .count(),
        1,
        "exactly one card must be created by the retry, board: {titles:?}"
    );

    // The original failed reply is still visible, and the parse_block error
    // was recorded once (never duplicated by the synthetic retry).
    let failed = messages_with(&history, "coordinator", "First attempt");
    assert_eq!(
        failed.len(),
        1,
        "the original failed coordinator reply must remain visible exactly once, transcript: {history}"
    );
    let parse_errors = action_entries(&history, "parse_block", "error");
    assert_eq!(
        parse_errors.len(),
        1,
        "exactly one parse_block error entry expected (the original failure), got: {parse_errors:?}"
    );

    // A retry indicator is recorded in the transcript and no duplicate user
    // bubble was created for the synthetic retry.
    assert!(
        !retry_indicators(&history).is_empty(),
        "an automatic retry / system note must be recorded in the transcript, got: {history}"
    );
    let user_bubbles = chat_messages(&history)
        .iter()
        .filter(|m| m["role"].as_str() == Some("user"))
        .count();
    assert_eq!(
        user_bubbles,
        1,
        "the synthetic retry must not create a duplicate user bubble, transcript: {history}"
    );
    let _ = &s.dir;
}

// ---------------------------------------------------------------------------
// 2. Repeated parse failures are bounded and leave a persistent note.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn repeated_parse_failures_stop_at_cap_with_visible_error() {
    let s = setup().await;
    // Every reply is malformed: the board must stop at the EXACT configured
    // cap (COORDINATOR_AUTO_RETRY_CAP = 2 follow-ups, so 3 prompts in total)
    // instead of retrying forever.
    for _ in 0..8 {
        queue_reply(&s.fake, &malformed_reply("Still broken."));
    }

    let (status, body) = post_chat(&s, "Keep trying").await;
    assert!(
        status == StatusCode::OK || status == StatusCode::ACCEPTED,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // Poll for the persistent exhaustion note instead of a fixed sleep: the
    // note is written only after the last allowed retry was finalized, so
    // seeing it proves the chain has finished.
    const EXPECTED_PROMPTS: usize = 3; // one human + exactly two follow-ups
    let history = wait_for_messages(
        &s,
        |h| {
            chat_messages(h).iter().any(|m| {
                m["role"].as_str() == Some("system")
                    && m["body"]
                        .as_str()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .contains("exhausted")
            })
        },
        "the persistent automatic-retry exhaustion note",
    )
    .await;
    assert_eq!(
        prompt_count(&s.fake),
        EXPECTED_PROMPTS,
        "the retry cap must be exactly 2 follow-ups (3 prompts total), got {} prompts: {:?}",
        prompt_count(&s.fake),
        prompt_texts(&s.fake)
    );

    // It really stopped: a coordinator tick and a transcript reload must not
    // revive the chain or send another follow-up.
    tick_ok(&s).await;
    let history_again = get_messages(&s).await;
    assert_eq!(
        prompt_count(&s.fake),
        EXPECTED_PROMPTS,
        "no further retries should be sent after the cap (tick/reload), got: {:?}",
        prompt_texts(&s.fake)
    );

    let notes = retry_indicators(&history);
    assert!(
        !notes.is_empty(),
        "an exhausted retry cap must leave a visible persistent note, transcript: {history}"
    );
    assert_eq!(
        retry_indicators(&history_again).len(),
        notes.len(),
        "the persistent retry note must not duplicate on reload, transcript: {history_again}"
    );

    // No actions/cards were ever created, and no message duplicates its own
    // parse_block error entry.
    assert!(
        action_entries(&history, "create_card", "ok").is_empty(),
        "a permanently malformed block must create no cards, transcript: {history}"
    );
    assert!(
        board_titles(&s).await.is_empty(),
        "no cards should be created by repeated malformed replies"
    );
    for message in chat_messages(&history) {
        let parse_count = message["actions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["op"].as_str() == Some("parse_block"))
            .count();
        assert!(
            parse_count <= 1,
            "a single message must not duplicate its parse_block error entry, got: {message}"
        );
    }
    let sessions = prompt_session_ids(&s.fake);
    assert!(
        sessions.iter().all(|id| id == "chat_ses_1"),
        "every retry must stay on the same upstream session, got: {sessions:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. Direct-session sync / background reconciler also auto-retries once.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn direct_sync_auto_retries_parse_error_once_without_duplicating_actions() {
    let s = setup().await;
    seed_coordinator_session(&s, "local_coord_retry", DIRECT_SESSION).await;
    set_transcript(
        &s.fake,
        DIRECT_SESSION,
        direct_exchange(
            "msg_u_desktop_broken",
            "msg_a_desktop_broken",
            "msg_idle_desktop_broken",
            1_700_000_021_000,
            "Desktop: create a card called Direct-corrected card",
            &malformed_reply("Desktop attempt: please create a card."),
        ),
    );
    // Backlog, not Ready: the later `tick_ok` idempotency check must not
    // dispatch this card to an implementer session (that would POST an
    // unrelated prompt and inflate the fake's global prompt counter).
    queue_reply(
        &s.fake,
        &corrected_reply("Desktop corrected.", "Direct-corrected card", "backlog"),
    );

    // The first sync finalizes the malformed reply; the automatic retry
    // prompt must be sent to the same session with correction context.
    let _ = get_messages(&s).await;
    wait_for_prompts(&s, 1, "the direct-sync path's automatic retry prompt").await;

    let history = wait_for_messages(
        &s,
        |h| !action_entries(h, "create_card", "ok").is_empty(),
        "the direct-sync auto-retry's corrected create_card action",
    )
    .await;

    let prompts = prompt_texts(&s.fake);
    let sessions = prompt_session_ids(&s.fake);
    assert_eq!(
        prompts.len(),
        1,
        "the direct-sync path must send exactly one automatic follow-up prompt, got: {prompts:?}"
    );
    assert!(
        sessions.iter().all(|id| id == DIRECT_SESSION),
        "the retry must go to the direct coordinator's own session, got: {sessions:?}"
    );
    assert_correction_prompt(&prompts[0], "direct-sync auto-retry");

    let ok_creates = action_entries(&history, "create_card", "ok");
    assert_eq!(
        ok_creates.len(),
        1,
        "the direct-sync retry must apply the corrected action exactly once, got: {ok_creates:?} transcript: {history}"
    );
    assert_eq!(
        board_titles(&s)
            .await
            .iter()
            .filter(|t| t.as_str() == "Direct-corrected card")
            .count(),
        1,
        "exactly one card must be created by the direct-sync retry"
    );
    assert_eq!(
        messages_with(&history, "coordinator", "Desktop attempt").len(),
        1,
        "the original failed direct reply must remain visible exactly once, transcript: {history}"
    );
    assert!(
        !retry_indicators(&history).is_empty(),
        "the direct-sync auto-retry must leave a retry indicator, transcript: {history}"
    );

    // Re-syncing and ticking must not double-trigger the retry or re-apply.
    let _ = get_messages(&s).await;
    tick_ok(&s).await;
    let history_after = get_messages(&s).await;
    assert_eq!(
        prompt_count(&s.fake),
        1,
        "re-sync/reconcile must not send another retry prompt"
    );
    assert_eq!(
        action_entries(&history_after, "create_card", "ok").len(),
        1,
        "re-sync/reconcile must not duplicate the corrected action, transcript: {history_after}"
    );
    let user_bubbles = chat_messages(&history_after)
        .iter()
        .filter(|m| m["role"].as_str() == Some("user"))
        .count();
    assert_eq!(
        user_bubbles,
        1,
        "the synthetic retry must not create a duplicate user bubble, transcript: {history_after}"
    );
}

// ---------------------------------------------------------------------------
// 4. A retry reply that re-emits an ALREADY-APPLIED action must not duplicate
//    it (dedup across the failed reply's salvaged actions and the retry).
// ---------------------------------------------------------------------------

/// The first reply is truncated INSIDE a JSON string, so suffix-repair refuses
/// to invent data and `salvage_actions` recovers the first complete action
/// (First card) while recording a `parse_block` for the missing rest. The
/// automatic follow-up re-emits BOTH actions as valid JSON. The board must
/// apply "First card" once (the salvaged application wins) and "Second card"
/// once — never re-apply the already-salvaged "First card".
#[tokio::test]
async fn retry_dedupes_actions_already_applied_in_failed_reply() {
    let s = setup().await;
    let truncated = "Creating two cards.\n```board-actions\n\
         {\"actions\":[{\"op\":\"create_card\",\"title\":\"First card\",\"list_kind\":\"backlog\"},\
         {\"op\":\"create_card\",\"title\":\"Second card\",\"list_kind\":\"backlog\",\
         \"description\":\"cut off mid-string\n```";
    queue_reply(&s.fake, truncated);
    let reemit_both = "Corrected: re-emitting both cards.\n```board-actions\n\
         {\"actions\":[{\"op\":\"create_card\",\"title\":\"First card\",\"list_kind\":\"backlog\"},\
         {\"op\":\"create_card\",\"title\":\"Second card\",\"list_kind\":\"backlog\"}]}\n```";
    queue_reply(&s.fake, reemit_both);

    let (status, body) = post_chat(&s, "Create both cards").await;
    assert!(
        status == StatusCode::OK || status == StatusCode::ACCEPTED,
        "coordinator-chat should succeed, got status {status} body: {body}"
    );

    // The salvaged first action must be applied by the original turn, and the
    // automatic retry must apply the missing second one.
    let history = wait_for_messages(
        &s,
        |h| {
            action_entries(h, "create_card", "ok")
                .iter()
                .any(|a| a["title"].as_str() == Some("Second card"))
        },
        "the retry's corrected Second card action",
    )
    .await;

    wait_for_prompts(&s, 2, "the automatic retry prompt after a salvaged action").await;
    let prompts = prompt_texts(&s.fake);
    assert_eq!(
        prompts.len(),
        2,
        "one human prompt plus exactly one automatic retry prompt expected, got: {prompts:?}"
    );
    assert_correction_prompt(&prompts[1], "dedup auto-retry");

    // The failed reply recorded exactly one parse_block; the corrected reply
    // was valid so it must not add a second one.
    assert_eq!(
        action_entries(&history, "parse_block", "error").len(),
        1,
        "only the original truncated block should record a parse_block error: {history}"
    );

    let titles = board_titles(&s).await;
    assert_eq!(
        titles.iter().filter(|t| t.as_str() == "First card").count(),
        1,
        "the already-applied First card must not be duplicated by the retry, board: {titles:?}"
    );
    assert_eq!(
        titles
            .iter()
            .filter(|t| t.as_str() == "Second card")
            .count(),
        1,
        "the missing Second card must be created exactly once, board: {titles:?}"
    );

    let ok_creates = action_entries(&history, "create_card", "ok");
    assert_eq!(
        ok_creates
            .iter()
            .filter(|a| a["title"].as_str() == Some("First card"))
            .count(),
        1,
        "the First card create action must be applied once (no duplicate from retry): {ok_creates:?}"
    );
    assert_eq!(
        ok_creates
            .iter()
            .filter(|a| a["title"].as_str() == Some("Second card"))
            .count(),
        1,
        "the Second card create action must be applied once: {ok_creates:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. A newer human turn must not be stolen by an in-flight auto-retry.
// ---------------------------------------------------------------------------

/// Reproduces the full-suite regression in
/// `tests/chat_actions_tolerance.rs::truncated_block_surfaces_actionable_parse_error_and_next_turn_note`:
/// the first reply is malformed and its follow-up prompt is sent with NO reply
/// queued, leaving the retry turn polling. A second human message is then
/// posted with a queued corrected reply. That reply belongs to the human turn:
/// the retry must not consume it, finalize it, or apply its actions.
#[tokio::test]
async fn human_turn_is_not_stolen_by_inflight_auto_retry() {
    let s = setup_with_timeout(10).await;
    queue_reply(&s.fake, &malformed_reply("First attempt is malformed."));
    // Deliberately NO retry reply queued: the retry prompt goes upstream and
    // the chain polls, while the second human turn's reply is queued below.

    let (status, body) = post_chat(&s, "Create a card called First attempt").await;
    assert!(
        status == StatusCode::OK || status == StatusCode::ACCEPTED,
        "first coordinator-chat should succeed, got status {status} body: {body}"
    );

    // Human prompt (1) + automatic retry prompt (2), no reply for the retry.
    wait_for_prompts(&s, 2, "the in-flight retry prompt").await;
    assert_eq!(
        prompt_count(&s.fake),
        2,
        "the retry prompt must be outstanding before the second human turn is posted"
    );
    assert_correction_prompt(&prompt_texts(&s.fake)[1], "in-flight retry");

    queue_reply(
        &s.fake,
        "HUMAN_RACE_REPLY - re-emit the follow-up card.\n```board-actions\n\
         {\"actions\":[{\"op\":\"create_card\",\"title\":\"Race-human card\",\"list_kind\":\"backlog\"}]}\n```",
    );
    let (status, body) = post_chat(&s, "Please create the follow-up card").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the second human turn must capture its own queued reply (not 202 pending), got status {status} body: {body}"
    );
    let reply = body["reply"].as_str().unwrap_or_default();
    assert!(
        reply.contains("HUMAN_RACE_REPLY"),
        "the second human turn must return its own queued reply text, got: {body}"
    );

    // Give the already-in-flight retry chain several poll intervals to act
    // on the new transcript. On a broken implementation it finalizes the
    // human reply here; on a correctly serialized/cancelled implementation
    // the retry stays untouched and the bounded wait simply elapses.
    let pool = db_pool(&s).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !retry_turn_settled(&pool).await && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    pool.close().await;

    let history = wait_for_messages(
        &s,
        |h| {
            action_entries(h, "create_card", "ok")
                .iter()
                .any(|a| a["title"].as_str() == Some("Race-human card"))
        },
        "the human turn's followed-up card action",
    )
    .await;

    // The human reply's action is applied exactly once and the card exists
    // exactly once — never duplicated by a competing retry finalize.
    let ok_creates = action_entries(&history, "create_card", "ok");
    assert_eq!(
        ok_creates.len(),
        1,
        "the human turn's create_card must be applied once, not stolen/duplicated by the retry: {ok_creates:?} transcript: {history}"
    );
    assert_eq!(
        ok_creates[0]["title"].as_str(),
        Some("Race-human card"),
        "the applied action must be the human turn's action: {ok_creates:?}"
    );
    let titles = board_titles(&s).await;
    assert_eq!(
        titles
            .iter()
            .filter(|t| t.as_str() == "Race-human card")
            .count(),
        1,
        "exactly one card must be created by the human turn, board: {titles:?}"
    );

    // The retry turn did not apply the human reply's action.
    assert_eq!(
        retry_turn_create_card_actions(&s).await,
        0,
        "the in-flight retry must not apply actions from a newer human turn's reply"
    );

    // The reply is stored under the human turn, exactly once (not copied onto
    // the retry turn's coordinator message).
    let stored = coordinator_messages_with(&s, "HUMAN_RACE_REPLY").await;
    assert_eq!(
        stored.len(),
        1,
        "the human reply must be stored once, got: {stored:?}"
    );
    assert!(
        stored[0]
            .1
            .as_deref()
            .map(|id| !id.starts_with("coordinator-auto-retry:"))
            .unwrap_or(true),
        "the human reply must be attributed to the human turn, not an auto-retry turn: {stored:?}"
    );

    assert!(
        prompt_session_ids(&s.fake)
            .iter()
            .all(|id| id == "chat_ses_1"),
        "every prompt must stay on the single upstream session"
    );
}

// ---------------------------------------------------------------------------
// 6. The durable-turn reconciler (POST /api/coordinator/tick) path retries.
// ---------------------------------------------------------------------------

/// Seed a durable pending turn whose upstream transcript already contains a
/// terminal malformed reply beyond its baseline, and let the reconciler tick
/// (not a blocking chat POST) finalize it. The wrapper must spawn the same
/// bounded auto-retry exactly once; a second tick must not re-trigger it.
#[tokio::test]
async fn reconciler_tick_auto_retries_parse_error_once() {
    let s = setup().await;
    const LOCAL: &str = "local_coord_tick_retry";
    const UPSTREAM: &str = "ses_coordinator_tick_retry";
    seed_coordinator_session(&s, LOCAL, UPSTREAM).await;
    // Assistant-only transcript (no user exchange) so the direct-exchange
    // sync path has nothing to consume — this test is specifically about the
    // durable-turn reconciler's finalize path.
    set_transcript(
        &s.fake,
        UPSTREAM,
        vec![
            assistant_item(
                "msg_a_tick_broken",
                1_700_000_031_000,
                1_700_000_031_500,
                &malformed_reply("Reconciled attempt: create a card."),
            ),
            idle_item("msg_idle_tick_broken", 1_700_000_032_000),
        ],
    );
    queue_reply(
        &s.fake,
        &corrected_reply("Tick corrected.", "Tick-corrected card", "backlog"),
    );

    let now = "2026-01-01T00:00:00+00:00";
    let pool = db_pool(&s).await;
    sqlx::query(
        "INSERT INTO coordinator_turns \
         (id, project_id, coordinator_session_id, upstream_session_id, baseline_json, \
          status, reply_text, actions_json, error, attempts, unchanged_polls, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'pending', '', '[]', NULL, 0, 0, ?, ?)",
    )
    .bind("durable-turn-tick-retry")
    .bind(&s.project_id)
    .bind(LOCAL)
    .bind(UPSTREAM)
    // Empty baseline: every assistant item in the transcript is new to this turn.
    .bind(
        serde_json::to_string(&json!({
            "ids": [],
            "newest_created": Value::Null,
            "assistant_texts": 0,
            "idle_items": 0,
        }))
        .expect("baseline should serialize"),
    )
    .bind(now)
    .bind(now)
    .execute(&pool)
    .await
    .expect("test should seed a pending durable turn");
    pool.close().await;

    // ONLY the tick/reconciler can finalize this turn (no blocking chat POST).
    tick_ok(&s).await;
    wait_for_prompts(&s, 1, "the reconciler path's automatic retry prompt").await;
    let history = wait_for_messages(
        &s,
        |h| !action_entries(h, "create_card", "ok").is_empty(),
        "the reconciler auto-retry's corrected create_card action",
    )
    .await;

    let prompts = prompt_texts(&s.fake);
    let sessions = prompt_session_ids(&s.fake);
    assert_eq!(
        prompts.len(),
        1,
        "the reconciler must send exactly one automatic retry prompt, got: {prompts:?}"
    );
    assert!(
        sessions.iter().all(|id| id == UPSTREAM),
        "the retry must go to the reconciled turn's upstream session, got: {sessions:?}"
    );
    assert_correction_prompt(&prompts[0], "reconciler-tick auto-retry");

    assert_eq!(
        action_entries(&history, "create_card", "ok").len(),
        1,
        "the reconciler retry must apply the corrected action exactly once: {history}"
    );
    assert_eq!(
        board_titles(&s)
            .await
            .iter()
            .filter(|t| t.as_str() == "Tick-corrected card")
            .count(),
        1,
        "exactly one card must be created by the reconciler retry"
    );
    assert_eq!(
        action_entries(&history, "parse_block", "error").len(),
        1,
        "only the original malformed reply should record a parse_block error: {history}"
    );
    assert!(
        !retry_indicators(&history).is_empty(),
        "the reconciler auto-retry must leave a retry indicator: {history}"
    );

    // A second tick and a reload must not re-finalize or duplicate anything.
    tick_ok(&s).await;
    let history_after = get_messages(&s).await;
    assert_eq!(
        prompt_count(&s.fake),
        1,
        "a second reconciler tick must not send another retry prompt"
    );
    assert_eq!(
        action_entries(&history_after, "create_card", "ok").len(),
        1,
        "a second tick must not duplicate the corrected action: {history_after}"
    );
}
