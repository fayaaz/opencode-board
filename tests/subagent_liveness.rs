//! Transitive liveness for card sessions: a dispatched orchestrator that
//! spawns background subagent sessions goes idle upstream while its
//! children keep editing the ticket worktree. The board must not
//! reconcile such a card to Review (OPENCO-40/64/65 pattern), must
//! surface live child sessions on the card, and must abort the whole
//! session tree when a card's work ends by Interrupt.
//!
//! Signals that count as "still running" (any one holds):
//! (a) the card session itself is in the upstream active set;
//! (b) any descendant session (via the session list's `parentID` chain
//!     or task/subtask tool metadata) is in the active set;
//! (c) the card session's latest transcript shows a running/pending
//!     tool part, a `finish: "tool-calls"` step, or a step-start with
//!     no matching step-finish in the latest assistant message;
//! (d) an outstanding `task`/`subagent` tool call in the transcript.
//! Absent/unknown status fields are NOT a running signal (fail open):
//! only positive evidence blocks the finish transition.
//!
//! Stage ordering (OPENCO-68 landed meanwhile): this transitive-liveness
//! check is stage 0 of the finish gate. Tests that expect the finish
//! transition to reach Review must also pass stage 1, the git-evidence
//! gate (ticket branch, clean, ≥1 commit ahead) — see
//! `commit_ticket_work` below. While stage 0 still holds the card stays
//! In Progress even when stage 1 would fail.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const SUMMARY: &str = "All done.";

// ---------------------------------------------------------------------------
// Temp dirs / DB
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-subagent-liveness-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-subagent-liveness-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git should run");
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn make_git_project(dir: &Path) {
    std::fs::create_dir_all(dir).expect("project dir should be creatable");
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    std::fs::write(dir.join("base.txt"), "base\n").expect("base file");
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-qm", "base"]);
}

// ---------------------------------------------------------------------------
// Fake OpenCode server
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    session_counter: u32,
    /// Session ids passed to POST /{id}/interrupt, in call order.
    interrupts: Vec<String>,
    /// Per-session transcript items for GET /{id}/message.
    messages: HashMap<String, Value>,
    /// Payload for GET /api/session (the session list).
    session_list: Value,
    fail_session_list: bool,
    project_list: Value,
    project_dir: PathBuf,
    worktree_root: PathBuf,
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, Json(json!({ "error": "no" }))))
    }
}

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

async fn fake_worktree(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (project_dir, worktree_root) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
        (st.project_dir.clone(), st.worktree_root.clone())
    };
    let name = serde_json::from_str::<Value>(&body_text(&body))
        .ok()
        .and_then(|v| v.get("name").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "task-x-a0".to_owned());
    let dest = worktree_root.join(&name);
    std::fs::create_dir_all(&worktree_root).expect("worktree root");
    let out = Command::new("git")
        .args(["worktree", "add", "-q", "-b", &format!("board/{name}")])
        .arg(&dest)
        .current_dir(&project_dir)
        .output()
        .expect("git worktree add should run");
    assert!(
        out.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(Json(json!({ "directory": dest.display().to_string() })))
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
    Ok(Json(json!({ "data": { "id": id, "projectID": "oc-1" } })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push(format!("POST /api/session/{id}/agent {}", body_text(&body)));
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push(format!("POST /api/session/{id}/model {}", body_text(&body)));
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake state lock").calls.push(format!(
        "POST /api/session/{id}/prompt {}",
        body_text(&body)
    ));
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_interrupt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/interrupt {}",
            body_text(&body)
        ));
        st.interrupts.push(id.clone());
        st.active.remove(&id);
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let ids = {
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

async fn fake_session_list(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let (fail, list) = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session ".to_owned());
        (st.fail_session_list, st.session_list.clone())
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    Ok(Json(list))
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let items = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message "));
        st.messages.get(&id).cloned().unwrap_or_else(|| {
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "work" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": SUMMARY }] }
            ])
        })
    };
    Ok(Json(json!({ "data": items })))
}

async fn fake_permission_requests(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/permission/request ".to_owned());
    Ok(Json(json!({ "data": [] })))
}

async fn fake_info(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push("GET /api/info ".to_owned());
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let list = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/project ".to_owned());
        st.project_list.clone()
    };
    Ok(Json(list))
}

