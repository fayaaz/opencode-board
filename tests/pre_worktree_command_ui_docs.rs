//! RED-phase guard: the per-project `ticket_start.pre_worktree_command`
//! setting must be surfaced in the project-settings UI and documented.
//!
//! These tests read static/docs files only (no running app). They fail
//! until the GREEN phase wires the field through the UI and docs.

use std::path::PathBuf;

fn repo_file(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("{} should be readable: {err}", path.display()))
}

#[test]
fn project_settings_ui_exposes_pre_worktree_command_textarea() {
    let html = repo_file("static/index.html");
    assert!(
        html.contains("id=\"project-ticket-pre-worktree-command\""),
        "project settings form must contain a control with id=project-ticket-pre-worktree-command"
    );
    // The control should be a multiline textarea.
    let id_pos = html
        .find("id=\"project-ticket-pre-worktree-command\"")
        .expect("id present");
    let window_start = id_pos.saturating_sub(200);
    let window_end = (id_pos + 200).min(html.len());
    let window = &html[window_start..window_end].to_lowercase();
    assert!(
        window.contains("<textarea") || window.contains("textarea"),
        "pre_worktree_command control should be a multiline <textarea>, context: {window}"
    );

    let js = repo_file("static/app.js");
    assert!(
        js.contains("project-ticket-pre-worktree-command"),
        "app.js must reference the pre_worktree_command control id"
    );
    assert!(
        js.contains("pre_worktree_command"),
        "app.js must reference the pre_worktree_command field name"
    );
    // Load + save wiring: the settings loader and saver must touch the field.
    assert!(
        js.contains("loadProjectSettings"),
        "sanity: loadProjectSettings should exist in app.js"
    );
    assert!(
        js.contains("saveProjectSettings"),
        "sanity: saveProjectSettings should exist in app.js"
    );
    // Heuristic: the field name appears near both load and save contexts.
    let load_pos = js.find("loadProjectSettings").unwrap_or(0);
    let save_pos = js.find("saveProjectSettings").unwrap_or(0);
    let field_positions: Vec<usize> = js
        .match_indices("pre_worktree_command")
        .map(|(i, _)| i)
        .collect();
    assert!(
        field_positions.iter().any(|p| (*p as isize - load_pos as isize).abs() < 4000),
        "app.js should load pre_worktree_command in/near loadProjectSettings (positions: {field_positions:?}, load_pos={load_pos})"
    );
    assert!(
        field_positions.iter().any(|p| (*p as isize - save_pos as isize).abs() < 4000),
        "app.js should save pre_worktree_command in/near saveProjectSettings (positions: {field_positions:?}, save_pos={save_pos})"
    );
}

#[test]
fn docs_mention_pre_worktree_command_setting() {
    let readme = repo_file("README.md");
    assert!(
        readme.contains("pre_worktree_command"),
        "README.md must document the pre_worktree_command ticket_start setting"
    );
    let agents = repo_file("AGENTS.md");
    assert!(
        agents.contains("pre_worktree_command"),
        "AGENTS.md must document the pre_worktree_command ticket_start setting"
    );
}
