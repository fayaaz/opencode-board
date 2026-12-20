//! RED-phase regression test for OPENCO-165: stale live-child sessions and
//! historical async-subagent tool parts must not make a Review card pulse as
//! running or make its session viewer show "waiting for agent".
//!
//! Executes the REAL `static/app.js` functions (`renderCard`,
//! `sessionMessagesRunning`, `updateSessionChatStatus`, and the real
//! `loadSessionMessages` path with a stubbed `fetchJson`) in a node/gjs
//! DOM-stub harness modelled on `tests/chat_parity_card_session_optimistic.rs`.
//! Boot calls (`mountChatShells();`, `wireEvents();`, `boot();`) are stripped;
//! no production file is changed.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use uuid::Uuid;

fn repo_file(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} should be readable: {e}", path.display()))
}

const HARNESS_STUB: &str = r###"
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
  focus() {}
  blur() {}
  scrollIntoView() {}
  click() {
    const ev = { preventDefault: () => {}, stopPropagation: () => {}, target: this };
    const hs = (this._listeners.click || []).slice();
    let result;
    for (const h of hs) { result = h(ev); }
    if (typeof this.onclick === "function") result = this.onclick(ev);
    return result;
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
      // A single-segment selector is all app.js uses here; if a compound
      // descendant selector slips through, match on its last segment.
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

const HARNESS_DRIVER: &str = r###"
function __line(label, value) { console.log(label + "=" + value); }
function __squash(s) { return String(s == null ? "" : s).replace(/\s+/g, " ").trim(); }
function __all(root) {
  const out = [];
  (function walk(el) { (el.children || []).forEach((c) => { out.push(c); walk(c); }); })(root);
  return out;
}
function __countClass(root, cls) {
  return __all(root).filter((e) => e.classList && e.classList.contains(cls)).length;
}
function __reviewCard() {
  return {
    id: "card_review",
    title: "Review card OPENCO-150",
    list_kind: "review",
    session_id: "ses_impl",
    session_running: false,
    live_child_session_ids: ["ses_child"],
    live_session_tree: { children: [{ id: "ses_child", running: true }] },
    review_status: "reviewing",
  };
}
function __inProgressCard() {
  return {
    id: "card_ip",
    title: "In progress card",
    list_kind: "in_progress",
    session_id: "ses_impl_ip",
    session_running: true,
    live_child_session_ids: ["ses_child_ip"],
  };
}
function __messagesWithToolStatus(status, legacy) {
  const part = { type: "tool", tool: "task", state: { status: status } };
  if (legacy) { part.status = status; part.state = {}; }
  return [{ type: "assistant", content: [part] }];
}

(async function () {
  isAllProjectsView = false;
  highlightedCardId = null;
  currentBoard = null;
  viewedSessionId = null;
  sessionChatRunning = false;
  sessionChatSendInFlight = false;

  // (a) Review card with stale live_child_session_ids / running tree node.
  try {
    const el = renderCard(__reviewCard(), {});
    __line("REVIEW_CLASSES", el.className);
    __line("REVIEW_SESSION_RUNNING_ATTR", el.getAttribute("data-session-running") || "");
    __line("REVIEW_DATASET_SESSION_RUNNING", String(el.dataset.sessionRunning || ""));
    __line("REVIEW_RUNNING_BADGES", __countClass(el, "running-badge"));
    __line("REVIEW_CHILD_BADGES", __countClass(el, "child-session-badge"));
    const titleEl = el.querySelector(".card-title");
    __line("REVIEW_TITLE", titleEl ? __squash(titleEl.textContent) : "MISSING");
  } catch (e) {
    __line("SCENARIO_A_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    ["REVIEW_CLASSES", "REVIEW_SESSION_RUNNING_ATTR", "REVIEW_DATASET_SESSION_RUNNING",
     "REVIEW_RUNNING_BADGES", "REVIEW_CHILD_BADGES", "REVIEW_TITLE"].forEach((k) => __line(k, "ERROR"));
  }

  // (b) Control: a genuinely in-progress running card must keep BOTH badges.
  try {
    const el = renderCard(__inProgressCard(), {});
    __line("IP_CLASSES", el.className);
    __line("IP_DATASET_SESSION_RUNNING", String(el.dataset.sessionRunning || ""));
    __line("IP_RUNNING_BADGES", __countClass(el, "running-badge"));
    __line("IP_CHILD_BADGES", __countClass(el, "child-session-badge"));
  } catch (e) {
    __line("SCENARIO_B_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    ["IP_CLASSES", "IP_DATASET_SESSION_RUNNING", "IP_RUNNING_BADGES", "IP_CHILD_BADGES"]
      .forEach((k) => __line(k, "ERROR"));
  }

  // (c) sessionMessagesRunning must ignore stale child ids and historical
  // async-subagent tool parts (OPENCO-70 leaves them `running` forever).
  try {
    currentCard = __reviewCard();
    viewedSessionId = null;
    __line("RUN_REVIEW_STALE", String(sessionMessagesRunning(__messagesWithToolStatus("running", false))));
    __line("RUN_REVIEW_STREAMING", String(sessionMessagesRunning(__messagesWithToolStatus("streaming", false))));
    __line("RUN_REVIEW_PENDING", String(sessionMessagesRunning(__messagesWithToolStatus("pending", false))));
    __line("RUN_REVIEW_LEGACY", String(sessionMessagesRunning(__messagesWithToolStatus("running", true))));
    __line("RUN_REVIEW_EMPTY", String(sessionMessagesRunning([])));
    currentCard = __inProgressCard();
    viewedSessionId = null;
    __line("RUN_IP_EMPTY", String(sessionMessagesRunning([])));
  } catch (e) {
    __line("SCENARIO_C_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    ["RUN_REVIEW_STALE", "RUN_REVIEW_STREAMING", "RUN_REVIEW_PENDING", "RUN_REVIEW_LEGACY",
     "RUN_REVIEW_EMPTY", "RUN_IP_EMPTY"].forEach((k) => __line(k, "ERROR"));
  }

  // (d) Status wiring: the exact call loadSessionMessages makes must show
  // idle for the stale Review card, with the typing indicator hidden.
  try {
    currentCard = __reviewCard();
    viewedSessionId = null;
    const statusEl = document.getElementById("session-viewer-status");
    const typingEl = document.getElementById("session-chat-activity");
    const bodyEl = document.getElementById("session-viewer-body");
    updateSessionChatStatus({ running: sessionMessagesRunning(__messagesWithToolStatus("running", false)) });
    __line("STATUS_REVIEW_TEXT", __squash(statusEl && statusEl.textContent));
    __line("STATUS_REVIEW_IS_RUNNING", statusEl && statusEl.classList.contains("is-running") ? "1" : "0");
    __line("STATUS_REVIEW_TYPING_HIDDEN", String(typingEl && typingEl.hidden));
    __line("STATUS_REVIEW_TYPING_TEXT", __squash(typingEl && typingEl.textContent));
    __line("STATUS_REVIEW_ARIA_BUSY", (bodyEl && bodyEl.getAttribute("aria-busy")) || "");
  } catch (e) {
    __line("SCENARIO_D_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    ["STATUS_REVIEW_TEXT", "STATUS_REVIEW_IS_RUNNING", "STATUS_REVIEW_TYPING_HIDDEN",
     "STATUS_REVIEW_TYPING_TEXT", "STATUS_REVIEW_ARIA_BUSY"].forEach((k) => __line(k, "ERROR"));
  }

  // (e) Real viewer path: stub fetchJson for the card + transcript and run
  // loadSessionMessages itself; the viewer must settle into an idle state.
  try {
    currentCard = __reviewCard();
    lastSessionCardId = "";
    viewedSessionId = null;
    viewedSessionCardId = null;
    const viewerEl = document.getElementById("session-viewer");
    viewerEl.hidden = false;
    const originalFetchJson = fetchJson;
    fetchJson = async (url) => {
      if (String(url).indexOf("/messages") >= 0) return __messagesWithToolStatus("running", false);
      return [];
    };
    await loadSessionMessages("card_review");
    fetchJson = originalFetchJson;
    const statusEl = document.getElementById("session-viewer-status");
    const typingEl = document.getElementById("session-chat-activity");
    __line("LOAD_STATUS_TEXT", __squash(statusEl && statusEl.textContent));
    __line("LOAD_TYPING_HIDDEN", String(typingEl && typingEl.hidden));
    __line("LOAD_TYPING_TEXT", __squash(typingEl && typingEl.textContent));
  } catch (e) {
    __line("SCENARIO_E_ERROR", __squash((e && (e.stack || e.message)) || e).slice(0, 300));
    ["LOAD_STATUS_TEXT", "LOAD_TYPING_HIDDEN", "LOAD_TYPING_TEXT"].forEach((k) => __line(k, "ERROR"));
  }

  console.log("REVIEW_STALE_RUNNING_HARNESS_DONE");
})();
"###;

fn run_harness_once() -> Option<String> {
    let app_js = repo_file("static/app.js");
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-review-stale-running-harness-{}.js",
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
                eprintln!("skipping OPENCO-165 UI harness: neither `node` nor `gjs` found in PATH");
                None
            }
            Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

static HARNESS_OUTPUT: OnceLock<Option<String>> = OnceLock::new();

fn harness_output() -> Option<String> {
    HARNESS_OUTPUT.get_or_init(run_harness_once).clone()
}

fn marker_opt<'a>(output: &'a str, key: &str) -> &'a str {
    let needle = format!("{key}=");
    let Some(raw) = output.lines().find(|l| l.contains(&needle)) else {
        return "";
    };
    &raw[raw.find(&needle).expect("key present in matched line") + needle.len()..]
}

