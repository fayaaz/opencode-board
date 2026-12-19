//! Column rename / display-reorder, collapsible column rails, the drawer
//! description Preview tab (regression), and the animated running-card
//! border.
//!
//! - Rename/reorder are display-only: `PATCH /api/lists/{id}` may change
//!   `name` and `position`, never `kind`, so coordinator semantics keyed on
//!   kind keep working. API tokens are not allowlisted for this route.
//! - Collapse is a per-browser display preference persisted in
//!   `localStorage` (column gets the `column-collapsed` class).
//! - Cards whose session is running carry `session_running: true` in card
//!   JSON (session assigned and the card sits in the `in_progress` list)
//!   and render with the `card-running` class; the CSS animation is
//!   disabled (static accent border instead) under
//!   `prefers-reduced-motion`.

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
        "opencode-board-board-columns-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-board-columns-root-{}",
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
// Minimal fake OpenCode (session ses_1 is always reported running)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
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

async fn fake_active() -> Json<Value> {
    Json(json!({ "data": { "ses_1": { "type": "running" } } }))
}

async fn spawn_fake_opencode() -> String {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/active", get(fake_active))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_ok))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://127.0.0.1:{}", addr.port())
}

// ---------------------------------------------------------------------------
// App helpers (mirroring tests/board.rs / tests/checklist.rs)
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
    project_id: String,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let fake_url = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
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
    }
}

async fn get_board_ok(s: &Setup) -> Value {
    let (status, _h, board) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/board", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get board: {board}");
    board
}

fn lists_of(board: &Value) -> &Vec<Value> {
    board["lists"].as_array().expect("board lists")
}

fn list_by_kind<'a>(board: &'a Value, kind: &str) -> &'a Value {
    lists_of(board)
        .iter()
        .find(|list| list["kind"] == kind)
        .unwrap_or_else(|| panic!("list with kind {kind} in {board}"))
}

fn board_kinds_in_order(board: &Value) -> Vec<String> {
    lists_of(board)
        .iter()
        .map(|list| list["kind"].as_str().expect("list kind").to_owned())
        .collect()
}

async fn create_card_ok(s: &Setup, title: &str) -> Value {
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/cards",
        &json!({ "project_id": s.project_id, "title": title }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body
}

async fn get_card_ok(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "get card: {body}");
    body
}

// ---------------------------------------------------------------------------
// Rename: display name only, kind (and thus coordinator semantics) unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rename_list_changes_display_name_only_kind_unchanged() {
    let s = setup().await;
    let board = get_board_ok(&s).await;
    let ready = list_by_kind(&board, "ready").clone();
    let ready_id = ready["id"].as_str().expect("ready id").to_owned();
    let ready_position = ready["position"].as_f64().expect("ready position");

    // A `kind` field in the payload must be ignored (display-only rename).
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/lists/{ready_id}"),
        &json!({ "name": "  Queued  ", "kind": "done" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "rename list: {body}");
    assert_eq!(body["id"], json!(ready_id));
    assert_eq!(body["name"], json!("Queued"), "name is trimmed: {body}");
    assert_eq!(body["kind"], json!("ready"), "kind must not change: {body}");
    assert_eq!(body["position"], json!(ready_position));

    // The project board shows the new display name, same kind/order.
    let board = get_board_ok(&s).await;
    let renamed = list_by_kind(&board, "ready");
    assert_eq!(renamed["name"], json!("Queued"));
    assert_eq!(renamed["id"], json!(ready_id));
    assert_eq!(
        board_kinds_in_order(&board),
        [
            "backlog",
            "ready",
            "in_progress",
            "review",
            "done",
            "blocked"
        ]
    );

    // The grouped All-projects board also surfaces the renamed display name.
    let (status, _h, all) = get_json(s.app.clone(), "/api/board", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "all-projects board: {all}");
    let ready_group = all["lists"]
        .as_array()
        .expect("grouped lists")
        .iter()
        .find(|list| list["kind"] == "ready")
        .expect("ready group");
    assert_eq!(
        ready_group["name"],
        json!("Queued"),
        "grouped: {ready_group}"
    );

    // Coordinator semantics key on kind: a card moved to the renamed list
    // still resolves by kind `ready`.
    let card = create_card_ok(&s, "Still dispatches").await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let (status, _h, moved) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "ready" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move by kind: {moved}");
    assert_eq!(moved["list_id"], json!(ready_id));
    assert_eq!(moved["list_kind"], json!("ready"));
}

