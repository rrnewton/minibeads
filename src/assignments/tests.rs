//! The thirteen laws, plus separation, partition, lane, and guard tests.
//! Every clock reading is injected, so nothing here can flake on a hot machine.

use super::*;
use crate::storage::{IssueStorageLayout, Storage};
use crate::types::IssueType;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const BASE: i64 = 1_800_000_000;

struct Fixture {
    _temp: tempfile::TempDir,
    beads: PathBuf,
    scratch: PathBuf,
    store: AssignmentStore,
    ops: Cell<u64>,
}

fn actor(lane: &str, digest: &str) -> Actor {
    let mut actor = Actor::new("test-registry", lane, digest).unwrap();
    actor.display_name = Some(lane.to_owned());
    actor
}
fn coord() -> Actor {
    actor("coord", "digest-coord")
}
fn worker() -> Actor {
    actor("w1", "digest-w1")
}
fn worker2() -> Actor {
    actor("w2", "digest-w2")
}
fn id(value: &str) -> AssignmentId {
    AssignmentId::parse(value).unwrap()
}
fn at(seconds: i64) -> Timestamp {
    Timestamp::from_unix_seconds(BASE + seconds)
}

impl Fixture {
    fn bare() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let beads = temp.path().join(".minibeads");
        Storage::init(
            beads.clone(),
            Some("human".into()),
            false,
            IssueStorageLayout::Flat,
        )
        .unwrap();
        Self {
            scratch: temp.path().join("allocations"),
            store: AssignmentStore::new(beads.clone()),
            beads,
            _temp: temp,
            ops: Cell::new(0),
        }
    }
    fn new() -> Self {
        let fixture = Self::bare();
        fixture.init_assignments(true);
        fixture
    }
    fn init_assignments(&self, scratch: bool) {
        self.store
            .init(InitRequest {
                partition: PartitionId::parse("p1").unwrap(),
                at: at(0),
                op_id: None,
                scratch_root: scratch.then(|| self.scratch.clone()),
                lane_exemptions: vec![LaneExemption {
                    registry: RegistryId::parse("test-registry").unwrap(),
                    lane: LaneId::parse("coord").unwrap(),
                    kind: ExemptionKind::Coordinator,
                }],
            })
            .unwrap();
    }
    fn m(&self, actor: Actor, seconds: i64) -> Mutation {
        self.ops.set(self.ops.get() + 1);
        Mutation::new(
            OpId::parse(&format!("op-{}", self.ops.get())).unwrap(),
            actor,
            at(seconds),
        )
    }
    fn facts(&self) -> DispatchFacts {
        DispatchFacts::new(PartitionId::parse("p1").unwrap(), "worker")
    }
    fn dispatch(&self, name: &str) -> AssignmentView {
        self.store
            .create(&self.m(coord(), 10), Some(id(name)), self.facts())
            .unwrap()
    }
    fn dispatch_with(&self, name: &str, change: impl FnOnce(&mut DispatchFacts)) -> AssignmentView {
        let mut facts = self.facts();
        change(&mut facts);
        self.store
            .create(&self.m(coord(), 10), Some(id(name)), facts)
            .unwrap()
    }
    fn working(&self, name: &str) -> AssignmentView {
        self.dispatch(name);
        self.store
            .claim(&self.m(worker(), 20), &id(name), 3_600)
            .unwrap()
    }
    fn evidence(&self, name: &str, evidence_id: &str, text: &str) -> AssignmentView {
        self.store
            .add_evidence(
                &self.m(worker(), 30),
                &id(name),
                Evidence {
                    evidence_id: EvidenceId::parse(evidence_id).unwrap(),
                    kind: EvidenceKind::parse("note").unwrap(),
                    reference: String::new(),
                    text: text.to_owned(),
                    supersedes: None,
                },
            )
            .unwrap()
    }
    fn deliverable(&self, name: &str, deliverable: &str) -> AssignmentView {
        self.store
            .add_deliverable(
                &self.m(worker(), 30),
                &id(name),
                Deliverable {
                    deliverable_id: DeliverableId::parse(deliverable).unwrap(),
                    kind: "code".into(),
                    description: "the thing".into(),
                    heads: vec![DeliverableHead {
                        head: "abc123".into(),
                        note: String::new(),
                    }],
                },
            )
            .unwrap()
    }
    fn finish(&self, name: &str, deliverable: &str) -> ReportOutcome {
        self.store
            .report_finished(
                &self.m(worker(), 40),
                &id(name),
                finish_request(deliverable),
            )
            .unwrap()
    }
    fn completed(&self, name: &str, deliverable: &str) -> AssignmentView {
        self.deliverable(name, deliverable);
        let outcome = self.finish(name, deliverable);
        assert!(outcome.accepted, "{}", outcome.projection);
        outcome.assignment
    }
    fn hand_write(&self, event: &Event) {
        let path = self
            .store
            .root()
            .join("records")
            .join(event.assignment_id.as_str())
            .join("events")
            .join(format!("{}.json", event.event_id));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_string_pretty(event).unwrap()).unwrap();
    }
    fn next_sequence(&self) -> u64 {
        self.store
            .events(None)
            .unwrap()
            .iter()
            .filter_map(|e| e.sequence.map(|s| s.get()))
            .max()
            .unwrap_or(0)
            + 1
    }
    fn craft(&self, base: &Event, op: &str) -> Event {
        let mut event = base.clone();
        event.op_id = OpId::parse(op).unwrap();
        event.event_id = EventId::from_op(&event.op_id);
        event.sequence = Some(Sequence(self.next_sequence()));
        event
    }
}

fn finish_request(deliverable: &str) -> FinishRequest {
    FinishRequest {
        deliverables: vec![DeliverableId::parse(deliverable).unwrap()],
        non_code_output: None,
        handoff_ref: "handoffs/a.md".into(),
        validation_refs: vec!["cargo test assignment".into()],
        declared_outputs_collected: true,
        summary: "did the thing".into(),
    }
}

fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(root, &path, out);
                } else {
                    out.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(&path).unwrap(),
                    );
                }
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn conflict_names(fixture: &Fixture) -> Vec<String> {
    fixture
        .store
        .conflicts(at(1_000_000))
        .unwrap()
        .into_iter()
        .map(|c| c.name)
        .collect()
}

