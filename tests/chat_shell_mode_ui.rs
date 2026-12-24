//! RED-phase tests for the chat shell-mode (`!command`) frontend contract
//! (companion to `tests/chat_shell_mode.rs`).
//!
//! Contract under test (future implementation — GREEN phase builds to this):
//!
//! 1. Pure DOM-free helpers in `static/app.js` inside
//!    `// BEGIN chat-shell-mode-pure` … `// END chat-shell-mode-pure`,
//!    executable with `node` (fallback `gjs`):
//!    - `chatShellModeParse(text)` → `{shell, command}`: a leading `!`,
//!      ignoring leading whitespace, enters shell mode; `command` is the
//!      text after `!` (trimmed); `"!"` alone has `command === ""`;
//!      non-leading `!` is ordinary chat text.
//!    - `chatShellModeEscape(text)` → `""` for shell text (Escape exits
//!      shell mode and clears the draft), unchanged otherwise.
//!    - `chatShellModeStripBang(text)` → the command text with the leading
//!      `!` removed (deleting `!` returns to chat without losing text).
//!    - `chatShellModeState(text, options)` → `{shell, command, label,
//!      hint, slashMenuEnabled, mentionMenuEnabled, historyEnabled,
//!      canExecute, readOnly}`; `options.readOnly` disables shell mode,
//!      while active shell mode shows a visible "Shell" label/hint,
//!      disables slash/@ menus and prompt history, and allows execution
//!      only when a non-empty command is present.
//!    - `chatShellModeTabStateInit/Set/Get/Clear(state, key, ...)` →
//!      per-tab/surface shell state isolation.
//! 2. Static HTML/CSS contract: the shared `#chat-shell-template` in
//!    `static/index.html` and both live chat surfaces carry a hidden
//!    "Shell" label slot (`coordinator-chat-shell-mode` /
//!    `session-chat-shell-mode` via `SESSION_CHAT_ID_MAP`), and
//!    `static/style.css` styles shell mode near the chat composer rules.
//! 3. DOM harness executing the real `static/app.js` (boot stripped) with
//!    a fake DOM + fake `fetch`: typing `!` toggles the visible Shell
//!    indicator/hint and `data-shell-mode`, suppresses slash/@ menus and
//!    prompt history, Enter POSTs `{command}` to
//!    `POST /api/projects/{id}/coordinator-chat/shell` or
//!    `POST /api/cards/{id}/session-shell` (never a prompt route and never
//!    leaking command/secret text into DOM attributes), Escape/deleting
//!    `!` returns to chat, Shift+Enter inserts a newline, read-only
//!    child/reviewer views never execute, per-tab state is isolated,
//!    failure results render inline command/exit/output, and success
//!    refreshes the transcript so `sessionShellMessageHtml` renders the
//!    shell message. Normal prompts are not regressed.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use tower::ServiceExt;
use uuid::Uuid;

const PURE_BEGIN: &str = "// BEGIN chat-shell-mode-pure";
const PURE_END: &str = "// END chat-shell-mode-pure";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-shell-mode-ui-{}.sqlite",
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

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn app_js_stripped() -> String {
    repo_file("static/app.js")
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n")
}

fn assert_contains_all(body: &str, context: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all of {needles:?}; missing: {missing:?} \
         (body is {} chars)",
        body.chars().count()
    );
}

fn assert_lacks(body: &str, context: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| body.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{context} must NOT contain {needles:?}; present: {present:?}"
    );
}

fn strip_gjs_log_prefix(raw: &str) -> String {
    const PREFIX: &str = "Gjs-Console-Message: ";
    raw.lines()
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

/// Run a JS harness with `node`, falling back to `gjs` (which prints
/// console.log to stderr with a prefix). Returns `None` only when neither
/// runtime is available, mirroring `tests/js_syntax.rs`.
fn run_js_script(prefix: &str, script: &str, expected_marker: &str) -> Option<String> {
    let path: PathBuf = std::env::temp_dir().join(format!("{prefix}-{}.js", Uuid::new_v4()));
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

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(PURE_BEGIN).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing `{PURE_BEGIN}`: the DOM-free chat shell-mode \
             pure block must exist, delimited by `{PURE_BEGIN}` and `{PURE_END}`"
        )
    });
    let body_start = begin + PURE_BEGIN.len();
    let end = source[body_start..]
        .find(PURE_END)
        .unwrap_or_else(|| panic!("static/app.js has `{PURE_BEGIN}` but is missing `{PURE_END}`"));
    source[body_start..body_start + end].to_owned()
}

// ---------------------------------------------------------------------------
// 1. Pure parser/mode/state helpers (DOM-free)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_shell_mode_pure_helpers_contract() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let block = extract_pure_block(&js);
    for name in [
        "function chatShellModeParse(",
        "function chatShellModeEscape(",
        "function chatShellModeStripBang(",
        "function chatShellModeState(",
        "function chatShellModeTabStateInit(",
        "function chatShellModeTabStateSet(",
        "function chatShellModeTabStateGet(",
        "function chatShellModeTabStateClear(",
    ] {
        assert_contains_all(&block, "chat-shell-mode-pure block", &[name]);
    }

    let script = format!("{block}\n{PURE_HARNESS_JS}\n");
    let Some(output) = run_js_script(
        "opencode-board-chat-shell-mode-pure",
        &script,
        "CHAT_SHELL_MODE_PURE_OK",
    ) else {
        eprintln!("skipping chat_shell_mode_pure_helpers_contract: neither node nor gjs found");
        return;
    };
    assert!(
        !output.contains("PURE_HARNESS_ERROR"),
        "chat-shell-mode pure harness reported a contract error:\n{output}"
    );
}

