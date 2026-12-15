//! RED-phase tests: Jump-into-session transcript must render the full
//! OpenCode part taxonomy, not only text/reasoning/tool/diff/file.
//!
//! Real upstream shapes covered here (verified against the OpenCode
//! v1 `SessionV1.Part` union in `packages/schema/src/v1/session.ts`,
//! the v2 `Session.Message.*` schemas in the OpenAPI document, and
//! the task/todo tools in `packages/opencode/src/tool/{task,todo}.ts`):
//!
//! - `step-start` part: `{id, sessionID, messageID, snapshot?}` plus
//!   optional model/agent/time fields on tolerant producers.
//! - `step-finish` part: `{..., reason, snapshot?, cost, tokens:
//!   {input, output, reasoning, cache:{read, write}, total?}}`.
//! - v2 assistant message level: `{finish, cost, tokens, snapshot:
//!   {start, end, files}, retry: {attempt, at, error}}` with
//!   `time.created/completed` supplying the step duration.
//! - `subtask` part: `{prompt, description, agent, model?{providerID,
//!   modelID}, command?}`; the *child* session link surfaces as
//!   `state.metadata.sessionId` on the `task` tool part that spawned
//!   it (task.ts stores `sessionId: session.id` in tool metadata),
//!   and on tolerant producers as `metadata.sessionId` / explicit
//!   child-session fields on the subtask part itself. The part's own
//!   `sessionID` is the *owning* (parent) session, never the child.
//! - `todo` part / `todowrite` tool: todos are
//!   `{content, status: pending|in_progress|completed|cancelled,
//!   priority}` (SessionTodo.Info), carried in `input.todos`.
//! - `compaction` part: `{auto, overflow?, tail_start_id?}` (v1) and
//!   the v2 message `{type:"compaction", status, reason, summary?,
//!   model?, cost?, tokens?, error?}`.
//! - `snapshot` part `{snapshot}`, `patch` part `{hash, files}`,
//!   `retry` part `{attempt, error:{name, data:{message,
//!   statusCode, isRetryable}}, time:{created}}`, and `agent` part
//!   `{name, source?}` (v1 parts).
//! - v2 switch markers: `{type:"agent-switched", agent, previous}`
//!   and `{type:"model-switched", model, previous}` messages.
//!
//! Behavioural tests execute the real `static/app.js` renderers in
//! node/gjs with a minimal DOM stub (same runner fallback pattern as
//! `tests/js_syntax.rs`; skipped only when neither runner exists)
//! and assert on the HTML `sessionMessageElement` produces for each
//! real shape. Backend tests drive a fake OpenCode upstream through
//! the board's HTTP surface (`tests/real_api_shapes.rs` style),
//! including the new child-session messages proxy used for
//! subtask navigation.

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "admin@example.com";
const NAME: &str = "Admin User";
const PASSWORD: &str = "correct-horse-battery";
// base64("opencode:testpw") == "b3BlbmNvZGU6dGVzdHB3"
const EXPECTED_AUTH: &str = "Basic b3BlbmNvZGU6dGVzdHB3";

// ---------------------------------------------------------------------------
// JS harness: render real shapes through the shipped app.js renderers
// ---------------------------------------------------------------------------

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

const HARNESS_DRIVER: &str = r##"
function __show(label, html) {
  console.log("===SECTION:" + label + "===");
  console.log(html == null ? "" : String(html));
  console.log("===END:" + label + "===");
}
function __try(label, fn) {
  try { __show(label, fn()); } catch (e) { __show(label, "__ERROR__ " + (e && e.message)); }
}

__try("STEP_START", () => sessionStepStartHtml(
  { type: "step-start", id: "prt_1", sessionID: "ses_parent", messageID: "msg_1",
    snapshot: "snap_start_0001", time: { start: 1700000000000 } },
  { agent: "build", modelRef: "p1/m1", sessionId: "ses_parent" }
));

