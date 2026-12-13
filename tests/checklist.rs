//! Markdown checklists in card descriptions: `- [ ]` / `- [x]` task lists.
//!
//! Covers server-side checklist progress on card JSON, the checklist
//! toggle endpoint persisting back into the saved Markdown, the dispatch
//! prompt instructing the agent to tick items off, and the static
//! Write/Preview drawer-editor contract in the frontend assets.

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-checklist-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-checklist-root-{}",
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
// Minimal fake OpenCode (for the dispatch-prompt tests)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    prompts: Vec<String>,
    session_counter: u32,
}

async fn fake_create_session(State(state): State<Arc<Mutex<FakeState>>>) -> Json<Value> {
    let id = {
        let mut st = state.lock().expect("fake state lock");
        st.session_counter += 1;
        format!("ses_{}", st.session_counter)
    };
    Json(json!({ "id": id }))
}

async fn fake_ok() -> Json<Value> {
    Json(json!({}))
}

async fn fake_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    state
        .lock()
        .expect("fake state lock")
        .prompts
        .push(text);
    Json(json!({}))
}

async fn fake_active() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_prompt))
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
// App helpers (mirroring tests/board.rs)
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
        Some(payload) => Body::from(
            serde_json::to_string(payload).expect("payload should serialize"),
        ),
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
    config.project_roots = vec![root];
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, _body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap should succeed");
    let cookie = session_cookie_pair(&headers);

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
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

