//! Board search + label/agent filters and the All-projects view.
//!
//! Contract:
//! - Static UI (`/`, `/app.js`, `/style.css`) exposes a board search input,
//!   label filter chips, an assigned-agent filter, a clear-filters button and
//!   an "All projects" entry point; filtering is done client-side
//!   (`cardMatchesFilters`), and filters are announced/cleared before a drag
//!   so a filtered board cannot corrupt card ordering.
//! - `GET /api/board` (aliases `/api/board/all`, `/api/all-projects/board`,
//!   `/api/projects/all/board`) aggregates cards from every project grouped
//!   by list kind; every card carries `project_id` and `project_name`.
//! - Board endpoints accept optional `q`/`search`, `label`/`labels` and
//!   `agent_id` query filters mirroring the client-side semantics.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-board-filters-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-board-filters-root-{}",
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

/// GET without any auth cookie, returning the body as text.
async fn get_text(app: Router, uri: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let (status, _headers, bytes) = send(app, request).await;
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn setup() -> (Router, String, PathBuf) {
    let root = temp_project_root();
    let mut config = Config::for_test(&temp_database_url());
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
    (app, cookie, root)
}

async fn create_project_ok(app: Router, cookie: &str, name: &str, directory: &Path) -> String {
    let (status, _h, body) = post_json(
        app,
        "/api/projects",
        &json!({ "name": name, "directory": directory.display().to_string() }),
        Some(cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {body}"
    );
    body["id"].as_str().expect("project id").to_owned()
}

async fn get_board_ok(app: Router, cookie: &str, uri: &str) -> Value {
    let (status, _h, body) = get_json(app, uri, Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "GET {uri} should succeed, got body: {body}"
    );
    body
}

async fn create_card_ok(app: Router, cookie: &str, payload: &Value) -> Value {
    let (status, _h, body) = post_json(app, "/api/cards", payload, Some(cookie)).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {body}"
    );
    body
}

fn all_card_ids(board: &Value) -> HashSet<String> {
    let mut ids = HashSet::new();
    for list in board["lists"].as_array().expect("lists should be an array") {
        for card in list["cards"].as_array().expect("cards should be an array") {
            if let Some(id) = card["id"].as_str() {
                ids.insert(id.to_owned());
            }
        }
    }
    ids
}

fn card_by_id<'a>(board: &'a Value, card_id: &str) -> &'a Value {
    board["lists"]
        .as_array()
        .expect("lists should be an array")
        .iter()
        .flat_map(|list| {
            list["cards"]
                .as_array()
                .expect("cards should be an array")
                .iter()
        })
        .find(|card| card["id"].as_str() == Some(card_id))
        .unwrap_or_else(|| panic!("card {card_id} should be on the board, got: {board}"))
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

// ---------------------------------------------------------------------------
// Static UI contract
// ---------------------------------------------------------------------------

#[tokio::test]
async fn index_html_has_filter_controls_and_all_projects() {
    let (app, _cookie, _root) = setup().await;
    let (status, body) = get_text(app, "/").await;
    assert_eq!(status, StatusCode::OK, "GET / body: {body}");
    assert_contains_all(
        "GET /",
        &body,
        &[
            "id=\"board-search\"",
            "id=\"board-agent-filter\"",
            "id=\"board-label-filters\"",
            "id=\"clear-board-filters-btn\"",
            "id=\"all-projects-btn\"",
            "All projects",
            "Assigned agent",
        ],
    );
}

