//! Agents asking the user a question (OpenCode `question` tool, which in
//! the v2 API surfaces as a pending *form* via
//! `GET /api/session/{id}/form`) must be visible on the board:
//!
//! - While a card's session has a pending question/form, the card moves
//!   to **Blocked** with the question text in `last_error` and in a
//!   Coordinator outcome comment (the session itself is paused awaiting
//!   a reply, so it is kept — not cleared or failed).
//! - The same applies to legacy `GET /api/question/request` payloads.
//! - `GET /api/opencode/questions` lists pending questions/forms.
//! - Replying via `POST /api/opencode/questions/{sessionID}/{requestID}/reply`
//!   forwards the answer upstream and returns a question-blocked card to
//!   **In Progress** so the paused session resumes.
//! - Retry from a question-blocked card cancels the pending form upstream
//!   (the old paused session is abandoned).
//! - The static UI renders a questions inbox and a question badge on cards.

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
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const QUESTION_TEXT: &str = "Which color should the sky be?";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-agent-questions-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-agent-questions-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

// ---------------------------------------------------------------------------
// Fake OpenCode server with pending forms/questions
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    worktree_dir: String,
    /// Pending v2 forms (per-session list + global list serve these).
    forms: Vec<Value>,
    /// Pending legacy v1 question requests (served at /api/question/request).
    legacy_questions: Vec<Value>,
    form_replies: Vec<String>,
    legacy_replies: Vec<String>,
    cancelled_forms: Vec<String>,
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

fn form_session_id(form: &Value) -> String {
    form.get("sessionID")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let worktree_dir = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
        st.worktree_dir.clone()
    };
    Ok(Json(json!({ "directory": worktree_dir })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        st.session_counter += 1;
        let id = format!("ses_{}", st.session_counter);
        st.active.insert(id.clone());
        id
    };
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_ok(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/agent|model|prompt {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({})))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let ids: Vec<String> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session/active ".to_owned());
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

async fn fake_session_forms(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let forms: Vec<Value> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/form "));
        st.forms
            .iter()
            .filter(|f| form_session_id(f) == id)
            .cloned()
            .collect()
    };
    Ok(Json(json!({ "data": forms })))
}

async fn fake_global_forms(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let forms = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/form ".to_owned());
        st.forms.clone()
    };
    Ok(Json(
        json!({ "location": { "directory": "/x" }, "data": forms }),
    ))
}

async fn fake_form_reply(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath((sid, fid)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        let raw = body_text(&body);
        st.calls
            .push(format!("POST /api/session/{sid}/form/{fid}/reply {raw}"));
        st.form_replies.push(format!("{sid}/{fid} {raw}"));
        st.forms.retain(|f| {
            !(form_session_id(f) == sid
                && f.get("id").and_then(Value::as_str) == Some(fid.as_str()))
        });
    }
    Ok(Json(json!({})))
}

async fn fake_form_cancel(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath((sid, fid)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<(), (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("DELETE /api/session/{sid}/form/{fid} "));
        st.cancelled_forms.push(format!("{sid}/{fid}"));
        st.forms.retain(|f| {
            !(form_session_id(f) == sid
                && f.get("id").and_then(Value::as_str) == Some(fid.as_str()))
        });
    }
    Ok(())
}

async fn fake_legacy_questions(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let questions = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/question/request ".to_owned());
        st.legacy_questions.clone()
    };
    Ok(Json(Value::Array(questions)))
}

async fn fake_legacy_reply(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        let raw = body_text(&body);
        st.calls
            .push(format!("POST /api/question/{id}/reply {raw}"));
        st.legacy_replies.push(format!("{id} {raw}"));
        st.legacy_questions
            .retain(|q| q.get("id").and_then(Value::as_str) != Some(id.as_str()));
    }
    Ok(Json(json!({})))
}

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        worktree_dir: worktree_dir.to_owned(),
        forms: Vec::new(),
        legacy_questions: Vec::new(),
        form_replies: Vec::new(),
        legacy_replies: Vec::new(),
        cancelled_forms: Vec::new(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/form", get(fake_session_forms))
        .route("/api/session/{sid}/form/{fid}/reply", post(fake_form_reply))
        .route("/api/session/{sid}/form/{fid}", delete(fake_form_cancel))
        .route("/api/form", get(fake_global_forms))
        .route("/api/question/request", get(fake_legacy_questions))
        .route("/api/question/{id}/reply", post(fake_legacy_reply))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_ok))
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

