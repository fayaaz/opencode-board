//! Integration tests for create-task-from-session: generation via the
//! session's model (upstream `POST /api/session/{id}/generate`), never
//! prompting the source session, and Backlog creation linked via
//! `source_session_id`.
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
const PASSWORD: &str = "correct-horse-battery";
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

fn temp_db() -> String {
    let p = std::env::temp_dir().join(format!("opencode-board-ctfs-{}.sqlite", Uuid::new_v4()));
    format!("sqlite://{}?mode=rwc", p.display())
}
fn temp_root() -> PathBuf {
    let r = std::env::temp_dir().join(format!("opencode-board-ctfs-root-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&r).unwrap();
    std::fs::canonicalize(&r).unwrap()
}

#[derive(Default)]
struct Fake {
    calls: Vec<String>,
    prompt_bodies: Vec<String>,
    generate_bodies: Vec<String>,
    generate_paths: Vec<String>,
    active: HashSet<String>,
    counter: u32,
    fail_generate: bool,
    generate_text: Option<String>,
}
fn require_auth(h: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        ))
    }
}
fn bt(b: &Bytes) -> String {
    String::from_utf8_lossy(b).into_owned()
}

async fn create_session(
    State(s): State<Arc<Mutex<Fake>>>,
    h: HeaderMap,
    b: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&h)?;
    let mut st = s.lock().unwrap();
    st.calls.push(format!("POST /api/session {}", bt(&b)));
    st.counter += 1;
    let id = format!("ses_{}", st.counter);
    st.active.insert(id.clone());
    Ok(Json(json!({"data":{"id":id,"projectID":"oc-1"}})))
}
async fn agent(
    State(s): State<Arc<Mutex<Fake>>>,
    AxumPath(id): AxumPath<String>,
    h: HeaderMap,
    b: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&h)?;
    s.lock()
        .unwrap()
        .calls
        .push(format!("POST /api/session/{id}/agent {}", bt(&b)));
    Ok(Json(json!({"data":{}})))
}
async fn prompt(
    State(s): State<Arc<Mutex<Fake>>>,
    AxumPath(id): AxumPath<String>,
    h: HeaderMap,
    b: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&h)?;
    let mut st = s.lock().unwrap();
    st.calls
        .push(format!("POST /api/session/{id}/prompt {}", bt(&b)));
    st.prompt_bodies.push(bt(&b));
    Ok(Json(json!({"data":{}})))
}
async fn active(
    State(s): State<Arc<Mutex<Fake>>>,
    h: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&h)?;
    let st = s.lock().unwrap();
    let mut m = serde_json::Map::new();
    for id in &st.active {
        m.insert(id.clone(), json!({"type":"running"}));
    }
    Ok(Json(json!({"data":Value::Object(m)})))
}
async fn messages(
    State(s): State<Arc<Mutex<Fake>>>,
    AxumPath(id): AxumPath<String>,
    h: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&h)?;
    s.lock()
        .unwrap()
        .calls
        .push(format!("GET /api/session/{id}/message "));
    Ok(Json(
        json!({"data":[{"role":"assistant","content":[{"type":"text","text":"working"}]}]}),
    ))
}
async fn generate(
    State(s): State<Arc<Mutex<Fake>>>,
    AxumPath(id): AxumPath<String>,
    h: HeaderMap,
    b: Bytes,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&h)?;
    let raw = bt(&b);
    let (fail, text) = {
        let mut st = s.lock().unwrap();
        st.calls
            .push(format!("POST /api/session/{id}/generate {raw}"));
        st.generate_paths.push(id.clone());
        st.generate_bodies.push(raw.clone());
        (st.fail_generate, st.generate_text.clone())
    };
    if fail {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"boom"})),
        ));
    }
    // Strict real shape: exactly {"prompt": non-empty string}
    let v: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    let obj = v.as_object().cloned().unwrap_or_default();
    assert_eq!(
        obj.len(),
        1,
        "generate body must have exactly one key, got {v}"
    );
    let p = obj.get("prompt").and_then(Value::as_str).unwrap_or("");
    assert!(!p.is_empty(), "prompt must be non-empty");
    assert!(
        p.to_lowercase().contains("summar"),
        "prompt should ask to summarize: {p}"
    );
    assert!(p.contains("title"), "prompt should mention title: {p}");
    assert!(
        p.contains("Markdown"),
        "prompt should mention Markdown: {p}"
    );
    assert!(
        p.contains("description"),
        "prompt should mention description: {p}"
    );
    let text = text.unwrap_or_else(|| "{\"title\":\"Generated title\",\"description\":\"## Summary\\n\\nMarkdown body from session\"}".to_owned());
    Ok(Json(json!({"data":{"text":text,"tokens":{},"cost":0}})))
}

