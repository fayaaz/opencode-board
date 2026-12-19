//! Regression tests: sending a coordinator message must not wipe the
//! rendered transcript (2026-12-14 recurrence).
//!
//! Symptom: `appendOptimisticChatMessage` in `static/app.js` did
//! `if (!listEl.querySelector(".coordinator-chat-message")) ...` clear
//! assign the list — but the live coordinator transcript is rendered by
//! `renderSessionTranscript` as `.sv-user` / `.sv-assistant` nodes, so
//! the legacy selector never matched and every send wiped the whole
//! conversation until a later stream render/reload repopulated it.
//!
//! Contract: appending the optimistic bubble never clears existing
//! transcript nodes (`.sv-user`, `.sv-assistant`, legacy
//! `.coordinator-chat-message`, live holder). Only a sole legacy
//! empty placeholder (`__empty__` / `sv-empty` / "No messages yet.")
//! may be removed. Scroll/near-bottom handling is unchanged.
//!
//! Coverage: a static contract on the served `/app.js`
//! (`tests/chat_duplicate_render.rs` pattern) plus a DOM-stub harness
//! (node/gjs, `tests/session_part_types.rs` pattern) that executes the
//! real `appendOptimisticChatMessage` against `.sv-*` children.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use tower::ServiceExt;
use uuid::Uuid;

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-chat-optimistic-preserve-{}.sqlite",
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
        "GET {uri} should be 200 unauthenticated, got status {}",
        response.status()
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

/// The body of a top-level `function <name>(` declaration, up to the next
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

// ---------------------------------------------------------------------------
// 1. Static contract: no list wipe; transcript nodes recognised; only a
//    sole empty placeholder is removed.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn append_optimistic_never_wipes_rendered_transcript() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let region = function_region(&js, "appendOptimisticChatMessage");

    assert!(
        !region.contains("listEl.innerHTML"),
        "appendOptimisticChatMessage must never clear the coordinator \
         transcript list (the .sv-user/.sv-assistant transcript does not \
         match the legacy .coordinator-chat-message selector, so clearing \
         on that test wiped history on every send). Function region:\n{region}"
    );
    for needle in [".sv-user", ".sv-assistant", "__empty__"] {
        assert!(
            region.contains(needle),
            "appendOptimisticChatMessage should recognise rendered \
             transcript / empty-placeholder nodes via {needle:?}. \
             Function region:\n{region}"
        );
    }
    assert!(
        region.contains(".remove()"),
        "appendOptimisticChatMessage should remove at most the sole \
         empty placeholder node. Function region:\n{region}"
    );
}

// ---------------------------------------------------------------------------
// 2. DOM harness: execute the real appendOptimisticChatMessage.
// ---------------------------------------------------------------------------

const HARNESS_STUB: &str = r##"
globalThis.localStorage = { getItem: () => null, setItem: () => {}, removeItem: () => {} };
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
    this.parentNode = null;
    this.id = "";
    this.hidden = false;
    this.value = "";
    this.checked = false;
    this.disabled = false;
    this.scrollTop = 0;
    this.scrollHeight = 100;
    this.clientHeight = 100;
    const self = this;
    const setOf = () => new Set(self._className.split(/\s+/).filter(Boolean));
    this.classList = {
      add: (...cs) => { const s = setOf(); cs.forEach((c) => s.add(c)); self._className = [...s].join(" "); },
      remove: (...cs) => { const s = setOf(); cs.forEach((c) => s.delete(c)); self._className = [...s].join(" "); },
      toggle: () => {},
      contains: (c) => setOf().has(c),
    };
  }
  get className() { return this._className; }
  set className(v) { this._className = String(v || ""); }
  get textContent() { return this._text + this.children.map((c) => c.textContent).join(""); }
  set textContent(v) { this._text = String(v == null ? "" : v); this.children = []; }
  get innerHTML() { return this._html; }
  set innerHTML(v) {
    this._html = String(v == null ? "" : v);
    this.children = [];
    this._text = this._html.replace(/<[^>]*>/g, " ");
    if (this._html === "") this._text = "";
  }
  appendChild(child) { child.parentNode = this; this.children.push(child); return child; }
  prepend(child) { child.parentNode = this; this.children.unshift(child); return child; }
  remove() {
    if (this.parentNode) {
      const i = this.parentNode.children.indexOf(this);
      if (i >= 0) this.parentNode.children.splice(i, 1);
      this.parentNode = null;
    }
  }
  setAttribute(k, v) { this._attrs[k] = String(v); if (k === "class") this.className = String(v); }
  getAttribute(k) { return k in this._attrs ? this._attrs[k] : null; }
  hasAttribute(k) { return k in this._attrs; }
  addEventListener() {}
  focus() {}
  click() {}
  _walk(out) { for (const c of this.children) { out.push(c); c._walk(out); } return out; }
  querySelectorAll(sel) {
    const classes = String(sel).split(",")
      .map((s) => s.trim().replace(/^:scope\s*>\s*/, ""))
      .filter((s) => s.startsWith("."))
      .map((s) => s.slice(1).split(/[\s.:#\[]]/)[0]);
    if (!classes.length) return [];
    return this._walk([]).filter((el) => classes.some((c) => el.classList.contains(c)));
  }
  querySelector(sel) { const r = this.querySelectorAll(sel); return r.length ? r[0] : null; }
}
const __byId = {};
globalThis.document = {
  createElement: (t) => new FakeEl(t),
  getElementById: (id) => {
    if (!__byId[id]) { __byId[id] = new FakeEl("div"); __byId[id].id = id; }
    return __byId[id];
  },
  querySelector: () => null,
  querySelectorAll: () => [],
  addEventListener: () => {},
  body: new FakeEl("body"),
  activeElement: null,
};
try { globalThis.window = globalThis; } catch (e) { /* gjs module scope */ }
try { if (!globalThis.navigator) globalThis.navigator = { userAgent: "harness" }; } catch (e) {}
try { globalThis.location = { href: "http://127.0.0.1/", search: "", pathname: "/" }; } catch (e) {}
globalThis.fetch = async () => { throw new Error("no fetch in harness"); };
globalThis.WebSocket = function () {};
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "" });
globalThis.setInterval = () => 1;
globalThis.clearInterval = () => {};
globalThis.requestAnimationFrame = (fn) => { try { fn(); } catch (e) {} return 1; };
globalThis.matchMedia = () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} });
globalThis.ResizeObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
globalThis.IntersectionObserver = function () { return { observe: () => {}, disconnect: () => {} }; };
"##;