#[tokio::test]
async fn app_js_implements_filters_and_all_projects_view() {
    let (app, _cookie, _root) = setup().await;
    let (status, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js");
    assert_contains_all(
        "GET /app.js",
        &body,
        &[
            "cardMatchesFilters",
            "hasActiveBoardFilters",
            "clearBoardFilters",
            "renderLabelFilterChips",
            "label-chip",
            "loadAllProjectsBoard",
            "selectAllProjects",
            "isAllProjectsView",
            "/api/board",
            "mergeBoardsByKind",
            "projectNameForCard",
            "announceAndClearFiltersBeforeDrag",
            "cleared before drag",
        ],
    );
}

#[tokio::test]
async fn app_js_disables_dragging_across_projects_in_all_projects_view() {
    let (app, _cookie, _root) = setup().await;
    let (status, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js");
    // Dragging across projects in the aggregated view is disabled (cards are
    // not draggable there and drops are refused with an explanation), and
    // the cross-project guard asks for explicit confirmation defensively.
    assert_contains_all(
        "GET /app.js",
        &body,
        &[
            "Dragging is disabled in the All projects view",
            "wouldMoveAcrossProjects",
            "confirmCrossProjectMove",
            "draggable",
        ],
    );
}

#[tokio::test]
async fn css_styles_filter_and_all_projects_controls() {
    let (app, _cookie, _root) = setup().await;
    let (status, body) = get_text(app, "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css");
    assert_contains_all(
        "GET /style.css",
        &body,
        &[
            ".board-filters",
            "#board-filters",
            ".board-search",
            ".label-chip",
            ".filter-chip",
            ".card-project",
            "#all-projects-btn",
            ".all-projects-notice",
        ],
    );
}

// ---------------------------------------------------------------------------
// Aggregated All-projects board (API)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn all_projects_board_aggregates_cards_across_projects() {
    let (app, cookie, root) = setup().await;
    let alpha_id =
        create_project_ok(app.clone(), &cookie, "Alpha", &project_dir(&root, "alpha")).await;
    let beta_id =
        create_project_ok(app.clone(), &cookie, "Beta", &project_dir(&root, "beta")).await;

    let alpha_card = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": alpha_id, "title": "Alpha task" }),
    )
    .await;
    let beta_card = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": beta_id, "title": "Beta task", "description": "beta details", "labels": ["bug"] }),
    )
    .await;
    let alpha_card_id = alpha_card["id"].as_str().expect("alpha card id").to_owned();
    let beta_card_id = beta_card["id"].as_str().expect("beta card id").to_owned();

    let board = get_board_ok(app.clone(), &cookie, "/api/board").await;
    assert_eq!(board["all_projects"], json!(true), "board: {board}");

    let lists = board["lists"].as_array().expect("lists should be an array");
    assert_eq!(
        lists.len(),
        6,
        "aggregated board should have the 6 canonical lists, got: {board}"
    );
    let kinds: Vec<&str> = lists
        .iter()
        .filter_map(|list| list["kind"].as_str())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "backlog",
            "ready",
            "in_progress",
            "review",
            "done",
            "blocked"
        ],
        "board: {board}"
    );

    let ids = all_card_ids(&board);
    assert!(
        ids.contains(&alpha_card_id),
        "Alpha card should be aggregated, got: {board}"
    );
    assert!(
        ids.contains(&beta_card_id),
        "Beta card should be aggregated, got: {board}"
    );

    // Every aggregated card carries its project, with the project name added.
    let alpha_on_board = card_by_id(&board, &alpha_card_id);
    assert_eq!(
        alpha_on_board["project_id"], alpha_id,
        "card: {alpha_on_board}"
    );
    assert_eq!(
        alpha_on_board["project_name"], "Alpha",
        "card: {alpha_on_board}"
    );
    let beta_on_board = card_by_id(&board, &beta_card_id);
    assert_eq!(
        beta_on_board["project_id"], beta_id,
        "card: {beta_on_board}"
    );
    assert_eq!(
        beta_on_board["project_name"], "Beta",
        "card: {beta_on_board}"
    );

    // Flat cards + per-project boards mirrors are present too.
    let flat = board["cards"]
        .as_array()
        .expect("flat cards should be an array");
    assert_eq!(flat.len(), 2, "board: {board}");
    assert_eq!(
        board["boards"].as_array().expect("boards").len(),
        2,
        "board: {board}"
    );

    // The /api/projects/all/board sentinel returns the same aggregation.
    let via_sentinel = get_board_ok(app.clone(), &cookie, "/api/projects/all/board").await;
    assert!(
        all_card_ids(&via_sentinel).contains(&alpha_card_id),
        "sentinel board: {via_sentinel}"
    );
    assert!(
        all_card_ids(&via_sentinel).contains(&beta_card_id),
        "sentinel board: {via_sentinel}"
    );
}

