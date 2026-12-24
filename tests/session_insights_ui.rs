//! Session insights UI + per-turn footer + composer status line (RED contracts).
//!
//! The pure DOM-free helpers (`sessionInsightsModel`, `turnFooterParts`, …)
//! already exist in `static/app.js` between `// BEGIN session-insights-pure`
//! and `// END session-insights-pure` (guarded by `tests/session_insights_pure.rs`),
//! but they are not wired into the UI yet. This test pins the missing UI layer:
//!
//! HTML contract (`static/index.html`):
//!   Coordinator surface (`#coordinator-chat-section`):
//!     `#coordinator-insights-toggle` (button, `aria-expanded="false"`,
//!       `aria-controls="coordinator-insights-panel"`, accessible "Insights" label)
//!     `#coordinator-insights-panel` (`.session-insights-panel`, `hidden`)
//!       `#coordinator-insights-status`, `#coordinator-insights-title`,
//!       `#coordinator-insights-context`, `#coordinator-insights-rows`
//!     `#coordinator-chat-composer-status` (inside `#coordinator-chat-form`)
//!   Card-session surface (`#session-viewer`):
//!     `#session-insights-toggle`, `#session-insights-panel`,
//!       `#session-insights-status`, `#session-insights-title`,
//!       `#session-insights-context`, `#session-insights-rows`
//!     `#session-chat-composer-status` (inside `#session-chat-form`)
//!
//! CSS contract (`static/style.css`): rules for `.session-insights-panel`,
//!   `.session-insights-toggle`, `.session-insights-context`,
//!   `.session-insights-row`, `.sv-turn-footer`, `.chat-composer-status`,
//!   plus a narrow-width `@media (max-width: ...)` rule stacking/drawering
//!   `.session-insights-panel`.
//!
//! JS contract (`static/app.js`), executed by the real-DOM-harness below:
//!   `renderSessionInsights()` populates the active tab's insights panel
//!   (loading → data or error) using `sessionInsightsModel(...)` with the
//!   model context limit looked up from `allModels`/`allProviders`, and is
//!   re-invoked on tab open/activation/session switch.
//!   `#...-insights-toggle` click flips `aria-expanded` and panel `hidden`
//!   state per tab.
//!   `sessionMessageElement()` renders a `.sv-turn-footer` for assistant
//!   turns using `turnFooterParts`, without changing `sessionMessageSignature`.
//!   `updateComposerStatus()` keeps the composer status line in sync with
//!   agent/model/variant controls and known context tokens/percent per tab.
//!
//! Harness pattern (AGENTS.md §7): in-process Axum `Config::for_test` +
//! `build_app` + `tower::ServiceExt::oneshot` serves `/`, `/app.js` and
//! `/style.css`; the served script executes under `node`/`gjs` with a fake
//! DOM and fake `fetch` (adapted from `tests/chat_tabs_state_isolation.rs`).

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-session-insights-ui-{}.sqlite",
        Uuid::new_v4()
    ));
    format!("sqlite://{}?mode=rwc", path.display())
}

async fn test_app() -> Router {
    let config = Config::for_test(&temp_database_url());
    build_app(config).await.expect("build_app should succeed")
}

