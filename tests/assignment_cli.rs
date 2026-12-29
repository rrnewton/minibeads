//! One real task through the CLI, layer by layer on the same store: core
//! alone, core plus assignments, then disk declarations on a later dispatch.
//! The regressions after it pin what only the real binary can show —
//! processes racing for a claim, a pending core transaction a read won't
//! roll back, and the exit codes scripts branch on.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn mb_command(dir: &Path, lane: Option<&str>, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mb"));
    command
        .current_dir(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
        .env_remove("MB_BEADS_DIR")
        .env_remove("BEADS_DIR")
        .env_remove("BEADS_DB")
        // These tests model lease time with fixed dates on purpose; the
        // clock-bound tests below remove this to exercise the bound itself.
        .env("MB_ASSIGNMENT_INJECTED_CLOCK", "1");
    if let Some(lane) = lane {
        command
            .env("MB_ASSIGNMENT_REGISTRY", "reg")
            .env("MB_ASSIGNMENT_LANE", lane)
            .env("MB_ASSIGNMENT_GENERATION_DIGEST", format!("digest-{lane}"));
    }
    command
}

fn mb(dir: &Path, lane: Option<&str>, args: &[&str]) -> Output {
    mb_command(dir, lane, args).output().unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn json(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("stdout isn't JSON ({error}): {}", text(output)))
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

/// Core plus assignments, with `reg/coord` declared as the coordinator.
fn setup(dir: &Path) {
    run(dir, None, &["init", "--prefix", "human"]);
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
}

fn create(dir: &Path, id: &str, op: &str, extra: &[&str]) {
    let mut args = vec!["assignment", "create", id, "--op", op];
    args.extend_from_slice(extra);
    run(dir, Some("coord"), &args);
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
            "--claim-generation",
            "1",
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
            "--claim-generation",
            "1",
            "--non-code-output",
            "x",
        ],
    );
    assert_eq!(refused.status.code(), Some(75));
    // check-writable measures real files, so both paths are really there;
    // the outside one fails for being outside the set, not for missing.
    std::fs::create_dir(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/x.rs"), "fn x() {}\n").unwrap();
    std::fs::write(dir.join("outside.rs"), "fn y() {}\n").unwrap();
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
                "--claim-generation",
                "1",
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
            "--claim-generation",
            "1",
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
            "--claim-generation",
            "1",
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
            "--claim-generation",
            "1",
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

#[test]
fn racing_claims_over_a_dead_lock_hand_the_assignment_to_one_lane() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    // There's no timing assertion here, because how long a round takes is
    // the machine's business. What has to hold on any machine is that one
    // assignment goes to one lane, even when every claimant first has to
    // reclaim the same stale lock. Losers only have to exit nonzero: the
    // five-second lock budget may turn some duplicate claims into timeouts
    // on a hot machine, and that's a fine way to lose.
    for round in 0..4 {
        let id = format!("race-{round}");
        create(dir, &id, &format!("c{round}"), &[]);
        // A bare PID whose process is really gone, which is both what an
        // older binary wrote and the state a killed holder leaves behind.
        let mut child = Command::new(env!("CARGO_BIN_EXE_mb"))
            .arg("version")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        assert!(child.wait().unwrap().success());
        std::fs::write(
            dir.join(".minibeads/minibeads.lock"),
            format!("{dead_pid}\n"),
        )
        .unwrap();

        // Fresh lanes each round, so a previous winner holding its own
        // assignment can't be the reason a claimant loses this one.
        let lanes: Vec<String> = (0..12).map(|i| format!("r{round}w{i}")).collect();
        let ops: Vec<String> = (0..12).map(|i| format!("k{round}-{i}")).collect();
        let children: Vec<_> = lanes
            .iter()
            .zip(&ops)
            .map(|(lane, op)| {
                mb_command(dir, Some(lane), &["assignment", "claim", &id, "--op", op])
                    .spawn()
                    .unwrap()
            })
            .collect();
        let outputs: Vec<Output> = children
            .into_iter()
            .map(|child| child.wait_with_output().unwrap())
            .collect();
        let winners = outputs.iter().filter(|o| o.status.success()).count();
        assert_eq!(
            winners,
            1,
            "round {round} should have exactly one winner: {:?}",
            outputs
                .iter()
                .map(|o| (o.status.code(), text(o)))
                .collect::<Vec<_>>()
        );

        let shown: serde_json::Value = serde_json::from_str(&run(
            dir,
            None,
            &["--json", "assignment", "show", &id, "--events"],
        ))
        .unwrap();
        let events = shown["events"].as_array().unwrap();
        assert!(
            events.iter().all(|e| e["assignment_id"] == id.as_str()),
            "round {round}: {shown}"
        );
        let claimed = events
            .iter()
            .filter(|e| e["event"]["kind"] == "claimed")
            .count();
        assert_eq!(claimed, 1, "round {round}: {shown}");
    }
}

#[test]
fn a_pending_core_transaction_refuses_assignment_reads_instead_of_rolling_back() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    run(
        dir,
        None,
        &["create", "A human plan", "--description", "prose"],
    );
    create(dir, "a1", "c1", &[]);
    let issue_path = dir.join(".minibeads/issues/human-1.md");
    let issue_before = std::fs::read(&issue_path).unwrap();

    // A journal core itself could recover, whose backup would replace the
    // human issue with different bytes. Recovering it here would mean a
    // read — a --readonly read, at that — rewrote somebody's issue.
    let journal_path = dir.join(".minibeads/minibeads-transaction.json");
    let journal = serde_json::to_vec(&serde_json::json!([{
        "relative_path": "issues/human-1.md",
        "content": b"the bytes a rollback would restore\n".as_slice(),
        "modified": null,
    }]))
    .unwrap();
    assert_ne!(issue_before, b"the bytes a rollback would restore\n");
    std::fs::write(&journal_path, &journal).unwrap();

    for args in [
        &["--readonly", "assignment", "list"][..],
        &["assignment", "list"][..],
    ] {
        let output = mb(dir, None, args);
        assert!(
            !output.status.success(),
            "{args:?} shouldn't have succeeded: {}",
            text(&output)
        );
        assert!(
            text(&output).to_lowercase().contains("pending transaction"),
            "{args:?} should name the pending transaction: {}",
            text(&output)
        );
        assert_eq!(std::fs::read(&issue_path).unwrap(), issue_before);
        assert_eq!(std::fs::read(&journal_path).unwrap(), journal);
    }
}

#[test]
fn a_first_claim_may_carry_the_generation_it_will_hold() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a1", "c1", &["--writable", "src"]);
    create(dir, "a2", "c2", &["--writable", "src"]);
    // Workers are told "generation 1" and every holder verb after the claim
    // carries it, so they pass it to the claim too. That used to refuse as a
    // stale claim on an assignment nobody else held, and two real lanes
    // tipped the duplicate-and-stale counter that way.
    let claimed = mb(
        dir,
        Some("w1"),
        &[
            "--json",
            "assignment",
            "claim",
            "a1",
            "--op",
            "k1",
            "--claim-generation",
            "1",
        ],
    );
    assert!(claimed.status.success(), "{}", text(&claimed));
    assert_eq!(
        json(&claimed)["claim"]["generation"],
        1,
        "{}",
        text(&claimed)
    );
    let counters = json(&mb(dir, None, &["--json", "assignment", "counters"]));
    assert_eq!(counters["stale_claim_refusals"], 0, "{counters}");

    // The generation the assignment was at before the claim is no fence
    // anybody holds, so it still refuses, and the refusal says what to do.
    let old_reading = mb(
        dir,
        Some("w2"),
        &[
            "assignment",
            "claim",
            "a2",
            "--op",
            "k2",
            "--claim-generation",
            "0",
        ],
    );
    assert!(!old_reading.status.success());
    let said = text(&old_reading);
    assert!(
        said.contains("stale-claim")
            && said.contains("would hand out 1")
            && said.contains("omit it"),
        "{said}"
    );
    let counters = json(&mb(dir, None, &["--json", "assignment", "counters"]));
    assert_eq!(counters["stale_claim_refusals"], 1, "{counters}");

    // The holder's own verbs still carry the same 1.
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "evidence",
            "a1",
            "--op",
            "e1",
            "--claim-generation",
            "1",
            "--kind",
            "note",
            "--text",
            "started",
        ],
    );
}

#[test]
fn doctor_and_flush_exit_3_only_for_live_trouble() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a1", "c1", &["--writable", "src"]);
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a1", "--op", "k1"],
    );
    // The store measures declared outputs itself, so there's no flag for
    // handing it a total instead. The parse refusal spends no operation.
    let handed_a_total = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "check-writable",
            "a1",
            "--op",
            "w1",
            "--claim-generation",
            "1",
            "--total-bytes",
            "3",
            "src/x.rs",
        ],
    );
    assert!(!handed_a_total.status.success());
    assert!(
        text(&handed_a_total).contains("--total-bytes"),
        "{}",
        text(&handed_a_total)
    );

    // A duplicate claim the door refused is history now. It stays in the
    // record, but it shouldn't make the store look broken forever.
    assert!(!mb(
        dir,
        Some("w2"),
        &["assignment", "claim", "a1", "--op", "k2"]
    )
    .status
    .success());
    let healthy = mb(dir, None, &["--json", "assignment", "doctor"]);
    assert_eq!(healthy.status.code(), Some(0), "{}", text(&healthy));
    let names: Vec<String> = json(&healthy)["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, ["duplicate-claim"]);

    // A torn outbox file is live trouble instead: nobody can say what work
    // it was carrying, so doctor fails in both modes and the flush keeps it.
    let torn = dir.join(".minibeads/assignments/outbox/torn.json");
    std::fs::write(&torn, "{not an intent").unwrap();
    for args in [
        &["assignment", "doctor"][..],
        &["--json", "assignment", "doctor"][..],
    ] {
        let output = mb(dir, None, args);
        assert_eq!(output.status.code(), Some(3), "{args:?}: {}", text(&output));
        assert!(text(&output).contains("unreadable-outbox"), "{args:?}");
    }
    let flushed = mb(dir, None, &["--json", "assignment", "outbox", "flush"]);
    assert_eq!(flushed.status.code(), Some(3), "{}", text(&flushed));
    let report = json(&flushed);
    assert!(report["admitted"].as_array().unwrap().is_empty());
    assert_eq!(report["kept"].as_array().unwrap().len(), 1, "{report}");
    assert!(torn.exists(), "a kept intent isn't deleted to tidy up");
}