#[test]
fn law01_stable_identity_both_directions_and_repeated_create() {
    let f = Fixture::new();
    let m = Mutation::new(OpId::parse("create-a").unwrap(), coord(), at(10));
    let first = f.store.create(&m, Some(id("a")), f.facts()).unwrap();
    // Same operation later, and a different operation with the same facts,
    // both return the original instead of minting a second record.
    let retry = Mutation::new(OpId::parse("create-a").unwrap(), coord(), at(999));
    assert_eq!(
        f.store.create(&retry, Some(id("a")), f.facts()).unwrap(),
        first
    );
    assert_eq!(
        f.store
            .create(&f.m(coord(), 20), Some(id("a")), f.facts())
            .unwrap(),
        first
    );
    assert_eq!(f.store.list().unwrap().len(), 1);
    assert_eq!(f.store.show(&id("a")).unwrap().assignment_id, id("a"));
    let events = f.store.events(Some(&id("a"))).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].event_id,
        EventId::from_op(&OpId::parse("create-a").unwrap())
    );
    // A derived id is stable too, because it comes from the operation.
    let derived = f
        .store
        .create(
            &Mutation::new(OpId::parse("create-b").unwrap(), coord(), at(10)),
            None,
            f.facts(),
        )
        .unwrap();
    let again = f
        .store
        .create(
            &Mutation::new(OpId::parse("create-b").unwrap(), coord(), at(10)),
            None,
            f.facts(),
        )
        .unwrap();
    assert_eq!(derived.assignment_id, again.assignment_id);
}

#[test]
fn law02_newer_schema_refuses_by_name_and_unknown_fields_survive() {
    let f = Fixture::new();
    f.dispatch("a");
    let mut event = f.store.events(None).unwrap().remove(0);
    event
        .extra
        .insert("future_hint".into(), serde_json::json!({"n": 1}));
    event.seal().unwrap();
    f.hand_write(&event);
    // A later mutation doesn't rewrite the event, and the unknown field is
    // still there after a deserialize/serialize round trip.
    f.evidence("a", "e1", "hello");
    let stored = f
        .store
        .events(None)
        .unwrap()
        .into_iter()
        .find(|e| e.event_id == event.event_id)
        .unwrap();
    assert_eq!(stored.extra["future_hint"], serde_json::json!({"n": 1}));
    let text = serde_json::to_string(&stored).unwrap();
    assert!(text.contains("future_hint"));

    let mut newer = stored.clone();
    newer.schema = "mb-assignment-event/2".into();
    newer.seal().unwrap();
    f.hand_write(&newer);
    let error = f
        .store
        .add_evidence(
            &f.m(worker(), 30),
            &id("a"),
            Evidence {
                evidence_id: EvidenceId::parse("e2").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: "x".into(),
                supersedes: None,
            },
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("mb-assignment-event/2"), "{error}");
}