__try("STEP_FINISH", () => sessionStepFinishHtml(
  { type: "step-finish", id: "prt_2", sessionID: "ses_parent", messageID: "msg_1",
    reason: "tool-calls", snapshot: "snap_end_0002", cost: 0.0123,
    tokens: { input: 1200, output: 300, reasoning: 50, cache: { read: 10, write: 5 } },
    time: { start: 1700000000000, end: 1700000002500 } },
  { agent: "build", modelRef: "p1/m1", sessionId: "ses_parent" }
));

__try("TOKENS", () => sessionTokenUsageLabel(
  { input: 1200, output: 300, reasoning: 50, cache: { read: 10, write: 5 } }
));

__try("SUBTASK", () => sessionSubtaskHtml(
  { type: "subtask", id: "prt_3", sessionID: "ses_parent", messageID: "msg_1",
    prompt: "Inspect the parser thoroughly", description: "Inspect parser",
    agent: "explore", model: { providerID: "opencode", modelID: "gpt-5-mini" },
    command: "/inspect" },
  "ses_parent"
));

__try("SUBTASK_LINKED", () => sessionMessageHtml({
  id: "msg_a_sub", type: "assistant", agent: "build", sessionID: "ses_parent",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "subtask", id: "prt_3b", sessionID: "ses_parent", messageID: "msg_a_sub",
      prompt: "Linked subtask prompt", description: "Linked subtask",
      agent: "explore", metadata: { sessionId: "ses_child_sub" } },
  ],
}, null));

__try("TASK_TOOL", () => sessionMessageHtml({
  id: "msg_a_task", type: "assistant", agent: "build", sessionID: "ses_parent",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "tool", id: "prt_10", tool: "task", name: "task", callID: "call2",
      sessionID: "ses_parent", messageID: "msg_a_task",
      state: { status: "completed",
        input: { description: "Inspect thing", prompt: "look around", subagent_type: "explore" },
        output: "child findings", title: "Inspect thing",
        metadata: { sessionId: "ses_child_task" }, time: { start: 1, end: 2 } } },
  ],
}, null));

__try("TODO_PART", () => sessionMessageHtml({
  id: "msg_a_todo1", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "todo", id: "prt_t1", sessionID: "ses_parent", messageID: "msg_a_todo1",
      todos: [
        { content: "Write the RED test", status: "completed", priority: "high" },
        { content: "Implement renderer", status: "in_progress", priority: "high" },
        { content: "Ship it", status: "pending", priority: "low" },
      ] },
  ],
}, null));

__try("TODO_TOOL", () => sessionMessageHtml({
  id: "msg_a_todo2", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "tool", id: "prt_t2", tool: "todowrite", name: "todowrite", callID: "call_t",
      state: { status: "completed",
        input: { todos: [
          { content: "Write tests first", status: "in_progress", priority: "high" },
          { content: "Ship it", status: "pending", priority: "medium" },
        ] },
        output: "ok", title: "todowrite", metadata: {}, time: { start: 1, end: 2 } } },
  ],
}, null));

__try("COMPACTION_PART", () => sessionCompactionHtml(
  { type: "compaction", id: "prt_5", sessionID: "ses_parent", messageID: "msg_1",
    auto: true, overflow: true }
));

__try("COMPACTION_MSG", () => sessionMessageHtml({
  id: "msg_c1", type: "compaction", status: "completed", reason: "auto",
  summary: "Compacted <history> summary",
  model: { id: "m1", providerID: "p1" },
  cost: 0.02, tokens: { input: 900, output: 100, reasoning: 0, cache: { read: 0, write: 0 } },
  time: { created: 1700000000000 },
}, null));

__try("SNAPSHOT_PATCH", () => sessionMessageHtml({
  id: "msg_a_sp", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "snapshot", id: "prt_6", sessionID: "ses_parent", messageID: "msg_a_sp",
      snapshot: "snap_abc123" },
    { type: "patch", id: "prt_7", sessionID: "ses_parent", messageID: "msg_a_sp",
      hash: "deadbeefcafe", files: ["src/a.js", "src/b.js"] },
  ],
}, null));

__try("RETRY_PART", () => sessionRetryHtml(
  { type: "retry", id: "prt_4", sessionID: "ses_parent", messageID: "msg_1",
    attempt: 2,
    error: { name: "APIError", data: { message: "rate limited", statusCode: 429,
      isRetryable: true, responseBody: "slow down" } },
    time: { created: 1700000001000 } }
));

