//! Phase 1 durability tests for coordinator-chat turns (ticket:
//! "Coordinator turns are not durable - polling capture times out, drops
//! late replies/actions, never reconciles").
//!
//! Contract under test (the agreed Phase 1 design):
//! - every send persists a pending `coordinator_turns` row (project,
//!   coordinator session, upstream session, serialized baseline) BEFORE
//!   the upstream prompt POST;
//! - a capture timeout with no assistant text is not a 504 dead end: the
//!   endpoint returns 202 `{status:"pending", turn_id, ...}` and the turn
//!   stays visible on reload via `GET .../coordinator-chat/messages`
//!   (`turns`);
//! - the coordinator tick reconciles a finished upstream turn exactly
//!   once: one stored coordinator message, one application of each
//!   board-action, even when the tick runs twice.
//!
//! The fake OpenCode uses real v2 shapes (newest-first items with
//! `time.created`) and its prompt handler can read the board's SQLite
//! database to prove the turn row exists before the prompt is sent.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{Duration, Utc};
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

// ---------------------------------------------------------------------------
// Board-database observation from the fake prompt handler
// ---------------------------------------------------------------------------

/// What the fake upstream saw in the board's SQLite database at the moment
/// the prompt POST arrived: the pending-turn count plus the row's ids and
/// baseline. `None`/error fields mean the query failed (e.g. the table does
/// not exist yet), which is exactly the RED-phase shape.
#[derive(Clone, Debug)]
struct TurnObservation {
    pending_count: Option<i64>,
    error: Option<String>,
    project_id: Option<String>,
    coordinator_session_id: Option<String>,
    upstream_session_id: Option<String>,
    baseline_json: Option<String>,
}

impl TurnObservation {
    fn failed(error: String) -> Self {
        Self {
            pending_count: None,
            error: Some(error),
            project_id: None,
            coordinator_session_id: None,
            upstream_session_id: None,
            baseline_json: None,
        }
    }
}

async fn observe_pending_turn(db_url: &str) -> TurnObservation {
    let pool = match sqlx::SqlitePool::connect(db_url).await {
        Ok(pool) => pool,
        Err(err) => {
            return TurnObservation::failed(format!("connect to board db failed: {err}"))
        }
    };
    let count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM coordinator_turns WHERE status IN ('pending','partial')",
    )
    .fetch_one(&pool)
    .await;
    let observation = match count {
        Ok(count) => {
            let row = sqlx::query_as::<_, (String, String, String, String)>(
                "SELECT project_id, coordinator_session_id, upstream_session_id, baseline_json \
                 FROM coordinator_turns WHERE status IN ('pending','partial') \
                 ORDER BY created_at ASC LIMIT 1",
            )
            .fetch_optional(&pool)
            .await;
            match row {
                Ok(Some((
                    project_id,
                    coordinator_session_id,
                    upstream_session_id,
                    baseline_json,
                ))) => TurnObservation {
                    pending_count: Some(count),
                    error: None,
                    project_id: Some(project_id),
                    coordinator_session_id: Some(coordinator_session_id),
                    upstream_session_id: Some(upstream_session_id),
                    baseline_json: Some(baseline_json),
                },
                Ok(None) => TurnObservation {
                    pending_count: Some(count),
                    error: Some("count > 0 but no turn row was fetched".to_owned()),
                    project_id: None,
                    coordinator_session_id: None,
                    upstream_session_id: None,
                    baseline_json: None,
                },
                Err(err) => TurnObservation {
                    pending_count: Some(count),
                    error: Some(format!("turn row query failed: {err}")),
                    project_id: None,
                    coordinator_session_id: None,
                    upstream_session_id: None,
                    baseline_json: None,
                },
            }
        }
        Err(err) => TurnObservation::failed(format!("turn count query failed: {err}")),
    };
    pool.close().await;
    observation
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (real v2 shapes)
// ---------------------------------------------------------------------------

