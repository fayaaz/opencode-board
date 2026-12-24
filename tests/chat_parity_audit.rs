//! Coordinator-chat parity audit guards (OPENCO-107).
//!
//! Pins the deliverables of the audit:
//! - `docs/coordinator-chat-parity.md` covers every required parity area
//!   and every prioritized gap row maps to a test or follow-up ticket;
//! - the shared OpenCode v2 fixtures (`tests/fixtures/opencode_v2_chat_transcript.json`
//!   and `tests/fixtures/opencode_v2_event_stream.json`) keep real wire
//!   shapes and cover the transcript/event taxonomy;
//! - the shared transcript fixture renders through the shipped
//!   `static/app.js` renderer without raw JSON or unescaped HTML;
//! - the shared event stream is relayed/normalized by the real board
//!   server (fake OpenCode SSE -> board WS `session_event`) and replayed
//!   through the shipped pure reducer to the expected final transcript.
//!
//! Follow-up implementation gaps are tracked on the board and in the
//! audit doc rather than asserted as failing behaviour here.

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures_util::StreamExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::protocol::Message;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

const TRANSCRIPT_FIXTURE: &str = "tests/fixtures/opencode_v2_chat_transcript.json";
const EVENT_FIXTURE: &str = "tests/fixtures/opencode_v2_event_stream.json";

const REQUIRED_PARITY_AREAS: &[&str] = &[
    "live streaming / thinking / tool status",
    "message identity",
    "transcript sync / dedup / pagination",
    "pending / queued messages",
    "retry / error / reconnect states",
    "session switching / history",
    "markdown / code rendering",
    "attachments",
    "copy / actions",
    "scroll / open-state preservation",
    "accessibility",
];

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

fn fixture_json(relative: &str) -> Value {
    let raw = repo_file(relative);
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("{relative} should be valid JSON: {e}"))
}

fn app_js_stripped() -> String {
    repo_file("static/app.js")
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n")
}

fn unique_temp_script(prefix: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{prefix}-{}.js", Uuid::new_v4()))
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

/// Run a JS harness with `node`, falling back to `gjs`. Returns `None` only
/// when neither runner exists (mirroring `tests/js_syntax.rs`); a failing
/// harness panics with both streams.
fn run_js_script(prefix: &str, script: &str, expected_marker: &str) -> Option<String> {
    let path = unique_temp_script(prefix);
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

fn section<'a>(output: &'a str, label: &str) -> &'a str {
    let start = format!("===SECTION:{label}===");
    let end = format!("===END:{label}===");
    let start_at = output
        .find(&start)
        .unwrap_or_else(|| panic!("harness output should contain {start}; output:\n{output}"));
    let rest = &output[start_at + start.len()..];
    let end_at = rest
        .find(&end)
        .unwrap_or_else(|| panic!("harness output should contain {end}; output:\n{output}"));
    rest[..end_at].trim()
}

fn assert_contains_all(segment: &str, label: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !segment.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{label} should contain {needles:?}; missing: {missing:?}; segment:\n{segment}"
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
        "{label} must NOT contain {needles:?}; present: {present:?}; segment:\n{segment}"
    );
}

// ---------------------------------------------------------------------------
// 1. Audit doc checklist coverage + test/ticket mapping
// ---------------------------------------------------------------------------