#[test]
fn law03_deterministic_fold_and_derived_readiness() {
    let f = Fixture::new();
    f.working("blocker");
    f.dispatch_with("next", |facts| facts.dependencies = vec![id("blocker")]);
    f.completed("blocker", "d1");
    // Finished isn't closed, so nobody has accepted the work yet.
    assert!(f.store.ready().unwrap().is_empty());
    f.store
        .close(&f.m(coord(), 50), &id("blocker"), "accepted")
        .unwrap();
    assert_eq!(f.store.ready().unwrap()[0].assignment_id, id("next"));

    let events = f.store.events(None).unwrap();
    let straight = fold_events(events.clone());
    let mut shuffled = events.clone();
    shuffled.reverse();
    shuffled.extend(events.iter().cloned()); // duplicated delivery
    for (index, event) in shuffled.iter_mut().enumerate() {
        // Skew every clock differently. Duplicates stay duplicates because we
        // skew the copies the same way their originals were skewed below.
        event.recorded_at = at(10_000 - (index % events.len()) as i64 * 500);
        event.seal().unwrap();
    }
    let folded = fold_events(shuffled);
    let core = |store: &FoldedStore| {
        store
            .assignments
            .values()
            .map(|v| {
                (
                    v.assignment_id.to_string(),
                    v.state,
                    v.epoch,
                    v.dependencies.clone(),
                    v.evidence.len(),
                    v.deliverables.len(),
                    v.claim_generation(),
                    v.active_claim()
                        .and_then(|c| c.holder.as_ref().map(|h| h.lane.to_string())),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(core(&straight), core(&folded));
    assert_eq!(ready_ids(&straight), ready_ids(&folded));
}

#[test]
fn law04_idempotent_append_spent_op_and_duplicate_finish() {
    let f = Fixture::new();
    f.working("a");
    f.deliverable("a", "d1");
    let m = Mutation::new(OpId::parse("finish-a").unwrap(), worker(), at(40));
    let outcome = f
        .store
        .report_finished(&m, &id("a"), finish_request("d1"))
        .unwrap();
    assert!(outcome.accepted);
    assert!(outcome.projection.starts_with("DONE: a"));
    let before = snapshot(&f.store.root());
    let retry = Mutation::new(OpId::parse("finish-a").unwrap(), worker(), at(9_999));
    assert!(
        f.store
            .report_finished(&retry, &id("a"), finish_request("d1"))
            .unwrap()
            .accepted
    );
    assert_eq!(snapshot(&f.store.root()), before);
    // A different payload under the spent operation is refused by name.
    let mut other = finish_request("d1");
    other.summary = "something else entirely".into();
    let error = f
        .store
        .report_finished(&retry, &id("a"), other)
        .unwrap_err()
        .to_string();
    assert!(error.contains("spent-op"), "{error}");
    // A second different finish in one epoch stays in history as a named
    // conflict with a holder.
    let second = f
        .store
        .report_finished(&f.m(worker(), 60), &id("a"), finish_request("d1"))
        .unwrap();
    assert!(!second.accepted);
    let conflicts = f.store.conflicts(at(100)).unwrap();
    let duplicate = conflicts
        .iter()
        .find(|c| c.name == "duplicate-finish")
        .unwrap();
    assert!(duplicate.holder.is_some());
}

#[test]
fn law05_evidence_and_deliverables_only_grow_across_a_reopen() {
    let f = Fixture::new();
    f.working("a");
    f.evidence("a", "e1", "first");
    f.store
        .add_evidence(
            &f.m(worker(), 31),
            &id("a"),
            Evidence {
                evidence_id: EvidenceId::parse("e2").unwrap(),
                kind: EvidenceKind::parse("correction").unwrap(),
                reference: String::new(),
                text: "corrected".into(),
                supersedes: Some(EvidenceId::parse("e1").unwrap()),
            },
        )
        .unwrap();
    f.deliverable("a", "d1");
    f.store
        .add_deliverable_head(
            &f.m(worker(), 32),
            &id("a"),
            &DeliverableId::parse("d1").unwrap(),
            DeliverableHead {
                head: "def456".into(),
                note: "rebased".into(),
            },
        )
        .unwrap();
    f.finish("a", "d1");
    f.store
        .close(&f.m(coord(), 50), &id("a"), "accepted")
        .unwrap();
    let reopened = f
        .store
        .reopen(&f.m(coord(), 60), &id("a"), "regression")
        .unwrap();
    assert_eq!(reopened.epoch, Epoch(2));
    assert_eq!(reopened.state, State::Queued);
    assert_eq!(reopened.evidence.len(), 2);
    assert_eq!(reopened.deliverables[0].heads.len(), 2);
    assert!(reopened.finish.is_none());
    // The new epoch finishes on its own claim, over the same deliverable.
    f.store.claim(&f.m(worker2(), 70), &id("a"), 3_600).unwrap();
    let outcome = f
        .store
        .report_finished(&f.m(worker2(), 80), &id("a"), finish_request("d1"))
        .unwrap();
    assert!(outcome.accepted, "{}", outcome.projection);
}

#[test]
fn law06_superseded_generation_cant_move_and_expiry_is_contestable() {
    let f = Fixture::new();
    f.working("a"); // generation 1, lease ends at 20+3600
                    // Unexpired: takeover refuses.
    let error = f
        .store
        .takeover(&f.m(worker2(), 100), &id("a"), ClaimGeneration(1), 3_600)
        .unwrap_err()
        .to_string();
    assert!(error.contains("isn't contestable"), "{error}");
    // The old session queues work offline while it still thinks it holds it.
    f.store
        .outbox_queue(OfflineIntent {
            schema: OUTBOX_SCHEMA.into(),
            op_id: OpId::parse("stale-state").unwrap(),
            assignment_id: id("a"),
            actor: worker(),
            recorded_at: at(200),
            expected_claim_generation: Some(ClaimGeneration(1)),
            action: OfflineAction::State {
                to: State::ReadyGate,
                reason: "old session".into(),
            },
            extra: Default::default(),
        })
        .unwrap();
    // Expired but not free: a plain claim still refuses and names takeover.
    let error = f
        .store
        .claim(&f.m(worker2(), 10_000), &id("a"), 3_600)
        .unwrap_err()
        .to_string();
    assert!(error.contains("contestable rather than free"), "{error}");
    let taken = f
        .store
        .takeover(&f.m(worker2(), 10_001), &id("a"), ClaimGeneration(1), 3_600)
        .unwrap();
    assert_eq!(taken.claim_generation(), ClaimGeneration(2));
    // The stale intent arrives now and can't move the assignment.
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.conflicts.len(), 1, "{report:?}");
    assert_eq!(f.store.show(&id("a")).unwrap().state, State::Working);
    assert!(conflict_names(&f).contains(&"offline-conflict".to_owned()));
    // Direct stale writes refuse too.
    let stale = f.m(worker(), 10_002).expecting(ClaimGeneration(1));
    assert!(f
        .store
        .set_state(&stale, &id("a"), State::ReadyGate, "x")
        .unwrap_err()
        .to_string()
        .contains("stale-generation"));
}

#[test]
fn law07_illegal_sequence_is_a_named_conflict_with_last_legal_state() {
    let f = Fixture::new();
    let view = f.working("a");
    let base = f.store.events(None).unwrap().pop().unwrap();
    let mut event = f.craft(&base, "hand-illegal");
    event.actor = worker();
    event.claim_generation = view.claim_generation();
    event.event = EventKind::Closed {
        reason: "skipping the finish door".into(),
    };
    event.seal().unwrap();
    f.hand_write(&event);
    let after = f.store.show(&id("a")).unwrap();
    assert_eq!(after.state, State::Working);
    assert!(conflict_names(&f).contains(&"illegal-transition".to_owned()));
}

#[test]
fn law08_conflicts_are_named_and_timestamps_settle_nothing() {
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch_with("b", |facts| facts.dependencies = vec![id("a")]);
    f.evidence("b", "e0", "honest evidence");
    let events = f.store.events(None).unwrap();
    // Cyclic, hand-edited with a far-future clock.
    let mut cycle = f.craft(&events[0], "hand-cycle");
    cycle.assignment_id = id("a");
    cycle.recorded_at = at(999_999_999);
    cycle.event = EventKind::DependencyAdded { blocker: id("b") };
    cycle.seal().unwrap();
    f.hand_write(&cycle);
    // Altered payload under an old hash, also from the future.
    let mut altered = events[2].clone();
    altered.recorded_at = at(999_999_999);
    altered
        .extra
        .insert("note".into(), serde_json::json!("tampered"));
    f.hand_write(&altered);
    // Duplicate and missing sequences.
    let mut duplicate = f.craft(&events[1], "hand-duplicate");
    duplicate.sequence = events[1].sequence;
    duplicate.assignment_id = id("b");
    duplicate.event = EventKind::EvidenceAdded {
        evidence: Evidence {
            evidence_id: EvidenceId::parse("e1").unwrap(),
            kind: EvidenceKind::parse("note").unwrap(),
            reference: String::new(),
            text: "same sequence".into(),
            supersedes: None,
        },
    };
    duplicate.seal().unwrap();
    f.hand_write(&duplicate);
    let mut gap = f.craft(&events[1], "hand-gap");
    gap.sequence = Some(Sequence(50));
    gap.assignment_id = id("b");
    gap.event = EventKind::EvidenceAdded {
        evidence: Evidence {
            evidence_id: EvidenceId::parse("e2").unwrap(),
            kind: EvidenceKind::parse("note").unwrap(),
            reference: String::new(),
            text: "after a gap".into(),
            supersedes: None,
        },
    };
    gap.seal().unwrap();
    f.hand_write(&gap);

    let names = conflict_names(&f);
    for expected in [
        "cyclic-dependency",
        "altered-event-hash",
        "duplicate-sequence",
        "missing-sequence",
    ] {
        assert!(
            names.contains(&expected.to_owned()),
            "{expected} missing from {names:?}"
        );
    }
    // The altered evidence doesn't apply, and the cycle quarantines, so the
    // last acyclic dependency set stays readable.
    assert_eq!(f.store.show(&id("b")).unwrap().dependencies, vec![id("a")]);
    assert!(f.store.show(&id("a")).unwrap().dependencies.is_empty());
    assert!(!f
        .store
        .show(&id("b"))
        .unwrap()
        .evidence
        .iter()
        .any(|e| e.evidence_id.as_str() == "e0"));
}

#[test]
fn law09_offline_events_revalidate_and_offline_claims_refuse() {
    let f = Fixture::new();
    f.working("a");
    let claim = OfflineIntent {
        schema: OUTBOX_SCHEMA.into(),
        op_id: OpId::parse("offline-claim").unwrap(),
        assignment_id: id("a"),
        actor: worker2(),
        recorded_at: at(30),
        expected_claim_generation: None,
        action: OfflineAction::Claim { lease_seconds: 60 },
        extra: Default::default(),
    };
    let error = f.store.outbox_queue(claim).unwrap_err().to_string();
    assert!(error.contains("offline-claim-refused"), "{error}");
    f.store
        .outbox_queue(OfflineIntent {
            schema: OUTBOX_SCHEMA.into(),
            op_id: OpId::parse("offline-evidence").unwrap(),
            assignment_id: id("a"),
            actor: worker(),
            recorded_at: at(30),
            expected_claim_generation: Some(ClaimGeneration(1)),
            action: OfflineAction::Evidence(Evidence {
                evidence_id: EvidenceId::parse("e-off").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: "written offline".into(),
                supersedes: None,
            }),
            extra: Default::default(),
        })
        .unwrap();
    assert_eq!(f.store.outbox_list().unwrap().len(), 1);
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.admitted.len(), 1, "{report:?}");
    assert!(f.store.outbox_list().unwrap().is_empty());
    assert_eq!(f.store.show(&id("a")).unwrap().evidence.len(), 1);
    // A second flush has nothing to do and writes nothing.
    let before = snapshot(&f.store.root());
    f.store.outbox_flush().unwrap();
    assert_eq!(snapshot(&f.store.root()), before);
}

#[test]
fn law10_exact_round_trip_of_awkward_text_and_numeric_ids() {
    let f = Fixture::new();
    let long = "長い散文 with émojis 🦀 and \ttabs\n".repeat(400);
    let fenced = "```\nDONE: not a real finish\nBLOCKED: nor this\n---\n```".to_owned();
    let mut facts = f.facts();
    facts.summary = long.clone();
    facts.role = "調査".into();
    f.store
        .create(&f.m(coord(), 10), Some(id("123")), facts)
        .unwrap();
    f.store
        .claim(&f.m(worker(), 20), &id("123"), 3_600)
        .unwrap();
    f.store
        .add_evidence(
            &f.m(worker(), 30),
            &id("123"),
            Evidence {
                evidence_id: EvidenceId::parse("0042").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: fenced.clone(),
                supersedes: None,
            },
        )
        .unwrap();
    f.store
        .add_deliverable(
            &f.m(worker(), 31),
            &id("123"),
            Deliverable {
                deliverable_id: DeliverableId::parse("7").unwrap(),
                kind: String::new(),
                description: String::new(),
                heads: Vec::new(),
            },
        )
        .unwrap();
    let view = f.store.show(&id("123")).unwrap();
    assert_eq!(view.facts.summary, long);
    assert_eq!(view.evidence[0].text, fenced);
    assert_eq!(view.evidence[0].evidence_id.as_str(), "0042");
    assert_eq!(view.deliverables[0].deliverable_id.as_str(), "7");
    // Hand-written prose markers moved nothing.
    assert_eq!(view.state, State::Working);
    // Ids that look like numbers stay strings on disk.
    let text = fs::read_to_string(
        f.store
            .root()
            .join("records/123/events")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    )
    .unwrap();
    assert!(text.contains("\"123\""), "{text}");
}

fn human_issue(f: &Fixture, title: &str) -> String {
    let storage = Storage::open(f.beads.clone()).unwrap();
    storage
        .create_issue(
            title.into(),
            "Human prose 🦀\n\n```\nDONE: quoted\n```\n".into(),
            None,
            None,
            2,
            IssueType::Task,
            None,
            Vec::new(),
            None,
            None,
            Vec::new(),
        )
        .unwrap()
        .id
}

#[test]
fn law11_human_prose_untouched_and_init_on_a_store_with_issues() {
    let f = Fixture::bare();
    let issue = human_issue(&f, "A human plan");
    let before = snapshot(&f.beads.join("issues"));
    // Adding the assignments layer doesn't rebuild the store or its history.
    f.init_assignments(true);
    f.dispatch_with("a", |facts| {
        facts.task_ref = Some(TaskRef::parse(&issue).unwrap());
        facts.allocations = vec![AllocationId::parse("scratch-a").unwrap()];
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["ext/minibeads".into()],
            byte_bound: None,
            lease_until: None,
        });
    });
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.store
        .check_writable(
            &f.m(worker(), 25),
            &id("a"),
            vec!["ext/minibeads/src/lib.rs".into()],
            None,
        )
        .unwrap();
    f.completed("a", "d1");
    f.store
        .close(&f.m(coord(), 50), &id("a"), "accepted")
        .unwrap();
    f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    assert_eq!(snapshot(&f.beads.join("issues")), before);
    // Semantic separation in both directions.
    let storage = Storage::open(f.beads.clone()).unwrap();
    let issues = storage.list_issues(None, None, None, None, None).unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].id, issue);
    let assignments = f.store.list().unwrap();
    assert_eq!(assignments.len(), 1);
    assert_eq!(
        assignments[0].facts.task_ref.as_ref().unwrap().as_str(),
        issue
    );
}

