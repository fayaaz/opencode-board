//! Guard tests for the OPENCO-154 review-run lifecycle documentation.
//!
//! AI review runs now persist an owner + lease and are reconciled on startup
//! and on every coordinator tick: a board restart re-attaches a live reviewer
//! session, applies a persisted verdict, or finalizes a missing session as
//! needs_human/failed with an actionable reason, never overwriting a human
//! action. README.md (operators) and AGENTS.md (agents) must describe that
//! lifecycle, including migration `0033`.
//!
//! The assertions are about substantive content (behaviour words on the same
//! line), not prose style.

use std::path::Path;

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn assert_contains_ci(content: &str, needle: &str, what: &str) {
    assert!(
        content
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "{what} must mention `{needle}`"
    );
}

fn assert_any_ci(content: &str, needles: &[&str], what: &str) {
    let lower = content.to_ascii_lowercase();
    assert!(
        needles
            .iter()
            .any(|needle| lower.contains(&needle.to_ascii_lowercase())),
        "{what} must mention one of {needles:?}"
    );
}

/// Assert some single line mentions every needle: a behaviour described only
/// by scattered unrelated words elsewhere in the file does not count.
fn assert_line_mentions_all_ci(content: &str, needles: &[&str], what: &str) {
    let found = content.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        needles
            .iter()
            .all(|needle| lower.contains(&needle.to_ascii_lowercase()))
    });
    assert!(
        found,
        "{what} must describe {needles:?} together on one line"
    );
}

#[test]
fn readme_documents_review_run_lifecycle_and_restart_recovery() {
    let readme = read_repo_file("README.md");
    let what = "README.md's review documentation";

    // Reconciliation of the persisted review run (startup + periodic ticks).
    assert_line_mentions_all_ci(&readme, &["reconcil", "review"], what);
    // Restart recovery.
    assert_line_mentions_all_ci(&readme, &["restart", "review"], what);
    // Run ownership + lease.
    assert_any_ci(
        &readme,
        &[
            "review_owner",
            "lease_expires_at",
            "review lease",
            "run lease",
            "lease owner",
        ],
        what,
    );
    // Re-attach the live reviewer session or apply a persisted verdict.
    assert_any_ci(
        &readme,
        &[
            "re-attach",
            "reattach",
            "review_session_id",
            "verdict submission",
            "persisted verdict",
        ],
        what,
    );
}

#[test]
fn agents_md_lists_review_run_lease_migration_and_reconciliation() {
    let agents = read_repo_file("AGENTS.md");
    let what = "AGENTS.md";

    // Migration 0033 (review run owner + lease) belongs in the migration
    // summary alongside 0022-0032.
    assert_contains_ci(&agents, "0033", what);
    // The coordinator/review lifecycle must mention reconciling review runs.
    assert_contains_ci(&agents, "reconcil", what);
    assert_line_mentions_all_ci(&agents, &["reconcil", "review"], what);
    // The persisted run markers must be named.
    assert_any_ci(
        &agents,
        &["review_owner", "lease_expires_at", "review lease"],
        what,
    );
}