#[test]
fn parity_audit_doc_covers_areas_and_maps_every_gap() {
    let doc = repo_file("docs/coordinator-chat-parity.md");
    let lower = doc.to_lowercase();
    for area in REQUIRED_PARITY_AREAS {
        assert!(
            lower.contains(area),
            "docs/coordinator-chat-parity.md should cover required parity area {area:?}"
        );
    }
    for needle in [
        "Priority",
        "tests/chat_parity_audit.rs",
        TRANSCRIPT_FIXTURE,
        EVENT_FIXTURE,
    ] {
        assert!(
            doc.contains(needle),
            "docs/coordinator-chat-parity.md should reference {needle:?}"
        );
    }

    let mut priority_rows = 0usize;
    let mut mapped_to_ticket = 0usize;
    let mut mapped_to_test = 0usize;
    for line in doc.lines() {
        let trimmed = line.trim();
        if !(trimmed.starts_with("| P0 ")
            || trimmed.starts_with("| P1 ")
            || trimmed.starts_with("| P2 ")
            || trimmed.starts_with("| P3 "))
        {
            continue;
        }
        let cells: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        assert_eq!(
            cells.len(),
            5,
            "prioritized checklist rows should have 5 columns (Priority | Area | Status | Reproducible check / evidence | Tracking): {line}"
        );
        assert!(
            ["P0", "P1", "P2", "P3"].contains(&cells[0]),
            "checklist row priority should be P0..P3, got {:?}: {line}",
            cells[0]
        );
        assert!(
            ["Covered", "Partial", "Gap"].contains(&cells[2]),
            "checklist row status should be Covered/Partial/Gap, got {:?}: {line}",
            cells[2]
        );
        assert!(
            !cells[1].is_empty() && !cells[3].is_empty() && !cells[4].is_empty(),
            "checklist row should fill every column: {line}"
        );
        let tracking = cells[4];
        let has_ticket = tracking.contains("OPENCO-");
        let has_test = tracking.contains("tests/") || tracking.contains("cargo test");
        assert!(
            has_ticket || has_test,
            "every checklist row must map to a test or follow-up ticket, got {tracking:?}: {line}"
        );
        if has_ticket {
            mapped_to_ticket += 1;
        }
        if has_test {
            mapped_to_test += 1;
        }
        priority_rows += 1;
    }
    assert!(
        priority_rows >= 11,
        "prioritized checklist should cover at least the 11 required areas, got {priority_rows} rows"
    );
    assert!(
        mapped_to_ticket >= 5,
        "expected concrete follow-up tickets for the identified parity gaps, got {mapped_to_ticket}"
    );
    assert!(
        mapped_to_test >= 10,
        "expected existing parity tests mapped in the checklist, got {mapped_to_test}"
    );
}

// ---------------------------------------------------------------------------
// 1b. OpenCode terminal UI (TUI) parity section coverage
// ---------------------------------------------------------------------------

#[test]
fn terminal_ui_parity_section_covers_tui_surfaces() {
    let doc = repo_file("docs/coordinator-chat-parity.md");
    let lower = doc.to_lowercase();
    let section_start = lower
        .find("opencode terminal ui parity")
        .unwrap_or_else(|| {
            panic!(
                "docs/coordinator-chat-parity.md should gain a clearly marked \
                 \"OpenCode terminal UI parity\" section (OpenCode v2.4.5 TUI audit)"
            )
        });
    let section = &lower[section_start..];

    let surface_groups: &[(&str, &[&str])] = &[
        ("slash command catalog", &["slash command"]),
        ("/help modal", &["/help"]),
        ("Ctrl+P command palette", &["ctrl+p"]),
        ("Shift+Tab agent switch", &["shift+tab"]),
        ("prompt history", &["prompt history", "history"]),
        (
            "@-mention skills/agents/files",
            &["@-mention", "@ mention", "mention"],
        ),
        ("type tags / groups", &["type tag", "group"]),
        ("grouped tool runs", &["grouped"]),
        ("session insights sidebar", &["insight", "sidebar"]),
        ("context %", &["context"]),
        ("token table", &["token"]),
        ("TPS metric", &["tps"]),
        ("TTFT metric", &["ttft"]),
        ("runtime metric", &["runtime"]),
        ("per-turn assistant footer", &["footer"]),
        ("composer", &["composer"]),
        ("composer model line", &["model"]),
        ("shell mode !", &["shell mode", "!"]),
        ("streaming", &["streaming"]),
        ("tabs", &["tab"]),
        ("persistence", &["persistence", "persist"]),
    ];
    for (label, variants) in surface_groups {
        assert!(
            variants.iter().any(|variant| section.contains(variant)),
            "terminal UI parity section should cover {label} (any of {variants:?})"
        );
    }

    assert!(
        section.contains("unsupported"),
        "terminal UI parity section should note intentionally unsupported TUI-only commands and why"
    );
    assert!(
        section.contains("tests/"),
        "terminal UI parity section should map surfaces to tests/ coverage"
    );
    assert!(
        section.contains("openco-") || section.contains("opencode-parity"),
        "terminal UI parity section should link follow-up tickets (OPENCO- or the opencode-parity label)"
    );
}

