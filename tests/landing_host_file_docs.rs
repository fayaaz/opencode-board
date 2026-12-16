//! Guard test for the landing-guidance host file API documentation.
//!
//! Landing discovery and persistence now go through the host OpenCode V2
//! file API instead of container-side `std::fs` reads/writes. Operators and
//! contributors need the README and `AGENTS.md` to name the file API routes,
//! state the host service requirement, and document the one-time legacy
//! `.opencode/landing.md` import into `projects.settings_json`.

use std::path::Path;

fn repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn assert_contains_ci(content: &str, file: &str, needle: &str) {
    assert!(
        content
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "{file} must mention `{needle}`"
    );
}

fn assert_contains_any_ci(content: &str, file: &str, needles: &[&str]) {
    let lower = content.to_ascii_lowercase();
    assert!(
        needles
            .iter()
            .any(|needle| lower.contains(&needle.to_ascii_lowercase())),
        "{file} must mention one of {needles:?}"
    );
}

#[test]
fn readme_documents_host_file_api_for_landing_guidance() {
    let content = repo_file("README.md");

    // The landing guidance files are read/written via the host OpenCode file
    // API, naming both routes.
    for needle in [
        "/api/fs/read",
        "/api/experimental/fs/write",
        "file api",
        "AGENTS.md",
        ".opencode/landing.md",
        "docs/releasing.md",
        ".opencode/memory.md",
        "OpenCode V2",
        "host OpenCode",
    ] {
        assert_contains_ci(&content, "README.md", needle);
    }

    // Host requirement: the host service must expose the file API routes;
    // container-side project mounts are not required for landing guidance.
    assert_contains_any_ci(&content, "README.md", &["provide", "require", "expose"]);
    assert_contains_ci(&content, "README.md", "mount");
}

#[test]
fn agents_md_documents_host_file_api_transport_for_landing() {
    let content = repo_file("AGENTS.md");

    for needle in [
        "/api/fs/read",
        "/api/experimental/fs/write",
        "file api",
        "AGENTS.md",
        ".opencode/landing.md",
        "docs/releasing.md",
        ".opencode/memory.md",
        "OpenCode V2",
        "host OpenCode",
    ] {
        assert_contains_ci(&content, "AGENTS.md", needle);
    }

    // The architecture/proxy/landing guidance explains the host requirement.
    assert_contains_any_ci(&content, "AGENTS.md", &["provide", "require", "expose"]);
}

#[test]
fn agents_md_documents_legacy_landing_file_import() {
    let content = repo_file("AGENTS.md");
    let lower = content.to_ascii_lowercase();
    let compact = lower.split_whitespace().collect::<Vec<_>>().join(" ");

    // The one-time legacy import must be documented as a single flow:
    // main-checkout `.opencode/landing.md` -> `projects.settings_json`
    // (settings remain canonical). Assert the terms co-occur near an
    // `import*` mention rather than requiring an exact sentence.
    let mut found = false;
    for (idx, _) in compact.match_indices("import") {
        let start = compact[..idx]
            .char_indices()
            .rev()
            .nth(600)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let end = compact[idx..]
            .char_indices()
            .nth(600)
            .map(|(i, _)| idx + i)
            .unwrap_or(compact.len());
        let window = &compact[start..end];
        let has_file = window.contains(".opencode/landing.md");
        let has_settings = window.contains("projects.settings_json");
        let has_timing = ["one-time", "once", "first approval"]
            .iter()
            .any(|needle| window.contains(needle));
        if has_file && has_settings && has_timing {
            found = true;
            break;
        }
    }
    assert!(
        found,
        "AGENTS.md must document the one-time legacy import of \
         `.opencode/landing.md` into `projects.settings_json` \
         (settings remain canonical)"
    );
    assert_contains_ci(&content, "AGENTS.md", "legacy");
    assert_contains_ci(&content, "AGENTS.md", "canonical");
}
