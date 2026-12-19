//! Chat parity follow-up (OPENCO-107 audit): queued-message chips must be
//! scoped to their captured target, and the card-session queue must survive
//! a reload like the coordinator queue already does.
//!
//! Contract under test (all in `static/app.js`):
//! - `renderCoordinatorChatQueue` renders only local entries whose captured
//!   `projectId` (+ `coordinatorSessionId` when both are known) match the
//!   currently selected project/session. Entries for other targets stay in
//!   `coordinatorChatQueue` (rendering never deletes them), and removing a
//!   visible chip removes that entry — not whatever sits at the same index
//!   in the unfiltered queue.
//! - Upstream inbox chips are scoped to the project/session they were
//!   fetched for: switching project or coordinator session hides them even
//!   before the next inbox refresh lands.
//! - `sessionChatQueue` persists in localStorage keyed by card id
//!   (`opencode-board-session-queues`), restores after a reload without
//!   duplicates, renders only the currently open card's entries, and flushes
//!   only to the matching card (a card2 entry queued behind a card1 entry
//!   flushes to card2 while card1's entry stays queued).
//!
//! Behavioural harness: the real `static/app.js` under a node/gjs DOM stub
//! (same pattern as `tests/coordinator_chat_live_flash.rs`), plus static
//! wiring assertions for the `loadSessionMessages` restore hook.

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