struct FakeState {
    db_url: String,
    /// Query the board DB from the prompt handler (test 1 only).
    observe_turns: bool,
    pending_observation: Option<TurnObservation>,
    prompted: bool,
    /// When true the transcript serves a terminal assistant step (plus an
    /// idle marker) carrying `reply_text`.
    reply_ready: bool,
    reply_text: String,
    /// In-flight assistant text served while `reply_ready` is false: the
    /// upstream turn is still running and only a partial reply is available.
    partial_text: String,
    active: HashSet<String>,
    session_counter: usize,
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
    _body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (db_url, observe) = {
        let st = state.lock().expect("fake state lock");
        (st.db_url.clone(), st.observe_turns)
    };
    // Query BEFORE recording the prompt: this is the state the board left
    // behind at the moment it sent the upstream prompt.
    let observation = if observe {
        Some(observe_pending_turn(&db_url).await)
    } else {
        None
    };
    let mut st = state.lock().expect("fake state lock");
    st.prompted = true;
    if let Some(observation) = observation {
        st.pending_observation = Some(observation);
    }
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
    let st = state.lock().expect("fake state lock");
    if !st.prompted {
        return Ok(Json(json!({ "data": [] })));
    }
    // Newest-first, like the real endpoint.
    let mut data: Vec<Value> = Vec::new();
    if st.reply_ready {
        data.push(json!({
            "id": "msg_idle1",
            "type": "idle",
            "outcome": "succeeded",
            "time": { "created": 1_700_000_003_000_i64 },
        }));
        data.push(assistant_item(
            "msg_a2",
            1_700_000_002_000,
            Some(1_700_000_002_500),
            Some("stop"),
            json!([{ "type": "text", "text": st.reply_text }]),
        ));
    } else if !st.partial_text.is_empty() {
        // The upstream turn is still in flight: only partial text is
        // available (exercises partial capture and durable progress).
        data.push(assistant_item(
            "msg_p1",
            1_700_000_002_000,
            None,
            Some("tool-calls"),
            json!([{ "type": "text", "text": st.partial_text }]),
        ));
    }
    data.push(json!({
        "id": "msg_u1",
        "type": "user",
        "time": { "created": 1_700_000_001_000_i64 },
        "text": "coordinator user turn",
    }));
    Ok(Json(json!({ "data": data })))
}

async fn spawn_fake_opencode(
    db_url: &str,
    observe_turns: bool,
    reply_text: &str,
) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        db_url: db_url.to_owned(),
        observe_turns,
        pending_observation: None,
        prompted: false,
        reply_ready: false,
        reply_text: reply_text.to_owned(),
        partial_text: String::new(),
        active: HashSet::new(),
        session_counter: 0,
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
        "opencode-board-turn-durability-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-turn-durability-root-{}",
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
    /// Upstream URL of the fake OpenCode, for rebuilding the board app.
    fake_url: String,
    /// Board SQLite URL, for rebuilding the board app and forcing
    /// preconditions (backdated timestamps, crashed finalizing leases).
    db_url: String,
    root: PathBuf,
    _dir: PathBuf,
}

async fn setup(chat_reply_timeout_secs: u64, observe_turns: bool, reply_text: &str) -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    let dir = std::fs::canonicalize(&dir).expect("project dir should canonicalize");
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode(&db_url, observe_turns, reply_text).await;

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url.clone();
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
        fake,
        fake_url,
        db_url,
        root,
        _dir: dir,
    }
}

/// A setup variant whose fake upstream serves in-flight partial text until
/// the turn is marked ready (exercises partial capture).
async fn setup_partial(
    chat_reply_timeout_secs: u64,
    partial_text: &str,
    terminal_text: &str,
) -> Setup {
    let s = setup(chat_reply_timeout_secs, false, terminal_text).await;
    s.fake.lock().expect("fake state lock").partial_text = partial_text.to_owned();
    s
}

/// Rebuild the board app over the same database and fake upstream, as after
/// a board restart mid-turn.
async fn rebuild_app(s: &Setup) -> Router {
    let mut config = Config::for_test(&s.db_url);
    config.opencode_url = s.fake_url.clone();
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![s.root.clone()];
    config.chat_reply_timeout_secs = 1;
    build_app(config).await.expect("second build_app should succeed")
}