#[test]
fn law12_unchanged_facts_write_nothing() {
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch("b");
    f.store
        .dep_add(&f.m(coord(), 20), &id("b"), &id("a"))
        .unwrap();
    f.evidence("a", "e1", "same");
    f.store
        .link_message(
            &f.m(coord(), 21),
            &id("a"),
            LinkedMessage {
                inbox_id: InboxId::parse("inbox-1").unwrap(),
                message_id: MessageId::parse("msg-1").unwrap(),
                purpose: MessagePurpose::Brief,
            },
        )
        .unwrap();
    let before = snapshot(&f.store.root());
    // Fresh operations, unchanged facts: every one of these is a no-op.
    f.store
        .create(&f.m(coord(), 30), Some(id("a")), f.facts())
        .unwrap();
    f.store
        .dep_add(&f.m(coord(), 30), &id("b"), &id("a"))
        .unwrap();
    f.store
        .dep_remove(&f.m(coord(), 30), &id("a"), &id("b"))
        .unwrap();
    f.evidence("a", "e1", "same");
    f.store
        .link_message(
            &f.m(coord(), 30),
            &id("a"),
            LinkedMessage {
                inbox_id: InboxId::parse("inbox-1").unwrap(),
                message_id: MessageId::parse("msg-1").unwrap(),
                purpose: MessagePurpose::Brief,
            },
        )
        .unwrap();
    f.store
        .init(InitRequest {
            partition: PartitionId::parse("p1").unwrap(),
            at: at(30),
            op_id: None,
            scratch_root: None,
            lane_exemptions: Vec::new(),
        })
        .unwrap();
    assert_eq!(snapshot(&f.store.root()), before);
}

