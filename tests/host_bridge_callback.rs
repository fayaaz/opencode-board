//! The per-run host-operation callback flow is removed.
//!
//! Deterministic host operations now run in the host OpenCode session shell as
//! `board host-op <operation> --args-json <json>` and return a structured JSON
//! envelope in the shell message. There is no `board-host-operation` prompt
//! block, no one-time callback token and no
//! `POST /api/host-operations/{run_id}/complete` route. This file pins that the
//! removed route cannot be used even with a valid-looking token/body.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-host-op-callback-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn callback_request(run_id: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/api/host-operations/{run_id}/complete"))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::from(body.to_string())).expect("request")
}

#[tokio::test]
async fn host_operation_callback_route_is_removed() {
    let db_url = temp_database_url();
    let app = build_app(Config::for_test(&db_url))
        .await
        .expect("build app");

    let token = "b".repeat(64);
    let body = json!({
        "run_id": "legacy-run",
        "card_id": "card-1",
        "project_id": "proj-1",
        "operation": "git",
        "ok": true,
        "result": { "success": true, "output": "clean" },
        "duration_ms": 12,
        "timed_out": false,
    });

    // Even with a valid-looking per-run token the old callback route must be
    // gone: host operations do not mint callback tokens any more.
    let (status, response) = send(
        app.clone(),
        callback_request("legacy-run", Some(&token), body.clone()),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "POST /api/host-operations/{{run_id}}/complete must be removed: {response}"
    );
    assert!(
        !response.to_string().contains(&token),
        "removed callback route must not echo any token: {response}"
    );

    // The same route is unavailable without a token (it is not an auth gate
    // any more, so it must not return 401/403 either).
    let (status, response) = send(app.clone(), callback_request("legacy-run", None, body)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "removed host-operation callback route must be 404 without a token too: {response}"
    );
}
