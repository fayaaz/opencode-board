//! Guard test for the OpenCode plugin design note.
//!
//! The note is the hand-off between research and implementation: a follow-up
//! ticket must be able to build, install, and scope the plugin without
//! re-deciding packaging. These assertions cover the executable parts of that
//! decision (package layout, exact install command, V2 API surface, deployment
//! invariants), not prose style.

use std::path::Path;

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

fn assert_contains_ci(content: &str, needle: &str) {
    assert!(
        content
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase()),
        "design note must mention `{needle}`"
    );
}

/// Slice a Markdown section: from `heading` up to (excluding) the next `next`
/// heading.
fn markdown_section<'a>(content: &'a str, heading: &str, next: &str) -> &'a str {
    let start = content
        .find(heading)
        .unwrap_or_else(|| panic!("must contain a `{heading}` heading"));
    let end = content[start..]
        .find(next)
        .map(|offset| start + offset)
        .unwrap_or_else(|| panic!("must contain a `{next}` heading after `{heading}`"));
    &content[start..end]
}

#[test]
fn plugin_design_note_pins_packaging_and_install() {
    let note = read_repo_file("docs/opencode-plugin.md");

    // The manifest/entrypoint shape an implementation ticket must create.
    for needle in [
        "plugin/package.json",
        "plugin/src/index.ts",
        "Plugin.define",
        "@opencode/plugin",
        "session.hook(\"prompt\")",
        "ctx.tool.transform",
        "ctx.command.transform",
        "ctx.skill.transform",
    ] {
        assert_contains_ci(&note, needle);
    }

    // Exact install specs: latest from main, and a pinned plugin release.
    assert!(
        note.contains("opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'"),
        "design note must contain the exact GitHub install command from main"
    );
    assert!(
        note.contains("github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin"),
        "design note must show a pinned plugin release install"
    );
    assert_contains_ci(&note, "plugin-v");
    assert_contains_ci(&note, "versioning");
}

#[test]
fn plugin_design_note_decides_scope_and_preserves_deployment() {
    let note = read_repo_file("docs/opencode-plugin.md");

    // Scope: server part and native board tools/commands/instructions, but no
    // board-server lifecycle management from inside OpenCode.
    for needle in [
        "board_list_cards",
        "board_get_card",
        "board_create_card",
        "board_update_card",
        "board_move_card",
        "board_comment_card",
        "board_assign_card",
        "does not launch",
        "server lifecycle",
        "thin",
        "per-card",
        "token",
        "Open questions",
    ] {
        assert_contains_ci(&note, needle);
    }

    // Deployment invariants that must stay untouched.
    for needle in [
        "Cargo",
        "Docker",
        "host networking",
        "identity mount",
        "static/",
        "migrations/",
        "security invariant",
    ] {
        assert_contains_ci(&note, needle);
    }
}

#[test]
fn readme_links_to_the_plugin_design_note() {
    let readme = read_repo_file("README.md");
    assert!(
        readme.contains("docs/opencode-plugin.md"),
        "README.md must link to docs/opencode-plugin.md"
    );
}

#[test]
fn plugin_docs_document_the_release_process_and_rollback() {
    let note = read_repo_file("docs/opencode-plugin.md");

    // A maintainer must be able to cut, verify, and roll back a plugin
    // release from this note alone. The plugin's tag/version is its own
    // source of truth and independent of the Rust release workflow.
    for needle in [
        "Release process",
        "plugin/package.json",
        "plugin-vX.Y.Z",
        "must match",
        "release.yml",
        "independent",
        "@opencode/plugin",
        "^2.5.1",
        "Rollback",
        "re-pin",
        "bun test plugin",
        "tsc --noEmit",
    ] {
        assert_contains_ci(&note, needle);
    }
}

#[test]
fn plugin_readme_covers_install_tests_and_sdk_compatibility() {
    let readme = read_repo_file("plugin/README.md");

    for needle in [
        "opencode plugin add",
        "plugin-v0.1.0",
        "bun test plugin",
        "bun run typecheck",
        "compatibility",
        "2.5.1",
        "re-pin",
    ] {
        assert_contains_ci(&readme, needle);
    }
}

#[test]
fn readme_describes_the_shipped_plugin_and_how_to_test_it() {
    let readme = read_repo_file("README.md");

    assert!(
        readme.contains("opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'"),
        "README.md must show the implemented plugin's install command"
    );
    assert_contains_ci(&readme, "bun test plugin");
    assert!(
        !readme.contains("Implementation is a follow-up ticket"),
        "README.md must not describe the shipped plugin as a future ticket"
    );
}