__try("AGENT_PART", () => sessionMessageHtml({
  id: "msg_a_agent", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "agent", id: "prt_8", sessionID: "ses_parent", messageID: "msg_a_agent",
      name: "explore" },
  ],
}, null));

__try("AGENT_SWITCHED", () => sessionMessageHtml({
  id: "msg_sw1", type: "agent-switched", agent: "plan", previous: "build",
  time: { created: 1700000000000 },
}, null));

__try("MODEL_SWITCHED", () => sessionMessageHtml({
  id: "msg_sw2", type: "model-switched",
  model: { id: "gpt-5", providerID: "openai", variant: "high" },
  previous: { id: "m1", providerID: "p1" },
  time: { created: 1700000000000 },
}, null));

__try("V2_MSG", () => sessionMessageHtml({
  id: "msg_v2", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1", variant: "high" },
  time: { created: 1700000000000, completed: 1700000004500 },
  finish: "stop", cost: 0.5,
  tokens: { input: 2000, output: 400, reasoning: 0, cache: { read: 100, write: 0 } },
  snapshot: { start: "snap_s", end: "snap_e", files: ["src/v2.js"] },
  retry: { attempt: 3, at: 1700000009000,
    error: { type: "rate_limit", message: "too many requests", status: 429, retryAfterMs: 2000 } },
  content: [{ type: "text", text: "v2 done" }],
}, null));

__try("UNKNOWN", () => sessionMessageHtml({
  id: "msg_a_unk", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "mystery-future-part", id: "prt_11",
      description: "future thing happened", weird: { nested: 12345 } },
  ],
}, null));

__try("UNKNOWN_WITH_TEXT", () => sessionMessageHtml({
  id: "msg_a_unk_text", type: "assistant", agent: "build",
  model: { id: "m1", providerID: "p1" }, time: { created: 1700000000000 },
  content: [
    { type: "mystery-text-part", id: "prt_12",
      text: "future text payload", description: "future text thing" },
  ],
}, null));

__try("MSG_V1_ALL", () => sessionMessageHtml({
  id: "msg_a_all", type: "assistant", agent: "build", sessionID: "ses_parent",
  model: { id: "m1", providerID: "p1" },
  time: { created: 1700000000000, completed: 1700000003000 },
  content: [
    { type: "step-start", id: "prt_s1", sessionID: "ses_parent", messageID: "msg_a_all",
      snapshot: "snap_start_0001", time: { start: 1700000000000 } },
    { type: "text", text: "hello world" },
    { type: "step-finish", id: "prt_s2", sessionID: "ses_parent", messageID: "msg_a_all",
      reason: "tool-calls", cost: 0.0123,
      tokens: { input: 1200, output: 300, reasoning: 50, cache: { read: 10, write: 5 } } },
    { type: "retry", id: "prt_r1", sessionID: "ses_parent", messageID: "msg_a_all",
      attempt: 2, error: { name: "APIError", data: { message: "rate limited", statusCode: 429 } } },
    { type: "compaction", id: "prt_c1", sessionID: "ses_parent", messageID: "msg_a_all", auto: true },
    { type: "snapshot", id: "prt_sn1", sessionID: "ses_parent", messageID: "msg_a_all",
      snapshot: "snap_abc123" },
    { type: "patch", id: "prt_p1", sessionID: "ses_parent", messageID: "msg_a_all",
      hash: "deadbeefcafe", files: ["src/a.js", "src/b.js"] },
    { type: "agent", id: "prt_ag1", sessionID: "ses_parent", messageID: "msg_a_all",
      name: "explore" },
    { type: "mystery-future-part", id: "prt_u1",
      description: "future thing happened", weird: { nested: 12345 } },
  ],
}, null));
"##;

fn run_harness_once() -> Option<String> {
    let app_js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    // Load the shipped script with the boot/wiring calls removed: the
    // harness supplies its own DOM stubs and drives the renderers
    // directly. The remaining top-level code is pure declarations.
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-part-harness-{}.js",
        Uuid::new_v4()
    ));
    std::fs::write(&path, &script).expect("harness script should be writable");

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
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
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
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
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!(
                    "skipping JS part-render harness: neither `node` nor `gjs` found in PATH"
                );
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the part-render harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the part-render harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