#[test]
fn a_stranger_cant_close_or_recycle_finished_work_and_keeping_it_all_exits_3() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(
        dir,
        "kept",
        "c1",
        &["--allocation", "scratch-kept", "--retention", "pinned"],
    );
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "kept", "--op", "k1"],
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "report",
            "kept",
            "--kind",
            "finished",
            "--op",
            "f1",
            "--claim-generation",
            "1",
            "--non-code-output",
            "a report",
            "--handoff-ref",
            "h.md",
            "--validation-ref",
            "read back",
            "--declared-outputs-collected",
        ],
    );

    // Finishing the work doesn't make a lane the coordinator, and neither
    // does just showing up. The config declared reg/coord; that's the list.
    for args in [
        &["assignment", "close", "kept", "--op", "s1"][..],
        &["assignment", "recycle", "kept", "--op", "s2"][..],
    ] {
        let output = mb(dir, Some("stranger"), args);
        assert!(!output.status.success(), "{args:?}: {}", text(&output));
        assert!(
            text(&output).contains("not-the-coordinator"),
            "{args:?}: {}",
            text(&output)
        );
    }
    assert!(dir.join("alloc/scratch-kept").is_dir());

    // The coordinator can ask, and pinned data is still kept. Exit 3 says
    // the recycle ran and something needs a person, which a script
    // shouldn't have to parse prose to learn.
    let recycled = mb(
        dir,
        Some("coord"),
        &["--json", "assignment", "recycle", "kept", "--op", "r1"],
    );
    assert_eq!(recycled.status.code(), Some(3), "{}", text(&recycled));
    let report = json(&recycled);
    assert!(report["removed"].as_array().unwrap().is_empty(), "{report}");
    let kept = report["kept"].as_array().unwrap();
    assert_eq!(kept.len(), 1, "{report}");
    assert!(kept[0].as_str().unwrap().contains("pinned"), "{report}");
    assert!(dir.join("alloc/scratch-kept").is_dir());
}

#[test]
fn a_relative_scratch_root_travels_with_the_repository_store() {
    // The store a team commits starts without the disk layer, gains a
    // relative root by re-init, and then allocates in the same place even
    // when the caller runs from somewhere else entirely.
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    run(dir, None, &["init", "--prefix", "human"]);
    run(
        dir,
        None,
        &[
            "assignment",
            "init",
            "--partition",
            "p1",
            "--coordinator-lane",
            "reg/coord",
        ],
    );
    let added = run(
        dir,
        None,
        &[
            "--json",
            "assignment",
            "init",
            "--partition",
            "p1",
            "--scratch-root",
            "assignments/scratch",
        ],
    );
    let added: serde_json::Value = serde_json::from_str(&added).unwrap();
    assert_eq!(added["scratch_root"], "assignments/scratch", "{added}");
    assert_eq!(
        added["added"],
        serde_json::json!(["scratch root assignments/scratch (relative to the beads directory)"]),
        "{added}"
    );

    let elsewhere = tempfile::tempdir().unwrap();
    let beads = dir.join(".minibeads");
    run(
        elsewhere.path(),
        Some("coord"),
        &[
            "--mb-beads-dir",
            beads.to_str().unwrap(),
            "assignment",
            "create",
            "a1",
            "--op",
            "c1",
            "--allocation",
            "scratch-a",
        ],
    );
    assert!(dir
        .join(".minibeads/assignments/scratch/scratch-a/.mb-assignment-allocation.json")
        .is_file());
    assert!(!elsewhere.path().join("assignments").exists());

    // The help says what the path is relative to, since the config alone
    // can't.
    let help = run(dir, None, &["assignment", "init", "--help"]);
    assert!(
        help.contains("resolves against") && help.contains("beads directory"),
        "{help}"
    );
}

#[test]
fn action_json_keeps_nested_unknown_fields_and_refuses_the_wrapper() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a1", "c1", &[]);
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a1", "--op", "k1"],
    );
    // Inside the payload, a field this binary doesn't know rides through
    // the outbox and onto the event flush admits.
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "outbox",
            "queue",
            "a1",
            "--op",
            "q1",
            "--claim-generation",
            "1",
            "--action-json",
            r#"{"kind":"evidence","payload":{"evidence_id":"e1","kind":"note","text":"offline","future_hint":{"n":1}}}"#,
        ],
    );
    run(dir, None, &["assignment", "outbox", "flush"]);
    let shown = run(
        dir,
        None,
        &["--json", "assignment", "show", "a1", "--events"],
    );
    assert!(shown.contains("future_hint"), "{shown}");

    // Beside `kind` and `payload` there's nowhere to put one, so the door
    // refuses it by name instead of queueing less than it was given.
    let refused = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "outbox",
            "queue",
            "a1",
            "--op",
            "q2",
            "--claim-generation",
            "1",
            "--action-json",
            r#"{"kind":"evidence","future_tag":1,"payload":{"evidence_id":"e2","kind":"note","text":"x"}}"#,
        ],
    );
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("unknown-field") && text(&refused).contains("future_tag"),
        "{}",
        text(&refused)
    );
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else if !target.exists() {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[test]
fn resolve_merge_settles_two_machines_claiming_from_one_base() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a1", "c1", &[]);
    create(dir, "b1", "c2", &[]);

    // A second checkout of the same base, where another lane claims the
    // same work at the same sequence and also does something independent.
    let other = tempfile::tempdir().unwrap();
    copy_tree(&dir.join(".minibeads"), &other.path().join(".minibeads"));
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a1", "--op", "claim-f"],
    );
    run(
        other.path(),
        Some("w2"),
        &["assignment", "claim", "a1", "--op", "claim-g"],
    );
    run(
        other.path(),
        Some("w3"),
        &["assignment", "claim", "b1", "--op", "claim-b"],
    );
    copy_tree(
        &other.path().join(".minibeads/assignments/records"),
        &dir.join(".minibeads/assignments/records"),
    );
    copy_tree(
        &other.path().join(".minibeads/assignments/claims"),
        &dir.join(".minibeads/assignments/claims"),
    );

    // Neither claim took hold, doctor says a person is needed, and the
    // human line doesn't name a holder the fold merely preferred.
    let doctor = mb(dir, None, &["assignment", "doctor"]);
    assert_eq!(doctor.status.code(), Some(3), "{}", text(&doctor));
    assert!(
        text(&doctor).contains("merge-claim-conflict"),
        "{}",
        text(&doctor)
    );
    let shown = run(dir, None, &["assignment", "show", "a1"]);
    assert!(
        shown.contains("merge-claim-conflict=generation-1"),
        "{shown}"
    );
    assert!(!shown.contains("holder="), "{shown}");
    let blocked = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "evidence",
            "a1",
            "--op",
            "e1",
            "--claim-generation",
            "1",
            "--text",
            "still working",
        ],
    );
    assert!(!blocked.status.success(), "{}", text(&blocked));
    assert!(
        text(&blocked).contains("resolve-merge"),
        "{}",
        text(&blocked)
    );
    // Independent work isn't held hostage by the conflict.
    assert!(run(dir, None, &["assignment", "show", "b1"]).contains("holder=reg/w3"));

    let resolved = run(
        dir,
        Some("coord"),
        &[
            "--json",
            "assignment",
            "resolve-merge",
            "a1",
            "--winner-op",
            "claim-g",
            "--op",
            "resolve-a",
            "--reason",
            "w2 kept the work",
        ],
    );
    let resolved: serde_json::Value = serde_json::from_str(&resolved).unwrap();
    assert_eq!(resolved["state"], "working", "{resolved}");
    assert_eq!(resolved["claim"]["holder"]["lane"], "w2", "{resolved}");
    assert_eq!(resolved["claim"]["generation"], 2, "{resolved}");
    assert!(resolved.get("merge_conflict").is_none(), "{resolved}");
    let doctor = mb(dir, None, &["assignment", "doctor"]);
    assert_eq!(doctor.status.code(), Some(0), "{}", text(&doctor));
    let counters = run(dir, None, &["--json", "assignment", "counters"]);
    let counters: serde_json::Value = serde_json::from_str(&counters).unwrap();
    assert_eq!(counters["merge_claim_conflicts"], 0, "{counters}");
    assert_eq!(counters["merge_resolutions"], 1, "{counters}");

    // The loser's token is stale, and dispatch continues past the merge.
    let stale = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "evidence",
            "a1",
            "--op",
            "e2",
            "--claim-generation",
            "1",
            "--text",
            "old token",
        ],
    );
    assert!(
        text(&stale).contains("stale-generation"),
        "{}",
        text(&stale)
    );
    create(dir, "d1", "c3", &[]);
    let journal = run(
        dir,
        None,
        &["--json", "assignment", "show", "d1", "--events"],
    );
    let journal: serde_json::Value = serde_json::from_str(&journal).unwrap();
    assert_eq!(journal["events"][0]["sequence"], 6, "{journal}");
}