const HARNESS_STUB: &str = r##"
const __store = new Map();
globalThis.__store = __store;
globalThis.localStorage = {
  getItem: (k) => (__store.has(k) ? __store.get(k) : null),
  setItem: (k, v) => { __store.set(k, String(v)); },
  removeItem: (k) => { __store.delete(k); },
};
const __timers = [];
let __nextTimerId = 1;
globalThis.setTimeout = (fn, ms) => { const id = __nextTimerId++; __timers.push({ id, fn, ms }); return id; };
globalThis.clearTimeout = (id) => { const i = __timers.findIndex((t) => t.id === id); if (i >= 0) __timers.splice(i, 1); };
globalThis.setInterval = () => __nextTimerId++;
globalThis.clearInterval = () => {};
globalThis.requestAnimationFrame = () => 1;
globalThis.cancelAnimationFrame = () => {};
function __stripTags(html) {
  return String(html || "")
    .replace(/<[^>]*>/g, " ")
    .replace(/&lt;/g, "<").replace(/&gt;/g, ">").replace(/&quot;/g, '"')
    .replace(/&#39;/g, "'").replace(/&amp;/g, "&");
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
    this._listeners = {};
    this._firstChild = null;
    this.parentNode = null;
    this.id = "";
    this.hidden = false;
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.title = "";
    this.type = "";
    this.open = false;
    this.scrollTop = 0;
    this.scrollHeight = 1000;
    this.clientHeight = 100;
    const self = this;
    const setOf = () => new Set(self._className.split(/\s+/).filter(Boolean));
    this.classList = {
      add: (...cs) => { const s = setOf(); cs.forEach((c) => s.add(c)); self._className = [...s].join(" "); },
      remove: (...cs) => { const s = setOf(); cs.forEach((c) => s.delete(c)); self._className = [...s].join(" "); },
      toggle: (c, force) => { const s = setOf(); if (force === true) s.add(c); else if (force === false) s.delete(c); else if (s.has(c)) s.delete(c); else s.add(c); self._className = [...s].join(" "); return s.has(c); },
      contains: (c) => setOf().has(c),
    };
  }
  get className() { return this._className; }
  set className(v) { this._className = String(v || ""); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(""); }
  set textContent(v) {
    this._text = String(v == null ? "" : v);
    this.children.forEach((c) => { c.parentNode = null; });
    this.children = [];
  }
  get innerHTML() { return this._html; }
  set innerHTML(v) {
    this._html = String(v == null ? "" : v);
    this._firstChild = null;
    this.children.forEach((c) => { c.parentNode = null; });
    this.children = [];
    this._text = __stripTags(this._html);
  }
  get firstElementChild() {
    if (!this._html) return null;
    if (this._firstChild) return this._firstChild;
    return null;
  }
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
  appendChild(child) {
    if (child && child.parentNode) child.remove();
    if (child) child.parentNode = this;
    this.children.push(child);
    return child;
  }
  append(...nodes) { nodes.forEach((n) => this.appendChild(n)); }
  prepend(child) {
    if (child && child.parentNode) child.remove();
    if (child) child.parentNode = this;
    this.children.unshift(child);
    return child;
  }
  insertBefore(node, ref) {
    if (node && node.parentNode) node.remove();
    if (node) node.parentNode = this;
    if (!ref) { this.children.push(node); return node; }
    const i = this.children.indexOf(ref);
    if (i < 0) this.children.push(node);
    else this.children.splice(i, 0, node);
    return node;
  }
  removeChild(child) {
    this.children = this.children.filter((x) => x !== child);
    if (child) child.parentNode = null;
    return child;
  }
  replaceChild(next, prev) {
    const i = this.children.indexOf(prev);
    if (next && next.parentNode) next.remove();
    if (i >= 0) { this.children[i] = next; if (next) next.parentNode = this; }
    else this.appendChild(next);
    if (prev) prev.parentNode = null;
    return prev;
  }
  after(node) { if (this.parentNode) this.parentNode.insertBefore(node, this.nextSibling); }
  before(node) { if (this.parentNode) this.parentNode.insertBefore(node, this); }
  remove() {
    if (this.parentNode) {
      const i = this.parentNode.children.indexOf(this);
      if (i >= 0) this.parentNode.children.splice(i, 1);
      this.parentNode = null;
    }
  }
  setAttribute(k, v) {
    this._attrs[k] = String(v);
    if (k === "class") this.className = String(v);
    if (k === "id") this.id = String(v);
  }
  getAttribute(k) { return k in this._attrs ? this._attrs[k] : null; }
  hasAttribute(k) { return k in this._attrs; }
  removeAttribute(k) { delete this._attrs[k]; }
  addEventListener(type, fn) { this._listeners[type] = fn; }
  removeEventListener() {}
  focus() {}
  click() {
    const f = this._listeners && this._listeners.click;
    if (f) f({ preventDefault: function () {}, stopPropagation: function () {} });
  }
  select() {}
  scrollIntoView() {}
  normalize() {}
  _walk(out) { for (const c of this.children) { out.push(c); c._walk(out); } return out; }
  _matches(part) {
    const s = String(part || "").trim();
    if (!s) return false;
    if (s.startsWith("[")) {
      const name = s.replace(/^\[/, "").split(/[\]= ]/)[0];
      return this.hasAttribute(name);
    }
    if (/[\s>+~]/.test(s)) return false;
    const m = s.match(/^([a-zA-Z][\w-]*)?((?:\.[\w-]+)*)$/);
    if (!m) return false;
    if (m[1] && this.tagName !== m[1].toUpperCase()) return false;
    const classes = (m[2] || "").split(".").filter(Boolean);
    return classes.every((c) => this.classList.contains(c));
  }
  querySelectorAll(sel) {
    const out = [];
    for (const rawPart of String(sel).split(",")) {
      let part = rawPart.trim();
      let direct = false;
      if (part.startsWith(":scope >")) { direct = true; part = part.slice(":scope >".length).trim(); }
      else if (part.startsWith(":scope")) { part = part.slice(":scope".length).trim(); }
      if (!part) continue;
      const candidates = direct ? this.children.slice() : this._walk([]);
      for (const c of candidates) {
        if (c._matches(part) && !out.includes(c)) out.push(c);
      }
    }
    return out;
  }
  querySelector(sel) { const r = this.querySelectorAll(sel); return r.length ? r[0] : null; }
  closest(sel) {
    let el = this;
    while (el) { if (el._matches(String(sel).split(",")[0])) return el; el = el.parentNode; }
    return null;
  }
}
const __byId = new Map();
function __getEl(id) {
  if (!__byId.has(id)) {
    const el = new FakeEl("div");
    el.id = id;
    if (id === "session-viewer") el.hidden = true;
    __byId.set(id, el);
  }
  return __byId.get(id);
}
globalThis.document = {
  createElement: (t) => new FakeEl(t),
  createTextNode: (t) => { const el = new FakeEl("#text"); el._text = String(t == null ? "" : t); return el; },
  createDocumentFragment: () => new FakeEl("#fragment"),
  getElementById: (id) => __getEl(id),
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: new FakeEl("body"),
  activeElement: null,
};
try { globalThis.window = globalThis; } catch (e) {}
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", host: "127.0.0.1", protocol: "http:", search: "", pathname: "/" }; } catch (e) {}
globalThis.fetch = async () => { throw new Error("no fetch in harness"); };
globalThis.WebSocket = function () { this.readyState = 0; this.close = () => {}; };
globalThis.WebSocket.OPEN = 1;
globalThis.WebSocket.CONNECTING = 0;
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { this.observe = () => {}; this.disconnect = () => {}; };
globalThis.IntersectionObserver = function () { this.observe = () => {}; this.disconnect = () => {}; };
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
      return v.then((r) => __show(label, r)).catch((e) => __show(label, "__ERROR__ " + ((e && e.stack) || (e && e.message) || String(e))));
    }
    __show(label, v);
    return Promise.resolve();
  } catch (e) {
    __show(label, "__ERROR__ " + ((e && e.stack) || (e && e.message) || String(e)));
    return Promise.resolve();
  }
}
function __text(el) { return el ? String(el.textContent || "") : ""; }
function __queueText(id) { return __text(document.getElementById(id)); }
function __clickFirstRemove(containerId) {
  const cont = document.getElementById(containerId);
  for (const chip of cont.children) {
    for (const child of chip.children) {
      if (child.tagName === "BUTTON") { child.click(); return true; }
    }
  }
  return false;
}

