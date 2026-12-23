//! Pure quick-view helpers in `static/app.js`.
//!
//! The quick-view helpers render ticket keys, an implementer/reviewer role
//! tree with model logos and a running glow directly on ticket cards (the
//! old "Now" strip is gone). The DOM-free decision helpers live between two
//! marker comments in `static/app.js`:
//!
//! ```text
//! // BEGIN quick-view-pure
//! ...pure functions...
//! // END quick-view-pure
//! ```
//!
//! This test extracts that block, appends assertions and executes the result
//! with `node` (falling back to `gjs` like `tests/js_syntax.rs`). It fails
//! loudly when the block is missing.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const BEGIN_MARKER: &str = "// BEGIN quick-view-pure";
const END_MARKER: &str = "// END quick-view-pure";

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn extract_pure_block(source: &str) -> String {
    let begin = source.find(BEGIN_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing the `{BEGIN_MARKER}` marker: the pure quick-view \
             block must exist in app.js, delimited by `{BEGIN_MARKER}` and `{END_MARKER}`"
        )
    });
    let body_start = begin + BEGIN_MARKER.len();
    let end = source[body_start..].find(END_MARKER).unwrap_or_else(|| {
        panic!(
            "static/app.js has `{BEGIN_MARKER}` but is missing the closing `{END_MARKER}` \
             marker"
        )
    });
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_quick_view_pure_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