#[test]
fn build_output_bounds_a_tree_and_recycles_it_through_the_cli() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    // Naming a tree without bounding it isn't a declaration the CLI makes.
    let unbounded = mb(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "x",
            "--op",
            "c0",
            "--build-dir",
            "target",
        ],
    );
    assert!(!unbounded.status.success());
    assert!(
        text(&unbounded).contains("--build-byte-bound"),
        "{}",
        text(&unbounded)
    );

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
            "--build-dir",
            "target",
            "--build-byte-bound",
            "1048576",
            "--allocation",
            "scratch-a",
        ],
    );
    assert!(
        dir.join("target/.mb-assignment-build-output.json")
            .is_file(),
        "dispatch prepared the empty tree"
    );
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a1", "--op", "k1"],
    );
    std::fs::create_dir(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/x.rs"), "fn x() {}\n").unwrap();
    std::fs::create_dir_all(dir.join("target/debug")).unwrap();
    // Incompressible, so the allocated size doesn't depend on the
    // filesystem the temp directory landed on.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let bytes: Vec<u8> = (0..2_000_000)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        })
        .collect();
    std::fs::write(dir.join("target/debug/mb"), &bytes).unwrap();

    let refused = mb(
        dir,
        Some("w1"),
        &[
            "--json",
            "assignment",
            "check-writable",
            "a1",
            "--op",
            "w1",
            "--claim-generation",
            "1",
            "src/x.rs",
        ],
    );
    assert_eq!(refused.status.code(), Some(65), "{}", text(&refused));
    let verdict = json(&refused);
    assert_eq!(verdict["passed"], false, "{verdict}");
    assert!(
        verdict["build_output"]["allocated_bytes"].as_u64().unwrap() > 1_048_576,
        "{verdict}"
    );
    assert!(
        verdict["violations"][0]
            .as_str()
            .unwrap()
            .starts_with("build-output-over-bound:"),
        "{verdict}"
    );

    std::fs::write(dir.join("target/debug/mb"), &bytes[..100_000]).unwrap();
    let checked = run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "check-writable",
            "a1",
            "--op",
            "w2",
            "--claim-generation",
            "1",
            "src/x.rs",
        ],
    );
    assert!(checked.contains("build output"), "{checked}");
    assert!(checked.contains("allocated bytes"), "{checked}");
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "deliverable",
            "a1",
            "--op",
            "d1",
            "--claim-generation",
            "1",
            "--deliverable",
            "fix",
            "--head",
            "abc",
        ],
    );
    let done = run(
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
            "--claim-generation",
            "1",
            "--deliverable",
            "fix",
            "--handoff-ref",
            "h.md",
            "--validation-ref",
            "cargo test",
            "--declared-outputs-collected",
        ],
    );
    assert!(done.starts_with("DONE: a1"), "{done}");
    run(
        dir,
        Some("coord"),
        &["assignment", "close", "a1", "--op", "cl1"],
    );

    // Keeping records the cost, and counters and doctor both show it.
    let kept = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "recycle",
            "a1",
            "--op",
            "r0",
            "--keep-build-output",
        ],
    );
    assert!(kept.contains("kept build target"), "{kept}");
    for verb in ["counters", "doctor"] {
        let shown = run(dir, None, &["--json", "assignment", verb]);
        let shown: serde_json::Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(
            shown["build_output"][0]["directories"][0]["status"], "kept",
            "{verb}: {shown}"
        );
        assert!(
            shown["build_output"][0]["allocated_bytes"]
                .as_u64()
                .unwrap()
                >= 100_000,
            "{verb}: {shown}"
        );
    }

    let plan: serde_json::Value = serde_json::from_str(&run(
        dir,
        None,
        &["--json", "assignment", "recycle-plan", "a1"],
    ))
    .unwrap();
    assert_eq!(plan["build_output"][0]["action"], "remove", "{plan}");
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
    assert!(!dir.join("target").exists(), "the build bytes are gone");
    let counters: serde_json::Value =
        serde_json::from_str(&run(dir, None, &["--json", "assignment", "counters"])).unwrap();
    assert_eq!(
        counters["build_output"][0]["allocated_bytes"], 0,
        "{counters}"
    );
    assert_eq!(
        counters["build_output"][0]["directories"][0]["status"],
        "recycled"
    );
}

#[test]
fn observations_and_d50_counters_run_through_the_real_binary() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    run(dir, None, &["init", "--prefix", "human"]);
    run(
        dir,
        None,
        &[
            "assignment",
            "init",
            "--partition",
            "p1",
            "--coordinator-lane",
            "reg/coord",
            "--at",
            "2026-01-01T00:00:00Z",
        ],
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "a1",
            "--op",
            "c1",
            "--at",
            "2026-01-01T00:00:10Z",
        ],
    );
    // An empty log says insufficient data, in words a person will read.
    let counters = run(
        dir,
        None,
        &["assignment", "counters", "--at", "2026-01-15T00:00:00Z"],
    );
    assert!(
        counters.contains("ready-beside-idle-capacity: insufficient-data"),
        "{counters}"
    );
    assert!(
        counters.contains("coordinator-attention: insufficient-data"),
        "{counters}"
    );

    let sample = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "observe",
            "capacity",
            "--op",
            "s1",
            "--idle-partition",
            "other",
            "--idle-lanes",
            "3",
            "--total-lanes",
            "8",
            "--source",
            "roster-command",
            "--at",
            "2026-01-01T06:00:00Z",
        ],
    );
    assert!(
        sample.contains("1 ready (0 held) beside 3 idle lane(s) in other of 8"),
        "{sample}"
    );
    // The retry is the same record, not a second sample.
    let retry = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "observe",
            "capacity",
            "--op",
            "s1",
            "--idle-partition",
            "other",
            "--idle-lanes",
            "3",
            "--total-lanes",
            "8",
            "--source",
            "roster-command",
            "--at",
            "2026-01-02T06:00:00Z",
        ],
    );
    assert_eq!(retry, sample);
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "observe",
            "attention",
            "--op",
            "t1",
            "--minutes",
            "25",
            "--reason",
            "re-dispatched work after a host failure",
            "--source",
            "self-report:coord",
            "--at",
            "2026-01-02T00:00:00Z",
        ],
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "observe",
            "coverage",
            "--op",
            "v1",
            "--counter",
            "coordinator-attention",
            "--from",
            "2026-01-01T00:00:00Z",
            "--until",
            "2026-01-15T00:00:00Z",
            "--source",
            "reconciler",
            "--at",
            "2026-01-15T00:00:00Z",
        ],
    );
    let listing = run(dir, None, &["assignment", "observe", "list"]);
    assert_eq!(listing.lines().count(), 3, "{listing}");

    let counters: serde_json::Value = serde_json::from_str(&run(
        dir,
        None,
        &[
            "--json",
            "assignment",
            "counters",
            "--at",
            "2026-01-15T00:00:00Z",
        ],
    ))
    .unwrap();
    let d50 = &counters["d50"];
    assert_eq!(d50["observations"], 3, "{counters}");
    assert_eq!(d50["capacity"]["samples"], 1);
    assert_eq!(d50["capacity"]["sampled_days"], 1);
    assert_eq!(d50["capacity"]["threshold"]["status"], "insufficient-data");
    assert_eq!(d50["capacity"]["window"]["days"], 14);
    assert_eq!(d50["attention"]["total_minutes"], 25);
    assert_eq!(d50["attention"]["threshold"]["status"], "not-crossed");
    assert_eq!(
        d50["ready_to_claim"]["threshold"]["status"],
        "insufficient-data"
    );
}

#[test]
fn the_cli_refuses_absolute_references_and_says_what_to_name_instead() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a", "c0", &[]);
    run(dir, Some("w1"), &["assignment", "claim", "a", "--op", "k0"]);
    let absolute = "/home/someone/scratch/eval.log";
    let refused = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "evidence",
            "a",
            "--op",
            "e0",
            "--claim-generation",
            "1",
            "--kind",
            "log",
            "--ref",
            absolute,
        ],
    );
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("name a path relative to the repository or the store"),
        "{}",
        text(&refused)
    );
    // The same evidence with a portable spelling lands, and the store
    // never held the absolute one.
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "evidence",
            "a",
            "--op",
            "e1",
            "--claim-generation",
            "1",
            "--kind",
            "log",
            "--ref",
            "assignments/scratch/lane/eval.log",
        ],
    );
    let shown = run(dir, None, &["--json", "assignment", "show", "a"]);
    assert!(
        shown.contains("assignments/scratch/lane/eval.log"),
        "{shown}"
    );
    assert!(!shown.contains(absolute), "{shown}");
    let help = run(dir, None, &["assignment", "evidence", "--help"]);
    assert!(help.contains("absolute local path is refused"), "{help}");
}

#[test]
fn redaction_runs_through_the_real_binary_as_the_coordinator_only() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a", "c0", &[]);
    run(dir, Some("w1"), &["assignment", "claim", "a", "--op", "k0"]);
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "evidence",
            "a",
            "--op",
            "e0",
            "--claim-generation",
            "1",
            "--kind",
            "log",
            "--ref",
            "clean",
        ],
    );
    // The record as a binary from before the reference rule admitted it.
    // Today's door would refuse this spelling, so the test seals it the way
    // that door did: its own fingerprint over the payload, then the hash.
    let events = dir.join(".minibeads/assignments/records/a/events");
    let path = std::fs::read_dir(&events)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            std::fs::read_to_string(path).is_ok_and(|text| text.contains("\"op_id\": \"e0\""))
        })
        .unwrap();
    let mut event: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let absolute = dir
        .join(".minibeads/assignments/scratch/lane/eval.log")
        .display()
        .to_string();
    event["event"]["payload"]["evidence"]["reference"] = serde_json::json!(absolute);
    let fingerprint = serde_json::json!({
        "action": "evidence",
        "assignment_id": "a",
        "actor": ["reg", "w1", "digest-w1"],
        "expected_claim_generation": 1,
        "payload": event["event"]["payload"]["evidence"],
    });
    event["op_fingerprint"] =
        serde_json::json!(minibeads::assignments::canonical_hash(&fingerprint));
    event["hash"] = serde_json::json!(minibeads::assignments::canonical_hash(&event));
    std::fs::write(&path, serde_json::to_string_pretty(&event).unwrap()).unwrap();
    let original = std::fs::read(&path).unwrap();
    let event_id = event["event_id"].as_str().unwrap().to_owned();

    let refused = mb(
        dir,
        Some("w1"),
        &["assignment", "redact", "--op", "redact-1"],
    );
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("not-the-coordinator"),
        "{}",
        text(&refused)
    );

    // A dry run is a read, so --readonly lets it through and it does write
    // nothing, down to the bytes.
    let dry = json(&mb(
        dir,
        Some("coord"),
        &[
            "--json",
            "--readonly",
            "assignment",
            "redact",
            "--op",
            "redact-1",
        ],
    ));
    assert_eq!(dry["dry_run"], serde_json::json!(true));
    assert_eq!(dry["events"].as_array().unwrap().len(), 1, "{dry}");
    assert_eq!(
        dry["events"][0]["changes"][0]["to"],
        serde_json::json!("assignments/scratch/lane/eval.log")
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let unasserted = mb(
        dir,
        Some("coord"),
        &[
            "assignment",
            "redact",
            "--op",
            "redact-1",
            "--event",
            &event_id,
            "--apply",
        ],
    );
    assert!(!unasserted.status.success(), "{}", text(&unasserted));
    assert!(
        text(&unasserted).contains("--assert-unpublished"),
        "{}",
        text(&unasserted)
    );
    assert_eq!(std::fs::read(&path).unwrap(), original);

    let applied = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "redact",
            "--op",
            "redact-1",
            "--event",
            &event_id,
            "--assert-unpublished",
            "--apply",
        ],
    );
    assert!(
        applied.contains("Redacted: 1 event(s) changed"),
        "{applied}"
    );
    let shown = run(dir, None, &["--json", "assignment", "show", "a"]);
    assert!(
        shown.contains("assignments/scratch/lane/eval.log"),
        "{shown}"
    );
    assert!(!shown.contains(&absolute), "{shown}");
    let stored = std::fs::read_to_string(&path).unwrap();
    assert!(stored.contains("mb_redactions"), "{stored}");
    assert!(!stored.contains(&absolute), "{stored}");
    run(dir, None, &["assignment", "doctor"]);

    // The same command again is the interrupted-run route, and it finds
    // nothing left to do.
    let settled = std::fs::read(&path).unwrap();
    let again = json(&mb(
        dir,
        Some("coord"),
        &[
            "--json",
            "assignment",
            "redact",
            "--op",
            "redact-1",
            "--event",
            &event_id,
            "--assert-unpublished",
            "--apply",
        ],
    ));
    assert!(again["events"].as_array().unwrap().is_empty(), "{again}");
    assert_eq!(again["unchanged"].as_array().unwrap().len(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), settled);
    let help = run(dir, None, &["assignment", "redact", "--help"]);
    assert!(help.contains("Dry run by default"), "{help}");
    assert!(help.contains("it doesn't run git"), "{help}");
}