fn sky_form(form_id: &str, session_id: &str) -> Value {
    json!({
        "id": form_id,
        "sessionID": session_id,
        "title": "Questions",
        "metadata": { "kind": "question" },
        "fields": [{
            "key": "q0",
            "title": "Sky color",
            "description": QUESTION_TEXT,
            "type": "string",
            "custom": true,
            "options": [
                { "value": "Blue", "label": "Blue", "description": "The usual color" },
                { "value": "Green", "label": "Green", "description": "Green sky" }
            ]
        }]
    })
}

// ---------------------------------------------------------------------------
// App helpers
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
    cookie: Option<&str>,
    payload: &Value,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, cookie, Some(payload)).await
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

async fn get_text(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, _h, bytes) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "GET {uri} should be 200");
    String::from_utf8_lossy(&bytes).into_owned()
}

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(dir.join(".git")).expect(".git dir should be creatable");
    let worktree_dir = root.join("worktree-task-x").display().to_string();
    let (fake_url, fake) = spawn_fake_opencode(&worktree_dir).await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        None,
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        Some(&cookie),
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create project: {project}");
    let project_id = project["id"].as_str().expect("project id").to_owned();

    Setup {
        app,
        cookie,
        project_id,
        fake,
    }
}

async fn create_ready_card(s: &Setup, title: &str) -> String {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        Some(&s.cookie),
        &json!({ "project_id": s.project_id, "title": title, "description": "Do the thing" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "board: {board}");
    let ready_id = board["lists"]
        .as_array()
        .expect("lists")
        .iter()
        .find(|l| l["kind"] == json!("ready"))
        .expect("ready list")["id"]
        .as_str()
        .expect("ready id")
        .to_owned();
    let (status, _h, body) = request_json(
        s.app.clone(),
        "PATCH",
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
        Some(&json!({ "list_id": ready_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to ready: {body}");
    card_id
}

async fn tick_ok(s: &Setup) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        Some(&s.cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick status {status} body: {body}");
    body
}

async fn fetch_card_ok(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn card_kind(s: &Setup, card_id: &str) -> String {
    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "board: {board}");
    for list in board["lists"].as_array().expect("lists") {
        for card in list["cards"].as_array().expect("cards") {
            if card["id"] == json!(card_id) {
                return list["kind"].as_str().expect("kind").to_owned();
            }
        }
    }
    panic!("card {card_id} not on board: {board}");
}

async fn list_comments_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list comments: {body}");
    body.as_array().expect("comments array").clone()
}

/// Dispatch a ready card and accept it into In Progress; returns session id.
async fn dispatch_into_in_progress(s: &Setup, card_id: &str) -> String {
    let tick1 = tick_ok(s).await;
    assert_eq!(tick1["dispatched"], json!(1), "tick1: {tick1}");
    let card = fetch_card_ok(s, card_id).await;
    let session_id = card["session_id"].as_str().expect("session id").to_owned();
    let tick2 = tick_ok(s).await;
    assert_eq!(tick2["accepted"], json!(1), "tick2: {tick2}");
    assert_eq!(card_kind(s, card_id).await, "in_progress");
    session_id
}

// ---------------------------------------------------------------------------
// 1. Pending form -> Blocked with the question visible, idempotent
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pending_form_question_moves_in_progress_card_to_blocked_with_question() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Paint the sky").await;
    let session_id = dispatch_into_in_progress(&s, &card_id).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.forms.push(sky_form("frm_1", &session_id));
    }

    let tick = tick_ok(&s).await;
    assert_eq!(
        tick["failed"],
        json!(1),
        "tick should count the question-block as failed: {tick}"
    );
    assert_eq!(card_kind(&s, &card_id).await, "blocked");

    let card = fetch_card_ok(&s, &card_id).await;
    let last_error = card["last_error"].as_str().unwrap_or_else(|| {
        panic!("blocked card should have last_error with the question, got: {card}")
    });
    assert!(
        last_error.to_ascii_lowercase().contains("question"),
        "last_error should mention a question, got: {last_error}"
    );
    assert!(
        last_error.contains(QUESTION_TEXT),
        "last_error should contain the question text {QUESTION_TEXT:?}, got: {last_error}"
    );
    assert_eq!(
        card["session_id"],
        json!(session_id),
        "paused session must be kept on the card so it can be answered/resumed, got: {card}"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let question_comments: Vec<&Value> = comments
        .iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or_default()
                .contains(QUESTION_TEXT)
        })
        .collect();
    assert_eq!(
        question_comments.len(),
        1,
        "exactly one Coordinator comment should carry the question, got: {comments:?}"
    );
    let body = question_comments[0]["body"].as_str().expect("comment body");
    assert!(
        body.to_ascii_lowercase().contains("question"),
        "comment: {body}"
    );
    assert!(
        body.contains("Blue"),
        "comment should list options, got: {body}"
    );
    assert_eq!(
        question_comments[0]["author_name"],
        json!("Coordinator"),
        "question comment should be a Coordinator outcome comment, got: {comments:?}"
    );

    // Idempotent: another tick while still pending adds no duplicate.
    let tick = tick_ok(&s).await;
    assert_eq!(tick["failed"], json!(0), "second tick: {tick}");
    assert_eq!(card_kind(&s, &card_id).await, "blocked");
    let comments = list_comments_ok(&s, &card_id).await;
    let count = comments
        .iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .unwrap_or_default()
                .contains(QUESTION_TEXT)
        })
        .count();
    assert_eq!(
        count, 1,
        "still exactly one question comment, got: {comments:?}"
    );
}

