//! RED-phase tests: coordinator chat transcripts must separate board-added
//! context from the user's own message.
//!
//! Follow-up coordinator prompts sent upstream are shaped like:
//!
//!   Board changes since your last turn (delta):
//!   ...
//!
//!   User message: Redeploy the app with recent changes
//!
//! The board stores the clean user text in `chat_messages.body`, but the
//! upstream transcript user item contains the whole prompt. Rendering that
//! verbatim made the user bubble change after send and presented the
//! board-injected delta/snapshot/system note as user-authored text.
//!
//! Contract under test:
//! 1. A coordinator prompt with a trailing `\nUser message: ` marker renders
//!    the user bubble with only the clean user text.
//! 2. Its board-added prefix (delta / snapshot / system note / full prime)
//!    renders as a separate, muted, labelled system-context note attached to
//!    that turn — never inside the user bubble.
//! 3. Ordinary user messages without a board coordinator prefix render
//!    unchanged (card session and coordinator alike).
//! 4. Edit/Retry operate on the clean user text (the same text shown in the
//!    bubble), and the shared transcript/optimistic note markup exists.
//!
//! The behavioural checks execute the real `static/app.js` renderers under
//! gjs/node with the minimal DOM stub used by `tests/session_part_types.rs`.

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

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-system-context-{}.sqlite",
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

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function makeEl() {
  const el = { dataset: {}, children: [], className: "", _html: "", hidden: false, style: {},
    classList: { add: () => {}, remove: () => {}, toggle: () => {}, contains: () => false } };
  Object.defineProperty(el, "innerHTML", { get() { return this._html; }, set(v) { this._html = String(v); } });
  Object.defineProperty(el, "outerHTML", { get() { return this._html; } });
  Object.defineProperty(el, "firstElementChild", { get() {
    const c = makeEl(); c._html = el._html;
    const m = el._html.match(/class="([^"]*)"/); c.className = m ? m[1] : "";
    return c;
  }});
  el.addEventListener = () => {}; el.querySelectorAll = () => []; el.querySelector = () => null;
  el.appendChild = (child) => { el._html += (child && (child.outerHTML || child._html)) || ""; };
  el.setAttribute = () => {}; el.getAttribute = () => null;
  el.hasAttribute = () => false; el.focus = () => {}; el.click = () => {}; el.remove = () => {};
  el.after = () => {}; el.parentNode = null;
  return el;
}
globalThis.document = {
  createElement: () => makeEl(), getElementById: () => null,
  querySelector: () => null, querySelectorAll: () => [], addEventListener: () => {},
  body: { classList: { add: () => {}, remove: () => {} }, appendChild: () => {} },
  activeElement: null,
};
globalThis.window = globalThis;
globalThis.fetch = async () => { throw new Error("no fetch in harness"); };
globalThis.WebSocket = function () {};
"##;

const HARNESS_DRIVER: &str = r##"
function __show(label, text) {
  console.log("===SECTION:" + label + "===");
  console.log(text == null ? "" : String(text));
  console.log("===END:" + label + "===");
}
function __try(label, fn) {
  try { __show(label, fn()); } catch (e) { __show(label, "__ERROR__ " + (e && e.message)); }
}
const DELTA_PROMPT = "Board changes since your last turn (delta):\n- moved card CARD-1 from backlog to ready\n\nUser message: Redeploy the app with recent changes";
const SNAPSHOT_PROMPT = "Board snapshot (no stored snapshot from your last turn, so a compact fresh snapshot is sent instead of a delta; the coordinator instructions from earlier in this session are unchanged):\n- CARD-1 [ready] Fix login\nAgents: build\n\nUser message: What is on the board?";
const SYSTEM_NOTE_PROMPT = "\nSystem note: the previous coordinator reply had board-actions that did not apply (bad json). Re-emit the board-actions block.\n\nUser message: fix the board actions";
const CLEAN_FOLLOWUP_PROMPT = "\nUser message: just say hi";
const ORDINARY_CARD_PROMPT = "Please review this patch\nIt touches the parser and tests";
const ORDINARY_MARKER_PROMPT = "Here is the log you asked for:\nUser message: hello world";

