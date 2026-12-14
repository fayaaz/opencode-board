//! RED-phase regression for the transcript reload race:
//! a `session_event` that arrives while `loadCoordinatorChat()` is awaiting
//! `/coordinator-chat/transcript` must not be erased by the stale snapshot,
//! and the reducer must not mark that event as covered when the snapshot
//! did not actually reflect it.
//!
//! The harness loads the real `static/app.js` in a stubbed DOM/fetch
//! environment (node/gjs, same pattern as `tests/session_part_types.rs`)
//! and drives the real `loadCoordinatorChat` + `handleSessionStreamEvent`
//! functions against a controllable delayed transcript fetch.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use uuid::Uuid;

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
function makeEl(id) {
  const el = {
    id: id || "",
    dataset: {},
    children: [],
    className: "",
    _html: "",
    hidden: false,
    value: "",
    textContent: "",
    style: {},
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    classList: {
      _s: new Set(),
      add: function (...a) { a.forEach((x) => this._s.add(x)); },
      remove: function (...a) { a.forEach((x) => this._s.delete(x)); },
      toggle: function (x) { if (this._s.has(x)) this._s.delete(x); else this._s.add(x); },
      contains: function (x) { return this._s.has(x); },
    },
  };
  Object.defineProperty(el, "innerHTML", {
    get() { return this._html; },
    set(v) {
      this._html = String(v);
      // A real DOM clears children on innerHTML assignment; the harness
      // only needs the empty/reset case used by loadCoordinatorChat.
      if (this._html === "") this.children = [];
    },
  });
  el.appendChild = function (c) { this.children.push(c); return c; };
  el.prepend = function (c) { this.children.unshift(c); return c; };
  el.removeChild = function (c) { this.children = this.children.filter((x) => x !== c); return c; };
  el.querySelectorAll = function () { return []; };
  el.querySelector = function () { return null; };
  el.addEventListener = function () {};
  el.setAttribute = function () {};
  el.getAttribute = function () { return null; };
  el.hasAttribute = function () { return false; };
  el.focus = function () {};
  el.blur = function () {};
  el.click = function () {};
  el.remove = function () {};
  el.scrollIntoView = function () {};
  return el;
}
const __elements = new Map();
function __getEl(id) {
  if (!__elements.has(id)) __elements.set(id, makeEl(id));
  return __elements.get(id);
}
globalThis.document = {
  getElementById: (id) => __getEl(id),
  createElement: (tag) => makeEl(tag),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: { classList: { add() {}, remove() {} }, appendChild() {} },
  activeElement: null,
};
globalThis.window = globalThis;
globalThis.WebSocket = function () { this.readyState = 0; this.close = () => {}; };
globalThis.fetch = async () => { throw new Error("unexpected real fetch in harness"); };
globalThis.setTimeout = (fn) => { /* do not auto-run timers in harness */ return 1; };
globalThis.clearTimeout = () => {};
globalThis.requestAnimationFrame = (fn) => { if (typeof fn === "function") fn(); return 1; };
globalThis.cancelAnimationFrame = () => {};
globalThis.marked = undefined;
"##;

const HARNESS_DRIVER: &str = r##"
function __show(label, value) {
  const out = typeof value === "string" ? value : JSON.stringify(value);
  const text = "===SECTION:" + label + "===\n" + out + "\n===END:" + label + "===";
  if (typeof print === "function") print(text);
  else console.log(text);
}
function __try(label, fn) {
  try {
    const v = fn();
    if (v && typeof v.then === "function") {
      return v.then((r) => __show(label, r)).catch((e) => __show(label, "__ERROR__ " + ((e && e.message) || String(e))));
    }
    __show(label, v);
  } catch (e) {
    __show(label, "__ERROR__ " + ((e && e.message) || String(e)));
  }
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
}