// 1. Coordinator chips scoped by captured project + coordinator session;
//    inbox chips scoped to the session they were fetched for; other
//    targets' entries stay queued; removing a visible chip removes the
//    right underlying entry.
async function scenarioCoordinatorScoping() {
  __store.clear();
  isAllProjectsView = false;
  currentProjectId = "projA";
  activeCoordinatorSessionId = "sessA1";
  coordinatorChatQueue = [
    { id: "q-a1", message: "FOR A1", files: [], projectId: "projA", coordinatorSessionId: "sessA1" },
    { id: "q-a2", message: "FOR A2", files: [], projectId: "projA", coordinatorSessionId: "sessA2" },
    { id: "q-b1", message: "FOR B", files: [], projectId: "projB", coordinatorSessionId: "sessB1" },
  ];
  coordinatorChatInboxItems = [];
  fetchJson = async (url) => {
    const u = String(url);
    if (u.includes("/coordinator-chat/inbox")) {
      return { session_id: "upstreamA", items: [{ id: "inbox-1", message: "INBOX FOR A1", status: "queued" }] };
    }
    throw new Error("unexpected fetchJson url: " + u);
  };
  globalThis.fetchJson = fetchJson;
  await refreshCoordinatorChatInbox("projA");
  renderCoordinatorChatQueue();
  const a1Text = __queueText("coordinator-chat-queue");

  currentProjectId = "projB";
  activeCoordinatorSessionId = "sessB1";
  renderCoordinatorChatQueue();
  const bText = __queueText("coordinator-chat-queue");
  const queueAfterB = coordinatorChatQueue.map((q) => q.id).slice();

  currentProjectId = "projA";
  activeCoordinatorSessionId = "sessA2";
  renderCoordinatorChatQueue();
  const a2Text = __queueText("coordinator-chat-queue");

  currentProjectId = "projA";
  activeCoordinatorSessionId = "sessA1";
  renderCoordinatorChatQueue();
  const clicked = __clickFirstRemove("coordinator-chat-queue");
  const queueAfterRemove = coordinatorChatQueue.map((q) => q.id).slice();

  return {
    a1ShowsA1: a1Text.includes("FOR A1"),
    a1ShowsA2: a1Text.includes("FOR A2"),
    a1ShowsB: a1Text.includes("FOR B"),
    a1ShowsInbox: a1Text.includes("INBOX FOR A1"),
    bShowsA1: bText.includes("FOR A1"),
    bShowsInbox: bText.includes("INBOX FOR A1"),
    bShowsB: bText.includes("FOR B"),
    queueAfterB: queueAfterB,
    a2ShowsA2: a2Text.includes("FOR A2"),
    a2ShowsA1: a2Text.includes("FOR A1"),
    a2ShowsInbox: a2Text.includes("INBOX FOR A1"),
    clicked: clicked,
    queueAfterRemove: queueAfterRemove,
  };
}

