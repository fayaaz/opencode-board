//! Ticket-picked models: a card may pick a model (provider/model/variant)
//! as well as (or instead of) pinning an agent.
//!
//! Contract under test:
//! - `POST /api/cards` and `PATCH /api/cards/{id}` accept
//!   `model_provider_id` + `model_id` (+ optional `model_variant`), the
//!   unprefixed `provider_id`/`variant` aliases, or a combined
//!   `model: "provider/model#variant"`. Provider and model must be set
//!   together (400 otherwise, including a lone variant); explicit nulls
//!   clear the pick. PATCH merges with the stored pick.
//! - Card JSON carries the raw pick (`model_provider_id`, `model_id`,
//!   `model_variant` and aliases) and the effective model
//!   (`effective_*`, mirrored into `agent_*`): the ticket pick wins over
//!   the assigned/pinned agent's model.
//! - Dispatch applies the effective model via
//!   `POST /api/session/{id}/model` — over the agent's model when both
//!   are set, and even when the built-in agent runs (no custom agent).
//! - The drawer UI offers provider/model/variant pickers for a ticket.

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
const SESSION_ID: &str = "ses_ticket_model_1";

// ---------------------------------------------------------------------------
// Temp dirs / fake OpenCode
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-model-pick-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-card-model-pick-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

#[derive(Default)]
struct FakeState {
    calls: Vec<String>,
    active: HashSet<String>,
    model_bodies: Vec<Value>,
}

fn body_text(body: &Bytes) -> String {
    String::from_utf8_lossy(body).into_owned()
}

async fn fake_create_session(
    State(state): State<Arc<Mutex<FakeState>>>,
    body: Bytes,
) -> Json<Value> {
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls
            .push(format!("POST /api/session {}", body_text(&body)));
        st.active.insert(SESSION_ID.to_owned());
    }
    Json(json!({ "data": { "id": SESSION_ID } }))
}

async fn fake_session_agent(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Json<Value> {
    state
        .lock()
        .expect("fake state lock")
        .calls
        .push(format!("POST /api/session/{id}/agent {}", body_text(&body)));
    Json(json!({ "data": {} }))
}

async fn fake_session_model(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Json<Value> {
    let raw = body_text(&body);
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let mut st = state.lock().expect("fake state lock");
    st.calls.push(format!("POST /api/session/{id}/model {raw}"));
    st.model_bodies.push(parsed);
    Json(json!({ "data": {} }))
}

async fn fake_session_prompt(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Json<Value> {
    state.lock().expect("fake state lock").calls.push(format!(
        "POST /api/session/{id}/prompt {}",
        body_text(&body)
    ));
    Json(json!({ "data": {} }))
}

async fn fake_session_active(State(state): State<Arc<Mutex<FakeState>>>) -> Json<Value> {
    let mut map = serde_json::Map::new();
    for id in state.lock().expect("fake state lock").active.iter() {
        map.insert(id.clone(), json!({ "type": "running" }));
    }
    Json(json!({ "data": Value::Object(map) }))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState::default()));
    let app = Router::new()
        .route("/api/session", post(fake_create_session))
        .route("/api/session/{id}/agent", post(fake_session_agent))
        .route("/api/session/{id}/model", post(fake_session_model))
        .route("/api/session/{id}/prompt", post(fake_session_prompt))
        .route("/api/session/active", get(fake_session_active))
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
        Some(payload) => {
            Body::from(serde_json::to_string(payload).expect("payload should serialize"))
        }
        None => Body::empty(),
    };
    let (status, headers, bytes) =
        send(app, builder.body(body).expect("request should build")).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn request_text(app: Router, uri: &str, cookie: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let (status, _h, bytes) = send(
        app,
        builder.body(Body::empty()).expect("request should build"),
    )
    .await;
    (status, String::from_utf8_lossy(&bytes).into_owned())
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
    dir: std::path::PathBuf,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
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
        project_id,
        dir,
        fake,
    }
}