#[test]
fn law13_partial_failure_leaves_a_readable_store_and_the_outbox_survives() {
    let f = Fixture::new();
    f.working("a");
    // A crash between the event append and the claim write, plus a torn event.
    fs::remove_file(f.store.root().join("claims/a.json")).unwrap();
    fs::write(
        f.store.root().join("records/a/events/evt-torn.json"),
        "{\"schema\": \"mb-assign",
    )
    .unwrap();
    fs::write(
        f.store.root().join("records/a/events/.mb-write-leftover"),
        "partial",
    )
    .unwrap();
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Working);
    assert!(view.active_claim().is_some());
    let names = conflict_names(&f);
    assert!(
        names.contains(&"claim-projection-lagging".to_owned()),
        "{names:?}"
    );
    assert!(names.contains(&"unreadable-event".to_owned()));
    // The lagging projection can't hand out a second claim, and the attempt
    // repairs it from the journal first.
    assert!(f.store.claim(&f.m(worker2(), 30), &id("a"), 60).is_err());
    assert!(f.store.root().join("claims/a.json").is_file());

    // An outbox entry survives until a read-back acknowledges it.
    f.store
        .outbox_queue(OfflineIntent {
            schema: OUTBOX_SCHEMA.into(),
            op_id: OpId::parse("queued-1").unwrap(),
            assignment_id: id("ghost"),
            actor: worker(),
            recorded_at: at(30),
            expected_claim_generation: None,
            action: OfflineAction::Evidence(Evidence {
                evidence_id: EvidenceId::parse("e1").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: "waits".into(),
                supersedes: None,
            }),
            extra: Default::default(),
        })
        .unwrap();
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.kept.len(), 1);
    assert_eq!(f.store.outbox_list().unwrap().len(), 1);
    f.dispatch("ghost");
    f.store.outbox_flush().unwrap();
    assert!(f.store.outbox_list().unwrap().is_empty());
    assert_eq!(f.store.show(&id("ghost")).unwrap().evidence.len(), 1);
}

#[test]
fn opt_in_and_disk_declarations_are_optional_per_assignment() {
    let f = Fixture::bare();
    human_issue(&f, "Core alone");
    assert!(!f.store.root().exists());
    assert!(f
        .store
        .list()
        .unwrap_err()
        .to_string()
        .contains("aren't initialized"));
    assert!(!f.store.root().exists(), "a refused read creates nothing");
    f.init_assignments(false);
    // No writable set, no allocation, no scratch root: complete, and it
    // finishes without a disk check.
    f.working("plain");
    let view = f.completed("plain", "d1");
    assert!(!view.facts.has_disk_declarations());
    assert!(view
        .finish
        .unwrap()
        .guards
        .iter()
        .any(|g| g.name == "writable_set" && g.status == GuardStatus::NotApplicable));
    // Disk declarations arrive on a later assignment, not by migration, and
    // the earlier one still folds the same.
    f.dispatch_with("with-disk", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["src".into()],
            byte_bound: Some(10),
            lease_until: None,
        });
    });
    assert_eq!(f.store.show(&id("plain")).unwrap().state, State::Finished);
}

#[test]
fn partition_refusal_and_one_active_assignment_per_lane() {
    let f = Fixture::new();
    let mut facts = f.facts();
    facts.partition = PartitionId::parse("elsewhere").unwrap();
    let error = f
        .store
        .create(&f.m(coord(), 10), Some(id("a")), facts)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("partition-refusal") && error.contains("elsewhere"),
        "{error}"
    );
    f.working("a");
    f.dispatch("b");
    let error = f
        .store
        .claim(&f.m(worker(), 30), &id("b"), 60)
        .unwrap_err()
        .to_string();
    assert!(error.contains("one active assignment per lane"), "{error}");
    // A new generation in the same lane doesn't dodge it, and a lane that
    // merely sounds like a coordinator isn't exempt.
    assert!(f
        .store
        .claim(&f.m(actor("w1", "digest-new"), 31), &id("b"), 60)
        .is_err());
    f.dispatch("c");
    f.store.claim(&f.m(coord(), 32), &id("b"), 60).unwrap();
    f.store.claim(&f.m(coord(), 33), &id("c"), 60).unwrap(); // declared exemption
}