async fn spawn_fake_opencode(
    project_dir: &Path,
    worktree_root: &Path,
) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        session_counter: 0,
        interrupts: Vec::new(),
        messages: HashMap::new(),
        session_list: json!({ "data": [] }),
        fail_session_list: false,
        project_list: json!([]),
        project_dir: project_dir.to_path_buf(),
        worktree_root: worktree_root.to_path_buf(),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session", get(fake_session_list))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/permission/request", get(fake_permission_requests))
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

async fn patch_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "PATCH", uri, cookie, Some(payload)).await
}

struct Setup {
    app: Router,
    cookie: String,
    db_url: String,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let db_url = temp_database_url();
    let dir = root.join("alpha");
    make_git_project(&dir);
    let worktree_root = root.join("worktrees");
    let (fake_url, fake) = spawn_fake_opencode(&dir, &worktree_root).await;
    {
        let mut st = fake.lock().expect("fake state lock");
        st.project_list = json!([
            { "id": "oc-1", "canonical": dir.display().to_string() }
        ]);
    }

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
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    let cookie = session_cookie_pair(&headers);

    let (status, _h, body) =
        post_json(app.clone(), "/api/projects/sync", &json!({}), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "sync: {body}");

    let (status, _h, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "list projects: {projects}");
    let project_id = projects
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|p| p["directory"].as_str() == Some(dir.display().to_string().as_str()))
        })
        .and_then(|p| p["id"].as_str())
        .unwrap_or_else(|| panic!("synced project missing: {projects}"))
        .to_owned();

    Setup {
        app,
        cookie,
        db_url,
        project_id,
        fake,
    }
}

/// Direct read of the persisted liveness column: the API read path already
/// hides stale children on non-In-Progress cards, so the DB is the source of
/// truth for "the coordinator actually cleared them".
async fn stored_live_children(s: &Setup, card_id: &str) -> Value {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test database should connect");
    let raw: Option<String> =
        sqlx::query_scalar("SELECT live_child_sessions FROM cards WHERE id = ?")
            .bind(card_id)
            .fetch_one(&pool)
            .await
            .expect("card should exist");
    pool.close().await;
    serde_json::from_str(&raw.unwrap_or_default()).unwrap_or(Value::Null)
}

async fn set_stored_live_children(s: &Setup, card_id: &str, children: &Value) {
    let pool = sqlx::SqlitePool::connect(&s.db_url)
        .await
        .expect("test database should connect");
    sqlx::query("UPDATE cards SET live_child_sessions = ? WHERE id = ?")
        .bind(children.to_string())
        .bind(card_id)
        .execute(&pool)
        .await
        .expect("card should update");
    pool.close().await;
}

async fn get_board_ok(s: &Setup) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get board: {body}");
    body
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    board["lists"]
        .as_array()
        .expect("board.lists")
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

async fn card_kind(s: &Setup, card_id: &str) -> String {
    let board = get_board_ok(s).await;
    for list in board["lists"].as_array().expect("lists") {
        let kind = list["kind"].as_str().expect("kind").to_owned();
        let ids: Vec<String> = list["cards"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|c| c["id"].as_str().unwrap_or_default().to_owned())
            .collect();
        if ids.iter().any(|id| id == card_id) {
            return kind;
        }
    }
    panic!("card {card_id} not on board: {board}");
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

async fn tick_ok(s: &Setup) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {body}");
    body
}

async fn list_comments_ok(s: &Setup, card_id: &str) -> Vec<Value> {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/comments"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list comments: {body}");
    body.as_array()
        .unwrap_or_else(|| panic!("comments should be an array: {body}"))
        .clone()
}

/// Create a card, move it to Ready, dispatch it, and tick once more so
/// the coordinator accepts it into In Progress. Returns (card_id,
/// session_id).
async fn dispatch_and_accept(s: &Setup) -> (String, String) {
    let (status, _h, card) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": s.project_id, "title": "Work", "description": "do it" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {card}");
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let ready_id = list_by_kind(&get_board_ok(s).await, "ready")["id"]
        .as_str()
        .expect("ready id")
        .to_owned();
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to ready: {body}");

    let body = tick_ok(s).await;
    assert_eq!(body["dispatched"], json!(1), "dispatch tick: {body}");
    let session_id = fetch_card_ok(s, &card_id).await["session_id"]
        .as_str()
        .expect("session assigned")
        .to_owned();

    tick_ok(s).await;
    assert_eq!(
        card_kind(s, &card_id).await,
        "in_progress",
        "card should be accepted into in_progress"
    );
    (card_id, session_id)
}