__try("DELTA_RENDER", () => sessionMessageHtml({
  id: "msg_u_delta", type: "user", time: { created: 1700000000000 },
  text: DELTA_PROMPT,
}, null));
__try("SNAPSHOT_RENDER", () => sessionMessageHtml({
  id: "msg_u_snapshot", type: "user", time: { created: 1700000001000 },
  text: SNAPSHOT_PROMPT,
}, null));
__try("SYSTEM_NOTE_RENDER", () => sessionMessageHtml({
  id: "msg_u_note", type: "user", time: { created: 1700000002000 },
  text: SYSTEM_NOTE_PROMPT,
}, null));
__try("CLEAN_FOLLOWUP_RENDER", () => sessionMessageHtml({
  id: "msg_u_clean", type: "user", time: { created: 1700000003000 },
  text: CLEAN_FOLLOWUP_PROMPT,
}, null));
__try("ORDINARY_CARD_RENDER", () => sessionMessageHtml({
  id: "msg_u_ordinary", type: "user", time: { created: 1700000004000 },
  text: ORDINARY_CARD_PROMPT,
}, null));
__try("ORDINARY_MARKER_RENDER", () => sessionMessageHtml({
  id: "msg_u_marker", type: "user", time: { created: 1700000005000 },
  text: ORDINARY_MARKER_PROMPT,
}, null));
__try("PARSED_DELTA", () => JSON.stringify(parseCoordinatorUserPrompt(DELTA_PROMPT)));
__try("PARSED_SYSTEM_NOTE", () => JSON.stringify(parseCoordinatorUserPrompt(SYSTEM_NOTE_PROMPT)));
__try("PARSED_CLEAN_FOLLOWUP", () => JSON.stringify(parseCoordinatorUserPrompt(CLEAN_FOLLOWUP_PROMPT)));
__try("PARSED_ORDINARY", () => JSON.stringify(parseCoordinatorUserPrompt(ORDINARY_CARD_PROMPT)));
__try("PARSED_ORDINARY_MARKER", () => JSON.stringify(parseCoordinatorUserPrompt(ORDINARY_MARKER_PROMPT)));
__try("OPTIMISTIC_WITH_CONTEXT", () => {
  const el = renderCoordinatorChatMessage({
    role: "user", author_name: "Admin", body: "Redeploy the app with recent changes",
    system_context: "Board changes since your last turn (delta):\n- moved card CARD-1",
  });
  return el && el.innerHTML;
});
const COORDINATOR_INSTRUCTIONS = "You are the board coordinator. Help the user manage this board and respond naturally. To create/update/move/assign/comment/delete cards include exactly one fenced board-actions block. Valid list_kind values backlog,ready,in_progress,review,done,blocked.\n";
const REPRIME_SYSTEM_CONTEXT = COORDINATOR_INSTRUCTIONS + "Project: Alpha (/tmp/alpha)\nLists/cards:\n- [backlog] ALPHA-1 CARD-1 \"Surviving card\"\nBoard URL: http://127.0.0.1:8787/ — share this link with the user when they ask for a link to the board.\nContext note: this coordinator session was re-primed with the current board snapshot above because the upstream context was compacted/reset or its priming turn is no longer in the upstream transcript. Retained: the board still stores 2 earlier chat message(s) for this session, and the snapshot above is the current board state. Lost: earlier upstream-only context (including the original priming turn) may no longer be available to you upstream; do not rely on remembering details that are not in this prompt or the retained transcript.\nTranscript divergence detected (stored board messages vs upstream transcript): upstream transcript is empty but the board stores 2 message(s) for this session (upstream compaction/reset). The fresh snapshot above replaces any stale upstream board state.";
const REPRIME_PROMPT = REPRIME_SYSTEM_CONTEXT + "\n\nUser message: second turn";
const FIRST_PRIME_SYSTEM_CONTEXT = COORDINATOR_INSTRUCTIONS + "Project: Alpha (/tmp/alpha)\nLists/cards:\n- [backlog] ALPHA-1 CARD-1 \"Surviving card\"\nBoard URL: http://127.0.0.1:8787/ — share this link with the user when they ask for a link to the board.";
const FIRST_PRIME_PROMPT = FIRST_PRIME_SYSTEM_CONTEXT + "\n\nUser message: first turn";
__try("REPRIME_RENDER", () => sessionMessageHtml({
  id: "msg_u_reprime", type: "user", time: { created: 1700000006000 },
  text: REPRIME_PROMPT,
}, null));
__try("FIRST_PRIME_RENDER", () => sessionMessageHtml({
  id: "msg_u_first_prime", type: "user", time: { created: 1700000007000 },
  text: FIRST_PRIME_PROMPT,
}, null));
__try("PARSED_REPRIME", () => JSON.stringify(parseCoordinatorUserPrompt(REPRIME_PROMPT)));
__try("PARSED_FIRST_PRIME", () => JSON.stringify(parseCoordinatorUserPrompt(FIRST_PRIME_PROMPT)));
__try("OPTIMISTIC_REPRIME_RAW", () => {
  const el = renderCoordinatorChatMessage({
    role: "user", author_name: "Admin", body: "second turn",
    system_context: REPRIME_SYSTEM_CONTEXT,
  });
  return el && el.innerHTML;
});
__try("STORED_REPRIME_RENDER", () => {
  // A stored user message whose body is the raw upstream re-prime prompt
  // (direct-sync import / recovered turn): the stored-history fallback must
  // render the user's text, never the internal priming instructions.
  const el = renderCoordinatorChatMessage({
    role: "user", author_name: "Admin", body: REPRIME_PROMPT,
  });
  return el && el.innerHTML;
});
const EMPTY_STORED_REPRIME_CONTEXT = "Project: Alpha (/tmp/alpha)\nLists/cards:\n- [backlog] ALPHA-1 CARD-1 \"Surviving card\"\nBoard URL: http://127.0.0.1:8787/ — share this link with the user when they ask for a link to the board.\nContext note: this coordinator session was re-primed with the current board snapshot above because the upstream context was compacted/reset or its priming turn is no longer in the upstream transcript. Retained: no earlier board chat messages are stored for this session, and the snapshot above is the current board state. Lost: earlier upstream-only context (including the original priming turn) may no longer be available to you upstream; do not rely on remembering details that are not in this prompt or the retained transcript.";
__try("OPTIMISTIC_EMPTY_STORED_REPRIME", () => {
  const el = renderCoordinatorChatMessage({
    role: "user", author_name: "Admin", body: "second turn",
    system_context: EMPTY_STORED_REPRIME_CONTEXT,
  });
  return el && el.innerHTML;
});
"##;

