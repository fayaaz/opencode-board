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

// ---------------------------------------------------------------------------
// Temp dirs / DB (mirroring tests/board.rs, tests/agents.rs)
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-root-{}",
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

fn make_git_dir(dir: &Path) {
    std::fs::create_dir_all(dir.join(".git")).expect(".git dir should be creatable");
}

// ---------------------------------------------------------------------------
// Fake OpenCode server (ephemeral port, shared Arc<Mutex<FakeState>>)
// ---------------------------------------------------------------------------

struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    fail_prompt: bool,
    session_counter: u32,
    worktree_dir: String,
    project_list: Value,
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
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let worktree_dir = {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/worktree {}", body_text(&body)));
        st.worktree_dir.clone()
    };
    Ok(Json(json!({ "directory": worktree_dir, "name": "task-x" })))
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
    Ok(Json(json!({ "id": id })))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/agent {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({})))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/model {}",
            body_text(&body)
        ));
    }
    Ok(Json(json!({})))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let fail = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!(
            "POST /api/session/{id}/prompt {}",
            body_text(&body)
        ));
        st.fail_prompt
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "boom" })),
        ));
    }
    Ok(Json(json!({})))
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
        st.active.remove(&id);
    }
    Ok(Json(json!({})))
}

async fn fake_session_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut ids: Vec<String> = {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/session/active ".to_owned());
        st.active.iter().cloned().collect()
    };
    ids.sort();
    let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id })).collect();
    Ok(Json(json!({ "data": data })))
}

async fn fake_info(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push("GET /api/info ".to_owned());
    }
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

async fn spawn_fake_opencode(worktree_dir: &str) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        calls: Vec::new(),
        active: HashSet::new(),
        fail_prompt: false,
        session_counter: 0,
        worktree_dir: worktree_dir.to_owned(),
        project_list: json!([]),
    }));
    let app = Router::new()
        .route("/api/worktree", post(fake_worktree))
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_session_active))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/{id}/interrupt", post(fake_session_interrupt))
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
// App helpers (mirroring tests/board.rs / tests/agents.rs)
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
    root: PathBuf,
    dir: PathBuf,
    project_id: String,
    fake: Arc<Mutex<FakeState>>,
    worktree_dir: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    make_git_dir(&dir);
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
        dir,
        project_id,
        fake,
        worktree_dir,
    }
}

// ---------------------------------------------------------------------------
// Board / card / agent helpers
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

fn lists(board: &Value) -> &Vec<Value> {
    board["lists"]
        .as_array()
        .expect("board.lists should be an array")
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    lists(board)
        .iter()
        .find(|list| list["kind"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("board should have a {kind} list, got: {board}"))
}

fn list_id_by_kind(board: &Value, kind: &str) -> String {
    list_by_kind(board, kind)["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{kind} list should have a string id, got: {board}"))
        .to_owned()
}

fn card_ids_in_kind(board: &Value, kind: &str) -> Vec<String> {
    let list = list_by_kind(board, kind);
    list["cards"]
        .as_array()
        .expect("list.cards should be an array")
        .iter()
        .map(|card| {
            card.as_str()
                .map(str::to_owned)
                .or_else(|| card["id"].as_str().map(str::to_owned))
                .unwrap_or_else(|| panic!("board card should have an id, got: {card}"))
        })
        .collect()
}

async fn card_kind(app: Router, cookie: &str, project_id: &str, card_id: &str) -> String {
    let board = get_board_ok(app, cookie, project_id).await;
    for list in lists(&board) {
        let kind = list["kind"]
            .as_str()
            .unwrap_or_else(|| panic!("list should have kind, got: {list}"))
            .to_owned();
        if card_ids_in_kind(&board, &kind).contains(&card_id.to_owned()) {
            return kind;
        }
    }
    panic!("card {card_id} not found on board: {board}");
}

async fn fetch_card_ok(app: Router, cookie: &str, card_id: &str) -> Value {
    let (status, _h, body) = get_json(app, &format!("/api/cards/{card_id}"), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get card should succeed, got body: {body}"
    );
    body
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

/// Create a card and PATCH it into the Ready list; returns the card id.
async fn create_ready_card(
    app: Router,
    cookie: &str,
    project_id: &str,
    title: &str,
    description: &str,
) -> String {
    let card = create_card_ok(app.clone(), cookie, project_id, title, description).await;
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();
    let board = get_board_ok(app.clone(), cookie, project_id).await;
    let ready_id = list_id_by_kind(&board, "ready");
    let (status, _h, body) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "moving card to Ready should succeed, got: {body}"
    );
    card_id
}

