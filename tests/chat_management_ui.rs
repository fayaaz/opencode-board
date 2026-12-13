//! Chat management UI static-contract tests (transcript UX).
//!
//! Pins the frontend contract for the transcript management acceptance items
//! shared by BOTH chat surfaces (the live coordinator chat and the card
//! session chat, which share `#chat-shell-template` +
//! `renderChatMessages`/`sessionMessageElement`):
//! 1. Copy buttons for messages and code blocks.
//! 2. Find-in-transcript with next/prev + highlight, keeping jump-to-latest.
//! 3. Per-message metadata (agent, provider/model#variant, time,
//!    tokens/cost when provided) on user AND assistant messages, consistent
//!    with the session header.
//!
//! The harness mirrors tests/chat_parity.rs: in-process Axum app via
//! `Config::for_test`, `oneshot` GETs of the embedded static assets, and
//! substring assertions over `/`, `/app.js` and `/style.css`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-management-ui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_text(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET {uri} should be 200 unauthenticated"
    );
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?}"
    );
}

async fn assets() -> (String, String, String) {
    let app = test_app().await;
    let index = get_text(app.clone(), "/").await;
    let js = get_text(app.clone(), "/app.js").await;
    let css = get_text(app, "/style.css").await;
    (index, js, css)
}

/// Slice `body` from `start` (inclusive) up to `end` (exclusive).
fn region<'a>(body: &'a str, start: &str, end: &str) -> &'a str {
    let start_idx = body
        .find(start)
        .unwrap_or_else(|| panic!("expected marker {start:?} in body"));
    let rest = &body[start_idx..];
    let end_idx = rest
        .find(end)
        .unwrap_or_else(|| panic!("expected marker {end:?} after {start:?}"));
    &rest[..end_idx]
}

/// Extract a JS function body (`function name(...) { ... }`) with brace
/// matching, so assertions are scoped to that function only.
fn js_function_body<'a>(js: &'a str, name: &str) -> &'a str {
    let marker = format!("function {name}(");
    let start = js
        .find(&marker)
        .unwrap_or_else(|| panic!("expected `{marker}` in /app.js"));
    let open = start
        + js[start..]
            .find('{')
            .unwrap_or_else(|| panic!("expected a body for {name}"));
    let mut depth = 0usize;
    for (offset, ch) in js[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &js[open..open + offset + 1];
                }
            }
            _ => {}
        }
    }
    panic!("unterminated body for {name}");
}

/// Acceptance 1: copy affordances for messages and code blocks exist in JS.
#[tokio::test]
async fn copy_affordances_are_defined() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "copyChatText",
            "chatCopyButton",
            // Modern clipboard API plus a fallback path for insecure/legacy
            // contexts.
            "navigator.clipboard.writeText",
            "execCommand",
            // Copy buttons on message elements and on rendered code blocks.
            "chat-copy-btn",
            "sv-code-copy-btn",
            "decorateCodeBlocks",
        ],
    );
    // The copy button is attached inside the shared message renderer, so
    // both chat surfaces get it.
    let renderer = js_function_body(&js, "sessionMessageElement");
    assert_contains_all(renderer, "sessionMessageElement()", &["chatCopyButton"]);
}

/// Acceptance 1: copy buttons are styled.
#[tokio::test]
async fn copy_affordance_css() {
    let (_index, _js, css) = assets().await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[".chat-copy-btn", ".sv-code-copy-btn"],
    );
}

/// Acceptance 2: the find bar markup lives on BOTH the live coordinator
/// surface and the shared `#chat-shell-template`, and jump-to-latest is
/// retained on both.
#[tokio::test]
async fn find_bar_markup_on_both_chat_surfaces() {
    let (index, _js, _css) = assets().await;
    let find_bar = [
        "chat-find-bar",
        "chat-find-input",
        "chat-find-prev",
        "chat-find-next",
        "chat-find-count",
    ];
    // Live coordinator surface (before the shared template).
    let live = region(
        &index,
        r#"id="coordinator-chat-section""#,
        r#"id="chat-shell-template""#,
    );
    assert_contains_all(live, "GET / (live coordinator surface)", &find_bar);
    assert_contains_all(
        live,
        "GET / (live coordinator surface)",
        &["chat-jump-latest"],
    );
    // Shared shell template (cloned for the card session surface).
    let template = region(
        &index,
        r#"id="chat-shell-template""#,
        "</template>",
    );
    assert_contains_all(template, "GET / (#chat-shell-template)", &find_bar);
    assert_contains_all(
        template,
        "GET / (#chat-shell-template)",
        &["chat-jump-latest"],
    );
}

/// Acceptance 2: find-in-transcript behaviour hooks (apply/clear/next/prev,
/// hit highlighting with a current hit).
#[tokio::test]
async fn find_in_transcript_hooks() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "applyChatFind",
            "clearChatFind",
            "chatFindNext",
            "chatFindPrev",
            "chat-find-hit",
            "is-current",
        ],
    );
}

/// Acceptance 2: find-hit highlight styles, including the current hit.
#[tokio::test]
async fn find_highlight_css() {
    let (_index, _js, css) = assets().await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[".chat-find-hit", ".chat-find-hit.is-current"],
    );
}

/// Acceptance 3: per-message metadata is rendered by the shared renderer for
/// BOTH user and assistant messages, with the model label going through
/// `formatProviderModel` (provider/model#variant) via `sessionModelRef`.
#[tokio::test]
async fn per_message_metadata_renders_for_both_roles() {
    let (_index, js, _css) = assets().await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "sessionUsageLabel",
            "sv-meta-agent",
            "sv-meta-model",
            "sv-meta-time",
            "sv-meta-usage",
        ],
    );

    let user_branch = region(
        &js,
        r#"if (kind === "user")"#,
        r#"} else if (kind === "assistant")"#,
    );
    assert_contains_all(
        user_branch,
        "GET /app.js (user branch of sessionMessageElement)",
        &[
            "sv-meta",
            "sv-meta-agent",
            "sv-meta-model",
            "sv-meta-time",
            "sv-meta-usage",
            "sessionModelRef",
            "sessionTimeLabel",
            "sessionUsageLabel",
        ],
    );

    let assistant_branch = region(
        &js,
        r#"} else if (kind === "assistant")"#,
        r#"const holder = document.createElement("div");"#,
    );
    assert_contains_all(
        assistant_branch,
        "GET /app.js (assistant branch of sessionMessageElement)",
        &[
            "sv-meta",
            "sv-meta-agent",
            "sv-meta-model",
            "sv-meta-time",
            "sv-meta-usage",
            "sessionModelRef",
            "sessionTimeLabel",
            "sessionUsageLabel",
        ],
    );

    // The model label is normalised as provider/model#variant.
    let model_ref = js_function_body(&js, "sessionModelRef");
    assert_contains_all(
        model_ref,
        "sessionModelRef()",
        &["formatProviderModel"],
    );
}

/// Acceptance 3: the usage label reads `tokens` and `cost` from a message
/// (both are optional upstream data, rendered only when provided).
#[tokio::test]
async fn usage_label_reads_tokens_and_cost() {
    let (_index, js, _css) = assets().await;
    let usage_label = js_function_body(&js, "sessionUsageLabel");
    assert_contains_all(usage_label, "sessionUsageLabel()", &["tokens", "cost"]);
}

/// Acceptance 3: per-message metadata classes are styled.
#[tokio::test]
async fn per_message_metadata_css() {
    let (_index, _js, css) = assets().await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".sv-meta",
            ".sv-meta-agent",
            ".sv-meta-model",
            ".sv-meta-time",
            ".sv-meta-usage",
        ],
    );
}