async fn board_pool(db_url: &str) -> sqlx::SqlitePool {
    sqlx::SqlitePool::connect(db_url)
        .await
        .expect("test should be able to open the board database")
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

async fn tick_ok(s: &Setup) -> Value {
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
    body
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

fn coordinator_messages(history: &Value) -> Vec<Value> {
    history["messages"]
        .as_array()
        .unwrap_or_else(|| panic!("messages should be an array, got: {history}"))
        .iter()
        .filter(|m| m["role"] == json!("coordinator"))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// 1. The pending turn exists in the board DB before the prompt POST
// ---------------------------------------------------------------------------

#[tokio::test]
async fn send_persists_pending_turn_before_prompt() {
    let s = setup(1, true, "").await;

    let (status, body) = post_chat(&s, "hello coordinator").await;
    // The observation below is the contract under test; the response shape
    // is pinned by `no_reply_timeout_returns_pending_not_504`.
    let _ = (status, body);

    let observation = s
        .fake
        .lock()
        .expect("fake state lock")
        .pending_observation
        .clone()
        .expect("the fake prompt handler should have observed the board database");
    assert_eq!(
        observation.pending_count,
        Some(1),
        "pending turn must exist before the upstream prompt is sent (db error: {:?}, observed: {observation:?})",
        observation.error
    );

    let history = get_messages(&s).await;
    let expected_coordinator_session = history["coordinator_session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("messages should name the coordinator session, got: {history}"))
        .to_owned();
    let expected_upstream_session = history["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("messages should name the upstream session, got: {history}"))
        .to_owned();

    assert_eq!(
        observation.project_id.as_deref(),
        Some(s.project_id.as_str()),
        "the pending turn must belong to the posting project (observed: {observation:?})"
    );
    assert_eq!(
        observation.coordinator_session_id.as_deref(),
        Some(expected_coordinator_session.as_str()),
        "the pending turn must belong to the coordinator session that sent it (observed: {observation:?})"
    );
    assert_eq!(
        observation.upstream_session_id.as_deref(),
        Some(expected_upstream_session.as_str()),
        "the pending turn must record the upstream session it was sent to (observed: {observation:?})"
    );

    let baseline = observation
        .baseline_json
        .expect("the pending turn must record the pre-prompt baseline");
    assert!(
        !baseline.trim().is_empty(),
        "the recorded baseline must not be empty"
    );
    assert!(
        serde_json::from_str::<Value>(&baseline).is_ok(),
        "the recorded baseline must be serialized JSON, got: {baseline}"
    );
}

// ---------------------------------------------------------------------------
// 2. Timeout with no captured text is a pending turn, never a 504 dead end
// ---------------------------------------------------------------------------

#[tokio::test]
async fn no_reply_timeout_returns_pending_not_504() {
    let s = setup(1, false, "").await;

    let (status, body) = post_chat(&s, "Ping me when ready").await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a timeout with no captured text must return 202 pending (not 504) so the turn is never orphaned, got body: {body}"
    );
    assert_eq!(
        body["status"],
        json!("pending"),
        "the 202 body must report the pending turn, got: {body}"
    );
    let turn_id = body["turn_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| panic!("the 202 body must carry a non-empty turn_id, got: {body}"))
        .to_owned();

    // Reloading the chat must show the pending turn (no hanging user
    // message without a reply state).
    let history = get_messages(&s).await;
    let turns = history["turns"].as_array().unwrap_or_else(|| {
        panic!("messages must expose the pending turns so a reload shows progress, got: {history}")
    });
    let turn = turns
        .iter()
        .find(|turn| turn["id"] == json!(turn_id))
        .unwrap_or_else(|| {
            panic!("reloaded chat must show the pending turn {turn_id}, got turns: {turns:?}")
        });
    assert_eq!(
        turn["status"],
        json!("pending"),
        "the pending turn must still be pending, got: {turn}"
    );
    assert!(
        turn["upstream_session_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the pending turn must name its upstream session, got: {turn}"
    );
}

// ---------------------------------------------------------------------------
// 3. Late upstream reply after the deadline is reconciled exactly once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn late_reply_after_deadline_is_reconciled_exactly_once() {
    let reply_text = "Done - created it late.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Late reconciled card\",\"list_kind\":\"ready\"}]}\n```";
    let s = setup(1, false, reply_text).await;

    // Before the deadline the upstream has no new assistant text, so the
    // send times out into a pending turn.
    let (post_status, post_body) = post_chat(&s, "create the late card").await;

    // AFTER the send returned, the upstream turn finishes with a terminal
    // step carrying board-actions (and leaves the active set).
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.reply_ready = true;
        st.active.clear();
    }

    // Drive the reconciler twice: the second pass must be a no-op.
    tick_ok(&s).await;
    tick_ok(&s).await;

    // Exactly one card, even though the actions were reconciled twice.
    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles,
        vec!["Late reconciled card".to_owned()],
        "one turn must create exactly one card across both reconcile passes, titles: {titles:?}"
    );

    // Exactly one stored coordinator message with exactly one applied
    // create_card action.
    let history = get_messages(&s).await;
    let coordinator = coordinator_messages(&history);
    assert_eq!(
        coordinator.len(),
        1,
        "one turn must store exactly one coordinator message across both reconcile passes, got: {history}"
    );
    let stored_actions = coordinator[0]["actions"].as_array().unwrap_or_else(|| {
        panic!(
            "stored coordinator actions should be an array, got: {}",
            coordinator[0]
        )
    });
    let create_ok = stored_actions
        .iter()
        .filter(|action| action["op"] == json!("create_card") && action["status"] == json!("ok"))
        .count();
    assert_eq!(
        create_ok, 1,
        "the create_card action must be recorded exactly once, got: {stored_actions:?}"
    );

    // The turn is completed and no longer listed as pending.
    let turns = history["turns"].as_array().cloned().unwrap_or_default();
    assert!(
        turns.iter().all(|turn| turn["status"] != json!("pending")),
        "the reconciled turn must not stay pending, got turns: {turns:?}"
    );

    assert_eq!(
        post_status,
        StatusCode::ACCEPTED,
        "the timed-out send must return 202 pending so the reconciler can finish it, got body: {post_body}"
    );
}

// ---------------------------------------------------------------------------
// 4. Restart mid-turn: a second app over the same DB completes the turn
// ---------------------------------------------------------------------------

#[tokio::test]
async fn restart_mid_turn_reconciles_pending_turn() {
    let reply_text = "Recovered after restart.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Restart reconciled card\",\"list_kind\":\"ready\"}]}\n```";
    let mut s = setup(1, false, reply_text).await;

    let (status, body) = post_chat(&s, "create it even if the board restarts").await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the timed-out send must leave a pending turn, got: {body}"
    );
    let turn_id = body["turn_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| panic!("the 202 body must carry the turn id, got: {body}"))
        .to_owned();

    // The upstream turn finishes while the first app is gone.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.reply_ready = true;
        st.active.clear();
    }

    // "Restart": a fresh board app over the same SQLite database and the
    // same upstream service.
    let restarted = rebuild_app(&s).await;
    s.app = restarted;

    tick_ok(&s).await;
    tick_ok(&s).await;

    let history = get_messages(&s).await;
    let coordinator = coordinator_messages(&history);
    assert_eq!(
        coordinator.len(),
        1,
        "the restarted board must store exactly one coordinator message, got: {history}"
    );
    let actions = coordinator[0]["actions"]
        .as_array()
        .unwrap_or_else(|| panic!("stored actions should be an array, got: {}", coordinator[0]));
    assert_eq!(
        actions.len(),
        1,
        "exactly one applied action chip is expected, got: {actions:?}"
    );
    assert_eq!(actions[0]["op"], json!("create_card"));
    assert_eq!(actions[0]["status"], json!("ok"));

    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles,
        vec!["Restart reconciled card".to_owned()],
        "the reconciled action must create exactly one card, got: {titles:?}"
    );

    let turns = history["turns"].as_array().cloned().unwrap_or_default();
    assert!(
        turns.iter().all(|turn| turn["id"] != json!(turn_id)),
        "the recovered turn {turn_id} must be completed, not still listed: {turns:?}"
    );
}

// ---------------------------------------------------------------------------
// 5. A partial capture is reconciled with the later actions applied once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn partial_capture_then_reconcile_applies_later_actions_once() {
    let partial_text = "Working on it.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Shared card A\",\"list_kind\":\"ready\"}]}\n```";
    let terminal_text = "All done.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Shared card A\",\"list_kind\":\"ready\"},{\"op\":\"create_card\",\"title\":\"Later card B\",\"list_kind\":\"ready\"}]}\n```";
    let s = setup_partial(1, partial_text, terminal_text).await;

    let (status, body) = post_chat(&s, "do it in two steps").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a partial capture must return the captured text (200), got {status}: {body}"
    );

    // Reload while the turn is partial: the captured text is visible and
    // action A has already been applied once.
    let before = get_messages(&s).await;
    let turns = before["turns"].as_array().cloned().unwrap_or_default();
    let turn = turns
        .first()
        .unwrap_or_else(|| panic!("the partial turn must be visible on reload, got: {before}"));
    let turn_id = turn["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the partial turn must have an id, got: {turn}"))
        .to_owned();
    assert_eq!(
        turn["status"],
        json!("partial"),
        "a timed-out capture with text must stay partial for the reconciler, got: {turn}"
    );
    let coordinator_before = coordinator_messages(&before);
    assert_eq!(
        coordinator_before.len(),
        1,
        "the partial capture stores one coordinator message, got: {before}"
    );
    let message_id = coordinator_before[0]["id"]
        .as_str()
        .expect("stored message id")
        .to_owned();

    // The upstream turn finishes with the full text: A again plus B.
    s.fake.lock().expect("fake state lock").reply_ready = true;
    tick_ok(&s).await;

    let after = get_messages(&s).await;
    let coordinator_after = coordinator_messages(&after);
    assert_eq!(
        coordinator_after.len(),
        1,
        "the reconcile must update the same coordinator message, not add another, got: {after}"
    );
    assert_eq!(
        coordinator_after[0]["id"],
        json!(message_id),
        "the stored coordinator message id must not change across capture -> reconcile"
    );
    let body_text = coordinator_after[0]["body"].as_str().unwrap_or("");
    assert!(
        body_text.contains("All done"),
        "the stored message must be updated to the final text, got: {body_text:?}"
    );

    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles
            .iter()
            .filter(|t| t.as_str() == "Shared card A")
            .count(),
        1,
        "action A must be applied exactly once across capture and reconcile, got: {titles:?}"
    );
    assert_eq!(
        titles
            .iter()
            .filter(|t| t.as_str() == "Later card B")
            .count(),
        1,
        "the later action B must be applied by the reconcile, got: {titles:?}"
    );

    let pool = board_pool(&s.db_url).await;
    let action_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM coordinator_turn_actions WHERE turn_id = ?")
            .bind(&turn_id)
            .fetch_one(&pool)
            .await
            .expect("recorded actions should be readable");
    pool.close().await;
    assert_eq!(
        action_rows, 2,
        "both actions must be recorded exactly once for turn {turn_id}"
    );
}

