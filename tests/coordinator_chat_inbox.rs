//! Server-backed pending/inbox model for coordinator chat.
//!
//! Contract under test:
//! - the prompt admission id returned by upstream is persisted on the
//!   durable `coordinator_turns` row and exposed back to the client
//!   (POST 202 and the `turns` array in `GET .../coordinator-chat/messages`)
//!   together with the board user-message id and body, so a reload can
//!   restore the pending bubble, Stop button and busy state keyed by a
//!   durable id instead of an in-memory `__optimistic__` node;
//! - the upstream inbox is proxied (`GET .../coordinator-chat/inbox`)
//!   with tolerant shape normalization, and an upstream that does not
//!   implement the inbox (404/405) degrades to an empty list instead of
//!   breaking the chat;
//! - cancelling an inbox item proxies the upstream delete and reports
//!   the outcome.
//!
//! Fake OpenCode follows the real v2 wire shapes used by
//! `tests/coordinator_turn_durability.rs` (Basic auth, newest-first
//! message items, `{data: ...}` envelopes).

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, post};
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

struct FakeState {
    admission_id: String,
    inbox: Value,
    inbox_status: StatusCode,
    cancelled: Vec<String>,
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
    let admission_id = state.lock().expect("fake state lock").admission_id.clone();
    // Real v2 admission envelope: the prompt is accepted optimistically
    // and the server returns the durable message id.
    Ok(Json(json!({ "data": { "id": admission_id } })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    let ids: Vec<Value> = st.active.iter().cloned().map(Value::String).collect();
    Ok(Json(json!({ "data": ids })))
}

async fn fake_session_messages(
    State(_state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    // Empty transcript: the capture loop observes no assistant text and
    // returns the durable 202 pending turn.
    Ok(Json(json!({ "data": [] })))
}

async fn fake_session_inbox(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake state lock");
    if !st.inbox_status.is_success() {
        return Err((
            st.inbox_status,
            Json(json!({ "error": "inbox unavailable" })),
        ));
    }
    Ok(Json(st.inbox.clone()))
}

async fn fake_session_inbox_delete(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath((_session, item)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .cancelled
        .push(item.clone());
    Ok(Json(
        json!({ "data": { "id": item, "status": "cancelled" } }),
    ))
}

async fn spawn_fake_opencode(db_url: &str) -> (String, Arc<Mutex<FakeState>>) {
    let _ = db_url;
    let state = Arc::new(Mutex::new(FakeState {
        admission_id: "msg_admission_42".to_owned(),
        inbox: json!({
            "data": [
                {
                    "id": "inbox_1",
                    "status": "pending",
                    "message": { "text": "queued hello" }
                },
                {
                    "id": "inbox_2",
                    "status": "delivered",
                    "text": "steered follow-up"
                }
            ]
        }),
        inbox_status: StatusCode::OK,
        cancelled: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
    }));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/session/{id}/inbox", get(fake_session_inbox))
        .route(
            "/api/session/{id}/inbox/{item}",
            delete(fake_session_inbox_delete),
        )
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
// Harness helpers (mirrors tests/coordinator_turn_durability.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-inbox-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-inbox-root-{}",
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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("payload serializes")),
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
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    let dir = std::fs::canonicalize(&dir).expect("project dir should canonicalize");
    let db_url = temp_database_url();
    let (fake_url, fake) = spawn_fake_opencode(&db_url).await;

    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    // One second idle capture: the no-reply prompt returns the durable
    // 202 pending turn quickly instead of waiting the default minute.
    config.chat_reply_timeout_secs = 1;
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

// ---------------------------------------------------------------------------
// 1. Admission id is durable: POST 202 exposes it, GET messages restores it
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pending_turn_exposes_durable_admission_id_and_user_message() {
    let s = setup().await;
    let (status, body) = post_chat(&s, "hello coordinator").await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "a no-reply turn should return the durable 202 pending response, got: {body}"
    );
    assert_eq!(body["status"], "pending", "body: {body}");
    assert!(
        body["turn_id"].as_str().is_some_and(|id| !id.is_empty()),
        "the pending response must expose the durable turn id, got: {body}"
    );
    assert!(
        body["user_message_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the pending response must expose the stored user message id, got: {body}"
    );
    assert_eq!(
        body["upstream_message_id"], "msg_admission_42",
        "the pending response must expose the upstream admission id, got: {body}"
    );

    let history = get_messages(&s).await;
    let turns = history["turns"]
        .as_array()
        .unwrap_or_else(|| panic!("messages response should carry turns, got: {history}"));
    let turn = turns
        .iter()
        .find(|turn| turn["status"] == "pending")
        .unwrap_or_else(|| panic!("a pending turn should be restored on reload, got: {history}"));
    assert_eq!(
        turn["upstream_message_id"], "msg_admission_42",
        "the restored turn must carry the upstream admission id, got: {turn}"
    );
    assert!(
        turn["user_message_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the restored turn must carry the stored user message id, got: {turn}"
    );
    assert_eq!(
        turn["user_message_body"], "hello coordinator",
        "the restored turn must carry the user message body for the pending bubble, got: {turn}"
    );
}

// ---------------------------------------------------------------------------
// 2. Upstream inbox is proxied with tolerant shape normalization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inbox_proxy_normalizes_upstream_items() {
    let s = setup().await;
    let (status, _body) = post_chat(&s, "hello").await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/inbox", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "inbox proxy should succeed, got: {body}"
    );
    let items = body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("inbox proxy should return items, got: {body}"));
    assert_eq!(items.len(), 2, "inbox items: {body}");
    assert_eq!(items[0]["id"], "inbox_1", "inbox items: {body}");
    assert_eq!(items[0]["message"], "queued hello", "inbox items: {body}");
    assert_eq!(items[0]["status"], "pending", "inbox items: {body}");
    assert_eq!(items[1]["id"], "inbox_2", "inbox items: {body}");
    assert_eq!(
        items[1]["message"], "steered follow-up",
        "inbox items: {body}"
    );
}

// ---------------------------------------------------------------------------
// 3. An upstream without the inbox endpoint degrades to an empty list
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inbox_proxy_tolerates_missing_upstream_endpoint() {
    let s = setup().await;
    let (status, _body) = post_chat(&s, "hello").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    s.fake.lock().expect("fake state lock").inbox_status = StatusCode::NOT_FOUND;

    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/coordinator-chat/inbox", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "an older upstream without an inbox must not break the chat, got: {body}"
    );
    assert_eq!(
        body["items"],
        json!([]),
        "missing upstream inbox should degrade to an empty list, got: {body}"
    );
}

// ---------------------------------------------------------------------------
// 4. Cancelling an inbox item proxies the upstream delete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn inbox_cancel_proxies_upstream_delete() {
    let s = setup().await;
    let (status, _body) = post_chat(&s, "hello").await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!(
            "/api/projects/{}/coordinator-chat/inbox/inbox_1/cancel",
            s.project_id
        ),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "cancel should succeed, got: {body}");
    assert_eq!(body["cancelled"], true, "cancel body: {body}");
    assert_eq!(
        s.fake.lock().expect("fake state lock").cancelled,
        vec!["inbox_1".to_owned()],
        "the upstream delete should receive the inbox item id"
    );
}