#[test]
fn backfill_runs_through_the_real_binary_as_a_named_act() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    let backfill = [
        "assignment",
        "backfill",
        "core",
        "--op",
        "bf-1",
        "--subject-registry",
        "reg",
        "--subject-lane",
        "w1",
        "--subject-generation-digest",
        "digest-w1",
        "--asserted-state",
        "listed",
        "--source",
        "agentctl-list",
        "--evidence-ref",
        "rosters/2026-12-23.json",
        "--summary",
        "fix the parser",
        "--allocation",
        "scratch-core",
    ];
    // A worker can't record its own work into existence, and the evidence
    // flags aren't optional decoration.
    let refused = mb(dir, Some("w1"), &backfill);
    assert!(!refused.status.success() && text(&refused).contains("not-the-coordinator"));
    let bare = mb(
        dir,
        Some("coord"),
        &[
            "assignment",
            "backfill",
            "core",
            "--op",
            "bf-0",
            "--subject-registry",
            "reg",
            "--subject-lane",
            "w1",
            "--subject-generation-digest",
            "digest-w1",
            "--asserted-state",
            "listed",
            "--source",
            "agentctl-list",
        ],
    );
    assert!(!bare.status.success() && text(&bare).contains("--evidence-ref"));
    let journal_state = mb(
        dir,
        Some("coord"),
        &[
            "assignment",
            "backfill",
            "core",
            "--op",
            "bf-0",
            "--subject-registry",
            "reg",
            "--subject-lane",
            "w1",
            "--subject-generation-digest",
            "digest-w1",
            "--asserted-state",
            "finished",
            "--source",
            "agentctl-list",
            "--evidence-ref",
            "rosters/a.json",
        ],
    );
    assert!(
        !journal_state.status.success()
            && text(&journal_state).contains("rather than a journal state"),
        "{}",
        text(&journal_state)
    );

    let receipt = run(dir, Some("coord"), &backfill);
    assert!(
        receipt.contains("core [queued]")
            && receipt.contains("backfilled=listed subject=reg/w1 (automation-held)")
            && receipt.contains("not dispatched and not claimed")
            && receipt.contains("auto-retire"),
        "{receipt}"
    );
    // An exact retry returns the original record rather than a second one.
    assert_eq!(run(dir, Some("coord"), &backfill), receipt);
    let shown = json(&mb(dir, None, &["--json", "assignment", "show", "core"]));
    assert_eq!(shown["facts"]["backfill"]["provenance"], "backfilled");
    assert_eq!(shown["facts"]["backfill"]["backfilled_by"]["lane"], "coord");
    assert_eq!(shown["facts"]["backfill"]["subject"]["lane"], "w1");
    assert_eq!(
        shown["facts"]["backfill"]["subject"]["agent_generation_digest"],
        "digest-w1"
    );
    assert_eq!(shown["backfill_verification"]["automation_held"], true);
    assert!(shown.get("claim").is_none(), "{shown}");
    assert_eq!(
        run(dir, None, &["assignment", "ready"]),
        "No assignments.\n"
    );

    // The paperwork lane and another worker both name the wrong holder.
    for lane in ["coord", "w2"] {
        let claim = mb(
            dir,
            Some(lane),
            &[
                "assignment",
                "claim",
                "core",
                "--op",
                &format!("claim-{lane}"),
            ],
        );
        assert!(
            !claim.status.success() && text(&claim).contains("wrong holder"),
            "{}",
            text(&claim)
        );
    }
    let plan = run(dir, Some("coord"), &["assignment", "recycle-plan", "core"]);
    assert!(plan.contains("isn't eligible for recycling"), "{plan}");

    // An archived lane arrives queued and unclaimable, and a decision lifts
    // the hold without finishing it.
    let archived = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "backfill",
            "old",
            "--op",
            "bf-2",
            "--subject-registry",
            "reg",
            "--subject-lane",
            "old",
            "--subject-generation-digest",
            "digest-old",
            "--asserted-state",
            "archived",
            "--source",
            "archive-record",
            "--evidence-ref",
            "archive/old.json",
        ],
    );
    assert!(
        archived.contains("old [queued]") && archived.contains("didn't make it finished"),
        "{archived}"
    );
    let claim = mb(
        dir,
        Some("old"),
        &["assignment", "claim", "old", "--op", "claim-old"],
    );
    assert!(!claim.status.success() && text(&claim).contains("archived"));
    let decided = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "backfill-decision",
            "old",
            "--op",
            "decide-old",
            "--reason",
            "the handoff and the archive record agree",
            "--evidence-ref",
            "handoffs/old.md",
        ],
    );
    assert!(
        decided.contains("old [queued]")
            && decided.contains("(person-decision)")
            && decided.contains("moved nothing else"),
        "{decided}"
    );

    // The listed subject verifies its own record, and only a typed finish
    // makes its allocation recyclable.
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "core", "--op", "claim-core"],
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "deliverable",
            "core",
            "--op",
            "d-1",
            "--claim-generation",
            "1",
            "--deliverable",
            "fix",
            "--kind",
            "code",
            "--head",
            "abc123",
        ],
    );
    let done = run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "report",
            "core",
            "--kind",
            "finished",
            "--op",
            "f-1",
            "--claim-generation",
            "1",
            "--deliverable",
            "fix",
            "--handoff-ref",
            "handoffs/core.md",
            "--validation-ref",
            "cargo test",
            "--declared-outputs-collected",
        ],
    );
    assert!(done.starts_with("DONE: core"), "{done}");
    assert!(done.contains("(verified-claim)"), "{done}");
    let recycled = run(
        dir,
        Some("coord"),
        &["assignment", "recycle", "core", "--op", "r-1"],
    );
    assert!(recycled.contains("removed scratch-core"), "{recycled}");
    run(dir, None, &["assignment", "doctor"]);

    // The journal kinds are ones older binaries already know, which is the
    // compatibility choice in one assertion.
    let events = json(&mb(
        dir,
        None,
        &["--json", "assignment", "show", "old", "--events"],
    ));
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"]["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["created", "conflict-recorded", "evidence-added"]);

    let help = run(dir, None, &["assignment", "backfill", "--help"]);
    assert!(help.contains("name the wrong holder"), "{help}");
    assert!(help.contains("rather than a journal state"), "{help}");
    let help = run(dir, None, &["assignment", "backfill-decision", "--help"]);
    assert!(
        help.contains("still have to pass on their own facts"),
        "{help}"
    );
}

#[test]
fn lease_verbs_hold_at_to_the_machine_clock_and_refuse_zero_leases() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a", "c1", &[]);
    let unbounded = |args: &[&str]| {
        let mut command = mb_command(dir, Some("w1"), args);
        command.env_remove("MB_ASSIGNMENT_INJECTED_CLOCK");
        command.output().unwrap()
    };
    // A claim dated 1970 would be born expired, so the next lane could take
    // it with the real clock; a date far ahead would let a takeover judge a
    // live lease expired.
    for stray in ["1970-01-01T00:00:00Z", "2099-01-01T00:00:00Z"] {
        let refused = unbounded(&[
            "assignment",
            "claim",
            "a",
            "--op",
            "claim-stray",
            "--lease-seconds",
            "3600",
            "--at",
            stray,
        ]);
        assert!(!refused.status.success(), "{}", text(&refused));
        assert!(
            text(&refused).contains("at-outside-clock-bound"),
            "{}",
            text(&refused)
        );
    }
    let zero = unbounded(&[
        "assignment",
        "claim",
        "a",
        "--op",
        "claim-zero",
        "--lease-seconds",
        "0",
    ]);
    assert!(!zero.status.success());
    assert!(text(&zero).contains("0 seconds"), "{}", text(&zero));
    // The machine clock, with and without an explicit --at near it, works.
    let ok = unbounded(&[
        "assignment",
        "claim",
        "a",
        "--op",
        "claim-ok",
        "--lease-seconds",
        "3600",
    ]);
    assert!(ok.status.success(), "{}", text(&ok));
}