fn marker<'a>(output: &'a str, key: &str) -> &'a str {
    assert!(
        output.lines().any(|l| l.contains(&format!("{key}="))),
        "harness output should contain {key}=, got:\n{output}"
    );
    marker_opt(output, key)
}

fn assert_marker_eq(output: &str, key: &str, expected: &str, why: &str) {
    let actual = marker(output, key).trim();
    assert_eq!(
        actual, expected,
        "{why}: marker {key} was {actual:?}, expected {expected:?}; harness output:\n{output}"
    );
}

#[test]
fn review_card_stale_liveness_is_not_rendered_as_running() {
    let Some(output) = harness_output() else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    assert!(
        output.contains("REVIEW_STALE_RUNNING_HARNESS_DONE"),
        "harness should run to completion; got:\n{output}"
    );
    for scenario in ["A", "B", "C", "D", "E"] {
        let key = format!("SCENARIO_{scenario}_ERROR");
        let error = marker_opt(&output, &key);
        assert!(
            error.is_empty(),
            "scenario {scenario} should run without harness errors; {key}={error}; \
             harness output:\n{output}"
        );
    }

    // (a) Review card: stale children / tree / review_status must not render
    // any running indication; the card title still renders.
    let classes = marker(&output, "REVIEW_CLASSES").trim();
    assert!(
        !classes.contains("card-running") && !classes.contains("session-running"),
        "a Review card with session_running=false and stale live_child_session_ids \
         must NOT get card-running/session-running classes; got {classes:?}; \
         harness output:\n{output}"
    );
    assert_marker_eq(
        &output,
        "REVIEW_SESSION_RUNNING_ATTR",
        "",
        "a stale Review card must not set data-session-running=true",
    );
    assert_marker_eq(
        &output,
        "REVIEW_DATASET_SESSION_RUNNING",
        "",
        "a stale Review card must not set dataset.sessionRunning",
    );
    assert_marker_eq(
        &output,
        "REVIEW_RUNNING_BADGES",
        "0",
        "a stale Review card must not show a .running-badge",
    );
    assert_marker_eq(
        &output,
        "REVIEW_CHILD_BADGES",
        "0",
        "a stale Review card must not show a .child-session-badge from stale child ids",
    );
    assert_eq!(
        marker(&output, "REVIEW_TITLE").trim(),
        "Review card OPENCO-150",
        "the Review card title should still render; harness output:\n{output}"
    );

    // (b) Control: a genuinely running In Progress card keeps both badges.
    let ip_classes = marker(&output, "IP_CLASSES").trim();
    assert!(
        ip_classes.contains("card-running") && ip_classes.contains("session-running"),
        "a genuinely running In Progress card must keep card-running/session-running; \
         got {ip_classes:?}; harness output:\n{output}"
    );
    assert_marker_eq(
        &output,
        "IP_DATASET_SESSION_RUNNING",
        "true",
        "a running In Progress card must still set dataset.sessionRunning",
    );
    assert!(
        marker(&output, "IP_RUNNING_BADGES")
            .trim()
            .parse::<i64>()
            .unwrap_or(0)
            >= 1
            && marker(&output, "IP_CHILD_BADGES")
                .trim()
                .parse::<i64>()
                .unwrap_or(0)
                >= 1,
        "a running In Progress card must keep the running AND subagent badges; \
         harness output:\n{output}"
    );

    // (c) Historical OPENCO-70 tool parts / stale child ids are not liveness.
    for key in [
        "RUN_REVIEW_STALE",
        "RUN_REVIEW_STREAMING",
        "RUN_REVIEW_PENDING",
        "RUN_REVIEW_LEGACY",
        "RUN_REVIEW_EMPTY",
    ] {
        assert_marker_eq(
            &output,
            key,
            "false",
            "sessionMessagesRunning must ignore stale Review-card child ids and \
             historical async-subagent tool parts",
        );
    }
    assert_marker_eq(
        &output,
        "RUN_IP_EMPTY",
        "true",
        "sessionMessagesRunning must still report a genuinely running In Progress card",
    );

    // (d) Status wiring and the real loadSessionMessages path must be idle.
    let status = marker(&output, "STATUS_REVIEW_TEXT").trim();
    assert!(
        status == "idle" && !status.contains("running") && !status.contains("Waiting for model"),
        "session viewer status for a stale Review card must be idle, not {status:?}; \
         harness output:\n{output}"
    );
    assert_marker_eq(
        &output,
        "STATUS_REVIEW_IS_RUNNING",
        "0",
        "session viewer status must not carry is-running for a stale Review card",
    );
    assert_marker_eq(
        &output,
        "STATUS_REVIEW_TYPING_HIDDEN",
        "true",
        "the typing indicator must be hidden for an idle Review session",
    );
    assert!(
        !marker(&output, "STATUS_REVIEW_TYPING_TEXT").contains("Agent is working"),
        "the typing indicator must not say 'Agent is working…' for an idle Review \
         session; harness output:\n{output}"
    );
    assert_marker_eq(
        &output,
        "STATUS_REVIEW_ARIA_BUSY",
        "false",
        "the session transcript must not be aria-busy for an idle Review session",
    );
    let load_status = marker(&output, "LOAD_STATUS_TEXT").trim();
    assert!(
        load_status == "idle" && !load_status.contains("running"),
        "loadSessionMessages with a stale Review card and an OPENCO-70 transcript \
         must settle on an idle status, not {load_status:?}; harness output:\n{output}"
    );
    assert_marker_eq(
        &output,
        "LOAD_TYPING_HIDDEN",
        "true",
        "loadSessionMessages must hide the typing indicator for an idle Review session",
    );
    assert!(
        !marker(&output, "LOAD_TYPING_TEXT").contains("Agent is working"),
        "loadSessionMessages must not leave 'Agent is working…' visible for an idle \
         Review session; harness output:\n{output}"
    );
}