#[tokio::test]
async fn all_projects_board_requires_auth() {
    let (app, _cookie, _root) = setup().await;
    let (status, _body) = get_text(app, "/api/board").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn all_projects_board_with_no_projects_has_six_empty_lists() {
    let (app, cookie, _root) = setup().await;
    let board = get_board_ok(app, &cookie, "/api/board").await;
    let lists = board["lists"].as_array().expect("lists should be an array");
    assert_eq!(lists.len(), 6, "board: {board}");
    for list in lists {
        assert_eq!(
            list["cards"],
            json!([]),
            "list should be empty, got: {list}"
        );
    }
}

// ---------------------------------------------------------------------------
// Server-side filter query params (mirroring the client-side filters)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn board_search_query_matches_title_description_and_labels() {
    let (app, cookie, root) = setup().await;
    let project_id =
        create_project_ok(app.clone(), &cookie, "Alpha", &project_dir(&root, "alpha")).await;

    let by_title = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": project_id, "title": "Fix the loginpage bug" }),
    )
    .await;
    let by_desc = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": project_id, "title": "Other card", "description": "mentions loginpage handling" }),
    )
    .await;
    let by_label = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": project_id, "title": "Another card", "labels": ["loginpage"] }),
    )
    .await;
    let unrelated = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": project_id, "title": "Unrelated" }),
    )
    .await;
    let title_id = by_title["id"].as_str().expect("title card id").to_owned();
    let desc_id = by_desc["id"].as_str().expect("desc card id").to_owned();
    let label_id = by_label["id"].as_str().expect("label card id").to_owned();
    let unrelated_id = unrelated["id"]
        .as_str()
        .expect("unrelated card id")
        .to_owned();

    let board = get_board_ok(
        app.clone(),
        &cookie,
        &format!("/api/projects/{project_id}/board?q=loginpage"),
    )
    .await;
    let ids = all_card_ids(&board);
    assert!(
        ids.contains(&title_id),
        "title match should be included, got: {ids:?}"
    );
    assert!(
        ids.contains(&desc_id),
        "description match should be included, got: {ids:?}"
    );
    assert!(
        ids.contains(&label_id),
        "label match should be included, got: {ids:?}"
    );
    assert!(
        !ids.contains(&unrelated_id),
        "unrelated card should be filtered out, got: {ids:?}"
    );

    // The aggregated board applies the same search across projects.
    let all = get_board_ok(app, &cookie, "/api/board?q=Unrelated").await;
    let ids = all_card_ids(&all);
    assert_eq!(
        ids.len(),
        1,
        "only the unrelated-titled card matches, got: {ids:?}"
    );
    assert!(ids.contains(&unrelated_id), "got: {ids:?}");
}

#[tokio::test]
async fn board_label_and_agent_query_filters() {
    let (app, cookie, root) = setup().await;
    let project_id =
        create_project_ok(app.clone(), &cookie, "Alpha", &project_dir(&root, "alpha")).await;

    let dir = project_dir(&root, "alpha");
    let agents_dir = dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(
        agents_dir.join("fast-coder.md"),
        "---\ndescription: Fast coder\n---\n\nShip fast.\n",
    )
    .expect("agent file");
    let (status, _h, listed) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {listed}"
    );
    let agent_id = listed["agents"][0]["id"]
        .as_str()
        .expect("agent id")
        .to_owned();

    let bug_card = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": project_id, "title": "Bug card", "labels": ["bug", "ui"] }),
    )
    .await;
    let plain_card = create_card_ok(
        app.clone(),
        &cookie,
        &json!({ "project_id": project_id, "title": "Plain card", "labels": ["feature"], "pinned_agent_id": null }),
    )
    .await;
    let bug_id = bug_card["id"].as_str().expect("bug card id").to_owned();
    let plain_id = plain_card["id"].as_str().expect("plain card id").to_owned();

    let (status, _h, _body) = patch_json(
        app.clone(),
        &format!("/api/cards/{bug_id}"),
        &json!({ "pinned_agent_id": agent_id }),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pinning the agent should succeed");

    // Label filter: single and comma-separated labels.
    let board = get_board_ok(
        app.clone(),
        &cookie,
        &format!("/api/projects/{project_id}/board?label=bug"),
    )
    .await;
    let ids = all_card_ids(&board);
    assert!(
        ids.contains(&bug_id) && !ids.contains(&plain_id),
        "label=bug ids: {ids:?}"
    );

    let board = get_board_ok(
        app.clone(),
        &cookie,
        &format!("/api/projects/{project_id}/board?labels=bug,ui"),
    )
    .await;
    assert!(
        all_card_ids(&board).contains(&bug_id),
        "labels=bug,ui ids: {:?}",
        all_card_ids(&board)
    );

    let board = get_board_ok(
        app.clone(),
        &cookie,
        &format!("/api/projects/{project_id}/board?labels=bug,missing"),
    )
    .await;
    assert!(
        all_card_ids(&board).is_empty(),
        "every requested label must match, got: {board}"
    );

    // Assigned-agent filter by id, and the unassigned sentinel.
    let board = get_board_ok(
        app.clone(),
        &cookie,
        &format!("/api/projects/{project_id}/board?agent_id={agent_id}"),
    )
    .await;
    let ids = all_card_ids(&board);
    assert!(
        ids.contains(&bug_id) && !ids.contains(&plain_id),
        "agent_id ids: {ids:?}"
    );

    let board = get_board_ok(
        app.clone(),
        &cookie,
        &format!("/api/projects/{project_id}/board?agent_id=__unassigned__"),
    )
    .await;
    let ids = all_card_ids(&board);
    assert!(
        ids.contains(&plain_id) && !ids.contains(&bug_id),
        "unassigned ids: {ids:?}"
    );
}