/// Commit a file on the ticket branch so the stage-1 git-evidence
/// gate (OPENCO-68) passes: the worktree is on the branch the fake
/// worktree endpoint created (`board/task-…-a0`, not detached), clean,
/// and now ≥1 commit ahead of its merge-base with the base branch.
async fn commit_ticket_work(s: &Setup, card_id: &str) {
    let card = fetch_card_ok(s, card_id).await;
    let dir = PathBuf::from(
        card["worktree_dir"]
            .as_str()
            .expect("card should have a ticket worktree"),
    );
    std::fs::write(dir.join("feature.txt"), "work\n").expect("write feature file");
    run_git(&dir, &["add", "feature.txt"]);
    run_git(&dir, &["commit", "-qm", "ticket work"]);
}

/// Parent idle upstream, but a child session (parentID chain) is still
/// active: the card must stay in_progress across ticks and surface the
/// live child session. The ticket worktree is also left dirty with no
/// commits ahead, so the stage-1 git-evidence gate would fail — stage 0
/// (this ticket's liveness) runs first, so the card must stay
/// in_progress rather than falling through to the git gate's Blocked.
#[tokio::test]
async fn parent_idle_child_active_stays_in_progress() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;
    let worktree_dir = fetch_card_ok(&s, &card_id).await["worktree_dir"]
        .as_str()
        .expect("ticket worktree")
        .to_owned();
    std::fs::write(Path::new(&worktree_dir).join("uncommitted.txt"), "dirty\n")
        .expect("dirty the ticket worktree");

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.active.insert("ses_child".to_owned());
        st.session_list = json!({ "data": [
            { "id": session_id, "projectID": "oc-1" },
            { "id": "ses_child", "projectID": "oc-1", "parentID": session_id }
        ]});
    }

    tick_ok(&s).await;
    tick_ok(&s).await;

    assert_eq!(card_kind(&s, &card_id).await, "in_progress");
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["session_running"], json!(true), "card: {card}");
    let live = card["live_child_session_ids"]
        .as_array()
        .unwrap_or_else(|| panic!("live_child_session_ids should be an array: {card}"))
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert_eq!(live, vec!["ses_child"], "card: {card}");
}

/// Live child sessions are persisted with the agent/model identity the
/// session list exposes, so the quick view can render the subagent tree
/// (parent -> child -> grandchild) without an upstream call on the board path.
#[tokio::test]
async fn live_child_metadata_is_persisted_for_quick_view() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.active.insert("ses_child".to_owned());
        st.active.insert("ses_grand".to_owned());
        st.session_list = json!({ "data": [
            { "id": session_id, "projectID": "oc-1" },
            { "id": "ses_child", "projectID": "oc-1", "parentID": session_id,
              "agent": "tdd-tester",
              "model": { "providerID": "deepseek", "id": "deepseek-v4" } },
            { "id": "ses_grand", "projectID": "oc-1", "parentID": "ses_child",
              "agent": "free-flint",
              "model": { "providerID": "qwen", "id": "qwen3" } }
        ]});
    }

    tick_ok(&s).await;
    tick_ok(&s).await;

    let card = fetch_card_ok(&s, &card_id).await;
    let nodes = card["live_session_tree"]
        .as_array()
        .unwrap_or_else(|| panic!("live_session_tree should be an array: {card}"));
    assert_eq!(nodes.len(), 2, "card: {card}");
    let child = nodes
        .iter()
        .find(|node| node["id"] == json!("ses_child"))
        .unwrap_or_else(|| panic!("child node missing: {card}"));
    assert_eq!(child["parent_id"], json!(session_id));
    assert_eq!(child["agent"], json!("tdd-tester"));
    assert_eq!(child["provider_id"], json!("deepseek"));
    assert_eq!(child["model_id"], json!("deepseek-v4"));
    assert_eq!(child["running"], json!(true));
    let grand = nodes
        .iter()
        .find(|node| node["id"] == json!("ses_grand"))
        .unwrap_or_else(|| panic!("grandchild node missing: {card}"));
    assert_eq!(grand["parent_id"], json!("ses_child"));
    assert_eq!(grand["agent"], json!("free-flint"));
    // The quick view nests the same flat nodes under the implementer.
    let root = &card["quick_view"]["tree"][0];
    assert_eq!(
        root["children"][0]["id"],
        json!("ses_child"),
        "card: {card}"
    );
    assert_eq!(
        root["children"][0]["children"][0]["id"],
        json!("ses_grand"),
        "card: {card}"
    );
}