// Minimal stubs for functions loadCoordinatorChat / handleSessionStreamEvent touch.
globalThis.$ = (id) => document.getElementById(id);
globalThis.setMessage = () => {};
globalThis.populateCoordinatorChatSessionSelect = () => {};
globalThis.appendCoordinatorActionChips = () => {};
globalThis.renderCoordinatorChatMessage = (message) => {
  const el = document.createElement("div");
  el.dataset = { chatKey: "stub", chatSig: "stub" };
  el.textContent = (message && (message.body || message.text)) || "";
  return el;
};
globalThis.setCoordinatorChatInterruptVisible = () => {};
globalThis.setCoordinatorChatStatus = () => {};
globalThis.coordinatorChatIsCurrent = (pid, generation) => {
  if (generation !== undefined && generation !== coordinatorChatGeneration) return false;
  return String(currentProjectId || "") === String(pid || "") && !isAllProjectsView;
};
globalThis.asArray = (data, keys) => {
  if (Array.isArray(data)) return data;
  for (const k of keys || []) {
    if (data && Array.isArray(data[k])) return data[k];
  }
  return [];
};
fetchJson = async () => { throw new Error("fetchJson not stubbed for this call"); };
globalThis.fetchJson = fetchJson;
globalThis.chatSigOf = (v) => {
  try { return JSON.stringify(v); } catch (e) { return String(v); }
};
chatSigOf = globalThis.chatSigOf;
renderChatAttachmentChips = () => {};
updateCoordinatorComposerState = () => {};
clearChatFind = () => {};
chatFindSnapshot = () => null;
restoreChatFind = () => {};
// Keep the real patchChatMessageList / renderSessionTranscript? They are DOM-heavy
// but we can override them to record renders without breaking the scenario.
let __renderCalls = [];
renderSessionTranscript = (messages, container, card) => {
  __renderCalls.push({
    messages: JSON.parse(JSON.stringify(Array.isArray(messages) ? messages : [])),
    sessionId: card && (card.session_id || card.sessionId || ""),
  });
};
globalThis.renderSessionTranscript = renderSessionTranscript;
patchChatMessageList = () => {};
globalThis.patchChatMessageList = patchChatMessageList;
loadPermissions = () => {};
loadQuestions = () => {};

async function runReloadRace() {
  // Reset coordinator chat state as if a session is already loaded.
  currentProjectId = "p1";
  isAllProjectsView = false;
  coordinatorChatGeneration = 0;
  coordinatorTranscriptMessages = [];
  coordinatorUpstreamSessionId = "ses1";
  coordinatorStreamState = chatStreamStateInit("e1");
  // We've already seen seq 4 from the current transcript.
  coordinatorStreamState = chatStreamStateResync(coordinatorStreamState, 4);
  __renderCalls = [];

  const transcriptDeferred = deferred();
  let transcriptFetchCount = 0;
  fetchJson = async (url) => {
    if (String(url).includes("/coordinator-chat/messages")) {
      return {
        session_id: "ses1",
        messages: [{ id: "stored-1", role: "user", body: "hi", created_at: "t1" }],
        sessions: [],
        active_coordinator_session_id: "c1",
        coordinator_session_id: "c1",
      };
    }
    if (String(url).includes("/coordinator-chat/transcript")) {
      transcriptFetchCount += 1;
      if (transcriptFetchCount === 1) return transcriptDeferred.promise;
      // A refetch (if the implementation chooses to discard+refetch) should
      // see the up-to-date snapshot containing the live event.
      return [
        { id: "m_old", role: "assistant", content: [{ id: "p_old", type: "text", text: "old" }] },
        { id: "m_live", role: "assistant", content: [{ id: "p_live", type: "text", text: "live" }] },
      ];
    }
    throw new Error("unexpected fetchJson url: " + url);
  };
  globalThis.fetchJson = fetchJson;

  const loadPromise = loadCoordinatorChat("p1");
  // Let loadCoordinatorChat run until it awaits the transcript fetch.
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();

  // Deliver a live session_event while the transcript fetch is pending.
  handleSessionStreamEvent({
    type: "session_event",
    epoch: "e1",
    seq: 5,
    session_id: "ses1",
    message_id: "m_live",
    part_id: "p_live",
    part_type: "text",
    part: { id: "p_live", type: "text", text: "live", messageID: "m_live" },
    delta: null,
    status: "responding",
  });

  // Resolve the transcript fetch with a STALE snapshot that does NOT include m_live.
  transcriptDeferred.resolve([
    { id: "m_old", role: "assistant", content: [{ id: "p_old", type: "text", text: "old" }] },
  ]);

  await loadPromise;
  // Allow any follow-up microtasks (e.g. a refetch) to settle.
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();
  await Promise.resolve();

  const messages = Array.isArray(coordinatorTranscriptMessages) ? coordinatorTranscriptMessages : [];
  const liveMsg = messages.find((m) => m && String(m.id) === "m_live");
  const livePart = liveMsg && Array.isArray(liveMsg.content)
    ? liveMsg.content.find((p) => p && String(p.id) === "p_live")
    : null;
  const hasLive = !!(livePart && livePart.text === "live");
  const lastSeq = coordinatorStreamState ? coordinatorStreamState.lastSeq : -1;
  const maxSeq = coordinatorStreamState ? coordinatorStreamState.maxSeq : -1;

  return {
    hasLive,
    lastSeq,
    maxSeq,
    transcriptFetchCount,
    messageIds: messages.map((m) => m && m.id),
    livePartText: livePart ? livePart.text : null,
  };
}