// ---------------------------------------------------------------------------
// 6. A stale turn with a dead session fails visibly, and retry recovers it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stale_turn_with_dead_session_fails_visibly_and_retry_recovers() {
    let reply_text = "Retried successfully.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Retried card\",\"list_kind\":\"ready\"}]}\n```";
    let s = setup(1, false, reply_text).await;

    let (status, body) = post_chat(&s, "this turn will go stale").await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "expected a pending turn, got: {body}"
    );
    let turn_id = body["turn_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the 202 body must carry the turn id, got: {body}"))
        .to_owned();

    // The upstream session is gone and the turn has not moved for long
    // past the reconciler's grace window.
    s.fake.lock().expect("fake state lock").active.clear();
    let pool = board_pool(&s.db_url).await;
    let stale = (Utc::now() - Duration::minutes(10)).to_rfc3339();
    sqlx::query("UPDATE coordinator_turns SET updated_at = ? WHERE id = ?")
        .bind(&stale)
        .bind(&turn_id)
        .execute(&pool)
        .await
        .expect("backdating the turn should succeed");
    pool.close().await;

    tick_ok(&s).await;

    let history = get_messages(&s).await;
    let turns = history["turns"].as_array().cloned().unwrap_or_default();
    let turn = turns
        .iter()
        .find(|turn| turn["id"] == json!(turn_id))
        .unwrap_or_else(|| panic!("the stale turn must stay visible on reload, got: {history}"));
    assert_eq!(
        turn["status"],
        json!("failed"),
        "an orphaned turn with a dead session and no progress must fail visibly instead of staying pending forever, got: {turn}"
    );
    assert!(
        turn["error"]
            .as_str()
            .is_some_and(|error| !error.trim().is_empty()),
        "the failed turn must carry a non-empty error for the UI, got: {turn}"
    );

    // The upstream turn finishes; retry must reconcile it immediately.
    s.fake.lock().expect("fake state lock").reply_ready = true;
    let (status, _headers, retried) = post_json(
        s.app.clone(),
        &format!(
            "/api/projects/{}/coordinator-chat/turns/{}/retry",
            s.project_id, turn_id
        ),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "retrying a failed turn must reconcile it immediately, got: {retried}"
    );
    assert_eq!(
        retried["turn"]["status"],
        json!("completed"),
        "the retried turn must complete, got: {retried}"
    );

    let history = get_messages(&s).await;
    let coordinator = coordinator_messages(&history);
    assert_eq!(
        coordinator.len(),
        1,
        "one retried turn stores one coordinator message, got: {history}"
    );
    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles,
        vec!["Retried card".to_owned()],
        "retry must apply the action exactly once, got: {titles:?}"
    );
}