// ---------------------------------------------------------------------------
// 2. Shared fixture shape checks
// ---------------------------------------------------------------------------

#[test]
fn shared_v2_transcript_fixture_is_real_shape_and_covers_parity_categories() {
    let fixture = fixture_json(TRANSCRIPT_FIXTURE);
    assert_eq!(fixture["session_id"], "ses_parity");
    assert_eq!(fixture["cursor"]["next"], "cursor_older_page");
    let messages = fixture["data"]
        .as_array()
        .unwrap_or_else(|| panic!("{TRANSCRIPT_FIXTURE} should hold a data array"));
    assert!(
        messages.len() >= 11,
        "fixture should cover the message taxonomy, got {} messages",
        messages.len()
    );

    let mut ids = BTreeSet::new();
    let mut message_types = BTreeSet::new();
    let mut part_types = BTreeSet::new();
    let mut times = Vec::new();
    for message in messages {
        let id = message["id"]
            .as_str()
            .unwrap_or_else(|| panic!("message should have a string id: {message}"));
        assert!(
            ids.insert(id.to_owned()),
            "duplicate fixture message id {id}"
        );
        let ty = message["type"]
            .as_str()
            .unwrap_or_else(|| panic!("real OpenCode v2 message uses `type`: {message}"));
        assert!(
            message.get("role").is_none(),
            "real OpenCode v2 shape uses `type`, not `role`: {message}"
        );
        message_types.insert(ty.to_owned());
        if let Some(created) = message["time"]["created"].as_i64() {
            times.push(created);
        }
        if ty == "user" {
            assert!(
                message["text"].is_string(),
                "real v2 user message carries top-level text: {message}"
            );
        }
        if ty == "assistant" {
            for part in message["content"].as_array().unwrap_or_else(|| {
                panic!("real v2 assistant message carries content parts: {message}")
            }) {
                let part_type = part["type"]
                    .as_str()
                    .unwrap_or_else(|| panic!("part should carry type: {part}"));
                part_types.insert(part_type.to_owned());
            }
        }
    }
    for expected in [
        "user",
        "assistant",
        "synthetic",
        "system",
        "shell",
        "skill",
        "location-switched",
        "compaction",
        "agent-switched",
        "model-switched",
    ] {
        assert!(
            message_types.contains(expected),
            "fixture should cover message type {expected:?}; got {message_types:?}"
        );
    }
    for expected in [
        "step-start",
        "step-finish",
        "text",
        "reasoning",
        "tool",
        "file",
        "subtask",
        "todo",
    ] {
        assert!(
            part_types.contains(expected),
            "fixture should cover content part type {expected:?}; got {part_types:?}"
        );
    }
    // Real API returns newest-first by default; the fixture preserves that.
    assert!(
        times.windows(2).all(|pair| pair[0] >= pair[1]),
        "transcript fixture should stay newest-first like the default upstream page: {times:?}"
    );

    let raw = repo_file(TRANSCRIPT_FIXTURE);
    for needle in [
        "```rust",
        "<script>alert(1)</script>",
        "screenshot.png",
        "\"retry\"",
        "\"tokens\"",
    ] {
        assert!(
            raw.contains(needle),
            "transcript fixture should include {needle:?} for rendering coverage"
        );
    }
}