/// The rendered HTML for one harness section, or None when no JS
/// runner is available (the test then skips, like `js_syntax`).
fn harness_section(label: &str) -> Option<String> {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once).as_deref()?;
    let start_marker = format!("===SECTION:{label}===");
    let start = output.find(&start_marker).unwrap_or_else(|| {
        panic!("harness output should contain section {label}, got:\n{output}")
    });
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    Some(rest[..end].trim().to_owned())
}

fn assert_segment_contains(segment: &str, label: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !segment.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{label} render should contain {needles:?}; missing: {missing:?}; segment: {segment}"
    );
}

fn assert_segment_lacks(segment: &str, label: &str, needles: &[&str]) {
    let present: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| segment.contains(needle))
        .collect();
    assert!(
        present.is_empty(),
        "{label} render must NOT contain {needles:?}; present: {present:?}; segment: {segment}"
    );
}

// ---------------------------------------------------------------------------
// Behavioural tests: one per new part type (real shapes above)
// ---------------------------------------------------------------------------

#[test]
fn step_start_renders_compactly_without_raw_json() {
    let Some(segment) = harness_section("STEP_START") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "step-start",
        &["sv-step-start", "Step start", "build", "p1/m1"],
    );
    assert_segment_lacks(&segment, "step-start", &["&quot;", "__ERROR__"]);
}

#[test]
fn step_finish_renders_reason_tokens_cost_duration() {
    let Some(segment) = harness_section("STEP_FINISH") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "step-finish",
        &[
            "sv-step-finish",
            "Step finish",
            "tool-calls",
            "1,200",
            "300",
            "$0.0123",
            "2.5s",
            "build",
        ],
    );
    assert_segment_lacks(&segment, "step-finish", &["&quot;", "__ERROR__"]);

    let Some(tokens) = harness_section("TOKENS") else {
        return;
    };
    assert_segment_contains(&tokens, "token usage", &["1,200", "300"]);
}

#[test]
fn subtask_part_renders_delegation() {
    let Some(segment) = harness_section("SUBTASK") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "subtask part",
        &[
            "sv-subtask",
            "Subtask",
            "Inspect parser",
            "Inspect the parser thoroughly",
            "explore",
        ],
    );
    assert_segment_lacks(&segment, "subtask part", &["&quot;", "__ERROR__"]);
}

#[test]
fn subtask_and_task_tool_link_to_child_session() {
    let Some(linked) = harness_section("SUBTASK_LINKED") else {
        return;
    };
    assert_segment_contains(
        &linked,
        "linked subtask part",
        &[
            "sv-subtask",
            "ses_child_sub",
            "data-child-session-id=\"ses_child_sub\"",
            "Jump into session",
        ],
    );
    // The part's own sessionID is the owning parent session: it must
    // never be presented as the child to navigate into.
    assert_segment_lacks(
        &linked,
        "linked subtask part",
        &["data-child-session-id=\"ses_parent\""],
    );

    let Some(task) = harness_section("TASK_TOOL") else {
        return;
    };
    assert_segment_contains(
        &task,
        "task tool part",
        &[
            "data-child-session-id=\"ses_child_task\"",
            "Jump into session",
        ],
    );
}

#[test]
fn todo_part_and_todowrite_tool_render_legibly() {
    let Some(part) = harness_section("TODO_PART") else {
        return;
    };
    assert_segment_contains(
        &part,
        "todo part",
        &[
            "sv-todos",
            "Write the RED test",
            "completed",
            "Implement renderer",
            "in_progress",
            "Ship it",
            "pending",
        ],
    );
    assert_segment_lacks(&part, "todo part", &["&quot;todos&quot;", "__ERROR__"]);

    let Some(tool) = harness_section("TODO_TOOL") else {
        return;
    };
    assert_segment_contains(
        &tool,
        "todowrite tool",
        &["sv-todos", "Write tests first", "in_progress", "Ship it"],
    );
    // The todo JSON must not be dumped as raw tool input.
    assert_segment_lacks(&tool, "todowrite tool", &["&quot;todos&quot;"]);
}