fn run_harness_once() -> Option<String> {
    let app_js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-coordinator-system-context-harness-{}.js",
        Uuid::new_v4()
    ));
    std::fs::write(&path, &script).expect("harness script should be writable");

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("gjs") {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(
                output.status.success(),
                "gjs harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                output.status
            );
            Some(format!("{stdout}\n{stderr}"))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => match run("node") {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
                assert!(
                    output.status.success(),
                    "node harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
                    output.status
                );
                Some(format!("{stdout}\n{stderr}"))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping JS harness: neither `gjs` nor `node` found in PATH");
                None
            }
            Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_section(label: &str) -> Option<String> {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once).as_deref()?;
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    Some(rest[..end].trim().to_owned())
}

fn assert_contains_all(segment: &str, label: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !segment.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{label} should contain {needles:?}; missing: {missing:?}; segment: {segment}"
    );
}

fn assert_lacks(segment: &str, label: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| segment.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{label} must NOT contain {needles:?}; present: {present:?}; segment: {segment}"
    );
}

/// Slice the `.sv-user-bubble` element out of rendered HTML so assertions can
/// distinguish the clean user bubble from the attached system-context note.
fn user_bubble_html(html: &str) -> &str {
    let start = html
        .find("sv-user-bubble")
        .unwrap_or_else(|| panic!("rendered HTML should contain sv-user-bubble: {html}"));
    let rest = &html[start..];
    let end = rest
        .find("sv-system-context")
        .or_else(|| rest.find("</div></div>").map(|i| i + "</div></div>".len()))
        .unwrap_or(rest.len());
    &rest[..end]
}