const PURE_HARNESS_JS: &str = r##"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error("PURE_HARNESS_ERROR " + label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) throw new Error("PURE_HARNESS_ERROR " + label + " expected truthy got " + JSON.stringify(value));
  }
  function assertFalse(value, label) {
    if (value) throw new Error("PURE_HARNESS_ERROR " + label + " expected falsy got " + JSON.stringify(value));
  }

  // --- parse -------------------------------------------------------------
  assertEq(chatShellModeParse("!git status"), { shell: true, command: "git status" }, "parse leading bang");
  assertEq(chatShellModeParse("  !ls -la  "), { shell: true, command: "ls -la" }, "parse leading whitespace before bang");
  assertEq(chatShellModeParse("!  echo hi  "), { shell: true, command: "echo hi" }, "parse whitespace after bang");
  assertEq(chatShellModeParse("!"), { shell: true, command: "" }, "parse bare bang");
  assertEq(chatShellModeParse("!   "), { shell: true, command: "" }, "parse bang and whitespace");
  assertEq(chatShellModeParse("hello !world"), { shell: false, command: "" }, "parse non-leading bang is chat");
  assertEq(chatShellModeParse(""), { shell: false, command: "" }, "parse empty");
  assertEq(chatShellModeParse("/help"), { shell: false, command: "" }, "parse slash chat");

  // --- escape / delete bang ---------------------------------------------
  assertEq(chatShellModeEscape("!git status"), "", "escape clears shell draft");
  assertEq(chatShellModeEscape("  !git status"), "", "escape clears whitespace shell draft");
  assertEq(chatShellModeEscape("hello chat"), "hello chat", "escape leaves chat text");
  assertFalse(chatShellModeParse(chatShellModeEscape("!git status")).shell, "escape returns to chat mode");
  assertEq(chatShellModeStripBang("!git status"), "git status", "deleting bang keeps command text");
  assertEq(chatShellModeStripBang("  !  git status  "), "git status", "deleting bang from indented command");
  assertFalse(chatShellModeParse(chatShellModeStripBang("!git status")).shell, "deleting bang returns to chat mode");

  // --- visible state -----------------------------------------------------
  var shell = chatShellModeState("!git status");
  assertTrue(shell.shell, "state shell active");
  assertEq(shell.command, "git status", "state command");
  assertTrue(String(shell.label || "").indexOf("Shell") >= 0, "state visible Shell label");
  assertTrue(String(shell.hint || "").indexOf("Shell") >= 0, "state visible Shell hint");
  assertTrue(String(shell.hint || "").toLowerCase().indexOf("enter to run") >= 0, "state shell execute hint");
  assertFalse(shell.slashMenuEnabled, "slash menu disabled in shell mode");
  assertFalse(shell.mentionMenuEnabled, "@ menu disabled in shell mode");
  assertFalse(shell.historyEnabled, "prompt history disabled in shell mode");
  assertTrue(shell.canExecute, "canExecute for non-empty command");
  assertFalse(chatShellModeState("!").canExecute, "cannot execute empty shell command");

  var chat = chatShellModeState("Hello coordinator");
  assertFalse(chat.shell, "chat state not shell");
  assertEq(chat.command, "", "chat state command empty");
  assertTrue(String(chat.hint || "").indexOf("Enter to send") >= 0, "chat hint unchanged");
  assertTrue(chat.slashMenuEnabled, "slash menu enabled in chat mode");
  assertTrue(chat.mentionMenuEnabled, "@ menu enabled in chat mode");
  assertTrue(chat.historyEnabled, "prompt history enabled in chat mode");
  assertFalse(chat.canExecute, "cannot execute in chat mode");

  var ro = chatShellModeState("!git status", { readOnly: true });
  assertFalse(ro.shell, "read-only view never enters shell mode");
  assertFalse(ro.canExecute, "read-only view never executes shell");
  assertFalse(ro.slashMenuEnabled, "read-only view has no slash menu");
  assertFalse(ro.mentionMenuEnabled, "read-only view has no @ menu");
  assertFalse(ro.historyEnabled, "read-only view has no prompt history");

  // --- per-tab state isolation ------------------------------------------
  var tabs = chatShellModeTabStateInit();
  chatShellModeTabStateSet(tabs, "coordinator", "!git status");
  chatShellModeTabStateSet(tabs, "card:card1", "Hello card 1");
  chatShellModeTabStateSet(tabs, "card:card2", "!ls -la");
  assertTrue(chatShellModeTabStateGet(tabs, "coordinator").shell, "coordinator tab in shell mode");
  assertFalse(chatShellModeTabStateGet(tabs, "card:card1").shell, "card1 tab remains chat mode");
  assertEq(chatShellModeTabStateGet(tabs, "card:card2").command, "ls -la", "card2 tab command isolated");
  chatShellModeTabStateClear(tabs, "coordinator");
  assertFalse(chatShellModeTabStateGet(tabs, "coordinator").shell, "cleared coordinator tab exits shell");
  assertTrue(chatShellModeTabStateGet(tabs, "card:card2").shell, "clearing coordinator keeps card2 shell");
  assertEq(chatShellModeTabStateGet(tabs, "card:card2").command, "ls -la", "clearing coordinator keeps card2 command");
  assertFalse(chatShellModeTabStateGet(tabs, "unknown-tab").shell, "unknown tab defaults to chat");

  if (typeof print === "function") print("CHAT_SHELL_MODE_PURE_OK");
  else console.log("CHAT_SHELL_MODE_PURE_OK");
})();
"##;

// ---------------------------------------------------------------------------
// 2. Static HTML/CSS contract on the embedded assets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shared_chat_shell_template_and_css_declare_shell_mode() {
    let app = test_app().await;
    let html = get_ok_text(app.clone(), "/").await;
    let css = get_ok_text(app, "/style.css").await;

    let template_start = html
        .find(r#"<template id="chat-shell-template">"#)
        .unwrap_or_else(|| panic!("index.html should carry #chat-shell-template"));
    let template_end = html[template_start..]
        .find("</template>")
        .expect("#chat-shell-template should close");
    let template = &html[template_start..template_start + template_end];

    assert_contains_all(
        template,
        "shared #chat-shell-template",
        &[
            r#"id="coordinator-chat-shell-mode""#,
            "Shell",
            r#"id="coordinator-chat-hint""#,
            r#"class="chat-shell-input""#,
            r#"id="coordinator-chat-form""#,
        ],
    );
    // Hidden by default; the app toggles visibility when shell mode is active.
    let label_tag_start = template
        .find(r#"id="coordinator-chat-shell-mode""#)
        .expect("shell-mode label slot in template");
    let label_open = template[..label_tag_start]
        .rfind('<')
        .expect("shell-mode label opening tag");
    let label_open_end = template[label_tag_start..]
        .find('>')
        .expect("shell-mode label tag end")
        + label_tag_start
        + 1;
    let label_open_tag = &template[label_open..label_open_end];
    assert!(
        label_open_tag.contains("hidden"),
        "the shell-mode label slot should be hidden until shell mode is active; tag was {label_open_tag:?}"
    );

    // Both live surfaces must also carry the label slot, with the session
    // surface using the id mapped by SESSION_CHAT_ID_MAP.
    assert_contains_all(
        &html,
        "GET / (live chat surfaces)",
        &[
            r#"id="coordinator-chat-shell-mode""#,
            r#"id="session-chat-shell-mode""#,
            r#"id="session-chat-hint""#,
        ],
    );

    let js = get_ok_text(test_app().await, "/app.js").await;
    assert_contains_all(
        &js,
        "GET /app.js (shell-mode wiring)",
        &[
            r#""coordinator-chat-shell-mode": "session-chat-shell-mode""#,
            "coordinator-chat-shell-mode",
            "session-chat-shell-mode",
            "data-shell-mode",
            "session-shell",
            "coordinator-chat/shell",
        ],
    );

    // Shell-mode styling must live near the related chat composer rules.
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".chat-shell-mode",
            ".is-shell-mode",
            "[data-shell-mode",
            ".sv-shell",
        ],
    );
    let composer_pos = css.find(".chat-composer").unwrap_or_else(|| {
        panic!("style.css should have chat composer rules for shell styling to sit near")
    });
    let shell_pos = css.find(".chat-shell-mode").expect("checked above");
    assert!(
        shell_pos.abs_diff(composer_pos) < 4000,
        "shell-mode CSS should be kept near related composer rules (composer at {composer_pos}, shell at {shell_pos})"
    );
}

