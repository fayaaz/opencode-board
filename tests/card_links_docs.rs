//! Guard tests for the card-links documentation.
//!
//! The card-links feature shipped across the backend (`card_links` table,
//! migration `0034`, the `/api/cards/{id}/links` routes), the `board` CLI
//! (`board links` / `board link` / `board unlink`), the host plugin tools
//! (`board_list_links` / `board_create_link` / `board_delete_link`), the
//! coordinator snapshot / dispatch prompt and board-actions
//! (`link_cards` / `unlink_cards`), and the card drawer UI. Per AGENTS.md
//! §7/§10 the docs must be updated test-first alongside the behaviour, so
//! these guards read the repo docs at `CARGO_MANIFEST_DIR` and assert they
//! actually cover the shipped feature.
//!
//! The assertions target durable identifiers and concepts (route shapes,
//! command/tool/action names, the migration/table names, and a few
//! concept phrases with accepted variants), not line numbers or exact
//! prose. Pattern follows `tests/agents_md.rs` and
//! `tests/opencode_plugin_docs.rs` (including its stale-claim guards);
//! the plugin-doc tool list is checked inside its real
//! `### What it exposes` section so the parameters must sit with the
//! tools they belong to. `plugin/src/skill.ts` is read as raw text: the
//! `BOARD_SKILL_CONTENT` template literal there escapes backticks, but
//! the asserted substrings carry no backticks, so raw-text matching finds
//! exactly what the Bun skill tests (`plugin/tests/commands-skill.test.ts`,
//! which import `BOARD_SKILL_CONTENT`) see at runtime.

use std::path::Path;