#[tokio::test]
async fn delta_prompt_renders_clean_user_bubble_and_separate_system_context_note() {
    let Some(html) = harness_section("DELTA_RENDER") else {
        return;
    };
    assert_contains_all(
        &html,
        "delta prompt render",
        &[
            "sv-user-bubble",
            "Redeploy the app with recent changes",
            "sv-system-context",
            "System added board context",
            "Board changes since your last turn (delta):",
            "moved card CARD-1 from backlog to ready",
        ],
    );
    assert_lacks(&html, "delta prompt render", &["User message: Redeploy"]);
    let bubble = user_bubble_html(&html);
    assert_contains_all(
        bubble,
        "delta prompt user bubble",
        &["Redeploy the app with recent changes"],
    );
    assert_lacks(
        bubble,
        "delta prompt user bubble",
        &[
            "Board changes since your last turn",
            "moved card CARD-1",
            "System added board context",
        ],
    );

    if let Some(parsed) = harness_section("PARSED_DELTA") {
        assert_contains_all(
            &parsed,
            "parseCoordinatorUserPrompt(delta)",
            &[
                "\"userText\":\"Redeploy the app with recent changes\"",
                "Board changes since your last turn (delta):",
                "moved card CARD-1 from backlog to ready",
            ],
        );
        assert_lacks(
            &parsed,
            "parseCoordinatorUserPrompt(delta)",
            &["User message: Redeploy"],
        );
    }
}

#[tokio::test]
async fn snapshot_and_system_note_prompts_render_as_separate_system_context() {
    let Some(snapshot_html) = harness_section("SNAPSHOT_RENDER") else {
        return;
    };
    assert_contains_all(
        &snapshot_html,
        "snapshot prompt render",
        &[
            "What is on the board?",
            "sv-system-context",
            "System added board context",
            "Board snapshot (no stored snapshot from your last turn",
            "CARD-1 [ready] Fix login",
        ],
    );
    let snapshot_bubble = user_bubble_html(&snapshot_html);
    assert_contains_all(
        snapshot_bubble,
        "snapshot prompt user bubble",
        &["What is on the board?"],
    );
    assert_lacks(
        snapshot_bubble,
        "snapshot prompt user bubble",
        &[
            "Board snapshot (no stored snapshot",
            "CARD-1 [ready] Fix login",
        ],
    );

    let Some(note_html) = harness_section("SYSTEM_NOTE_RENDER") else {
        return;
    };
    assert_contains_all(
        &note_html,
        "system-note prompt render",
        &[
            "fix the board actions",
            "sv-system-context",
            "System added board context",
            "System note: the previous coordinator reply had board-actions",
        ],
    );
    let note_bubble = user_bubble_html(&note_html);
    assert_contains_all(
        note_bubble,
        "system-note prompt user bubble",
        &["fix the board actions"],
    );
    assert_lacks(
        note_bubble,
        "system-note prompt user bubble",
        &["System note: the previous coordinator reply"],
    );

    if let Some(parsed_note) = harness_section("PARSED_SYSTEM_NOTE") {
        assert_contains_all(
            &parsed_note,
            "parseCoordinatorUserPrompt(system note)",
            &[
                "\"userText\":\"fix the board actions\"",
                "System note: the previous coordinator reply had board-actions",
            ],
        );
    }
}

#[tokio::test]
async fn clean_followup_and_ordinary_messages_render_unchanged_without_context_note() {
    let Some(clean_html) = harness_section("CLEAN_FOLLOWUP_RENDER") else {
        return;
    };
    assert_contains_all(
        &clean_html,
        "clean follow-up render",
        &["just say hi", "sv-user-bubble"],
    );
    assert_lacks(
        &clean_html,
        "clean follow-up render",
        &[
            "sv-system-context",
            "System added board context",
            "User message:",
        ],
    );

    let Some(card_html) = harness_section("ORDINARY_CARD_RENDER") else {
        return;
    };
    assert_contains_all(
        &card_html,
        "ordinary card-session user render",
        &[
            "Please review this patch",
            "It touches the parser and tests",
        ],
    );
    assert_lacks(
        &card_html,
        "ordinary card-session user render",
        &["sv-system-context", "System added board context"],
    );
    assert_eq!(
        card_html.matches("sv-user-bubble").count(),
        1,
        "ordinary user message should render one normal bubble, got: {card_html}"
    );

    let Some(marker_html) = harness_section("ORDINARY_MARKER_RENDER") else {
        return;
    };
    assert_contains_all(
        &marker_html,
        "ordinary message containing marker-like text renders unchanged",
        &[
            "Here is the log you asked for:",
            "User message: hello world",
        ],
    );
    assert_lacks(
        &marker_html,
        "ordinary message containing marker-like text",
        &["sv-system-context", "System added board context"],
    );

    if let Some(parsed_ordinary) = harness_section("PARSED_ORDINARY") {
        assert_contains_all(
            &parsed_ordinary,
            "parseCoordinatorUserPrompt(ordinary)",
            &[
                "\"userText\":\"Please review this patch\\nIt touches the parser and tests\"",
                "\"systemContext\":\"\"",
            ],
        );
    }
    if let Some(parsed_marker) = harness_section("PARSED_ORDINARY_MARKER") {
        assert_contains_all(
            &parsed_marker,
            "parseCoordinatorUserPrompt(ordinary marker-like text)",
            &[
                "\"userText\":\"Here is the log you asked for:\\nUser message: hello world\"",
                "\"systemContext\":\"\"",
            ],
        );
    }
}

