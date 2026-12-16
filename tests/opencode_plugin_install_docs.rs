//! Guard test for the agent-facing OpenCode plugin install instructions.
//!
//! The instructions in `docs/opencode-plugin-install.md` (linked from the
//! Quickstart in `README.md`) must let an agent or human with no prior
//! knowledge install, verify, update, uninstall, and troubleshoot the
//! optional `opencode-board` OpenCode plugin on the first try. These
//! assertions pin the executable facts — exact install specs, config
//! locations, verification commands, update/uninstall verbs, the two
//! operating modes, and the no-token-config rule — not prose style.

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

#[test]
fn install_doc_pins_exact_install_commands_and_config() {
    let doc = read_repo_file("docs/opencode-plugin-install.md");

    // Exact facts from the OPENCO-26 design: canary from main, pinned tag.
    for needle in [
        "opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'",
        "opencode plugin add 'github:fayaaz/opencode-board#plugin-v0.1.0::path:plugin'",
        "plugin-vX.Y.Z",
    ] {
        assert!(doc.contains(needle), "install doc must contain `{needle}`");
    }

    // Where the spec lives: global config (written by `plugin add`) vs a
    // project's own config; the local ./plugin path is dev-only.
    for needle in [
        "~/.config/opencode/opencode.json",
        ".opencode/opencode.json",
        "./plugin",
        "dev-only",
        "Restart OpenCode",
    ] {
        assert!(doc.contains(needle), "install doc must contain `{needle}`");
    }
}

#[test]
fn install_doc_states_prerequisites_and_the_two_modes() {
    let doc = read_repo_file("docs/opencode-plugin-install.md");

    // Prerequisites: OpenCode V2 only, and a board server that is already
    // running separately — the plugin never launches it.
    for needle in [
        "OpenCode V2",
        "V1",
        "Docker Compose",
        "cargo run",
        "does not launch",
        "separately running board server",
    ] {
        assert_contains_ci(&doc, needle, "install doc");
    }

    // The two modes, stated clearly: plugin + running server, vs plugin alone.
    for needle in ["two modes", "plugin alone", "board_status"] {
        assert_contains_ci(&doc, needle, "install doc");
    }

    // Native tools need a board-dispatch token: no token/password config.
    for needle in ["BOARD_TOKEN", "BOARD_URL", "no token", "dispatch"] {
        assert_contains_ci(&doc, needle, "install doc");
    }
}

#[test]
fn install_doc_covers_verification_update_uninstall_and_troubleshooting() {
    let doc = read_repo_file("docs/opencode-plugin-install.md");

    // Verification: plugin list shows the id, /board reports status, and a
    // board_* tool succeeds in a dispatched session.
    for needle in [
        "opencode plugin list",
        "opencode-board",
        "/board",
        "board_list_cards",
        "dispatched session",
    ] {
        assert!(doc.contains(needle), "install doc must contain `{needle}`");
    }

    // Update/uninstall: branch auto-checks daily, pinned needs an explicit
    // update, and removing the spec from config uninstalls/reverts.
    for needle in [
        "opencode plugin update",
        "opencode plugin remove",
        "every 24 hours",
        "pinned",
    ] {
        assert_contains_ci(&doc, needle, "install doc");
    }

    // Troubleshooting: V1 vs V2 / stale cache, unreachable server (BOARD_URL,
    // host networking), and the 401 path — cache cleared, fresh dispatch,
    // never ask the user for a token.
    for needle in [
        "stale cache",
        "could not reach board",
        "BOARD_URL",
        "host networking",
        "401",
        "expired or revoked",
        "cache is cleared",
        "fresh dispatch",
        "Never ask the user for a token",
    ] {
        assert_contains_ci(&doc, needle, "install doc");
    }
}

#[test]
fn install_doc_has_a_copy_paste_agent_snippet() {
    let doc = read_repo_file("docs/opencode-plugin-install.md");
    assert_contains_ci(&doc, "Copy-paste", "install doc");
    assert_contains_ci(&doc, "AGENTS.md", "install doc");
    // The snippet must be self-contained: it repeats the exact install spec.
    assert!(
        doc.matches("opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'")
            .count()
            >= 2,
        "install doc must repeat the exact install command inside the copy-paste snippet"
    );
}