#[test]
fn every_verb_that_records_at_holds_it_to_the_machine_clock() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a", "c1", &[]);
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "claim",
            "a",
            "--op",
            "k1",
            "--lease-seconds",
            "3600",
        ],
    );
    let unbounded = |lane: &str, args: &[&str]| {
        let mut command = mb_command(dir, Some(lane), args);
        command.env_remove("MB_ASSIGNMENT_INJECTED_CLOCK");
        command.output().unwrap()
    };
    let journal = || {
        json(&mb(
            dir,
            None,
            &["--json", "assignment", "show", "a", "--events"],
        ))["events"]
            .as_array()
            .unwrap()
            .len()
    };
    let before = journal();

    // A holder verb, a coordinator verb, and an observation all write `--at`
    // down as when they happened, and the counters bucket by it. A stray date
    // is refused before anything is written, whichever way it strays.
    let stray_release = [
        "assignment",
        "release",
        "a",
        "--op",
        "r-stray",
        "--claim-generation",
        "1",
        "--at",
        "2099-01-01T00:00:00Z",
    ];
    let stray_create = [
        "assignment",
        "create",
        "b",
        "--op",
        "c-stray",
        "--at",
        "1970-01-01T00:00:00Z",
    ];
    let stray_observation = [
        "assignment",
        "observe",
        "capacity",
        "--op",
        "s-stray",
        "--idle-partition",
        "other",
        "--idle-lanes",
        "3",
        "--source",
        "roster-command",
        "--at",
        "2099-01-01T00:00:00Z",
    ];
    for (lane, args) in [
        ("w1", &stray_release[..]),
        ("coord", &stray_create[..]),
        ("coord", &stray_observation[..]),
    ] {
        let refused = unbounded(lane, args);
        assert!(!refused.status.success(), "{args:?}: {}", text(&refused));
        let message = text(&refused);
        assert!(message.contains("at-outside-clock-bound"), "{message}");
        assert!(message.contains("counters bucket by it"), "{message}");
        assert!(!message.contains("lease expiry"), "{message}");
    }
    assert_eq!(journal(), before, "a refused stray date wrote nothing");
    assert!(!mb(dir, None, &["assignment", "show", "b"]).status.success());
    assert!(
        !run(dir, None, &["assignment", "observe", "list"]).contains("s-stray"),
        "the stray observation wasn't recorded"
    );

    // The refusal came before the store, so the operation id isn't spent: the
    // same release without the stray date goes through on that id.
    let released = unbounded(
        "w1",
        &[
            "assignment",
            "release",
            "a",
            "--op",
            "r-stray",
            "--claim-generation",
            "1",
        ],
    );
    assert!(released.status.success(), "{}", text(&released));
    // A date near the machine clock is still welcome, so a script that read
    // the clock a moment ago isn't turned away.
    let near = (chrono::Utc::now() - chrono::Duration::seconds(30)).to_rfc3339();
    let reclaimed = unbounded(
        "w1",
        &[
            "assignment",
            "claim",
            "a",
            "--op",
            "k2",
            "--lease-seconds",
            "3600",
            "--at",
            &near,
        ],
    );
    assert!(reclaimed.status.success(), "{}", text(&reclaimed));
    let near_release = unbounded(
        "w1",
        &[
            "assignment",
            "release",
            "a",
            "--op",
            "r-near",
            "--claim-generation",
            "2",
            "--at",
            &near,
        ],
    );
    assert!(near_release.status.success(), "{}", text(&near_release));

    // Time modelled on purpose lifts it for all of them, which is what the
    // fixtures and drills set, and a reader's `--at` records nothing, so it
    // was never bounded.
    run(dir, Some("coord"), &stray_create);
    for verb in ["counters", "doctor", "conflicts"] {
        let read = unbounded(
            "coord",
            &["assignment", verb, "--at", "2099-01-01T00:00:00Z"],
        );
        assert!(read.status.success(), "{verb}: {}", text(&read));
    }
}

#[test]
fn a_lock_wait_that_elapses_exits_69_and_names_the_retry() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    // A live holder: this very test process.
    let _held = minibeads::lock::Lock::acquire(&dir.join(".minibeads")).unwrap();
    let mut command = mb_command(dir, Some("coord"), &["assignment", "list"]);
    command.env("MB_LOCK_WAIT_MS", "300");
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(69), "{}", text(&output));
    assert!(text(&output).contains("safe to retry"), "{}", text(&output));
}

#[test]
fn a_coordinator_amends_a_lanes_writable_set_and_the_lane_rechecks_and_finishes() {
    // The scenario that earned the verb: a lane whose work had to touch a
    // file its dispatch didn't list, with no door that could say so.
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(
        dir,
        "lane",
        "c1",
        &[
            "--writable",
            "ext/minibeads/src",
            "--summary",
            "bump the version",
        ],
    );
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "lane", "--op", "k1"],
    );
    std::fs::create_dir_all(dir.join("ext/minibeads/src")).unwrap();
    std::fs::write(dir.join("ext/minibeads/src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(dir.join("ext/minibeads/Cargo.lock"), "# lock\n").unwrap();
    let outputs = ["ext/minibeads/src/lib.rs", "ext/minibeads/Cargo.lock"];

    let check = |op: &str, paths: &[&str]| {
        let mut args = vec![
            "assignment",
            "check-writable",
            "lane",
            "--op",
            op,
            "--claim-generation",
            "1",
            "--root",
            ".",
        ];
        args.extend_from_slice(paths);
        mb(dir, Some("w1"), &args)
    };
    let finish = |op: &str| {
        mb(
            dir,
            Some("w1"),
            &[
                "assignment",
                "report",
                "lane",
                "--kind",
                "finished",
                "--op",
                op,
                "--claim-generation",
                "1",
                "--non-code-output",
                "a report",
                "--handoff-ref",
                "h.md",
                "--validation-ref",
                "read back",
                "--declared-outputs-collected",
            ],
        )
    };
    let blocked = check("k2", &outputs);
    assert_eq!(blocked.status.code(), Some(65), "{}", text(&blocked));
    assert!(text(&blocked).contains("Cargo.lock is outside the declared writable set"));
    assert_eq!(finish("f1").status.code(), Some(75));

    // The holder can't move its own bound, and a coordinator has to say why.
    let amend = |lane: &str, op: &str, extra: &[&str]| {
        let mut args = vec!["assignment", "amend", "lane", "--op", op];
        args.extend_from_slice(extra);
        mb(dir, Some(lane), &args)
    };
    let own = amend(
        "w1",
        "a0",
        &[
            "--add-prefix",
            "ext/minibeads/Cargo.lock",
            "--reason",
            "mine",
        ],
    );
    assert!(
        !own.status.success() && text(&own).contains("not-the-coordinator"),
        "{}",
        text(&own)
    );
    let silent = amend("coord", "a1", &["--add-prefix", "ext/minibeads/Cargo.lock"]);
    assert!(
        !silent.status.success() && text(&silent).contains("--reason"),
        "{}",
        text(&silent)
    );
    let empty = amend("coord", "a2", &["--reason", "nothing named"]);
    assert!(
        !empty.status.success() && text(&empty).contains("names something to change"),
        "{}",
        text(&empty)
    );
    let before = json(&mb(
        dir,
        Some("coord"),
        &["assignment", "show", "lane", "--json"],
    ));
    assert!(before.get("writable_amendments").is_none(), "{before}");

    let line = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "amend",
            "lane",
            "--op",
            "a3",
            "--reason",
            "the version bump has to update the lockfile",
            "--add-prefix",
            "ext/minibeads/Cargo.lock",
        ],
    );
    assert!(
        line.contains("writable-set-amended=1") && line.contains("holder=reg/w1"),
        "{line}"
    );
    let view = json(&mb(
        dir,
        Some("coord"),
        &["assignment", "show", "lane", "--json"],
    ));
    assert_eq!(
        view["facts"]["writable_set"]["prefixes"],
        serde_json::json!(["ext/minibeads/src", "ext/minibeads/Cargo.lock"])
    );
    let amendment = &view["writable_amendments"][0];
    assert_eq!(
        amendment["added"],
        serde_json::json!(["ext/minibeads/Cargo.lock"])
    );
    assert_eq!(
        amendment["reason"],
        "the version bump has to update the lockfile"
    );
    assert_eq!(view["claim"]["generation"], 1, "the lane keeps its claim");

    // The recorded verdict judged the old set, and the refusal says so.
    let stale = finish("f2");
    assert_eq!(stale.status.code(), Some(75), "{}", text(&stale));
    let words = text(&stale);
    assert!(
        words.contains("amended") && words.contains("the version bump has to update the lockfile"),
        "{words}"
    );
    let rechecked = check("k3", &outputs);
    assert!(rechecked.status.success(), "{}", text(&rechecked));
    let done = finish("f3");
    assert!(done.status.success(), "{}", text(&done));
    assert!(text(&done).starts_with("DONE: lane"), "{}", text(&done));

    // Finished work isn't re-judged; reopening is how it comes back under a bound.
    let late = amend(
        "coord",
        "a4",
        &["--add-prefix", "docs", "--reason", "too late"],
    );
    assert!(
        !late.status.success() && text(&late).contains("not-live"),
        "{}",
        text(&late)
    );
}

#[test]
fn amending_is_never_queued_offline_and_its_help_names_every_argument() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "lane", "c1", &["--writable", "src"]);
    let queued = mb(
        dir,
        Some("coord"),
        &[
            "assignment",
            "outbox",
            "queue",
            "lane",
            "--op",
            "q1",
            "--action-json",
            r#"{"kind":"amend","payload":{"added":["x"],"removed":[],"reason":"later"}}"#,
        ],
    );
    assert!(
        !queued.status.success() && text(&queued).contains("queueable intent"),
        "{}",
        text(&queued)
    );
    assert!(!dir
        .join(".minibeads/assignments/outbox")
        .read_dir()
        .is_ok_and(|mut d| d.next().is_some()));

    let help = text(&mb(dir, None, &["assignment", "amend", "--help"]));
    for expected in [
        "--add-prefix",
        "--remove-prefix",
        "--reason",
        "--op",
        "coordinator",
        "lockfile",
        "Example: mb assignment amend",
        "older `mb` refuses every mutation",
    ] {
        assert!(
            help.contains(expected),
            "{expected:?} isn't in the help:\n{help}"
        );
    }
}