async fn create_agent(s: &Setup, slug: &str, provider: &str, model: &str) -> String {
    // Agents are file-defined: write the .md file, then list (sync).
    let agents_dir = s.dir.join(".opencode").join("agents");
    std::fs::create_dir_all(&agents_dir).expect("agents dir");
    std::fs::write(
        agents_dir.join(format!("{slug}.md")),
        format!("---\ndescription: {slug}\nmodel: {provider}/{model}#agent-variant\nmax_concurrent: 3\n---\n\nAgent {slug}.\n"),
    )
    .expect("agent file");
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/projects/{}/agents", s.project_id),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "list agents should succeed, got: {body}"
    );
    body["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["slug"].as_str() == Some(slug))
        .and_then(|a| a["id"].as_str())
        .expect("agent should have an id")
        .to_owned()
}

async fn create_card(s: &Setup, payload: &Value) -> (StatusCode, Value) {
    let mut full = payload.as_object().cloned().unwrap_or_default();
    full.insert("project_id".to_owned(), json!(s.project_id));
    let payload = Value::Object(full);
    let (status, _h, body) =
        post_json(s.app.clone(), "/api/cards", &payload, Some(&s.cookie)).await;
    (status, body)
}

async fn create_card_ok(s: &Setup, payload: &Value) -> Value {
    let (status, body) = create_card(s, payload).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {body}"
    );
    body
}

async fn patch_card(s: &Setup, card_id: &str, payload: &Value) -> (StatusCode, Value) {
    let (status, _h, body) = patch_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        payload,
        Some(&s.cookie),
    )
    .await;
    (status, body)
}

async fn patch_card_ok(s: &Setup, card_id: &str, payload: &Value) -> Value {
    let (status, body) = patch_card(s, card_id, payload).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "patch card should succeed, got: {body}"
    );
    body
}

async fn get_card_ok(s: &Setup, card_id: &str) -> Value {
    let (status, _h, body) = get_json(
        s.app.clone(),
        &format!("/api/cards/{card_id}"),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "get card should succeed, got: {body}"
    );
    body
}

async fn move_to_ready(s: &Setup, card_id: &str) {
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
    let ready_id = board["lists"]
        .as_array()
        .expect("board.lists should be an array")
        .iter()
        .find(|list| list["kind"].as_str() == Some("ready"))
        .expect("board should have a ready list")["id"]
        .as_str()
        .expect("ready list should have a string id")
        .to_owned();
    patch_card_ok(s, card_id, &json!({ "list_id": ready_id })).await;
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
        "tick should succeed, got {status}: {body}"
    );
    body
}

fn fake_model_bodies(fake: &Arc<Mutex<FakeState>>) -> Vec<Value> {
    fake.lock().expect("fake state lock").model_bodies.clone()
}