#[test]
fn finish_guards_children_writable_set_and_unverified_pointers() {
    let f = Fixture::new();
    f.dispatch_with("manager", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["ext/minibeads".into()],
            byte_bound: Some(100),
            lease_until: None,
        });
    });
    f.store
        .claim(&f.m(worker(), 20), &id("manager"), 3_600)
        .unwrap();
    f.dispatch_with("child", |facts| facts.parent = Some(id("manager")));
    f.deliverable("manager", "d1");
    let refused = f.finish("manager", "d1");
    assert!(!refused.accepted);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("no-live-children")),
        "{:?}",
        refused.refusals
    );
    assert!(refused
        .refusals
        .iter()
        .any(|r| r.starts_with("writable-set")));
    assert_eq!(f.store.show(&id("manager")).unwrap().finish_refusals, 1);
    // A waiting manager keeps its reports instead.
    f.store
        .report_waiting(
            &f.m(worker(), 41),
            &id("manager"),
            WaitingClaim {
                event_id: WaitEventId::parse("child-done-1").unwrap(),
                summary: String::new(),
            },
        )
        .unwrap();
    assert_eq!(
        f.store
            .set_state(
                &f.m(worker(), 42),
                &id("manager"),
                State::Working,
                "event arrived"
            )
            .unwrap()
            .state,
        State::Working
    );
    // Out of set and over the byte bound are both named.
    let check = f
        .store
        .check_writable(
            &f.m(worker(), 43),
            &id("manager"),
            vec!["ext/other/x.rs".into(), "ext/minibeads/../secret".into()],
            Some(500),
        )
        .unwrap();
    assert!(!check.passed && check.violations.len() == 3, "{check:?}");
    f.store
        .claim(&f.m(worker2(), 44), &id("child"), 3_600)
        .unwrap();
    let mut request = finish_request("none");
    request.deliverables = Vec::new();
    request.non_code_output = Some("a report".into());
    assert!(
        f.store
            .report_finished(&f.m(worker2(), 45), &id("child"), request)
            .unwrap()
            .accepted
    );
    f.store
        .check_writable(
            &f.m(worker(), 46),
            &id("manager"),
            vec!["ext/minibeads/src/lib.rs".into()],
            Some(50),
        )
        .unwrap();
    // A missing fact is named, and the refused claim stays in history.
    let mut incomplete = finish_request("d1");
    incomplete.handoff_ref = String::new();
    assert!(
        !f.store
            .report_finished(&f.m(worker(), 47), &id("manager"), incomplete)
            .unwrap()
            .accepted
    );
    f.store
        .report_blocked(
            &f.m(worker(), 48),
            &id("manager"),
            BlockedClaim {
                actor_needed: "coordinator".into(),
                need: "a decision".into(),
                reachability: Reachability::Unknown,
                timer: None,
                summary: String::new(),
            },
        )
        .unwrap();
    f.store
        .release_claim(&f.m(worker(), 49), &id("manager"), "handing back")
        .unwrap();
    f.store
        .claim(&f.m(worker(), 50), &id("manager"), 3_600)
        .unwrap();
    let outcome = f.finish("manager", "d1");
    assert!(outcome.accepted, "{}", outcome.projection);
    let guards = outcome.assignment.finish.unwrap().guards;
    assert!(guards.iter().any(|g| g.name == "slot_audit"
        && g.status == GuardStatus::Unverified
        && g.holder.is_some()));
    assert!(!guards
        .iter()
        .any(|g| g.name == "pushed_head" && g.status == GuardStatus::Passed));
}

#[test]
fn recycle_plan_safety_and_recheck() {
    let f = Fixture::new();
    f.dispatch_with("own", |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-own").unwrap()]
    });
    f.dispatch_with("pinned", |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-pinned").unwrap()];
        facts.retention = Retention::Pinned;
        facts.allocation_lease_until = Some(at(100));
    });
    let plan = f.store.recycle_plan(&id("own")).unwrap();
    assert!(
        !plan.safe
            && plan.entries[0]
                .reasons
                .iter()
                .any(|r| r.contains("not terminal"))
    );
    f.store
        .claim(&f.m(worker(), 20), &id("own"), 3_600)
        .unwrap();
    f.completed("own", "d1");
    fs::write(f.scratch.join("scratch-own/output.txt"), "work").unwrap();
    let plan = f.store.recycle_plan(&id("own")).unwrap();
    assert!(plan.safe, "{plan:?}");
    // Tamper with the marker after the plan: execution rechecks and keeps it.
    fs::write(
        f.scratch.join("scratch-own/.mb-assignment-allocation.json"),
        "{}",
    )
    .unwrap();
    let error = f
        .store
        .recycle(&f.m(coord(), 60), &id("own"), Some(&plan.plan_hash))
        .unwrap_err()
        .to_string();
    assert!(error.contains("recycle-plan-changed"), "{error}");
    assert!(f.scratch.join("scratch-own/output.txt").exists());
    let kept = f
        .store
        .recycle(&f.m(coord(), 61), &id("own"), None)
        .unwrap();
    assert!(kept.removed.is_empty() && kept.kept[0].contains("unknown or unsure"));

    // Pinned data is quarantined and alarmed, never deleted.
    f.store
        .claim(&f.m(worker2(), 62), &id("pinned"), 3_600)
        .unwrap();
    f.store
        .add_deliverable(
            &f.m(worker2(), 63),
            &id("pinned"),
            Deliverable {
                deliverable_id: DeliverableId::parse("d2").unwrap(),
                kind: "code".into(),
                description: String::new(),
                heads: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        f.store
            .report_finished(&f.m(worker2(), 64), &id("pinned"), finish_request("d2"))
            .unwrap()
            .accepted
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 65), &id("pinned"), None)
        .unwrap();
    assert!(report.removed.is_empty());
    assert!(f.scratch.join("scratch-pinned").is_dir());
    assert!(conflict_names(&f).contains(&"pinned-allocation-expired".to_owned()));
}

#[test]
fn forbidden_reuse_keys_refused_by_name() {
    let f = Fixture::new();
    for key in [
        "topic",
        "topic_key",
        "successor",
        "reuse",
        "reuse_claim",
        "donation",
    ] {
        let mut facts = serde_json::json!({"role": "worker"});
        facts[key] = serde_json::json!("warm cache please");
        let error = f
            .store
            .create_from_json(&f.m(coord(), 10), Some(id("a")), facts)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("forbidden key") && error.contains(key),
            "{key}: {error}"
        );
    }
    // Nested smuggling doesn't work either.
    let facts = serde_json::json!({"role": "worker", "writable_set": {"prefixes": ["src"], "topic-key": "x"}});
    assert!(f
        .store
        .create_from_json(&f.m(coord(), 10), Some(id("a")), facts)
        .is_err());
    let view = f.dispatch("a");
    let serialized = serde_json::to_string(&view.facts).unwrap();
    for key in ["topic", "successor", "reuse", "donation"] {
        assert!(!serialized.contains(key), "{serialized}");
    }
    // Revival is the one continuity route, and it must name the deliverable.
    let mut facts = f.facts();
    facts.fresh_session = FreshSession::RevivalSameDeliverable;
    assert!(f
        .store
        .create(&f.m(coord(), 11), Some(id("b")), facts)
        .is_err());
}