/// Help the way a person reads it: one line, single spaces, so a phrase
/// still matches when the source wraps it.
fn help_text(dir: &Path, verb: &[&str]) -> String {
    let mut args = vec!["assignment"];
    args.extend_from_slice(verb);
    args.push("--help");
    let output = mb(dir, None, &args);
    assert!(output.status.success(), "{args:?}: {}", text(&output));
    text(&output)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn help_says_which_verbs_need_the_claim_generation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    let flag = "--claim-generation <CLAIM_GENERATION>";
    let not_the_claim_text = "omit it to take whichever comes next";

    // Holder verbs refuse without it, so their help says required, and not
    // in the words written for `claim`.
    for verb in [
        &["renew"][..],
        &["release"],
        &["check-writable"],
        &["report"],
    ] {
        let help = help_text(dir, verb);
        assert!(
            help.contains(&format!("{flag} Required: the claim generation you hold")),
            "{verb:?}: {help}"
        );
        assert!(!help.contains(not_the_claim_text), "{verb:?}: {help}");
    }
    // Records both sides may add to: required of the holder, a fence for a
    // coordinator.
    for verb in [
        &["evidence"][..],
        &["deliverable"],
        &["deliverable-head"],
        &["link-message"],
    ] {
        let help = help_text(dir, verb);
        assert!(
            help.contains(&format!("{flag} Required from the holder")),
            "{verb:?}: {help}"
        );
        assert!(
            help.contains("A coordinator may omit it"),
            "{verb:?}: {help}"
        );
    }
    // Coordinator-only verbs take it as an optional fence.
    for verb in [
        &["close"][..],
        &["reopen"],
        &["abandon"],
        &["amend"],
        &["recycle"],
        &["resolve-merge"],
        &["backfill-decision"],
        &["dep", "add"],
        &["dep", "remove"],
    ] {
        let help = help_text(dir, verb);
        assert!(
            help.contains(&format!("{flag} Optional fence for a coordinator")),
            "{verb:?}: {help}"
        );
    }
    // The verbs that are their own cases.
    let claim = help_text(dir, &["claim"]);
    assert!(claim.contains("Optional fence: the generation this claim will hand out"));
    assert!(claim.contains(not_the_claim_text), "{claim}");
    assert!(help_text(dir, &["takeover"])
        .contains("Not read by this verb: the fence is --expected-generation"));
    assert!(help_text(dir, &["state"]).contains("Required for every target but released"));

    // The help isn't promising what the doors don't do: a holder without it
    // is refused by name, and a coordinator without it is not.
    create(dir, "a", "c1", &[]);
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a", "--op", "cl-a"],
    );
    let renew = mb(dir, Some("w1"), &["assignment", "renew", "a", "--op", "r1"]);
    assert!(
        !renew.status.success() && text(&renew).contains("missing-claim-generation"),
        "{}",
        text(&renew)
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "evidence",
            "a",
            "--op",
            "e1",
            "--kind",
            "note",
            "--text",
            "from the coordinator",
        ],
    );
}

#[test]
fn state_help_says_what_released_is() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    let state = help_text(dir, &["state"]);
    for expected in [
        "`released` is terminal and coordinator-only",
        "isn't the `release` verb",
        "returns the work to queued",
        "`blocked`, `waiting`, and `reopened` aren't state names",
        "--to <TO> State to move to: working, ready-review, ready-gate, or landing for the holder; released for a coordinator",
    ] {
        assert!(state.contains(expected), "{expected:?} isn't in:\n{state}");
    }
    // It's not listed among the intermediate states any more.
    assert!(!state
        .contains("intermediate state (working, ready-review, ready-gate, landing, released)"));
    let release = help_text(dir, &["release"]);
    assert!(release.contains("isn't `state --to released`"), "{release}");

    // And it does what the help says: a coordinator's released lands in a
    // state nobody can claim, while the holder's release returns work to queued.
    create(dir, "a", "c1", &[]);
    create(dir, "b", "c2", &[]);
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a", "--op", "cl-a"],
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "release",
            "a",
            "--op",
            "rel-a",
            "--claim-generation",
            "1",
        ],
    );
    assert!(run(dir, None, &["assignment", "show", "a"]).contains("[queued]"));
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "state",
            "b",
            "--to",
            "released",
            "--op",
            "st-b",
        ],
    );
    assert!(run(dir, None, &["assignment", "show", "b"]).contains("[released]"));
    let claim = mb(
        dir,
        Some("w2"),
        &["assignment", "claim", "b", "--op", "cl-b"],
    );
    assert!(
        !claim.status.success() && text(&claim).contains("nothing live to claim"),
        "{}",
        text(&claim)
    );
    // A worker can't set it.
    let worker = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "state",
            "a",
            "--to",
            "released",
            "--op",
            "st-a",
        ],
    );
    assert!(
        !worker.status.success() && text(&worker).contains("not-the-coordinator"),
        "{}",
        text(&worker)
    );
}

#[test]
fn doctor_counts_the_outbox_and_says_so() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "a", "c1", &[]);
    create(dir, "b", "c2", &[]);

    // Two queued assignments and an empty outbox must not read as "0 queued".
    let headline = |dir: &Path| {
        run(dir, None, &["assignment", "doctor"])
            .lines()
            .next()
            .unwrap()
            .to_owned()
    };
    let before = headline(dir);
    assert!(before.contains("2 assignments"), "{before}");
    assert!(before.ends_with("0 in the outbox"), "{before}");
    assert!(!before.contains("queued"), "{before}");

    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "a", "--op", "cl-a"],
    );
    run(
        dir,
        Some("w1"),
        &[
            "assignment",
            "outbox",
            "queue",
            "a",
            "--op",
            "q1",
            "--action-json",
            r#"{"kind":"evidence","payload":{"evidence_id":"e1","kind":"note","text":"offline"}}"#,
        ],
    );
    let after = headline(dir);
    assert!(after.ends_with("1 in the outbox"), "{after}");
    // The JSON key is what it always was.
    assert_eq!(
        json(&mb(dir, None, &["--json", "assignment", "doctor"]))["outbox"],
        1
    );
    assert!(help_text(dir, &["doctor"]).contains("It isn't a count of queued assignments"));
}

#[test]
fn conflicts_name_the_holder_and_the_caller_apart() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    setup(dir);
    create(dir, "held", "c1", &[]);
    create(dir, "free", "c2", &[]);
    run(
        dir,
        Some("w1"),
        &["assignment", "claim", "held", "--op", "cl-held"],
    );

    // w2 holds nothing, and three of its attempts are refused: a stale
    // claim on unheld work, a stale claim on held work, a duplicate claim.
    for (id, op, extra) in [
        ("free", "s1", &["--claim-generation", "5"][..]),
        ("held", "s2", &["--claim-generation", "5"][..]),
        ("held", "d1", &[][..]),
    ] {
        let mut args = vec!["assignment", "claim", id, "--op", op];
        args.extend_from_slice(extra);
        assert!(!mb(dir, Some("w2"), &args).status.success(), "{args:?}");
    }

    let listing = run(dir, None, &["assignment", "conflicts"]);
    let line = |name: &str, needle: &str| {
        listing
            .lines()
            .find(|l| l.starts_with(name) && l.contains(needle))
            .unwrap_or_else(|| panic!("no {name} line with {needle:?}:\n{listing}"))
            .to_owned()
    };
    // Unheld work has no holder, and the caller isn't named as one.
    let free = line("stale-claim", "claim on free to hand out");
    assert!(free.ends_with("(attempted by: reg/w2)"), "{free}");
    assert!(!free.contains("holder:"), "{free}");
    // Held work names its real holder and, apart from it, the caller.
    let held = line("stale-claim", "claim on held to hand out");
    assert!(
        held.ends_with("(holder: reg/w1; attempted by: reg/w2)"),
        "{held}"
    );
    let duplicate = line("duplicate-claim", "held is already held by reg/w1");
    assert!(
        duplicate.ends_with("(holder: reg/w1; attempted by: reg/w2)"),
        "{duplicate}"
    );

    // The JSON says the same, with no holder key for unheld work.
    let all = json(&mb(dir, None, &["--json", "assignment", "conflicts"]));
    let of = |assignment: &str, name: &str| {
        all.as_array()
            .unwrap()
            .iter()
            .find(|c| c["assignment_id"] == assignment && c["name"] == name)
            .unwrap_or_else(|| panic!("{name} on {assignment}: {all}"))
            .clone()
    };
    let free = of("free", "stale-claim");
    assert!(free.get("holder").is_none(), "{free}");
    assert_eq!(free["attempted_by"], "reg/w2");
    assert_eq!(of("held", "stale-claim")["holder"], "reg/w1");
    assert_eq!(of("held", "duplicate-claim")["holder"], "reg/w1");
    assert_eq!(of("held", "duplicate-claim")["attempted_by"], "reg/w2");

    let help = help_text(dir, &["conflicts"]);
    assert!(help.contains("`attempted_by`, never the holder"), "{help}");
}

