//! Mountless-container contract tests.
//!
//! These boot the real `build_app` with **no project/worktree directories on
//! disk** (the container only has `/data` and reaches OpenCode over HTTP),
//! using a fake host OpenCode bridge. They cover startup/health/UI, project
//! sync + agent sync, dispatch, attachments, landing preview + clean landing
//! failure, and the AI review workflow. When OpenCode/the host bridge is
//! unavailable the board must fail cleanly with an actionable remedy instead
//! of panicking or silently falling back to container-local git/fs work.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\nfake-png-payload";
const PNG_B64: &str = "iVBORw0KGgpmYWtlLXBuZy1wYXlsb2Fk";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-mountless-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

/// A project root path that deliberately does NOT exist on disk.
fn absent_project_root() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-mountless-absent-root-{}",
        Uuid::new_v4()
    ));
    let _ = std::fs::remove_dir_all(&path);
    assert!(!path.exists(), "precondition: absent root must not exist");
    path
}

#[derive(Default)]
struct FakeState {
    project_list: Value,
    session_counter: usize,
    active: Vec<String>,
    prompts: Vec<(String, String)>,
    messages: HashMap<String, Vec<String>>,
    replies: VecDeque<String>,
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" }))))
    }
}

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

async fn fake_info(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn fake_project(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(state.lock().expect("fake lock").project_list.clone()))
}

async fn fake_list(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn fake_active(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let mut data = serde_json::Map::new();
    for id in &st.active {
        data.insert(id.clone(), json!({ "type": "running" }));
    }
    Ok(Json(json!({ "data": data })))
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let mut st = state.lock().expect("fake lock");
    st.session_counter += 1;
    let id = format!("ses_mountless_{}", st.session_counter);
    st.active.push(id.clone());
    st.messages.entry(id.clone()).or_default();
    Ok(Json(json!({ "data": { "id": id } })))
}

async fn fake_ok(
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": {} })))
}

async fn fake_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let raw = body_text(&body);
    let text = serde_json::from_str::<Value>(&raw)
        .ok()
        .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    let mut st = state.lock().expect("fake lock");
    st.prompts.push((id.clone(), text));
    // Reviewer-session prompts consume a queued verdict reply.
    if let Some(reply) = st.replies.pop_front() {
        st.messages.entry(id).or_default().push(reply);
    }
    Ok(Json(json!({ "data": {} })))
}

async fn fake_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let st = state.lock().expect("fake lock");
    let entries: Vec<Value> = st
        .messages
        .get(&id)
        .map(|messages| {
            messages
                .iter()
                .enumerate()
                .map(|(index, text)| {
                    json!({
                        "id": format!("msg_{index}"),
                        "role": "assistant",
                        "finish": "stop",
                        "time": { "created": 1000.0 + index as f64, "completed": 1001.0 + index as f64 },
                        "content": [{ "type": "text", "text": text }],
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Json(json!({ "data": entries })))
}

async fn fake_diff(headers: HeaderMap) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    Ok(Json(json!({ "data": [] })))
}

async fn fake_delete(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<StatusCode, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    state.lock().expect("fake lock").active.retain(|s| s != &id);
    Ok(StatusCode::NO_CONTENT)
}

async fn spawn_fake_opencode(project_list: Value) -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState {
        project_list,
        ..Default::default()
    }));
    let app = Router::new()
        .route("/api/info", get(fake_info))
        .route("/api/project", get(fake_project))
        .route("/api/agent", get(fake_list))
        .route("/api/session/active", get(fake_active))
        .route("/api/session", post(fake_create_session).get(fake_list))
        .route("/api/session/{id}", delete(fake_delete))
        .route("/api/session/{id}/agent", post(fake_ok))
        .route("/api/session/{id}/model", post(fake_ok))
        .route("/api/session/{id}/move", post(fake_ok))
        .route("/api/session/{id}/prompt", post(fake_prompt))
        .route("/api/session/{id}/message", get(fake_messages))
        .route("/api/session/{id}/diff", get(fake_diff))
        .route("/api/session/{id}/permission", get(fake_list))
        .route("/api/session/{id}/question", get(fake_list))
        .route("/api/permission/request", get(fake_list))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake OpenCode binds");
    let addr = listener.local_addr().expect("fake addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.expect("board responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("Set-Cookie")
        .to_str()
        .expect("utf8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("session cookie")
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
        Some(payload) => Body::from(serde_json::to_string(payload).expect("json")),
        None => Body::empty(),
    };
    let (status, headers, bytes) = send(app, builder.body(body).expect("request")).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn bootstrap(app: Router) -> String {
    let (status, headers, body) = request_json(
        app,
        "POST",
        "/api/auth/bootstrap",
        None,
        Some(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "bootstrap: {body}");
    session_cookie_pair(&headers)
}

async fn get_json(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "GET", uri, cookie, None).await;
    (status, body)
}

async fn post_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
    payload: &Value,
) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "POST", uri, cookie, Some(payload)).await;
    (status, body)
}