// ---------------------------------------------------------------------------
// 3. DOM harness: real app.js + fake DOM + fake fetch
// ---------------------------------------------------------------------------

#[test]
fn chat_shell_mode_dom_harness_contract() {
    let Some(output) = harness_output() else {
        eprintln!("skipping chat_shell_mode_dom_harness_contract: neither node nor gjs found");
        return;
    };
    assert!(
        !output.contains("HARNESS_SCENARIO_ERROR"),
        "DOM harness scenarios threw errors:\n{output}"
    );

    // --- leading ! enters shell mode with visible Shell label/hint -------
    assert_eq!(
        marker(&output, "COORD_SHELL_ATTR").trim(),
        "true",
        "typing a leading ! in the coordinator composer should set data-shell-mode=true; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "COORD_SHELL_LABEL_HIDDEN").trim(),
        "false",
        "the visible Shell label in the coordinator composer must be shown in shell mode; harness output:\n{output}"
    );
    assert_contains_all(
        marker(&output, "COORD_SHELL_LABEL"),
        "coordinator shell label",
        &["Shell"],
    );
    assert_contains_all(
        marker(&output, "COORD_HINT"),
        "coordinator shell hint",
        &["Shell", "Enter to run"],
    );
    assert_eq!(
        marker(&output, "COORD_MENU_HIDDEN").trim(),
        "true",
        "slash/@ menu must be hidden when the coordinator composer enters shell mode; harness output:\n{output}"
    );

    // --- Enter executes via the coordinator shell endpoint ---------------
    let coord_shell_calls = marker(&output, "COORD_SHELL_CALLS").trim();
    assert_eq!(
        coord_shell_calls,
        r#"[{"url":"/api/projects/p1/coordinator-chat/shell","body":{"command":"git status --short"},"method":"POST"}]"#,
        "Enter in coordinator shell mode should POST only {{command}} to /api/projects/p1/coordinator-chat/shell; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "COORD_PROMPT_CALLS").trim(),
        "[]",
        "a shell command must never be sent as a normal coordinator prompt; harness output:\n{output}"
    );

    // --- Escape / deleting ! returns to chat ------------------------------
    assert_eq!(
        marker(&output, "ESC_VALUE").trim(),
        "",
        "Escape should clear the shell draft; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "ESC_SHELL_ATTR").trim(),
        "false",
        "Escape should exit shell mode; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "ESC_LABEL_HIDDEN").trim(),
        "true",
        "Escape should hide the Shell label; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "DEL_BANG_VALUE").trim(),
        "echo hi",
        "deleting the leading ! should leave the command text as ordinary chat input; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "DEL_BANG_SHELL_ATTR").trim(),
        "false",
        "deleting the leading ! should exit shell mode; harness output:\n{output}"
    );
    assert_contains_all(
        marker(&output, "DEL_BANG_HINT"),
        "chat hint after deleting !",
        &["Enter to send"],
    );

    // --- Shift+Enter newline; slash/@ menus and history disabled ---------
    assert_eq!(
        marker(&output, "SHIFT_ENTER_FETCH_COUNT").trim(),
        "0",
        "Shift+Enter in shell mode must not execute or fetch; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SHIFT_ENTER_NEWLINE").trim(),
        "1",
        "Shift+Enter in shell mode should insert a newline (not be prevented); harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SLASH_MENU_IN_SHELL").trim(),
        "false",
        "slash menu must stay closed for !/help in shell mode; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "MENTION_MENU_IN_SHELL").trim(),
        "false",
        "@ menu must stay closed for !@build in shell mode; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "HISTORY_RECALLED_IN_SHELL").trim(),
        "false",
        "ArrowUp prompt history must be disabled in shell mode; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SLASH_MENU_IN_CHAT").trim(),
        "true",
        "slash menu must still open for /help in normal chat mode; harness output:\n{output}"
    );

    // --- normal prompts not regressed ------------------------------------
    let normal_prompts = marker(&output, "COORD_NORMAL_PROMPT_CALLS").trim();
    assert!(
        normal_prompts.contains("/api/projects/p1/coordinator-chat"),
        "ordinary non-! text must still go through the coordinator prompt endpoint; got {normal_prompts}; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "COORD_NORMAL_SHELL_CALLS").trim(),
        "0",
        "ordinary chat text must never invoke the shell endpoint; harness output:\n{output}"
    );

    // --- card session shell mode + endpoint + transcript refresh ---------
    assert_eq!(
        marker(&output, "SESS_SHELL_ATTR").trim(),
        "true",
        "typing a leading ! in the card session composer should set data-shell-mode=true; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SESS_SHELL_LABEL_HIDDEN").trim(),
        "false",
        "the session composer Shell label must be visible in shell mode; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SESS_SHELL_CALLS").trim(),
        r#"[{"url":"/api/cards/card1/session-shell","body":{"command":"git status"},"method":"POST"}]"#,
        "Enter in card session shell mode should POST only {{command}} to /api/cards/card1/session-shell; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SESS_PROMPT_CALLS").trim(),
        "[]",
        "a card session shell command must never be sent as a normal session prompt; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SESS_TRANSCRIPT_REFRESHED").trim(),
        "true",
        "a successful shell command must refresh/poll the transcript; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SESS_TRANSCRIPT_HAS_SV_SHELL").trim(),
        "true",
        "the refreshed transcript should render the shell message via sessionShellMessageHtml (.sv-shell); harness output:\n{output}"
    );
    assert_contains_all(
        marker(&output, "SESS_TRANSCRIPT_HTML"),
        "session shell transcript",
        &["sv-shell", "Shell", "git status", "M static/app.js"],
    );
    assert_lacks(
        marker(&output, "SESS_TRANSCRIPT_HTML"),
        "session shell transcript must escape HTML",
        &["<script>alert(1)</script>"],
    );

    // --- read-only child/reviewer view ----------------------------------
    assert_eq!(
        marker(&output, "READONLY_INPUT_DISABLED").trim(),
        "true",
        "read-only child/reviewer view should disable the session composer; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "READONLY_SHELL_CALLS").trim(),
        "0",
        "read-only child/reviewer view must never execute a shell command; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "READONLY_SHELL_ATTR").trim(),
        "false",
        "read-only child/reviewer view must not activate shell mode; harness output:\n{output}"
    );

    // --- per-tab state isolation ----------------------------------------
    assert_eq!(
        marker(&output, "ISO_COORD_SHELL").trim(),
        "true",
        "coordinator tab should be in shell mode for its own ! draft; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "ISO_SESSION_SHELL").trim(),
        "false",
        "entering shell mode in the coordinator tab must not activate it in the session tab; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "ISO_AFTER_CLEAR_COORD").trim(),
        "false",
        "clearing coordinator shell mode must exit shell mode there; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "ISO_AFTER_SESSION_BANG").trim(),
        "true",
        "session tab can independently enter shell mode; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "ISO_AFTER_SESSION_BANG_COORD").trim(),
        "false",
        "session tab shell mode must not leak back to the coordinator tab; harness output:\n{output}"
    );

    // --- failure inline state + no secure text leaks ---------------------
    assert_contains_all(
        marker(&output, "FAIL_HTML"),
        "inline error shell result",
        &["sv-shell", "false", "3", "bad &lt;flag&gt;"],
    );
    assert!(
        !marker(&output, "FAIL_HTML").contains("<flag>"),
        "inline shell output must escape HTML; got:\n{}",
        marker(&output, "FAIL_HTML")
    );
    assert_contains_all(
        marker(&output, "TIMEOUT_TEXT"),
        "timeout shell result",
        &["timeout", "Shell"],
    );
    assert_contains_all(
        marker(&output, "KILLED_TEXT"),
        "killed shell result",
        &["killed", "Shell"],
    );
    assert_eq!(
        marker(&output, "SECRET_IN_PROMPT_CALLS").trim(),
        "false",
        "shell command text must never leak to a prompt endpoint; harness output:\n{output}"
    );
    assert_eq!(
        marker(&output, "SECRET_IN_DOM_ATTRS").trim(),
        "false",
        "shell command/secret text must never leak into DOM attributes (placeholder/title/aria-*); harness output:\n{output}"
    );
    assert!(
        marker(&output, "SECRET_SHELL_BODY").contains("supersecret"),
        "the shell endpoint itself must receive the exact command; harness output:\n{output}"
    );
}