async fn create_agent_ok(app: Router, cookie: &str, project_id: &str, payload: &Value) -> Value {
    let (status, _h, body) = post_json(
        app,
        &format!("/api/projects/{project_id}/agents"),
        payload,
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create agent should succeed, got: {body}"
    );
    body
}

fn agent_payload(slug: &str, max_concurrent: i64) -> Value {
    json!({
        "slug": slug,
        "description": format!("{slug} description"),
        "provider_id": "opencode-go",
        "model_id": "deepseek-v4.1-flash",
        "variant": "high",
        "permission_preset": "edit",
        "max_concurrent": max_concurrent,
    })
}

fn agent_id_of(agent: &Value) -> String {
    agent["id"]
        .as_str()
        .unwrap_or_else(|| panic!("agent should have a string id, got: {agent}"))
        .to_owned()
}

async fn tick_ok(app: Router, cookie: &str) -> Value {
    let (status, _h, body) =
        post_json(app, "/api/coordinator/tick", &json!({}), Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "tick should succeed, got status {status} body: {body}"
    );
    body
}

/// Drive a just-dispatched card to Review: a tick while its session is
/// still active (accept step: Ready-pending -> in_progress, marks
/// seen-active), then clear fake active and tick again.
async fn drive_to_review(s: &Setup, card_id: &str) {
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "ready",
        "card should be Ready-pending before driving to review"
    );
    // Tick while session still active in fake -> accepts into in_progress
    // (and marks session seen-active); completes nothing.
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["completed"], json!(0),
        "tick while session active should complete nothing, got: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "in_progress",
        "card should be in_progress after acceptance tick"
    );
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.clear();
    }
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(
        body["completed"], json!(1),
        "tick after session disappears should complete 1, got: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, card_id).await,
        "review",
        "card should be in Review after seen-active session disappears"
    );
}

fn fake_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").calls.clone()
}

fn session_create_count(fake: &Arc<Mutex<FakeState>>) -> usize {
    fake_calls(fake)
        .iter()
        .filter(|c| c.starts_with("POST /api/session "))
        .count()
}

fn any_call_contains(fake: &Arc<Mutex<FakeState>>, needles: &[&str]) -> bool {
    fake_calls(fake)
        .iter()
        .any(|call| needles.iter().all(|n| call.contains(n)))
}

fn assert_any_call_contains(fake: &Arc<Mutex<FakeState>>, needles: &[&str], what: &str) {
    let calls = fake_calls(fake);
    assert!(
        any_call_contains(fake, needles),
        "expected a fake call containing {needles:?} ({what}), got calls: {calls:?}"
    );
}

// ---------------------------------------------------------------------------
// 1. Dispatch happy path (+ unauthenticated tick)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dispatch_happy_path() {
    let s = setup().await;

    // Unauthenticated tick -> 401.
    let (status, _h, _body) = post_json(s.app.clone(), "/api/coordinator/tick", &json!({}), None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated tick should be 401"
    );

    let agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &json!({
            "slug": "fast-coder",
            "description": "Fast coder",
            "provider_id": "opencode-go",
            "model_id": "deepseek-v4.1-flash",
            "variant": "high",
            "max_concurrent": 2,
        }),
    )
    .await;
    let agent_id = agent_id_of(&agent);

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fix the parser",
        "Handle empty input",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["completed"], json!(0), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    let session_id = card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("dispatched card should have a session_id, got: {card}"))
        .to_owned();
    assert!(
        session_id.starts_with("ses_"),
        "session_id should start with ses_, got: {card}"
    );
    assert_eq!(card["agent_id"], json!(agent_id), "card: {card}");
    assert_eq!(card["attempts"], json!(1), "card: {card}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should stay Ready (pending acceptance) after dispatch"
    );

    // Session created in the project directory.
    assert_any_call_contains(
        &s.fake,
        &["POST /api/session ", &s.dir.display().to_string()],
        "session creation with project directory",
    );
    // Agent selected.
    assert_any_call_contains(
        &s.fake,
        &["/agent", "fast-coder"],
        "agent assignment to fast-coder slug",
    );
    // Model switched with provider, model and variant.
    assert_any_call_contains(
        &s.fake,
        &["/model", "opencode-go", "deepseek-v4.1-flash", "high"],
        "model switch",
    );
    // Prompt contains card title and description.
    assert_any_call_contains(
        &s.fake,
        &["/prompt", "Fix the parser"],
        "prompt containing card title",
    );
    assert_any_call_contains(
        &s.fake,
        &["/prompt", "Handle empty input"],
        "prompt containing card description",
    );
}