#[test]
fn compaction_part_and_message_render_legibly() {
    let Some(part) = harness_section("COMPACTION_PART") else {
        return;
    };
    assert_segment_contains(
        &part,
        "compaction part",
        &["sv-compaction", "Compaction", "auto"],
    );
    assert_segment_lacks(&part, "compaction part", &["&quot;", "__ERROR__"]);

    let Some(msg) = harness_section("COMPACTION_MSG") else {
        return;
    };
    assert_segment_contains(
        &msg,
        "compaction message",
        &[
            "sv-compaction",
            "Compacted",
            "&lt;history&gt;",
            "900",
            "$0.02",
        ],
    );
    assert_segment_lacks(&msg, "compaction message", &["<history>", "&quot;summary&quot;"]);
}

#[test]
fn snapshot_and_patch_parts_render_legibly() {
    let Some(segment) = harness_section("SNAPSHOT_PATCH") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "snapshot/patch parts",
        &[
            "sv-snapshot",
            "snap_abc123",
            "sv-patch",
            "deadbeefcafe",
            "src/a.js",
            "src/b.js",
        ],
    );
    assert_segment_lacks(
        &segment,
        "snapshot/patch parts",
        &["&quot;snapshot&quot;", "&quot;hash&quot;"],
    );
}

#[test]
fn retry_part_renders_attempt_and_error() {
    let Some(segment) = harness_section("RETRY_PART") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "retry part",
        &["sv-retry", "Retry", "2", "rate limited", "429"],
    );
    assert_segment_lacks(&segment, "retry part", &["&quot;", "__ERROR__"]);
}

#[test]
fn agent_part_and_agent_switched_message_render() {
    let Some(part) = harness_section("AGENT_PART") else {
        return;
    };
    assert_segment_contains(&part, "agent part", &["sv-agent-switch", "explore"]);

    let Some(switched) = harness_section("AGENT_SWITCHED") else {
        return;
    };
    assert_segment_contains(
        &switched,
        "agent-switched message",
        &["sv-agent-switch", "plan", "build"],
    );

    let Some(model) = harness_section("MODEL_SWITCHED") else {
        return;
    };
    assert_segment_contains(
        &model,
        "model-switched message",
        &["sv-model-switch", "gpt-5", "openai"],
    );
}

#[test]
fn v2_assistant_message_level_step_summary_renders() {
    let Some(segment) = harness_section("V2_MSG") else {
        return;
    };
    // finish/tokens/cost at message level become a compact step
    // summary; snapshot and retry fields render legibly too.
    assert_segment_contains(
        &segment,
        "v2 assistant message",
        &[
            "sv-step-finish",
            "stop",
            "2,000",
            "$0.5",
            "4.5s",
            "sv-snapshot",
            "src/v2.js",
            "sv-retry",
            "too many requests",
        ],
    );
    assert_segment_lacks(
        &segment,
        "v2 assistant message",
        &["&quot;tokens&quot;", "&quot;finish&quot;"],
    );
}

#[test]
fn unknown_part_degrades_to_labelled_collapsed_block_without_raw_dump() {
    let Some(segment) = harness_section("UNKNOWN") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "unknown part",
        &["sv-unknown", "mystery-future-part", "future thing happened"],
    );
    // Never a raw JSON dump by default: no escaped JSON keys, no
    // nested object contents, and the block starts collapsed.
    assert_segment_lacks(
        &segment,
        "unknown part",
        &["&quot;", "12345", "weird", "sv-unknown\" open"],
    );
}

#[test]
fn unknown_part_with_text_degrades_to_labelled_collapsed_block() {
    let Some(segment) = harness_section("UNKNOWN_WITH_TEXT") else {
        return;
    };
    // An unknown/future part that happens to carry `text` is still
    // unknown: it must be labelled and collapsed, not silently
    // promoted to an unlabelled assistant text block.
    assert_segment_contains(
        &segment,
        "unknown part with text",
        &["sv-unknown", "mystery-text-part", "future text payload"],
    );
    assert_segment_lacks(
        &segment,
        "unknown part with text",
        &["sv-text", "&quot;", "sv-unknown\" open"],
    );
}