async fn patch_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
    payload: &Value,
) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "PATCH", uri, cookie, Some(payload)).await;
    (status, body)
}

async fn put_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
    payload: &Value,
) -> (StatusCode, Value) {
    let (status, _h, body) = request_json(app, "PUT", uri, cookie, Some(payload)).await;
    (status, body)
}

async fn create_card(app: Router, cookie: &str, project_id: &str, title: &str) -> String {
    let (status, body) = post_json(
        app,
        "/api/cards",
        Some(cookie),
        &json!({ "project_id": project_id, "title": title, "description": "mountless card" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create card: {body}");
    body["id"].as_str().expect("card id").to_owned()
}

async fn move_card_to(app: Router, cookie: &str, project_id: &str, card_id: &str, kind: &str) {
    let (status, board) = get_json(app.clone(), &format!("/api/projects/{project_id}/board"), Some(cookie)).await;
    assert_eq!(status, StatusCode::OK, "board: {board}");
    let lists = board["lists"].as_array().or_else(|| board["data"]["lists"].as_array()).unwrap_or_else(|| panic!("lists missing: {board}"));
    let list_id = lists
        .iter()
        .find(|l| l["kind"].as_str() == Some(kind))
        .and_then(|l| l["id"].as_str())
        .unwrap_or_else(|| panic!("no {kind} list in board: {board}"));
    let (status, updated) = patch_json(
        app,
        &format!("/api/cards/{card_id}"),
        Some(cookie),
        &json!({ "list_id": list_id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "move card to {kind}: {updated}");
}

#[tokio::test]
async fn mountless_startup_serves_health_ui_and_clean_actionable_errors() {
    let root = absent_project_root();
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = "http://127.0.0.1:1".to_owned();
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app with absent project root");

    let (status, headers, bytes) = send(
        app.clone(),
        Request::builder().method("GET").uri("/healthz").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&bytes).contains("\"status\":\"ok\""));
    let (status, headers_index, index) = send(
        app.clone(),
        Request::builder().method("GET").uri("/").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers_index
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .contains("text/html"));
    assert!(String::from_utf8_lossy(&index).to_ascii_lowercase().contains("<html"));
    let (status, _h, app_js) = send(
        app.clone(),
        Request::builder().method("GET").uri("/app.js").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!app_js.is_empty());
    let (status, _h, style_css) = send(
        app.clone(),
        Request::builder().method("GET").uri("/style.css").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!style_css.is_empty());
    let _ = headers;

    let cookie = bootstrap(app.clone()).await;
    let (status, health) = get_json(app.clone(), "/api/opencode/health", Some(&cookie)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "unreachable OpenCode: {health}");
    let error = health["error"].as_str().unwrap_or("");
    assert!(
        error.contains("OPENCODE_URL") && error.to_ascii_lowercase().contains("remedy"),
        "502 must carry an actionable OpenCode reachability remedy, got: {health}"
    );
    let (status, sync) = post_json(app.clone(), "/api/projects/sync", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "sync without OpenCode: {sync}");
    let sync_error = sync["error"].as_str().unwrap_or("");
    assert!(
        sync_error.contains("OPENCODE_URL") && sync_error.to_ascii_lowercase().contains("remedy"),
        "sync failure must carry an actionable remedy, got: {sync}"
    );
    assert!(!root.exists(), "no project directory may be created by the mountless board");
}

#[tokio::test]
async fn mountless_sync_dispatch_attachments_landing_preview_and_failure_need_no_project_dirs() {
    let root = absent_project_root();
    let project_dir = root.join("alpha");
    let (fake_url, fake) = spawn_fake_opencode(json!([
        { "id": "oc-alpha", "canonical": project_dir.display().to_string(), "name": "alpha" }
    ]))
    .await;
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app");
    let cookie = bootstrap(app.clone()).await;

    // Sync + agent sync never touch project directories on disk.
    let (status, sync) = post_json(app.clone(), "/api/projects/sync", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::OK, "sync: {sync}");
    assert_eq!(sync["synced"], json!(1), "sync body: {sync}");
    let (status, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "projects: {projects}");
    let project_id = projects[0]["id"].as_str().expect("project id").to_owned();
    let (status, agents) = get_json(
        app.clone(),
        &format!("/api/projects/{project_id}/agents"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "agents sync: {agents}");
    assert!(!root.exists(), "sync/agent listing must not require project dirs");

    // Attachments live in the board DB only.
    let card_id = create_card(app.clone(), &cookie, &project_id, "Mountless card").await;
    let (status, attachment) = post_json(
        app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        Some(&cookie),
        &json!({ "filename": "shot.png", "content_type": "image/png", "data_base64": PNG_B64 }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "upload attachment: {attachment}");
    let attachment_id = attachment["id"].as_str().expect("attachment id").to_owned();
    let (status, listed) = get_json(
        app.clone(),
        &format!("/api/cards/{card_id}/attachments"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "list attachments: {listed}");
    let (status, headers, bytes) = send(
        app.clone(),
        Request::builder()
            .method("GET")
            .uri(format!("/api/cards/{card_id}/attachments/{attachment_id}"))
            .header(header::COOKIE, cookie.as_str())
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "download attachment");
    assert_eq!(bytes.as_slice(), PNG_BYTES);
    assert!(headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .starts_with("image/png"));

    // Dispatch through the fake OpenCode bridge with absent project worktree.
    move_card_to(app.clone(), &cookie, &project_id, &card_id, "ready").await;
    let (status, tick) = post_json(app.clone(), "/api/coordinator/tick", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::OK, "tick: {tick}");
    assert_eq!(tick["dispatched"], json!(1), "dispatch should use OpenCode API only: {tick}");
    let (status, card) = get_json(app.clone(), &format!("/api/cards/{card_id}"), Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK, "card: {card}");
    assert!(card["session_id"].is_string(), "card should have an OpenCode session: {card}");
    {
        let st = fake.lock().expect("fake lock");
        assert!(
            st.prompts.iter().any(|(_, text)| text.contains("shot.png") && text.contains("BOARD_TOKEN=")),
            "dispatch prompt should exist in fake OpenCode and include attachment + board CLI context: {:?}",
            st.prompts
        );
        for (_, text) in &st.prompts {
            assert!(!text.contains("/home/"), "prompts must not embed hardcoded host paths: {text}");
        }
    }
    assert!(!root.exists(), "dispatch must not require project dirs on disk");

    // Landing preview is read-only and returns needs-input instead of touching disk.
    move_card_to(app.clone(), &cookie, &project_id, &card_id, "review").await;
    let (status, preview) = get_json(
        app.clone(),
        &format!("/api/cards/{card_id}/landing-preview"),
        Some(&cookie),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "landing preview: {preview}");
    assert_eq!(preview["read_only"], json!(true), "preview: {preview}");
    assert_eq!(preview["status"], json!("needs-input"), "preview: {preview}");
    assert!(preview["reason"].is_string(), "preview must explain why: {preview}");
    assert!(!root.exists(), "landing preview must be side-effect free");

    // Landable check stays request-driven: with no host git project/worktree
    // directories, approval takes the documented no-worktree path straight to
    // Done without touching container-local paths or spawning git.
    let (status, approved) = post_json(
        app.clone(),
        &format!("/api/cards/{card_id}/approve"),
        Some(&cookie),
        &json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "no-worktree approve: {approved}");
    assert_eq!(
        approved["list_kind"],
        json!("done"),
        "no-worktree approval should mark the card Done cleanly: {approved}"
    );
    assert!(!root.exists(), "approval must not create host project directories");
}

#[tokio::test]
async fn mountless_ai_review_workflow_runs_through_fake_opencode_bridge() {
    let root = absent_project_root();
    let project_dir = root.join("review");
    let (fake_url, fake) = spawn_fake_opencode(json!([
        { "id": "oc-review", "canonical": project_dir.display().to_string(), "name": "review" }
    ]))
    .await;
    let db_url = temp_database_url();
    let mut config = Config::for_test(&db_url);
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    config.review_timeout_secs = 5;
    config.review_poll_interval_ms = 10;
    let app = build_app(config).await.expect("build_app");
    let cookie = bootstrap(app.clone()).await;
    let (status, sync) = post_json(app.clone(), "/api/projects/sync", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::OK, "sync: {sync}");
    let (status, projects) = get_json(app.clone(), "/api/projects", Some(&cookie)).await;
    assert_eq!(status, StatusCode::OK);
    let project_id = projects[0]["id"].as_str().expect("project id").to_owned();
    let (status, saved) = put_json(
        app.clone(),
        &format!("/api/projects/{project_id}/settings"),
        Some(&cookie),
        &json!({
            "review": {
                "mode": "ai",
                "reviewer_agent": "build",
                "context": "fresh",
                "auto_approve": false,
                "on_request_changes": "human"
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "settings: {saved}");

    let card_id = create_card(app.clone(), &cookie, &project_id, "Mountless AI review").await;
    {
        let pool = sqlx::SqlitePool::connect(&db_url).await.expect("db");
        sqlx::query("UPDATE cards SET session_id = ? WHERE id = ?")
            .bind("ses_mountless_card_1")
            .bind(&card_id)
            .execute(&pool)
            .await
            .expect("set session");
        pool.close().await;
    }
    move_card_to(app.clone(), &cookie, &project_id, &card_id, "review").await;
    fake.lock()
        .expect("fake lock")
        .replies
        .push_back("REVIEW_VERDICT: approve\nREVIEW_FEEDBACK: Mountless approval.".to_owned());
    let (status, tick) = post_json(app.clone(), "/api/coordinator/tick", Some(&cookie), &json!({})).await;
    assert_eq!(status, StatusCode::OK, "tick: {tick}");
    let mut card = Value::Null;
    for _ in 0..200 {
        let (status, current) = get_json(app.clone(), &format!("/api/cards/{card_id}"), Some(&cookie)).await;
        assert_eq!(status, StatusCode::OK);
        if current["review_status"] == json!("approved") {
            card = current;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(card["review_status"], json!("approved"), "AI review verdict: {card}");
    assert_eq!(card["review_verdict"], json!("approve"), "card: {card}");
    assert_eq!(card["list_kind"], json!("review"), "auto_approve=false keeps human gate: {card}");
    assert!(!root.exists(), "review workflow must not require project dirs on disk");
}
