//! RED-phase contract for deeper OpenCode terminal UI parity in chat,
//! including working slash commands on every chat surface/tab (follow-up to
//! OPENCO-177's single-page tabbed chat frame).
//!
//! Pins:
//! - live (not detached-template) inline slash command output elements inside
//!   the two live forms in `#chat-frame`;
//! - the DOM-free `// BEGIN chat-terminal-slash-pure` … `// END ...` pure block
//!   in `/app.js`, executed with `node` (fallback `gjs`), covering command
//!   filtering/ranking, slash token parsing, exact-Enter execution, canonical
//!   command resolution and per-surface command target routing;
//! - runtime wiring of the pure helpers into the shared composer menu, tab
//!   isolation and `@`-mention project/card resolution;
//! - CSS terminal-parity hooks for role glyphs, tool status icons, code
//!   blocks, slash menus, inline command output and caret/working animations.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::process::Command;
use tower::ServiceExt;
use uuid::Uuid;

const PURE_BEGIN: &str = "// BEGIN chat-terminal-slash-pure";
const PURE_END: &str = "// END chat-terminal-slash-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-terminal-ui-parity-{}.sqlite",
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

fn assert_lacks(body: &str, uri: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{uri} must NOT contain any of {needles:?}; present: {present:?}"
    );
}

/// Slice of HTML from the opening `<form>` carrying `id="<form_id>"` through
/// its closing `</form>`, so live-form assertions cannot be satisfied by the
/// detached `#chat-shell-template`.
fn form_block(html: &str, form_id: &str) -> String {
    let needle = format!("id=\"{form_id}\"");
    let pos = html
        .find(&needle)
        .unwrap_or_else(|| panic!("GET / should contain {needle}"));
    let open = html[..pos]
        .rfind('<')
        .unwrap_or_else(|| panic!("tag carrying {needle} has no opening '<'"));
    let close = html[pos..]
        .find("</form>")
        .unwrap_or_else(|| panic!("form carrying {needle} has no closing </form>"));
    html[open..pos + close + "</form>".len()].to_owned()
}

/// Extract `function <name>(...) { ... }` (or `async function <name>(...)`)
/// with brace matching that ignores braces inside JS strings and comments.
fn js_function_body<'a>(js: &'a str, name: &str) -> &'a str {
    let candidates = [
        format!("async function {name}("),
        format!("function {name}("),
    ];
    let (start, marker_len) = candidates
        .iter()
        .filter_map(|marker| js.find(marker).map(|pos| (pos, marker.len())))
        .min_by_key(|(pos, _)| *pos)
        .unwrap_or_else(|| panic!("expected a declaration of {name} in /app.js"));
    let open = start
        + marker_len
        + js[start + marker_len..]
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

fn slash_pure_block(js: &str) -> String {
    let begin = js
        .find(PURE_BEGIN)
        .unwrap_or_else(|| panic!("/app.js should contain {PURE_BEGIN:?}"));
    let start = begin + PURE_BEGIN.len();
    let end = js[start..]
        .find(PURE_END)
        .unwrap_or_else(|| panic!("/app.js should contain {PURE_END:?}"));
    js[start..start + end].to_owned()
}