#[test]
fn mixed_v1_message_renders_every_part_without_raw_dumps() {
    let Some(segment) = harness_section("MSG_V1_ALL") else {
        return;
    };
    assert_segment_contains(
        &segment,
        "mixed v1 message",
        &[
            "sv-step-start",
            "sv-step-finish",
            "tool-calls",
            "sv-retry",
            "sv-compaction",
            "sv-snapshot",
            "sv-patch",
            "sv-agent-switch",
            "sv-unknown",
            "hello world",
        ],
    );
    assert_segment_lacks(
        &segment,
        "mixed v1 message",
        &[
            "&quot;step-finish&quot;",
            "&quot;tokens&quot;",
            "&quot;weird&quot;",
            "12345",
        ],
    );
}

// ---------------------------------------------------------------------------
// Static contracts: handlers, navigation hooks, CSS, preserved patching
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-part-types-{}.sqlite",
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
    assert_eq!(response.status(), StatusCode::OK, "GET {uri} should be 200");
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
        "{uri} should contain {needles:?}; missing: {missing:?} (body is {} chars)",
        body.chars().count()
    );
}

#[tokio::test]
async fn app_js_has_part_type_handlers() {
    let app = test_app().await;
    let body = get_text(app, "/app.js").await;
    assert_contains_all(
        &body,
        "GET /app.js",
        &[
            "function sessionStepStartHtml",
            "function sessionStepFinishHtml",
            "function sessionTokenUsageLabel",
            "function sessionCostLabel",
            "function sessionDurationLabel",
            "function sessionSubtaskHtml",
            "function sessionSubtaskChildId",
            "function sessionChildSessionLinkHtml",
            "function sessionTodoHtml",
            "function sessionTodoListHtml",
            "function sessionCompactionHtml",
            "function sessionSnapshotHtml",
            "function sessionPatchHtml",
            "function sessionRetryHtml",
            "function sessionAgentSwitchHtml",
            "function sessionModelSwitchHtml",
            "function sessionUnknownPartHtml",
            "\"step-start\"",
            "\"step-finish\"",
            "\"subtask\"",
            "\"compaction\"",
            "\"snapshot\"",
            "\"patch\"",
            "\"retry\"",
        ],
    );
}

#[tokio::test]
async fn child_session_navigation_hooks_present() {
    let app = test_app().await;
    let js = get_text(app.clone(), "/app.js").await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "openChildSession",
            "backToParentSession",
            "data-child-session-id",
            "session-viewer-back-btn",
            "session-viewer-nav",
            "viewedSessionId",
            "/sessions/",
        ],
    );
    let index = get_text(app, "/").await;
    assert_contains_all(
        &index,
        "GET / (index.html)",
        &[
            "id=\"session-viewer-nav\"",
            "id=\"session-viewer-back-btn\"",
            "id=\"session-viewer-nav-title\"",
        ],
    );
}

#[tokio::test]
async fn part_type_css_present() {
    let app = test_app().await;
    let css = get_text(app, "/style.css").await;
    assert_contains_all(
        &css,
        "GET /style.css",
        &[
            ".sv-step-start",
            ".sv-step-finish",
            ".sv-subtask",
            ".sv-child-session-link",
            ".sv-todos",
            ".sv-todo",
            ".sv-compaction",
            ".sv-retry",
            ".sv-snapshot",
            ".sv-patch",
            ".sv-agent-switch",
            ".sv-session-nav",
            ".sv-unknown-body",
        ],
    );
}

#[tokio::test]
async fn capture_restore_and_incremental_patching_preserved() {
    // Parity 3/6 guarantees must stay intact while the new parts
    // render: capture/restore of open <details>, incremental
    // patching, and the shared transcript renderer.
    let app = test_app().await;
    let js = get_text(app, "/app.js").await;
    assert_contains_all(
        &js,
        "GET /app.js",
        &[
            "function captureOpenDetails",
            "function restoreOpenDetails",
            "patchChatMessageList",
            "function renderSessionTranscript",
            "function sessionMessageElement",
        ],
    );
}