#[test]
fn human_close_reopen_and_delete_are_observations() {
    let f = Fixture::bare();
    let issue = human_issue(&f, "Tracked by hand");
    f.init_assignments(true);
    f.dispatch_with("a", |facts| {
        facts.task_ref = Some(TaskRef::parse(&issue).unwrap())
    });
    let storage = Storage::open(f.beads.clone()).unwrap();
    storage.close_issue(&issue, "done by hand").unwrap();
    assert!(conflict_names(&f).contains(&"task-closed-while-active".to_owned()));
    storage.reopen_issue(&issue).unwrap();
    assert!(!conflict_names(&f).contains(&"task-closed-while-active".to_owned()));
    fs::remove_file(f.beads.join("issues").join(format!("{issue}.md"))).unwrap();
    assert!(conflict_names(&f).contains(&"task-ref-deleted".to_owned()));
    // Nothing recreates the task.
    f.store.list().unwrap();
    f.evidence("a", "e1", "still working");
    assert!(storage
        .list_issues(None, None, None, None, None)
        .unwrap()
        .is_empty());
}

#[test]
fn claims_renew_release_and_generation_fence() {
    let f = Fixture::new();
    let view = f.working("a");
    assert_eq!(view.claim_generation(), ClaimGeneration(1));
    assert!(f.store.renew(&f.m(worker2(), 30), &id("a"), 60).is_err());
    let renewed = f.store.renew(&f.m(worker(), 30), &id("a"), 7_200).unwrap();
    assert_eq!(renewed.active_claim().unwrap().until, Some(at(30 + 7_200)));
    let released = f
        .store
        .release_claim(&f.m(worker(), 40), &id("a"), "done for now")
        .unwrap();
    assert_eq!(released.state, State::Queued);
    assert_eq!(
        released.claim_generation(),
        ClaimGeneration(1),
        "the fence stays up"
    );
    assert_eq!(f.store.ready().unwrap().len(), 1);
    let claimed = f.store.claim(&f.m(worker2(), 50), &id("a"), 60).unwrap();
    assert_eq!(claimed.claim_generation(), ClaimGeneration(2));
    // Cycle admission under the lock, plus dependency removal.
    f.dispatch_with("b", |facts| facts.dependencies = vec![id("a")]);
    let error = f
        .store
        .dep_add(&f.m(coord(), 60), &id("a"), &id("b"))
        .unwrap_err()
        .to_string();
    assert!(error.contains("cyclic-dependency"), "{error}");
}

#[test]
fn blocked_waiting_counters_and_prune_report_only() {
    let f = Fixture::new();
    f.working("a");
    let blocked = f
        .store
        .report_blocked(
            &f.m(worker(), 30),
            &id("a"),
            BlockedClaim {
                actor_needed: "coordinator".into(),
                need: "a decision on D2".into(),
                reachability: Reachability::Alive,
                timer: Some(TimerPolicy {
                    after_seconds: 3_600,
                    action: "alarm the coordinator".into(),
                }),
                summary: String::new(),
            },
        )
        .unwrap();
    assert!(blocked
        .projection
        .starts_with("BLOCKED: a needs a decision"));
    assert!(f.store.claim(&f.m(worker2(), 31), &id("a"), 60).is_err());
    let _ = f.finish("a", "missing");
    let counters = f.store.counters().unwrap();
    assert_eq!(counters.duplicate_claim_refusals, 1);
    assert_eq!(counters.finish_refusals, 1);
    assert_eq!(counters.ready_to_claim[0].seconds, 10);
    assert!(counters
        .unavailable
        .iter()
        .any(|u| u.contains("idle-capacity")));
    assert!(counters
        .unavailable
        .iter()
        .any(|u| u.contains("coordinator-attention")));

    f.store
        .set_state(&f.m(worker(), 40), &id("a"), State::Working, "answered")
        .unwrap();
    f.completed("a", "d1");
    f.store
        .close(&f.m(coord(), 50), &id("a"), "accepted")
        .unwrap();
    let before = snapshot(&f.store.root());
    let prune = f.store.prune(at(1_000)).unwrap();
    assert!(prune.dry_run && prune.candidates == vec![id("a")]);
    assert_eq!(snapshot(&f.store.root()), before, "prune is a report only");
    assert!(f
        .store
        .doctor(at(60))
        .unwrap()
        .notes
        .iter()
        .any(|n| n.contains("not a supported downgrade")));
}

fn lane_exemption(registry: &str, lane: &str, kind: ExemptionKind) -> LaneExemption {
    LaneExemption {
        registry: RegistryId::parse(registry).unwrap(),
        lane: LaneId::parse(lane).unwrap(),
        kind,
    }
}

fn init_request(
    partition: &str,
    seconds: i64,
    scratch_root: Option<PathBuf>,
    lane_exemptions: Vec<LaneExemption>,
) -> InitRequest {
    InitRequest {
        partition: PartitionId::parse(partition).unwrap(),
        at: at(seconds),
        op_id: None,
        scratch_root,
        lane_exemptions,
    }
}