fn read_repo_file(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

/// Collapse whitespace and lower-case, so phrases wrapped across Markdown
/// lines still match (same helper as `tests/opencode_plugin_docs.rs`).
fn normalized_lower(content: &str) -> String {
    content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn assert_contains_ci(content: &str, needle: &str, doc: &str) {
    assert!(
        normalized_lower(content).contains(&normalized_lower(needle)),
        "{doc} must mention `{needle}` (card-links documentation)"
    );
}

fn assert_contains_any_ci(content: &str, needles: &[&str], doc: &str, what: &str) {
    let haystack = normalized_lower(content);
    assert!(
        needles
            .iter()
            .any(|needle| haystack.contains(&normalized_lower(needle))),
        "{doc} must mention {what} (one of {needles:?}) (card-links documentation)"
    );
}

fn assert_not_contains_ci(content: &str, needle: &str, doc: &str) {
    assert!(
        !normalized_lower(content).contains(&normalized_lower(needle)),
        "{doc} must not contain the stale claim `{needle}` (card-links documentation)"
    );
}

/// The three CLI forms, with the singular `board link` distinguished from
/// the plural `board links` (a trailing space, backtick, or `<arg>`), so
/// documenting only the plural cannot satisfy the singular command.
fn assert_board_link_cli_forms(content: &str, doc: &str) {
    assert_contains_ci(content, "board links", doc);
    assert_contains_any_ci(
        content,
        &["board link ", "board link <", "board link`"],
        doc,
        "the singular CLI command `board link` (distinct from `board links`)",
    );
    assert_contains_ci(content, "board unlink", doc);
}

/// Slice a Markdown section: from `heading` up to (excluding) the next
/// `next` heading (same helper as `tests/opencode_plugin_docs.rs`).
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
fn agents_md_documents_card_links() {
    let content = read_repo_file("AGENTS.md");

    // Data model: migration 0034 and the card_links table.
    assert_contains_ci(&content, "card links", "AGENTS.md");
    assert_contains_ci(&content, "0034", "AGENTS.md");
    assert_contains_ci(&content, "card_links", "AGENTS.md");

    // Additive `links` field on card/board JSON.
    assert_contains_any_ci(
        &content,
        &["additive `links`", "`links` field", "`links` array"],
        "AGENTS.md",
        "the additive `links` field on card/board JSON",
    );

    // Routes under /api/cards/{id}/links (GET/POST/DELETE), arbitrary
    // relation labels, and linked-card status/direction.
    assert_contains_ci(&content, "get /api/cards/{id}/links", "AGENTS.md");
    assert_contains_ci(&content, "post /api/cards/{id}/links", "AGENTS.md");
    assert_contains_ci(&content, "delete /api/cards/{id}/links", "AGENTS.md");
    assert_contains_ci(&content, "/api/cards/{id}/links/{link_id}", "AGENTS.md");
    assert_contains_ci(&content, "relation label", "AGENTS.md");
    assert_contains_ci(&content, "direction", "AGENTS.md");
    assert_contains_any_ci(
        &content,
        &["linked-card", "linked card"],
        "AGENTS.md",
        "linked-card status/direction",
    );
    assert_contains_any_ci(
        &content,
        &[
            "linked card's status",
            "linked-card status",
            "linked card status",
            "other card's status",
            "status/direction",
        ],
        "AGENTS.md",
        "the linked card's status",
    );

    // CLI commands, plugin tools, coordinator actions and context, UI.
    assert_board_link_cli_forms(&content, "AGENTS.md");
    for needle in [
        "board_list_links",
        "board_create_link",
        "board_delete_link",
        "link_cards",
        "unlink_cards",
    ] {
        assert_contains_ci(&content, needle, "AGENTS.md");
    }
    assert_contains_any_ci(
        &content,
        &[
            "coordinator snapshot",
            "linked-card context",
            "linked card context",
            "coordinator context",
        ],
        "AGENTS.md",
        "coordinator snapshot / dispatch prompt linked-card context",
    );
    assert_contains_any_ci(
        &content,
        &["drawer links", "links badge", "card-links badge"],
        "AGENTS.md",
        "the UI drawer links / badge",
    );

    // Security (§8): the API-token allowlist permits the link
    // GET/POST/DELETE routes and no other delete; the old blanket
    // "no delete" claim must not survive.
    assert_contains_ci(&content, "api_token_route_allowed", "AGENTS.md");
    assert_contains_any_ci(
        &content,
        &[
            "only delete",
            "only allowed delete",
            "only token-allowed delete",
            "no other delete",
        ],
        "AGENTS.md",
        "that the token allowlist permits link GET/POST/DELETE only (no other delete)",
    );
    assert_not_contains_ci(&content, "no delete, and no agent mutation", "AGENTS.md");
}

#[test]
fn readme_documents_card_links() {
    let content = read_repo_file("README.md");

    // Describing linking cards with arbitrary relation labels (examples
    // `blocks` / `superseded-by`), viewable from either side with the
    // linked card's status.
    assert_contains_ci(&content, "card links", "README.md");
    assert_contains_ci(&content, "relation label", "README.md");
    assert_contains_ci(&content, "`blocks`", "README.md");
    assert_contains_ci(&content, "superseded-by", "README.md");
    assert_contains_any_ci(
        &content,
        &[
            "either side",
            "either card",
            "both cards' perspective",
            "from both cards",
            "viewed from both",
        ],
        "README.md",
        "viewing links from either side",
    );
    assert_contains_any_ci(
        &content,
        &[
            "linked card's status",
            "linked-card status",
            "linked card status",
            "other card's status",
            "status/direction",
        ],
        "README.md",
        "the linked card's status",
    );

    // CLI commands.
    assert_board_link_cli_forms(&content, "README.md");

    // API endpoints (list/create/delete) and additive `links` on card JSON.
    assert_contains_ci(&content, "get /api/cards/{id}/links", "README.md");
    assert_contains_ci(&content, "post /api/cards/{id}/links", "README.md");
    assert_contains_ci(&content, "delete /api/cards/{id}/links", "README.md");
    assert_contains_ci(&content, "/api/cards/{id}/links/{link_id}", "README.md");
    assert_contains_any_ci(
        &content,
        &["additive `links`", "`links` field", "`links` array"],
        "README.md",
        "the additive `links` field on card JSON",
    );

    // Coordinator/agent context and the UI drawer.
    assert_contains_any_ci(
        &content,
        &["linked-card", "linked card"],
        "README.md",
        "coordinator/agent linked-card context",
    );
    assert_contains_any_ci(
        &content,
        &["drawer links", "links badge", "card-links badge"],
        "README.md",
        "the UI drawer links / badge",
    );
}

#[test]
fn plugin_design_doc_documents_link_tools() {
    let content = read_repo_file("docs/opencode-plugin.md");

    // The native-tool list in §3 ("What it exposes") must list the three
    // link tools with their behaviour and parameters (card_id / target /
    // relation / link_id) alongside the other board_* tools.
    let section = markdown_section(&content, "### What it exposes", "### Authentication");
    for needle in [
        "board_list_links",
        "board_create_link",
        "board_delete_link",
        "card_id",
        "target",
        "relation",
        "link_id",
        "/api/cards/{id}/links",
    ] {
        assert_contains_ci(section, needle, "docs/opencode-plugin.md §3 tool list");
    }
    assert_contains_any_ci(
        section,
        &["direction", "outgoing and incoming", "both directions"],
        "docs/opencode-plugin.md §3 tool list",
        "link direction (outgoing/incoming)",
    );
    assert_contains_any_ci(
        section,
        &[
            "never a card",
            "only the link",
            "never deletes a card",
            "removes only",
        ],
        "docs/opencode-plugin.md §3 tool list",
        "that deleting a link removes only the link, never a card",
    );

    // Stale tool count from before the link tools landed must be gone
    // (mirrors the "eight tools" guard in tests/opencode_plugin_docs.rs).
    assert_not_contains_ci(&content, "thirteen tools", "docs/opencode-plugin.md");
}

#[test]
fn plugin_skill_mentions_link_tools_and_cli_fallback() {
    // Raw read of the TS source: BOARD_SKILL_CONTENT is a template
    // literal with escaped backticks (see plugin/tests/
    // commands-skill.test.ts), but these substrings need no backticks.
    let content = read_repo_file("plugin/src/skill.ts");

    // The embedded skill must tell agents the link tools exist ...
    assert_contains_ci(&content, "card links", "plugin/src/skill.ts");
    for needle in ["board_list_links", "board_create_link", "board_delete_link"] {
        assert_contains_ci(&content, needle, "plugin/src/skill.ts");
    }

    // ... and that the CLI forms are the fallback for them.
    assert_board_link_cli_forms(&content, "plugin/src/skill.ts");
}