#[test]
fn quick_view_pure_helpers_contract() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    let block = extract_pure_block(&source);

    // The helpers must be wired into the ticket-card indicator renderer
    // (renderCard / card indicator renderer), not just defined: definition +
    // at least one call site.
    for name in [
        "quickViewTicketKey(",
        "quickViewTree(",
        "modelLogoInfo(",
        "quickViewRoleLabel(",
        "quickViewMotionClass(",
    ] {
        let count = source.matches(name).count();
        assert!(
            count >= 2,
            "static/app.js must call {name} from the card indicator renderer \
             (definition + call site), found {count} occurrence(s)"
        );
    }
    assert!(
        !source.contains("renderBoardNowStrip") && !source.contains("board-now-strip"),
        "static/app.js should no longer render the removed in-play now strip"
    );

    let harness = format!("{block}\n{HARNESS_JS}\n");
    let harness_path = unique_harness_path();
    std::fs::write(&harness_path, &harness)
        .unwrap_or_else(|e| panic!("failed to write harness {}: {e}", harness_path.display()));

    let output = match Command::new("node").arg(&harness_path).output() {
        Ok(output) => output,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match Command::new("gjs").arg(&harness_path).output() {
                Ok(output) => output,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!(
                        "skipping quick_view_pure_helpers_contract: neither `node` nor `gjs` \
                         found in PATH"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the quick-view harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the quick-view harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("QUICK_VIEW_PURE_OK") {
        panic!(
            "quick-view harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }
    let _ = std::fs::remove_file(&harness_path);
}

const HARNESS_JS: &str = r#"
(function () {
  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) throw new Error(label + " expected " + e + " got " + a);
  }
  function assertTrue(value, label) {
    if (!value) throw new Error(label + " expected truthy got " + JSON.stringify(value));
  }

  // --- ticket key/slug -------------------------------------------------
  assertEq(quickViewTicketKey({ ticket_key: "OPENCO-156" }), "OPENCO-156", "ticket_key");
  assertEq(quickViewTicketKey({ ticketKey: "ABC-7" }), "ABC-7", "ticketKey alias");
  assertEq(quickViewTicketKey({ ticket_key: "  " }), "", "blank ticket key");
  assertEq(quickViewTicketKey({}), "", "no ticket key");
  assertEq(quickViewTicketKey(null), "", "null card");

  // --- model logos with graceful fallback ------------------------------
  var openai = modelLogoInfo("openai", "gpt-5");
  assertEq(openai.key, "openai", "known logo key");
  assertEq(openai.fallback, false, "known logo is not a fallback");
  assertTrue(typeof openai.label === "string" && openai.label.length > 0, "known logo label");
  assertTrue(typeof openai.svg === "string" && openai.svg.length > 0, "known logo svg");
  assertTrue(typeof openai.initials === "string" && openai.initials.length > 0, "known logo initials");

  assertEq(modelLogoInfo(" Anthropic ", "claude").key, "anthropic", "logo key is normalized");

  var unknown = modelLogoInfo("mystery-provider", "mystery-model");
  assertEq(unknown.fallback, true, "unknown provider is a fallback");
  assertEq(unknown.svg, "", "unknown provider has no svg");
  assertTrue(unknown.initials.length >= 1, "unknown provider still has initials");
  assertTrue(unknown.label.length > 0, "unknown provider still has a label");

  var none = modelLogoInfo(null, null);
  assertEq(none.fallback, true, "missing provider is a fallback");
  assertTrue(none.initials.length >= 1, "missing provider initials");

  // --- role labels -----------------------------------------------------
  assertEq(quickViewRoleLabel("implementer"), "Implementer", "implementer label");
  assertEq(quickViewRoleLabel("reviewer"), "Reviewer", "reviewer label");
  assertEq(quickViewRoleLabel("subagent"), "Subagent", "subagent label");
  assertEq(quickViewRoleLabel("other"), "Agent", "unknown role label");

  // --- running status --------------------------------------------------
  assertEq(quickViewNodeRunning({ running: true }), true, "running flag true");
  assertEq(quickViewNodeRunning({ running: false }), false, "running flag false");
  assertEq(quickViewNodeRunning({ status: "running" }), true, "status running");
  assertEq(quickViewNodeRunning({ status: "reviewing" }), true, "status reviewing");
  assertEq(quickViewNodeRunning({ status: "idle" }), false, "status idle");
  assertEq(quickViewNodeRunning(null), false, "null node");

  // --- motion / reduced motion ----------------------------------------
  assertEq(quickViewMotionClass(true, false), "running", "running with motion");
  assertEq(quickViewMotionClass(true, true), "running reduced-motion", "reduced motion");
  assertEq(quickViewMotionClass(false, false), "", "idle no class");
  assertEq(quickViewMotionClass(false, true), "", "idle reduced no class");

  // --- full tree from backend quick_view -------------------------------
  var card = {
    id: "card-1",
    session_id: "impl",
    quick_view: {
      ticket_key: "OPENCO-156",
      running: true,
      implementer: {
        id: "impl", role: "implementer", agent: "build",
        provider_id: "anthropic", model_id: "claude-sonnet-4", running: true
      },
      reviewer: {
        id: "rev", role: "reviewer", agent: "tdd-reviewer",
        provider_id: "openai", model_id: "gpt-5", running: false, status: "approved", round: 2
      },
      tree: [{
        id: "impl", parent_id: null, role: "implementer", agent: "build",
        provider_id: "anthropic", model_id: "claude-sonnet-4", running: true,
        children: [{
          id: "child", parent_id: "impl", role: "subagent", agent: "tdd-tester",
          provider_id: "deepseek", model_id: "deepseek-v4", running: true,
          children: [{
            id: "grand", parent_id: "child", role: "subagent", agent: "free-flint",
            provider_id: "qwen", model_id: "qwen3", running: false
          }]
        }]
      }]
    }
  };
  var tree = quickViewTree(card);
  assertEq(tree.length, 2, "implementer + reviewer roots");
  assertEq(tree[0].id, "impl", "implementer root");
  assertEq(tree[0].role, "implementer", "root role");
  assertEq(tree[0].children.length, 1, "one child");
  assertEq(tree[0].children[0].id, "child", "child id");
  assertEq(tree[0].children[0].running, true, "child running");
  assertEq(tree[0].children[0].logo.key, "deepseek", "child logo");
  assertEq(tree[0].children[0].children[0].id, "grand", "grandchild id");
  assertEq(tree[0].children[0].children[0].running, false, "grandchild idle");
  assertEq(tree[1].id, "rev", "reviewer root");
  assertEq(tree[1].role, "reviewer", "reviewer role");
  assertEq(tree[1].running, false, "idle reviewer not glowing");
  assertEq(tree[1].round, 2, "reviewer round");

  // --- legacy fallback from flat card fields ---------------------------
  var legacy = quickViewTree({
    id: "card-2",
    session_id: "impl2",
    agent_slug: "build",
    agent_provider_id: "anthropic",
    agent_model_id: "claude-sonnet-4",
    session_running: true,
    live_child_session_ids: ["c1", "c2"]
  });
  assertEq(legacy.length, 1, "legacy has only the implementer root");
  assertEq(legacy[0].id, "impl2", "legacy implementer id");
  assertEq(legacy[0].running, true, "legacy implementer running");
  assertEq(legacy[0].children.length, 2, "legacy children");
  assertEq(legacy[0].children[0].parent_id, "impl2", "legacy child parent link");
  assertEq(legacy[0].children[0].running, true, "live child running");
  assertEq(legacy[0].children[0].role, "subagent", "live child role");

  if (typeof print === "function") {
    print("QUICK_VIEW_PURE_OK");
  } else {
    console.log("QUICK_VIEW_PURE_OK");
  }
})();
"#;