#[tokio::test]
async fn optimistic_and_stored_coordinator_messages_can_show_system_context_note() {
    let Some(html) = harness_section("OPTIMISTIC_WITH_CONTEXT") else {
        return;
    };
    if html.starts_with("__ERROR__") {
        panic!("renderCoordinatorChatMessage threw while rendering system context: {html}");
    }
    assert_contains_all(
        &html,
        "optimistic coordinator message with system context",
        &[
            "Redeploy the app with recent changes",
            "sv-system-context",
            "System added board context",
            "Board changes since your last turn (delta):",
            "moved card CARD-1",
        ],
    );
    assert_lacks(&html, "optimistic coordinator message", &["User message:"]);
}

#[tokio::test]
async fn reprime_prompt_hides_coordinator_instructions_from_visible_system_context() {
    // Raw upstream re-prime prompt: render must keep the clean user bubble
    // and visible re-prime context note, but hide the internal coordinator
    // priming instructions block.
    let Some(html) = harness_section("REPRIME_RENDER") else {
        return;
    };
    if html.starts_with("__ERROR__") {
        panic!("sessionMessageHtml threw while rendering re-prime prompt: {html}");
    }
    assert_contains_all(
        &html,
        "re-prime prompt render",
        &[
            "sv-user-bubble",
            "second turn",
            "sv-system-context",
            "System added board context",
            "Context note: this coordinator session was re-primed",
            "Project: Alpha",
            "CARD-1",
            "Retained:",
            "Lost:",
        ],
    );
    assert_lacks(
        &html,
        "re-prime prompt render",
        &[
            "You are the board coordinator",
            "Valid list_kind values",
            "User message: second turn",
        ],
    );
    let bubble = user_bubble_html(&html);
    assert_contains_all(bubble, "re-prime prompt user bubble", &["second turn"]);
    assert_lacks(
        bubble,
        "re-prime prompt user bubble",
        &[
            "You are the board coordinator",
            "Valid list_kind values",
            "Project: Alpha",
            "Context note: this coordinator session was re-primed",
        ],
    );

    if let Some(parsed) = harness_section("PARSED_REPRIME") {
        if parsed.starts_with("__ERROR__") {
            panic!("parseCoordinatorUserPrompt threw on re-prime prompt: {parsed}");
        }
        assert_contains_all(
            &parsed,
            "parseCoordinatorUserPrompt(re-prime)",
            &[
                "\"userText\":\"second turn\"",
                "Context note: this coordinator session was re-primed",
                "Project: Alpha",
                "CARD-1",
            ],
        );
        assert_lacks(
            &parsed,
            "parseCoordinatorUserPrompt(re-prime)",
            &[
                "You are the board coordinator",
                "Valid list_kind values",
                "User message: second turn",
            ],
        );
    }

    // Optimistic path: a raw re-prime system_context (as returned before
    // the backend stripped it) must also render without the instructions.
    if let Some(optimistic) = harness_section("OPTIMISTIC_REPRIME_RAW") {
        if optimistic.starts_with("__ERROR__") {
            panic!(
                "renderCoordinatorChatMessage threw on raw re-prime system_context: {optimistic}"
            );
        }
        assert_contains_all(
            &optimistic,
            "optimistic raw re-prime render",
            &[
                "second turn",
                "sv-system-context",
                "Context note: this coordinator session was re-primed",
                "Project: Alpha",
            ],
        );
        assert_lacks(
            &optimistic,
            "optimistic raw re-prime render",
            &["You are the board coordinator", "Valid list_kind values"],
        );
    }

    // First priming turn stays unchanged: instructions remain visible in
    // the system context (existing behaviour, do not hide first-turn priming).
    if let Some(first_html) = harness_section("FIRST_PRIME_RENDER") {
        assert_contains_all(
            &first_html,
            "first-prime prompt render",
            &[
                "first turn",
                "sv-system-context",
                "You are the board coordinator",
                "Project: Alpha",
            ],
        );
    }
    if let Some(parsed_first) = harness_section("PARSED_FIRST_PRIME") {
        assert_contains_all(
            &parsed_first,
            "parseCoordinatorUserPrompt(first prime)",
            &[
                "\"userText\":\"first turn\"",
                "You are the board coordinator",
                "Project: Alpha",
            ],
        );
    }
}