// ---------------------------------------------------------------------------
// 7. A crashed finalizing lease is re-claimed exactly once
// ---------------------------------------------------------------------------

#[tokio::test]
async fn expired_finalizing_turn_is_recovered_exactly_once() {
    let reply_text = "Recovered crashed finalize.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Crashed finalize card\",\"list_kind\":\"ready\"}]}\n```";
    let s = setup(1, false, reply_text).await;

    let (status, body) = post_chat(&s, "crash while finalizing").await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "expected a pending turn, got: {body}"
    );
    let turn_id = body["turn_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the 202 body must carry the turn id, got: {body}"))
        .to_owned();

    // Simulate a board process that crashed mid-finalization: the turn is
    // claimed as `finalizing` but its lease expired long ago.
    let pool = board_pool(&s.db_url).await;
    let past = (Utc::now() - Duration::minutes(10)).to_rfc3339();
    sqlx::query(
        "UPDATE coordinator_turns \
         SET status = 'finalizing', lease_until = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&past)
    .bind(&past)
    .bind(&turn_id)
    .execute(&pool)
    .await
    .expect("forcing a crashed finalizing lease should succeed");
    pool.close().await;

    // The upstream turn finished while the lease was stuck.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.reply_ready = true;
        st.active.clear();
    }

    tick_ok(&s).await;
    tick_ok(&s).await;

    let history = get_messages(&s).await;
    let turns = history["turns"].as_array().cloned().unwrap_or_default();
    assert!(
        turns.iter().all(|turn| turn["id"] != json!(turn_id)),
        "the expired finalizing turn {turn_id} must be re-claimed and completed, got: {turns:?}"
    );
    let coordinator = coordinator_messages(&history);
    assert_eq!(
        coordinator.len(),
        1,
        "exactly one coordinator message across both ticks, got: {history}"
    );
    let actions = coordinator[0]["actions"]
        .as_array()
        .unwrap_or_else(|| panic!("stored actions should be an array, got: {}", coordinator[0]));
    assert_eq!(
        actions.len(),
        1,
        "the action must be applied exactly once, got: {actions:?}"
    );
    assert_eq!(actions[0]["op"], json!("create_card"));
    assert_eq!(actions[0]["status"], json!("ok"));

    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles,
        vec!["Crashed finalize card".to_owned()],
        "exactly one card across both ticks, got: {titles:?}"
    );
}

