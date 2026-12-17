//! Static UI-polish contracts for button alignment and consistency.
//!
//! These pin the niggles fixed in this ticket so they cannot silently come
//! back: the board toolbar groups its actions, chat-header controls lay out
//! as one row, checkbox labels stay inline, the "Jump to latest" pill is no
//! longer stretched by conflicting `left`/`right` rules, duplicate CSS rules
//! stay merged, and destructive/primary actions carry the right styles.
//!
//! Like the other UI tests these only read the embedded static assets over
//! HTTP (unauthenticated), so no browser is needed.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-ui-polish-{}.sqlite",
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

/// Declarations of the first rule whose selector is exactly `selector`.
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

/// Count top-level rule blocks whose selector is exactly `selector`.
fn rule_count(css: &str, selector: &str) -> usize {
    css.lines()
        .filter(|line| line.trim_start().starts_with(&format!("{selector} {{")))
        .count()
}

fn assert_contains_all(body: &str, uri: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{uri} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

#[tokio::test]
async fn toolbar_groups_its_actions_instead_of_spreading_them() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    let toolbar = css_rule(&css, ".board-toolbar");
    assert!(
        has_declaration(toolbar, "flex-wrap", "wrap"),
        "toolbar should wrap on narrow widths; rule: {toolbar}"
    );
    let title = css_rule(&css, ".board-toolbar h2");
    assert!(
        has_declaration(title, "margin-right", "auto"),
        "toolbar title should push every action to the right as one group; rule: {title}"
    );
    let actions = css_rule(&css, ".board-toolbar-actions");
    assert!(
        has_declaration(actions, "display", "flex"),
        "toolbar actions should wrap together as one group; rule: {actions}"
    );
}

#[tokio::test]
async fn chat_header_controls_align_in_one_row() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    let control = css_rule(&css, ".chat-shell-control");
    assert!(
        has_declaration(control, "flex-direction", "row"),
        "chat header label/select controls must stay on one line, not stack; rule: {control}"
    );
    let header = css_rule(&css, ".chat-shell-header");
    assert!(
        has_declaration(header, "flex-wrap", "wrap"),
        "chat header should wrap instead of overflowing; rule: {header}"
    );
    let composer = css_rule(&css, ".chat-shell-composer-row");
    assert!(
        has_declaration(composer, "align-items", "stretch"),
        "the composer input should share the action column's full height; rule: {composer}"
    );
}

#[tokio::test]
async fn checkbox_labels_are_inline_rows() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    let label = css_rule(&css, ".checkbox-label");
    assert!(
        has_declaration(label, "flex-direction", "row"),
        "checkbox labels should put the box beside its text; rule: {label}"
    );
    assert!(
        has_declaration(label, "align-items", "center"),
        "checkbox and text should be vertically centred; rule: {label}"
    );
    assert!(
        css.contains(".project-settings-dialog label:not(.checkbox-label)"),
        "the project settings dialog's stacked-label rule must not override checkbox rows"
    );
    assert!(
        !css.contains(".landing-setup-dialog"),
        "the standalone landing-setup dialog is gone; its CSS hooks must not survive"
    );
}

#[tokio::test]
async fn jump_to_latest_pill_has_a_single_positioning_rule() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    assert_eq!(
        rule_count(&css, ".chat-jump-latest"),
        1,
        "the jump-to-latest pill must have exactly one rule; a second `left` rule \
         stretched it across the transcript"
    );
    let jump = css_rule(&css, ".chat-jump-latest");
    assert!(
        has_declaration(jump, "right", "12px"),
        "pill should anchor to the bottom-right; rule: {jump}"
    );
    assert!(
        has_declaration(jump, "width", "auto"),
        "pill must keep its intrinsic width; rule: {jump}"
    );
    assert!(
        !jump.contains("left:"),
        "pill must not combine left and right positioning; rule: {jump}"
    );
}

#[tokio::test]
async fn duplicate_shell_rules_stay_merged() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    for selector in [
        ".chat-shell",
        ".chat-shell-header",
        ".chat-shell-transcript",
        ".chat-jump-latest",
        ".sv-unknown",
    ] {
        assert_eq!(
            rule_count(&css, selector),
            1,
            "{selector} should be declared once (later duplicates override earlier ones \
             in confusing ways)"
        );
    }
}

#[tokio::test]
async fn empty_status_line_does_not_reserve_space() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    let rule = css_rule(&css, ".message:empty");
    assert!(
        has_declaration(rule, "display", "none"),
        "an empty #app-message must not leave a gap under the header; rule: {rule}"
    );
}

#[tokio::test]
async fn card_and_drawer_action_rows_line_up() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    let card_btn = css_rule(&css, ".card-meta .card-chat-btn");
    assert!(
        has_declaration(card_btn, "align-self", "center"),
        "the card-face session button should align with its badges; rule: {card_btn}"
    );

    let note = css_rule(&css, ".drawer-actions-note");
    assert!(
        has_declaration(note, "flex", "1 1 100%"),
        "the include-comments note should own a full row instead of splitting button rows; \
         rule: {note}"
    );

    let settings = css_rule(&css, ".settings-actions");
    assert!(
        has_declaration(settings, "justify-content", "flex-end"),
        "modal footer actions should align to the right edge; rule: {settings}"
    );
    assert!(
        has_declaration(settings, "align-items", "center"),
        "modal footer actions should share one vertical centre; rule: {settings}"
    );
}

#[tokio::test]
async fn html_marks_checkbox_and_chat_control_variants() {
    let app = test_app().await;
    let html = get_ok_text(app, "/").await;
    assert_contains_all(
        &html,
        "GET /",
        &[
            r#"class="board-toolbar-actions""#,
            r#"<h2 class="chat-shell-title">Coordinator Chat</h2>"#,
            r#"<label class="chat-shell-control">Provider"#,
            r#"<label class="chat-shell-control">Session"#,
            r#"id="chat-model-save-btn" class="chat-shell-action""#,
            r#"id="drawer-approve-btn" class="primary""#,
            r#"id="drawer-delete-btn" class="danger""#,
            r#"class="drawer-actions drawer-actions-status""#,
            r#"class="drawer-actions drawer-actions-manage""#,
            r#"id="project-settings-save-btn" class="primary""#,
            r#"class="settings-actions""#,
        ],
    );
    assert_eq!(
        html.matches(r#"class="checkbox-label""#).count(),
        4,
        "every checkbox label in the settings forms should opt into the inline row style \
         (the 3 landing-setup checkboxes are gone)"
    );
}

#[tokio::test]
async fn js_styles_destructive_permission_replies_and_scopes_the_note() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    assert_eq!(
        js.matches(r#"if (reply === "reject") btn.className = "danger";"#)
            .count(),
        2,
        "both permission renderers (session transcript + inbox) should mark Reject destructive"
    );
    assert!(
        js.contains("includeCommentsLabel.hidden = currentCardKind !== \"review\";"),
        "the include-comments checkbox should only be offered where Request changes is available"
    );
}