// ---------------------------------------------------------------------------
// 2. Second tick while active: no redispatch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn second_tick_while_active_no_redispatch() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Fix the parser",
        "Handle empty input",
    )
    .await;

    let first = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(first["dispatched"], json!(1), "first tick: {first}");
    assert_eq!(session_create_count(&s.fake), 1, "one session after first tick");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should be Ready-pending after dispatch tick"
    );

    // Second tick: fake session is active -> reconcile accepts it into
    // in_progress; no redispatch.
    let second = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(second["dispatched"], json!(0), "second tick: {second}");
    assert_eq!(
        session_create_count(&s.fake),
        1,
        "no second session should be created while first is active; calls: {:?}",
        fake_calls(&s.fake)
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should still be in_progress"
    );
}

// ---------------------------------------------------------------------------
// 3. Completion moves to Review after seen-active
// ---------------------------------------------------------------------------

#[tokio::test]
async fn completion_moves_to_review_after_seen_active() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Finish me",
        "Do work then finish",
    )
    .await;

    let dispatch = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(dispatch["dispatched"], json!(1), "dispatch tick: {dispatch}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should be Ready-pending after dispatch tick"
    );

    // Tick 2: session still active in fake -> accepted into in_progress,
    // completed 0.
    let tick2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick2["completed"], json!(0), "tick2: {tick2}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should remain in_progress while session is active"
    );

    // Remove session from fake's active set, then tick 3 -> completed 1, Review.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.active.clear();
    }
    let tick3 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(tick3["completed"], json!(1), "tick3: {tick3}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "review",
        "card should move to Review after seen-active session disappears"
    );
}

// ---------------------------------------------------------------------------
// 4. Approve from Review to Done; wrong list -> 400
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approve_from_review_to_done_and_approve_wrong_list_400() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Approve me",
        "Please review",
    )
    .await;

    // Approve from Ready (wrong list) -> 400.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "approve from Ready should be 400, got body: {body}"
    );

    let dispatch = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(dispatch["dispatched"], json!(1), "dispatch: {dispatch}");
    drive_to_review(&s, &card_id).await;

    let done_board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    let done_list_id = list_id_by_kind(&done_board, "done");

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "approve from Review should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "approve body: {body}");
    assert_eq!(body["list_id"], json!(done_list_id), "approve body: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "done",
        "card should be in Done after approve"
    );
}

// ---------------------------------------------------------------------------
// 5. Request-changes re-prompts back to in_progress; wrong list / empty -> 400
// ---------------------------------------------------------------------------

#[tokio::test]
async fn request_changes_reprompts_and_back_to_in_progress() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;

    // A backlog card: request-changes -> 400.
    let backlog_card =
        create_card_ok(s.app.clone(), &s.cookie, &s.project_id, "Backlog card", "").await;
    let backlog_id = backlog_card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {backlog_card}"))
        .to_owned();
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{backlog_id}/request-changes"),
        &json!({ "feedback": "do it differently" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "request-changes from Backlog should be 400, got body: {body}"
    );

    // Dispatch a card and drive it to Review.
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Changes please",
        "First attempt",
    )
    .await;
    let dispatch = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(dispatch["dispatched"], json!(1), "dispatch: {dispatch}");
    drive_to_review(&s, &card_id).await;

    // Empty feedback -> 400, card stays in Review.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "empty feedback should be 400, got body: {body}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "review",
        "card should stay in Review after empty feedback"
    );

    // Valid feedback -> 200, back to in_progress, fake recorded a new prompt.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/request-changes"),
        &json!({ "feedback": "Please handle the edge case" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "request-changes from Review should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "request-changes body: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should be back in_progress after request-changes"
    );
    assert_any_call_contains(
        &s.fake,
        &["/prompt", "Please handle the edge case"],
        "re-prompt with feedback text",
    );
}