// ---------------------------------------------------------------------------
// 7b. A crashed finalize whose upstream is gone fails visibly, then retries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crashed_finalizing_turn_with_dead_session_fails_and_retry_recovers() {
    let reply_text = "Recovered after crashed finalize.\n```board-actions\n{\"actions\":[{\"op\":\"create_card\",\"title\":\"Crashed finalize retried\",\"list_kind\":\"ready\"}]}\n```";
    let s = setup(1, false, reply_text).await;

    let (status, body) = post_chat(&s, "crash before any reply").await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "expected a pending turn, got: {body}"
    );
    let turn_id = body["turn_id"]
        .as_str()
        .unwrap_or_else(|| panic!("the 202 body must carry the turn id, got: {body}"))
        .to_owned();

    // Simulate a board process that crashed mid-finalization: the turn is
    // claimed as `finalizing`, its lease expired long ago, and the upstream
    // session is gone without ever having produced a reply.
    s.fake.lock().expect("fake state lock").active.clear();
    let pool = board_pool(&s.db_url).await;
    let past = (Utc::now() - Duration::minutes(10)).to_rfc3339();
    sqlx::query(
        "UPDATE coordinator_turns \
         SET status = 'finalizing', lease_until = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&past)
    .bind(&past)
    .bind(&turn_id)
    .execute(&pool)
    .await
    .expect("forcing a crashed finalizing lease should succeed");
    pool.close().await;

    tick_ok(&s).await;

    let history = get_messages(&s).await;
    let turns = history["turns"].as_array().cloned().unwrap_or_default();
    let turn = turns
        .iter()
        .find(|turn| turn["id"] == json!(turn_id))
        .unwrap_or_else(|| {
            panic!("the crashed finalizing turn must stay visible on reload, got: {history}")
        });
    assert_eq!(
        turn["status"],
        json!("failed"),
        "a crashed finalize whose upstream is gone must fail visibly instead of staying finalizing forever, got: {turn}"
    );
    assert!(
        turn["error"]
            .as_str()
            .is_some_and(|error| !error.trim().is_empty()),
        "the failed turn must carry a non-empty error for the UI, got: {turn}"
    );

    // The upstream turn finishes; retry must reconcile it immediately.
    s.fake.lock().expect("fake state lock").reply_ready = true;
    let (status, _headers, retried) = post_json(
        s.app.clone(),
        &format!(
            "/api/projects/{}/coordinator-chat/turns/{}/retry",
            s.project_id, turn_id
        ),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "retrying a failed turn must reconcile it immediately, got: {retried}"
    );
    assert_eq!(
        retried["turn"]["status"],
        json!("completed"),
        "the retried turn must complete, got: {retried}"
    );
    let titles = board_card_titles(&s).await;
    assert_eq!(
        titles,
        vec!["Crashed finalize retried".to_owned()],
        "retry must apply the action exactly once, got: {titles:?}"
    );
}

// ---------------------------------------------------------------------------
// 8. In-flight progress survives a reload while the turn is still running
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pending_turn_progress_is_visible_after_reload() {
    let partial_text = "Half-way through the answer";
    let s = setup_partial(1, partial_text, "unused terminal text").await;

    let (status, body) = post_chat(&s, "stream the answer").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a partial capture returns 200 with the captured text, got: {body}"
    );

    let history = get_messages(&s).await;
    let turns = history["turns"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("messages must expose the in-progress turn, got: {history}"));
    let turn = turns.first().unwrap_or_else(|| {
        panic!("the in-progress turn must be visible after reload, got: {history}")
    });
    let reply_text = turn["reply_text"].as_str().unwrap_or("");
    assert!(
        reply_text.contains(partial_text),
        "reloading after a partial capture must show the partial reply text, got: {turn}"
    );
}
