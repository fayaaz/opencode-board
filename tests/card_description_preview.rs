//! Card-face descriptions are a short preview, not the whole saved Markdown.
//!
//! Contract pinned by these tests (RED for the card-face preview feature):
//!
//! - A DOM-free pure helper `cardDescriptionPreview(markdown)` in
//!   `static/app.js`, delimited by `// BEGIN card-description-preview-pure`
//!   and `// END card-description-preview-pure` (the node/gjs-extractable
//!   block pattern used by `tests/board_sorting.rs` /
//!   `tests/open_in_opencode_ui.rs`), returns a shortened Markdown preview:
//!   short descriptions pass through unchanged (no ellipsis); long
//!   descriptions are bounded to at most 300 characters including the
//!   ellipsis and end with a clean ellipsis (`…` or `...`); long unbroken
//!   words, code spans and fenced code never blow that bound; a preview cut
//!   inside a fenced code block or a code span leaves balanced fences/backticks
//!   so it still renders validly through `markdownLite`; and text/Markdown
//!   beyond the preview is never shown.
//! - `renderCard` renders `markdownLite(cardDescriptionPreview(card.description))`
//!   (directly or via a variable), never the raw full `card.description`,
//!   so the preview is HTML-escaped by `markdownLite` first.
//! - The drawer is unchanged: it still binds the complete
//!   `card.description` into `#drawer-description`, the drawer preview
//!   still renders the full textarea Markdown, and saving still posts the
//!   full textarea value (storage/API untouched).
//! - Existing card-face behaviours survive in `renderCard`: checklist and
//!   attachment badges, `dragstart`/`dragend` handling, and the
//!   all-projects drag-disabled notice.
//! - CSS: `.card-description` wraps long words/code and clamps to a few
//!   lines (`-webkit-line-clamp` + `overflow: hidden`), keeping card faces
//!   compact even if a preview renders taller than expected.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use opencode_board::{build_app, Config};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;
use uuid::Uuid;

const BEGIN_MARKER: &str = "// BEGIN card-description-preview-pure";
const END_MARKER: &str = "// END card-description-preview-pure";
const MARKDOWN_BEGIN_MARKER: &str = "// chat-pure:markdown:start";
const MARKDOWN_END_MARKER: &str = "// chat-pure:markdown:end";

fn temp_database_url() -> String {
    let path = std::env::temp_dir().join(format!(
        "opencode-board-card-description-preview-{}.sqlite",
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

fn assert_contains_all(context: &str, body: &str, needles: &[&str]) {
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !body.contains(needle))
        .collect();
    assert!(
        missing.is_empty(),
        "{context} should contain all substrings; missing: {missing:?}"
    );
}

/// The body of `function <name>(` up to the next top-level function.
fn function_source<'a>(js: &'a str, name: &str) -> &'a str {
    let needle = format!("function {name}(");
    let start = js
        .find(&needle)
        .unwrap_or_else(|| panic!("app.js should define {name}"));
    let rest = &js[start..];
    let end = rest[1..]
        .find("\nfunction ")
        .map(|offset| offset + 1)
        .unwrap_or(rest.len());
    &rest[..end]
}

fn app_js_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("static/app.js")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extract the text between two marker comments, failing loudly (like
/// `tests/board_sorting.rs`) when the block is missing.
fn extract_marked_block(source: &str, begin_marker: &str, end_marker: &str, label: &str) -> String {
    let begin = source.find(begin_marker).unwrap_or_else(|| {
        panic!(
            "static/app.js is missing `{begin_marker}`: {label} must be delimited by \
             `{begin_marker}` and `{end_marker}` so it can be extracted and run under node/gjs"
        )
    });
    let body_start = begin + begin_marker.len();
    let end = source[body_start..].find(end_marker).unwrap_or_else(|| {
        panic!("static/app.js has `{begin_marker}` but no `{end_marker}` for {label}")
    });
    source[body_start..body_start + end].to_string()
}

fn unique_harness_path() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is before the unix epoch")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "opencode_board_card_description_preview_{}_{}.js",
        std::process::id(),
        nanos
    ))
}

// ---------------------------------------------------------------------------
// Pure preview helper, executed under node (falling back to gjs) exactly
// like `tests/stream_logic.rs`: extract the marked pure block, append the
// already-DOM-free `markdownLite` block plus a DOM-free harness.
// ---------------------------------------------------------------------------