const HARNESS_DRIVER: &str = r##"
function __line(label, value) { console.log(label + "=" + value); }
const __list = document.getElementById("coordinator-chat-messages");
function __svc(text, cls) {
  const e = new FakeEl("div");
  e.className = cls;
  e.textContent = text;
  __list.appendChild(e);
}
// Scenario 1: a rendered .sv-* transcript must survive an optimistic send.
__svc("history one", "sv-user");
__svc("history two", "sv-assistant");
__svc("history three", "sv-user");
appendOptimisticChatMessage("TEST WIPE CHECK");
__line("PRESERVE_COUNT", __list.children.length);
__line("PRESERVE_TEXT", __list.children.map((c) => c.textContent).join("|"));
// Scenario 2: a sole legacy empty placeholder (and only that) is removed.
__list.children.slice().forEach((c) => c.remove());
const __empty = new FakeEl("p");
__empty.className = "sv-empty";
__empty.dataset.chatKey = "__empty__";
__empty.textContent = "No messages yet.";
__list.appendChild(__empty);
appendOptimisticChatMessage("second send");
__line("EMPTY_COUNT", __list.children.length);
__line("EMPTY_TEXT", __list.children.map((c) => c.textContent).join("|"));
"##;

fn run_harness() -> Option<String> {
    let app_js_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static/app.js");
    let app_js = std::fs::read_to_string(&app_js_path)
        .unwrap_or_else(|e| panic!("static/app.js should be readable ({e})"));
    let stripped = app_js
        .replace("\nmountChatShells();\n", "\n")
        .replace("\nwireEvents();\n", "\n")
        .replace("\nboot();\n", "\n");
    let script = format!("{HARNESS_STUB}\n{stripped}\n{HARNESS_DRIVER}\n");
    let path: PathBuf = std::env::temp_dir().join(format!(
        "opencode-board-optimistic-preserve-harness-{}.js",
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
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match run("gjs") {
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
                    eprintln!("skipping optimistic-preserve harness: neither `node` nor `gjs` found in PATH");
                    None
                }
                Err(e) => panic!("failed to spawn `gjs` for the harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the harness: {e}"),
    };
    let _ = std::fs::remove_file(&path);
    result
}

#[test]
fn optimistic_append_preserves_sv_transcript_and_drops_only_empty_placeholder() {
    let Some(output) = run_harness() else {
        eprintln!("skipping: neither node nor gjs available");
        return;
    };
    let line = |key: &str| -> String {
        // gjs prefixes console lines ("Gjs-Console-Message: <time>: KEY=…"),
        // so extract from the key onwards rather than comparing whole lines.
        let needle = format!("{key}=");
        let raw = output
            .lines()
            .find(|l| l.contains(&needle))
            .unwrap_or_else(|| panic!("harness output should contain {key}=, got:\n{output}"));
        raw[raw.find(&needle).expect("key present in matched line")..].to_owned()
    };

    // 3 existing .sv-* nodes + optimistic bubble + typing indicator.
    assert_eq!(
        line("PRESERVE_COUNT"),
        "PRESERVE_COUNT=5",
        "appendOptimisticChatMessage must keep every rendered transcript \
         node and add only the optimistic bubble + typing node; got:\n{output}"
    );
    let preserve_text = line("PRESERVE_TEXT");
    for needle in [
        "history one",
        "history two",
        "history three",
        "TEST WIPE CHECK",
        "Coordinator is thinking",
    ] {
        assert!(
            preserve_text.contains(needle),
            "transcript text {needle:?} should remain visible after the \
             optimistic append; got: {preserve_text}"
        );
    }

    assert_eq!(
        line("EMPTY_COUNT"),
        "EMPTY_COUNT=2",
        "with only the empty placeholder present, the append should leave \
         just the optimistic bubble + typing node; got:\n{output}"
    );
    let empty_text = line("EMPTY_TEXT");
    assert!(
        !empty_text.contains("No messages yet."),
        "the sole empty placeholder should be removed on send; got: {empty_text}"
    );
    assert!(
        empty_text.contains("second send"),
        "the optimistic bubble should carry the sent text; got: {empty_text}"
    );
}