// ---------------------------------------------------------------------------
// 6. Prompt failure blocks card; retry clears error; redispatch succeeds
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prompt_failure_blocks_card() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Will fail",
        "Prompt will boom",
    )
    .await;

    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt = true;
    }
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["failed"], json!(1), "tick body: {body}");
    assert_eq!(body["dispatched"], json!(0), "tick body: {body}");

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "blocked",
        "card should be Blocked after prompt failure"
    );
    // attempts incremented only on successful prompt.
    assert_eq!(card["attempts"], json!(0), "card after failure: {card}");
    let last_error = card["last_error"]
        .as_str()
        .unwrap_or_else(|| panic!("blocked card should have last_error, got: {card}"))
        .to_owned();
    assert!(
        last_error.contains("boom") || last_error.contains("500"),
        "last_error should mention boom/500, got: {last_error}"
    );

    // Retry -> Ready, last_error cleared, session_id cleared.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/retry"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "retry from Blocked should succeed, got body: {body}"
    );
    assert!(body["last_error"].is_null(), "retry body last_error should be null: {body}");
    assert!(body["session_id"].is_null(), "retry body session_id should be null: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should be back in Ready after retry"
    );

    // Fail flag off; tick dispatches successfully, attempts now 1.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.fail_prompt = false;
    }
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick after retry: {body}");
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(card["attempts"], json!(1), "card after successful retry dispatch: {card}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should be Ready-pending after successful retry dispatch"
    );
}

// ---------------------------------------------------------------------------
// 7. Pinned agent preferred
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pinned_agent_preferred() {
    let s = setup().await;
    let a1 = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("first-coder", 2),
    )
    .await;
    let a2 = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("pinned-coder", 2),
    )
    .await;
    let a2_id = agent_id_of(&a2);
    let _ = agent_id_of(&a1);

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Pinned work",
        "Use pinned-coder",
    )
    .await;
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "pinned_agent_id": a2_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pinning card should succeed, got: {body}");

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick: {body}");

    assert_any_call_contains(
        &s.fake,
        &["/agent", "pinned-coder"],
        "pinned agent slug assignment",
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(card["agent_id"], json!(a2_id), "card: {card}");
}

// ---------------------------------------------------------------------------
// 8. Concurrency cap
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrency_cap() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("solo-coder", 1),
    )
    .await;

    let mut card_ids = Vec::new();
    for title in ["Cap one", "Cap two", "Cap three"] {
        card_ids.push(
            create_ready_card(s.app.clone(), &s.cookie, &s.project_id, title, "capped work")
                .await,
        );
    }

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick: {body}");

    // After dispatch tick the dispatched card is Ready-pending (session_id
    // set), not yet in_progress; the other two are Ready with no session.
    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        card_ids_in_kind(&board, "in_progress").len(),
        0,
        "no card should be in_progress before acceptance, board: {board}"
    );
    assert_eq!(
        card_ids_in_kind(&board, "ready").len(),
        3,
        "all three cards should be in Ready after dispatch tick, board: {board}"
    );
    let mut pending = 0usize;
    let mut undispatched = 0usize;
    for id in &card_ids {
        assert!(
            card_ids_in_kind(&board, "ready").contains(id),
            "card {id} should be ready after dispatch tick, board: {board}"
        );
        let card = fetch_card_ok(s.app.clone(), &s.cookie, id).await;
        if card["session_id"].is_null() {
            undispatched += 1;
        } else {
            pending += 1;
        }
    }
    assert_eq!(pending, 1, "exactly one card should be Ready-pending (session_id set)");
    assert_eq!(undispatched, 2, "two cards should be Ready with no session at cap");

    // Second tick dispatches 0 (cap reached; pending card may accept).
    let body2 = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body2["dispatched"], json!(0), "second tick: {body2}");
}

// ---------------------------------------------------------------------------
// 9. Builtin fallback when no custom agents
// ---------------------------------------------------------------------------