// ---------------------------------------------------------------------------
// Backend: child-session messages proxy (fake OpenCode, real shapes)
// ---------------------------------------------------------------------------

fn temp_project_root() -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opencode-board-session-part-types-root-{}",
        Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).expect("project root should be creatable");
    std::fs::canonicalize(&root).expect("project root should canonicalize")
}

fn project_dir(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).expect("project dir should be creatable");
    std::fs::canonicalize(&dir).expect("project dir should canonicalize")
}

struct FakeState {
    calls: Vec<String>,
}

fn require_auth(headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let got = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if got == EXPECTED_AUTH {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        ))
    }
}

async fn fake_session_messages(
    State(state): State<Arc<Mutex<FakeState>>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    {
        let mut st = state.lock().expect("fake state lock");
        st.calls.push(format!("GET /api/session/{id}/message"));
    }
    match id.as_str() {
        "ses_child1" => Ok(Json(json!({
            "data": [{
                "id": "msg_child_a1",
                "type": "assistant",
                "agent": "explore",
                "model": { "id": "gpt-5-mini", "providerID": "opencode" },
                "time": { "created": 1_700_000_001_000_i64, "completed": 1_700_000_002_000_i64 },
                "content": [
                    { "type": "text", "text": "child findings" },
                    { "type": "step-finish", "id": "prt_child_sf",
                      "sessionID": "ses_child1", "messageID": "msg_child_a1",
                      "reason": "stop", "cost": 0.0042,
                      "tokens": { "input": 640, "output": 120, "reasoning": 0,
                        "cache": { "read": 0, "write": 0 } } },
                ],
            }],
            "cursor": { "previous": null, "next": null },
        }))),
        "ses_parent" => Ok(Json(json!({
            "data": [{
                "id": "msg_parent_a1",
                "type": "assistant",
                "agent": "build",
                "model": { "id": "m1", "providerID": "p1" },
                "time": { "created": 1_700_000_000_000_i64 },
                "content": [{ "type": "text", "text": "parent text" }],
            }],
            "cursor": { "previous": null, "next": null },
        }))),
        _ => Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "session not found" })),
        )),
    }
}

async fn fake_ping(
    State(state): State<Arc<Mutex<FakeState>>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    require_auth(&headers)?;
    let _ = state;
    Ok(Json(json!({ "version": "2.4.5" })))
}