#[test]
fn export_and_export_status_run_through_the_real_binary() {
    // The deadline belongs to the attempt that carried it. The receipt
    // prints it, and the later status reading must not, since handing a
    // coordinator a timeline that's already over is what removing the
    // field was for. No library test can see either printing.
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    run(dir, None, &["init", "--prefix", "human"]);
    // The tempdir stands in for the project harness.
    let outputs = dir.join("ignored/experiments/outputs");
    let cold = dir.join("ignored/experiments/outputs-cold");
    run(
        dir,
        None,
        &[
            "assignment",
            "init",
            "--partition",
            "p1",
            "--coordinator-lane",
            "reg/coord",
            "--outputs-root",
            outputs.to_str().unwrap(),
            "--cold-root",
            cold.to_str().unwrap(),
            "--outputs-lane-quota-bytes",
            "10000",
            "--outputs-aggregate-quota-bytes",
            "100000",
            "--outputs-salvage-quota-bytes",
            "10000",
            "--at",
            "2026-01-01T00:00:00Z",
        ],
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "a1",
            "--op",
            "c1",
            "--at",
            "2026-01-01T00:00:10Z",
            "--output",
            "handoff=coordination-text:handoff.md",
            "--output",
            "evidence=large-evidence:evidence.bin",
        ],
    );
    let slot = dir.join("slot");
    std::fs::create_dir_all(&slot).unwrap();
    std::fs::write(slot.join("handoff.md"), "the handoff\n").unwrap();
    std::fs::write(slot.join("evidence.bin"), b"evidence bytes").unwrap();
    std::fs::write(slot.join("undeclared.txt"), "never declared").unwrap();
    let receipt = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "export",
            "a1",
            "--op",
            "export-1",
            "--at",
            "2026-01-01T00:01:00Z",
            "--slot-root",
            slot.to_str().unwrap(),
            "--commit",
            "abc123",
            "--owner-record",
            "lane-w1",
            "--expires-at",
            "2026-02-01T00:00:00Z",
            "--t0",
            "2026-01-01T00:00:00Z",
            "--quiesce-seconds",
            "300",
            "--export-seconds",
            "1200",
        ],
    );
    assert!(
        receipt.contains("a1: exported (teardown allowed)"),
        "{receipt}"
    );
    assert!(receipt.contains("exported a1 handoff"), "{receipt}");
    assert!(receipt.contains("exported a1 evidence"), "{receipt}");
    assert!(
        receipt.contains("sha256=") && receipt.contains("local-only:"),
        "{receipt}"
    );
    assert!(
        receipt.contains("stay local only") && receipt.contains("nothing was uploaded"),
        "no bucket means the receipt says so: {receipt}"
    );
    assert!(
        receipt.contains("deadline 2026-01-01T00:25:00"),
        "the attempt's own deadline: {receipt}"
    );

    std::fs::remove_dir_all(&slot).unwrap();
    let reading = run(
        dir,
        None,
        &["assignment", "export-status", "--op", "export-1"],
    );
    // The reading holds everything and still doesn't allow teardown,
    // in either spelling. The fresh receipt above could say so because
    // that call read the slot; this one can't see the slot at all.
    assert!(reading.contains("a1: exported"), "{reading}");
    assert!(
        !reading.contains("teardown allowed"),
        "a reading authorizes nothing: {reading}"
    );
    assert!(
        reading.contains("doesn't authorize teardown")
            && reading.contains("only a fresh export receipt does"),
        "{reading}"
    );
    assert!(reading.contains("exported a1 handoff"), "{reading}");
    assert!(
        reading.contains("framed 2026-01-01T00:01:00")
            && reading.contains("bytes asked for until 2026-02-01T00:00:00"),
        "the frame's own dates: {reading}"
    );
    assert!(reading.contains("stay local only"), "{reading}");
    assert!(
        !reading.contains("deadline"),
        "a reading isn't an attempt: {reading}"
    );
    let reading = json(&mb(
        dir,
        None,
        &["--json", "assignment", "export-status", "--op", "export-1"],
    ));
    assert_eq!(reading["status"], "exported");
    assert!(
        reading.get("teardown_allowed").is_none(),
        "absent, not false, since the bytes really landed: {reading}"
    );
    assert_eq!(reading["recorded_at"], "2026-01-01T00:01:00Z");
    assert_eq!(reading["expires_at"], "2026-02-01T00:00:00Z");
    assert!(reading.get("deadline").is_none(), "{reading}");

    // That id covered one attempt. Reusing it collects nothing and exits
    // 3 with the refusal printed, rather than answering exported from
    // the journal over a slot that isn't there any more.
    let spent = mb(
        dir,
        Some("coord"),
        &[
            "assignment",
            "export",
            "a1",
            "--op",
            "export-1",
            "--at",
            "2026-01-01T00:01:10Z",
            "--slot-root",
            slot.to_str().unwrap(),
            "--commit",
            "abc123",
            "--owner-record",
            "lane-w1",
            "--expires-at",
            "2026-02-01T00:00:00Z",
        ],
    );
    assert_eq!(spent.status.code(), Some(3), "{}", text(&spent));
    assert!(
        text(&spent).contains("a1: refused")
            && text(&spent).contains("export-operation-spent")
            && text(&spent).contains("fresh operation"),
        "{}",
        text(&spent)
    );

    // An empty file isn't a present rescue through the binary either,
    // and a complete proof inside its deadline settles a clean lane once
    // the reaper takes that file away.
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "a2",
            "--op",
            "c2",
            "--at",
            "2026-01-01T00:01:15Z",
            "--output",
            "handoff=coordination-text:handoff.md",
            "--output",
            "rescue=rescue-bundle:rescue.bundle",
        ],
    );
    let slot2 = dir.join("slot2");
    std::fs::create_dir_all(&slot2).unwrap();
    std::fs::write(slot2.join("handoff.md"), "hi\n").unwrap();
    std::fs::write(slot2.join("rescue.bundle"), "").unwrap();
    let export_a2 = |op: &str, at: &str, extra: &[&str]| {
        let mut args = vec![
            "assignment",
            "export",
            "a2",
            "--op",
            op,
            "--at",
            at,
            "--slot-root",
            slot2.to_str().unwrap(),
            "--commit",
            "abc123",
            "--owner-record",
            "lane-w2",
            "--expires-at",
            "2026-02-01T00:00:00Z",
            "--rescue-required",
        ];
        args.extend_from_slice(extra);
        mb(dir, Some("coord"), &args)
    };
    let malformed = export_a2("export-2", "2026-01-01T00:01:20Z", &[]);
    assert_eq!(malformed.status.code(), Some(3), "{}", text(&malformed));
    assert!(
        text(&malformed).contains("rescue-bundle-malformed")
            && text(&malformed).contains("git bundle verify"),
        "{}",
        text(&malformed)
    );
    let proof = r#"{"head":"abc123","upstream":"origin/main","ahead":0,"behind":2,"porcelain_status":"","unpushed_refs":0,"stash_entries":0,"quiesced_at":"2026-01-01T00:00:25Z","captured_at":"2026-01-01T00:00:28Z"}"#;
    let timeline = [
        "--empty-rescue-json",
        proof,
        "--t0",
        "2026-01-01T00:00:00Z",
        "--quiesce-seconds",
        "300",
        "--export-seconds",
        "1200",
    ];
    // Something standing where the bundle belongs blocks that proof,
    // whatever shape it's in, and keeps its own name rather than
    // borrowing the missing one.
    std::fs::remove_file(slot2.join("rescue.bundle")).unwrap();
    std::fs::create_dir(slot2.join("rescue.bundle")).unwrap();
    let standing = export_a2("export-standing", "2026-01-01T00:01:25Z", &timeline);
    assert_eq!(standing.status.code(), Some(3), "{}", text(&standing));
    assert!(
        text(&standing).contains("output-not-a-file")
            && text(&standing).contains("refused whole")
            && !text(&standing).contains("teardown allowed)"),
        "{}",
        text(&standing)
    );
    std::fs::remove_dir(slot2.join("rescue.bundle")).unwrap();
    let clean = export_a2("export-3", "2026-01-01T00:01:30Z", &timeline);
    assert!(clean.status.success(), "{}", text(&clean));
    assert!(
        text(&clean).contains("a2: exported (teardown allowed)")
            && text(&clean).contains("0 unpushed refs and 0 stash entries"),
        "{}",
        text(&clean)
    );
    // Only the coordinator raises the lane's bound, and the raise shows
    // in the assignment's history rather than in a config edit.
    let refused = mb(
        dir,
        Some("w1"),
        &[
            "assignment",
            "raise-outputs-lane-bound",
            "a1",
            "--op",
            "raise-w",
            "--at",
            "2026-01-01T00:02:00Z",
            "--owner-record",
            "lane-w1",
            "--bound-bytes",
            "20000",
            "--reason",
            "I need it",
        ],
    );
    assert!(!refused.status.success(), "{}", text(&refused));
    assert!(
        text(&refused).contains("not-the-coordinator"),
        "{}",
        text(&refused)
    );
    let raised = run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "raise-outputs-lane-bound",
            "a1",
            "--op",
            "raise-1",
            "--at",
            "2026-01-01T00:03:00Z",
            "--owner-record",
            "lane-w1",
            "--bound-bytes",
            "20000",
            "--reason",
            "the evidence is the deliverable",
        ],
    );
    assert!(
        raised.contains("lane bound 10000 -> 20000 bytes"),
        "{raised}"
    );
    let view = json(&mb(dir, None, &["--json", "assignment", "show", "a1"]));
    assert_eq!(view["output_lane_bound_raises"][0]["bound_bytes"], 20000);
    assert_eq!(
        view["output_lane_bound_raises"][0]["previous_bound_bytes"],
        10000
    );
    assert_eq!(view["output_lane_bound_raises"][0]["owner"], "lane-w1");

    // Half a Manifold pair names the missing half, on a store of its own.
    let temp2 = tempfile::tempdir().unwrap();
    let dir2 = temp2.path();
    run(dir2, None, &["init", "--prefix", "human"]);
    let init = |cold: &[&str]| {
        let mut args = vec![
            "assignment",
            "init",
            "--partition",
            "p1",
            "--outputs-root",
            "../ignored/experiments/outputs",
            "--outputs-lane-quota-bytes",
            "10000",
            "--outputs-aggregate-quota-bytes",
            "100000",
            "--outputs-salvage-quota-bytes",
            "10000",
        ];
        args.extend_from_slice(cold);
        mb(dir2, None, &args)
    };
    let refused = init(&["--manifold-bucket", "project-bucket"]);
    assert!(
        text(&refused).contains("manifold-prefix-required"),
        "{}",
        text(&refused)
    );
    let refused = init(&["--manifold-prefix", "agent-utils/outputs"]);
    assert!(
        text(&refused).contains("manifold-bucket-required"),
        "{}",
        text(&refused)
    );
    let refused = init(&[]);
    assert!(
        text(&refused).contains("outputs-cold-not-configured"),
        "{}",
        text(&refused)
    );
    // A relative root resolves against the beads directory, so the
    // leading .. is the checkout that holds the store.
    let ok = init(&[
        "--manifold-bucket",
        "project-bucket",
        "--manifold-prefix",
        "agent-utils/outputs",
    ]);
    assert!(ok.status.success(), "{}", text(&ok));

    // An operation the channel never saw still answers, and exits 3.
    let missing = mb(dir, None, &["assignment", "export-status", "--op", "never"]);
    assert_eq!(missing.status.code(), Some(3), "{}", text(&missing));
    assert!(!text(&missing).contains("deadline"), "{}", text(&missing));
    assert!(
        !text(&missing).contains("framed 2"),
        "no frame, no invented dates: {}",
        text(&missing)
    );

    // The help says it in so many words, since a status that looks
    // like a receipt's is how a stale attempt gets deleted on.
    let help = help_text(dir, &["export-status"]);
    assert!(
        help.contains("carries no teardown_allowed")
            && help.contains("Only a fresh export receipt")
            && help.contains("attempts can disagree")
            && help.contains("still read as held until a prune proves them gone")
            && help.contains("latest attempt doesn't automatically govern"),
        "{help}"
    );
    let help = help_text(dir, &["export"]);
    assert!(
        help.contains("only answer that carries teardown_allowed")
            && help.contains("a symlink, a directory, or a bundle nobody can read"),
        "{help}"
    );
}

