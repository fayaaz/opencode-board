//! Guards for the fast test entry point.
//!
//! The full suite has 150+ separate integration-test binaries. Cargo runs
//! those binaries one at a time, so a large fraction of `cargo test` wall
//! time is spent waiting for binaries whose tests are independent. The fast
//! entry point builds once with Cargo and then runs the exact same test
//! binaries concurrently, preserving every test and its process isolation.
//! These guards make sure the runner exists and that `make test` uses it for
//! the unfiltered suite (while `ARGS="..."` still delegates to plain Cargo).

use std::path::Path;

fn repo_file(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{relative} must exist at {}: {e}", path.display()))
}

#[test]
fn parallel_test_runner_exists_and_builds_before_running() {
    let runner = repo_file("tools/parallel-test");

    assert!(
        runner.starts_with("#!/usr/bin/env python3"),
        "the fast runner must be a stdlib-only Python script"
    );
    assert!(
        runner.contains("cargo test --no-run"),
        "the fast runner must let Cargo build every test binary first"
    );
    assert!(
        runner.contains("CARGO_MANIFEST_DIR"),
        "the fast runner must reproduce Cargo's test-env so fixtures resolve"
    );
    assert!(
        runner.contains("ThreadPoolExecutor"),
        "the fast runner must run independent test binaries concurrently"
    );
    assert!(
        runner.contains("--help") || runner.contains("argparse"),
        "the fast runner must document its options"
    );
}

#[test]
fn makefile_uses_the_parallel_runner_for_the_unfiltered_suite() {
    let content = repo_file("Makefile");
    let test_recipe: Vec<&str> = content
        .lines()
        .skip_while(|line| !line.starts_with("test:"))
        .skip(1)
        .take_while(|line| line.starts_with('\t'))
        .collect();
    let recipe = test_recipe.join("\n");
    assert!(
        recipe.contains("tools/parallel-test"),
        "make test must run the parallel runner for the full suite; recipe was:\n{recipe}"
    );
    assert!(
        recipe.contains("$(CARGO) test $(ARGS)"),
        "make test ARGS=\"...\" must still delegate to plain cargo test; recipe was:\n{recipe}"
    );
    assert!(
        recipe.contains("PARALLEL_TEST_JOBS"),
        "make test must expose a parallelism knob; recipe was:\n{recipe}"
    );
}