async fn spawn_fake_opencode() -> (String, Arc<Mutex<FakeState>>) {
    let state = Arc::new(Mutex::new(FakeState { calls: Vec::new() }));
    let app = Router::new()
        .route("/api/session/{id}/message", get(fake_session_messages))
        .route("/api/info", get(fake_ping))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fake opencode should bind");
    let addr = listener
        .local_addr()
        .expect("fake opencode should have a local addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app
        .oneshot(request)
        .await
        .expect("service should respond");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body should be readable")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn session_cookie_pair(headers: &HeaderMap) -> String {
    let raw = headers
        .get(header::SET_COOKIE)
        .expect("response should have a Set-Cookie header")
        .to_str()
        .expect("Set-Cookie should be valid UTF-8");
    raw.split(';')
        .map(str::trim)
        .find(|part| part.starts_with("session="))
        .expect("Set-Cookie should contain a session= cookie")
        .to_owned()
}

async fn request_json(
    app: Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    payload: Option<&Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if payload.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let body = match payload {
        Some(payload) => {
            Body::from(serde_json::to_string(payload).expect("payload should serialize"))
        }
        None => Body::empty(),
    };
    let _body_probe = Bytes::new();
    let request = builder.body(body).expect("request should build");
    let (status, headers, bytes) = send(app, request).await;
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn post_json(
    app: Router,
    uri: &str,
    payload: &Value,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "POST", uri, cookie, Some(payload)).await
}

async fn get_json(
    app: Router,
    uri: &str,
    cookie: Option<&str>,
) -> (StatusCode, HeaderMap, Value) {
    request_json(app, "GET", uri, cookie, None).await
}

struct Setup {
    app: Router,
    cookie: String,
    card_id: String,
    fake: Arc<Mutex<FakeState>>,
}

async fn setup() -> Setup {
    let root = temp_project_root();
    let dir = project_dir(&root, "alpha");
    let (fake_url, fake) = spawn_fake_opencode().await;

    let mut config = Config::for_test(&temp_database_url());
    config.opencode_url = fake_url;
    config.opencode_password = Some("testpw".to_owned());
    config.project_roots = vec![root.clone()];
    let app = build_app(config).await.expect("build_app should succeed");

    let (status, headers, body) = post_json(
        app.clone(),
        "/api/auth/bootstrap",
        &json!({ "email": EMAIL, "name": NAME, "password": PASSWORD }),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "bootstrap should succeed, got: {body}"
    );
    let cookie = session_cookie_pair(&headers);

    let (status, _h, project) = post_json(
        app.clone(),
        "/api/projects",
        &json!({ "name": "Alpha", "directory": dir.display().to_string() }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create project should succeed, got: {project}"
    );
    let project_id = project["id"]
        .as_str()
        .unwrap_or_else(|| panic!("project should have a string id, got: {project}"))
        .to_owned();

    let (status, _h, card) = post_json(
        app.clone(),
        "/api/cards",
        &json!({
            "project_id": project_id,
            "title": "Parent card",
            "description": "Has a child session",
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create card should succeed, got: {card}"
    );
    let card_id = card["id"]
        .as_str()
        .unwrap_or_else(|| panic!("card should have a string id, got: {card}"))
        .to_owned();

    Setup {
        app,
        cookie,
        card_id,
        fake,
    }
}

fn fake_calls(fake: &Arc<Mutex<FakeState>>) -> Vec<String> {
    fake.lock().expect("fake state lock").calls.clone()
}

#[tokio::test]
async fn child_session_messages_proxy_real_shapes() {
    let s = setup().await;
    let uri = format!(
        "/api/cards/{}/sessions/ses_child1/messages",
        s.card_id
    );
    let (status, _h, body) = get_json(s.app.clone(), &uri, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "child session messages should proxy successfully, got status {status} body: {body}"
    );
    // Passthrough unchanged: the step-finish part keeps its real
    // reason/cost/tokens for the frontend renderer.
    assert_eq!(
        body["data"][0]["content"][1]["type"],
        json!("step-finish"),
        "child transcript should carry the step-finish part, body: {body}"
    );
    assert_eq!(
        body["data"][0]["content"][1]["tokens"]["input"],
        json!(640),
        "child step-finish tokens should pass through, body: {body}"
    );
    assert_eq!(
        body["data"][0]["content"][1]["cost"],
        json!(0.0042),
        "child step-finish cost should pass through, body: {body}"
    );
    assert!(
        fake_calls(&s.fake)
            .iter()
            .any(|c| c == "GET /api/session/ses_child1/message"),
        "board should proxy to the child session's upstream messages, calls: {:?}",
        fake_calls(&s.fake)
    );
}

#[tokio::test]
async fn child_session_messages_auth_and_validation() {
    let s = setup().await;
    let uri = format!("/api/cards/{}/sessions/ses_child1/messages", s.card_id);

    // Unauthenticated: no session cookie -> 401 (never an open proxy).
    let (status, _h, _body) = get_json(s.app.clone(), &uri, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "child session messages without auth should be 401"
    );

    // Unknown card -> 404.
    let missing_uri = "/api/cards/00000000-0000-0000-0000-000000000000/sessions/ses_child1/messages";
    let (status, _h, _body) = get_json(s.app.clone(), missing_uri, Some(&s.cookie)).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "child session messages for an unknown card should be 404"
    );

    // Invalid session ids are rejected before any upstream call
    // (no path traversal / arbitrary upstream paths via the board).
    for bad in ["..", "bad%20id", "a%2Fb"] {
        let bad_uri = format!("/api/cards/{}/sessions/{bad}/messages", s.card_id);
        let (status, _h, _body) = get_json(s.app.clone(), &bad_uri, Some(&s.cookie)).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "invalid child session id {bad:?} should be 400, got {status}"
        );
    }
    assert!(
        fake_calls(&s.fake).is_empty(),
        "invalid child session requests must not reach upstream, calls: {:?}",
        fake_calls(&s.fake)
    );
}
