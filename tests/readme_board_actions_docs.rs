//! Guard the operator-facing recovery docs for coordinator-chat
//! board-actions. A recurrence (2026-12-13) was caused by a stale deployed
//! board binary and a stale `board` CLI on PATH, and a capture timeout is
//! reconciled in the background rather than silently dropped.

#[test]
fn readme_documents_board_actions_recovery() {
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md"))
        .expect("README.md should be readable");
    for needle in [
        "capture_timeout",
        "docker compose up --build -d",
        "board mark-landed --help",
        "tools/board",
    ] {
        assert!(
            readme.contains(needle),
            "README.md must document `{needle}` so operators can recover dropped board-actions"
        );
    }
}