/// Slice a top-level `function <name>(` declaration up to the next
/// top-level function declaration.
fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let needle = format!("function {name}(");
    let start = src
        .find(&needle)
        .unwrap_or_else(|| panic!("app.js should define `{needle}`"));
    let rest = &src[start + needle.len()..];
    let mut end = rest.len();
    for boundary in ["\nfunction ", "\nasync function "] {
        if let Some(index) = rest.find(boundary) {
            end = end.min(index);
        }
    }
    &rest[..end]
}

#[tokio::test]
async fn edit_and_retry_buttons_are_bound_to_clean_user_text() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let renderer = function_region(&js, "sessionMessageElement");
    assert_contains_all(
        renderer,
        "sessionMessageElement",
        &[
            "parseCoordinatorUserPrompt",
            "editChatMessage(surface, text)",
            "resendChatMessage(text)",
            "systemContextNoteHtml",
        ],
    );
}

#[tokio::test]
async fn send_and_message_event_attach_system_context_to_optimistic_bubble() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let send_region = function_region(&js, "sendCoordinatorChatMessage");
    assert_contains_all(
        send_region,
        "sendCoordinatorChatMessage optimistic system-context handoff",
        &[
            "attachCoordinatorChatOptimisticSystemContext",
            "system_context",
        ],
    );
    let event_region = function_region(&js, "handleCoordinatorChatMessageEvent");
    assert_contains_all(
        event_region,
        "handleCoordinatorChatMessageEvent optimistic system-context handoff",
        &[
            "attachCoordinatorChatOptimisticSystemContext",
            "system_context",
        ],
    );
    let helper_region = function_region(&js, "attachCoordinatorChatOptimisticSystemContext");
    assert_contains_all(
        helper_region,
        "attachCoordinatorChatOptimisticSystemContext",
        &[
            "coordinator-chat-optimistic",
            "sv-system-context",
            "systemContextNoteHtml",
        ],
    );
}

#[tokio::test]
async fn stored_reprime_message_body_never_renders_coordinator_instructions() {
    // Stored-history fallback (and the restored pending-turn bubble): a
    // stored user body may be the raw upstream re-prime prompt when the
    // exchange was imported by direct sync or recovered after a capture
    // timeout. Rendering it verbatim put the full instructions block back in
    // the visible coordinator chat (OPENCO-143 recurrence).
    let Some(html) = harness_section("STORED_REPRIME_RENDER") else {
        return;
    };
    if html.starts_with("__ERROR__") {
        panic!("renderCoordinatorChatMessage threw on stored re-prime body: {html}");
    }
    assert_contains_all(&html, "stored re-prime render", &["second turn"]);
    assert_lacks(
        &html,
        "stored re-prime render",
        &[
            "You are the board coordinator",
            "Valid list_kind values",
            "User message: second turn",
        ],
    );

    // The re-prime context produced when the board stores no messages must
    // still render its snapshot/context note (no instructions to hide).
    let Some(optimistic) = harness_section("OPTIMISTIC_EMPTY_STORED_REPRIME") else {
        return;
    };
    if optimistic.starts_with("__ERROR__") {
        panic!("renderCoordinatorChatMessage threw on empty-stored re-prime context: {optimistic}");
    }
    assert_contains_all(
        &optimistic,
        "empty-stored re-prime context render",
        &[
            "second turn",
            "sv-system-context",
            "Project: Alpha",
            "Context note: this coordinator session was re-primed",
        ],
    );
    assert_lacks(
        &optimistic,
        "empty-stored re-prime context render",
        &["You are the board coordinator", "Valid list_kind values"],
    );
}