async fn served_asset(uri: &str) -> String {
    let app = test_app().await;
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

/// Extract `<section id="..."> ... </section>` from the served index page.
fn html_section(html: &str, id: &str) -> String {
    let open = format!("<section id=\"{id}\"");
    let start = html.find(&open).unwrap_or_else(|| {
        panic!("served / is missing {open}: the session insights sidebar must be usable on both chat surfaces")
    });
    let end = html[start..]
        .find("</section>")
        .unwrap_or_else(|| panic!("unterminated {open} in served /"));
    html[start..start + end].to_string()
}

fn html_tag_with_id(section: &str, id: &str) -> String {
    let needle = format!("id=\"{id}\"");
    let idx = section.find(&needle).unwrap_or_else(|| {
        panic!(
            "section is missing element `{id}` (expected `{needle}`); \
             section excerpt:\n{}",
            section.chars().take(2000).collect::<String>()
        )
    });
    let tag_start = section[..idx].rfind('<').unwrap_or(0);
    let tag_end = section[idx..]
        .find('>')
        .map(|e| idx + e + 1)
        .unwrap_or(section.len());
    section[tag_start..tag_end].to_string()
}

fn attr_of(tag: &str, name: &str) -> Option<String> {
    let re = format!("{name}=\"");
    let idx = tag.find(&re)?;
    let rest = &tag[idx + re.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn snippet(region: &str) -> String {
    let trimmed = region.trim();
    if trimmed.chars().count() > 1200 {
        format!("{}…", trimmed.chars().take(1200).collect::<String>())
    } else {
        trimmed.to_owned()
    }
}

fn assert_contains_all(region: &str, context: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !region.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all of {needles:?}; missing: {missing:?} \
         (region excerpt:\n{})",
        snippet(region)
    );
}

/// Extract the balanced `@... { ... }` block for a media query from CSS.
fn css_media_block(css: &str, prefix: &str) -> String {
    let start = css.find(prefix).unwrap_or_else(|| {
        panic!("served /style.css is missing `{prefix}` rule: insights need a narrow-width media query")
    });
    let open = css[start..]
        .find('{')
        .unwrap_or_else(|| panic!("unclosed media query `{prefix}` in /style.css"));
    let bytes = css.as_bytes();
    let mut i = start + open;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return css[start..i + 1].to_string();
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unterminated media query `{prefix}` in /style.css");
}

// ---------------------------------------------------------------------------
// Fake DOM/fetch harness executing the real served /app.js under node / gjs.
// Adapted from tests/chat_tabs_state_isolation.rs with `dispatchEvent` and
// per-test `wireEvents()` support so real change listeners can be dispatched.
// ---------------------------------------------------------------------------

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
  dispatchEvent(ev) {
    const e = ev || {};
    if (!e.type) e.type = "change";
    if (!e.target) e.target = this;
    if (!e.preventDefault) e.preventDefault = () => {};
    if (!e.stopPropagation) e.stopPropagation = () => {};
    const hs = (this._listeners[e.type] || []).slice();
    let result;
    for (const h of hs) { result = h(e); }
    if (e.type === "click" && typeof this.onclick === "function") result = this.onclick(e);
    return result;
  }
  focus() {}
  blur() {}
  scrollIntoView() {}
  click() { return this.dispatchEvent({ type: "click" }); }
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
globalThis.fetch = async () => { throw new Error("no fetch configured in harness"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch (e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.NodeFilter = { SHOW_TEXT: 4, FILTER_ACCEPT: 1, FILTER_REJECT: 3 };
globalThis.__intervalIds = 0;
globalThis.__intervals = {};
globalThis.setInterval = () => { globalThis.__intervalIds += 1; return globalThis.__intervalIds; };
globalThis.clearInterval = (id) => { globalThis.__intervals[id] = false; };
globalThis.__timers = {};
globalThis.__timerSeq = 0;
globalThis.setTimeout = (fn, delay) => {
  globalThis.__timerSeq += 1;
  const id = globalThis.__timerSeq;
  globalThis.__timers[id] = { id, fn, delay, cleared: false };
  return id;
};
globalThis.clearTimeout = (id) => {
  if (globalThis.__timers[id]) globalThis.__timers[id].cleared = true;
};
"###;

const HARNESS_HELPERS: &str = r###"
function __line(label, value) { console.log(label + "=" + value); }
function __walk(el, out) { (el.children || []).forEach((c) => { out.push(c); __walk(c, out); }); return out; }
function __all(root) { return __walk(root, []); }
function __text(id) { return String(document.getElementById(id).textContent || ""); }
function __panelText(prefix) {
  return ["status", "title", "context", "rows"]
    .map((k) => __text(prefix + "-" + k))
    .join(" | ");
}
function __jsonResponse(data) {
  return { ok: true, status: 200, statusText: "OK", text: async () => JSON.stringify(data) };
}
function __initTabs() {
  chatTabsState = chatTabsStateInit();
  sessionLoadGeneration = 0;
  stopSessionViewerAutoRefresh();
  document.getElementById("session-viewer").hidden = false;
  document.getElementById("coordinator-chat-section").hidden = true;
  allModels = [
    {
      id: "claude-sonnet-4", modelID: "claude-sonnet-4", providerID: "anthropic",
      name: "Claude Sonnet 4", limit: { context: 200000 }
    },
    {
      id: "unknown-mini", modelID: "unknown-mini", providerID: "mystery",
      name: "Unknown Mini"
    }
  ];
  allProviders = [{ id: "anthropic", name: "Anthropic" }];
}
async function __flush(n) {
  for (let i = 0; i < (n || 12); i += 1) await Promise.resolve();
}
function __dispatch(id, type) {
  const el = document.getElementById(id);
  return el.dispatchEvent({ type: type || "change", target: el });
}
function __setAndDispatch(id, value, type) {
  const el = document.getElementById(id);
  el.value = value;
  return el.dispatchEvent({ type: type || "change", target: el });
}
async function __renderInsights() {
  if (typeof renderSessionInsights !== "function") {
    __line("INSIGHTS_RENDERER", "0");
    return null;
  }
  __line("INSIGHTS_RENDERER", "1");
  return await renderSessionInsights();
}
function __updateComposerStatus() {
  if (typeof updateComposerStatus !== "function") {
    __line("COMPOSER_STATUS_RENDERER", "0");
    return;
  }
  __line("COMPOSER_STATUS_RENDERER", "1");
  return updateComposerStatus();
}
"###;

fn run_harness(js: &str, driver: &str) -> String {
    let stripped = js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nsetupOpenInOpenCodeMenus();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_HELPERS}\n{driver}\n");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode_board_session_insights_ui_{}_{}.js",
        std::process::id(),
        nanos
    ));
    std::fs::write(&path, &script)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", path.display()));

    let run = |program: &str| -> Result<std::process::Output, std::io::Error> {
        Command::new(program).arg(&path).output()
    };
    let result = match run("node") {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => match run("gjs") {
            Ok(output) => output,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                eprintln!("skipping DOM harness: neither `node` nor `gjs` found in PATH");
                let _ = std::fs::remove_file(&path);
                return String::new();
            }
            Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
        },
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let stdout = String::from_utf8_lossy(&result.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    let _ = std::fs::remove_file(&path);
    assert!(
        result.status.success(),
        "session-insights DOM harness should run cleanly (status: {}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        result.status
    );
    format!("{stdout}\n{stderr}")
}

fn harness_line<'a>(output: &'a str, key: &str) -> &'a str {
    let needle = format!("{key}=");
    output
        .lines()
        .find_map(|line| {
            // gjs prefixes `console.log` output with `Gjs-Console-Message: <time>: `.
            let body = if let Some(rest) = line.strip_prefix("Gjs-Console-Message:") {
                rest.split_once(": ").map(|(_, b)| b).unwrap_or(rest)
            } else {
                line
            };
            body.trim_start().strip_prefix(&needle)
        })
        .unwrap_or_else(|| panic!("DOM harness did not emit `{key}`; output:\n{output}"))
        .trim()
}

fn assert_harness_lines(output: &str, expected: &[(&str, &str)]) {
    for (key, value) in expected {
        assert_eq!(
            harness_line(output, key),
            *value,
            "{key} should be {value}; harness output:\n{output}"
        );
    }
}

// ---------------------------------------------------------------------------
// 1. HTML contracts: collapsible, accessible insights panel + composer status
//    on BOTH coordinator and card-session surfaces.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn insights_panel_markup_is_collapsible_accessible_and_present_on_both_surfaces() {
    let html = served_asset("/").await;
    let coordinator = html_section(&html, "coordinator-chat-section");
    let session = html_section(&html, "session-viewer");

    for (surface, section, prefix, composer_id, form_id) in [
        (
            "coordinator",
            coordinator.as_str(),
            "coordinator-insights",
            "coordinator-chat-composer-status",
            "coordinator-chat-form",
        ),
        (
            "session",
            session.as_str(),
            "session-insights",
            "session-chat-composer-status",
            "session-chat-form",
        ),
    ] {
        let toggle_id = format!("{prefix}-toggle");
        let panel_id = format!("{prefix}-panel");
        let toggle = html_tag_with_id(section, &toggle_id);
        let panel = html_tag_with_id(section, &panel_id);

        assert!(
            toggle.to_lowercase().contains("<button"),
            "{surface} surface needs a <button id=\"{toggle_id}\"> toggle; got:\n{toggle}"
        );
        assert_eq!(
            attr_of(&toggle, "aria-controls").as_deref(),
            Some(panel_id.as_str()),
            "{surface} toggle must declare aria-controls=\"{panel_id}\"; got:\n{toggle}"
        );
        let expanded = attr_of(&toggle, "aria-expanded").unwrap_or_default();
        assert!(
            expanded == "true" || expanded == "false",
            "{surface} toggle must have an accessible aria-expanded state (true/false); got:\n{toggle}"
        );
        let label = attr_of(&toggle, "aria-label").unwrap_or_default();
        assert!(
            label.to_lowercase().contains("insight") || toggle.to_lowercase().contains("insight"),
            "{surface} toggle needs an accessible label mentioning insights; got:\n{toggle}"
        );
        assert!(
            panel.contains("session-insights-panel"),
            "{surface} panel must carry `.session-insights-panel`; got:\n{panel}"
        );
        assert!(
            expanded == "false" && (panel.contains("hidden") || section.contains("<details")),
            "{surface} panel must start collapsible (collapsed panel `hidden` or `<details>` \
             semantics with aria-expanded=\"false\"); toggle:\n{toggle}\npanel:\n{panel}"
        );

        for suffix in ["status", "title", "context", "rows"] {
            let id = format!("{prefix}-{suffix}");
            assert!(
                section.contains(&format!("id=\"{id}\"")),
                "{surface} insights panel must have `{id}` for {suffix}; \
                 section excerpt:\n{}",
                snippet(section)
            );
        }
        let status = html_tag_with_id(section, &format!("{prefix}-status"));
        assert!(
            status.contains("role=\"status\""),
            "{surface} insights status element must be a live status region; got:\n{status}"
        );

        let form_start = section
            .find(&format!("<form id=\"{form_id}\""))
            .unwrap_or_else(|| panic!("{surface} section missing form `{form_id}`"));
        let form_end = section[form_start..]
            .find("</form>")
            .map(|e| form_start + e)
            .unwrap_or(section.len());
        let form = &section[form_start..form_end];
        assert!(
            form.contains(&format!("id=\"{composer_id}\"")),
            "{surface} composer form `{form_id}` must contain the status line \
             `#{composer_id}`; form excerpt:\n{}",
            snippet(form)
        );
        let composer_tag = html_tag_with_id(form, composer_id);
        assert!(
            composer_tag.contains("chat-composer-status"),
            "{surface} composer status line must carry `.chat-composer-status`; got:\n{composer_tag}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. CSS contracts: panel, toggle, context, rows, turn footer, composer line,
//    and a narrow-width media query stacking/drawering the panel.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn insights_css_styles_panel_rows_footer_composer_and_responsive_stack() {
    let css = served_asset("/style.css").await;
    assert_contains_all(
        &css,
        "/style.css session insights rules",
        &[
            ".session-insights-panel",
            ".session-insights-toggle",
            ".session-insights-context",
            ".session-insights-row",
            ".sv-turn-footer",
            ".chat-composer-status",
        ],
    );

    let narrow_media = css_media_block(&css, "@media (max-width:");
    assert_contains_all(
        &narrow_media,
        "narrow-width media query",
        &[".session-insights-panel"],
    );
    assert!(
        narrow_media.contains("position: fixed")
            || narrow_media.contains("flex-direction: column")
            || narrow_media.contains("width: 100%"),
        "narrow-width media query must stack/drawer `.session-insights-panel` \
         (position: fixed / flex-direction: column / width: 100%); block was:\n{}",
        snippet(&narrow_media)
    );
}

// ---------------------------------------------------------------------------
// 3. DOM harness: loading/data/error states, model-limit context usage,
//    breakdown rows, per-tab expansion & data isolation, refresh on switch.
// ---------------------------------------------------------------------------

const INSIGHTS_DRIVER: &str = r###"
(async function () {
  __initTabs();
  wireEvents();
  const fullInfo = {
    id: "ses-alpha", title: "Insights Alpha", agent: "build",
    provider_id: "anthropic", model_id: "claude-sonnet-4",
    cost: 0.42,
    tokens: {
      input: 62400, output: 12800, reasoning: 3200,
      cache: { read: 48000, write: 6000 },
      total: 132400
    },
    time: { created: 1700000000000, completed: 1700000191000 }
  };
  const fullMessages = [
    { role: "user", time: { created: 1700000000000 } },
    {
      role: "assistant", agent: "build",
      model: { providerID: "anthropic", id: "claude-sonnet-4" },
      tokens: { input: 30000, output: 6000, reasoning: 1500, cache: { read: 20000, write: 3000 } },
      cost: 0.21,
      time: { created: 1700000001000, completed: 1700000095000 }
    },
    {
      role: "assistant", agent: "build",
      model: { providerID: "anthropic", id: "claude-sonnet-4" },
      tokens: { input: 32400, output: 6800, reasoning: 1700, cache: { read: 28000, write: 3000 } },
      cost: 0.21,
      time: { created: 1700000096000, completed: 1700000191000 }
    }
  ];
  const partialInfo = {
    id: "ses-beta", title: "Insights Beta", agent: "review",
    provider_id: "mystery", model_id: "unknown-mini",
    cost: 0.1,
    tokens: { input: 5000, output: 1000 },
    time: { created: 1700000000000, completed: 1700000060000 }
  };
  let infoAlpha = fullInfo;
  let resolveAlphaInfo = null;
  let alphaDeferred = false;
  let alphaFetches = 0;
  let betaFetches = 0;
  let coordinatorFetches = 0;
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/session-info") === 0) {
      alphaFetches += 1;
      if (alphaDeferred) return new Promise((resolve) => { resolveAlphaInfo = resolve; });
      return __jsonResponse(infoAlpha);
    }
    if (u.indexOf("/api/cards/card-a/messages") === 0) return __jsonResponse(fullMessages);
    if (u.indexOf("/api/cards/card-a/session-permissions") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/cards/card-b/session-info") === 0) {
      betaFetches += 1;
      return __jsonResponse(partialInfo);
    }
    if (u.indexOf("/api/cards/card-b/messages") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/cards/card-b/session-permissions") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/cards/card-fail/session-info") === 0) {
      return { ok: false, status: 502, statusText: "Bad Gateway", text: async () => "upstream unavailable" };
    }
    if (u.indexOf("/api/cards/card-fail/messages") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/cards/card-fail/session-permissions") === 0) return __jsonResponse([]);
    if (u.indexOf("/api/opencode/questions") === 0) return __jsonResponse([]);
    if (u.indexOf("coord-ses") >= 0 ||
        (u.indexOf("coordinator") >= 0 && u.indexOf("session-info") >= 0)) {
      coordinatorFetches += 1;
      return __jsonResponse({
        id: "coord-ses", title: "Coordinator Insights", agent: "plan",
        provider_id: "anthropic", model_id: "claude-sonnet-4",
        cost: 0.05,
        tokens: { input: 12000, output: 2000 },
        time: { created: 1700000000000, completed: 1700000030000 }
      });
    }
    if (u.indexOf("/api/coordinator-chat/messages") === 0) return __jsonResponse([]);
    return __jsonResponse([]);
  };

  __line("DEFAULT_A_EXPANDED", document.getElementById("session-insights-toggle").getAttribute("aria-expanded"));
  __line("DEFAULT_A_HIDDEN", document.getElementById("session-insights-panel").hidden ? "1" : "0");

  // Open card-session tab A with a deferred session-info fetch: loading state
  // must be visible before the upstream answers.
  if (typeof renderSessionInsights !== "function") {
    __line("INSIGHTS_RENDERER", "0");
    return;
  }
  const tabA = openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "ses-alpha",
    title: "Alpha", card: { id: "card-a", session_id: "ses-alpha", title: "Alpha" }
  });
  alphaDeferred = true;
  const pendingA = __renderInsights();
  const loadingText = (__panelText("session-insights") + " " +
    (document.getElementById("session-insights-panel").getAttribute("aria-busy") || "")).toLowerCase();
  __line("A_LOADING", loadingText.indexOf("loading") >= 0 || loadingText.indexOf("…") >= 0 ||
    loadingText.indexOf("aria-busy=true") >= 0 ? "1" : "0");
  alphaDeferred = false;
  resolveAlphaInfo(__jsonResponse(infoAlpha));
  await pendingA;
  await __flush();

  const titleA = __text("session-insights-title");
  const ctxA = __text("session-insights-context");
  const rowsA = __text("session-insights-rows");
  __line("A_TITLE", titleA.indexOf("Insights Alpha") >= 0 ? "1" : "0");
  __line("A_CONTEXT", (ctxA.indexOf("132.4k") >= 0 && ctxA.indexOf("200k") >= 0 &&
    ctxA.indexOf("66.2%") >= 0) ? "1" : "0");
  const fullRowNeedles = ["Steps", "Input", "62.4k", "Output", "12.8k", "Reasoning",
    "Cache Read", "Cache Rate", "Total", "Est. Cost", "$0.42", "TPS", "TTFT",
    "Run Time", "3m 11s"];
  __line("A_ROWS", fullRowNeedles.every((n) => rowsA.indexOf(n) >= 0) ? "1" : "0");
  __line("A_NO_BAD_NUMBERS", __panelText("session-insights").indexOf("NaN") >= 0 ? "0" : "1");

  // Expand A, then switch to B: expansion state and data must be isolated.
  document.getElementById("session-insights-toggle").click();
  __line("A_EXPANDED", document.getElementById("session-insights-toggle").getAttribute("aria-expanded"));
  __line("A_VISIBLE", document.getElementById("session-insights-panel").hidden ? "0" : "1");

  openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "ses-beta",
    title: "Beta", card: { id: "card-b", session_id: "ses-beta", title: "Beta" }
  });
  __line("B_EXPANDED_ISOLATED", document.getElementById("session-insights-toggle").getAttribute("aria-expanded"));
  __line("B_HIDDEN_ISOLATED", document.getElementById("session-insights-panel").hidden ? "1" : "0");
  await __renderInsights();
  await __flush();
  const ctxB = __text("session-insights-context");
  const rowsB = __text("session-insights-rows");
  __line("B_TITLE", __text("session-insights-title").indexOf("Insights Beta") >= 0 ? "1" : "0");
  __line("B_CONTEXT_NO_FABRICATED_LIMIT",
    ctxB.indexOf("6k") >= 0 && ctxB.indexOf("%") < 0 && ctxB.indexOf("/") < 0 &&
    ctxB.indexOf("200k") < 0 ? "1" : "0");
  __line("B_ROWS_PARTIAL",
    rowsB.indexOf("Input") >= 0 && rowsB.indexOf("5k") >= 0 &&
    rowsB.indexOf("Output") >= 0 && rowsB.indexOf("1k") >= 0 &&
    rowsB.indexOf("Reasoning") < 0 && rowsB.indexOf("Cache Read") < 0 &&
    rowsB.indexOf("Cache Rate") < 0 && rowsB.indexOf("TTFT") < 0 ? "1" : "0");

  // Switch back to A: its expanded state and its data are restored.
  activateChatTab("tab-a");
  await __flush();
  __line("A_EXPANDED_RESTORED", document.getElementById("session-insights-toggle").getAttribute("aria-expanded"));
  __line("A_VISIBLE_RESTORED", document.getElementById("session-insights-panel").hidden ? "0" : "1");
  __line("A_TITLE_RESTORED", __text("session-insights-title").indexOf("Insights Alpha") >= 0 ? "1" : "0");

  // Coordinator surface has its own toggle/panel and its own insights data.
  // Tab A is expanded (true) while coordinator starts collapsed (false);
  // the two toggles must be independent.
  activateChatTab("coordinator");
  coordinatorUpstreamSessionId = "coord-ses";
  coordinatorTranscriptMessages = [{ role: "user", text: "hello", time: { created: 1700000000000 } }];
  const coordToggle = document.getElementById("coordinator-insights-toggle");
  const coordPanel = document.getElementById("coordinator-insights-panel");
  __line("COORD_DEFAULT_EXPANDED", coordToggle.getAttribute("aria-expanded"));
  __line("COORD_TOGGLE_ISOLATED",
    coordToggle.getAttribute("aria-expanded") !==
    document.getElementById("session-insights-toggle").getAttribute("aria-expanded") ? "1" : "0");
  coordToggle.click();
  __line("COORD_EXPANDED", coordToggle.getAttribute("aria-expanded"));
  __line("COORD_VISIBLE", coordPanel.hidden ? "0" : "1");
  await __renderInsights();
  await __flush();
  const coordPanelText = __panelText("coordinator-insights");
  __line("COORD_DATA",
    coordPanelText.indexOf("Coordinator Insights") >= 0 &&
    coordPanelText.indexOf("14k") >= 0 && coordPanelText.indexOf("200k") >= 0 ? "1" : "0");
  __line("COORD_SESSION_FETCH", coordinatorFetches > 0 ? "1" : "0");

  // Refresh on session switch: upstream data for A changed, switching away
  // and back must refresh the panel rather than keeping stale values.
  infoAlpha = Object.assign({}, fullInfo, { title: "Insights Alpha v2", cost: 0.77 });
  const alphaBefore = alphaFetches;
  activateChatTab("tab-a");
  await __flush(20);
  __line("A_REFRESH_ON_SWITCH", alphaFetches > alphaBefore ? "1" : "0");
  __line("A_REFRESHED_TITLE", __text("session-insights-title").indexOf("v2") >= 0 ? "1" : "0");
  __line("A_REFRESHED_COST", __text("session-insights-rows").indexOf("$0.77") >= 0 ? "1" : "0");

  // Failed/unsupported upstream must show a visible error state, never crash.
  openChatTab({
    id: "tab-fail", kind: "session", cardId: "card-fail", sessionId: "ses-fail",
    title: "Fail", card: { id: "card-fail", session_id: "ses-fail", title: "Fail" }
  });
  const failResult = await __renderInsights();
  __line("FAIL_RETURNED", failResult == null || typeof failResult === "object" ? "1" : "0");
  const failText = __panelText("session-insights").toLowerCase();
  __line("FAIL_ERROR_STATE",
    failText.indexOf("error") >= 0 || failText.indexOf("unavailable") >= 0 ||
    failText.indexOf("failed") >= 0 ? "1" : "0");
  __line("FAIL_NO_NAN", failText.indexOf("nan") >= 0 ? "0" : "1");

  // Coordinator's expanded state survived the switch away and back.
  activateChatTab("coordinator");
  __line("COORD_EXPANDED_RESTORED",
    coordToggle.getAttribute("aria-expanded") === "true" &&
    document.getElementById("session-insights-toggle").getAttribute("aria-expanded") === "false" ? "1" : "0");
})();
"###;