fn strip_gjs_log_prefix(stdout: &str) -> String {
    const PREFIX: &str = "Gjs-Console-Message: ";
    stdout
        .lines()
        .map(|line| {
            let Some(rest) = line.strip_prefix(PREFIX) else {
                return line.to_owned();
            };
            match rest.find(": ") {
                Some(index) => rest[index + 2..].to_owned(),
                None => line.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run a JS harness with `node`, falling back to `gjs`, exactly like
/// `tests/chat_parity_audit.rs`. Returns `None` only when neither exists.
fn run_js_script(prefix: &str, script: &str, expected_marker: &str) -> Option<String> {
    let path = std::env::temp_dir().join(format!("{prefix}-{}.js", Uuid::new_v4()));
    std::fs::write(&path, script).expect("harness script should be writable");
    for runtime in ["node", "gjs"] {
        match Command::new(runtime).arg(&path).output() {
            Ok(output) => {
                let raw_stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let raw_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                let (stdout, stderr) = if runtime == "gjs" {
                    (
                        strip_gjs_log_prefix(&raw_stdout),
                        strip_gjs_log_prefix(&raw_stderr),
                    )
                } else {
                    (raw_stdout.clone(), raw_stderr.clone())
                };
                let combined = format!("{stdout}\n{stderr}");
                let _ = std::fs::remove_file(&path);
                assert!(
                    output.status.success() && combined.contains(expected_marker),
                    "JS harness ({runtime}) failed (status: {}):\nraw stdout:\n{raw_stdout}\nraw stderr:\n{raw_stderr}\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                return Some(combined);
            }
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => panic!("failed to spawn `{runtime}`: {e}"),
        }
    }
    let _ = std::fs::remove_file(&path);
    None
}

#[tokio::test]
async fn live_chat_frame_forms_have_inline_slash_command_output() {
    let app = test_app().await;
    let html = get_ok_text(app, "/").await;
    assert_contains_all(
        &html,
        "GET /",
        &[
            r#"id="chat-frame""#,
            r#"id="chat-tabs""#,
            r#"<template id="chat-shell-template">"#,
        ],
    );
    let template_at = html
        .find(r#"<template id="chat-shell-template">"#)
        .expect("template marker located above");
    let frame_at = html
        .find(r#"id="chat-frame""#)
        .expect("chat frame located above");
    assert!(
        frame_at < template_at,
        "live #chat-frame must precede #chat-shell-template"
    );

    for (form_id, menu_id, output_id) in [
        (
            "coordinator-chat-form",
            "coordinator-chat-composer-menu",
            "coordinator-chat-command-output",
        ),
        (
            "session-chat-form",
            "session-chat-composer-menu",
            "session-chat-command-output",
        ),
    ] {
        let form = form_block(&html, form_id);
        assert_contains_all(
            &form,
            &format!("GET / live #{form_id}"),
            &[
                &format!("id=\"{menu_id}\""),
                &format!("id=\"{output_id}\""),
                r#"class="chat-command-output""#,
                "hidden",
            ],
        );
        let output_pos = form
            .find(&format!("id=\"{output_id}\""))
            .expect("output id located in live form");
        let tag_start = form[..output_pos].rfind('<').expect("output opening tag");
        let tag_end = form[output_pos..].find('>').expect("output tag end");
        let tag = &form[tag_start..output_pos + tag_end + 1];
        assert!(
            tag.contains(r#"class="chat-command-output""#) && tag.contains("hidden"),
            "live #{output_id} tag must carry class=\"chat-command-output\" and hidden: {tag}"
        );
        let form_pos = html
            .find(&format!("id=\"{form_id}\""))
            .expect("live form located above");
        assert!(
            form_pos < template_at,
            "live #{form_id} must exist outside #chat-shell-template"
        );
    }
}

#[tokio::test]
async fn app_js_wires_terminal_slash_commands_across_chat_surfaces() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    assert_contains_all(&js, "GET /app.js", &[PURE_BEGIN, PURE_END]);

    let pure = slash_pure_block(&js);
    assert_contains_all(
        &pure,
        "chat-terminal-slash-pure block",
        &[
            "function chatSlashFilterCommands(",
            "function chatSlashTokenAt(",
            "function chatSlashEnterActsAsExecute(",
            "function chatSlashResolveCommand(",
            "function chatSlashCommandTarget(",
        ],
    );

    let update_menu = js_function_body(&js, "updateChatComposerMenu");
    assert_contains_all(
        update_menu,
        "updateChatComposerMenu",
        &["chatSlashTokenAt", "chatSlashFilterCommands"],
    );

    let render_menu = js_function_body(&js, "renderChatComposerMenu");
    assert_contains_all(
        render_menu,
        "renderChatComposerMenu",
        &[
            r#"<span class="chat-composer-menu-glyph" aria-hidden="true">❯</span>"#,
            "is-menu-open",
        ],
    );
    assert!(
        render_menu.to_lowercase().contains("hint"),
        "renderChatComposerMenu should update the composer hint with a menu hint constant: {render_menu}"
    );

    let hide_menu = js_function_body(&js, "hideChatComposerMenu");
    assert_contains_all(
        hide_menu,
        "hideChatComposerMenu",
        &["is-menu-open", "hidden = true"],
    );
    assert!(
        hide_menu.to_lowercase().contains("hint"),
        "hideChatComposerMenu should restore the default composer hint: {hide_menu}"
    );

    let keydown = js_function_body(&js, "handleChatComposerMenuKeydown");
    assert_contains_all(
        keydown,
        "handleChatComposerMenuKeydown",
        &[
            "\"ArrowDown\"",
            "\"ArrowUp\"",
            "\"Home\"",
            "\"End\"",
            "\"PageUp\"",
            "\"PageDown\"",
            "\"Tab\"",
            "\"Escape\"",
            "\"Enter\"",
            "chatSlashEnterActsAsExecute",
        ],
    );

    let submit = js_function_body(&js, "submitChatSlashCommand");
    assert_contains_all(
        submit,
        "submitChatSlashCommand",
        &[
            "chatSlashResolveCommand",
            "chatSlashCommandTarget",
            "activeSessionChatCardId",
            "renderChatCommandOutput",
            "clearChatCommandOutput",
        ],
    );
    assert_lacks(
        submit,
        "submitChatSlashCommand",
        &["/api/cards/${currentCard.id}/session-command"],
    );

    let render_output = js_function_body(&js, "renderChatCommandOutput");
    assert_contains_all(
        render_output,
        "renderChatCommandOutput",
        &["is-error", "hidden = false"],
    );
    let clear_output = js_function_body(&js, "clearChatCommandOutput");
    assert_contains_all(clear_output, "clearChatCommandOutput", &["hidden = true"]);
    assert_contains_all(
        &js,
        "GET /app.js live command output element ids",
        &[
            "coordinator-chat-command-output",
            "session-chat-command-output",
        ],
    );

    let activate = js_function_body(&js, "activateChatTab");
    assert_contains_all(
        activate,
        "activateChatTab",
        &["hideChatComposerMenu", "clearChatCommandOutput"],
    );

    let mentions = js_function_body(&js, "chatMentionItems");
    assert_contains_all(mentions, "chatMentionItems", &["activeSessionChatCardId"]);
}

#[tokio::test]
async fn style_css_has_terminal_parity_hooks() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            // Existing OPENCO-177 terminal rules stay intact.
            ".chat-terminal { font-family: var(--font-mono); }",
            // Role glyph pseudo-elements.
            ".chat-terminal .sv-user .chat-message-role::before",
            ".chat-terminal .sv-assistant > .chat-message-role::before",
            // Tool status icons.
            ".chat-terminal .sv-tool-icon",
            ".chat-terminal .sv-tool-completed .sv-tool-icon",
            ".chat-terminal .sv-tool-error .sv-tool-icon",
            ".chat-terminal .sv-tool-running .sv-tool-icon",
            // Code block terminal styling.
            ".chat-terminal .sv-code-block",
            ".chat-terminal .sv-code-head",
            ".chat-terminal .sv-code-lang",
            // Slash menu terminal styling.
            ".chat-terminal .chat-composer-menu",
            ".chat-terminal .chat-composer-menu-item",
            ".chat-composer-menu-glyph",
            ".chat-terminal .chat-composer-hint.is-menu-open",
            // Inline command output.
            ".chat-command-output",
            ".chat-command-output[hidden]",
            ".chat-command-output.is-error",
            // Terminal caret / working indicators.
            "@keyframes chat-terminal-caret",
            "@keyframes chat-terminal-working",
            ".chat-terminal .chat-shell-status.is-running::after",
        ],
    );
    assert!(
        css_rule(&css, ".chat-terminal .chat-shell-status.is-running::after")
            .contains("chat-terminal-caret"),
        "running terminal status should animate with chat-terminal-caret"
    );
}

const PURE_DRIVER: &str = r##"
(function () {
  function assert(cond, label) { if (!cond) throw new Error(label); }
  function eq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var b = JSON.stringify(expected);
    assert(a === b, label + ": expected " + b + ", got " + a);
  }
  function names(cmds) {
    var out = [];
    for (var i = 0; i < cmds.length; i += 1) out.push(cmds[i].name);
    return out;
  }
  var commands = [
    { name: "help", description: "Show available commands" },
    { name: "theme", description: "Change the theme" },
    { name: "load", description: "Load a file" },
    { name: "unload", description: "Remove loaded context" },
    { name: "clear", description: "Clear the transcript" }
  ];

  // Filter: empty query preserves original order; new array; no mutation.
  var all = chatSlashFilterCommands(commands, "");
  assert(all !== commands, "chatSlashFilterCommands should return a new array");
  eq(names(all), ["help", "theme", "load", "unload", "clear"], "empty query returns all in order");
  eq(names(chatSlashFilterCommands(commands, "  /  ")), ["help", "theme", "load", "unload", "clear"], "slash-only query returns all");
  eq(names(commands), ["help", "theme", "load", "unload", "clear"], "filter must not mutate commands");

  // Ranking: name startsWith (0) < name includes (1) < description includes (2).
  eq(names(chatSlashFilterCommands(commands, "/he")), ["help", "theme", "clear"], "/he rank and match");
  eq(names(chatSlashFilterCommands(commands, "HELP")), ["help"], "uppercase query is case-insensitive");
  eq(names(chatSlashFilterCommands(commands, "  /th  ")), ["theme", "clear"], "trimmed query");
  eq(names(chatSlashFilterCommands(commands, "/zzz")), [], "nonmatch omitted");

  // Token parsing.
  eq(chatSlashTokenAt("/"), { query: "" }, "bare slash token");
  eq(chatSlashTokenAt("/he"), { query: "he" }, "slash word token");
  eq(chatSlashTokenAt("/he world", 3), { query: "he" }, "caret before space");
  eq(chatSlashTokenAt("/HELP-1_a", 4), { query: "HEL" }, "caret mid-token");
  eq(chatSlashTokenAt("/he", NaN), { query: "he" }, "non-finite caret defaults to end");
  eq(chatSlashTokenAt("/he", undefined), { query: "he" }, "undefined caret defaults to end");
  eq(chatSlashTokenAt(" /he"), null, "leading space is not a slash command");
  eq(chatSlashTokenAt("hi /he"), null, "mid-text slash is not a slash command");
  eq(chatSlashTokenAt("/he world"), null, "default caret after a trailing argument");
  eq(chatSlashTokenAt("/a.b"), null, "punctuation outside [A-Za-z0-9_-]");

  // Exact-enter behaviour.
  assert(chatSlashEnterActsAsExecute("slash", "help", "/help", 5) === true, "exact /help executes");
  assert(chatSlashEnterActsAsExecute("slash", "/help", "/help", 5) === true, "itemName leading slash normalized");
  assert(chatSlashEnterActsAsExecute("slash", "HELP", "/help", 5) === true, "exact match is case-insensitive");
  assert(chatSlashEnterActsAsExecute("slash", "help", "/he", 3) === false, "partial /he only completes");
  assert(chatSlashEnterActsAsExecute("slash", "help", "/", 1) === false, "bare / only completes");
  assert(chatSlashEnterActsAsExecute("mention", "help", "/help", 5) === false, "non-slash menu never executes");
  assert(chatSlashEnterActsAsExecute(null, "help", "/help", 5) === false, "null menu kind never executes");
  assert(chatSlashEnterActsAsExecute("slash", "help", "@help", 5) === false, "mention token never executes");

  // Canonical command resolution.
  eq(chatSlashResolveCommand(commands, "/HELP"), commands[0], "case-insensitive with leading slash");
  eq(chatSlashResolveCommand(commands, "  theme  "), commands[1], "trimmed canonical lookup");
  assert(chatSlashResolveCommand(commands, "missing") === null, "unknown command resolves null");
  assert(chatSlashResolveCommand(commands, "/") === null, "bare slash resolves null");

  // Target routing for slash command execution.
  eq(
    chatSlashCommandTarget("session", "proj-1", "card-42", ""),
    { ok: true, url: "/api/cards/card-42/session-command" },
    "session targets the given card"
  );
  eq(
    chatSlashCommandTarget("session", "proj-1", "a/b c", ""),
    { ok: true, url: "/api/cards/a%2Fb%20c/session-command" },
    "card id is URL-encoded"
  );
  var viewed = chatSlashCommandTarget("session", "proj-1", "card-42", "ses_view");
  assert(viewed.ok === false && typeof viewed.error === "string" && viewed.error.length > 0, "viewed sub-session needs an error");
  assert(/session/i.test(viewed.error) && /go back/i.test(viewed.error), "viewed sub-session error mentions session/go back: " + viewed.error);
  var noCard = chatSlashCommandTarget("session", "proj-1", "", "");
  assert(noCard.ok === false && typeof noCard.error === "string" && noCard.error.length > 0, "session without card needs an error");
  eq(
    chatSlashCommandTarget("coordinator", "proj-1", "card-42", "ses_view"),
    { ok: true, url: "/api/projects/proj-1/coordinator-command" },
    "coordinator targets the project"
  );
  var noProject = chatSlashCommandTarget("coordinator", "", "", "");
  assert(noProject.ok === false && typeof noProject.error === "string" && noProject.error.length > 0, "coordinator without project needs an error");
  var unknown = chatSlashCommandTarget("unknown", "proj-1", "card-42", "");
  assert(unknown.ok === false && typeof unknown.error === "string" && unknown.error.length > 0, "unknown surface needs an error");

  if (typeof print === "function") print("CHAT_TERMINAL_SLASH_PURE_OK");
  else console.log("CHAT_TERMINAL_SLASH_PURE_OK");
})();
"##;

#[tokio::test]
async fn chat_terminal_slash_pure_block_behaves_like_terminal() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let pure = slash_pure_block(&js);
    let script = format!("{pure}\n{PURE_DRIVER}\n");
    let Some(output) = run_js_script(
        "opencode-board-chat-terminal-slash-pure",
        &script,
        "CHAT_TERMINAL_SLASH_PURE_OK",
    ) else {
        eprintln!("skipping pure-block harness: neither node nor gjs found");
        return;
    };
    assert!(
        output.contains("CHAT_TERMINAL_SLASH_PURE_OK"),
        "pure slash block harness should finish: {output}"
    );
}
