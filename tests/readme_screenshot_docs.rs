//! Guard test for the operator-facing README screenshot and the current
//! feature documentation. The README is the entry point a new user reads
//! before running the board, so it must show what the board looks like and
//! must not drift from the implemented project-settings, dispatch, agent,
//! env-var, and Makefile behaviour.

use std::path::Path;

fn readme() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("README.md must exist at {}: {e}", path.display()))
}

fn assert_readme_contains(content: &str, needle: &str) {
    assert!(
        content.contains(needle),
        "README.md must document `{needle}`"
    );
}

#[test]
fn readme_embeds_screenshot_near_top_and_png_is_a_real_desktop_capture() {
    let content = readme();

    // Embedded near the top (before the Architecture section), with alt
    // text and a relative path so GitHub renders it from the repo.
    let image_at = content
        .find("![")
        .expect("README.md must embed a screenshot image");
    let architecture_at = content
        .find("## Architecture")
        .expect("README.md must keep its Architecture section");
    assert!(
        image_at < architecture_at,
        "screenshot must be embedded near the top, before ## Architecture"
    );
    let image_line = content[image_at..]
        .lines()
        .next()
        .expect("screenshot line present");
    assert!(
        image_line.starts_with("![") && image_line.contains("]("),
        "screenshot embed must be Markdown image syntax, got: {image_line}"
    );
    let alt = image_line
        .split('[')
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .unwrap_or_default();
    assert!(
        alt.len() >= 20,
        "screenshot alt text must describe the board, got: {alt:?}"
    );
    assert!(
        image_line.contains("](docs/screenshot.png)"),
        "screenshot must use the relative path docs/screenshot.png, got: {image_line}"
    );

    // The committed file is a real PNG at a sensible desktop resolution,
    // not a placeholder or a tiny thumbnail.
    let png_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/screenshot.png");
    let bytes = std::fs::read(&png_path)
        .unwrap_or_else(|e| panic!("{} must exist: {e}", png_path.display()));
    assert!(
        bytes.len() >= 30_000,
        "docs/screenshot.png looks like a placeholder ({} bytes)",
        bytes.len()
    );
    assert_eq!(
        &bytes[0..8],
        b"\x89PNG\r\n\x1a\n",
        "docs/screenshot.png must be a PNG file"
    );
    // IHDR width/height are big-endian u32s at offsets 16 and 20.
    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("width bytes"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("height bytes"));
    assert!(
        width >= 1200 && height >= 700,
        "screenshot must be a desktop-resolution capture, got {width}x{height}"
    );
}

#[test]
fn readme_documents_project_settings_hooks_and_onboarding() {
    let content = readme();
    for needle in [
        "ticket_start",
        "pre_landing_command",
        // The pre-dispatch topic, documented truthfully: structured
        // ticket_start preparation at dispatch, no freeform shell hook.
        "pre-dispatch",
        "workflow-setup",
        "landing-setup",
        "review_setup",
        "hybrid",
        // First-run prompts: first Ready ticket and first Review card.
        "first Ready ticket",
        "First-review",
        "Use defaults",
    ] {
        assert_readme_contains(&content, needle);
    }
}

#[test]
fn readme_documents_default_agent_and_tdd_agent_configuration() {
    let content = readme();
    for needle in [
        "built-in `build` agent",
        "Pinned agent",
        // Default-agent selection is documented as one clear rule.
        "Default agent selection",
        // TDD agents are ordinary file-defined agents under this name.
        "tdd-tester",
        ".opencode/agents/tdd-tester.md",
    ] {
        assert_readme_contains(&content, needle);
    }
}

#[test]
fn readme_documents_current_env_and_makefile_targets() {
    let content = readme();
    for needle in [
        "ACCEPTANCE_TIMEOUT_SECS",
        "CHAT_REPLY_TIMEOUT_SECS",
        "make fmt",
        "make check",
        "make docker-build",
        "make logs",
        "make ps",
        "make help",
    ] {
        assert_readme_contains(&content, needle);
    }
}

#[test]
fn readme_does_not_claim_the_board_writes_agent_files() {
    let content = readme();
    assert!(
        !content.contains("(written by the board)"),
        "README.md must not claim agent files are written by the board \
         (agents are file-defined only; the board never writes them)"
    );
}
