//! Guard tests for user-facing merging terminology in the docs.
const README: &str = include_str!("../README.md");
const AGENTS: &str = include_str!("../AGENTS.md");

#[test]
fn readme_points_merging_settings_at_project_settings_cog() {
    assert!(
        README.contains("project settings cog"),
        "README should point at the project settings cog"
    );
    assert!(
        README.contains("Merging section"),
        "README should name the Merging section"
    );
    assert!(
        !README.contains("Landing settings button"),
        "the standalone Landing settings button is gone"
    );
}

#[test]
fn readme_documents_first_approval_through_project_settings_modal() {
    assert!(README.contains("first Approve"));
    assert!(
        README.contains("project settings modal"),
        "first approval now opens the project settings modal"
    );
}

#[test]
fn readme_uses_merging_plan_preview_and_merge_failed_pill() {
    assert!(README.contains("Merging plan preview"));
    assert!(!README.contains("Landing plan preview"));
    assert!(README.contains("**Merge failed** pill"));
    assert!(!README.contains("**Landing failed** pill"));
}

#[test]
fn readme_describes_merging_in_the_workflow_setup_ui() {
    assert!(README.contains("ticket start + review + merging"));
}

#[test]
fn agents_md_keeps_the_structured_landing_plan_heading() {
    // `## Landing` is the machine-readable landing plan contract, not UI wording.
    assert!(AGENTS.contains("## Landing"));
    assert!(!AGENTS.contains("Landing settings button"));
}