#[test]
fn readme_quickstart_links_to_the_install_doc() {
    let readme = read_repo_file("README.md");

    assert!(
        readme.contains("docs/opencode-plugin-install.md"),
        "README.md must link to docs/opencode-plugin-install.md"
    );
    assert!(
        readme.contains("opencode plugin add 'github:fayaaz/opencode-board#main::path:plugin'"),
        "README.md plugin section must show the exact default install command"
    );
    assert_contains_ci(&readme, "does not launch", "README.md");

    // The link must live inside the Quickstart section (before the next
    // top-level heading), not only further down the page.
    let quickstart = readme
        .find("## Quickstart")
        .expect("README.md must have a Quickstart section");
    let link = readme
        .find("docs/opencode-plugin-install.md")
        .expect("README.md must link to the install doc");
    let after_quickstart = readme[quickstart..]
        .find("\n## ")
        .map(|offset| quickstart + offset)
        .expect("Quickstart must be followed by another section");
    assert!(
        quickstart < link && link < after_quickstart,
        "the install-doc link must appear inside the Quickstart section"
    );
}

#[test]
fn plugin_readme_and_agents_md_point_at_the_install_doc() {
    let plugin_readme = read_repo_file("plugin/README.md");
    assert!(
        plugin_readme.contains("docs/opencode-plugin-install.md"),
        "plugin/README.md must link to docs/opencode-plugin-install.md"
    );

    let agents_md = read_repo_file("AGENTS.md");
    assert_contains_ci(&agents_md, "docs/opencode-plugin-install.md", "AGENTS.md");
}

/// Slice Markdown from `heading` up to (excluding) `next`.
fn markdown_section<'a>(content: &'a str, heading: &str, next: &str) -> &'a str {
    let start = content
        .find(heading)
        .unwrap_or_else(|| panic!("install doc must contain `{heading}`"));
    let end = content[start..]
        .find(next)
        .map(|offset| start + offset)
        .unwrap_or_else(|| panic!("install doc must contain `{next}` after `{heading}`"));
    &content[start..end]
}

#[test]
fn install_doc_describes_session_shell_host_ops_without_stale_plugin_tool_claims() {
    for name in [
        "docs/opencode-plugin-install.md",
        "docs/opencode-plugin.md",
        "README.md",
        "AGENTS.md",
    ] {
        let content = read_repo_file(name);
        assert_contains_ci(&content, "board host-op", name);
        assert_contains_ci(&content, "session shell", name);
    }

    // The capability-boundary section is the operator's summary of how host
    // operations run. It must describe the session-shell `board host-op` path,
    // not the removed plugin prompt tool/callback flow.
    let doc = read_repo_file("docs/opencode-plugin-install.md");
    let boundary = markdown_section(
        &doc,
        "### Capability boundary (mountless control plane)",
        "## Prerequisites",
    );
    assert_contains_ci(
        boundary,
        "board host-op",
        "install doc capability-boundary section",
    );
    assert_contains_ci(
        boundary,
        "session shell",
        "install doc capability-boundary section",
    );
    for stale in [
        "board_run_host_operation",
        "host-operation bridge",
        "host-operation tool",
        "one-time callback",
        "fenced",
    ] {
        assert!(
            !boundary.to_ascii_lowercase().contains(&stale.to_ascii_lowercase()),
            "install doc capability-boundary section must not claim host operations use `{stale}`:\n{boundary}"
        );
    }

    // The troubleshooting entry likewise points at the host CLI/version gate,
    // never at a plugin tool update or callback token.
    let troubleshooting = markdown_section(
        &doc,
        "**Host operation fails",
        "## ",
    );
    assert_contains_ci(
        troubleshooting,
        "board host-op",
        "install doc host-operation troubleshooting entry",
    );
    assert_contains_ci(
        troubleshooting,
        "outdated",
        "install doc host-operation troubleshooting entry",
    );
    for stale in [
        "board_run_host_operation",
        "board-host-operation",
        "callback token",
        "/api/host-operations/",
    ] {
        assert!(
            !troubleshooting
                .to_ascii_lowercase()
                .contains(&stale.to_ascii_lowercase()),
            "host-operation troubleshooting must not say `{stale}`:\n{troubleshooting}"
        );
    }
}