#[tokio::test]
async fn insights_panel_loads_context_rows_errors_and_isolates_per_tab() {
    let output = run_harness(&served_app_js_for_test().await, INSIGHTS_DRIVER);
    if output.is_empty() {
        return;
    }
    assert_eq!(
        harness_line(&output, "INSIGHTS_RENDERER"),
        "1",
        "renderSessionInsights() must be wired into static/app.js; harness output:\n{output}"
    );
    assert_harness_lines(
        &output,
        &[
            ("DEFAULT_A_EXPANDED", "false"),
            ("DEFAULT_A_HIDDEN", "1"),
            ("A_LOADING", "1"),
            ("A_TITLE", "1"),
            ("A_CONTEXT", "1"),
            ("A_ROWS", "1"),
            ("A_NO_BAD_NUMBERS", "1"),
            ("A_EXPANDED", "true"),
            ("A_VISIBLE", "1"),
            ("B_EXPANDED_ISOLATED", "false"),
            ("B_HIDDEN_ISOLATED", "1"),
            ("B_TITLE", "1"),
            ("B_CONTEXT_NO_FABRICATED_LIMIT", "1"),
            ("B_ROWS_PARTIAL", "1"),
            ("A_EXPANDED_RESTORED", "true"),
            ("A_VISIBLE_RESTORED", "1"),
            ("A_TITLE_RESTORED", "1"),
            ("COORD_DEFAULT_EXPANDED", "false"),
            ("COORD_EXPANDED", "true"),
            ("COORD_VISIBLE", "1"),
            ("COORD_TOGGLE_ISOLATED", "1"),
            ("COORD_DATA", "1"),
            ("COORD_SESSION_FETCH", "1"),
            ("A_REFRESH_ON_SWITCH", "1"),
            ("A_REFRESHED_TITLE", "1"),
            ("A_REFRESHED_COST", "1"),
            ("FAIL_RETURNED", "1"),
            ("FAIL_ERROR_STATE", "1"),
            ("FAIL_NO_NAN", "1"),
            ("COORD_EXPANDED_RESTORED", "1"),
        ],
    );
}