// 2. Card-session queue persists across a simulated reload (in-memory
//    queue wiped, localStorage kept), restores without duplicates, and
//    renders only the open card's entries.
function scenarioSessionPersist() {
  __store.clear();
  sessionChatQueue = [];
  currentCard = { id: "card1" };
  queueSessionChatMessage("CARD1 FOLLOWUP", [], "card1");
  queueSessionChatMessage("CARD2 FOLLOWUP", [], "card2");
  const storedValues = Array.from(__store.values()).join("\n");
  const lenAfterQueue = sessionChatQueue.length;
  const card1TextBefore = __queueText("session-chat-queue");

  // Reload: in-memory state is gone, localStorage survives.
  sessionChatQueue = [];
  const hasRestore = typeof restoreSessionChatQueue === "function";
  if (hasRestore) restoreSessionChatQueue();
  const lenAfterRestore = sessionChatQueue.length;
  currentCard = { id: "card2" };
  renderSessionChatQueue();
  const card2TextAfter = __queueText("session-chat-queue");
  if (hasRestore) restoreSessionChatQueue();
  const lenAfterSecondRestore = sessionChatQueue.length;
  currentCard = { id: "card1" };
  renderSessionChatQueue();
  const card1TextAfter = __queueText("session-chat-queue");

  return {
    storedHasCard1: storedValues.includes("CARD1 FOLLOWUP"),
    storedHasCard2: storedValues.includes("CARD2 FOLLOWUP"),
    lenAfterQueue: lenAfterQueue,
    card1ShowsCard1Before: card1TextBefore.includes("CARD1 FOLLOWUP"),
    card1ShowsCard2Before: card1TextBefore.includes("CARD2 FOLLOWUP"),
    hasRestore: hasRestore,
    lenAfterRestore: lenAfterRestore,
    card2ShowsCard2After: card2TextAfter.includes("CARD2 FOLLOWUP"),
    card2ShowsCard1After: card2TextAfter.includes("CARD1 FOLLOWUP"),
    lenAfterSecondRestore: lenAfterSecondRestore,
    card1ShowsCard1After: card1TextAfter.includes("CARD1 FOLLOWUP"),
    card1ShowsCard2After: card1TextAfter.includes("CARD2 FOLLOWUP"),
    persistedAfterRestore: Array.from(__store.values()).join("\n").includes("CARD1 FOLLOWUP"),
  };
}

// 3. Flush delivers only to the matching card: card2's entry (queued
//    behind card1's) flushes to card2; card1's entry stays queued.
async function scenarioSessionFlushMatching() {
  const sent = [];
  sendSessionChatWith = async (text, files, cardId) => {
    sent.push({ text: text, cardId: cardId });
    return true;
  };
  sessionChatSendDepth = 0;
  sessionChatSendInFlight = false;
  sessionChatRunning = false;
  currentCard = { id: "card2" };
  sessionChatQueue = [
    { text: "CARD1 FIRST", files: [], cardId: "card1" },
    { text: "CARD2 SECOND", files: [], cardId: "card2" },
  ];
  await flushSessionChatQueue();
  return {
    sent: sent,
    remaining: sessionChatQueue.map((q) => q.text).slice(),
    persistedRemaining: Array.from(__store.values()).join("\n"),
  };
}

