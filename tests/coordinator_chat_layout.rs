//! Coordinator chat placement and frame.
//!
//! The coordinator chat used to sit *below* the kanban board and grow with the
//! conversation, pushing the composer and the rest of the page around. This
//! contract pins the layout change:
//!
//! - `GET /` places `#coordinator-chat-section` above the board filters and
//!   the board columns (the top of the board area), not below them.
//! - The section is a fixed-height frame (`height:` on the shell) and its
//!   transcript scrolls inside that frame (`overflow-y: auto`) instead of the
//!   page growing with every message.
//! - The collapsible body wrapper still hides correctly when the toggle adds
//!   the `hidden` attribute (an author `display: flex` must not defeat it).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-chat-layout-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn get_ok_text(app: Router, uri: &str) -> String {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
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

/// Return the declarations of the first rule whose selector is exactly
/// `selector`.
fn css_rule<'a>(css: &'a str, selector: &str) -> &'a str {
    let mut search_from = 0;
    while let Some(rel) = css[search_from..].find(selector) {
        let start = search_from + rel;
        let at_rule_start = start == 0
            || css.as_bytes()[start - 1].is_ascii_whitespace()
            || css.as_bytes()[start - 1] == b'}';
        if at_rule_start {
            if let Some(open_rel) = css[start..].find('{') {
                let open = start + open_rel;
                if css[start..open].trim() == selector {
                    if let Some(close_rel) = css[open..].find('}') {
                        return &css[open + 1..open + close_rel];
                    }
                }
            }
        }
        search_from = start + selector.len();
    }
    panic!("missing CSS rule for selector {selector}");
}

fn has_declaration(block: &str, property: &str, value: &str) -> bool {
    block
        .split(';')
        .map(str::trim)
        .any(|decl| decl == format!("{property}: {value}") || decl == format!("{property}:{value}"))
}

#[tokio::test]
async fn coordinator_chat_sits_above_the_board() {
    let app = test_app().await;
    let html = get_ok_text(app, "/").await;

    let chat = html
        .find(r#"id="coordinator-chat-section""#)
        .expect("index.html should keep #coordinator-chat-section");
    let filters = html
        .find(r#"id="board-filters""#)
        .expect("index.html should keep #board-filters");
    let columns = html
        .find(r#"id="board-columns""#)
        .expect("index.html should keep #board-columns");

    assert!(
        chat < filters,
        "coordinator chat must sit above the board filters (chat at {chat}, filters at {filters})"
    );
    assert!(
        chat < columns,
        "coordinator chat must sit above the board columns (chat at {chat}, columns at {columns})"
    );
    assert_eq!(
        html.matches(r#"id="coordinator-chat-section""#).count(),
        1,
        "there should be exactly one live coordinator chat section"
    );
}

#[tokio::test]
async fn coordinator_chat_frame_has_fixed_height_and_scrolling_transcript() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    let section = css_rule(&css, "#coordinator-chat-section.chat-shell");
    let height_line = section
        .split(';')
        .map(str::trim)
        .find(|decl| decl.starts_with("height:"))
        .unwrap_or_else(|| {
            panic!(
                "#coordinator-chat-section.chat-shell must declare a fixed height; rule: {section}"
            )
        });
    let height = height_line
        .trim_start_matches("height:")
        .trim()
        .trim_end_matches(';');
    // Resizable frame (OPENCO-58): height comes from the
    // `--coordinator-chat-height` custom property (set by the drag /
    // keyboard resize handle in app.js and persisted in localStorage),
    // falling back to the original explicit 360px default and clamped
    // between a 200px floor and 85vh so it can never cover the board.
    assert_eq!(
        height, "var(--coordinator-chat-height, 360px)",
        "coordinator chat frame height should be the resizable var with a 360px default, got {height:?}"
    );
    assert!(
        has_declaration(section, "min-height", "200px"),
        "resizable coordinator chat frame needs a minimum height; rule: {section}"
    );
    assert!(
        has_declaration(section, "max-height", "85vh"),
        "resizable coordinator chat frame needs a viewport-relative maximum height; rule: {section}"
    );
    let handle = css_rule(&css, ".coordinator-chat-resize-handle, .chat-resize-handle");
    assert!(
        has_declaration(handle, "cursor", "ns-resize"),
        "the coordinator chat resize handle should invite vertical resizing; rule: {handle}"
    );

    let body_wrap = css_rule(&css, "#coordinator-chat-section .chat-shell-body-wrap");
    assert!(
        has_declaration(body_wrap, "flex-direction", "column"),
        "chat body wrapper should lay out transcript and composer vertically; rule: {body_wrap}"
    );
    assert!(
        has_declaration(body_wrap, "min-height", "0"),
        "chat body wrapper must allow the transcript to shrink; rule: {body_wrap}"
    );
    assert!(
        css.contains("#coordinator-chat-section .chat-shell-body-wrap[hidden]"),
        "hidden coordinator chat body must still collapse despite the flex display"
    );
    let collapsed = css_rule(&css, "#coordinator-chat-section.chat-shell.chat-collapsed");
    assert!(
        has_declaration(collapsed, "height", "auto"),
        "collapsing the chat body should shrink the fixed frame back to its header; rule: {collapsed}"
    );

    let transcript = css_rule(&css, "#coordinator-chat-section .coordinator-chat-messages");
    assert!(
        has_declaration(transcript, "flex", "1"),
        "transcript should fill the fixed frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "min-height", "0"),
        "transcript must be allowed to shrink inside the frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "overflow-y", "auto"),
        "transcript should scroll inside the frame; rule: {transcript}"
    );
    assert!(
        has_declaration(transcript, "max-height", "none"),
        "transcript must not keep its old content-driven max-height; rule: {transcript}"
    );
}

#[tokio::test]
async fn chat_toggle_collapses_the_fixed_frame() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    assert!(
        js.contains("chat-collapsed"),
        "the coordinator chat toggle should collapse the fixed-height frame, not just hide its body"
    );
    assert!(
        js.contains("coordinator-chat-section"),
        "the toggle should address the fixed-height coordinator chat section"
    );
}