// ---------------------------------------------------------------------------
// 4. DOM harness: per-turn assistant footer + chatSig stability.
// ---------------------------------------------------------------------------

const TURN_FOOTER_DRIVER: &str = r###"
(function () {
  __initTabs();
  const full = {
    id: "m-full", role: "assistant", agent: "build", finish: "stop",
    model: { providerID: "anthropic", id: "claude-sonnet-4" },
    tokens: { input: 30000, output: 6000 },
    cost: 0.21,
    time: { created: 1700000001000, completed: 1700000095000 },
    interrupted: true
  };
  const fullEl = sessionMessageElement(full, null);
  const footers = fullEl ? __all(fullEl).filter((n) =>
    n.classList && (n.classList.contains("sv-turn-footer") || n.classList.contains("chat-turn-footer"))) : [];
  __line("FULL_FOOTER_COUNT", footers.length);
  const footerText = footers.length ? String(footers[0].textContent || "") : "";
  const needed = ["build", "anthropic/claude-sonnet-4", "1m 34s", "63.8 tok/s", "interrupted"];
  __line("FULL_FOOTER_PARTS", needed.every((n) => footerText.indexOf(n) >= 0) ? "1" : "0");

  const errorTurn = {
    id: "m-err", role: "assistant", agent: "build",
    error: { name: "APIError", message: "rate limited" },
    tokens: { input: 1000, output: 0 },
    time: { created: 1700000001000, completed: 1700000006000 }
  };
  const errEl = sessionMessageElement(errorTurn, null);
  const errFooters = errEl ? __all(errEl).filter((n) =>
    n.classList && (n.classList.contains("sv-turn-footer") || n.classList.contains("chat-turn-footer"))) : [];
  __line("ERROR_FOOTER_COUNT", errFooters.length);
  const errText = errFooters.length ? String(errFooters[0].textContent || "") : "";
  __line("ERROR_FOOTER_PARTS",
    errText.indexOf("build") >= 0 && errText.toLowerCase().indexOf("error") >= 0 &&
    errText.indexOf("rate limited") >= 0 ? "1" : "0");

  const sparse = { id: "m-sparse", role: "assistant", tokens: { input: 1000, output: 500 } };
  const sparseEl = sessionMessageElement(sparse, null);
  __line("SPARSE_FOOTER_COUNT", sparseEl ? __all(sparseEl).filter((n) =>
    n.classList && (n.classList.contains("sv-turn-footer") || n.classList.contains("chat-turn-footer"))).length : -1);

  // chatSig stability + incremental patch reuse.
  const sig1 = sessionMessageSignature(full);
  const sig2 = sessionMessageSignature(full);
  __line("SIG_STABLE", sig1 && sig1 === sig2 && sig1 === chatSigOf(full) ? "1" : "0");
  const container = document.getElementById("session-viewer-body");
  container.innerHTML = "";
  container.children = [];
  renderSessionTranscript([full], container, null);
  const firstNode = container.children.find((n) => n.dataset && n.dataset.chatKey === sessionMessageKey(full));
  renderSessionTranscript([full], container, null);
  const secondNode = container.children.find((n) => n.dataset && n.dataset.chatKey === sessionMessageKey(full));
  __line("PATCH_REUSED_NODE", firstNode && firstNode === secondNode ? "1" : "0");
})();
"###;