#[test]
fn reinit_adds_a_scratch_root_and_lanes_a_store_lacks() {
    let f = Fixture::bare();
    human_issue(&f, "A human plan");
    let issues = snapshot(&f.beads.join("issues"));
    let mut first = init_request("p1", 0, None, Vec::new());
    first.op_id = Some(OpId::parse("op-init-1").unwrap());
    let created = f.store.init(first).unwrap();
    assert!(created.created && created.added.is_empty());
    // The basic layer is complete on its own before disk config arrives.
    f.dispatch("plain");
    // An unknown config field from a newer minor writer rides through.
    let config_path = f.store.root().join("config.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    raw["future_hint"] = serde_json::json!({"n": 1});
    fs::write(&config_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();

    let coord_lane = lane_exemption("test-registry", "coord", ExemptionKind::Coordinator);
    let watch_lane = lane_exemption("test-registry", "watch", ExemptionKind::Standing);
    let mut again = init_request(
        "p1",
        500,
        Some(f.scratch.clone()),
        vec![coord_lane.clone(), watch_lane.clone(), coord_lane.clone()],
    );
    again.op_id = Some(OpId::parse("op-init-2").unwrap());
    let outcome = f.store.init(again).unwrap();
    assert!(!outcome.created);
    assert_eq!(
        outcome.added,
        vec![
            format!("scratch root {}", f.scratch.display()),
            "coordinator lane test-registry/coord".to_owned(),
            "standing lane test-registry/watch".to_owned(),
        ],
        "a duplicated lane in the request is added once"
    );
    let config = f.store.config().unwrap();
    assert_eq!(config, outcome.config);
    assert_eq!(config.scratch_root.as_ref(), Some(&f.scratch));
    assert_eq!(config.lane_exemptions, vec![coord_lane, watch_lane]);
    assert_eq!(config.created_at, at(0), "a merge is not a recreation");
    assert_eq!(config.created_op, Some(OpId::parse("op-init-1").unwrap()));
    assert_eq!(config.extra["future_hint"], serde_json::json!({"n": 1}));
    assert_eq!(snapshot(&f.beads.join("issues")), issues);

    // The added config works, not just parses. The prototype owns a new
    // allocation under the root it didn't have at first init, and both
    // declared lanes can hold several active assignments.
    f.dispatch_with("disk", |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-disk").unwrap()];
    });
    assert!(f
        .scratch
        .join("scratch-disk/.mb-assignment-allocation.json")
        .is_file());
    for name in ["coord-a", "coord-b", "watch-a", "watch-b"] {
        f.dispatch(name);
    }
    f.store
        .claim(&f.m(coord(), 20), &id("coord-a"), 60)
        .unwrap();
    f.store
        .claim(&f.m(coord(), 21), &id("coord-b"), 60)
        .unwrap();
    let watch = actor("watch", "digest-watch");
    f.store
        .claim(&f.m(watch.clone(), 22), &id("watch-a"), 60)
        .unwrap();
    f.store.claim(&f.m(watch, 23), &id("watch-b"), 60).unwrap();
    f.store
        .claim(&f.m(worker(), 24), &id("disk"), 3_600)
        .unwrap();
    f.completed("disk", "d1");
    f.store
        .close(&f.m(coord(), 50), &id("disk"), "accepted")
        .unwrap();
    let recycled = f
        .store
        .recycle(&f.m(coord(), 60), &id("disk"), None)
        .unwrap();
    assert_eq!(
        recycled.removed,
        vec![AllocationId::parse("scratch-disk").unwrap()]
    );
    assert_eq!(f.store.show(&id("plain")).unwrap().state, State::Queued);
}

#[test]
fn reinit_that_contradicts_the_config_refuses_by_name_and_writes_nothing() {
    let f = Fixture::new(); // scratch root plus the coordinator lane
    f.dispatch("a");
    let before = snapshot(&f.store.root());

    let error = f
        .store
        .init(init_request("elsewhere", 10, None, Vec::new()))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("partition-conflict") && error.contains("p1") && error.contains("elsewhere"),
        "{error}"
    );

    // A different root refuses even when the same call also carries a lane
    // the store lacks. The refusal is whole, so the lane doesn't sneak in.
    let other_root = f.scratch.with_file_name("other-allocations");
    let error = f
        .store
        .init(init_request(
            "p1",
            11,
            Some(other_root.clone()),
            vec![lane_exemption(
                "test-registry",
                "watch",
                ExemptionKind::Standing,
            )],
        ))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("scratch-root-conflict")
            && error.contains(&f.scratch.display().to_string())
            && error.contains(&other_root.display().to_string()),
        "{error}"
    );

    assert_eq!(
        snapshot(&f.store.root()),
        before,
        "every refusal wrote nothing"
    );

    // A lane isn't a contradiction. The kinds say why a lane is exempt, and
    // nothing makes those reasons exclusive, so the coordinator lane can
    // gain a standing declaration and the same lane name in another
    // registry merges too.
    let outcome = f
        .store
        .init(init_request(
            "p1",
            12,
            None,
            vec![
                lane_exemption("test-registry", "coord", ExemptionKind::Standing),
                lane_exemption("other-registry", "coord", ExemptionKind::Standing),
            ],
        ))
        .unwrap();
    assert_eq!(
        outcome.added,
        vec![
            "standing lane test-registry/coord",
            "standing lane other-registry/coord"
        ]
    );
    assert_eq!(outcome.config.lane_exemptions.len(), 3);

    // A fresh init accepts both kinds for one lane as well, and an exact
    // repeat still counts once.
    let bare = Fixture::bare();
    let coord_lane = lane_exemption("test-registry", "coord", ExemptionKind::Coordinator);
    let outcome = bare
        .store
        .init(init_request(
            "p1",
            0,
            None,
            vec![
                coord_lane.clone(),
                lane_exemption("test-registry", "coord", ExemptionKind::Standing),
                coord_lane,
            ],
        ))
        .unwrap();
    assert!(outcome.created);
    assert_eq!(outcome.config.lane_exemptions.len(), 2);
}

#[test]
fn identical_or_partial_reinit_writes_nothing() {
    let f = Fixture::new();
    f.dispatch("a");
    let before = snapshot(&f.store.root());
    let coord_lane = lane_exemption("test-registry", "coord", ExemptionKind::Coordinator);
    // Identical config at a later clock reading, duplicated lane included.
    let mut same = init_request(
        "p1",
        999,
        Some(f.scratch.join("")),
        vec![coord_lane.clone(), coord_lane],
    );
    same.op_id = Some(OpId::parse("op-init-again").unwrap());
    let outcome = f.store.init(same).unwrap();
    assert!(!outcome.created && outcome.added.is_empty());
    // Omitted flags keep what's configured. They aren't a removal request,
    // which is what law12 already required of a bare second init.
    let outcome = f
        .store
        .init(init_request("p1", 1_000, None, Vec::new()))
        .unwrap();
    assert!(outcome.added.is_empty());
    assert_eq!(outcome.config.scratch_root.as_ref(), Some(&f.scratch));
    assert_eq!(snapshot(&f.store.root()), before);

    // A newer config schema can be read back unchanged, but this mb won't
    // write a merge into it and guess at the new meaning.
    let newer = Fixture::bare();
    newer
        .store
        .init(init_request("p1", 0, None, Vec::new()))
        .unwrap();
    let config_path = newer.store.root().join("config.json");
    let text = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        text.replace("mb-assignment-config/1", "mb-assignment-config/2"),
    )
    .unwrap();
    let before = snapshot(&newer.store.root());
    assert!(newer
        .store
        .init(init_request("p1", 1, None, Vec::new()))
        .unwrap()
        .added
        .is_empty());
    let error = newer
        .store
        .init(init_request(
            "p1",
            2,
            Some(newer.scratch.clone()),
            Vec::new(),
        ))
        .unwrap_err()
        .to_string();
    assert!(error.contains("mb-assignment-config/2"), "{error}");
    assert_eq!(snapshot(&newer.store.root()), before);
}

#[test]
fn path_counts_read_as_english() {
    assert_eq!(path_count_label(0), "0 paths");
    assert_eq!(path_count_label(1), "1 path");
    assert_eq!(path_count_label(2), "2 paths");
}