#[test]
fn card_description_preview_pure_contract() {
    let path = app_js_path();
    assert!(
        path.is_file(),
        "static/app.js not found at {}",
        path.display()
    );
    let source = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));

    let preview_block = extract_marked_block(
        &source,
        BEGIN_MARKER,
        END_MARKER,
        "the cardDescriptionPreview helper",
    );
    let markdown_block = extract_marked_block(
        &source,
        MARKDOWN_BEGIN_MARKER,
        MARKDOWN_END_MARKER,
        "the markdownLite renderer",
    );
    let harness =
        format!("{ESCAPE_HTML_STUB_JS}\n{markdown_block}\n{preview_block}\n{HARNESS_JS}\n");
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
                        "skipping card_description_preview_pure_contract: neither `node` nor \
                         `gjs` found in PATH, so the preview harness cannot be executed"
                    );
                    let _ = std::fs::remove_file(&harness_path);
                    return;
                }
                Err(e) => panic!("failed to spawn `gjs` for the preview harness: {e}"),
            }
        }
        Err(e) => panic!("failed to spawn `node` for the preview harness: {e}"),
    };

    let stdout = lossy(&output.stdout);
    let stderr = lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("CARD_DESCRIPTION_PREVIEW_OK") {
        panic!(
            "card-description preview harness failed (status: {}):\nharness: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            harness_path.display(),
            stdout,
            stderr
        );
    }
    let _ = std::fs::remove_file(&harness_path);
}

/// `escapeHtml` extracted verbatim from `static/app.js` (it lives outside the
/// `chat-pure:markdown` block `markdownLite` needs), so the harness can run
/// `markdownLite` without a DOM.
const ESCAPE_HTML_STUB_JS: &str = r#"
function escapeHtml(value) {
  return String(value == null ? "" : value)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}
"#;