#[test]
fn export_operations_list_every_frame_through_the_real_binary() {
    // The shape a reconciling coordinator parses: one JSON report whose
    // entries are export-status readings whole, an exit 0 even when an
    // old attempt only landed half of itself, and an error rather than
    // an empty list for work this store doesn't hold. No library test
    // can see any of those three.
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    run(dir, None, &["init", "--prefix", "human"]);
    let outputs = dir.join("ignored/experiments/outputs");
    let cold = dir.join("ignored/experiments/outputs-cold");
    run(
        dir,
        None,
        &[
            "assignment",
            "init",
            "--partition",
            "p1",
            "--coordinator-lane",
            "reg/coord",
            "--outputs-root",
            outputs.to_str().unwrap(),
            "--cold-root",
            cold.to_str().unwrap(),
            "--outputs-lane-quota-bytes",
            "10000",
            "--outputs-aggregate-quota-bytes",
            "100000",
            "--outputs-salvage-quota-bytes",
            "10000",
            "--at",
            "2026-01-01T00:00:00Z",
        ],
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "a1",
            "--op",
            "c1",
            "--at",
            "2026-01-01T00:00:10Z",
            "--output",
            "handoff=coordination-text:handoff.md",
            "--output",
            "evidence=large-evidence:evidence.bin",
        ],
    );
    run(
        dir,
        Some("coord"),
        &[
            "assignment",
            "create",
            "a2",
            "--op",
            "c2",
            "--at",
            "2026-01-01T00:00:11Z",
            "--output",
            "handoff=coordination-text:handoff.md",
        ],
    );
    let slot = dir.join("slot");
    std::fs::create_dir_all(&slot).unwrap();
    std::fs::write(slot.join("handoff.md"), "the handoff\n").unwrap();
    let export = |op: &str, at: &str| {
        mb(
            dir,
            Some("coord"),
            &[
                "assignment",
                "export",
                "a1",
                "--op",
                op,
                "--at",
                at,
                "--slot-root",
                slot.to_str().unwrap(),
                "--commit",
                "abc123",
                "--owner-record",
                "lane-w1",
                "--expires-at",
                "2026-02-01T00:00:00Z",
            ],
        )
    };
    // Partial, then spent on reuse, then a fresh attempt far enough
    // ahead in the numbering that probing would have given up first,
    // and a longer incarnation that starts with the same text.
    let partial = export("export:inc-1:9", "2026-01-01T00:01:00Z");
    assert_eq!(partial.status.code(), Some(3), "{}", text(&partial));
    std::fs::write(slot.join("evidence.bin"), b"evidence bytes").unwrap();
    let spent = export("export:inc-1:9", "2026-01-01T00:01:10Z");
    assert_eq!(spent.status.code(), Some(3), "{}", text(&spent));
    assert!(
        text(&spent).contains("export-operation-spent"),
        "{}",
        text(&spent)
    );
    assert!(export("export:inc-1:20", "2026-01-01T00:01:20Z")
        .status
        .success());
    assert!(export("export:inc-10:1", "2026-01-01T00:01:30Z")
        .status
        .success());

    let listing = mb(
        dir,
        None,
        &[
            "--readonly",
            "--json",
            "assignment",
            "export-operations",
            "a1",
        ],
    );
    assert!(
        listing.status.success(),
        "a listing that ran succeeds whatever an old attempt did: {}",
        text(&listing)
    );
    let report = json(&listing);
    assert_eq!(report["assignment_id"], "a1");
    assert!(report.get("op_prefix").is_none(), "{report}");
    let operations = report["operations"].as_array().unwrap();
    assert_eq!(
        operations
            .iter()
            .map(|reading| reading["operation_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["export:inc-1:9", "export:inc-1:20", "export:inc-10:1"],
        "the spent reuse adds no entry and the gap hides nothing"
    );
    assert_eq!(
        operations
            .iter()
            .map(|reading| reading["status"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["partial", "exported", "exported"]
    );
    assert!(
        operations
            .iter()
            .all(|reading| reading.get("teardown_allowed").is_none()),
        "no entry authorizes teardown, exported ones included: {report}"
    );
    assert_eq!(operations[0]["recorded_at"], "2026-01-01T00:01:00Z");
    assert_eq!(operations[0]["expires_at"], "2026-02-01T00:00:00Z");
    assert_eq!(operations[0]["remaining"][0]["name"], "output-not-held");
    assert_eq!(operations[0]["remaining"][0]["output_id"], "evidence");
    // The entry is the single reading whole, as the same JSON.
    // That verb still exits 3 for a partial, because there the status
    // is the answer, and both readings run under --readonly.
    let single = mb(
        dir,
        None,
        &[
            "--readonly",
            "--json",
            "assignment",
            "export-status",
            "--op",
            "export:inc-1:9",
        ],
    );
    assert_eq!(single.status.code(), Some(3), "{}", text(&single));
    assert_eq!(operations[0], json(&single));

    // The separator belongs in the prefix, so inc-1 doesn't leak inc-10.
    let report = json(&mb(
        dir,
        None,
        &[
            "--json",
            "assignment",
            "export-operations",
            "a1",
            "--op-prefix",
            "export:inc-1:",
        ],
    ));
    assert_eq!(report["op_prefix"], "export:inc-1:");
    assert_eq!(
        report["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|reading| reading["operation_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["export:inc-1:9", "export:inc-1:20"]
    );
    let human = run(
        dir,
        None,
        &[
            "assignment",
            "export-operations",
            "a1",
            "--op-prefix",
            "export:inc-1:",
        ],
    );
    assert!(human.contains("export:inc-1:9: partial"), "{human}");
    assert!(human.contains("export:inc-1:20: exported"), "{human}");
    assert!(human.contains("remaining output-not-held"), "{human}");
    assert!(
        !human.contains("teardown allowed")
            && !human.contains("teardown not allowed")
            && human.contains("doesn't authorize teardown"),
        "the list grants nothing in either direction: {human}"
    );
    assert!(human.contains("framed 2026-01-01T00:01:00"), "{human}");
    assert!(!human.contains("inc-10"), "{human}");
    assert!(human.contains("stay local only"), "{human}");

    // Work that exists and framed nothing lists empty. Work this store
    // doesn't hold errors, so a mistyped id can't read as reconciled.
    let report = json(&mb(
        dir,
        None,
        &["--json", "assignment", "export-operations", "a2"],
    ));
    assert_eq!(report["assignment_id"], "a2");
    assert_eq!(report["operations"], serde_json::json!([]));
    let human = run(dir, None, &["assignment", "export-operations", "a2"]);
    assert!(
        human.contains("a2: no framed export operations."),
        "{human}"
    );
    let unknown = mb(dir, None, &["assignment", "export-operations", "nope"]);
    assert_eq!(unknown.status.code(), Some(1), "{}", text(&unknown));
    assert!(
        text(&unknown).contains("no assignment nope in this store"),
        "{}",
        text(&unknown)
    );

    // The lane runs on after an exported attempt, rewrites its
    // handoff, and loses the evidence. The listing then holds an
    // exported attempt beside a later partial one, and neither one
    // settles whether today's slot may die.
    std::fs::write(slot.join("handoff.md"), "handoff v2\n").unwrap();
    std::fs::remove_file(slot.join("evidence.bin")).unwrap();
    let fresh_export = |op: &str, at: &str| {
        mb(
            dir,
            Some("coord"),
            &[
                "--json",
                "assignment",
                "export",
                "a1",
                "--op",
                op,
                "--at",
                at,
                "--slot-root",
                slot.to_str().unwrap(),
                "--commit",
                "abc123",
                "--owner-record",
                "lane-w1",
                "--expires-at",
                "2026-02-01T00:00:00Z",
            ],
        )
    };
    let partial = fresh_export("export:inc-1:21", "2026-01-01T00:02:00Z");
    assert_eq!(partial.status.code(), Some(3), "{}", text(&partial));
    let receipt = json(&partial);
    assert_eq!(receipt["status"], "partial");
    assert_eq!(
        receipt["teardown_allowed"], false,
        "a fresh receipt still carries it: {receipt}"
    );
    let report = json(&mb(
        dir,
        None,
        &[
            "--json",
            "assignment",
            "export-operations",
            "a1",
            "--op-prefix",
            "export:inc-1:",
        ],
    ));
    let operations = report["operations"].as_array().unwrap();
    assert_eq!(
        operations
            .iter()
            .map(|reading| {
                (
                    reading["operation_id"].as_str().unwrap(),
                    reading["status"].as_str().unwrap(),
                )
            })
            .collect::<Vec<_>>(),
        [
            ("export:inc-1:9", "partial"),
            ("export:inc-1:20", "exported"),
            ("export:inc-1:21", "partial")
        ],
        "the exported attempt keeps its reading beside the later partial"
    );
    assert!(
        operations
            .iter()
            .all(|reading| reading.get("teardown_allowed").is_none()),
        "{report}"
    );
    let single = mb(
        dir,
        None,
        &[
            "--json",
            "assignment",
            "export-status",
            "--op",
            "export:inc-1:20",
        ],
    );
    assert!(single.status.success(), "{}", text(&single));
    let single = json(&single);
    assert_eq!(single["status"], "exported");
    assert!(single.get("teardown_allowed").is_none(), "{single}");
    // Restoring the evidence revives no old reading into a licence.
    // A fresh export reads the slot again, and its receipt is the one
    // answer that allows teardown.
    std::fs::write(slot.join("evidence.bin"), b"evidence bytes").unwrap();
    let fresh = fresh_export("export:inc-1:22", "2026-01-01T00:03:00Z");
    assert!(fresh.status.success(), "{}", text(&fresh));
    let receipt = json(&fresh);
    assert_eq!(receipt["status"], "exported");
    assert_eq!(receipt["teardown_allowed"], true, "{receipt}");

    let help = help_text(dir, &["export-operations"]);
    assert!(
        help.contains("exact set from one locked journal snapshot"),
        "{help}"
    );
    assert!(help.contains("exits 0 whatever the attempts did"), "{help}");
    assert!(help.contains("include the separator"), "{help}");
    assert!(
        help.contains("No entry carries teardown_allowed")
            && help.contains("Only a fresh export receipt")
            && help.contains("attempts can disagree")
            && help.contains("still read as held until a prune proves them gone")
            && help.contains("latest attempt doesn't automatically govern")
            && help.contains("rather than picking a winner here"),
        "{help}"
    );
}