#[tokio::test]
async fn rename_list_rejects_empty_unknown_and_unauthenticated() {
    let s = setup().await;
    let board = get_board_ok(&s).await;
    let ready_id = list_by_kind(&board, "ready")["id"]
        .as_str()
        .expect("ready id")
        .to_owned();

    for payload in [
        json!({ "name": "   " }),
        json!({ "name": "" }),
        json!({ "name": 123 }),
        json!({}),
        json!({ "position": "left" }),
    ] {
        let (status, _h, body) = patch_json(
            s.app.clone(),
            &format!("/api/lists/{ready_id}"),
            &payload,
            Some(&s.cookie),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "payload {payload} should be 400, got {body}"
        );
    }

    let unknown = Uuid::new_v4().to_string();
    let (status, _h, _body) = patch_json(
        s.app.clone(),
        &format!("/api/lists/{unknown}"),
        &json!({ "name": "Nope" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown list");

    let (status, _h, _body) = patch_json(
        s.app.clone(),
        &format!("/api/lists/{ready_id}"),
        &json!({ "name": "Nope" }),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "unauthenticated rename");

    // None of the failed attempts changed the stored name.
    let board = get_board_ok(&s).await;
    assert_eq!(list_by_kind(&board, "ready")["name"], json!("Ready"));
}

// ---------------------------------------------------------------------------
// Reorder: display order follows list position
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reorder_list_via_position_changes_display_order() {
    let s = setup().await;
    let board = get_board_ok(&s).await;
    let backlog = list_by_kind(&board, "backlog").clone();
    let backlog_id = backlog["id"].as_str().expect("backlog id").to_owned();
    assert_eq!(backlog["position"], json!(0.0));

    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/lists/{backlog_id}"),
        &json!({ "position": 2.5 }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "reorder list: {body}");
    assert_eq!(body["position"], json!(2.5));
    assert_eq!(body["kind"], json!("backlog"), "kind unchanged: {body}");
    assert_eq!(body["name"], json!("Backlog"), "name unchanged: {body}");

    let board = get_board_ok(&s).await;
    assert_eq!(
        board_kinds_in_order(&board),
        [
            "ready",
            "in_progress",
            "backlog",
            "review",
            "done",
            "blocked"
        ],
        "board order should follow list position"
    );
    assert_eq!(list_by_kind(&board, "backlog")["position"], json!(2.5));
}

// ---------------------------------------------------------------------------
// session_running: present on every card, true only while in_progress
// with a session assigned
// ---------------------------------------------------------------------------

#[tokio::test]
async fn card_json_session_running_tracks_in_progress_session() {
    let s = setup().await;
    let card = create_card_ok(&s, "Running task").await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    assert_eq!(
        card["session_running"],
        json!(false),
        "fresh backlog card is not running: {card}"
    );

    // Move to Ready and dispatch (fake session ses_1). The card stays in
    // Ready pending acceptance, so it is not running yet.
    let ready_id = list_by_kind(&get_board_ok(&s).await, "ready")["id"]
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
    assert_eq!(status, StatusCode::OK, "move to Ready: {body}");

    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick dispatch: {body}");
    assert_eq!(body["dispatched"], json!(1), "tick should dispatch: {body}");

    let pending = get_card_ok(&s, &card_id).await;
    assert_eq!(
        pending["session_id"],
        json!("ses_1"),
        "dispatched: {pending}"
    );
    assert_eq!(
        pending["session_running"],
        json!(false),
        "ready-pending-acceptance is not running yet: {pending}"
    );

    // Next tick: the session is active, so the coordinator accepts the
    // card into In Progress — now its session is running.
    let (status, _h, body) = post_json(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "tick accept: {body}");

    let running = get_card_ok(&s, &card_id).await;
    assert_eq!(
        running["list_kind"],
        json!("in_progress"),
        "accepted: {running}"
    );
    assert_eq!(
        running["session_running"],
        json!(true),
        "in-progress card with a session is running: {running}"
    );

    // The board payload (what the card face renders from) carries it too.
    let board = get_board_ok(&s).await;
    let on_board = lists_of(&board)
        .iter()
        .flat_map(|list| list["cards"].as_array().cloned().unwrap_or_default())
        .find(|c| c["id"] == card_id)
        .expect("card on board");
    assert_eq!(
        on_board["session_running"],
        json!(true),
        "on board: {on_board}"
    );

    // Once the card leaves In Progress (session finished -> Review), the
    // running flag clears even though session_id is still recorded.
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        &json!({ "list_kind": "review" }),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move to Review: {body}");
    assert_eq!(body["session_running"], json!(false), "review: {body}");
    let fetched = get_card_ok(&s, &card_id).await;
    assert_eq!(
        fetched["session_running"],
        json!(false),
        "fetched: {fetched}"
    );
}

// ---------------------------------------------------------------------------
// Static frontend contracts (fetched unauthenticated, like tests/ui_theme.rs)
// ---------------------------------------------------------------------------

async fn get_text_unauthenticated(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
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
async fn static_assets_have_column_controls_preview_and_running_card() {
    let mut config = Config::for_test(&temp_database_url());
    let app = build_app(config).await.expect("build_app should succeed");

    // Column header controls: collapse (persisted), rename, reorder.
    let js = get_text_unauthenticated(app.clone(), "/app.js").await;
    assert_contains_all(
        "GET /app.js",
        &js,
        &[
            "column-collapse-btn",
            "column-rename-btn",
            "column-move-left-btn",
            "column-move-right-btn",
            "column-count",
            "column-collapsed",
            "collapsedColumnIds",
            "setColumnCollapsed",
            "localStorage",
            "/api/lists/",
            "card-running",
            "session_running",
            "running-badge",
        ],
    );

    // Description Preview tab (drawer editor) regression contract.
    let html = get_text_unauthenticated(app.clone(), "/").await;
    assert_contains_all(
        "GET /",
        &html,
        &[
            r#"id="drawer-description-preview-tab""#,
            r#"id="drawer-description-write-tab""#,
            r#"id="drawer-description-preview""#,
            r#"id="drawer-description""#,
        ],
    );
    assert_contains_all(
        "GET /app.js (preview)",
        &js,
        &[
            "setDescriptionEditorMode",
            "renderDescriptionPreview",
            "markdownLite",
        ],
    );

    // CSS: collapsed rail + animated running border, disabled (static
    // accent border) under prefers-reduced-motion.
    let css = get_text_unauthenticated(app, "/style.css").await;
    assert_contains_all(
        "GET /style.css",
        &css,
        &[
            ".column-collapsed",
            ".card-running",
            "@keyframes card-running-pulse",
            "card-running-pulse",
        ],
    );
    let reduced_start = css
        .find("@media (prefers-reduced-motion")
        .expect("reduced-motion media query should exist");
    let reduced = &css[reduced_start..];
    assert!(
        reduced.contains(".card-running") && reduced.contains("animation: none"),
        "reduced-motion block should disable the card-running animation, got: {reduced}"
    );
}