fn fake_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").calls.clone()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ticket_model_create_patch_and_clear() {
    let s = setup().await;
    let agent_id = create_agent(&s, "slow-coder", "agent-provider", "agent-model").await;

    // Create with both a pinned agent and a ticket-picked model.
    let card = create_card_ok(
        &s,
        &json!({
            "title": "Ticket model work",
            "pinned_agent_id": agent_id,
            "model_provider_id": "ticket-provider",
            "model_id": "ticket-model",
            "model_variant": "high",
        }),
    )
    .await;
    assert_eq!(
        card["model_provider_id"],
        json!("ticket-provider"),
        "card: {card}"
    );
    assert_eq!(card["model_id"], json!("ticket-model"), "card: {card}");
    assert_eq!(card["model_variant"], json!("high"), "card: {card}");
    assert_eq!(
        card["provider_id"],
        json!("ticket-provider"),
        "card: {card}"
    );
    assert_eq!(
        card["pinned_model_id"],
        json!("ticket-model"),
        "card: {card}"
    );
    // Effective model is the ticket pick, mirrored into agent_*.
    assert_eq!(
        card["effective_provider_id"],
        json!("ticket-provider"),
        "card: {card}"
    );
    assert_eq!(
        card["effective_model_id"],
        json!("ticket-model"),
        "card: {card}"
    );
    assert_eq!(card["effective_variant"], json!("high"), "card: {card}");
    assert_eq!(
        card["agent_provider_id"],
        json!("ticket-provider"),
        "card: {card}"
    );
    assert_eq!(
        card["agent_model_id"],
        json!("ticket-model"),
        "card: {card}"
    );
    // The pinned agent's own model stays available under its own keys.
    assert_eq!(
        card["pinned_agent_provider_id"],
        json!("agent-provider"),
        "card: {card}"
    );
    assert_eq!(
        card["pinned_agent_model_id"],
        json!("agent-model"),
        "card: {card}"
    );

    let card_id = card["id"].as_str().expect("card id").to_owned();

    // PATCH merging: changing only model_id keeps the stored provider/variant.
    let patched = patch_card_ok(&s, &card_id, &json!({ "model_id": "ticket-model-2" })).await;
    assert_eq!(
        patched["model_provider_id"],
        json!("ticket-provider"),
        "patched: {patched}"
    );
    assert_eq!(
        patched["model_id"],
        json!("ticket-model-2"),
        "patched: {patched}"
    );
    assert_eq!(
        patched["model_variant"],
        json!("high"),
        "patched: {patched}"
    );

    // Clearing both (explicit nulls) removes the pick; the effective
    // model falls back to the pinned agent's model.
    let cleared = patch_card_ok(
        &s,
        &card_id,
        &json!({ "model_provider_id": null, "model_id": null, "model_variant": null }),
    )
    .await;
    assert!(cleared["model_provider_id"].is_null(), "cleared: {cleared}");
    assert!(cleared["model_id"].is_null(), "cleared: {cleared}");
    assert_eq!(
        cleared["agent_provider_id"],
        json!("agent-provider"),
        "cleared: {cleared}"
    );
    assert_eq!(
        cleared["agent_model_id"],
        json!("agent-model"),
        "cleared: {cleared}"
    );

    // Combined string form on PATCH.
    let combined = patch_card_ok(&s, &card_id, &json!({ "model": "anthropic/claude-x#low" })).await;
    assert_eq!(
        combined["model_provider_id"],
        json!("anthropic"),
        "combined: {combined}"
    );
    assert_eq!(
        combined["model_id"],
        json!("claude-x"),
        "combined: {combined}"
    );
    assert_eq!(
        combined["model_variant"],
        json!("low"),
        "combined: {combined}"
    );
}

#[tokio::test]
async fn ticket_model_validation() {
    let s = setup().await;

    // Only a provider on create -> 400.
    let (status, body) = create_card(&s, &json!({ "title": "Bad", "provider_id": "p" })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "provider-only create should be 400, got: {body}"
    );

    // Only a model on create -> 400.
    let (status, body) = create_card(&s, &json!({ "title": "Bad", "model_id": "m" })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "model-only create should be 400, got: {body}"
    );

    // A lone variant -> 400.
    let (status, body) = create_card(&s, &json!({ "title": "Bad", "variant": "high" })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "variant-only create should be 400, got: {body}"
    );

    // PATCH that would leave only a provider -> 400, pick unchanged.
    let card = create_card_ok(
        &s,
        &json!({
            "title": "Good",
            "model_provider_id": "ticket-provider",
            "model_id": "ticket-model",
        }),
    )
    .await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    let (status, body) = patch_card(&s, &card_id, &json!({ "model_provider_id": null })).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "clearing only provider should be 400, got: {body}"
    );
    let after = get_card_ok(&s, &card_id).await;
    assert_eq!(
        after["model_provider_id"],
        json!("ticket-provider"),
        "card: {after}"
    );
    assert_eq!(after["model_id"], json!("ticket-model"), "card: {after}");
}