/// Assertions for the preview contract, appended to the extracted pure block
/// and the `markdownLite` block. Kept DOM-free and compatible with both node
/// and gjs.
const HARNESS_JS: &str = r##"
(function () {
  function assertTrue(value, label) {
    if (!value) {
      throw new Error(label + " expected truthy got " + JSON.stringify(value));
    }
  }

  function assertEq(actual, expected, label) {
    var a = JSON.stringify(actual);
    var e = JSON.stringify(expected);
    if (a !== e) {
      throw new Error(label + " expected " + e + " got " + a);
    }
  }

  function countOccurrences(haystack, needle) {
    var count = 0;
    var from = 0;
    while (from < haystack.length) {
      var at = haystack.indexOf(needle, from);
      if (at === -1) break;
      count += 1;
      from = at + needle.length;
    }
    return count;
  }

  function hasEllipsis(text) {
    return text.indexOf("\u2026") !== -1 || text.indexOf("...") !== -1;
  }

  function endsWithEllipsis(text) {
    var trimmed = String(text).replace(/\s+$/, "");
    return trimmed.slice(-1) === "\u2026" || trimmed.slice(-3) === "...";
  }

  assertTrue(
    typeof cardDescriptionPreview === "function",
    "cardDescriptionPreview is a function"
  );

  // Short descriptions pass through unchanged, with no ellipsis added.
  assertEq(cardDescriptionPreview(""), "", "empty description");
  assertEq(
    cardDescriptionPreview("Short **description**."),
    "Short **description**.",
    "short markdown passes through unchanged"
  );
  var short150 = "word ".repeat(30).replace(/\s+$/, "");
  assertEq(short150.length, 149, "short fixture is ~150 chars");
  assertEq(
    cardDescriptionPreview(short150),
    short150,
    "short (~150 chars) description is unchanged"
  );
  assertTrue(
    !hasEllipsis(cardDescriptionPreview(short150)),
    "short preview has no ellipsis"
  );

  // Long plain text: bounded, clean ellipsis, tail beyond the preview gone.
  var longPlain = "Start marker. " + "filler word ".repeat(200) + " TAIL_SECRET_MARKER";
  var plainPreview = cardDescriptionPreview(longPlain);
  assertTrue(
    plainPreview.length <= 300,
    "long plain preview is bounded to 300 chars including ellipsis, got " + plainPreview.length
  );
  assertTrue(
    plainPreview.length < longPlain.length,
    "long plain preview is shorter than the source"
  );
  assertTrue(
    endsWithEllipsis(plainPreview),
    "long plain preview ends with a clean ellipsis, got tail " +
      JSON.stringify(plainPreview.slice(-20))
  );
  assertTrue(
    plainPreview.indexOf("Start marker.") === 0,
    "long plain preview keeps the start of the description"
  );
  assertTrue(
    plainPreview.indexOf("TAIL_SECRET_MARKER") === -1,
    "long plain preview omits text beyond the preview"
  );
  assertTrue(
    markdownLite(plainPreview).indexOf("TAIL_SECRET_MARKER") === -1,
    "rendered long plain preview omits the tail"
  );

  // One very long unbroken word still respects the bound.
  var longWord = "a".repeat(1000) + " TAIL_SECRET_WORD";
  var wordPreview = cardDescriptionPreview(longWord);
  assertTrue(
    wordPreview.length <= 300,
    "long unbroken word preview is bounded to 300 chars, got " + wordPreview.length
  );
  assertTrue(
    endsWithEllipsis(wordPreview),
    "long unbroken word preview ends with a clean ellipsis"
  );
  assertTrue(
    wordPreview.indexOf("TAIL_SECRET_WORD") === -1,
    "long unbroken word preview omits the tail"
  );

  // A long code span: bounded, no dangling single backtick, tail gone.
  var codeSpan = "`" + "b".repeat(1000) + "` TAIL_SECRET_CODE_SPAN";
  var spanPreview = cardDescriptionPreview(codeSpan);
  assertTrue(
    spanPreview.length <= 300,
    "long code span preview is bounded to 300 chars, got " + spanPreview.length
  );
  assertTrue(
    countOccurrences(spanPreview, "`") % 2 === 0,
    "code span preview leaves balanced backticks, got " + JSON.stringify(spanPreview.slice(-20))
  );
  assertTrue(hasEllipsis(spanPreview), "long code span preview carries an ellipsis");
  assertTrue(
    spanPreview.indexOf("TAIL_SECRET_CODE_SPAN") === -1,
    "long code span preview omits the tail"
  );

  // Regression: truncation landing right at the end of a complete inline
  // code span must not let the word-boundary backtrack strip the closing
  // backtick and leave a stray unmatched backtick (e.g. ending "`some\u2026").
  var boundaryInput = "x ".repeat(144) + "`some code`" + " more words\u2026";
  var boundaryPreview = cardDescriptionPreview(boundaryInput);
  assertTrue(
    boundaryPreview.length <= 300,
    "code-span boundary preview is bounded to 300 chars, got " + boundaryPreview.length
  );
  assertTrue(
    endsWithEllipsis(boundaryPreview),
    "code-span boundary preview ends with a clean ellipsis, got tail " +
      JSON.stringify(boundaryPreview.slice(-20))
  );
  assertTrue(
    countOccurrences(boundaryPreview, "`") % 2 === 0,
    "code-span boundary preview leaves balanced backticks (no stray unmatched " +
      "backtick), got count " +
      countOccurrences(boundaryPreview, "`") +
      " in tail " +
      JSON.stringify(boundaryPreview.slice(-20))
  );
  assertTrue(
    boundaryPreview.indexOf("more words") === -1,
    "code-span boundary preview omits text beyond the preview"
  );

  // A fenced code block cut by truncation must not stay unclosed: an even
  // number of fence markers renders validly through markdownLite.
  var fenced = "Intro\n\n```js\n" + "x".repeat(1000) + "\n```\nTAIL_SECRET_FENCE";
  var fencePreview = cardDescriptionPreview(fenced);
  assertTrue(
    fencePreview.length <= 300,
    "fenced code preview is bounded to 300 chars including any closing fence, got " +
      fencePreview.length
  );
  assertTrue(
    countOccurrences(fencePreview, "```") % 2 === 0,
    "fenced code preview leaves balanced fences (no unclosed block), got " +
      JSON.stringify(fencePreview.slice(-30))
  );
  assertTrue(hasEllipsis(fencePreview), "fenced code preview carries an ellipsis");
  assertTrue(
    fencePreview.indexOf("TAIL_SECRET_FENCE") === -1,
    "fenced code preview omits the tail"
  );
  assertTrue(
    markdownLite(fencePreview).indexOf("TAIL_SECRET_FENCE") === -1,
    "rendered fenced code preview omits the tail"
  );

  // Markdown structure at the start still renders; Markdown beyond the
  // preview (later list items, bold tail) is not shown on the card face.
  var mdLong =
    "# Heading start\n\n- [ ] first task " +
    "detail ".repeat(80) +
    "\n- [ ] second task TAIL_SECRET_MD **TAIL_BOLD**";
  var mdPreview = cardDescriptionPreview(mdLong);
  assertTrue(
    mdPreview.length <= 300,
    "markdown preview is bounded to 300 chars, got " + mdPreview.length
  );
  assertTrue(hasEllipsis(mdPreview), "markdown preview carries an ellipsis");
  assertTrue(
    mdPreview.indexOf("TAIL_SECRET_MD") === -1 && mdPreview.indexOf("TAIL_BOLD") === -1,
    "markdown preview omits markdown/text beyond the preview"
  );
  var mdHtml = markdownLite(mdPreview);
  assertTrue(
    mdHtml.indexOf("<h4>") !== -1,
    "markdown preview heading still renders through markdownLite: " + mdHtml
  );
  assertTrue(
    mdHtml.indexOf("TAIL_SECRET_MD") === -1 && mdHtml.indexOf("TAIL_BOLD") === -1,
    "rendered markdown preview omits the tail"
  );

  // HTML in the description is escaped by markdownLite, never live markup,
  // even after preview truncation.
  var payload =
    "<script>alert(1)</script> <img src=x onerror=\"alert(2)\"> " + "word ".repeat(200);
  var payloadPreview = cardDescriptionPreview(payload);
  assertTrue(
    payloadPreview.length <= 300,
    "html payload preview is bounded to 300 chars, got " + payloadPreview.length
  );
  var payloadHtml = markdownLite(payloadPreview);
  assertTrue(
    payloadHtml.indexOf("<script") === -1,
    "preview must not render a live script tag: " + payloadHtml
  );
  assertTrue(
    payloadHtml.indexOf("<img") === -1,
    "preview must not render a live img tag: " + payloadHtml
  );
  assertTrue(
    payloadHtml.indexOf("&lt;script&gt;") !== -1,
    "script payload is escaped text in the rendered preview: " + payloadHtml
  );

  if (typeof print === "function") {
    print("CARD_DESCRIPTION_PREVIEW_OK");
  } else {
    console.log("CARD_DESCRIPTION_PREVIEW_OK");
  }
})();
"##;