#[test]
fn shared_v2_event_stream_fixture_is_real_envelope_shape() {
    let fixture = fixture_json(EVENT_FIXTURE);
    assert_eq!(fixture["session_id"], "ses_parity");
    assert_eq!(fixture["other_session_id"], "ses_parity_other");
    let frames = fixture["frames"]
        .as_array()
        .unwrap_or_else(|| panic!("{EVENT_FIXTURE} should hold a frames array"));
    assert!(
        frames.len() >= 20,
        "event stream fixture should be representative"
    );
    let mut ids = BTreeSet::new();
    let mut types = BTreeSet::new();
    let mut duplicate_text_ended = 0usize;
    for frame in frames {
        let id = frame["id"]
            .as_str()
            .unwrap_or_else(|| panic!("v2 envelope should have an event id: {frame}"));
        assert!(ids.insert(id.to_owned()), "duplicate envelope id {id}");
        let ty = frame["type"]
            .as_str()
            .unwrap_or_else(|| panic!("v2 envelope should have a type: {frame}"));
        types.insert(ty.to_owned());
        assert!(
            frame["created"].is_number(),
            "v2 envelope should carry created timestamp: {frame}"
        );
        let data = frame["data"]
            .as_object()
            .unwrap_or_else(|| panic!("v2 envelope should carry a data object: {frame}"));
        assert!(
            data.get("sessionID")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()),
            "v2 envelope data should carry sessionID: {frame}"
        );
        if ty == "session.text.ended" && frame["id"].as_str() == Some("evt_009_dup") {
            duplicate_text_ended += 1;
        }
    }
    assert_eq!(
        duplicate_text_ended, 1,
        "fixture should exercise duplicate full-part suppression"
    );
    for expected in [
        "session.step.started",
        "session.step.ended",
        "session.reasoning.started",
        "session.reasoning.delta",
        "session.reasoning.ended",
        "session.text.started",
        "session.text.delta",
        "session.text.ended",
        "session.tool.input.started",
        "session.tool.input.delta",
        "session.tool.input.ended",
        "session.tool.called",
        "session.tool.progress",
        "session.tool.success",
        "session.tool.failed",
        "permission.asked",
        "session.inbox.enqueued",
        "session.execution.succeeded",
        "session.execution.failed",
    ] {
        assert!(
            types.contains(expected),
            "event fixture should cover {expected:?}; got {types:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Shared transcript fixture renders through the shipped shared renderer
// ---------------------------------------------------------------------------

const RENDER_STUB: &str = r##"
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
  el.appendChild = () => {}; el.setAttribute = () => {}; el.getAttribute = () => null;
  el.hasAttribute = () => false; el.focus = () => {}; el.click = () => {}; el.remove = () => {};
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

const RENDER_DRIVER: &str = r##"
(function () {
  function show(label, html) {
    console.log("===SECTION:" + label + "===");
    console.log(html == null ? "" : String(html));
    console.log("===END:" + label + "===");
  }
  try {
    for (const msg of FIXTURE.data) {
      const norm = normalizeChatMessage(msg);
      if (!norm || norm.id !== msg.id) throw new Error("normalizeChatMessage lost id for " + msg.id);
      show(msg.id, sessionMessageHtml(msg, null));
    }
    show("NORMALIZE_USER", JSON.stringify({
      id: normalizeChatMessage(FIXTURE.data.find((m) => m.id === "msg_u_2")).id,
      role: normalizeChatMessage(FIXTURE.data.find((m) => m.id === "msg_u_2")).role,
      files: normalizeChatMessage(FIXTURE.data.find((m) => m.id === "msg_u_2")).files.length
    }));
    if (typeof print === "function") print("PARITY_RENDER_OK");
    else console.log("PARITY_RENDER_OK");
  } catch (e) {
    show("DRIVER_ERROR", String((e && e.stack) || e));
    if (typeof print === "function") print("PARITY_RENDER_FAILED");
    else console.log("PARITY_RENDER_FAILED");
  }
})();
"##;

#[test]
fn shared_v2_transcript_fixture_renders_through_shared_renderer() {
    let fixture_raw = repo_file(TRANSCRIPT_FIXTURE);
    let fixture = fixture_json(TRANSCRIPT_FIXTURE);
    let script = format!(
        "{RENDER_STUB}\n{}\nconst FIXTURE = {fixture_raw};\n{RENDER_DRIVER}\n",
        app_js_stripped()
    );
    let Some(output) = run_js_script(
        "opencode-board-parity-transcript",
        &script,
        "PARITY_RENDER_OK",
    ) else {
        eprintln!("skipping transcript render harness: neither node nor gjs found");
        return;
    };
    assert!(
        !output.contains("DRIVER_ERROR"),
        "fixture render driver failed:\n{output}"
    );
    for msg in fixture["data"].as_array().expect("fixture data") {
        let id = msg["id"].as_str().expect("fixture message id");
        let rendered = section(&output, id);
        assert_lacks(
            rendered,
            &format!("message {id}"),
            &[
                "__ERROR__",
                "DRIVER_ERROR",
                "&quot;type&quot;:",
                "&quot;content&quot;:",
            ],
        );
    }

    let final_assistant = section(&output, "msg_a_final");
    assert_contains_all(
        final_assistant,
        "msg_a_final render",
        &[
            "sv-assistant",
            "sv-reasoning",
            "I checked the parser",
            "sv-text",
            "<h4>Summary</h4>",
            "<strong>parser</strong>",
            "sv-code",
            "data-lang=\"rust\"",
            "sv-code-copy",
            "tok-keyword",
            "sv-table",
            "sv-link",
            "target=\"_blank\"",
            "task-list-item",
            "sv-tool",
            "sv-tool-status",
            "sv-diff",
            "+new",
            "-old",
            "sv-meta-usage",
            "sv-step-start",
            "sv-step-finish",
            "&lt;script&gt;alert(1)&lt;/script&gt;",
        ],
    );
    assert_lacks(
        final_assistant,
        "msg_a_final render",
        &["<script>alert(1)</script>"],
    );

    let user_attachment = section(&output, "msg_u_2");
    assert_contains_all(
        user_attachment,
        "msg_u_2 render",
        &[
            "Please inspect the attached screenshot.",
            "screenshot.png",
            "sv-attachment-thumb",
            "data:image/png;base64,aGVsbG8=",
            "sv-meta",
        ],
    );

    let retry = section(&output, "msg_a_retry");
    assert_contains_all(
        retry,
        "msg_a_retry render",
        &[
            "Retrying after the rate limit.",
            "sv-retry",
            "Retry attempt 2",
            "too many requests",
            "retry in 2s",
        ],
    );

    let tools = section(&output, "msg_a_tools");
    assert_contains_all(
        tools,
        "msg_a_tools render",
        &[
            "sv-subtask",
            "Inspect parser",
            "ses_child_parity",
            "data-child-session-id=\"ses_child_parity\"",
            "Jump into session",
            "sv-todos",
            "Write the RED test",
            "in_progress",
            "sv-tool",
            "sv-tool-error",
            "permission denied",
        ],
    );

    let synthetic = section(&output, "msg_synthetic");
    assert_contains_all(
        synthetic,
        "msg_synthetic render",
        &["sv-notice-synthetic", "Background shell", "cargo test"],
    );
    assert_lacks(synthetic, "msg_synthetic render", &["<background-result"]);

    let shell = section(&output, "msg_shell");
    assert_contains_all(
        shell,
        "msg_shell render",
        &["sv-shell", "git status --short", "M static/app.js"],
    );
    let system = section(&output, "msg_system");
    assert_contains_all(
        system,
        "msg_system render",
        &["sv-notice", "System", "System instructions updated"],
    );
    let skill = section(&output, "msg_skill");
    assert_contains_all(skill, "msg_skill render", &["Skill", "browser-harness"]);
    let location = section(&output, "msg_loc");
    assert_contains_all(
        location,
        "msg_loc render",
        &["Location switched", "/tmp/other-worktree"],
    );
    let compaction = section(&output, "msg_compaction");
    assert_contains_all(
        compaction,
        "msg_compaction render",
        &["sv-compaction", "Compacted history"],
    );
    let agent_switch = section(&output, "msg_agent_switch");
    assert_contains_all(
        agent_switch,
        "msg_agent_switch render",
        &["Agent switched", "build", "plan"],
    );
    let model_switch = section(&output, "msg_model_switch");
    assert_contains_all(
        model_switch,
        "msg_model_switch render",
        &["Model switched", "gpt-5"],
    );
    let initial_user = section(&output, "msg_u_1");
    assert_contains_all(initial_user, "msg_u_1 render", &["Start the audit."]);
    let normalized = section(&output, "NORMALIZE_USER");
    assert_eq!(
        normalized, r#"{"id":"msg_u_2","role":"user","files":1}"#,
        "normalizeChatMessage should preserve id/role/attachments"
    );
}

// ---------------------------------------------------------------------------
// 4. Shared event stream: fake OpenCode SSE -> board WS -> pure reducer
// ---------------------------------------------------------------------------

struct FakeStreamState {
    frames: Vec<Value>,
    ws_ready: tokio::sync::watch::Sender<bool>,
}

async fn fake_event_stream(
    State(state): State<Arc<FakeStreamState>>,
    headers: HeaderMap,
) -> Response {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if got != EXPECTED_AUTH {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"error":"unauthorized"}"#))
            .expect("401 response should build");
    }
    let frames = state.frames.clone();
    let ready = state.ws_ready.subscribe();
    let stream = futures_util::stream::unfold((0usize, ready), move |(n, mut ready)| {
        let frames = frames.clone();
        async move {
            if n >= frames.len() {
                std::future::pending::<()>().await;
                unreachable!("SSE stream stays open after the fixture frames");
            }
            if n == 0 {
                while !*ready.borrow() {
                    if ready.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
            }
            tokio::time::sleep(if n == 0 {
                Duration::from_millis(300)
            } else {
                Duration::from_millis(25)
            })
            .await;
            let line = format!("data: {}\n\n", frames[n]);
            Some((Ok::<Bytes, Infallible>(Bytes::from(line)), (n + 1, ready)))
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("SSE response should build")
}

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-parity-audit-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

fn chat_stream_pure_block() -> String {
    let source = repo_file("static/app.js");
    let begin = source
        .find("// BEGIN chat-stream-pure")
        .expect("app.js should have the chat-stream-pure begin marker");
    let start = begin + "// BEGIN chat-stream-pure".len();
    let end = source[start..]
        .find("// END chat-stream-pure")
        .expect("app.js should have the chat-stream-pure end marker");
    source[start..start + end].to_owned()
}

#[tokio::test]
async fn shared_v2_event_stream_relays_and_replays_to_expected_transcript() {
    let fixture = fixture_json(EVENT_FIXTURE);
    let frames = fixture["frames"]
        .as_array()
        .expect("event fixture frames")
        .clone();
    let (ws_ready, _rx) = tokio::sync::watch::channel(false);
    let fake_state = Arc::new(FakeStreamState { frames, ws_ready });
    let fake_app = Router::new()
        .route("/api/event", get(fake_event_stream))
        .with_state(fake_state.clone());
    let fake_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let fake_addr = fake_listener.local_addr().expect("fake addr");
    tokio::spawn(async move {
        let _ = axum::serve(fake_listener, fake_app).await;
    });

    let mut config = Config::for_test(&temp_database_url());
    config.coordinator_enabled = false;
    config.opencode_url = format!("http://127.0.0.1:{}", fake_addr.port());
    config.opencode_password = Some("testpw".to_owned());
    let app = build_app(config).await.expect("build_app should succeed");
    let board_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("board should bind");
    let board_addr = board_listener.local_addr().expect("board addr");
    tokio::spawn(async move {
        let _ = axum::serve(board_listener, app).await;
    });

    let base_url = format!("http://127.0.0.1:{}", board_addr.port());
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base_url}/api/auth/bootstrap"))
        .json(&json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }))
        .send()
        .await
        .expect("bootstrap request should be sent");
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "bootstrap should succeed"
    );
    let set_cookie = response
        .headers()
        .get("set-cookie")
        .and_then(|value| value.to_str().ok())
        .expect("bootstrap should set a session cookie")
        .to_owned();
    let cookie = set_cookie
        .split(';')
        .find(|part| part.trim().starts_with("session="))
        .expect("session cookie pair")
        .trim()
        .to_owned();

    let ws_url = format!("ws://127.0.0.1:{}/api/ws", board_addr.port());
    let host = format!("127.0.0.1:{}", board_addr.port());
    let request = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(&ws_url)
        .header("Host", host)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Cookie", cookie)
        .body(())
        .expect("WS handshake request should build");
    let (mut ws, _response) = connect_async(request).await.expect("WS connect");
    let _ = fake_state.ws_ready.send(true);

    // 24 normalized events are expected: 22 for ses_parity (one duplicate
    // full text snapshot is suppressed) + 2 for the other session.
    const EXPECTED_EVENTS: usize = 24;
    let mut events: Vec<Value> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while events.len() < EXPECTED_EVENTS && Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value["type"] == "session_event" {
                        events.push(value);
                    }
                }
            }
            Ok(Some(Ok(_))) => continue,
            Ok(Some(Err(e))) => panic!("WS error while collecting fixture events: {e}"),
            Ok(None) => break,
            Err(_) => break,
        }
    }
    assert_eq!(
        events.len(),
        EXPECTED_EVENTS,
        "expected {EXPECTED_EVENTS} normalized fixture events, got {}: {events:#?}",
        events.len()
    );
    // Grace window: a duplicated/late event after the expected set is a bug.
    let settle = Duration::from_millis(400);
    if let Ok(Some(Ok(Message::Text(text)))) = tokio::time::timeout(settle, ws.next()).await {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            assert_ne!(
                value["type"], "session_event",
                "unexpected extra session_event after fixture frames: {value}"
            );
        }
    }

    let epochs: BTreeSet<String> = events
        .iter()
        .map(|event| event["epoch"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(
        epochs.len(),
        1,
        "one SSE connection should share one epoch: {epochs:?}"
    );
    assert!(
        !epochs.iter().next().unwrap().is_empty(),
        "epoch should be non-empty"
    );

    let parity: Vec<&Value> = events
        .iter()
        .filter(|event| event["session_id"] == "ses_parity")
        .collect();
    let other: Vec<&Value> = events
        .iter()
        .filter(|event| event["session_id"] == "ses_parity_other")
        .collect();
    assert_eq!(parity.len(), 22, "ses_parity event count");
    assert_eq!(other.len(), 2, "other session event count");
    let parity_seqs: Vec<u64> = parity
        .iter()
        .map(|event| event["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(
        parity_seqs,
        (1..=22).collect::<Vec<u64>>(),
        "parity sequences should be 1..=22"
    );
    let other_seqs: Vec<u64> = other
        .iter()
        .map(|event| event["seq"].as_u64().expect("seq"))
        .collect();
    assert_eq!(
        other_seqs,
        vec![1, 2],
        "per-session sequences are independent"
    );

    let by_type = |ty: &str, session: &str| -> Vec<&Value> {
        events
            .iter()
            .filter(|event| event["event_type"] == ty && event["session_id"] == session)
            .collect()
    };
    let text_ended = by_type("session.text.ended", "ses_parity");
    assert_eq!(
        text_ended.len(),
        1,
        "duplicate full text snapshot should be suppressed"
    );
    assert_eq!(text_ended[0]["part"]["text"], "Hello");
    assert_eq!(text_ended[0]["status"], "responding");

    let reasoning_deltas: Vec<&str> = by_type("session.reasoning.delta", "ses_parity")
        .iter()
        .map(|event| event["delta"].as_str().expect("reasoning delta"))
        .collect();
    assert_eq!(reasoning_deltas, vec!["think ", "more"]);
    assert_eq!(
        by_type("session.reasoning.delta", "ses_parity")[0]["status"],
        "thinking"
    );

    let tool_success = by_type("session.tool.success", "ses_parity")[0];
    assert_eq!(tool_success["status"], "tool-completed");
    assert_eq!(tool_success["part"]["name"], "bash");
    assert_eq!(tool_success["part"]["state"]["status"], "completed");
    assert_eq!(tool_success["part"]["state"]["output"], "ok");
    assert_eq!(tool_success["part"]["state"]["input"]["command"], "ls");

    let tool_failed = by_type("session.tool.failed", "ses_parity")[0];
    assert_eq!(tool_failed["status"], "tool-error");
    assert_eq!(tool_failed["part"]["name"], "edit");
    assert_eq!(tool_failed["part"]["state"]["status"], "error");
    assert_eq!(
        tool_failed["part"]["state"]["error"]["message"],
        "permission denied"
    );

    assert_eq!(
        by_type("permission.asked", "ses_parity")[0]["status"],
        "waiting-permission"
    );
    assert_eq!(
        by_type("session.inbox.enqueued", "ses_parity")[0]["event_type"],
        "session.inbox.enqueued"
    );
    assert_eq!(
        by_type("session.execution.succeeded", "ses_parity")[0]["status"],
        "idle"
    );
    assert_eq!(
        by_type("session.execution.failed", "ses_parity_other")[0]["status"],
        "idle"
    );

    // Replay the normalized parity events through the shipped pure reducer.
    let parity_json = serde_json::to_string(&parity).expect("parity events serialize");
    let reducer_script = format!(
        "{}\nconst EVENTS = {parity_json};\n{}\n",
        chat_stream_pure_block(),
        REDUCER_DRIVER
    );
    let Some(output) = run_js_script(
        "opencode-board-parity-reducer",
        &reducer_script,
        "PARITY_REDUCER_OK",
    ) else {
        eprintln!("skipping fixture reducer harness: neither node nor gjs found");
        return;
    };
    assert!(
        output.contains("PARITY_REDUCER_OK"),
        "fixture reducer replay failed:\n{output}"
    );
}

const REDUCER_DRIVER: &str = r##"
(function () {
  function assert(cond, label) { if (!cond) throw new Error(label); }
  var messages = [];
  var state = chatStreamStateInit("", "ses_parity");
  var labels = [];
  for (var i = 0; i < EVENTS.length; i += 1) {
    var ev = EVENTS[i];
    var observed = chatStreamStateObserve(state, ev);
    assert(observed.kind === "apply", "event seq " + ev.seq + " should apply, got " + observed.kind);
    state = observed.state;
    if (String(ev.event_type || "").indexOf("session.inbox.") !== 0) {
      chatStreamMergePart(messages, ev, state);
    }
    labels.push(chatStreamStepLabel(ev));
  }
  assert(messages.length === 1, "all v2 parts land on one assistant message, got " + messages.length);
  var msg = messages[0];
  assert(msg.id === "msg_a_final", "message id should be assistantMessageID, got " + msg.id);
  function part(id) {
    for (var i = 0; i < msg.content.length; i += 1) {
      if (String(msg.content[i].id) === id) return msg.content[i];
    }
    return null;
  }
  var reasoning = part("reasoning-0");
  assert(reasoning && reasoning.type === "reasoning", "reasoning part exists");
  assert(reasoning.text === "think more", "reasoning text accumulates/ends at think more, got " + reasoning.text);
  var text = part("text-0");
  assert(text && text.type === "text", "text part exists");
  assert(text.text === "Hello", "text deltas + ended settle at Hello, got " + text.text);
  var tool = part("tool_v2");
  assert(tool && tool.name === "bash", "bash tool part exists");
  assert(tool.state.status === "completed", "tool completed status, got " + tool.state.status);
  assert(tool.state.output === "ok", "tool output preserved, got " + tool.state.output);
  assert(tool.state.input && tool.state.input.command === "ls", "tool input preserved across snapshots");
  var failed = part("tool_fail");
  assert(failed && failed.name === "edit", "failed tool part exists");
  assert(failed.state.status === "error", "failed tool status");
  assert(failed.state.error && failed.state.error.message === "permission denied", "failed tool error kept");
  for (var j = 0; j < ["Thinking…", "Responding…", "Running bash…", "bash finished", "edit failed", "Waiting for permission"].length; j += 1) {
    var expected = ["Thinking…", "Responding…", "Running bash…", "bash finished", "edit failed", "Waiting for permission"][j];
    assert(labels.indexOf(expected) !== -1, "step labels should include " + expected + "; got " + JSON.stringify(labels));
  }
  assert(chatStreamEventRunning(EVENTS[EVENTS.length - 1]) === false, "final execution succeeded event is idle");
  var duplicated = false;
  for (var k = 0; k < EVENTS.length; k += 1) {
    if (EVENTS[k].event_type === "session.text.ended") duplicated = duplicated ? false : true;
  }
  assert(duplicated, "replay should contain the single surviving text.ended");
  if (typeof print === "function") print("PARITY_REDUCER_OK");
  else console.log("PARITY_REDUCER_OK");
})();
"##;