(async () => {
  await __try("COORDINATOR_SCOPING", scenarioCoordinatorScoping);
  await __try("SESSION_PERSIST", scenarioSessionPersist);
  await __try("SESSION_FLUSH_MATCHING", scenarioSessionFlushMatching);
})();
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
        "opencode-board-chat-queue-scoping-{}.js",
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
                    "skipping JS queue-scoping harness: neither `node` nor `gjs` found in PATH"
                );
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the queue-scoping harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the queue-scoping harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_json(label: &str) -> Option<serde_json::Value> {
    let output = HARNESS_OUTPUT.get_or_init(run_harness_once).as_deref()?;
    let start_marker = format!("===SECTION:{label}===");
    let start = output
        .find(&start_marker)
        .unwrap_or_else(|| panic!("harness output should contain section {label}, got:\n{output}"));
    let rest = &output[start + start_marker.len()..];
    let end = rest.find("===END:").unwrap_or(rest.len());
    let section = rest[..end].trim().to_owned();
    assert!(
        !section.contains("__ERROR__"),
        "queue-scoping harness scenario {label} reported an error:\n{section}\nfull output:\n{output}"
    );
    Some(
        serde_json::from_str(&section).unwrap_or_else(|e| {
            panic!("harness section {label} should emit JSON ({e}):\n{section}")
        }),
    )
}

fn bool_field(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(|v| v.as_bool())
}

fn assert_true(value: &serde_json::Value, key: &str, context: &str) {
    assert_eq!(
        bool_field(value, key),
        Some(true),
        "{context}: expected {key}=true, got {} in: {}",
        value
            .get(key)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "<missing>".to_owned()),
        serde_json::to_string(value).unwrap_or_default()
    );
}

fn assert_false(value: &serde_json::Value, key: &str, context: &str) {
    assert_eq!(
        bool_field(value, key),
        Some(false),
        "{context}: expected {key}=false, got {} in: {}",
        value
            .get(key)
            .map(|v| v.to_string())
            .unwrap_or_else(|| "<missing>".to_owned()),
        serde_json::to_string(value).unwrap_or_default()
    );
}

fn string_array(value: &serde_json::Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Behavioural: coordinator queue + inbox scoping
// ---------------------------------------------------------------------------

#[test]
fn coordinator_queue_chips_are_scoped_to_current_project_and_session() {
    let Some(v) = harness_json("COORDINATOR_SCOPING") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "a1ShowsA1",
        "project A/session A1 must show its own queued chip",
    );
    assert_false(
        &v,
        "a1ShowsA2",
        "project A/session A1 must not show session A2's chip",
    );
    assert_false(&v, "a1ShowsB", "project A must not show project B's chip");
    assert_true(
        &v,
        "a1ShowsInbox",
        "the inbox fetched for A1 must show in A1",
    );
    assert_false(
        &v,
        "bShowsA1",
        "after switching to project B, A's chip must be hidden",
    );
    assert_false(
        &v,
        "bShowsInbox",
        "after switching to project B, A's inbox chip must be hidden",
    );
    assert_true(&v, "bShowsB", "project B must show its own queued chip");
    assert_eq!(
        string_array(&v, "queueAfterB"),
        vec!["q-a1".to_string(), "q-a2".to_string(), "q-b1".to_string()],
        "rendering in another project must keep other targets' entries queued, not delete them: {v}"
    );
    assert_true(
        &v,
        "a2ShowsA2",
        "project A/session A2 must show its own queued chip",
    );
    assert_false(
        &v,
        "a2ShowsA1",
        "session A2 must not show session A1's chip",
    );
    assert_false(
        &v,
        "a2ShowsInbox",
        "inbox chips fetched for session A1 must stay scoped to A1 after a session switch",
    );
    assert_true(
        &v,
        "clicked",
        "the visible A1 chip must have a working remove button",
    );
    assert_eq!(
        string_array(&v, "queueAfterRemove"),
        vec!["q-a2".to_string(), "q-b1".to_string()],
        "removing the visible A1 chip must remove exactly that entry (A1), preserving scoped-out entries: {v}"
    );
}

// ---------------------------------------------------------------------------
// Behavioural: card-session queue persistence + reload restore
// ---------------------------------------------------------------------------