// ---------------------------------------------------------------------------
// Embedded-assets contract: renderCard, drawer, badges/drag, CSS.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn render_card_uses_markdown_preview_not_full_description() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let render_card = function_source(&js, "renderCard");

    assert!(
        js.contains("function cardDescriptionPreview("),
        "app.js should define the pure cardDescriptionPreview helper"
    );
    assert_contains_all(
        "renderCard",
        render_card,
        &["cardDescriptionPreview(card.description)", "markdownLite("],
    );
    assert!(
        !render_card.contains("markdownLite(card.description)"),
        "renderCard must render the truncated preview through markdownLite, \
         not the raw full card.description:\n{render_card}"
    );
    assert!(
        !render_card.contains("textContent = card.description"),
        "renderCard must not show the description as raw text:\n{render_card}"
    );
}

#[tokio::test]
async fn card_face_badges_and_drag_behaviour_remain_in_render_card() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;
    let render_card = function_source(&js, "renderCard");

    assert_contains_all(
        "renderCard",
        render_card,
        &[
            // Checklist progress badge.
            "cardChecklistProgress(card)",
            "checklist-progress",
            // Attachment count badge.
            "attachment-badge",
            "attachment-count-badge",
            // Drag source handling.
            "el.addEventListener(\"dragstart\"",
            "el.addEventListener(\"dragend\"",
            // All-projects view: dragging disabled + notice.
            "drag-disabled",
            "Dragging is disabled in the All projects view",
        ],
    );
}

#[tokio::test]
async fn drawer_still_binds_and_previews_full_description() {
    let app = test_app().await;
    let js = get_ok_text(app, "/app.js").await;

    // Opening a card binds the complete saved description into the textarea…
    assert!(
        js.contains("$(\"drawer-description\").value = card.description || \"\";"),
        "the drawer should still bind the full card.description"
    );
    // …the drawer preview renders the full textarea markdown (no preview
    // truncation)…
    let preview_source = function_source(&js, "renderDescriptionPreview");
    assert!(
        preview_source.contains("textarea.value"),
        "renderDescriptionPreview should read the full textarea value:\n{preview_source}"
    );
    assert!(
        preview_source.contains("markdownLite(markdown"),
        "renderDescriptionPreview should render the full markdown:\n{preview_source}"
    );
    assert!(
        !preview_source.contains("cardDescriptionPreview"),
        "the drawer preview must not truncate with cardDescriptionPreview:\n{preview_source}"
    );
    // …and saving still posts the full textarea value, so storage/API are
    // unchanged by the card-face preview.
    assert!(
        js.contains("description: $(\"drawer-description\").value"),
        "saving a card should still post the full drawer textarea value"
    );
}

#[tokio::test]
async fn card_description_css_clamps_and_wraps_long_preview() {
    let app = test_app().await;
    let css = get_ok_text(app, "/style.css").await;

    let start = css
        .find(".card-description {")
        .expect("style.css should define a .card-description rule");
    let rest = &css[start..];
    let open = rest.find('{').expect(".card-description rule should open");
    let close = rest[open..]
        .find('}')
        .map(|offset| offset + open)
        .expect(".card-description rule should close");
    let block = &rest[..=close];

    assert_contains_all(
        ".card-description rule",
        block,
        &[
            // Clamp the card face to a few lines…
            "-webkit-line-clamp:",
            "display: -webkit-box",
            "-webkit-box-orient: vertical",
            "overflow: hidden",
        ],
    );
    assert!(
        block.contains("overflow-wrap:") || block.contains("word-break:"),
        ".card-description should wrap long words/code (overflow-wrap/word-break):\n{block}"
    );
}