async fn spawn() -> (String, Arc<Mutex<Fake>>) {
    let st = Arc::new(Mutex::new(Fake::default()));
    let app = Router::new()
        .route("/api/session", post(create_session))
        .route("/api/session/active", get(active))
        .route("/api/session/{id}/agent", post(agent))
        .route("/api/session/{id}/prompt", post(prompt))
        .route("/api/session/{id}/message", get(messages))
        .route("/api/session/{id}/generate", post(generate))
        .with_state(st.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(l, app).await;
    });
    (format!("http://127.0.0.1:{port}"), st)
}

async fn send(app: Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let r = app.oneshot(req).await.unwrap();
    let s = r.status();
    let h = r.headers().clone();
    let b = r.into_body().collect().await.unwrap().to_bytes().to_vec();
    (s, h, b)
}
async fn req(
    app: Router,
    m: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut b = Request::builder().method(m).uri(uri);
    if payload.is_some() {
        b = b.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(c) = cookie {
        b = b.header(header::COOKIE, c);
    }
    let body = payload
        .map(|p| Body::from(serde_json::to_string(p).unwrap()))
        .unwrap_or_default();
    let (s, h, bytes) = send(app, b.body(body).unwrap()).await;
    (s, h, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}
async fn postj(
    app: Router,
    uri: &str,
    p: &Value,
    c: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    req(app, "POST", uri, c, Some(p)).await
}
async fn getj(app: Router, uri: &str, c: Option<&str>) -> (StatusCode, HeaderMap, Value) {
    req(app, "GET", uri, c, None).await
}

struct Setup {
    app: Router,
    cookie: String,
    project_id: String,
    fake: Arc<Mutex<Fake>>,
}
async fn setup() -> Setup {
    let root = temp_root();
    let dir = root.join("alpha");
    std::fs::create_dir_all(&dir).unwrap();
    let (url, fake) = spawn().await;
    let mut cfg = Config::for_test(&temp_db());
    cfg.opencode_url = url;
    cfg.opencode_password = Some("testpw".into());
    let app = build_app(cfg).await.unwrap();
    let (s, h, _b) = postj(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({"email":EMAIL,"name":"A","password":PASSWORD}),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let cookie = h
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .find(|p| p.trim().starts_with("session="))
        .unwrap()
        .trim()
        .to_owned();
    let (s, _h, proj) = postj(
        app.clone(),
        "/api/projects",
        &json!({"name":"Alpha","directory":dir.display().to_string()}),
        Some(&cookie),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{proj}");
    Setup {
        app,
        cookie,
        project_id: proj["id"].as_str().unwrap().to_owned(),
        fake,
    }
}
async fn board(app: Router, c: &str, pid: &str) -> Value {
    let (s, _h, b) = getj(app, &format!("/api/projects/{pid}/board"), Some(c)).await;
    assert_eq!(s, StatusCode::OK, "{b}");
    b
}
fn list_id(b: &Value, kind: &str) -> String {
    b["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["kind"] == kind)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}
async fn dispatch_card(s: &Setup) -> (String, String) {
    let (st, _h, card) = postj(
        s.app.clone(),
        "/api/cards",
        &json!({"project_id":s.project_id,"title":"Source card","description":"do source work"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{card}");
    let cid = card["id"].as_str().unwrap().to_owned();
    let b = board(s.app.clone(), &s.cookie, &s.project_id).await;
    let ready = list_id(&b, "ready");
    let (st, _h, _b) = req(
        s.app.clone(),
        "PATCH",
        &format!("/api/cards/{cid}"),
        Some(&s.cookie),
        Some(&json!({"list_id":ready})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _h, tick) = postj(
        s.app.clone(),
        "/api/coordinator/tick",
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "tick {tick}");
    assert_eq!(tick["dispatched"], json!(1), "{tick}");
    let (st, _h, card) = getj(s.app.clone(), &format!("/api/cards/{cid}"), Some(&s.cookie)).await;
    assert_eq!(st, StatusCode::OK);
    let sid = card["session_id"].as_str().unwrap().to_owned();
    (cid, sid)
}

#[tokio::test]
async fn generate_returns_draft_and_never_prompts() {
    let s = setup().await;
    let (cid, sid) = dispatch_card(&s).await;
    let prompts_before = s.fake.lock().unwrap().prompt_bodies.len();
    let (st, _h, body) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/session-generate"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "generate {body}");
    assert_eq!(body["title"], json!("Generated title"), "{body}");
    assert!(
        body["description"]
            .as_str()
            .unwrap()
            .contains("Markdown body"),
        "{body}"
    );
    assert_eq!(body["source_session_id"], json!(sid), "{body}");
    assert_eq!(body["session_id"], json!(sid), "{body}");
    let (gen_paths, gen_len, prompt_len, calls) = {
        let stt = s.fake.lock().unwrap();
        (
            stt.generate_paths.clone(),
            stt.generate_bodies.len(),
            stt.prompt_bodies.len(),
            stt.calls.clone(),
        )
    };
    assert_eq!(gen_paths, vec![sid.clone()], "calls {calls:?}");
    assert_eq!(gen_len, 1);
    assert_eq!(
        prompt_len, prompts_before,
        "generate must never prompt source session, calls {calls:?}"
    );
    // No card created by generation alone
    let b = board(s.app.clone(), &s.cookie, &s.project_id).await;
    let backlog = b["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["kind"] == "backlog")
        .unwrap();
    assert_eq!(
        backlog["cards"].as_array().unwrap().len(),
        0,
        "generation alone must not create a card: {b}"
    );
}

#[tokio::test]
async fn generate_plain_text_and_guards() {
    let s = setup().await;
    let (cid, _sid) = dispatch_card(&s).await;
    s.fake.lock().unwrap().generate_text =
        Some("# Plain heading title\n\n## Details\n\nSome markdown body".to_owned());
    let (st, _h, body) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/generate-task"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["title"], json!("Plain heading title"), "{body}");
    assert!(
        body["description"]
            .as_str()
            .unwrap()
            .contains("Some markdown body"),
        "{body}"
    );

    // unauth
    let (st, _h, _b) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/session-generate"),
        &json!({}),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // unknown
    let unk = Uuid::new_v4().to_string();
    let (st, _h, _b) = postj(
        s.app.clone(),
        &format!("/api/cards/{unk}/session-generate"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // no session
    let (st, _h, fresh) = postj(
        s.app.clone(),
        "/api/cards",
        &json!({"project_id":s.project_id,"title":"Fresh"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let fid = fresh["id"].as_str().unwrap();
    let (st, _h, body) = postj(
        s.app.clone(),
        &format!("/api/cards/{fid}/session-generate"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("no session"),
        "{body}"
    );
    // upstream failure -> 502
    s.fake.lock().unwrap().fail_generate = true;
    let (st, _h, _b) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/session-generate"),
        &json!({}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn create_card_links_source_session_in_backlog() {
    let s = setup().await;
    let (cid, sid) = dispatch_card(&s).await;
    let (st,_h,card)=postj(s.app.clone(),"/api/cards",&json!({"project_id":s.project_id,"title":"Generated title","description":"## Summary","source_session_id":sid,"source_card_id":cid}),Some(&s.cookie)).await;
    assert_eq!(st, StatusCode::CREATED, "{card}");
    assert_eq!(card["source_session_id"], json!(sid), "{card}");
    assert_eq!(card["source_card_id"], json!(cid), "{card}");
    assert!(
        card["session_id"].is_null(),
        "linked backlog card must not claim dispatch session: {card}"
    );
    let nid = card["id"].as_str().unwrap().to_owned();
    let b = board(s.app.clone(), &s.cookie, &s.project_id).await;
    let backlog = b["lists"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["kind"] == "backlog")
        .unwrap();
    assert!(
        backlog["cards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["id"] == nid),
        "new card must be in backlog: {b}"
    );

    // Dual-purpose endpoint with title creates linked backlog card directly
    let (st, _h, created) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/create-task-from-session"),
        &json!({"title":"Direct created","description":"body"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    assert_eq!(created["source_session_id"], json!(sid), "{created}");
    assert_eq!(created["title"], json!("Direct created"), "{created}");
}

#[tokio::test]
async fn create_task_from_session_applies_default_agent_and_forwards_explicit_pin() {
    let s = setup().await;
    let (cid, _sid) = dispatch_card(&s).await;

    // No pinned_agent_id and no project default override: the new card
    // pins the built-in build sentinel.
    let (st, _h, created) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/create-task-from-session"),
        &json!({"title":"Default agent task","description":"body"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    assert_eq!(created["pinned_agent_id"],json!("build"),"create-task-from-session without pinned_agent_id should pin built-in build by default: {created}");
    let (st, _h, fetched) = getj(
        s.app.clone(),
        &format!("/api/cards/{}", created["id"].as_str().unwrap()),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{fetched}");
    assert_eq!(
        fetched["pinned_agent_id"],
        json!("build"),
        "fetched create-task-from-session card should pin build: {fetched}"
    );

    // Explicit null must be forwarded through create-from-session, not
    // dropped and replaced by the default.
    let (st, _h, created) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/create-task-from-session"),
        &json!({"title":"Explicit unassigned task","description":"body","pinned_agent_id":null}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    assert!(created["pinned_agent_id"].is_null(),"explicit pinned_agent_id null via create-task-from-session should leave the card unassigned: {created}");
    let (st, _h, fetched) = getj(
        s.app.clone(),
        &format!("/api/cards/{}", created["id"].as_str().unwrap()),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{fetched}");
    assert!(
        fetched["pinned_agent_id"].is_null(),
        "fetched card with explicit null pin should stay unassigned: {fetched}"
    );

    // Explicit build stays build.
    let (st, _h, created) = postj(
        s.app.clone(),
        &format!("/api/cards/{cid}/create-task-from-session"),
        &json!({"title":"Explicit build task","description":"body","pinned_agent_id":"build"}),
        Some(&s.cookie),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["pinned_agent_id"],
        json!("build"),
        "explicit pinned_agent_id build via create-task-from-session should pin build: {created}"
    );
}
