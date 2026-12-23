//! One real task through the CLI, layer by layer on the same store: core
//! alone, core plus assignments, then disk declarations on a later dispatch.

use std::path::Path;
use std::process::{Command, Output};

fn mb(dir: &Path, lane: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mb"));
    command.current_dir(dir).args(args);
    command
        .env_remove("MB_BEADS_DIR")
        .env_remove("BEADS_DIR")
        .env_remove("BEADS_DB");
    if let Some(lane) = lane {
        command
            .env("MB_ASSIGNMENT_REGISTRY", "reg")
            .env("MB_ASSIGNMENT_LANE", lane)
            .env("MB_ASSIGNMENT_GENERATION_DIGEST", format!("digest-{lane}"));
    }
    command.output().unwrap()
}

fn run(dir: &Path, lane: Option<&str>, args: &[&str]) -> String {
    let output = mb(dir, lane, args);
    assert!(
        output.status.success(),
        "{args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn assignment_layers_on_one_store() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    // Core alone knows nothing about assignments.
    run(dir, None, &["init", "--prefix", "human"]);
    run(
        dir,
        None,
        &["create", "A human plan", "--description", "prose"],
    );
    let listing = run(dir, None, &["list"]);
    assert!(listing.contains("human-1") && !listing.to_lowercase().contains("assignment"));
    assert!(!dir.join(".minibeads/assignments").exists());
    assert!(!mb(dir, None, &["assignment", "list"]).status.success());
    assert!(!dir.join(".minibeads/assignments").exists());
    let issue_before = std::fs::read(dir.join(".minibeads/issues/human-1.md")).unwrap();

    // Adding assignments doesn't rebuild the store or change what core means.
    let scratch = dir.join("alloc");
    run(
        dir,
        None,
        &[
            "assignment",
            "init",
            "--partition",
            "p1",
            "--scratch-root",
            scratch.to_str().unwrap(),
            "--coordinator-lane",
            "reg/coord",
        ],
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "plain",
            "--op",
            "c0",
            "--task-ref",
            "human-1",
            "--summary",
            "no disk layer",
        ],
    );
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "plain", "--op", "k0"],
    );
    let done = run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "report",
            "plain",
            "--kind",
            "finished",
            "--op",
            "f0",
            "--non-code-output",
            "a report",
            "--handoff-ref",
            "h.md",
            "--validation-ref",
            "read back",
            "--declared-outputs-collected",
        ],
    );
    assert!(done.starts_with("DONE: plain"), "{done}");

    // Disk declarations arrive on a later dispatch, not by migration.
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "a1",
            "--op",
            "c1",
            "--writable",
            "src",
            "--allocation",
            "scratch-a",
        ],
    );
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a1", "--op", "k1"],
    );
    let refused = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "report",
            "a1",
            "--kind",
            "finished",
            "--op",
            "f1",
            "--non-code-output",
            "x",
        ],
    );
    assert_eq!(refused.status.code(), Some(75));
    assert_eq!(
        mb(
            dir,
            Some("w1"),
            &[
                "assignment",
                "check-writable",
                "a1",
                "--op",
                "w1",
                "outside.rs"
            ]
        )
        .status
        .code(),
        Some(65)
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "check-writable",
            "a1",
            "--op",
            "w2",
            "src/x.rs",
        ],
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "deliverable",
            "a1",
            "--op",
            "d1",
            "--deliverable",
            "fix",
            "--head",
            "abc",
        ],
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "report",
            "a1",
            "--kind",
            "finished",
            "--op",
            "f2",
            "--deliverable",
            "fix",
            "--handoff-ref",
            "h.md",
            "--validation-ref",
            "cargo test",
            "--declared-outputs-collected",
        ],
    );
    run(
        dir,
        Some("coord"),
        &["assignment", "close", "a1", "--op", "cl1"],
    );
    let plan: serde_json::Value = serde_json::from_str(&run(
        dir,
        None,
        &["--json", "assignment", "recycle-plan", "a1"],
    ))
    .unwrap();
    assert_eq!(plan["safe"], true);
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "recycle",
            "a1",
            "--op",
            "r1",
            "--plan-hash",
            plan["plan_hash"].as_str().unwrap(),
        ],
    );
    assert!(!scratch.join("scratch-a").exists());

    let assignments: serde_json::Value =
        serde_json::from_str(&run(dir, None, &["--json", "assignment", "list"])).unwrap();
    assert_eq!(assignments.as_array().unwrap().len(), 2);
    assert_eq!(
        std::fs::read(dir.join(".minibeads/issues/human-1.md")).unwrap(),
        issue_before
    );
    assert!(run(dir, None, &["list"]).contains("human-1"));
    // Prototype rollback: core still works without the layer.
    std::fs::remove_dir_all(dir.join(".minibeads/assignments")).unwrap();
    assert!(run(dir, None, &["list"]).contains("human-1"));
}
