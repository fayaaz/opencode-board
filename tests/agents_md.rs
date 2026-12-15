//! Guard test for the agent-facing `AGENTS.md` at the repository root.
//!
//! That file is the entry point an agent (human or automated) reads before
//! touching this codebase, so it must actually describe the architecture
//! and mandate the TDD workflow — a bare or stale stub would mislead every
//! future contributor. The assertions are deliberately about substantive
//! content (sections and key paths/flows), not exact wording.

use std::path::Path;

fn agents_md() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("AGENTS.md");
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("AGENTS.md must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "AGENTS.md must not be empty");
    content
}

fn assert_contains_ci(content: &str, needle: &str) {
    assert!(
        content
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "AGENTS.md must mention `{needle}`"
    );
}

#[test]
fn agents_md_describes_the_architecture() {
    let content = agents_md();

    // Core topology and components.
    for needle in [
        "architecture",
        "src/lib.rs",
        "src/main.rs",
        "static/",
        "migrations/",
        "tools/board",
        "SQLite",
        "Axum",
        "coordinator",
        "landing",
        "OpenCode",
    ] {
        assert_contains_ci(&content, needle);
    }
}

#[test]
fn agents_md_defines_the_landing_convention() {
    // This repo's AGENTS.md is the canonical example of the
    // convention the board follows on Approve: a clearly headed
    // landing section with the structured keys the board parses.
    // If those keys drift out of this file, landing this very
    // project would hard-fail as missing/ambiguous instructions.
    let content = agents_md();

    assert!(
        content.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with('#') && trimmed.to_ascii_lowercase().contains("landing")
        }),
        "AGENTS.md must have a clearly headed landing section (a heading containing \"Landing\")"
    );
    for needle in [
        "strategy:",
        "merge",
        "squash",
        "mark-done-only",
        "test-command:",
        "conflict-policy:",
        "update_project_settings",
        "projects.settings_json",
        "/api/projects/{id}/settings",
        ".opencode/landing.md",
        "needs-input",
        "rebase-ff",
    ] {
        assert_contains_ci(&content, needle);
    }
}

#[test]
fn agents_md_mandates_tdd() {
    let content = agents_md();

    // The TDD workflow must be explicit, not implied.
    for needle in [
        "TDD",
        "failing test",
        "red",
        "green",
        "refactor",
        "cargo test",
    ] {
        assert_contains_ci(&content, needle);
    }
}
