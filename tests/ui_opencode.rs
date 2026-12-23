//! UI look: the board should look like the OpenCode UI (its own dark
//! neutral greys on near-black, hairline borders, monospace meta text,
//! inverted primary actions — no blue-tinted SaaS panels), and new chat
//! messages should fade in quickly (160ms) without re-animating history.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!("opencode-board-ui-{}.sqlite", Uuid::new_v4()));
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
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn style_css_uses_opencode_dark_palette() {
    let app = test_app().await;
    let body = get_text(app, "/style.css").await;
    for needle in [
        "--bg: #000000",
        "#161616",
        "#242424",
        "#2e2e2e",
        "#fafafa",
        "ui-monospace",
    ] {
        assert!(body.contains(needle), "style.css should contain {needle:?}");
    }
    // The old blue-tinted panels and bright-blue accent are gone.
    for stale in [
        "#111318", "#1a1e27", "#222836", "#343b4d", "#3b82f6", "#6ea8fe",
    ] {
        assert!(
            !body.contains(stale),
            "style.css should no longer contain {stale:?}"
        );
    }
    // Existing chat/session hooks stay styled.
    for needle in [
        ".comment-bubble",
        ".comment-bubble-own",
        ".comment-bubble-outcome",
        ".session-viewer",
        ".sv-tool",
        ".sv-reasoning",
        ".chat-frame",
        ".chat-terminal",
        ".chat-tabs",
        ".chat-tab.is-active",
        ".card-agent-tree",
        ".card-agent-node",
    ] {
        assert!(body.contains(needle), "style.css should contain {needle:?}");
    }
    for stale in [
        ".now-chip",
        "#board-now-strip",
        ".session-chat-modal",
        ".session-chat-backdrop",
    ] {
        assert!(
            !body.contains(stale),
            "style.css should no longer contain {stale:?}"
        );
    }
}

#[tokio::test]
async fn new_chat_messages_fade_in_quickly() {
    let app = test_app().await;
    let body = get_text(app, "/style.css").await;
    assert!(
        body.contains("@keyframes chat-fade-in"),
        "style.css should define the chat fade keyframes"
    );
    assert!(
        body.contains(".chat-enter"),
        "style.css should style .chat-enter"
    );
    assert!(body.contains("160ms"), "chat fade should be quick (160ms)");
    assert!(body.contains("opacity"), "chat fade should animate opacity");
    assert!(
        body.contains("prefers-reduced-motion"),
        "chat fade should respect prefers-reduced-motion"
    );
}

#[tokio::test]
async fn app_js_fades_in_only_new_chat_messages_on_all_surfaces() {
    let app = test_app().await;
    let body = get_text(app, "/app.js").await;
    assert!(
        body.contains("chat-enter"),
        "app.js should tag new messages with chat-enter"
    );
    assert!(
        body.contains("fadeInNewChatMessages"),
        "app.js should have the new-message fade helper"
    );
    // Definition plus call sites on the optimistic coordinator message
    // and drawer comments. Transcript surfaces now fade new messages via
    // msgEnter (session transcript) and patchChatMessageList's enterClass
    // (coordinator stored messages) instead of full re-render fades —
    // same "only new messages animate" behaviour, incremental patching.
    let calls = body.matches("fadeInNewChatMessages(").count();
    assert!(
        calls >= 4,
        "app.js should call fadeInNewChatMessages on remaining re-render surfaces, got {calls}"
    );
    assert!(
        body.contains("msgEnter") && body.contains("enterClass"),
        "app.js should fade new transcript messages via msgEnter/patch enterClass"
    );
    for needle in ["coordinator-chat-message", "sv-user", "comment-bubble"] {
        assert!(
            body.contains(needle),
            "app.js should fade {needle:?} messages"
        );
    }
}

#[tokio::test]
async fn board_columns_flex_to_fill_widescreen_space() {
    let app = test_app().await;
    let body = get_text(app, "/style.css").await;
    // The base `.column` rule (not `.column:first-child`, `.column h3`, …
    // or the narrow-viewport override) should let columns grow equally to
    // fill the board area on a widescreen monitor, instead of the old
    // fixed `flex: 0 0 280px` capped at 320px that left the extra width
    // unused on the right.
    let start = body
        .find(".column {")
        .expect("style.css should contain a base .column rule");
    let end = body[start..]
        .find('}')
        .map(|offset| start + offset)
        .expect("style.css .column rule should be closed");
    let rule = &body[start..end];
    assert!(
        rule.contains("flex: 1 1 280px"),
        ".column should flex-grow from a 280px basis to fill widescreen space, got: {rule}"
    );
    assert!(
        rule.contains("min-width: 280px"),
        ".column should keep its 280px minimum so cards stay readable, got: {rule}"
    );
    assert!(
        !rule.contains("max-width"),
        ".column should have no max-width cap stopping it taking more space, got: {rule}"
    );
    // When even the minimum column width does not fit (narrow window), the
    // board container still scrolls horizontally rather than squashing.
    let container_start = body
        .find(".board-columns {")
        .expect("style.css should contain a .board-columns rule");
    let container_end = body[container_start..]
        .find('}')
        .map(|offset| container_start + offset)
        .expect("style.css .board-columns rule should be closed");
    let container_rule = &body[container_start..container_end];
    assert!(
        container_rule.contains("overflow-x: auto"),
        ".board-columns should scroll horizontally when columns cannot fit, got: {container_rule}"
    );
}

#[tokio::test]
async fn index_uses_opencode_block_logo() {
    let app = test_app().await;
    let body = get_text(app, "/").await;
    assert!(
        body.contains("app-logo"),
        "index should carry the OpenCode block logo"
    );
    assert!(
        body.contains("data-slot=\"code\""),
        "index logo should use the OpenCode mark paths"
    );
    assert!(
        body.contains("#000000"),
        "index should declare the black theme color"
    );
}