#[tokio::test]
async fn builtin_fallback_no_custom_agents() {
    let s = setup().await;
    // Deliberately no agents created for this project.

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Builtin work",
        "No custom agents exist",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick: {body}");

    assert_any_call_contains(&s.fake, &["/agent", "\"build\""], "builtin build agent");
    let calls = fake_calls(&s.fake);
    assert!(
        !calls.iter().any(|c| c.contains("/model")),
        "builtin fallback should not switch model, calls: {calls:?}"
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(card["agent_id"].is_null(), "builtin card agent_id should be null: {card}");
    let session_id = card["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("builtin-dispatched card should have session_id: {card}"));
    assert!(session_id.starts_with("ses_"), "card: {card}");
    assert_eq!(card["attempts"], json!(1), "card: {card}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "builtin-dispatched card should be Ready-pending after dispatch"
    );
}

// ---------------------------------------------------------------------------
// 10. Worktree used for synced project (opencode_project_id non-null)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn worktree_used_for_synced_project() {
    let s = setup().await;

    // Make fake /api/project return this project's dir with an OC id, then sync
    // so the project row gains opencode_project_id.
    {
        let mut st = s.fake.lock().expect("fake state lock");
        st.project_list = json!([
            { "id": "oc-alpha-1", "canonical": s.dir.display().to_string() }
        ]);
    }
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/projects/sync",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sync should succeed, got: {body}");

    let board = get_board_ok(s.app.clone(), &s.cookie, &s.project_id).await;
    assert_eq!(
        board["project"]["opencode_project_id"],
        json!("oc-alpha-1"),
        "synced project should carry opencode_project_id, board project: {}",
        board["project"]
    );

    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Worktree work",
        "Runs in a worktree",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "tick: {body}");

    assert_any_call_contains(
        &s.fake,
        &["POST /api/worktree", "oc-alpha-1"],
        "worktree creation with projectID",
    );
    assert_any_call_contains(
        &s.fake,
        &["POST /api/session ", &s.worktree_dir],
        "session created in worktree directory",
    );

    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert_eq!(
        card["worktree_dir"],
        json!(s.worktree_dir),
        "card worktree_dir should be the fake worktree dir: {card}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should be Ready-pending after dispatch"
    );
    let _ = &s.root;
}

// ---------------------------------------------------------------------------
// 11. Interrupt returns to Ready
// ---------------------------------------------------------------------------

#[tokio::test]
async fn interrupt_returns_to_ready() {
    let s = setup().await;
    let _agent = create_agent_ok(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        &agent_payload("fast-coder", 2),
    )
    .await;
    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Interrupt me",
        "Stop the session",
    )
    .await;

    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["dispatched"], json!(1), "dispatch tick: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should be Ready-pending after dispatch tick"
    );

    // Extra tick accepts the active fake session into in_progress.
    let body = tick_ok(s.app.clone(), &s.cookie).await;
    assert_eq!(body["accepted"], json!(1), "accept tick: {body}");
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "in_progress",
        "card should be in_progress after acceptance tick"
    );

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "interrupt of in_progress card should succeed, got body: {body}"
    );
    assert_eq!(body["id"], json!(card_id), "interrupt body: {body}");
    assert!(
        body["session_id"].is_null(),
        "interrupt should clear session_id, got body: {body}"
    );
    assert!(
        body["agent_id"].is_null(),
        "interrupt should clear agent_id, got body: {body}"
    );
    let card = fetch_card_ok(s.app.clone(), &s.cookie, &card_id).await;
    assert!(
        card["session_id"].is_null(),
        "card session_id should be null after interrupt, got: {card}"
    );
    assert_eq!(
        card_kind(s.app.clone(), &s.cookie, &s.project_id, &card_id).await,
        "ready",
        "card should return to Ready after interrupt"
    );
    assert_any_call_contains(&s.fake, &["/interrupt"], "upstream interrupt call");

    // Interrupting again (now Ready) -> 400.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/interrupt"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "interrupt from Ready should be 400, got body: {body}"
    );
}

// ---------------------------------------------------------------------------
// 12. Retry from non-Blocked -> 400; approve unknown card -> 404
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retry_from_non_blocked_400() {
    let s = setup().await;

    let card_id = create_ready_card(
        s.app.clone(),
        &s.cookie,
        &s.project_id,
        "Not blocked",
        "Retry should be rejected",
    )
    .await;

    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/retry"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "retry from Ready (non-Blocked) should be 400, got body: {body}"
    );

    let unknown_id = Uuid::new_v4().to_string();
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{unknown_id}/approve"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "approve unknown card should be 404");
}
