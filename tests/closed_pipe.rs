//! A reader that goes away is not a failure of the command.
//!
//! `mb show X | head -1` closes mb's stdout after one line. std's `println!`
//! panics on the `EPIPE` that follows (exit status 101), and because most
//! commands print only after their work is durable, that reports a failure for
//! work that landed. These tests hand the real binary a stdout (and sometimes a
//! stderr) whose read end is already closed, so every write to it fails the way
//! a finished `head` makes it fail, with no race on when the reader leaves.

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// The write end of a pipe nobody can read: every write to it is `EPIPE`.
fn closed_pipe() -> Stdio {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    Stdio::from(writer)
}

/// What the child's stdout and stderr are connected to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Streams {
    /// Both read normally.
    Open,
    /// Stdout has no reader; stderr is read.
    StdoutClosed,
    /// Neither has a reader, like `mb ... 2>&1 | head -0`.
    BothClosed,
}

fn mb_command(dir: &Path, lane: Option<&str>, args: &[&str], streams: Streams) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mb"));
    command
        .current_dir(dir)
        .args(args)
        .env_remove("MB_BEADS_DIR")
        .env_remove("BEADS_DIR")
        .env_remove("BEADS_DB")
        .env("MB_ASSIGNMENT_INJECTED_CLOCK", "1");
    match streams {
        Streams::Open => command.stdout(Stdio::piped()).stderr(Stdio::piped()),
        Streams::StdoutClosed => command.stdout(closed_pipe()).stderr(Stdio::piped()),
        Streams::BothClosed => command.stdout(closed_pipe()).stderr(closed_pipe()),
    };
    if let Some(lane) = lane {
        command
            .env("MB_ASSIGNMENT_REGISTRY", "reg")
            .env("MB_ASSIGNMENT_LANE", lane)
            .env("MB_ASSIGNMENT_GENERATION_DIGEST", format!("digest-{lane}"));
    }
    command
}

fn mb(dir: &Path, lane: Option<&str>, args: &[&str], streams: Streams) -> Output {
    mb_command(dir, lane, args, streams).output().unwrap()
}

/// Run to success with both streams open and return stdout.
fn run(dir: &Path, lane: Option<&str>, args: &[&str]) -> String {
    let output = mb(dir, lane, args, Streams::Open);
    assert!(
        output.status.success(),
        "{args:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// A store with two issues and one claimable assignment.
fn setup(dir: &Path) {
    run(dir, None, &["init", "--prefix", "t"]);
    run(dir, None, &["create", "First", "--description", "one"]);
    run(dir, None, &["create", "Second", "--description", "two"]);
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
            "job",
            "--op",
            "c0",
            "--task-ref",
            "t-1",
            "--summary",
            "a job",
        ],
    );
}

/// No panic text, whatever else a command says.
fn assert_no_panic(output: &Output, what: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked") && !stderr.contains("failed printing"),
        "{what} panicked: {stderr}"
    );
}

#[test]
fn reads_into_a_closed_stdout_exit_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    for args in [
        &["list"][..],
        &["--json", "list"],
        &["show", "t-1"],
        &["--json", "show", "t-1"],
        &["ready"],
        &["stats"],
        &["assignment", "list"],
        &["assignment", "show", "job"],
        &["assignment", "doctor"],
        &["version"],
    ] {
        // The same command with a reader, so the case is known to print.
        let baseline = mb(dir, None, args, Streams::Open);
        assert!(baseline.status.success(), "{args:?} baseline: {baseline:?}");
        assert!(!baseline.stdout.is_empty(), "{args:?} prints nothing");

        let output = mb(dir, None, args, Streams::StdoutClosed);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "{args:?} said something on stderr"
        );
    }
}

#[test]
fn a_write_whose_reader_left_still_lands_and_reports_success() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);

    let created = mb(dir, None, &["create", "Third"], Streams::StdoutClosed);
    assert_no_panic(&created, "create");
    assert_eq!(created.status.code(), Some(0), "create: {created:?}");

    // Every id is handled although the first print already failed.
    let closed = mb(dir, None, &["close", "t-1", "t-2"], Streams::StdoutClosed);
    assert_no_panic(&closed, "close");
    assert_eq!(closed.status.code(), Some(0), "close: {closed:?}");

    let listing = run(dir, None, &["list", "--status", "closed"]);
    assert!(
        listing.contains("t-1") && listing.contains("t-2"),
        "both closes landed: {listing}"
    );
    let all = run(dir, None, &["list", "--status", "open"]);
    assert!(all.contains("Third"), "the create landed: {all}");
}

#[test]
fn an_assignment_claim_whose_reader_left_still_lands() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);

    let claim = mb(
        dir,
        Some("w1"),
        &["assignment", "claim", "job", "--op", "k0"],
        Streams::StdoutClosed,
    );
    assert_no_panic(&claim, "assignment claim");
    assert_eq!(claim.status.code(), Some(0), "claim: {claim:?}");

    let shown = run(dir, Some("w1"), &["assignment", "show", "job"]);
    assert!(
        shown.contains("[working]") && shown.contains("reg/w1"),
        "the claim landed: {shown}"
    );
}

#[test]
fn a_failure_keeps_its_status_when_stdout_is_closed() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);

    // Stdout's reader leaving doesn't turn a failure into success.
    let output = mb(dir, None, &["show", "nope-999"], Streams::StdoutClosed);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Issue not found: nope-999"),
        "the error still reaches stderr: {output:?}"
    );
    assert_no_panic(&output, "show");
}

#[test]
fn a_failure_keeps_its_status_when_both_streams_are_closed() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);

    // `Error: ...` goes to a stderr nobody reads: still status 1, not 101.
    let output = mb(dir, None, &["show", "nope-999"], Streams::BothClosed);
    assert_eq!(output.status.code(), Some(1), "{output:?}");

    // And a success keeps its 0.
    let output = mb(dir, None, &["list"], Streams::BothClosed);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}