/// Parent idle, no active children, but the latest transcript still
/// has a running tool part: stay in_progress.
#[tokio::test]
async fn parent_idle_running_tool_part_stays_in_progress() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.messages.insert(
            session_id.clone(),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "work" }] },
                { "role": "assistant", "content": [
                    { "type": "text", "text": "running tests" },
                    { "type": "tool", "tool": "bash", "callID": "c1",
                      "state": { "status": "running", "input": { "command": "cargo test" } } }
                ]}
            ]),
        );
    }

    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "in_progress");
    assert_eq!(
        fetch_card_ok(&s, &card_id).await["session_running"],
        json!(true)
    );
}

/// Parent idle with an outstanding `task` tool call (the background
/// subagent pattern): stay in_progress and surface the child session
/// linked from the tool metadata, even though the active set misses it.
#[tokio::test]
async fn parent_idle_outstanding_task_tool_stays_in_progress() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.messages.insert(
            session_id.clone(),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "work" }] },
                { "role": "assistant", "content": [
                    { "type": "text", "text": "spawned tester" },
                    { "type": "tool", "tool": "task", "callID": "c2",
                      "state": { "status": "running",
                        "input": { "description": "RED tests", "subagent_type": "tdd-tester" },
                        "metadata": { "sessionId": "ses_child_task" } } }
                ]}
            ]),
        );
    }

    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "in_progress");
    let card = fetch_card_ok(&s, &card_id).await;
    let live = card["live_child_session_ids"]
        .as_array()
        .unwrap_or_else(|| panic!("live_child_session_ids should be an array: {card}"))
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert!(
        live.contains(&"ses_child_task"),
        "live children: {live:?} card: {card}"
    );
}

/// Latest assistant message has a step-start without a matching
/// step-finish (and no running tool): the step is unfinished, stay.
#[tokio::test]
async fn unfinished_step_stays_in_progress() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.messages.insert(
            session_id.clone(),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "work" }] },
                { "role": "assistant", "content": [
                    { "type": "step-start", "id": "s1" },
                    { "type": "text", "text": "partway" },
                    { "type": "step-finish", "id": "s2", "reason": "tool-calls" }
                ]},
                { "role": "assistant", "content": [
                    { "type": "step-start", "id": "s3" },
                    { "type": "text", "text": "still going" }
                ]}
            ]),
        );
    }

    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "in_progress");
}

/// Everything finished (parent inactive, children done, balanced
/// steps, completed tools) and the stage-1 git-evidence gate passes
/// (committed, clean ticket worktree): the finish transition proceeds
/// to Review.
#[tokio::test]
async fn all_idle_finishes_to_review() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;
    commit_ticket_work(&s, &card_id).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.clear();
        st.session_list = json!({ "data": [
            { "id": session_id, "projectID": "oc-1" },
            { "id": "ses_child", "projectID": "oc-1", "parentID": session_id }
        ]});
        st.messages.insert(
            session_id.clone(),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "work" }] },
                { "role": "assistant", "content": [
                    { "type": "step-start", "id": "s1" },
                    { "type": "tool", "tool": "task", "callID": "c1",
                      "state": { "status": "completed",
                        "input": { "description": "RED tests" },
                        "metadata": { "sessionId": "ses_child" } } },
                    { "type": "text", "text": SUMMARY },
                    { "type": "step-finish", "id": "s2", "reason": "stop" }
                ]}
            ]),
        );
    }

    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "review");
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(card["session_running"], json!(false), "card: {card}");
    let live = card["live_child_session_ids"]
        .as_array()
        .unwrap_or_else(|| panic!("live_child_session_ids should be an array: {card}"))
        .clone();
    assert!(live.is_empty(), "no live children after finish: {card}");
}

