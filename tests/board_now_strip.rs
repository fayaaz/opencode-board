//! Regression guard (OPENCO-177): the compact "Now" in-play strip above the
//! board and the separate session-chat modal are gone. Agent / subagent status
//! is folded into the ticket cards themselves, and chat lives in the single
//! top `#chat-frame` with tabs.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-now-strip-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

/// GET without any auth cookie.
async fn get_text(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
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
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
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

fn assert_contains_none(context: &str, body: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{context} should NOT contain any of {needles:?}; present: {present:?}"
    );
}

/// Brace-matched `function <name>(...) { ... }` body, ignoring braces in
/// string literals and comments.
fn js_function_body<'a>(js: &'a str, name: &str) -> &'a str {
    let marker = format!("function {name}(");
    let start = js
        .find(&marker)
        .unwrap_or_else(|| panic!("expected `{marker}` in /app.js"));
    let open = start
        + js[start..]
            .find('{')
            .unwrap_or_else(|| panic!("expected a body for {name}"));
    let bytes = js.as_bytes();
    let mut i = open;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &js[open..i + 1];
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated body for {name}");
}

#[tokio::test]
async fn index_html_has_no_now_strip_or_session_modal() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/").await;
    assert_eq!(status, StatusCode::OK, "GET / body: {body}");
    assert_contains_none(
        "GET /",
        &body,
        &[
            "id=\"board-now-strip\"",
            "id=\"session-chat-modal\"",
            "id=\"session-chat-backdrop\"",
            "class=\"session-chat-backdrop\"",
        ],
    );
    assert_contains_all(
        "GET /",
        &body,
        &[
            "id=\"chat-frame\"",
            "id=\"chat-tabs\"",
            "id=\"board-filters\"",
            "id=\"board-columns\"",
        ],
    );
}

#[tokio::test]
async fn app_js_removes_strip_and_folds_agents_into_cards() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    assert_contains_none(
        "GET /app.js",
        &body,
        &[
            "renderBoardNowStrip",
            "board-now-strip",
            "now-chip",
            "now-agent-node",
        ],
    );
    assert_contains_all(
        "GET /app.js",
        &body,
        &[
            "card-agent-tree",
            "card-agent-node",
            "card-agent-running-dot",
            "quickViewTree",
            "quickViewTicketKey",
            "modelLogoInfo",
            "quickViewRoleLabel",
            "quickViewMotionClass",
            "cardIsInProgress",
            "child-session-badge",
            "running-badge",
            "In Progress",
            "Review",
            "Ready",
        ],
    );
}

#[tokio::test]
async fn css_removes_strip_styles_and_styles_card_agent_tree() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/style.css").await;
    assert_eq!(status, StatusCode::OK, "GET /style.css body: {body}");
    assert_contains_none(
        "GET /style.css",
        &body,
        &[".now-chip", "#board-now-strip", ".now-agent-node"],
    );
    assert_contains_all(
        "GET /style.css",
        &body,
        &[
            ".card-agent-tree",
            ".card-agent-node",
            ".card-agent-running-dot",
            "@media (prefers-reduced-motion",
            "@keyframes card-agent-",
        ],
    );
}

#[tokio::test]
async fn card_agent_indicators_use_board_data_and_respect_in_progress() {
    let app = test_app().await;
    let (status, _headers, body) = get_text(app, "/app.js").await;
    assert_eq!(status, StatusCode::OK, "GET /app.js body: {body}");
    // Definition plus a card-indicator call site => at least two occurrences.
    for name in [
        "quickViewTree(",
        "quickViewTicketKey(",
        "modelLogoInfo(",
        "quickViewRoleLabel(",
        "quickViewMotionClass(",
    ] {
        let count = body.matches(name).count();
        assert!(
            count >= 2,
            "GET /app.js should contain \"{name}\" at least twice \
             (definition + call site from renderCard / card indicator renderer); \
             found {count} occurrence(s)"
        );
    }
    let render_card = js_function_body(&body, "renderCard");
    assert_contains_all(
        "renderCard()",
        render_card,
        &[
            "quickViewTree",
            "card-agent-tree",
            "card-agent-node",
            "cardIsInProgress",
            "live_child_session_ids",
            "child-session-badge",
            "running-badge",
            "agent_model_badge",
        ],
    );
}