#[test]
fn plugin_docs_state_the_supported_sdk_window_and_widening_gate() {
    let readme = read_repo_file("plugin/README.md");

    // README must state the supported window and the widening gate.
    for needle in [
        "supported window",
        "latest tested",
        "CI coverage",
        "float on",
        "2.5.1",
        "v2.4.5",
    ] {
        assert_contains_ci(&readme, needle);
    }

    let note = read_repo_file("docs/opencode-plugin.md");

    // §5 (versioning) must state the CI-coverage widening gate.
    assert_contains_ci(markdown_section(&note, "## 5.", "## 6."), "ci coverage");

    // §8 (open questions) must stay consistent with the same gate.
    assert_contains_ci(markdown_section(&note, "## 8.", "## 9."), "ci coverage");
}

/// Collapse whitespace and lower-case, so phrases wrapped across Markdown
/// lines still match. Test-only helper for the coherent-docs guard below.
fn normalized_lower(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn assert_doc_not_contains_ci(doc_name: &str, content: &str, needle: &str) {
    assert!(
        !normalized_lower(content).contains(&normalized_lower(needle)),
        "{doc_name} must not contain the stale claim `{needle}`"
    );
}

#[test]
fn plugin_docs_document_native_attachment_and_wait_tools_coherently() {
    let docs: [(&str, String); 4] = [
        (
            "docs/opencode-plugin.md",
            read_repo_file("docs/opencode-plugin.md"),
        ),
        (
            "docs/opencode-plugin-install.md",
            read_repo_file("docs/opencode-plugin-install.md"),
        ),
        ("README.md", read_repo_file("README.md")),
        ("plugin/README.md", read_repo_file("plugin/README.md")),
    ];

    // Every shipped-scope doc must mention the native attachment tools and
    // board_wait (now case-insensitively, via the normalized text).
    for (doc_name, content) in &docs {
        for needle in [
            "board_list_attachments",
            "board_upload_attachment",
            "board_download_attachment",
            "board_wait",
        ] {
            assert!(
                normalized_lower(content).contains(&normalized_lower(needle)),
                "{doc_name} must mention `{needle}`"
            );
        }
    }

    // The working-directory decision must be documented in the design note
    // and the package README: relative paths resolve against the session
    // working directory, never/not the OpenCode server process cwd, and the
    // CLI remains the fallback.
    for (doc_name, content) in docs
        .iter()
        .filter(|(name, _)| *name == "docs/opencode-plugin.md" || *name == "plugin/README.md")
    {
        let normalized = normalized_lower(content);
        assert!(
            normalized.contains("session's working directory")
                || normalized.contains("session working directory"),
            "{doc_name} must document resolving relative paths against the session working directory"
        );
        assert!(
            (normalized.contains("never") && normalized.contains("opencode server process cwd"))
                || normalized.contains("not the opencode server process cwd"),
            "{doc_name} must state paths never resolve against the OpenCode server process cwd"
        );
        assert!(
            normalized.contains("cli remains the fallback"),
            "{doc_name} must state the CLI remains the fallback"
        );
    }

    // Stale claims from before the attachment/wait tools landed must be gone.
    let note = docs
        .iter()
        .find(|(name, _)| *name == "docs/opencode-plugin.md")
        .map(|(_, content)| content)
        .expect("design note loaded above");
    assert_doc_not_contains_ci("docs/opencode-plugin.md", note, "eight tools");

    for stale_doc in ["docs/opencode-plugin-install.md", "README.md"] {
        let content = docs
            .iter()
            .find(|(name, _)| *name == stale_doc)
            .map(|(_, content)| content)
            .expect("doc loaded above");
        assert_doc_not_contains_ci(stale_doc, content, "CLI-only");
        assert_doc_not_contains_ci(stale_doc, content, "only v1 path");
    }
}

#[test]
fn plugin_docs_describe_deterministic_host_ops_via_session_shell() {
    let note = read_repo_file("docs/opencode-plugin.md");
    let section = markdown_section(
        &note,
        "### Host operations (`board host-op` via session shell API)",
        "### Non-goals (explicit)",
    );

    for needle in [
        "board host-op <operation> --args-json",
        "OpenCode session shell API",
        "structured JSON",
        "no model prompt",
        "no callback route",
        "fail closed",
        "timeout",
        "opaque",
    ] {
        assert_contains_ci(section, needle);
    }

    // Historical migration notes may mention the removed tool/route, but the
    // operative host-operation section must not describe them as live flow.
    assert_doc_not_contains_ci(
        "docs/opencode-plugin.md host-operations section",
        section,
        "board_run_host_operation tool executes",
    );
    assert_doc_not_contains_ci(
        "docs/opencode-plugin.md host-operations section",
        section,
        "board-host-operation prompt block",
    );
}