/// Absent status fields are not a running signal: a tool part with no
/// `state.status` at all must not block the finish transition forever.
#[tokio::test]
async fn unknown_tool_status_does_not_block_finish() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;
    commit_ticket_work(&s, &card_id).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.messages.insert(
            session_id.clone(),
            json!([
                { "role": "user", "content": [{ "type": "text", "text": "work" }] },
                { "role": "assistant", "content": [
                    { "type": "tool", "tool": "bash", "callID": "c1",
                      "state": { "input": { "command": "ls" } } },
                    { "type": "text", "text": SUMMARY }
                ]}
            ]),
        );
    }

    tick_ok(&s).await;
    assert_eq!(card_kind(&s, &card_id).await, "review");
}

/// Child discovery failing (session list errors) must not break the
/// tick or wedge the card: with no positive running signal from the
/// transcript either, the finish transition proceeds.
#[tokio::test]
async fn session_list_failure_does_not_break_tick() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;
    commit_ticket_work(&s, &card_id).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.fail_session_list = true;
    }

    let body = tick_ok(&s).await;
    assert_eq!(
        body["completed"],
        json!(1),
        "tick should complete the card: {body}"
    );
    assert_eq!(card_kind(&s, &card_id).await, "review");
}

/// Drawer Interrupt ends the card's work: every descendant session
/// (children first) must be interrupted upstream, not just the card's
/// own session.
#[tokio::test]
async fn interrupt_aborts_descendant_sessions() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.insert("ses_child".to_owned());
        st.active.insert("ses_grandchild".to_owned());
        st.session_list = json!({ "data": [
            { "id": session_id, "projectID": "oc-1" },
            { "id": "ses_child", "projectID": "oc-1", "parentID": session_id },
            { "id": "ses_grandchild", "projectID": "oc-1", "parentID": "ses_child" }
        ]});
    }

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "interrupt: {body}");
    assert_eq!(card_kind(&s, &card_id).await, "ready");
    assert!(fetch_card_ok(&s, &card_id).await["session_id"].is_null());

    let interrupts = s.fake.lock().expect("fake state lock").interrupts.clone();
    assert!(
        interrupts.contains(&"ses_child".to_owned()),
        "child must be interrupted, got: {interrupts:?}"
    );
    assert!(
        interrupts.contains(&"ses_grandchild".to_owned()),
        "grandchild must be interrupted, got: {interrupts:?}"
    );
    assert!(
        interrupts.contains(&session_id),
        "parent must be interrupted, got: {interrupts:?}"
    );
    let pos = |id: &str| interrupts.iter().position(|x| x == id).expect("present");
    assert!(
        pos("ses_grandchild") < pos("ses_child") && pos("ses_child") < pos(&session_id),
        "descendants must be interrupted before the parent, got: {interrupts:?}"
    );
}

/// Re-dispatch safety: attempt 0 left a dirty ticket worktree behind.
/// Creating attempt 1's worktree must surface the abandoned work on
/// the card (comment naming the file and the prior worktree path)
/// instead of silently orphaning it.
#[tokio::test]
async fn redispatch_warns_about_dirty_prior_worktree() {
    let s = setup().await;
    let (card_id, _session_id) = dispatch_and_accept(&s).await;

    let prior = fetch_card_ok(&s, &card_id).await;
    let prior_dir = prior["worktree_dir"]
        .as_str()
        .expect("attempt 0 should have a worktree_dir")
        .to_owned();
    std::fs::write(Path::new(&prior_dir).join("orphan.txt"), "uncommitted\n")
        .expect("write orphan file into attempt-0 worktree");

    // Interrupt returns the card to Ready with no session, so the next
    // tick redispatches as attempt 1.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "interrupt: {body}");

    let body = tick_ok(&s).await;
    assert_eq!(body["dispatched"], json!(1), "redispatch tick: {body}");

    let card = fetch_card_ok(&s, &card_id).await;
    let new_dir = card["worktree_dir"].as_str().expect("attempt 1 worktree");
    assert_ne!(
        new_dir, prior_dir,
        "attempt 1 must use a fresh worktree: {card}"
    );

    let comments = list_comments_ok(&s, &card_id).await;
    let bodies_joined = comments
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        bodies_joined.contains("orphan.txt"),
        "warning comment should name the dirty file, got:\n{bodies_joined}"
    );
    assert!(
        bodies_joined.contains(&prior_dir),
        "warning comment should name the prior worktree path {prior_dir}, got:\n{bodies_joined}"
    );
}