#[test]
fn session_queue_persists_and_restores_keyed_by_card() {
    let Some(v) = harness_json("SESSION_PERSIST") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert_true(
        &v,
        "storedHasCard1",
        "queueing for card1 must persist it to localStorage",
    );
    assert_true(
        &v,
        "storedHasCard2",
        "queueing for card2 must persist it to localStorage",
    );
    assert_eq!(
        v.get("lenAfterQueue").and_then(|x| x.as_i64()),
        Some(2),
        "both queued follow-ups must be in the in-memory queue: {v}"
    );
    assert_true(
        &v,
        "card1ShowsCard1Before",
        "card1's session must show its own chip",
    );
    assert_false(
        &v,
        "card1ShowsCard2Before",
        "card1's session must not show card2's chip",
    );
    assert_true(
        &v,
        "hasRestore",
        "app.js must define restoreSessionChatQueue for reload restore",
    );
    assert_eq!(
        v.get("lenAfterRestore").and_then(|x| x.as_i64()),
        Some(2),
        "after a reload both cards' queued follow-ups must be restored: {v}"
    );
    assert_true(
        &v,
        "card2ShowsCard2After",
        "after reload card2 must show its restored chip",
    );
    assert_false(
        &v,
        "card2ShowsCard1After",
        "after reload card2 must not show card1's chip",
    );
    assert_eq!(
        v.get("lenAfterSecondRestore").and_then(|x| x.as_i64()),
        Some(2),
        "restoring twice must not duplicate restored entries: {v}"
    );
    assert_true(
        &v,
        "card1ShowsCard1After",
        "after reload card1 must show its restored chip again",
    );
    assert_false(
        &v,
        "card1ShowsCard2After",
        "after reload card1 must not show card2's chip",
    );
}

#[test]
fn session_queue_flushes_only_to_matching_card() {
    let Some(v) = harness_json("SESSION_FLUSH_MATCHING") else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    let sent = v
        .get("sent")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        sent.len(),
        1,
        "flush with card2 open must deliver exactly card2's queued entry: {v}"
    );
    assert_eq!(
        sent[0].get("text").and_then(|t| t.as_str()),
        Some("CARD2 SECOND")
    );
    assert_eq!(
        sent[0].get("cardId").and_then(|t| t.as_str()),
        Some("card2")
    );
    assert_eq!(
        string_array(&v, "remaining"),
        vec!["CARD1 FIRST".to_string()],
        "card1's entry must stay queued when card2 is open: {v}"
    );
}

// ---------------------------------------------------------------------------
// Static wiring: restore hook + persistence at every mutation point
// ---------------------------------------------------------------------------

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-queue-scoping-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn served_app_js() -> String {
    let config = Config::for_test(&temp_database_url());
    let app: Router = build_app(config).await.expect("build_app should succeed");
    let request = Request::builder()
        .method("GET")
        .uri("/app.js")
        .body(Body::empty())
        .expect("request should build");
    let response = app.oneshot(request).await.expect("service should respond");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET /app.js should be 200"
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

fn function_region<'a>(src: &'a str, name: &str) -> &'a str {
    let plain = format!("function {name}(");
    let async_needle = format!("async function {name}(");
    let (needle, start) = src
        .find(&async_needle)
        .map(|at| (async_needle.as_str(), at))
        .or_else(|| src.find(&plain).map(|at| (plain.as_str(), at)))
        .unwrap_or_else(|| panic!("app.js should define {name}"));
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
async fn session_queue_persistence_wiring() {
    let js = served_app_js().await;
    assert!(
        js.contains("opencode-board-session-queues"),
        "app.js should persist the card-session queue under opencode-board-session-queues"
    );
    for (name, needle) in [
        ("queueSessionChatMessage", "saveSessionChatQueue"),
        ("flushSessionChatQueue", "saveSessionChatQueue"),
        ("removeQueuedSessionMessage", "saveSessionChatQueue"),
        ("renderSessionChatQueue", "saveSessionChatQueue"),
        ("loadSessionMessages", "restoreSessionChatQueue"),
    ] {
        let region = function_region(&js, name);
        assert!(
            region.contains(needle),
            "{name} should contain {needle:?}; region is {} chars",
            region.chars().count()
        );
    }
    let render = function_region(&js, "renderCoordinatorChatQueue");
    assert!(
        render.contains("coordinatorQueueEntryMatchesCurrent"),
        "renderCoordinatorChatQueue should filter via coordinatorQueueEntryMatchesCurrent; body:\n{render}"
    );
    let begin = function_region(&js, "beginCoordinatorChatProjectSwitch");
    assert!(
        begin.contains("renderCoordinatorChatQueue"),
        "beginCoordinatorChatProjectSwitch should re-render (scope) the queue chips immediately on switch; body:\n{begin}"
    );
}
