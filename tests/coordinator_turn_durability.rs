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
    _root: PathBuf,
    _dir: PathBuf,
    _db_url: String,
}

async fn setup(chat_reply_timeout_secs: u64, observe_turns: bool, reply_text: &str) -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    let dir = std::fs::canonicalize(&dir).expect("project dir should canonicalize");
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode(&db_url, observe_turns, reply_text).await;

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
        fake,
        _root: root,
        _dir: dir,
        _db_url: db_url,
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