fn marker<'a>(output: &'a str, key: &str) -> &'a str {
    let needle = format!("CHAT_SHELL_UI {key}=");
    let raw = output
        .lines()
        .find(|l| l.contains(&needle))
        .unwrap_or_else(|| panic!("harness output should contain {key}=, got:\n{output}"));
    &raw[raw.find(&needle).expect("key present in matched line") + needle.len()..]
}

fn run_harness_once() -> Option<String> {
    let stripped = app_js_stripped();
    let fixture_raw = repo_file("tests/fixtures/opencode_v2_chat_transcript.json");
    let script = format!(
        "{DOM_HARNESS_STUB}\n{stripped}\nconst FIXTURE = {fixture_raw};\n{DOM_HARNESS_DRIVER}\n"
    );
    run_js_script(
        "opencode-board-chat-shell-mode-dom",
        &script,
        "CHAT_SHELL_UI_HARNESS_DONE",
    )
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_output() -> Option<String> {
    HARNESS_OUTPUT.get_or_init(run_harness_once).clone()
}

const DOM_HARNESS_STUB: &str = r###"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function __camelData(attr) {
  return attr.slice(5).replace(/-([a-z])/g, function (_, c) { return c.toUpperCase(); });
}
class FakeEl {
  constructor(tag) {
    this.tagName = String(tag || "div").toUpperCase();
    this.children = [];
    this.dataset = {};
    this.style = { setProperty: () => {}, getPropertyValue: () => "", removeProperty: () => {} };
    this._className = "";
    this._text = "";
    this._html = "";
    this._attrs = {};
    this._first = null;
    this.parentNode = null;
    this.parentElement = null;
    this.id = "";
    this.hidden = false;
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.open = false;
    this.scrollTop = 0;
    this.scrollHeight = 100;
    this.clientHeight = 100;
    this.nodeValue = null;
    this.onclick = null;
    this._listeners = {};
    const self = this;
    const setOf = () => new Set(self._className.split(/\s+/).filter(Boolean));
    this.classList = {
      add: (...cs) => { const s = setOf(); cs.forEach((c) => s.add(c)); self._className = [...s].join(" "); },
      remove: (...cs) => { const s = setOf(); cs.forEach((c) => s.delete(c)); self._className = [...s].join(" "); },
      toggle: (c, force) => {
        const s = setOf();
        if (force === undefined) { if (s.has(c)) s.delete(c); else s.add(c); }
        else if (force) s.add(c); else s.delete(c);
        self._className = [...s].join(" ");
        return s.has(c);
      },
      contains: (c) => setOf().has(c),
    };
  }
  get className() { return this._className; }
  set className(v) { this._className = String(v || ""); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(""); }
  set textContent(v) {
    this._text = String(v == null ? "" : v);
    this.children.forEach((c) => { c.parentNode = null; c.parentElement = null; });
    this.children = [];
    this._first = null;
    if (this.tagName === "#TEXT") this.nodeValue = this._text;
  }
  get innerHTML() { return this._html; }
  set innerHTML(v) {
    this._html = String(v == null ? "" : v);
    this.children.forEach((c) => { c.parentNode = null; c.parentElement = null; });
    this.children = [];
    this._first = null;
    if (this._html === "") { this._text = ""; return; }
    this._text = this._html.replace(/<[^>]*>/g, " ");
    const tagM = this._html.match(/<([a-zA-Z][\w-]*)[^>]*>/);
    if (tagM) {
      const child = new FakeEl(tagM[1]);
      child._html = this._html;
      child._text = this._text;
      const tagStr = tagM[0];
      const clsM = tagStr.match(/class="([^"]*)"/);
      if (clsM) child._className = clsM[1];
      const idM = tagStr.match(/\bid="([^"]*)"/);
      if (idM) child.id = idM[1];
      const attrRe = /(data-[\w-]+)="([^"]*)"/g;
      let am;
      while ((am = attrRe.exec(tagStr)) !== null) {
        child._attrs[am[1]] = am[2];
        child.dataset[__camelData(am[1])] = am[2];
      }
      this._first = child;
      this.children.push(child);
      child.parentNode = this;
      child.parentElement = this;
    }
  }
  get outerHTML() {
    if (this._html) return this._html;
    const cls = this._className ? ' class="' + this._className + '"' : "";
    return "<" + this.tagName.toLowerCase() + cls + ">" + this.textContent + "</" + this.tagName.toLowerCase() + ">";
  }
  get firstElementChild() {
    if (this._first) return this._first;
    for (const c of this.children) { if (c.tagName !== "#TEXT") return c; }
    return null;
  }
  get firstChild() { return this.children.length ? this.children[0] : null; }
  get nextSibling() {
    if (!this.parentNode) return null;
    const i = this.parentNode.children.indexOf(this);
    return i >= 0 && i + 1 < this.parentNode.children.length ? this.parentNode.children[i + 1] : null;
  }
  get previousSibling() {
    if (!this.parentNode) return null;
    const i = this.parentNode.children.indexOf(this);
    return i > 0 ? this.parentNode.children[i - 1] : null;
  }
  _detach() {
    if (this.parentNode) {
      const i = this.parentNode.children.indexOf(this);
      if (i >= 0) this.parentNode.children.splice(i, 1);
      this.parentNode = null;
      this.parentElement = null;
    }
  }
  appendChild(child) {
    if (!child) return child;
    if (child.tagName === "#FRAGMENT") {
      child.children.slice().forEach((c) => this.appendChild(c));
      return child;
    }
    child._detach();
    child.parentNode = this;
    child.parentElement = this;
    this.children.push(child);
    return child;
  }
  insertBefore(child, ref) {
    if (!child) return child;
    if (child === ref) return child;
    if (child.tagName === "#FRAGMENT") {
      child.children.slice().forEach((c) => this.insertBefore(c, ref));
      return child;
    }
    child._detach();
    child.parentNode = this;
    child.parentElement = this;
    if (!ref) { this.children.push(child); return child; }
    const i = this.children.indexOf(ref);
    if (i < 0) this.children.push(child);
    else this.children.splice(i, 0, child);
    return child;
  }
  insertAdjacentHTML(pos, html) {
    const host = new FakeEl("div");
    host.innerHTML = html;
    const child = host.firstElementChild;
    if (!child) return;
    if (pos === "beforeend") this.appendChild(child);
    else if (pos === "afterbegin") this.prepend(child);
    else if (pos === "beforebegin" && this.parentNode) this.parentNode.insertBefore(child, this);
    else if (pos === "afterend" && this.parentNode) this.parentNode.insertBefore(child, this.nextSibling);
  }
  prepend(child) { return this.insertBefore(child, this.children.length ? this.children[0] : null); }
  removeChild(child) {
    const i = this.children.indexOf(child);
    if (i >= 0) { this.children.splice(i, 1); child.parentNode = null; child.parentElement = null; }
    return child;
  }
  replaceChild(newChild, oldChild) {
    const i = this.children.indexOf(oldChild);
    this.removeChild(oldChild);
    this.insertBefore(newChild, i >= 0 && i < this.children.length ? this.children[i] : null);
    return oldChild;
  }
  after(node) { if (this.parentNode) this.parentNode.insertBefore(node, this.nextSibling); }
  before(node) { if (this.parentNode) this.parentNode.insertBefore(node, this); }
  remove() { this._detach(); }
  setAttribute(k, v) {
    this._attrs[k] = String(v);
    if (k === "class") this.className = String(v);
    if (k === "id") this.id = String(v);
    if (String(k).indexOf("data-") === 0) this.dataset[__camelData(String(k))] = String(v);
  }
  getAttribute(k) {
    if (k in this._attrs) return this._attrs[k];
    if (k === "class" && this._className) return this._className;
    if (k === "id" && this.id) return this.id;
    if (String(k).indexOf("data-") === 0) {
      const camel = __camelData(String(k));
      if (camel in this.dataset) return String(this.dataset[camel]);
    }
    return null;
  }
  hasAttribute(k) {
    if (k in this._attrs) return true;
    if (k === "class" && this._className) return true;
    if (k === "id" && this.id) return true;
    if (String(k).indexOf("data-") === 0) return __camelData(String(k)) in this.dataset;
    return false;
  }
  removeAttribute(k) {
    delete this._attrs[k];
    if (k === "class") this._className = "";
    if (k === "id") this.id = "";
    if (String(k).indexOf("data-") === 0) delete this.dataset[__camelData(String(k))];
  }
  addEventListener(type, fn) {
    if (!this._listeners[type]) this._listeners[type] = [];
    this._listeners[type].push(fn);
  }
  removeEventListener() {}
  dispatchEvent(ev) {
    ev.target = ev.target || this;
    ev.currentTarget = this;
    if (typeof ev.preventDefault !== "function") ev.preventDefault = function () { this.defaultPrevented = true; };
    if (typeof ev.stopPropagation !== "function") ev.stopPropagation = function () {};
    for (const fn of (this._listeners[ev.type] || []).slice()) fn(ev);
    return !ev.defaultPrevented;
  }
  focus() {}
  blur() {}
  scrollIntoView() {}
  click() {
    return this.dispatchEvent({ type: "click", preventDefault: () => {}, stopPropagation: () => {} });
  }
  closest(sel) {
    let el = this;
    while (el) {
      const parsed = el._parseSelectorPart(String(sel).trim());
      if (el._matchesParsed(parsed)) return el;
      el = el.parentNode;
    }
    return null;
  }
  _walk(out) { for (const c of this.children) { out.push(c); c._walk(out); } return out; }
  _parseSelectorPart(part) {
    let s = String(part || "").trim();
    let tag = null;
    const classes = [];
    const attrs = [];
    let id = null;
    const tagM = s.match(/^([a-zA-Z][\w-]*|\*)/);
    if (tagM && tagM[1] !== "*") { tag = tagM[1]; s = s.slice(tagM[1].length); }
    else if (tagM) { s = s.slice(1); }
    const re = /\.([\w-]+)|#([\w-]+)|\[\s*([^\]\s=]+)(?:\s*=\s*"([^"]*)"|\s*=\s*'([^']*)'|\s*=\s*([^\]\s]+))?\s*\]|::?[a-zA-Z-]+(?:\([^)]*\))?/g;
    let m;
    while ((m = re.exec(s)) !== null) {
      if (m[1]) classes.push(m[1]);
      else if (m[2]) id = m[2];
      else if (m[3]) attrs.push({ name: m[3], value: m[4] !== undefined ? m[4] : (m[5] !== undefined ? m[5] : m[6]) });
    }
    return { tag, classes, attrs, id };
  }
  _matchesParsed(parsed) {
    if (parsed.tag && this.tagName !== String(parsed.tag).toUpperCase()) return false;
    for (const c of parsed.classes) { if (!(this.classList && this.classList.contains(c))) return false; }
    for (const a of parsed.attrs) {
      if (a.value === undefined) { if (!this.hasAttribute(a.name)) return false; }
      else if (this.getAttribute(a.name) !== String(a.value)) return false;
    }
    if (parsed.id && this.id !== parsed.id) return false;
    return true;
  }
  querySelectorAll(sel) {
    if (!sel) return [];
    const results = [];
    for (const rawPart of String(sel).split(",")) {
      let part = rawPart.trim();
      if (!part) continue;
      let direct = false;
      if (part.indexOf(":scope") === 0) {
        direct = true;
        part = part.replace(/^:scope\s*>\s*/, "").replace(/^:scope\s+/, "");
      }
      if (!/^\[[^\]]*\]\s*$/.test(part)) {
        const segs = part.split(/\s*>\s*|\s+/).filter(Boolean);
        if (segs.length > 1) { direct = false; part = segs[segs.length - 1]; }
      }
      const parsed = this._parseSelectorPart(part);
      const pool = direct ? this.children.slice() : this._walk([]);
      for (const el of pool) {
        if (el._matchesParsed(parsed) && results.indexOf(el) < 0) results.push(el);
      }
    }
    return results;
  }
  querySelector(sel) { const r = this.querySelectorAll(sel); return r.length ? r[0] : null; }
  normalize() {}
}
const __byId = {};
globalThis.document = {
  createElement: (t) => new FakeEl(t),
  createTextNode: (t) => {
    const e = new FakeEl("#text");
    e._text = String(t == null ? "" : t);
    e.nodeValue = e._text;
    return e;
  },
  createDocumentFragment: () => new FakeEl("#fragment"),
  getElementById: (id) => {
    if (!__byId[id]) { __byId[id] = new FakeEl("div"); __byId[id].id = id; }
    return __byId[id];
  },
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: new FakeEl("body"),
  documentElement: new FakeEl("html"),
  activeElement: null,
  execCommand: () => false,
};
try { globalThis.window = globalThis; } catch (e) { /* gjs module scope */ }
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", search: "", pathname: "/" }; } catch (e) {}
globalThis.Event = function (type, opts) { this.type = type; this.bubbles = !!(opts && opts.bubbles); };
globalThis.fetch = async () => { throw new Error("network down"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch (e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
"###;

const DOM_HARNESS_DRIVER: &str = r###"
function __emit(key, value) {
  console.log("CHAT_SHELL_UI " + key + "=" + (value == null ? "" : String(value)));
}
function __squash(s) { return String(s || "").replace(/\s+/g, " ").trim(); }
function __json(v) { try { return JSON.stringify(v); } catch (e) { return "ERROR"; } }
function __line(label, fn) {
  try { __emit(label, fn()); }
  catch (e) { __emit("HARNESS_SCENARIO_ERROR", label + ": " + __squash((e && (e.stack || e.message)) || e).slice(0, 300)); }
}
function __key(el, keyName, opts) {
  const o = opts || {};
  const ev = {
    type: "keydown", key: keyName, shiftKey: !!o.shiftKey, isComposing: !!o.isComposing,
    defaultPrevented: false,
    preventDefault: function () { this.defaultPrevented = true; },
    stopPropagation: function () {},
    target: el,
  };
  el.dispatchEvent(ev);
  if (!ev.defaultPrevented && keyName === "Enter" && o.shiftKey && el.tagName === "TEXTAREA") {
    el.value += "\n";
  }
  return ev;
}
function __type(el, value) {
  el.value = value;
  el.dispatchEvent({ type: "input", target: el, preventDefault: () => {}, stopPropagation: () => {} });
}
async function __settle() {
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
  await Promise.resolve(); await Promise.resolve(); await Promise.resolve();
}
function __shellModeOf(el, form) {
  if (form && form.dataset && String(form.dataset.shellMode) === "true") return "true";
  if (el && el.dataset && String(el.dataset.shellMode) === "true") return "true";
  if (form && form.classList && form.classList.contains("is-shell-mode")) return "true";
  if (el && el.classList && el.classList.contains("is-shell-mode")) return "true";
  return "false";
}
function __attrsText(el) {
  if (!el) return "";
  const parts = [el.getAttribute("placeholder"), el.getAttribute("title"), el.getAttribute("aria-label"), el.getAttribute("data-command")];
  return parts.filter(Boolean).join(" ") + " " + (el.outerHTML || "");
}

(async function () {
  const coordForm = document.getElementById("coordinator-chat-form");
  const coordInput = document.getElementById("coordinator-chat-input");
  coordInput.tagName = "TEXTAREA";
  const coordLabel = document.getElementById("coordinator-chat-shell-mode");
  const coordHint = document.getElementById("coordinator-chat-hint");
  const coordMenu = document.getElementById("coordinator-chat-composer-menu");
  const coordSend = document.getElementById("coordinator-chat-send-btn");
  const sessForm = document.getElementById("session-chat-form");
  const sessInput = document.getElementById("session-chat-input");
  sessInput.tagName = "TEXTAREA";
  const sessLabel = document.getElementById("session-chat-shell-mode");
  const sessHint = document.getElementById("session-chat-hint");
  const sessMenu = document.getElementById("session-chat-composer-menu");
  const sessBody = document.getElementById("session-viewer-body");

  const calls = [];
  let shellResult = { status: "ok", exit_code: 0, output: "M static/app.js\n", error: null };
  let transcriptMessages = null;
  function __fakeJson(obj) {
    return { ok: true, status: 200, statusText: "OK", text: async () => JSON.stringify(obj) };
  }
  globalThis.fetch = async (url, options) => {
    const u = String(url || "");
    let body = null;
    try { body = options && options.body ? JSON.parse(options.body) : null; } catch (e) { body = options && options.body; }
    calls.push({ url: u, body, method: (options && options.method) || "GET" });
    if (u.indexOf("/session-shell") >= 0 || u.indexOf("/coordinator-chat/shell") >= 0) {
      return __fakeJson(shellResult);
    }
    if (u.indexOf("/api/opencode/commands") >= 0) {
      return __fakeJson({ commands: [{ name: "compact", description: "Summarize" }, { name: "help", description: "Help" }] });
    }
    if (u.indexOf("/opencode/files") >= 0) return __fakeJson({ data: [] });
    if (u.indexOf("/messages") >= 0 || u.indexOf("/message") >= 0) {
      return __fakeJson({ data: transcriptMessages || FIXTURE.data, cursor: { next: null, previous: null } });
    }
    return __fakeJson({ ok: true });
  };
  function __callsTo(suffix) {
    return calls.filter((c) => c.url === suffix).map((c) => ({ url: c.url, body: c.body, method: c.method }));
  }
  function __callsContaining(needle) {
    return calls.filter((c) => c.url.indexOf(needle) >= 0);
  }

  currentProjectId = "p1";
  isAllProjectsView = false;
  currentCard = null;
  viewedSessionId = "";
  viewedSessionDescriptor = null;
  pendingChatAttachments = [];
  pendingSessionAttachments = [];
  coordinatorChatSendInFlight = false;
  coordinatorChatPendingTurn = false;
  sessionChatSendInFlight = false;
  sessionChatRunning = false;
  sessionChatSendDepth = 0;

  try { wireEvents(); } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "wireEvents: " + __squash(e)); }

  // --- A. Coordinator shell mode UI + Enter -----------------------------
  try {
    __type(coordInput, "!git status --short");
    await __settle();
    __line("COORD_SHELL_ATTR", () => __shellModeOf(coordInput, coordForm));
    __line("COORD_SHELL_LABEL", () => coordLabel ? coordLabel.textContent : "MISSING");
    __line("COORD_SHELL_LABEL_HIDDEN", () => coordLabel ? String(!!coordLabel.hidden) : "MISSING");
    __line("COORD_HINT", () => coordHint ? coordHint.textContent : "MISSING");
    __line("COORD_MENU_HIDDEN", () => coordMenu ? String(!!coordMenu.hidden) : "MISSING");
    __line("COORD_SEND_LABEL", () => coordSend ? coordSend.textContent : "MISSING");
    __key(coordInput, "Enter");
    await __settle();
    __line("COORD_SHELL_CALLS", () => __json(__callsTo("/api/projects/p1/coordinator-chat/shell")));
    __line("COORD_PROMPT_CALLS", () => __json(__callsTo("/api/projects/p1/coordinator-chat")));
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "A: " + __squash(e)); }

  // --- B. Escape / deleting ! -------------------------------------------
  try {
    __type(coordInput, "!rm -rf /tmp/unused");
    await __settle();
    __key(coordInput, "Escape");
    await __settle();
    __line("ESC_VALUE", () => coordInput.value);
    __line("ESC_SHELL_ATTR", () => __shellModeOf(coordInput, coordForm));
    __line("ESC_LABEL_HIDDEN", () => coordLabel ? String(!!coordLabel.hidden) : "MISSING");
    __line("ESC_HINT", () => coordHint ? coordHint.textContent : "MISSING");

    __type(coordInput, "!echo hi");
    await __settle();
    __type(coordInput, "echo hi");
    await __settle();
    __line("DEL_BANG_VALUE", () => coordInput.value);
    __line("DEL_BANG_SHELL_ATTR", () => __shellModeOf(coordInput, coordForm));
    __line("DEL_BANG_HINT", () => coordHint ? coordHint.textContent : "MISSING");
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "B: " + __squash(e)); }

  // --- C. Shift+Enter newline -------------------------------------------
  try {
    const before = calls.length;
    __type(coordInput, "!printf 'a\\nb'");
    await __settle();
    const ev = __key(coordInput, "Enter", { shiftKey: true });
    await __settle();
    __line("SHIFT_ENTER_FETCH_COUNT", () => calls.length - before);
    __line("SHIFT_ENTER_NEWLINE", () => coordInput.value.indexOf("\n") >= 0 ? "1" : "0");
    __line("SHIFT_ENTER_PREVENTED", () => String(!!ev.defaultPrevented));
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "C: " + __squash(e)); }

  // --- D. Slash/@ menus and prompt history disabled in shell mode -------
  try {
    __type(coordInput, "!/help");
    await __settle();
    __line("SLASH_MENU_IN_SHELL", () => coordMenu ? String(!coordMenu.hidden) : "MISSING");
    __type(coordInput, "!@build");
    await __settle();
    __line("MENTION_MENU_IN_SHELL", () => coordMenu ? String(!coordMenu.hidden) : "MISSING");
    const beforeHistory = coordInput.value;
    __key(coordInput, "ArrowUp");
    await __settle();
    __line("HISTORY_RECALLED_IN_SHELL", () => coordInput.value !== beforeHistory ? "true" : "false");

    __type(coordInput, "/help");
    await __settle();
    __line("SLASH_MENU_IN_CHAT", () => coordMenu ? String(!coordMenu.hidden) : "MISSING");
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "D: " + __squash(e)); }

  // --- E. Normal prompt not regressed -----------------------------------
  try {
    calls.length = 0;
    __type(coordInput, "Hello coordinator");
    await __settle();
    __key(coordInput, "Enter");
    await __settle();
    __line("COORD_NORMAL_PROMPT_CALLS", () => __json(__callsTo("/api/projects/p1/coordinator-chat")));
    __line("COORD_NORMAL_SHELL_CALLS", () => __callsTo("/api/projects/p1/coordinator-chat/shell").length);
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "E: " + __squash(e)); }

  // --- F. Card session shell mode + transcript refresh ------------------
  try {
    calls.length = 0;
    currentCard = { id: "card1", session_id: "ses_card1", project_id: "p1" };
    sessBody.innerHTML = "";
    transcriptMessages = [{
      id: "msg_shell_1", type: "shell", command: "git status",
      output: "M static/app.js <script>alert(1)</script>", exit: 0,
      time: { created: 1700000000000 },
    }];
    __type(sessInput, "!git status");
    await __settle();
    __line("SESS_SHELL_ATTR", () => __shellModeOf(sessInput, sessForm));
    __line("SESS_SHELL_LABEL", () => sessLabel ? sessLabel.textContent : "MISSING");
    __line("SESS_SHELL_LABEL_HIDDEN", () => sessLabel ? String(!!sessLabel.hidden) : "MISSING");
    __line("SESS_HINT", () => sessHint ? sessHint.textContent : "MISSING");
    __line("SESS_MENU_HIDDEN", () => sessMenu ? String(!!sessMenu.hidden) : "MISSING");
    __key(sessInput, "Enter");
    await __settle();
    __line("SESS_SHELL_CALLS", () => __json(__callsTo("/api/cards/card1/session-shell")));
    __line("SESS_PROMPT_CALLS", () => __json(__callsTo("/api/cards/card1/session-prompt")));
    __line("SESS_TRANSCRIPT_REFRESHED", () => __callsContaining("/messages").length > 0 ? "true" : "false");
    __line("SESS_TRANSCRIPT_HAS_SV_SHELL", () => String(sessBody.innerHTML || "").indexOf("sv-shell") >= 0 ? "true" : "false");
    __line("SESS_TRANSCRIPT_HTML", () => String(sessBody.innerHTML || ""));
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "F: " + __squash(e)); }

  // --- G. Read-only child/reviewer view ---------------------------------
  try {
    calls.length = 0;
    viewedSessionId = "ses_reviewer";
    viewedSessionDescriptor = { sessionId: "ses_reviewer", kind: "reviewer" };
    updateSessionViewNav();
    __type(sessInput, "!git status");
    await __settle();
    __key(sessInput, "Enter");
    await __settle();
    __line("READONLY_INPUT_DISABLED", () => String(!!sessInput.disabled));
    __line("READONLY_SHELL_CALLS", () => __callsTo("/api/cards/card1/session-shell").length);
    __line("READONLY_SHELL_ATTR", () => __shellModeOf(sessInput, sessForm));
    viewedSessionId = "";
    viewedSessionDescriptor = null;
    updateSessionViewNav();
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "G: " + __squash(e)); }

  // --- H. Per-tab state isolation ---------------------------------------
  try {
    __type(coordInput, "!ls");
    await __settle();
    __type(sessInput, "hello from session");
    await __settle();
    __line("ISO_COORD_SHELL", () => __shellModeOf(coordInput, coordForm));
    __line("ISO_SESSION_SHELL", () => __shellModeOf(sessInput, sessForm));
    __type(coordInput, "plain coordinator");
    await __settle();
    __line("ISO_AFTER_CLEAR_COORD", () => __shellModeOf(coordInput, coordForm));
    __type(sessInput, "!pwd");
    await __settle();
    __line("ISO_AFTER_SESSION_BANG", () => __shellModeOf(sessInput, sessForm));
    __line("ISO_AFTER_SESSION_BANG_COORD", () => __shellModeOf(coordInput, coordForm));
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "H: " + __squash(e)); }

  // --- I. Failure results: inline command / exit / output ---------------
  try {
    calls.length = 0;
    sessBody.innerHTML = "";
    shellResult = { status: "error", exit_code: 3, output: "error: bad <flag>\n", error: "Shell exited with code 3" };
    __type(sessInput, "!false");
    await __settle();
    __key(sessInput, "Enter");
    await __settle();
    __line("FAIL_HTML", () => String(sessBody.innerHTML || "") + " " + String(document.getElementById("session-chat-error").textContent || ""));

    calls.length = 0;
    sessBody.innerHTML = "";
    shellResult = { status: "timeout", exit_code: null, output: "still running", error: "Shell timed out after 120s" };
    __type(sessInput, "!sleep 999");
    await __settle();
    __key(sessInput, "Enter");
    await __settle();
    __line("TIMEOUT_TEXT", () => __squash(String(sessBody.textContent || "") + " " + String(document.getElementById("session-chat-error").textContent || "")));

    calls.length = 0;
    sessBody.innerHTML = "";
    shellResult = { status: "killed", exit_code: null, output: "", error: "Shell was killed" };
    __type(sessInput, "!hang");
    await __settle();
    __key(sessInput, "Enter");
    await __settle();
    __line("KILLED_TEXT", () => __squash(String(sessBody.textContent || "") + " " + String(document.getElementById("session-chat-error").textContent || "")));
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "I: " + __squash(e)); }

  // --- J. No secure text leaks ------------------------------------------
  try {
    calls.length = 0;
    shellResult = { status: "ok", exit_code: 0, output: "ok", error: null };
    __type(sessInput, "!echo TOKEN=supersecret");
    await __settle();
    const secret = "supersecret";
    __line("SECRET_IN_PROMPT_CALLS", () => calls.some((c) => (c.url.indexOf("/prompt") >= 0 || c.url.indexOf("/coordinator-chat") >= 0) && __json(c.body).indexOf(secret) >= 0) ? "true" : "false");
    __line("SECRET_IN_DOM_ATTRS", () => (__attrsText(coordInput) + " " + __attrsText(sessInput) + " " + __attrsText(coordForm) + " " + __attrsText(sessForm)).indexOf(secret) >= 0 ? "true" : "false");
    __key(sessInput, "Enter");
    await __settle();
    __line("SECRET_SHELL_BODY", () => __json(__callsTo("/api/cards/card1/session-shell")));
  } catch (e) { __emit("HARNESS_SCENARIO_ERROR", "J: " + __squash(e)); }

  console.log("CHAT_SHELL_UI_HARNESS_DONE");
})();
"###;