async fn create_card_ok(s: &Setup, title: &str, description: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({
            "project_id": s.project_id,
            "title": title,
            "description": description,
        }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body
}

async fn get_card_ok(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) =
        get_json(s.app.clone(), &format!("/api/cards/{card_id}"), Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

async fn ready_list_id(s: &Setup) -> String {
    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get board: {board}");
    board["lists"]
        .as_array()
        .expect("board lists")
        .iter()
        .find(|list| list["kind"] == "ready")
        .expect("ready list")["id"]
        .as_str()
        .expect("ready list id")
        .to_owned()
}

// ---------------------------------------------------------------------------
// Checklist progress on card JSON
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_json_includes_checklist_progress() {
    let s = setup().await;
    let card = create_card_ok(
        &s,
        "Task",
        "Intro\n- [ ] first\n- [x] second\n- [X] third\nplain\n- not a task\n  - [ ] nested",
    )
    .await;

    assert_eq!(card["checklist_done"], json!(2), "card: {card}");
    assert_eq!(card["checklist_total"], json!(4), "card: {card}");
    assert_eq!(card["checklist"]["done"], json!(2));
    assert_eq!(card["checklist"]["total"], json!(4));
    assert_eq!(card["checklist_progress"]["done"], json!(2));
    assert_eq!(card["checklist_progress"]["total"], json!(4));
    let items = card["checklist"]["items"]
        .as_array()
        .expect("checklist items should be an array");
    assert_eq!(items.len(), 4, "items: {items:?}");
    assert_eq!(items[0]["index"], json!(0));
    assert_eq!(items[0]["text"], "first");
    assert_eq!(items[0]["checked"], json!(false));
    assert_eq!(items[1]["checked"], json!(true));
    assert_eq!(items[2]["checked"], json!(true));
    assert_eq!(
        items[3]["text"], "nested",
        "indented items should be counted, got: {items:?}"
    );

    // The board payload (what the card face renders from) carries it too.
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let on_board = board["lists"]
        .as_array()
        .expect("lists")
        .iter()
        .flat_map(|list| list["cards"].as_array().cloned().unwrap_or_default())
        .find(|c| c["id"] == card_id)
        .expect("card on board");
    assert_eq!(on_board["checklist_done"], json!(2));
    assert_eq!(on_board["checklist_total"], json!(4));
}

#[tokio::test]
async fn checklist_ignores_fenced_code_and_plain_bullets() {
    let s = setup().await;
    let card = create_card_ok(
        &s,
        "Code",
        "```\n- [x] in code\n```\n- [ ] real\n- plain bullet\n* [x] star",
    )
    .await;
    assert_eq!(card["checklist_done"], json!(1), "card: {card}");
    assert_eq!(card["checklist_total"], json!(2), "card: {card}");
}

#[tokio::test]
async fn card_without_checklist_has_zero_progress() {
    let s = setup().await;
    let card = create_card_ok(&s, "Plain", "just text\n- a bullet").await;
    assert_eq!(card["checklist_done"], json!(0));
    assert_eq!(card["checklist_total"], json!(0));
    assert_eq!(card["checklist"]["items"], json!([]));
}

// ---------------------------------------------------------------------------
// Toggle endpoint persists into saved Markdown
// ---------------------------------------------------------------------------

#[tokio::test]
async fn toggle_checklist_item_persists_back_into_markdown() {
    let s = setup().await;
    let card = create_card_ok(&s, "Task", "- [ ] first\n- [ ] second\n- [x] third").await;
    let card_id = card["id"].as_str().expect("card id").to_owned();

    // Tick the first item on.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/checklist/toggle"),
        &json!({ "index": 0, "checked": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "toggle on: {body}");
    assert_eq!(body["description"], "- [x] first\n- [ ] second\n- [x] third");
    assert_eq!(body["checklist_done"], json!(2));
    assert_eq!(body["checklist_total"], json!(3));

    // Tick the third item back off.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/checklist/toggle"),
        &json!({ "index": 2, "checked": false }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "toggle off: {body}");
    assert_eq!(body["description"], "- [x] first\n- [ ] second\n- [ ] third");

    // Omitting `checked` flips the current state.
    let (status, _h, body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/checklist/toggle"),
        &json!({ "index": 1 }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "toggle flip: {body}");
    assert_eq!(body["description"], "- [x] first\n- [x] second\n- [ ] third");
    assert_eq!(body["checklist_done"], json!(2));

    // Persisted in the stored Markdown, not just the response.
    let fetched = get_card_ok(&s, &card_id).await;
    assert_eq!(
        fetched["description"],
        "- [x] first\n- [x] second\n- [ ] third"
    );
}

#[tokio::test]
async fn toggle_checklist_item_errors() {
    let s = setup().await;
    let card = create_card_ok(&s, "Task", "- [ ] only").await;
    let card_id = card["id"].as_str().expect("card id").to_owned();

    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/checklist/toggle"),
        &json!({ "index": 5, "checked": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "out-of-range index");

    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/checklist/toggle"),
        &json!({ "checked": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing index");

    let unknown = Uuid::new_v4().to_string();
    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{unknown}/checklist/toggle"),
        &json!({ "index": 0, "checked": true }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown card");

    let (status, _h, _body) = post_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}/checklist/toggle"),
        &json!({ "index": 0, "checked": true }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "unauthenticated");

    // Failed toggles must not have changed the description.
    let fetched = get_card_ok(&s, &card_id).await;
    assert_eq!(fetched["description"], "- [ ] only");
}

// ---------------------------------------------------------------------------
// Dispatch prompt instructs the agent to tick items off
// ---------------------------------------------------------------------------

async fn dispatch_ready_card(s: &Setup, description: &str) -> String {
    let card = create_card_ok(s, "Dispatch me", description).await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let ready_id = ready_list_id(s).await;
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_id": ready_id }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to Ready: {body}");

    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick: {body}");
    assert_eq!(body["dispatched"], json!(1), "tick should dispatch: {body}");

    let prompts = s.fake.lock().expect("fake state lock").prompts.clone();
    assert_eq!(prompts.len(), 1, "expected one dispatch prompt");
    prompts[0].clone()
}

#[tokio::test]
async fn dispatch_prompt_instructs_agent_to_tick_checklist_off() {
    let s = setup().await;
    let prompt = dispatch_ready_card(&s, "- [x] done\n- [ ] second\n- [ ] third").await;

    assert!(
        prompt.contains("1/3"),
        "prompt should state checklist progress, got: {prompt}"
    );
    assert!(
        prompt.contains("tick"),
        "prompt should instruct ticking items off, got: {prompt}"
    );
    assert!(
        prompt.contains("- [x]"),
        "prompt should reference `- [x]`, got: {prompt}"
    );
    assert!(
        prompt.contains("board update"),
        "prompt should mention the `board update` CLI, got: {prompt}"
    );
    assert!(
        prompt.contains("session prompt follow-up") || prompt.contains("follow-up"),
        "prompt should mention the session follow-up fallback, got: {prompt}"
    );
}

#[tokio::test]
async fn dispatch_prompt_without_checklist_has_no_tick_instruction() {
    let s = setup().await;
    let prompt = dispatch_ready_card(&s, "plain description, no tasks").await;
    assert!(
        !prompt.contains("tick it off"),
        "no checklist => no tick instruction expected, got: {prompt}"
    );
}

// ---------------------------------------------------------------------------
// Static frontend contract (drawer Write/Preview editor + card face)
// ---------------------------------------------------------------------------

async fn get_text(uri: &str) -> String {
    let s = setup().await;
    let (status, _h, bytes) = send(
        s.app,
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request should build"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "GET {uri} should be 200");
    String::from_utf8_lossy(&bytes).into_owned()
}

fn assert_contains_all(context: &str, body: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all substrings; missing: {missing:?}"
    );
}

#[tokio::test]
async fn index_html_has_description_write_preview_tabs() {
    let body = get_text("/").await;
    assert_contains_all(
        "GET /",
        &body,
        &[
            r#"id="drawer-description-preview""#,
            r#"id="drawer-description-write-tab""#,
            r#"id="drawer-description-preview-tab""#,
            "Write",
            "Preview",
            r#"id="drawer-description""#,
        ],
    );
}

#[tokio::test]
async fn app_js_renders_clickable_checklist_preview() {
    let body = get_text("/app.js").await;
    assert_contains_all(
        "GET /app.js",
        &body,
        &[
            "checklistProgress",
            "cardChecklistProgress",
            "checklist-progress",
            "checklist-checkbox",
            "data-checklist-index",
            "renderDescriptionPreview",
            "setDescriptionEditorMode",
            "toggleChecklistItem",
            "interactiveChecklist",
            "/checklist/toggle",
            "markdownLite",
        ],
    );
    // markdownLite must escape HTML before producing any markup.
    let start = body
        .find("function markdownLite")
        .expect("markdownLite should be defined in app.js");
    let escaped = body[start..]
        .find("escapeHtml")
        .expect("markdownLite should escape HTML");
    let markup = body[start..]
        .find("<h4>")
        .expect("markdownLite should render headings");
    assert!(
        escaped < markup,
        "markdownLite should call escapeHtml before emitting markup"
    );
}

#[tokio::test]
async fn css_styles_checklist_and_description_preview() {
    let body = get_text("/style.css").await;
    assert_contains_all(
        "GET /style.css",
        &body,
        &[
            ".checklist-progress",
            ".description-preview",
            ".description-editor-tabs",
            ".checklist-checkbox",
            ".task-list-item",
        ],
    );
}