#[tokio::test]
async fn assistant_turn_footer_renders_parts_and_keeps_chat_sig_stable() {
    let output = run_harness(&served_app_js_for_test().await, TURN_FOOTER_DRIVER);
    if output.is_empty() {
        return;
    }
    assert_harness_lines(
        &output,
        &[
            ("FULL_FOOTER_COUNT", "1"),
            ("FULL_FOOTER_PARTS", "1"),
            ("ERROR_FOOTER_COUNT", "1"),
            ("ERROR_FOOTER_PARTS", "1"),
            ("SPARSE_FOOTER_COUNT", "0"),
            ("SIG_STABLE", "1"),
            ("PATCH_REUSED_NODE", "1"),
        ],
    );
}

// ---------------------------------------------------------------------------
// 5. DOM harness: composer status line tracks controls + context, per tab.
// ---------------------------------------------------------------------------

const COMPOSER_STATUS_DRIVER: &str = r###"
(async function () {
  __initTabs();
  wireEvents();
  const infoA = {
    id: "ses-alpha", title: "Insights Alpha", agent: "build",
    provider_id: "anthropic", model_id: "claude-sonnet-4",
    cost: 0.42,
    tokens: { input: 62400, output: 12800, reasoning: 3200,
      cache: { read: 48000, write: 6000 }, total: 132400 },
    time: { created: 1700000000000, completed: 1700000191000 }
  };
  const infoB = {
    id: "ses-beta", title: "Insights Beta", agent: "review",
    provider_id: "mystery", model_id: "unknown-mini",
    tokens: { input: 5000, output: 1000 },
    time: { created: 1700000000000, completed: 1700000060000 }
  };
  globalThis.fetch = async (url) => {
    const u = String(url);
    if (u.indexOf("/api/cards/card-a/session-info") === 0) return __jsonResponse(infoA);
    if (u.indexOf("/api/cards/card-b/session-info") === 0) return __jsonResponse(infoB);
    if (u.indexOf("/api/opencode/questions") === 0) return __jsonResponse([]);
    return __jsonResponse([]);
  };
  const tabA = openChatTab({
    id: "tab-a", kind: "session", cardId: "card-a", sessionId: "ses-alpha",
    title: "Alpha", card: { id: "card-a", session_id: "ses-alpha", title: "Alpha" }
  });
  await __renderInsights();
  await __flush();

  // Wire real control change handlers via wireEvents(): provider -> model -> agent -> variant.
  __setAndDispatch("chat-provider-select", "anthropic", "change");
  populateChatModelSelect("anthropic", "claude-sonnet-4");
  __setAndDispatch("chat-model-select", "claude-sonnet-4", "change");
  __setAndDispatch("chat-agent-select", "build", "change");
  __setAndDispatch("chat-variant-input", "high", "change");
  __dispatch("chat-variant-input", "input");
  __updateComposerStatus();
  const statusA = __text("session-chat-composer-status");
  __line("A_CONTROLS",
    statusA.indexOf("build") >= 0 && statusA.indexOf("claude-sonnet-4") >= 0 &&
    statusA.indexOf("high") >= 0 ? "1" : "0");
  __line("A_CONTEXT_KNOWN",
    statusA.indexOf("132.4k") >= 0 && statusA.indexOf("66.2%") >= 0 ? "1" : "0");

  // Switch to tab B and change controls: A's status must not leak.
  const tabB = openChatTab({
    id: "tab-b", kind: "session", cardId: "card-b", sessionId: "ses-beta",
    title: "Beta", card: { id: "card-b", session_id: "ses-beta", title: "Beta" }
  });
  await __renderInsights();
  await __flush();
  __setAndDispatch("chat-provider-select", "mystery", "change");
  populateChatModelSelect("mystery", "unknown-mini");
  __setAndDispatch("chat-model-select", "unknown-mini", "change");
  __setAndDispatch("chat-agent-select", "review", "change");
  __setAndDispatch("chat-variant-input", "", "change");
  __updateComposerStatus();
  const statusB = __text("session-chat-composer-status");
  __line("B_CONTROLS",
    statusB.indexOf("review") >= 0 && statusB.indexOf("unknown-mini") >= 0 &&
    statusB.indexOf("build") < 0 ? "1" : "0");
  __line("B_CONTEXT_UNKNOWN",
    statusB.indexOf("6k") >= 0 && statusB.indexOf("%") < 0 ? "1" : "0");

  // Switching back to A restores A's controls and context; switching to B
  // restores B's again.
  activateChatTab("tab-a");
  await __flush();
  const statusARestored = __text("session-chat-composer-status");
  __line("A_RESTORED",
    statusARestored.indexOf("build") >= 0 &&
    statusARestored.indexOf("claude-sonnet-4") >= 0 &&
    statusARestored.indexOf("high") >= 0 ? "1" : "0");
  activateChatTab("tab-b");
  await __flush();
  const statusBRestored = __text("session-chat-composer-status");
  __line("B_RESTORED",
    statusBRestored.indexOf("review") >= 0 &&
    statusBRestored.indexOf("unknown-mini") >= 0 ? "1" : "0");

  // Coordinator tab has its own composer status line and controls.
  activateChatTab("coordinator");
  __setAndDispatch("chat-provider-select", "anthropic", "change");
  populateChatModelSelect("anthropic", "claude-sonnet-4");
  __setAndDispatch("chat-model-select", "claude-sonnet-4", "change");
  __setAndDispatch("chat-agent-select", "plan", "change");
  __setAndDispatch("chat-variant-input", "low", "change");
  __updateComposerStatus();
  const coordStatus = __text("coordinator-chat-composer-status");
  __line("COORD_CONTROLS",
    coordStatus.indexOf("plan") >= 0 && coordStatus.indexOf("claude-sonnet-4") >= 0 &&
    coordStatus.indexOf("low") >= 0 ? "1" : "0");
  __line("COORD_NO_LEAK_TO_SESSION",
    __text("session-chat-composer-status").indexOf("plan") < 0 ? "1" : "0");
})();
"###;

#[tokio::test]
async fn composer_status_line_tracks_controls_context_and_tab_isolation() {
    let output = run_harness(&served_app_js_for_test().await, COMPOSER_STATUS_DRIVER);
    if output.is_empty() {
        return;
    }
    assert_eq!(
        harness_line(&output, "COMPOSER_STATUS_RENDERER"),
        "1",
        "updateComposerStatus() must be wired into static/app.js; harness output:\n{output}"
    );
    assert_harness_lines(
        &output,
        &[
            ("A_CONTROLS", "1"),
            ("A_CONTEXT_KNOWN", "1"),
            ("B_CONTROLS", "1"),
            ("B_CONTEXT_UNKNOWN", "1"),
            ("A_RESTORED", "1"),
            ("B_RESTORED", "1"),
            ("COORD_CONTROLS", "1"),
            ("COORD_NO_LEAK_TO_SESSION", "1"),
        ],
    );
}

async fn served_app_js_for_test() -> String {
    served_asset("/app.js").await
}