// ---------------------------------------------------------------------------
// 2. Pending question on a Ready-pending (not yet accepted) card -> Blocked
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pending_question_moves_ready_pending_card_to_blocked() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Fast question").await;
    let tick1 = tick_ok(&s).await;
    assert_eq!(tick1["dispatched"], json!(1), "tick1: {tick1}");
    let card = fetch_card_ok(&s, &card_id).await;
    let session_id = card["session_id"].as_str().expect("session id").to_owned();
    assert_eq!(card_kind(&s, &card_id).await, "ready");

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.forms.push(sky_form("frm_1", &session_id));
    }

    tick_ok(&s).await;
    assert_eq!(
        card_kind(&s, &card_id).await,
        "blocked",
        "ready-pending card with a pending question should go straight to Blocked"
    );
}

// ---------------------------------------------------------------------------
// 3. Legacy /api/question/request payloads are detected the same way
// ---------------------------------------------------------------------------

#[tokio::test]
async fn legacy_pending_question_moves_card_to_blocked() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Legacy question").await;
    let session_id = dispatch_into_in_progress(&s, &card_id).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.legacy_questions.push(json!({
            "id": "qreq_1",
            "sessionID": session_id,
            "questions": [{
                "question": "Legacy question text?",
                "header": "Legacy",
                "options": [{ "label": "Red", "description": "a red one" }]
            }]
        }));
    }

    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "blocked");
    let card = fetch_card_ok(&s, &card_id).await;
    let last_error = card["last_error"].as_str().unwrap_or_default();
    assert!(
        last_error.contains("Legacy question text?"),
        "last_error should carry the legacy question, got: {card}"
    );
}

// ---------------------------------------------------------------------------
// 4. Questions list endpoint + answering resumes the blocked card
// ---------------------------------------------------------------------------