#[tokio::test]
async fn dispatch_applies_ticket_model_over_agent_model() {
    let s = setup().await;
    let agent_id = create_agent(&s, "slow-coder", "agent-provider", "agent-model").await;

    let card = create_card_ok(
        &s,
        &json!({
            "title": "Dispatch with ticket model",
            "pinned_agent_id": agent_id,
            "provider_id": "ticket-provider",
            "model_id": "ticket-model",
            "variant": "high",
        }),
    )
    .await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    move_to_ready(&s, &card_id).await;

    let body = tick_ok(&s).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    // The session was assigned the custom agent, then switched to the
    // ticket-picked model (not the agent's).
    let calls = fake_calls(&s.fake);
    assert!(
        calls
            .iter()
            .any(|c| c.contains("/agent") && c.contains("slow-coder")),
        "agent endpoint should receive slow-coder, calls: {calls:?}"
    );
    let models = fake_model_bodies(&s.fake);
    assert_eq!(
        models.len(),
        1,
        "exactly one model switch, calls: {calls:?}"
    );
    assert_eq!(
        models[0]["model"]["providerID"],
        json!("ticket-provider"),
        "model body: {}",
        models[0]
    );
    assert_eq!(
        models[0]["model"]["id"],
        json!("ticket-model"),
        "model body: {}",
        models[0]
    );
    assert_eq!(
        models[0]["model"]["variant"],
        json!("high"),
        "model body: {}",
        models[0]
    );

    // And the card reports the ticket model as effective after dispatch.
    let after = get_card_ok(&s, &card_id).await;
    assert_eq!(
        after["agent_model_id"],
        json!("ticket-model"),
        "card: {after}"
    );
    assert_eq!(
        after["effective_model_id"],
        json!("ticket-model"),
        "card: {after}"
    );
}

#[tokio::test]
async fn dispatch_applies_ticket_model_with_builtin_agent() {
    let s = setup().await;
    // No custom agents: the built-in `build` agent runs, but a ticket
    // model pick must still be applied to the session.
    let card = create_card_ok(
        &s,
        &json!({
            "title": "Builtin with ticket model",
            "model_provider_id": "ticket-provider",
            "model_id": "ticket-model",
        }),
    )
    .await;
    let card_id = card["id"].as_str().expect("card id").to_owned();
    move_to_ready(&s, &card_id).await;

    let body = tick_ok(&s).await;
    assert_eq!(body["dispatched"], json!(1), "tick body: {body}");
    assert_eq!(body["failed"], json!(0), "tick body: {body}");

    let calls = fake_calls(&s.fake);
    assert!(
        calls
            .iter()
            .any(|c| c.contains("/agent") && c.contains("build")),
        "agent endpoint should receive build, calls: {calls:?}"
    );
    let models = fake_model_bodies(&s.fake);
    assert_eq!(
        models.len(),
        1,
        "ticket model should be applied for the builtin agent, calls: {calls:?}"
    );
    assert_eq!(
        models[0]["model"]["providerID"],
        json!("ticket-provider"),
        "model body: {}",
        models[0]
    );
    assert_eq!(
        models[0]["model"]["id"],
        json!("ticket-model"),
        "model body: {}",
        models[0]
    );
    assert!(
        models[0]["model"].get("variant").is_none(),
        "model body: {}",
        models[0]
    );
}

#[tokio::test]
async fn frontend_ticket_model_picker_hooks() {
    let s = setup().await;

    let (status, html) = request_text(s.app.clone(), "/", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET / should be 200");
    for needle in [
        "drawer-model-select",
        "drawer-provider-select",
        "drawer-model-variant",
    ] {
        assert!(
            html.contains(needle),
            "index.html should contain {needle:?}"
        );
    }

    let (status, js) = request_text(s.app.clone(), "/app.js", Some(&s.cookie)).await;
    assert_eq!(status, StatusCode::OK, "GET /app.js should be 200");
    for needle in [
        "drawer-model-select",
        "drawerTicketModelPayload",
        "pinned_model_id",
        "model_provider_id",
        "loadDrawerModelOptions",
    ] {
        assert!(js.contains(needle), "app.js should contain {needle:?}");
    }
    let _: &Path = Path::new("");
}