__try("RELOAD_RACE", async () => {
  const result = await runReloadRace();
  // Core race assertion: the live event must not be erased by the stale snapshot.
  if (!result.hasLive) {
    throw new Error(
      "stale transcript snapshot erased a live session_event that arrived during fetch: " +
      "expected message m_live/part p_live(text=live) to remain, got messageIds=" +
      JSON.stringify(result.messageIds) + " livePartText=" + JSON.stringify(result.livePartText)
    );
  }
  // The stale snapshot did not reflect seq 5, so lastSeq must not advance past 4.
  // (Advancing to 5 would mark the live event as covered and suppress future resync.)
  if (Number(result.lastSeq) >= 5) {
    throw new Error(
      "coordinatorStreamState.lastSeq was advanced to " + result.lastSeq +
      " even though the fetched snapshot did not reflect the live event (seq 5); " +
      "a stale snapshot must not mark unseen events as covered"
    );
  }
  return result;
});
"##;

fn run_harness_once() -> Option<String> {
    let app_js_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    // Load the shipped script with the boot/wiring calls removed: the
    // harness supplies its own DOM/fetch stubs and drives the functions
    // directly.
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf =
        std::env::temp_dir().join(format!("opencode-board-reload-race-{}.js", Uuid::new_v4()));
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
                    "skipping JS reload-race harness: neither `node` nor `gjs` found in PATH"
                );
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the reload-race harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the reload-race harness: {e}"),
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

#[test]
fn stale_transcript_reload_does_not_erase_live_session_event() {
    let Some(section) = harness_section("RELOAD_RACE") else {
        eprintln!(
            "skipping stale_transcript_reload_does_not_erase_live_session_event: no JS runtime"
        );
        return;
    };
    assert!(
        !section.contains("__ERROR__"),
        "reload-race harness reported a failure:\n{section}"
    );
    let value: serde_json::Value = serde_json::from_str(&section)
        .unwrap_or_else(|e| panic!("harness should emit JSON result ({e}):\n{section}"));
    assert_eq!(
        value.get("hasLive").and_then(|v| v.as_bool()),
        Some(true),
        "live session_event part must survive a stale transcript reload: {section}"
    );
    let last_seq = value.get("lastSeq").and_then(|v| v.as_i64()).unwrap_or(-1);
    assert!(
        last_seq < 5,
        "stale snapshot must not advance lastSeq past events it did not reflect (seq 5 still uncovered): {section}"
    );
}