#[tokio::test]
async fn questions_list_and_answer_resume_blocked_card() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Answer me").await;
    let session_id = dispatch_into_in_progress(&s, &card_id).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.forms.push(sky_form("frm_1", &session_id));
    }

    // List endpoint surfaces the pending form.
    let (status, _h, body) =
        get_json(s.app.clone(), "/api/opencode/questions", Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "questions list should succeed, got: {body}"
    );
    let items = body["data"].as_array().expect("questions data array");
    assert!(
        items.iter().any(|q| q["id"] == json!("frm_1")),
        "questions list should contain frm_1, got: {body}"
    );

    // Block the card via a tick, then answer with an explicit answer object.
    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "blocked");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/opencode/questions/{session_id}/frm_1/reply"),
        Some(&s.cookie),
        &json!({ "answer": { "q0": "Blue" } }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "answer reply should succeed, got: {body}"
    );
    {
        let st = s.fake.lock().expect("fake state lock");
        assert!(
            st.form_replies.iter().any(|r| r.contains(&format!(
                "{session_id}/frm_1 {{\"answer\":{{\"q0\":\"Blue\"}}}}"
            ))),
            "board should forward {{\"answer\":{{\"q0\":\"Blue\"}}}} to the form reply endpoint, got: {:?}",
            st.form_replies
        );
        assert!(st.forms.is_empty(), "fake should have consumed the form");
    }
    assert_eq!(
        card_kind(&s, &card_id).await,
        "in_progress",
        "answering should return the question-blocked card to In Progress"
    );
    let card = fetch_card_ok(&s, &card_id).await;
    assert!(
        card["last_error"].is_null(),
        "last_error should be cleared, got: {card}"
    );

    // Second round: a plain string answer is wrapped under the field key.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.forms.push(sky_form("frm_2", &session_id));
    }
    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "blocked");
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/opencode/questions/{session_id}/frm_2/reply"),
        Some(&s.cookie),
        &json!({ "answer": "Green" }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "string answer should succeed, got: {body}"
    );
    {
        let st = s.fake.lock().expect("fake state lock");
        assert!(
            st.form_replies
                .iter()
                .any(|r| r.contains("{\"answer\":{\"q0\":\"Green\"}}")),
            "string answer should be wrapped under the form field key q0, got: {:?}",
            st.form_replies
        );
    }
    assert_eq!(card_kind(&s, &card_id).await, "in_progress");

    // Empty answers are rejected, not forwarded.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/opencode/questions/{session_id}/frm_2/reply"),
        Some(&s.cookie),
        &json!({ "answer": "  " }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "empty answer should be 400, got: {body}"
    );
}

// ---------------------------------------------------------------------------
// 5. Retry from a question-blocked card cancels the pending form upstream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retry_from_question_blocked_cancels_pending_form() {
    let s = setup().await;
    let card_id = create_ready_card(&s, "Retry me").await;
    let session_id = dispatch_into_in_progress(&s, &card_id).await;
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.forms.push(sky_form("frm_1", &session_id));
    }
    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "blocked");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/retry"),
        Some(&s.cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "retry should succeed, got: {body}");
    assert_eq!(body["list_kind"], json!("ready"), "retry body: {body}");
    assert!(
        body["session_id"].is_null(),
        "retry clears session, got: {body}"
    );

    let st = s.fake.lock().expect("fake state lock");
    assert!(
        st.cancelled_forms
            .iter()
            .any(|c| c == &format!("{session_id}/frm_1")),
        "retry should DELETE the pending form upstream, cancelled: {:?}",
        st.cancelled_forms
    );
}

// ---------------------------------------------------------------------------
// 6. Static UI: questions inbox + card question badge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ui_has_questions_inbox_and_card_question_badge() {
    let s = setup().await;

    let html = get_text(s.app.clone(), "/").await;
    for needle in [
        "id=\"questions-inbox\"",
        "id=\"questions-list\"",
        "id=\"refresh-questions-btn\"",
    ] {
        assert!(html.contains(needle), "index.html should contain {needle}");
    }

    let js = get_text(s.app.clone(), "/app.js").await;
    for needle in [
        "/api/opencode/questions",
        "questions-list",
        "loadQuestions",
        "question-badge",
        "Agent question",
    ] {
        assert!(js.contains(needle), "app.js should contain {needle}");
    }

    let css = get_text(s.app.clone(), "/style.css").await;
    for needle in [".question-badge", ".agent-question"] {
        assert!(css.contains(needle), "style.css should contain {needle}");
    }
}