// ---------------------------------------------------------------------------
// OPENCO-165: stale liveness must be cleared on every transition
// ---------------------------------------------------------------------------

/// A subagent that finishes while the implementer session is still active
/// must have its stored liveness entry cleared on the next tick. The card
/// stays In Progress (the parent is active), so the read path cannot hide
/// the stale child: the coordinator itself must corroborate against the
/// active set / session list and clear the persisted entry.
#[tokio::test]
async fn tick_clears_finished_children_while_parent_still_active() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    // Phase A: parent idle, child active and known in the session list —
    // the coordinator persists the child as a live node.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove(&session_id);
        st.active.insert("ses_child".to_owned());
        st.session_list = json!({ "data": [
            { "id": session_id, "projectID": "oc-1" },
            { "id": "ses_child", "projectID": "oc-1", "parentID": session_id,
              "agent": "tdd-tester" }
        ]});
    }
    tick_ok(&s).await;
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(
        card["live_child_session_ids"],
        json!(["ses_child"]),
        "child should be surfaced as live while active: {card}"
    );
    let stored_before = stored_live_children(&s, &card_id).await;
    assert!(
        stored_before.to_string().contains("ses_child"),
        "coordinator should have persisted the live child, got: {stored_before}"
    );

    // Phase B: the child finishes; the session list still knows it (idle),
    // and the parent is active again so the card must stay In Progress.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.remove("ses_child");
        st.active.insert(session_id.clone());
        // Keep the child listed with parentID: it is known-but-idle, so it
        // must no longer be treated as a live child.
        st.session_list = json!({ "data": [
            { "id": session_id, "projectID": "oc-1" },
            { "id": "ses_child", "projectID": "oc-1", "parentID": session_id,
              "agent": "tdd-tester" }
        ]});
    }
    tick_ok(&s).await;

    assert_eq!(
        card_kind(&s, &card_id).await,
        "in_progress",
        "parent is still active, so the card must not finish to Review"
    );
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(
        card["live_child_session_ids"],
        json!([]),
        "finished child must not be reported live: {card}"
    );
    assert_eq!(
        card["live_session_tree"],
        json!([]),
        "finished child must not appear in the live tree: {card}"
    );
    let stored_after = stored_live_children(&s, &card_id).await;
    assert_eq!(
        stored_after,
        json!([]),
        "tick must clear persisted live children when they finish while the parent is active; \
         stored column was: {stored_after}"
    );
}

/// A human drag out of In Progress (here to Review) must clear the stored
/// liveness entries too, not just rely on the read path hiding them for
/// non-In-Progress cards. Done/Blocked already do this; Review and Ready
/// are the uncovered transition paths.
#[tokio::test]
async fn patch_move_out_of_in_progress_clears_stored_live_children() {
    let s = setup().await;
    let (card_id, session_id) = dispatch_and_accept(&s).await;

    // Control: a freshly accepted card has no stale children.
    assert_eq!(
        stored_live_children(&s, &card_id).await,
        json!([]),
        "fresh in_progress card should have no stored children"
    );

    let stale = json!([{ "id": "ses_stale", "parent_id": session_id,
                         "role": "subagent", "running": true }]);
    set_stored_live_children(&s, &card_id, &stale).await;
    assert_eq!(
        stored_live_children(&s, &card_id).await,
        stale,
        "stale children should be seeded for the move"
    );

    let review_id = list_by_kind(&get_board_ok(&s).await, "review")["id"]
        .as_str()
        .expect("review id")
        .to_owned();
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": review_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to review: {body}");
    assert_eq!(card_kind(&s, &card_id).await, "review");

    // Control: the read path already hides stale children off In Progress.
    let card = fetch_card_ok(&s, &card_id).await;
    assert_eq!(
        card["live_child_session_ids"],
        json!([]),
        "Review cards must not surface stale children: {card}"
    );
    assert_eq!(card["live_session_tree"], json!([]), "card: {card}");

    // The regression: the persisted column must be cleared as well, so a
    // later move back into In Progress cannot resurrect a dead child.
    let stored_after = stored_live_children(&s, &card_id).await;
    assert_eq!(
        stored_after,
        json!([]),
        "leaving in_progress must clear stored live children; persisted column was: {stored_after}"
    );
}
