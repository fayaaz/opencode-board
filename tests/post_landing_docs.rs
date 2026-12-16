//! Guard tests for the post-landing agent follow-up documentation.
//!
//! The backend behaviour (landing env vars, `landing.post_landing_prompt` /
//! `landing.post_landing_session`, the `post-landing-agent` follow-up sent
//! via the host OpenCode service, and the `pr-only` default command's `gh`
//! dependency) is pinned by `tests/landing.rs`; these tests pin that the
//! operator/agent-facing docs (`README.md`, `AGENTS.md`) actually describe
//! it. Assertions are about substantive key terms (case-insensitive), not
//! exact prose, following the `tests/agents_md.rs` pattern.

use std::path::Path;

fn read_doc(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(name);
    let content = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{name} must exist at {}: {e}", path.display()));
    assert!(!content.trim().is_empty(), "{name} must not be empty");
    content
}

/// Assert `content` mentions every needle (case-insensitive), reporting all
/// missing terms at once so a RED failure lists exactly what is absent.
fn assert_mentions_all(content: &str, doc: &str, needles: &[&str]) {
    let lowered = content.to_ascii_lowercase();
    let missing: Vec<&str> = needles
        .iter()
        .copied()
        .filter(|needle| !lowered.contains(&needle.to_ascii_lowercase()))
        .collect();
    assert!(
        missing.is_empty(),
        "{doc} must document the post-landing agent follow-up; missing terms: {missing:?} \
         (needles: {needles:?})"
    );
}

#[test]
fn readme_documents_post_landing_hook_and_gh_note() {
    let content = read_doc("README.md");
    assert_mentions_all(
        &content,
        "README.md",
        &[
            "BOARD_LANDING_COMMIT",
            "BOARD_LANDING_STRATEGY",
            "post_landing_prompt",
            "post_landing_session",
            "post-landing-agent",
            "existing",
            "fresh",
            "OpenCode",
            "host",
            "container",
            "approve",
            "landing-choice",
            "gh",
            "pr_command",
            "host-side",
            "host path",
            "SSH",
        ],
    );

    // OPENCO-144 moves `post_landing_command` execution host-side (host
    // gh/SSH credentials, gh on the host PATH for the default `pr-only`
    // command), so the docs must no longer claim the hook runs inside the
    // board container.
    let lowered = content.to_ascii_lowercase();
    assert!(
        !lowered.contains("runs inside the board container"),
        "README.md must not claim post_landing_command runs inside the board \
         container (post-landing commands run host-side)"
    );
    let section_start = lowered
        .find("post_landing_command")
        .expect("README.md must mention post_landing_command");
    let section: String = lowered[section_start..].chars().take(2000).collect();
    for outdated in [
        "runs inside the board container",
        "inside the board container",
    ] {
        assert!(
            !section.contains(outdated),
            "README.md post-landing section must not claim post_landing_command \
             runs in the container; found {outdated:?} within 2000 chars of \
             the first post_landing_command mention"
        );
    }
}

#[test]
fn agents_md_documents_post_landing_agent_follow_up() {
    let content = read_doc("AGENTS.md");
    assert_mentions_all(
        &content,
        "AGENTS.md",
        &[
            "BOARD_LANDING_COMMIT",
            "BOARD_LANDING_STRATEGY",
            "post_landing_prompt",
            "post_landing_session",
            "post-landing-agent",
            "existing",
            "fresh",
            "pr_command",
            "host-side",
            "host path",
            "gh",
            "container",
            "SSH",
        ],
    );
}

/// Guard for the opt-in `landing.send_to_agent_on_failure` setting: both
/// operator docs must name it and state that failures are human-facing by
/// default (the flag is opt-in, default false).
#[test]
fn docs_document_auto_send_to_agent_on_landing_failure() {
    for doc in ["README.md", "AGENTS.md"] {
        let content = read_doc(doc);
        assert_mentions_all(
            &content,
            doc,
            &[
                "send_to_agent_on_failure",
                "default",
                "false",
                "human",
            ],
        );
    }
}
